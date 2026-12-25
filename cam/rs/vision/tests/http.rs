//! Le serveur HTTP face à de vraies connexions.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use vision::http::*;

fn start() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        serve(listener, |req, reply| match (req.method.as_str(), req.parts().as_slice()) {
            ("GET", ["status"]) => reply.json(200, "{\"ok\": true}"),
            ("POST", ["cam", id, "name"]) => {
                let body = format!("{{\"cam\": \"{id}\", \"reçu\": {}, \"view\": \"{}\"}}", String::from_utf8_lossy(&req.body), req.param("view").unwrap_or("-"));
                reply.json(200, &body)
            }
            ("GET", ["cam", _, "flux"]) => {
                let mut n = 0u8;
                reply.mjpeg(|| {
                    n += 1;
                    (n <= 3).then(|| Arc::new(vec![0xFF, 0xD8, n, 0xFF, 0xD9]))
                })
            }
            _ => Ok(()),
        })
    });
    port
}

/// Lit une réponse avec Content-Length : (première ligne, en-têtes, corps).
fn read_reply(s: &mut TcpStream) -> (String, String, Vec<u8>) {
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut b).unwrap();
        head.push(b[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let len: usize = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).unwrap().parse().unwrap();
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).unwrap();
    (head.lines().next().unwrap().to_string(), head, body)
}

#[test]
fn requetes_et_reponses() {
    let port = start();
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    // Deux requêtes sur la même connexion.
    s.write_all(b"GET /status?x=1 HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    let (first, head, body) = read_reply(&mut s);
    assert_eq!(first, "HTTP/1.1 200 OK");
    assert!(head.contains("Content-Type: application/json\r\n") && head.contains("Cache-Control: no-store\r\n") && head.contains("Access-Control-Allow-Origin: *\r\n"));
    assert_eq!(body, b"{\"ok\": true}");
    s.write_all(b"POST /cam/0-2/name?view=a%20b&view=apr%C3%A8s+coup HTTP/1.1\r\nContent-Length: 15\r\n\r\n{\"name\": \"Bas\"}").unwrap();
    let (_, _, body) = read_reply(&mut s);
    assert_eq!(String::from_utf8(body).unwrap(), "{\"cam\": \"0-2\", \"reçu\": {\"name\": \"Bas\"}, \"view\": \"après coup\"}");
    // Corps par morceaux, comme l'envoie le hub.
    s.write_all(b"POST /cam/1/name HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n{\"a\":\r\n3;x=y\r\n 1}\r\n0\r\n\r\n").unwrap();
    let (_, _, body) = read_reply(&mut s);
    assert_eq!(String::from_utf8(body).unwrap(), "{\"cam\": \"1\", \"reçu\": {\"a\": 1}, \"view\": \"-\"}");
    // Adresse inconnue.
    s.write_all(b"GET /rien HTTP/1.1\r\n\r\n").unwrap();
    let (first, _, body) = read_reply(&mut s);
    assert_eq!((first.as_str(), body.as_slice()), ("HTTP/1.1 404 Not Found", &b"{\"error\": \"introuvable\"}"[..]));
    // Requête illisible : la connexion est fermée, le serveur continue.
    s.write_all(b"POST /cam/1/name HTTP/1.1\r\nContent-Length: beaucoup\r\n\r\n").unwrap();
    let mut rest = Vec::new();
    s.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty());
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(b"GET /status HTTP/1.0\r\n\r\n").unwrap();
    let mut all = String::new();
    s.read_to_string(&mut all).unwrap();
    assert!(all.starts_with("HTTP/1.1 200 OK") && all.ends_with("{\"ok\": true}"), "HTTP/1.0 : réponse puis fermeture");
}

#[test]
fn flux_d_images() {
    let port = start();
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(b"GET /cam/0-2/flux HTTP/1.1\r\n\r\n").unwrap();
    let mut all = Vec::new();
    s.read_to_end(&mut all).unwrap();
    let text = String::from_utf8_lossy(&all);
    assert!(text.starts_with("HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=frame\r\n"));
    assert_eq!(text.matches("--frame\r\nContent-Type: image/jpeg\r\nContent-Length: 5\r\n\r\n").count(), 3);
    assert!(all.ends_with(&[0xFF, 0xD8, 3, 0xFF, 0xD9, b'\r', b'\n']));
}
