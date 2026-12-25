//! Client MQTT 3.1.1, juste ce qu'il faut pour parler au hub : connexion avec message de
//! disparition (« offline »), abonnements, publication (qualité 0 ou 1, message retenu ou non),
//! reconnexion automatique. Remplace paho-mqtt de la version Python.
//!
//! Un seul fil lit la connexion. Les publications partent du fil appelant. Un message de qualité 1
//! est gardé jusqu'à son accusé de réception et renvoyé après une reconnexion.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Message reçu ou à envoyer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub topic: String,
    pub payload: Vec<u8>,
    pub qos: u8,
    pub retain: bool,
}

impl Message {
    pub fn new(topic: &str, payload: impl Into<Vec<u8>>, qos: u8, retain: bool) -> Self {
        Self { topic: topic.into(), payload: payload.into(), qos: qos.min(1), retain }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub host: String,
    pub port: u16,
    pub client_id: String,
    /// Secondes sans trafic avant un ping ; le courtier coupe après une fois et demie ce délai.
    pub keepalive: u16,
    /// Publié par le courtier si la connexion tombe sans prévenir.
    pub will: Option<Message>,
    /// (sujet, qualité) : réabonné à chaque connexion.
    pub subscriptions: Vec<(String, u8)>,
}

/// Messages de qualité 1 gardés au plus en attente (hors ligne ou sans accusé).
const MAX_PENDING: usize = 200;

fn put_len(out: &mut Vec<u8>, mut n: usize) {
    loop {
        let b = (n % 128) as u8;
        n /= 128;
        out.push(if n > 0 { b | 0x80 } else { b });
        if n == 0 {
            break;
        }
    }
}

fn put_str(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(&(s.len().min(65535) as u16).to_be_bytes());
    out.extend_from_slice(&s[..s.len().min(65535)]);
}

fn packet(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut p = vec![kind];
    put_len(&mut p, body.len());
    p.extend_from_slice(body);
    p
}

/// Paquet CONNECT (session neuve).
pub fn connect_packet(o: &Options) -> Vec<u8> {
    let mut b = Vec::new();
    put_str(&mut b, b"MQTT");
    b.push(4);
    let mut flags = 0x02;
    if let Some(w) = &o.will {
        flags |= 0x04 | (w.qos << 3) | if w.retain { 0x20 } else { 0 };
    }
    b.push(flags);
    b.extend_from_slice(&o.keepalive.to_be_bytes());
    put_str(&mut b, o.client_id.as_bytes());
    if let Some(w) = &o.will {
        put_str(&mut b, w.topic.as_bytes());
        put_str(&mut b, &w.payload);
    }
    packet(0x10, &b)
}

/// Paquet PUBLISH. `id` : numéro du message (qualité 1) ; `dup` : renvoi.
pub fn publish_packet(m: &Message, id: u16, dup: bool) -> Vec<u8> {
    let mut b = Vec::new();
    put_str(&mut b, m.topic.as_bytes());
    if m.qos > 0 {
        b.extend_from_slice(&id.to_be_bytes());
    }
    b.extend_from_slice(&m.payload);
    packet(0x30 | (dup as u8) << 3 | m.qos << 1 | m.retain as u8, &b)
}

pub fn subscribe_packet(id: u16, subs: &[(String, u8)]) -> Vec<u8> {
    let mut b = id.to_be_bytes().to_vec();
    for (t, q) in subs {
        put_str(&mut b, t.as_bytes());
        b.push((*q).min(1));
    }
    packet(0x82, &b)
}

/// Lit un paquet entier : (premier octet, corps). `Ok(None)` : rien reçu avant le délai de lecture.
fn read_packet(s: &mut TcpStream) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut first = [0u8; 1];
    match s.read(&mut first) {
        Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
        Ok(_) => {}
        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => return Ok(None),
        Err(e) => return Err(e),
    }
    // Le début est arrivé : la suite est lue jusqu'au bout, même si elle tarde un peu.
    let read_all = |s: &mut TcpStream, buf: &mut [u8]| -> std::io::Result<()> {
        let (mut got, start) = (0, Instant::now());
        while got < buf.len() {
            match s.read(&mut buf[got..]) {
                Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => got += n,
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    if start.elapsed() > Duration::from_secs(20) {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    };
    let (mut len, mut shift) = (0usize, 0);
    loop {
        let mut b = [0u8; 1];
        read_all(s, &mut b)?;
        len |= ((b[0] & 0x7f) as usize) << shift;
        if b[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 21 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
    }
    let mut body = vec![0u8; len];
    read_all(s, &mut body)?;
    Ok(Some((first[0], body)))
}

/// Découpe un PUBLISH reçu : (message, numéro si qualité 1 ou 2).
pub fn parse_publish(first: u8, body: &[u8]) -> Option<(Message, Option<u16>)> {
    let tl = u16::from_be_bytes([*body.first()?, *body.get(1)?]) as usize;
    let topic = String::from_utf8(body.get(2..2 + tl)?.to_vec()).ok()?;
    let qos = (first >> 1) & 3;
    let (id, at) = if qos > 0 { (Some(u16::from_be_bytes([*body.get(2 + tl)?, *body.get(3 + tl)?])), 4 + tl) } else { (None, 2 + tl) };
    Some((Message { topic, payload: body.get(at..)?.to_vec(), qos, retain: first & 1 == 1 }, id))
}

#[derive(Default)]
struct Shared {
    /// Connexion ouverte et acceptée par le courtier.
    stream: Option<TcpStream>,
    /// Messages de qualité 1 sans accusé de réception : (numéro, message).
    pending: VecDeque<(u16, Message)>,
    next_id: u16,
    stop: bool,
    last_sent: Option<Instant>,
}

impl Shared {
    fn send(&mut self, bytes: &[u8]) -> bool {
        let ok = self.stream.as_mut().is_some_and(|s| s.write_all(bytes).is_ok());
        if ok {
            self.last_sent = Some(Instant::now());
        } else {
            // La lecture verra la coupure et relancera la connexion.
            if let Some(s) = self.stream.take() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
        ok
    }

    fn new_id(&mut self) -> u16 {
        self.next_id = if self.next_id == u16::MAX { 1 } else { self.next_id + 1 };
        self.next_id
    }
}

/// Poignée pour publier, à partager entre les fils.
#[derive(Clone)]
pub struct Client {
    shared: Arc<Mutex<Shared>>,
}

impl Client {
    /// Lance la connexion dans un fil à part. `on_connect` est appelé à chaque connexion réussie
    /// (pour publier le statut), `on_message` à chaque message reçu.
    pub fn start(opts: Options, mut on_connect: impl FnMut(&Client) + Send + 'static, mut on_message: impl FnMut(&Client, Message) + Send + 'static) -> Client {
        let client = Client { shared: Arc::new(Mutex::new(Shared::default())) };
        let me = client.clone();
        std::thread::Builder::new()
            .name("mqtt".into())
            .spawn(move || {
                // Délai entre deux essais : 1 s, puis le double à chaque échec, 30 s au plus.
                let mut delay = Duration::from_secs(1);
                loop {
                    if me.shared.lock().unwrap().stop {
                        return;
                    }
                    let began = Instant::now();
                    let _ = me.session(&opts, &mut on_connect, &mut on_message);
                    me.shared.lock().unwrap().stream = None;
                    if me.shared.lock().unwrap().stop {
                        return;
                    }
                    if began.elapsed() > Duration::from_secs(60) {
                        delay = Duration::from_secs(1);
                    }
                    std::thread::sleep(delay);
                    delay = (delay * 2).min(Duration::from_secs(30));
                }
            })
            .expect("fil mqtt");
        client
    }

    pub fn connected(&self) -> bool {
        self.shared.lock().unwrap().stream.is_some()
    }

    /// Publie. Qualité 1 : gardé jusqu'à l'accusé de réception, même hors ligne. Qualité 0 : perdu si hors ligne.
    pub fn publish(&self, topic: &str, payload: impl Into<Vec<u8>>, qos: u8, retain: bool) {
        let m = Message::new(topic, payload, qos, retain);
        let mut s = self.shared.lock().unwrap();
        if m.qos == 0 {
            s.send(&publish_packet(&m, 0, false));
            return;
        }
        let id = s.new_id();
        s.send(&publish_packet(&m, id, false));
        if s.pending.len() >= MAX_PENDING {
            s.pending.pop_front();
        }
        s.pending.push_back((id, m));
    }

    /// Ferme proprement (le message de disparition n'est alors pas publié par le courtier).
    pub fn stop(&self) {
        let mut s = self.shared.lock().unwrap();
        s.stop = true;
        s.send(&[0xE0, 0x00]);
        if let Some(st) = s.stream.take() {
            let _ = st.shutdown(std::net::Shutdown::Both);
        }
    }

    fn session(&self, o: &Options, on_connect: &mut dyn FnMut(&Client), on_message: &mut dyn FnMut(&Client, Message)) -> std::io::Result<()> {
        let addr = (o.host.as_str(), o.port).to_socket_addrs()?.next().ok_or(std::io::ErrorKind::NotFound)?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10))?;
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.write_all(&connect_packet(o))?;
        match read_packet(&mut stream)? {
            Some((0x20, body)) if body.get(1) == Some(&0) => {}
            _ => return Err(std::io::ErrorKind::ConnectionRefused.into()),
        }
        // La lecture se réveille assez souvent pour envoyer le ping à temps.
        let tick = Duration::from_secs((o.keepalive as u64 / 4).clamp(1, 15));
        stream.set_read_timeout(Some(tick))?;
        {
            let mut s = self.shared.lock().unwrap();
            s.stream = Some(stream.try_clone()?);
            s.last_sent = Some(Instant::now());
            if !o.subscriptions.is_empty() {
                let id = s.new_id();
                s.send(&subscribe_packet(id, &o.subscriptions));
            }
            // Messages restés sans accusé : renvoyés, marqués comme renvois.
            let again: Vec<Vec<u8>> = s.pending.iter().map(|(id, m)| publish_packet(m, *id, true)).collect();
            for p in again {
                s.send(&p);
            }
        }
        on_connect(self);
        let mut last_seen = Instant::now();
        let keep = Duration::from_secs(o.keepalive.max(1) as u64);
        loop {
            match read_packet(&mut stream)? {
                Some((first, body)) => {
                    last_seen = Instant::now();
                    match first >> 4 {
                        3 => {
                            if let Some((m, id)) = parse_publish(first, &body) {
                                if let Some(id) = id {
                                    let mut ack = vec![0x40, 0x02];
                                    ack.extend_from_slice(&id.to_be_bytes());
                                    self.shared.lock().unwrap().send(&ack);
                                }
                                on_message(self, m);
                            }
                        }
                        4 if body.len() >= 2 => {
                            let id = u16::from_be_bytes([body[0], body[1]]);
                            self.shared.lock().unwrap().pending.retain(|(i, _)| *i != id);
                        }
                        _ => {} // SUBACK, PINGRESP
                    }
                }
                None => {
                    if last_seen.elapsed() > keep + keep / 2 {
                        return Err(std::io::ErrorKind::TimedOut.into());
                    }
                }
            }
            let mut s = self.shared.lock().unwrap();
            if s.stop || s.stream.is_none() {
                return Ok(());
            }
            if s.last_sent.is_none_or(|t| t.elapsed() >= keep / 2) {
                s.send(&[0xC0, 0x00]);
            }
        }
    }
}
