//! Petit serveur HTTP/1.1 : un fil par connexion, réponses courtes, et un flux d'images sans fin
//! pour l'aperçu des caméras (MJPEG). Remplace `http.server` de la version Python, avec les mêmes
//! en-têtes : pas de cache, accès permis depuis n'importe quelle page (le hub et l'app lisent l'aperçu).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

/// Corps de requête accepté au plus (les plus gros sont les points de calibration : quelques centaines d'octets).
const MAX_BODY: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    /// Chemin sans la partie après « ? ».
    pub path: String,
    /// Paramètres après « ? », décodés. Si un nom revient, le dernier gagne.
    pub query: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn param(&self, name: &str) -> Option<&str> {
        self.query.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// Morceaux du chemin : "/cam/0-2/calib" -> ["cam", "0-2", "calib"].
    pub fn parts(&self) -> Vec<&str> {
        self.path.split('/').filter(|p| !p.is_empty()).collect()
    }
}

/// Décode %XX et « + » (formulaires et adresses).
pub fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() && b.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()).is_some() => {
                out.push(u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap(), 16).unwrap());
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Réponse en cours d'écriture pour une connexion.
pub struct Reply<'a> {
    stream: &'a mut TcpStream,
    /// La connexion peut resservir pour la requête suivante.
    keep: bool,
    sent: bool,
}

impl Reply<'_> {
    /// Réponse complète. Par défaut le type est du JSON, comme dans la version Python.
    pub fn send(&mut self, code: u16, ctype: &str, body: &[u8]) -> std::io::Result<()> {
        self.sent = true;
        let reason = match code {
            200 => "OK",
            400 => "Bad Request",
            404 => "Not Found",
            409 => "Conflict",
            503 => "Service Unavailable",
            _ => "Error",
        };
        let head = format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\n\r\n",
            body.len()
        );
        self.stream.write_all(head.as_bytes())?;
        self.stream.write_all(body)
    }

    pub fn json(&mut self, code: u16, body: &str) -> std::io::Result<()> {
        self.send(code, "application/json", body.as_bytes())
    }

    /// Flux d'images JPEG sans fin. `next` rend l'image suivante (il attend qu'elle arrive), ou
    /// `None` pour arrêter. S'arrête aussi quand le client ferme la page.
    pub fn mjpeg(&mut self, mut next: impl FnMut() -> Option<Arc<Vec<u8>>>) -> std::io::Result<()> {
        self.sent = true;
        self.keep = false;
        self.stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=frame\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
        )?;
        while let Some(jpeg) = next() {
            self.stream.write_all(format!("--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", jpeg.len()).as_bytes())?;
            self.stream.write_all(&jpeg)?;
            self.stream.write_all(b"\r\n")?;
        }
        Ok(())
    }

    /// Flux d'événements sans fin (SSE) pour une page : `next` rend le prochain bloc de texte (il
    /// attend qu'il arrive), ou `None` pour arrêter. S'arrête aussi quand la page se ferme.
    pub fn events(&mut self, mut next: impl FnMut() -> Option<Arc<Vec<u8>>>) -> std::io::Result<()> {
        self.sent = true;
        self.keep = false;
        self.stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n")?;
        while let Some(block) = next() {
            self.stream.write_all(&block)?;
            self.stream.flush()?;
        }
        Ok(())
    }
}

fn read_line(r: &mut BufReader<TcpStream>) -> std::io::Result<String> {
    let mut line = String::new();
    // Une ligne d'en-tête trop longue est refusée plutôt que lue sans fin.
    r.take(16 * 1024).read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// Lit une requête. `Ok(None)` : connexion fermée par le client.
fn read_request(r: &mut BufReader<TcpStream>) -> std::io::Result<Option<(Request, bool)>> {
    let first = read_line(r)?;
    if first.is_empty() {
        return Ok(None);
    }
    let bad = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let mut it = first.split(' ');
    let (method, target, version) = (it.next().ok_or_else(bad)?, it.next().ok_or_else(bad)?, it.next().unwrap_or("HTTP/1.0"));
    let (mut length, mut chunked, mut keep) = (0usize, false, version == "HTTP/1.1");
    for _ in 0..100 {
        let line = read_line(r)?;
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.parse().map_err(|_| bad())?,
            "transfer-encoding" => chunked = value.to_ascii_lowercase().contains("chunked"),
            "connection" => keep = !value.eq_ignore_ascii_case("close") && (keep || value.eq_ignore_ascii_case("keep-alive")),
            _ => {}
        }
    }
    let mut body = Vec::new();
    if chunked {
        // Corps envoyé par morceaux (le client HTTP de Dart le fait par défaut).
        loop {
            let line = read_line(r)?;
            let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).map_err(|_| bad())?;
            if size == 0 {
                read_line(r)?;
                break;
            }
            if body.len() + size > MAX_BODY {
                return Err(bad());
            }
            let at = body.len();
            body.resize(at + size, 0);
            r.read_exact(&mut body[at..])?;
            read_line(r)?;
        }
    } else if length > 0 {
        if length > MAX_BODY {
            return Err(bad());
        }
        body.resize(length, 0);
        r.read_exact(&mut body)?;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (url_decode(k), url_decode(v))
        })
        .collect();
    Ok(Some((Request { method: method.into(), path: path.into(), query, body }, keep)))
}

/// Sert les connexions de `listener`, un fil par connexion, jusqu'à la fin du programme.
/// `handler` répond à chaque requête ; s'il ne répond pas, le client reçoit « introuvable ».
pub fn serve(listener: TcpListener, handler: impl Fn(&Request, &mut Reply) -> std::io::Result<()> + Send + Sync + 'static) {
    let handler = Arc::new(handler);
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let handler = handler.clone();
        let _ = std::thread::Builder::new().name("http".into()).spawn(move || {
            let _ = stream.set_nodelay(true);
            // Un client qui ne dit plus rien ou ne lit plus ne garde pas un fil pour toujours.
            let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
            let Ok(mut out) = stream.try_clone() else { return };
            let mut reader = BufReader::new(stream);
            while let Ok(Some((req, keep))) = read_request(&mut reader) {
                let mut reply = Reply { stream: &mut out, keep, sent: false };
                let done = handler(&req, &mut reply);
                if done.is_ok() && !reply.sent {
                    let _ = reply.json(404, "{\"error\": \"introuvable\"}");
                }
                if done.is_err() || !reply.keep {
                    break;
                }
            }
        });
    }
}
