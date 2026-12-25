//! Service caméras de ThibsDarts : `dartos-vision`. Remplace `cam/vision/server.py`, avec les
//! mêmes réglages (variables d'environnement), les mêmes fichiers de données et les mêmes adresses.
//!
//! `DARTOS_FAKE_CAMS=<dossier>` : pas de caméra USB, un sous-dossier d'images JPEG par caméra
//! (essais sur une machine de développement).

use std::sync::Arc;
use vision::app::{App, Settings};
use vision::camera::{Backend, Folders};
use vision::mqtt::{Client, Message, Options};
use vision::projector::{self, Projector};
use vision::{debugmode, http, service};

fn backend() -> Arc<dyn Backend> {
    if let Ok(dir) = std::env::var("DARTOS_FAKE_CAMS") {
        return Arc::new(Folders(dir.into()));
    }
    #[cfg(target_os = "linux")]
    return Arc::new(vision::camera::Usb);
    #[cfg(not(target_os = "linux"))]
    Arc::new(Folders("/nonexistent".into()))
}

fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

/// Premier passage du système (OS, paquets, services) sur un Pi dont thibsdarts-update est trop
/// ancien pour connaître system/apply. Un thibsdarts-update récent s'en charge tout seul.
fn system_bootstrap(app: Arc<App>) {
    std::thread::sleep(std::time::Duration::from_secs(60)); // laisse l'ancien thibsdarts-update finir son contrôle de santé
    let pkg = "/opt/thibsdarts/system";
    loop {
        let want = read(&format!("{pkg}/ID"));
        let updater = read("/usr/local/sbin/thibsdarts-update").unwrap_or_default();
        if app.settings.dry_power
            || want.is_none()
            || want == read("/etc/thibsdarts/system-id")
            || updater.contains("system/apply")
            || std::path::Path::new("/data/system/pending").exists()
        {
            return;
        }
        if !app.engine().playing {
            println!("système pas encore installé : system/apply");
            let _ = std::process::Command::new("sudo")
                .args(["-n", "systemd-run", "--collect", "--unit=thibsdarts-system-now", &format!("{pkg}/apply"), "--reboot"])
                .spawn();
            return;
        }
        std::thread::sleep(std::time::Duration::from_secs(600));
    }
}

fn main() -> std::io::Result<()> {
    let settings = Settings::from_env();
    let (host, port, http_port) = (settings.mqtt.0.clone(), settings.mqtt.1, settings.port);
    let projector_port: u16 = std::env::var("PROJECTOR_HTTP_PORT").ok().and_then(|v| v.parse().ok()).unwrap_or(8082);
    let app = App::start(settings, backend())?;
    let subscriptions = [
        (service::CMD_TOPIC, 1),
        (service::STATE_TOPIC, 1),
        (service::TURN_TOPIC, 1),
        (service::LIGHT_TOPIC, 0),
        (debugmode::SET_TOPIC, 1),
        (debugmode::MARK_TOPIC, 1),
        (debugmode::TRUTH_TOPIC, 1),
    ];
    let options = Options {
        host,
        port,
        client_id: format!("dartos-cam-vision-{}", &service::new_id()[..6]),
        keepalive: 30,
        // Si le service disparaît, le hub le voit hors ligne.
        will: Some(Message::new(service::STATUS_TOPIC, app.status("offline"), 1, true)),
        subscriptions: subscriptions.iter().map(|(t, q)| (t.to_string(), *q)).collect(),
    };
    let (a, b) = (app.clone(), app.clone());
    let client = Client::start(
        options,
        move |c| {
            for m in a.hello() {
                c.publish(&m.topic, m.payload, m.qos, m.retain);
            }
        },
        move |_, m| b.on_message(&m),
    );
    let _ = app.out.set(Box::new(move |m: Message| client.publish(&m.topic, m.payload, m.qos, m.retain)));
    // Le vidéoprojecteur tourne dans le même service, comme dans la version Python.
    let projector = Projector::open(&app.settings.data_dir);
    let _ = app.projector.set(projector.clone());
    let p = projector.clone();
    let light = Client::start(
        Options {
            host: app.settings.mqtt.0.clone(),
            port: app.settings.mqtt.1,
            client_id: format!("dartos-cam-projector-{}", &service::new_id()[..6]),
            keepalive: 30,
            will: None,
            subscriptions: projector::TOPICS.iter().map(|t| (t.0.to_string(), 1)).collect(),
        },
        |_| {},
        move |_, m| p.on_message(&m),
    );
    let _ = projector.out.set(Box::new(move |m: Message| light.publish(&m.topic, m.payload, m.qos, m.retain)));
    let listener = std::net::TcpListener::bind(("0.0.0.0", projector_port))?;
    println!("projecteur sur le port {projector_port}");
    std::thread::Builder::new().name("projecteur".into()).spawn(move || http::serve(listener, move |req, reply| projector.handle(req, reply)))?;
    let a = app.clone();
    std::thread::spawn(move || system_bootstrap(a));
    let listener = std::net::TcpListener::bind(("0.0.0.0", http_port))?;
    println!("aperçu caméras sur {}", app.base_url());
    http::serve(listener, move |req, reply| app.handle(req, reply));
    Ok(())
}
