//! Le service entier, avec de fausses caméras : pages et images sur HTTP, noms des caméras,
//! calibration, messages pour le hub, et une fléchette suivie de bout en bout.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vision::app::{App, Settings};
use vision::camera::{Backend, Source};
use vision::json::Json;
use vision::mqtt::Message;

/// Fausses caméras : chaque prise rend en boucle l'image qu'on lui donne, 200 fois par seconde.
#[derive(Default, Clone)]
struct Script(Arc<Mutex<BTreeMap<String, Arc<Vec<u8>>>>>);

impl Script {
    fn set(&self, id: &str, jpeg: &Arc<Vec<u8>>) {
        self.0.lock().unwrap().insert(id.into(), jpeg.clone());
    }
    fn unplug(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }
}

impl Backend for Script {
    fn list(&self) -> Vec<(String, String)> {
        self.0.lock().unwrap().keys().map(|k| (k.clone(), k.clone())).collect()
    }
    fn plugged(&self, path: &str) -> bool {
        self.0.lock().unwrap().contains_key(path)
    }
    fn open(&self, path: &str) -> std::io::Result<Box<dyn Source>> {
        struct S(Script, String);
        impl Source for S {
            fn next(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
                std::thread::sleep(Duration::from_millis(5));
                let frame = self.0 .0.lock().unwrap().get(&self.1).cloned().ok_or_else(|| std::io::Error::other("débranchée"))?;
                out.clear();
                out.extend_from_slice(&frame);
                Ok(())
            }
        }
        Ok(Box::new(S(self.clone(), path.into())))
    }
}

struct Service {
    app: Arc<App>,
    port: u16,
    sent: Arc<Mutex<Vec<Message>>>,
    data: PathBuf,
}

impl Drop for Service {
    fn drop(&mut self) {
        self.app.stop();
        self.app.engine().debug.flush();
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

fn start(name: &str, cams: &Script) -> Service {
    let data = std::env::temp_dir().join(format!("vision-app-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let settings = Settings { data_dir: data.clone(), port, version: "v-essai".into(), mqtt: ("127.0.0.1".into(), 1883), detect_fps: 30.0, dry_power: true };
    let app = App::start(settings, Arc::new(cams.clone())).unwrap();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let sink = sent.clone();
    let _ = app.out.set(Box::new(move |m| sink.lock().unwrap().push(m)));
    let a = app.clone();
    std::thread::spawn(move || vision::http::serve(listener, move |req, reply| a.handle(req, reply)));
    Service { app, port, sent, data }
}

impl Service {
    fn http(&self, method: &str, path: &str, body: Option<&str>) -> (u16, Vec<u8>) {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let body = body.unwrap_or("");
        write!(s, "{method} {path} HTTP/1.1\r\nHost: cam\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut all = Vec::new();
        s.read_to_end(&mut all).unwrap();
        let cut = all.windows(4).position(|w| w == b"\r\n\r\n").expect("en-têtes");
        let code = std::str::from_utf8(&all[9..12]).unwrap().parse().unwrap();
        (code, all[cut + 4..].to_vec())
    }
    fn get(&self, path: &str) -> Json {
        let (code, body) = self.http("GET", path, None);
        assert_eq!(code, 200, "{path} : {}", String::from_utf8_lossy(&body));
        Json::parse(std::str::from_utf8(&body).unwrap()).unwrap_or_else(|| panic!("{path} : pas du JSON"))
    }
    fn post(&self, path: &str, body: &str) -> (u16, Json) {
        let (code, out) = self.http("POST", path, Some(body));
        (code, Json::parse(std::str::from_utf8(&out).unwrap()).unwrap_or(Json::Null))
    }
    fn image(&self, path: &str) -> (Vec<u8>, usize, usize) {
        let (code, body) = self.http("GET", path, None);
        assert_eq!(code, 200, "{path} : {}", String::from_utf8_lossy(&body));
        let f = dartjpeg::Frame::parse(&body).unwrap_or_else(|e| panic!("{path} : {e:?}"));
        let size = (f.width(), f.height());
        (body, size.0, size.1)
    }
    /// Messages envoyés au hub sur ce sujet depuis le dernier appel.
    fn took(&self, topic: &str) -> Vec<Json> {
        let mut all = self.sent.lock().unwrap();
        let (mine, rest): (Vec<Message>, Vec<Message>) = all.drain(..).partition(|m| m.topic == topic);
        *all = rest;
        mine.iter().map(|m| Json::parse(std::str::from_utf8(&m.payload).unwrap()).unwrap()).collect()
    }
}

fn wait(what: &str, secs: f64, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed().as_secs_f64() < secs, "trop long : {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn text(j: &Json, k: &str) -> String {
    match j.get(k) {
        Some(Json::Str(s)) => s.clone(),
        other => panic!("{k} : {other:?} dans {j:?}"),
    }
}

fn flag(j: &Json, k: &str) -> bool {
    j.get(k) == Some(&Json::Bool(true))
}

fn cams_of(j: &Json) -> Vec<Json> {
    j.get("cams").and_then(Json::arr).unwrap().to_vec()
}

/// Vue de synthèse 1280x720 propre à une caméra : des formes au hasard.
fn scene(seed: u32) -> Arc<Vec<u8>> {
    let mut s = seed.wrapping_mul(2654435761).wrapping_add(7);
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        s
    };
    let (w, h) = (1280usize, 720usize);
    let mut px = vec![90u8; w * h];
    for _ in 0..16 {
        let (cx, cy, r, v) = ((rnd() % 1280) as i32, (rnd() % 720) as i32, (rnd() % 120 + 30) as i32, (rnd() % 200 + 20) as u8);
        let bar = rnd() % 2 == 0;
        for y in (cy - r).max(0)..(cy + r).min(h as i32) {
            for x in (cx - r * 2).max(0)..(cx + r * 2).min(w as i32) {
                if if bar { (y - cy).abs() < r / 4 } else { (x - cx).pow(2) + (y - cy).pow(2) < r * r } {
                    px[y as usize * w + x as usize] = v;
                }
            }
        }
    }
    let mut jpg = Vec::new();
    dartjpeg::encode_gray(&px, w, h, 85, &mut jpg);
    Arc::new(jpg)
}

#[test]
fn service_complet() {
    let cams = Script::default();
    let views = [scene(1), scene(2), scene(3)];
    for (i, v) in views.iter().enumerate() {
        cams.set(&format!("0-{}", i + 1), v);
    }
    let svc = start("pages", &cams);
    // La page de calibration, la même que celle de la version Python.
    let (code, page) = svc.http("GET", "/calib", None);
    assert!(code == 200 && page == std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vision/calib.html")).unwrap());
    assert_eq!(svc.http("GET", "/", None).1, page);
    assert_eq!(svc.http("GET", "/nimporte", None).0, 404);
    // Trois caméras branchées, pas encore nommées.
    wait("caméras vues", 5.0, || cams_of(&svc.get("/status")).len() == 3);
    let st = svc.get("/status");
    assert_eq!(text(&st, "version"), "v-essai");
    assert_eq!(st.get("presets").unwrap().compact(), "[\"Bas\", \"Haut gauche\", \"Haut droite\"]");
    assert_eq!(st.get("known").unwrap().compact(), "[]");
    assert!(cams_of(&st).iter().all(|c| !flag(c, "recognized") && !flag(c, "calibrated") && c.get("label") == Some(&Json::Null)));
    assert_eq!(svc.get("/detect").get("mode"), Some(&Json::Str("sim".into())));
    // On les nomme : chacune garde son nom d'après ce qu'elle voit.
    for (i, name) in ["Bas", "Haut gauche", "Haut droite"].iter().enumerate() {
        let (code, c) = svc.post(&format!("/cam/0-{}/name", i + 1), &format!("{{\"name\": \" {name} \"}}"));
        assert_eq!((code, text(&c, "label")), (200, name.to_string()), "{c:?}");
        assert!(flag(&c, "recognized") && flag(&c, "online") && c.get("match").and_then(Json::num).unwrap() >= 45.0);
    }
    assert_eq!(svc.post("/cam/9-9/name", "{}").0, 404);
    assert_eq!(svc.post("/cam/0-1/name", "pas du json").0, 400);
    let st = svc.get("/status");
    assert_eq!(st.get("known").unwrap().compact(), "[\"Bas\", \"Haut gauche\", \"Haut droite\"]");
    assert!(svc.data.join("cameras/ref-haut-droite.png").is_file() && svc.data.join("cameras.json").is_file());
    // Aperçu et image entière : l'image de la caméra, telle quelle.
    let (jpg, w, h) = svc.image("/cam/0-2.jpg");
    assert!((w, h) == (1280, 720) && jpg == **views[1]);
    assert_eq!(svc.image("/cam/0-2/full.jpg").0, **views[1]);
    assert_eq!(svc.image("/cam/0-2/calib.jpg").0, **views[1], "pas encore calibrée : pas de repères");
    assert_eq!(svc.http("GET", "/cam/9-9.jpg", None).0, 404);
    // Le flux de l'aperçu : des images JPEG à la suite.
    let mut s = std::net::TcpStream::connect(("127.0.0.1", svc.port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(s, "GET /cam/0-3.mjpg HTTP/1.1\r\nHost: cam\r\n\r\n").unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 65536];
    while got.len() < views[2].len() * 2 + 600 {
        let n = s.read(&mut buf).unwrap();
        assert!(n > 0, "flux coupé");
        got.extend_from_slice(&buf[..n]);
    }
    drop(s);
    let head = String::from_utf8_lossy(&got[..300]).to_string();
    assert!(head.contains("multipart/x-mixed-replace; boundary=frame") && head.contains(&format!("Content-Length: {}", views[2].len())), "{head}");
    assert!(got.windows(views[2].len()).filter(|w| *w == &views[2][..]).count() >= 2);
    // Calibration : 5 points cliqués sur une cible vue de face (2 pixels par mm).
    let pt = |r: f64, a: f64| format!("[{}, {}]", 640.0 + 2.0 * r * a.to_radians().sin(), 360.0 - 2.0 * r * a.to_radians().cos());
    let points = format!("[{}, {}, {}, {}, {}]", pt(0.0, 0.0), pt(170.0, 9.0), pt(170.0, 99.0), pt(170.0, 189.0), pt(170.0, 279.0));
    assert_eq!(svc.post("/cam/0-1/calib", "{\"points\": [[1, 2], [3, 4]]}").0, 400);
    let (code, c) = svc.post("/cam/0-1/calib", &format!("{{\"points\": {points}}}"));
    assert_eq!(code, 200, "{c:?}");
    assert!(flag(&c, "calibrated") && c.get("error_px").and_then(Json::num).unwrap() < 1.0, "{c:?}");
    assert_eq!(c.get("calib").and_then(|k| k.get("points")).and_then(Json::arr).unwrap().len(), 5);
    assert_eq!(c.get("calib").and_then(|k| k.get("size")).unwrap().compact(), "[1280, 720]");
    assert!(std::fs::read_to_string(svc.data.join("calibration.json")).unwrap().contains("\"Bas\""));
    let (drawn, w, h) = svc.image("/cam/0-1/calib.jpg");
    assert!((w, h) == (1280, 720) && drawn != **views[0], "cible dessinée sur l'image");
    let d = svc.get("/detect");
    assert_eq!((text(&d, "mode"), flag(&d, "detecting"), flag(&d, "playing")), ("vision".into(), false, false));
    assert_eq!(d.get("points").and_then(Json::arr).unwrap().len(), 17);
    assert_eq!(d.get("points").unwrap().arr().unwrap()[6], Json::Str("extérieur du triple entre 20 et 1".into()));
    assert_eq!(d.get("spec").unwrap().arr().unwrap()[5].compact(), "[\"double_in\", 9]");
    assert_eq!(d.get("legacy").and_then(Json::arr).unwrap().len(), 5);
    assert_eq!(d.get("rings_standard").unwrap().compact(), "{\"double_in\": 162, \"triple_out\": 107, \"triple_in\": 99}");
    // Mode test de la page : détection active sans partie.
    let (_, d) = svc.post("/detect", "{\"test\": true}");
    assert!(flag(&d, "detecting") && d.get("test").and_then(Json::num).unwrap() >= 598.0);
    let (_, d) = svc.post("/detect", "{\"test\": false}");
    assert!(!flag(&d, "detecting"));
    // Ce que le hub reçoit : statut retenu, avec le nom de chaque prise.
    let last = svc.took("thibsdarts/cam/status").pop().expect("statut publié");
    assert_eq!((text(&last, "state"), text(&last, "mode"), text(&last, "version")), ("online".into(), "vision".into(), "v-essai".into()));
    assert_eq!(last.get("cams").unwrap().compact(), "{\"0-1\": \"Bas\", \"0-2\": \"Haut gauche\", \"0-3\": \"Haut droite\"}");
    assert!(text(&last, "preview").starts_with("http://") && text(&last, "preview").ends_with(&format!(":{}", svc.port)));
    assert!(svc.sent.lock().unwrap().iter().all(|m| m.topic != "thibsdarts/cam/status" || (m.retain && m.qos == 1)));
    let hello = svc.app.hello();
    assert_eq!((hello[0].topic.as_str(), hello[1].topic.as_str(), hello[1].retain), ("thibsdarts/cam/status", "thibsdarts/debug/state", true));
    // Le hub annonce une partie, puis demande d'éteindre (essai : rien ne s'éteint).
    svc.app.on_message(&Message::new("thibsdarts/hub/state", "{\"playing\": true}", 1, false));
    assert!(flag(&svc.took("thibsdarts/cam/status").pop().unwrap(), "detecting"));
    svc.app.on_message(&Message::new("thibsdarts/hub/state", "{\"playing\": false}", 1, false));
    svc.app.on_message(&Message::new("thibsdarts/cam/cmd", "{\"action\": \"poweroff\"}", 1, true));
    assert!(svc.took("thibsdarts/cam/status").iter().all(|m| text(m, "state") == "online"), "demande retenue ignorée");
    svc.app.on_message(&Message::new("thibsdarts/cam/cmd", "{\"action\": \"poweroff\"}", 1, false));
    assert_eq!(text(&svc.took("thibsdarts/cam/status").pop().unwrap(), "state"), "offline");
    // Caméras rebranchées sur d'autres prises, dans le désordre : chacune retrouve son nom.
    for i in 1..=3 {
        cams.unplug(&format!("0-{i}"));
    }
    wait("caméras débranchées", 5.0, || {
        svc.app.scan();
        cams_of(&svc.get("/status")).is_empty()
    });
    for (id, v) in [("1-1", 2), ("1-2", 0), ("1-3", 1)] {
        cams.set(id, &views[v]);
    }
    svc.app.scan();
    wait("caméras reconnues", 8.0, || cams_of(&svc.get("/status")).iter().filter(|c| flag(c, "recognized")).count() == 3);
    let labels: Vec<String> = cams_of(&svc.get("/status")).iter().map(|c| text(c, "label")).collect();
    assert_eq!(labels, ["Haut droite", "Bas", "Haut gauche"]);
    let c = &cams_of(&svc.get("/detect"))[1];
    assert!(text(c, "id") == "1-2" && flag(c, "calibrated"), "la calibration suit le nom, pas la prise : {c:?}");
    // Nom oublié, calibration oubliée.
    assert_eq!(svc.post("/cam/1-2/calib", "{\"points\": []}").0, 200);
    assert_eq!(text(&svc.get("/detect"), "mode"), "sim");
    let (code, c) = svc.post("/cam/1-2/name", "{\"name\": \"\"}");
    assert!(code == 200 && c.get("label") == Some(&Json::Null));
    assert_eq!(svc.post("/cam/1-2/calib", &format!("{{\"points\": {points}}}")).0, 409, "une caméra sans nom ne se calibre pas");
    assert_eq!(svc.get("/status").get("known").unwrap().compact(), "[\"Haut gauche\", \"Haut droite\"]");
    // Rien à montrer tant qu'aucune fléchette n'est passée.
    assert_eq!(svc.get("/traces").compact(), "[]");
    assert_eq!(svc.get("/fantomes").compact(), "[]");
    assert_eq!(svc.http("GET", "/trace/00000000-0000-0000-0000-000000000000", None).0, 404);
    assert_eq!(svc.post("/trace/00000000-0000-0000-0000-000000000000/correct", "{\"number\": 20, \"multiplier\": 3}").0, 404);
    assert_eq!(svc.post("/trace/00000000-0000-0000-0000-000000000000/correct", "{\"number\": \"x\"}").0, 400);
    assert_eq!(svc.post("/trace/00000000-0000-0000-0000-000000000000/cancel", "{\"reason\": \"autre\"}").0, 400);
    assert!(svc.get("/learning").obj().is_some());
    assert_eq!(text(&svc.get("/lagtest"), "error"), "projecteur absent");
}

/// Une vraie partie, de la caméra au hub : la cible vide, une fléchette, puis le retrait.
/// Les images viennent des scènes de la version Python (`DARTIMG_PYTHON`), sinon le test est sauté.
#[test]
fn flechette_de_bout_en_bout() {
    let py = std::env::var("DARTIMG_PYTHON").unwrap_or_else(|_| "python3".into());
    let dir = std::env::temp_dir().join(format!("vision-app-scene-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference.py");
    let ran = std::process::Command::new(&py).arg(&script).arg(&dir).arg("app").output();
    if !ran.as_ref().is_ok_and(|o| o.status.success()) {
        eprintln!("pas de Python avec cv2 (DARTIMG_PYTHON) : test sauté");
        return;
    }
    let read = |name: &str| Arc::new(std::fs::read(dir.join(name)).unwrap());
    let empty: Vec<_> = (0..3).map(|i| read(&format!("app_vide_{i}.jpg"))).collect();
    let dart: Vec<_> = (0..3).map(|i| read(&format!("app_fleche_{i}.jpg"))).collect();
    let cases = std::fs::read_to_string(dir.join("cases.txt")).unwrap();
    let points: Vec<String> = cases
        .lines()
        .map(|l| {
            let v: Vec<&str> = l.split(' ').skip(1).collect();
            format!("[{}]", v.chunks(2).map(|p| format!("[{}, {}]", p[0], p[1])).collect::<Vec<_>>().join(", "))
        })
        .collect();
    let names = ["Bas", "Haut gauche", "Haut droite"];
    let ids = ["0-1", "0-2", "0-3"];
    let cams = Script::default();
    for i in 0..3 {
        cams.set(ids[i], &empty[i]);
    }
    let svc = start("partie", &cams);
    wait("caméras vues", 5.0, || cams_of(&svc.get("/status")).len() == 3);
    // Réglage comme sur la page : un nom et 17 points par caméra.
    for i in 0..3 {
        assert_eq!(svc.post(&format!("/cam/{}/name", ids[i]), &format!("{{\"name\": \"{}\"}}", names[i])).0, 200);
    }
    for i in 0..3 {
        let (code, c) = svc.post(&format!("/cam/{}/calib", ids[i]), &format!("{{\"points\": {}}}", points[i]));
        assert!(code == 200 && text(&c, "label") == names[i] && c.get("error_px").and_then(Json::num).unwrap() < 2.0, "{c:?}");
    }
    // Mode Debug allumé depuis le hub, puis la partie commence.
    svc.app.on_message(&Message::new("thibsdarts/debug/set", "{\"on\": true}", 1, false));
    assert_eq!(svc.took("thibsdarts/debug/state").pop().unwrap().compact(), "{\"on\": true, \"projector\": true}");
    svc.app.on_message(&Message::new("thibsdarts/hub/state", "{\"playing\": true}", 1, false));
    wait("détection prête", 5.0, || cams_of(&svc.get("/detect")).iter().all(|c| flag(c, "streaming") && c.get("fps").and_then(Json::num).unwrap() > 20.0));
    std::thread::sleep(Duration::from_millis(600));
    assert!(svc.took("thibsdarts/cam/dart").is_empty());
    // La fléchette arrive.
    let thrown = Instant::now();
    for i in 0..3 {
        cams.set(ids[i], &dart[i]);
    }
    let mut msg = None;
    wait("fléchette annoncée au hub", 5.0, || {
        msg = svc.took("thibsdarts/cam/dart").pop();
        msg.is_some()
    });
    let took = thrown.elapsed();
    let msg = msg.unwrap();
    let (x, y) = (msg.get("x").and_then(Json::num).unwrap(), msg.get("y").and_then(Json::num).unwrap());
    let want = svc.app.engine().segment(40.0, 60.0);
    assert!((x - 40.0).hypot(y - 60.0) < 3.0, "fléchette à ({x}, {y})");
    assert_eq!((text(&msg, "segment"), text(&msg, "source")), (want.clone(), "vision".into()));
    let id = text(&msg, "id");
    eprintln!("fléchette {want} annoncée au hub {} ms après son arrivée devant les caméras", took.as_millis());
    let d = svc.get("/detect");
    assert_eq!(d.get("darts").and_then(Json::num), Some(1.0));
    let ev = d.get("events").and_then(Json::arr).unwrap().last().unwrap().clone();
    assert_eq!((text(&ev, "type"), text(&ev, "id"), text(&ev, "segment")), ("dart".into(), id.clone(), want.clone()));
    // L'écran Corriger : la trace, ses images avec et sans repères.
    wait("trace écrite", 5.0, || svc.get("/traces").arr().is_some_and(|t| t.len() == 1));
    assert_eq!(text(&svc.get("/traces").arr().unwrap()[0], "id"), id);
    let t = svc.get(&format!("/trace/{id}"));
    assert_eq!(text(&t, "segment"), want);
    assert_eq!(t.get("cams").and_then(Json::obj).unwrap().iter().filter(|(_, c)| flag(c, "seen")).count(), 3);
    let (drawn, w, h) = svc.image(&format!("/trace/{id}/haut-gauche.jpg"));
    let (plain, ..) = svc.image(&format!("/trace/{id}/haut-gauche.jpg?overlay=0"));
    assert!((w, h) == (1280, 720) && drawn != plain);
    assert_eq!(plain, std::fs::read(svc.data.join("traces").join(&id).join("haut-gauche-apres.jpg")).unwrap());
    let (before, ..) = svc.image(&format!("/trace/{id}/bas.jpg?overlay=0&view=avant"));
    assert_eq!(before, std::fs::read(svc.data.join("traces").join(&id).join("bas-avant.jpg")).unwrap());
    let (_, w, h) = svc.image(&format!("/trace/{id}/bas.jpg?zoom=1"));
    assert_eq!((w, h), (960, 540));
    assert_eq!(svc.http("GET", &format!("/trace/{id}/inconnue.jpg"), None).0, 404);
    // Le mode Debug a gardé les photos de la fléchette, et le bouton Signaler celles du moment.
    let shot = svc.took("thibsdarts/debug/event").into_iter().find(|e| text(e, "kind") == "flechette").expect("capture de la fléchette");
    svc.app.on_message(&Message::new("thibsdarts/debug/mark", "{\"game\": \"501\"}", 1, false));
    let mut mark = None;
    wait("signalement gardé", 8.0, || {
        mark = svc.took("thibsdarts/debug/event").into_iter().find(|e| text(e, "kind") == "SIGNALE");
        mark.is_some()
    });
    svc.app.on_message(&Message::new("thibsdarts/debug/truth", format!("{{\"kind\": \"correction\", \"detected\": \"{want}\", \"real\": \"T20\", \"trace\": \"{id}\"}}"), 1, false));
    let mut truth = None;
    wait("vérité gardée", 8.0, || {
        truth = svc.took("thibsdarts/debug/event").into_iter().find(|e| text(e, "kind") == "verite-correction");
        truth.is_some()
    });
    assert_eq!(text(truth.as_ref().unwrap(), "text"), format!("correction : détectée {want}, en vrai T20"));
    svc.app.engine().debug.flush();
    let debug = svc.data.join("debug");
    assert!(debug.join(text(&shot, "dir")).join("haut-droite-diff.jpg").is_file());
    let marked = debug.join(text(mark.as_ref().unwrap(), "dir"));
    assert!(marked.join("bas.jpg").is_file() && marked.join("haut-gauche.jpg").is_file());
    let info = Json::parse(&std::fs::read_to_string(marked.join("info.json")).unwrap()).unwrap();
    assert_eq!((text(&info, "game"), text(&info, "text")), ("501".into(), "signalé depuis le hub".into()));
    let told = debug.join(text(truth.as_ref().unwrap(), "dir"));
    assert!(told.join("bas-avant.jpg").is_file() && told.join("bas-apres.jpg").is_file());
    // Correction donnée sur le hub, puis la fléchette signalée comme fantôme.
    let (code, _) = svc.post(&format!("/trace/{id}/correct"), "{\"number\": 20, \"multiplier\": 3, \"x\": 0.0, \"y\": -103.0}");
    assert_eq!(code, 200);
    assert!(std::fs::read_to_string(svc.data.join("examples.jsonl")).unwrap().contains(&id));
    let (code, c) = svc.post(&format!("/trace/{id}/cancel"), "{\"reason\": \"fantome\", \"game\": \"501\"}");
    assert!(code == 200 && flag(&c, "kept"), "{c:?}");
    let ghosts = svc.get("/fantomes");
    assert_eq!((ghosts.arr().unwrap().len(), text(&ghosts.arr().unwrap()[0], "id"), text(&ghosts.arr().unwrap()[0], "game")), (1, id.clone(), "501".into()));
    assert!(svc.data.join("fantomes").join(&id).join("bas-apres.jpg").is_file());
    assert_eq!(svc.post("/learning/reset", "").0, 200);
    // Le joueur retire sa fléchette.
    for i in 0..3 {
        cams.set(ids[i], &empty[i]);
    }
    wait("retrait annoncé au hub", 6.0, || !svc.took("thibsdarts/cam/takeout").is_empty());
    assert_eq!(svc.get("/detect").get("darts").and_then(Json::num), Some(0.0));
    assert!(svc.took("thibsdarts/cam/dart").is_empty(), "une seule fléchette comptée");
    // Fin de partie : les caméras se rendorment toutes seules.
    svc.app.on_message(&Message::new("thibsdarts/hub/state", "{\"playing\": false}", 1, false));
    assert!(!flag(&svc.get("/detect"), "detecting"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Retard des caméras : la page projetée passe au noir puis revient, et chaque caméra le voit
/// 60 ms plus tard. La mesure doit retrouver ce retard, et remettre le projecteur comme avant.
#[test]
fn retard_des_cameras() {
    let flat = |level: u8| {
        let mut out = Vec::new();
        dartjpeg::encode_gray(&vec![level; 640 * 360], 640, 360, 90, &mut out);
        Arc::new(out)
    };
    let (bright, dark) = (flat(170), flat(40));
    let cams = Script::default();
    cams.set("0-1", &bright);
    cams.set("0-2", &bright);
    let svc = start("retard", &cams);
    wait("caméras vues", 10.0, || cams_of(&svc.get("/status")).len() == 2);

    let projector = vision::projector::Projector::open(&svc.data);
    projector.send("debug", &Json::parse(r#"{"on": true, "projector": true}"#).unwrap(), true);
    let _ = svc.app.projector.set(projector.clone());
    // La « page projetée » : elle éteint ou rallume l'image, vue par les caméras 60 ms après.
    let (page, seen) = (projector.subscribe(), cams.clone());
    std::thread::spawn(move || {
        for event in page {
            let event = String::from_utf8_lossy(&event).into_owned();
            let Some(data) = event.strip_prefix("event: debug\ndata: ").and_then(|d| Json::parse(d.trim())) else { continue };
            std::thread::sleep(Duration::from_millis(60));
            let image = if flag(&data, "projector") { &bright } else { &dark };
            seen.set("0-1", image);
            seen.set("0-2", image);
        }
    });
    let lag = svc.get("/lagtest");
    for name in ["0-1", "0-2"] {
        let rounds = lag.get("cams").and_then(|c| c.get(name)).and_then(Json::arr).unwrap_or_else(|| panic!("{name} absente : {}", lag.compact()));
        assert_eq!(rounds.len(), 6);
        for (k, r) in rounds.iter().enumerate() {
            let ms = r.get(if k % 2 == 0 { "noir" } else { "retour" }).and_then(Json::num).unwrap_or_else(|| panic!("{name}, passage {k} : pas vu ({})", lag.compact()));
            assert!((55.0..150.0).contains(&ms), "{name}, passage {k} : {ms} ms pour 60 ms de retard");
        }
        assert!(lag.get("fps").and_then(|f| f.get(name)).and_then(Json::num).is_some_and(|f| f > 50.0));
    }
    assert_eq!(projector.last("debug"), Json::parse(r#"{"on": true, "projector": true}"#), "le projecteur est remis comme avant");
    println!("retard des caméras : {}", lag.get("cams").unwrap().compact());
}
