//! Le client MQTT face à un faux courtier qui vérifie les octets reçus (norme MQTT 3.1.1).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::Duration;
use vision::mqtt::*;

fn opts(port: u16) -> Options {
    Options {
        host: "127.0.0.1".into(),
        port,
        client_id: "essai".into(),
        keepalive: 2,
        will: Some(Message::new("thibsdarts/cam/status", "offline", 1, true)),
        subscriptions: vec![("thibsdarts/hub/state".into(), 1), ("thibsdarts/projector/light".into(), 0)],
    }
}

/// Lit un paquet côté courtier.
fn read(s: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut b = [0u8; 1];
    s.read_exact(&mut b).unwrap();
    let first = b[0];
    let (mut len, mut shift) = (0usize, 0);
    loop {
        s.read_exact(&mut b).unwrap();
        len |= ((b[0] & 0x7f) as usize) << shift;
        shift += 7;
        if b[0] & 0x80 == 0 {
            break;
        }
    }
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).unwrap();
    (first, body)
}

#[test]
fn paquets_conformes() {
    // Exemples écrits à la main d'après la norme.
    let o = opts(1883);
    let c = connect_packet(&o);
    let want: Vec<u8> = [
        &[0x10, 49, 0, 4][..],
        b"MQTT",
        &[4, 0x02 | 0x04 | 0x08 | 0x20, 0, 2, 0, 5],
        b"essai",
        &[0, 21],
        b"thibsdarts/cam/status",
        &[0, 7],
        b"offline",
    ]
    .concat();
    assert_eq!(c, want);
    assert_eq!(publish_packet(&Message::new("a/b", "hi", 0, false), 0, false), [0x30, 7, 0, 3, b'a', b'/', b'b', b'h', b'i']);
    assert_eq!(publish_packet(&Message::new("a/b", "hi", 1, true), 258, true), [0x3B, 9, 0, 3, b'a', b'/', b'b', 1, 2, b'h', b'i']);
    assert_eq!(subscribe_packet(7, &[("x".into(), 1)]), [0x82, 6, 0, 7, 0, 1, b'x', 1]);
    // Longueur sur plusieurs octets : 200 octets de contenu.
    let big = publish_packet(&Message::new("t", vec![0u8; 200], 0, false), 0, false);
    assert_eq!(&big[..3], &[0x30, 0xCB, 0x01]);
    let (m, id) = parse_publish(0x3B, &[0, 3, b'a', b'/', b'b', 1, 2, b'h', b'i']).unwrap();
    assert_eq!((m.topic.as_str(), m.payload.as_slice(), m.qos, m.retain, id), ("a/b", &b"hi"[..], 1, true, Some(258)));
    assert!(parse_publish(0x30, &[0, 9, b'a']).is_none());
}

#[test]
fn session_avec_un_faux_courtier() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (got_tx, got_rx) = mpsc::channel::<Message>();
    let (conn_tx, conn_rx) = mpsc::channel::<()>();
    let client = Client::start(
        opts(port),
        move |c| {
            c.publish("thibsdarts/cam/status", "online", 1, true);
            let _ = conn_tx.send(());
        },
        move |_, m| {
            let _ = got_tx.send(m);
        },
    );
    // Publié avant la connexion, en qualité 1 : doit arriver quand même.
    client.publish("thibsdarts/cam/dart", "T20", 1, false);

    // Première connexion : le courtier accepte, reçoit l'abonnement, le message en attente et le statut.
    let (mut s, _) = listener.accept().unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let (first, body) = read(&mut s);
    assert_eq!(first, 0x10);
    assert_eq!(&body[..7], &[0, 4, b'M', b'Q', b'T', b'T', 4]);
    s.write_all(&[0x20, 2, 0, 0]).unwrap();
    let (first, body) = read(&mut s);
    assert_eq!(first, 0x82, "abonnement");
    assert!(body.windows(20).any(|w| w == b"thibsdarts/hub/state"));
    s.write_all(&[0x90, 4, body[0], body[1], 1, 0]).unwrap();
    let mut seen = Vec::new();
    for _ in 0..2 {
        let (first, body) = read(&mut s);
        let (m, id) = parse_publish(first, &body).unwrap();
        seen.push((m.topic.clone(), String::from_utf8(m.payload.clone()).unwrap(), first & 0x08 != 0, id.unwrap()));
    }
    conn_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(seen[0].0, "thibsdarts/cam/dart");
    assert!(seen[0].2, "le message d'avant la connexion part comme un renvoi");
    assert_eq!((seen[1].0.as_str(), seen[1].1.as_str()), ("thibsdarts/cam/status", "online"));
    // Accusé du statut seulement : la fléchette reste à renvoyer.
    let mut ack = vec![0x40, 2];
    ack.extend_from_slice(&seen[1].3.to_be_bytes());
    s.write_all(&ack).unwrap();

    // Le courtier envoie un message de qualité 1 : le client le remet et en accuse réception.
    s.write_all(&publish_packet(&Message::new("thibsdarts/hub/state", "{\"playing\":true}", 1, false), 77, false)).unwrap();
    let m = got_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!((m.topic.as_str(), m.payload.as_slice()), ("thibsdarts/hub/state", &b"{\"playing\":true}"[..]));
    let mut saw_ack = false;
    let mut saw_ping = false;
    // Sans trafic, un ping part avant la fin du délai (2 s ici).
    for _ in 0..3 {
        let (first, body) = read(&mut s);
        match first {
            0x40 => {
                assert_eq!(body, [0, 77]);
                saw_ack = true;
            }
            0xC0 => {
                s.write_all(&[0xD0, 0]).unwrap();
                saw_ping = true;
            }
            other => panic!("paquet inattendu {other:#x}"),
        }
        if saw_ack && saw_ping {
            break;
        }
    }
    assert!(saw_ack && saw_ping);

    // Coupure : le client se reconnecte seul et renvoie la fléchette restée sans accusé.
    drop(s);
    let (mut s, _) = listener.accept().unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert_eq!(read(&mut s).0, 0x10);
    s.write_all(&[0x20, 2, 0, 0]).unwrap();
    assert_eq!(read(&mut s).0, 0x82);
    let (first, body) = read(&mut s);
    let (m, id) = parse_publish(first, &body).unwrap();
    assert_eq!((m.topic.as_str(), m.payload.as_slice(), id), ("thibsdarts/cam/dart", &b"T20"[..], Some(seen[0].3)));
    assert!(first & 0x08 != 0);
    conn_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(client.connected());
    client.stop();
}
