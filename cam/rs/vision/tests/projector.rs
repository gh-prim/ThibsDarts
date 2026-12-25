//! Le vidéoprojecteur : la calibration guidée comparée à `cam/projector/guide.py`, action par
//! action, puis le serveur du port 8082 (page, calibration, événements, pause des caméras).

use std::cell::RefCell;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use vision::guide::{Guide, Host};
use vision::json::Json;
use vision::mqtt::Message;
use vision::projector::{Projector, HUB_FX_TOPIC, HUB_PROJECTOR_TOPIC};
use vision::service::{DART_TOPIC, LIGHT_TOPIC, STATE_TOPIC};

fn j(text: &str) -> Json {
    Json::parse(text).unwrap_or_else(|| panic!("pas du JSON : {text}"))
}

/// Même contenu, aux arrondis du calcul près.
fn close(a: &Json, b: &Json, at: &str) {
    match (a, b) {
        (Json::Num(x), Json::Num(y)) => assert!((x - y).abs() < 1e-6, "{at} : {x} au lieu de {y}"),
        (Json::Arr(x), Json::Arr(y)) => {
            assert_eq!(x.len(), y.len(), "{at} : {} au lieu de {}", a.compact(), b.compact());
            x.iter().zip(y).enumerate().for_each(|(k, (p, q))| close(p, q, &format!("{at}[{k}]")));
        }
        (Json::Obj(x), Json::Obj(y)) => {
            let names = |o: &[(String, Json)]| o.iter().map(|e| e.0.clone()).collect::<Vec<_>>();
            assert_eq!(names(x), names(y), "{at}");
            x.iter().zip(y).for_each(|(p, q)| close(&p.1, &q.1, &format!("{at}.{}", p.0)));
        }
        _ => assert_eq!(a, b, "{at}"),
    }
}

/// Ce que la calibration guidée envoie et enregistre, noté dans l'ordre.
struct Fake {
    log: RefCell<Vec<Json>>,
    saved: RefCell<Option<Json>>,
}

impl Host for Fake {
    fn screen(&self) -> (f64, f64) {
        (1280.0, 720.0)
    }
    fn send(&self, kind: &str, data: Json) {
        self.log.borrow_mut().push(Json::Arr(vec![Json::Str("send".into()), Json::Str(kind.into()), data]));
    }
    fn load(&self) -> Option<Json> {
        self.saved.borrow().clone()
    }
    fn save(&self, data: &Json) {
        *self.saved.borrow_mut() = Some(data.clone());
        self.log.borrow_mut().push(Json::Arr(vec![Json::Str("save".into()), data.clone()]));
    }
}

const HARNESS: &str = r#"
import json, sys
sys.path.insert(0, sys.argv[1])
from guide import Guide
log = []
saved = [json.loads(sys.argv[2])]
class Hub:
    screen = [1280, 720]
    def send(self, kind, data, keep=False):
        log.append(["send", kind, json.loads(json.dumps(data))])
def save(d):
    saved.append(json.loads(json.dumps(d)))
    log.append(["save", saved[-1]])
g = Guide(Hub(), lambda: saved[-1], save)
for line in sys.stdin:
    a = json.loads(line)
    del log[:]
    st = g.state() if a is None else g.action(a)
    print(json.dumps({"state": st, "log": log}))
"#;

/// Un réglage complet : cadre, points de la cible (dont un passé et un hors image), anneaux,
/// retours en arrière, position envoyée en continu, vérification, puis tout refaire.
fn actions() -> Vec<String> {
    let mut a: Vec<String> = vec!["null".into(), r#"{"action": "tab", "tab": "points"}"#.into(), r#"{"action": "tab", "tab": "inconnu"}"#.into()];
    let ok = r#"{"action": "ok"}"#.to_string();
    for k in 0..9 {
        a.push(format!(r#"{{"action": "move", "dx": {}, "dy": {}}}"#, 3.5 * k as f64 - 11.0, 7.25 - 2.0 * k as f64));
        if k == 2 {
            a.push(r#"{"action": "skip"}"#.into());
        } else {
            a.push(ok.clone());
        }
        if k == 1 {
            // Un anneau avant 4 points de la cible : refusé.
            a.extend([r#"{"action": "goto", "index": 12}"#.to_string(), ok.clone(), r#"{"action": "goto", "index": 2}"#.to_string()]);
        }
        if k == 5 {
            // Position absolue envoyée en continu, dont une requête en retard et un point hors de l'image.
            a.extend([
                r#"{"action": "set", "seq": 5, "x": 400.25, "y": 300.5}"#.to_string(),
                r#"{"action": "set", "seq": 3, "x": 10, "y": 10}"#.to_string(),
                r#"{"action": "set", "seq": 6, "x": 5000, "y": -4}"#.to_string(),
                ok.clone(),
                r#"{"action": "set", "seq": 7, "x": 505.5, "y": 121.75}"#.to_string(),
                ok.clone(),
            ]);
        }
    }
    a.push("null".into());
    for k in 0..14 {
        a.push(format!(r#"{{"action": "move", "dx": {}, "dy": {}}}"#, 1.5 - 0.4 * k as f64, 0.3 * k as f64 - 2.0));
        a.push(if k == 4 { r#"{"action": "skip"}"#.to_string() } else { ok.clone() });
    }
    a.extend(
        [
            "null",
            r#"{"action": "tab", "tab": "frame"}"#,
            r#"{"action": "tab", "tab": "check"}"#,
            r#"{"action": "goto", "index": 2}"#,
            r#"{"action": "tab", "tab": "points"}"#,
            r#"{"action": "move", "dx": 4, "dy": -3}"#,
            r#"{"action": "ok"}"#,
            r#"{"action": "leave"}"#,
            r#"{"action": "redo"}"#,
            r#"{"action": "ok"}"#,
            r#"{"action": "skip"}"#,
            r#"{"action": "goto", "index": 99}"#,
            r#"{"action": "skip"}"#,
            r#"{"action": "reset"}"#,
            r#"{"action": "leave"}"#,
            "null",
        ]
        .map(String::from),
    );
    a
}

#[test]
fn calibration_guidee_comme_python() {
    let py = std::env::var("DARTIMG_PYTHON").unwrap_or_else(|_| "python3".into());
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../projector");
    let actions = actions();
    let saved = r#"{"points": [[640, 170], [830, 360], [640, 550], [450, 360]], "pattern": false, "projector": {"x": -650, "y": -500, "z": 1500},
        "pairs": [{"id": "20-1", "mm": [0, 0], "px": [668.5, 172.25]}, {"id": "bull", "mm": [0, 0], "px": [641, 362]}, {"id": "ailleurs", "mm": [1, 2], "px": [3, 4]},
                  {"id": "6-10", "mm": [0, 0], "px": [828, 391]}, {"id": "3-19", "mm": [0, 0], "px": [611, 549]}, {"id": "11-14", "mm": [0, 0], "px": [452, 331]},
                  {"id": "dIn-20", "mm": [0, 0], "px": [640.5, 180]}]}"#;
    let mut compared = 0;
    for start in ["null", saved] {
        let mut child = match std::process::Command::new(&py)
            .args(["-c", HARNESS])
            .arg(&dir)
            .arg(start)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return eprintln!("pas de Python : test sauté"),
        };
        child.stdin.take().unwrap().write_all((actions.join("\n") + "\n").as_bytes()).unwrap();
        let mut theirs = String::new();
        child.stdout.take().unwrap().read_to_string(&mut theirs).unwrap();
        assert!(child.wait().unwrap().success(), "guide.py a échoué");
        let theirs: Vec<Json> = theirs.lines().map(j).collect();
        assert_eq!(theirs.len(), actions.len());

        let host = Fake { log: RefCell::new(Vec::new()), saved: RefCell::new(Some(j(start)).filter(|s| *s != Json::Null)) };
        let mut guide = Guide::new();
        for (k, (action, want)) in actions.iter().zip(&theirs).enumerate() {
            host.log.borrow_mut().clear();
            let state = if action == "null" { guide.state(&host) } else { guide.action(&host, &j(action)) };
            let at = format!("action {k} {action}");
            close(&state, want.get("state").unwrap(), &at);
            close(&Json::Arr(host.log.borrow().clone()), want.get("log").unwrap(), &format!("{at}, envois"));
            compared += 1;
        }
    }
    println!("calibration guidée : {compared} actions, même état, mêmes envois et mêmes enregistrements que guide.py");
}

struct Server {
    projector: Arc<Projector>,
    port: u16,
    sent: Arc<Mutex<Vec<Message>>>,
    data: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

impl Server {
    fn start(name: &str, calib: Option<&str>) -> Server {
        let data = std::env::temp_dir().join(format!("vision-projecteur-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        if let Some(calib) = calib {
            std::fs::write(data.join("projector.json"), calib).unwrap();
        }
        let projector = Projector::open(&data);
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sink = sent.clone();
        let _ = projector.out.set(Box::new(move |m| sink.lock().unwrap().push(m)));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let p = projector.clone();
        std::thread::spawn(move || vision::http::serve(listener, move |req, reply| p.handle(req, reply)));
        Server { projector, port, sent, data }
    }
    fn http(&self, method: &str, path: &str, body: Option<&str>) -> (u16, String, Vec<u8>) {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let body = body.unwrap_or("");
        write!(s, "{method} {path} HTTP/1.1\r\nHost: cam\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut all = Vec::new();
        s.read_to_end(&mut all).unwrap();
        let cut = all.windows(4).position(|w| w == b"\r\n\r\n").expect("en-têtes");
        let code = std::str::from_utf8(&all[9..12]).unwrap().parse().unwrap();
        (code, String::from_utf8_lossy(&all[..cut]).into_owned(), all[cut + 4..].to_vec())
    }
    fn get(&self, path: &str) -> Json {
        let (code, _, body) = self.http("GET", path, None);
        assert_eq!(code, 200, "{path}");
        j(std::str::from_utf8(&body).unwrap())
    }
    fn post(&self, path: &str, body: &str) -> (u16, Json) {
        let (code, _, out) = self.http("POST", path, Some(body));
        (code, j(std::str::from_utf8(&out).unwrap()))
    }
    /// Pauses demandées aux caméras depuis le dernier appel.
    fn lights(&self) -> Vec<Json> {
        let mut all = self.sent.lock().unwrap();
        assert!(all.iter().all(|m| m.topic == LIGHT_TOPIC && m.qos == 0 && !m.retain));
        all.drain(..).map(|m| j(std::str::from_utf8(&m.payload).unwrap())).collect()
    }
    /// Une page branchée sur /events.
    fn page(&self) -> Page {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(s, "GET /events HTTP/1.1\r\nHost: cam\r\n\r\n").unwrap();
        let mut r = BufReader::new(s);
        let mut head = String::new();
        while r.read_line(&mut head).unwrap() > 2 {}
        assert!(head.starts_with("HTTP/1.1 200") && head.contains("text/event-stream"), "{head}");
        Page(r)
    }
}

struct Page(BufReader<std::net::TcpStream>);

impl Page {
    /// Événement suivant : (sorte, contenu).
    fn next(&mut self) -> (String, Json) {
        let (mut kind, mut data) = (String::new(), String::new());
        loop {
            let mut line = String::new();
            assert!(self.0.read_line(&mut line).expect("événement attendu") > 0, "flux fermé");
            match line.trim_end() {
                "" if !kind.is_empty() => return (kind, j(&data)),
                l => {
                    if let Some(k) = l.strip_prefix("event: ") {
                        kind = k.into();
                    } else if let Some(d) = l.strip_prefix("data: ") {
                        data = d.into();
                    }
                }
            }
        }
    }
}

fn msg(topic: &str, payload: &str) -> Message {
    Message::new(topic, payload, 1, false)
}

#[test]
fn serveur_du_projecteur() {
    let saved = r#"{"points": [[640, 170], [830, 360], [640, 550], [450, 360]], "pattern": false,
        "pairs": [{"id": "20-1", "mm": [26.6, 167.9], "px": [668, 172]}, {"id": "bull", "mm": [0, 0], "px": [641, 362]}], "rings": {"dIn": 161.5}}"#;
    let s = Server::start("serveur", Some(saved));

    // Pages et fichiers de la page projetée, les mêmes que ceux servis par Python.
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../projector");
    for (path, file, ctype) in [
        ("/", "projector.html", "text/html; charset=utf-8"),
        ("/calib", "calib.html", "text/html; charset=utf-8"),
        ("/fx.js", "fx.js", "text/javascript; charset=utf-8"),
        ("/heads/p07.png", "heads/p07.png", "image/png"),
        ("/fonts/PermanentMarker.woff2", "fonts/PermanentMarker.woff2", "font/woff2"),
        ("/media/fete180.mp4", "media/fete180.mp4", "video/mp4"),
    ] {
        let (code, head, body) = s.http("GET", path, None);
        assert_eq!(code, 200, "{path}");
        assert!(head.contains(&format!("Content-Type: {ctype}\r\n")), "{path} : {head}");
        assert!(body == std::fs::read(dir.join(file)).unwrap(), "{path} : contenu différent du fichier");
    }
    for path in ["/heads/p19.png", "/heads/..%2Fcalib.html", "/media/fete180.mov", "/ailleurs"] {
        assert_eq!(s.http("GET", path, None).0, 404, "{path}");
    }

    // La calibration enregistrée est relue telle quelle, avec la taille de l'écran.
    let calib = s.get("/calib.json");
    assert_eq!(calib.get("points"), j(saved).get("points"));
    assert_eq!(calib.get("screen"), Some(&j("[1280, 720]")));
    assert_eq!(s.post("/screen", r#"{"w": 1920, "h": 1080}"#).1, j(r#"{"screen": [1920, 1080]}"#));
    assert_eq!(s.post("/screen", r#"{"w": 50, "h": 1080}"#).1, j(r#"{"screen": [1920, 1080]}"#));
    assert_eq!(s.get("/calib.json").get("screen"), Some(&j("[1920, 1080]")));

    // Une page qui arrive reçoit la calibration ; puis les messages du hub au fil de l'eau.
    let mut page = s.page();
    let (kind, data) = page.next();
    assert_eq!(kind, "calib");
    assert_eq!(data.get("rings"), Some(&j(r#"{"dIn": 161.5}"#)));
    assert!(s.lights().is_empty(), "rien n'est publié au démarrage");

    s.projector.on_message(&msg(DART_TOPIC, r#"{"number": 20, "multiplier": 3, "x": 1.5, "y": -103}"#));
    assert_eq!(page.next(), ("dart".into(), j(r#"{"number": 20, "multiplier": 3, "x": 1.5, "y": -103}"#)));
    s.projector.on_message(&msg(DART_TOPIC, "pas du json"));
    s.projector.on_message(&msg("thibsdarts/autre", "{}"));
    s.projector.on_message(&msg(HUB_FX_TOPIC, r#"{"kind": "180"}"#));
    assert_eq!(page.next(), ("fx".into(), j(r#"{"kind": "180"}"#)));
    assert!(s.lights().is_empty(), "une fléchette ne change pas le décor fixe");

    // Partie lancée : l'éclairage de la cible change, les caméras reprennent un fond. Le premier
    // état connu ne compte pas, ni un état répété.
    let rebase = |s: &Server, what: &str| {
        let l = s.lights();
        assert_eq!(l.len(), 1, "{what}");
        assert_eq!(l[0].get("rebase"), Some(&Json::Bool(true)), "{what}");
        let left = l[0].get("until").unwrap().num().unwrap() - std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as f64;
        assert!((1000.0..=1500.0).contains(&left), "{what} : pause de {left} ms");
    };
    s.projector.on_message(&msg(STATE_TOPIC, r#"{"playing": false}"#));
    s.projector.on_message(&msg(STATE_TOPIC, r#"{"playing": false}"#));
    assert!(s.lights().is_empty());
    s.projector.on_message(&msg(STATE_TOPIC, r#"{"playing": true}"#));
    rebase(&s, "partie lancée");
    // Nouvel écran du hub : nouveau décor. Le check-out et le numéro visé n'en sont pas un.
    s.projector.on_message(&msg(HUB_PROJECTOR_TOPIC, r#"{"scene": "jeu", "title": "501"}"#));
    rebase(&s, "nouveau jeu");
    s.projector.on_message(&msg(HUB_PROJECTOR_TOPIC, r#"{"scene": "jeu", "title": "501", "checkout": ["T20", "D16"], "clock": 4}"#));
    assert!(s.lights().is_empty());
    s.projector.on_message(&msg(HUB_PROJECTOR_TOPIC, r#"{"scene": "stats", "heat": [[1, 2], [3, 4]]}"#));
    rebase(&s, "statistiques");
    s.projector.on_message(&msg(HUB_PROJECTOR_TOPIC, r#"{"scene": "stats", "heat": [[1, 2]]}"#));
    rebase(&s, "autre heatmap");
    s.projector.on_message(&msg(vision::debugmode::STATE_TOPIC, r#"{"on": true, "projector": false}"#));
    rebase(&s, "projecteur éteint");
    assert_eq!(s.projector.last("debug"), Some(j(r#"{"on": true, "projector": false}"#)));
    for kind in ["state", "state", "state", "game", "game", "game", "game", "debug"] {
        assert_eq!(page.next().0, kind);
    }

    // Une page qui arrive plus tard reçoit le dernier état de chaque sorte, pas les fléchettes.
    let mut late = s.page();
    let got: Vec<(String, Json)> = (0..4).map(|_| late.next()).collect();
    assert_eq!(got.iter().map(|g| g.0.as_str()).collect::<Vec<_>>(), ["calib", "state", "game", "debug"]);
    assert_eq!(got[1].1, j(r#"{"playing": true}"#));
    assert_eq!(got[2].1.get("heat"), Some(&j("[[1, 2]]")));

    // Pause des caméras pendant une animation : jamais plus de 8 s.
    let (code, light) = s.post("/light", r#"{"ms": 60000}"#);
    let sent = s.lights();
    assert_eq!((code, sent.len()), (200, 1));
    assert_eq!(sent[0], light);
    assert_eq!(light.get("rebase"), None);
    let left = light.get("until").unwrap().num().unwrap() - std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as f64;
    assert!((7000.0..=8000.0).contains(&left), "pause de {left} ms");

    // Essais de la page /calib : sur l'image seulement.
    assert_eq!(s.post("/test", r#"{"kind": "D16"}"#), (200, j(r#"{"ok": true}"#)));
    assert_eq!(page.next(), ("dart".into(), j(r#"{"number": 16, "multiplier": 2, "test": true}"#)));
    s.post("/test", r#"{"kind": "180"}"#);
    assert_eq!(page.next(), ("test".into(), j(r#"{"kind": "180"}"#)));
    s.post("/test", "{}");
    assert_eq!(page.next().1, j(r#"{"number": 20, "multiplier": 3, "test": true}"#));
    assert!(s.lights().is_empty());

    // Pointeur de la calibration : croix, mire, retrait.
    let (_, ptr) = s.post("/pointer", r#"{"x": 100, "y": 200.5, "done": [[1, 2], "non", [3, 4, 5]], "shape": [[[0, 0], [5, 5]], 7]}"#);
    assert_eq!(ptr, j(r#"{"x": 100, "y": 200.5, "done": [[1, 2]], "shape": [[[0, 0], [5, 5]]]}"#));
    assert_eq!(page.next(), ("pointer".into(), ptr));
    rebase(&s, "pointeur");
    assert_eq!(s.post("/pointer", r#"{"grid": true, "x": 1, "y": 2}"#).1, j(r#"{"grid": true}"#));
    assert_eq!(s.post("/pointer", r#"{"x": "a"}"#).1, j(r#"{"off": true}"#));
    assert_eq!(s.lights().len(), 2);

    // Réglage depuis /calib : la mire est montrée, jamais enregistrée ; un essai n'est pas enregistré.
    assert_eq!(s.post("/calib.json", r#"{"points": [[1, 2], [3, 4], [5, 6]]}"#).0, 400);
    assert_eq!(s.post("/calib.json", "{").0, 400);
    let body = r#"{"points": [[600, 150], [850, 360], [640, 570], [430, 360]], "pattern": true, "save": false, "rings": {"dIn": 161, "tOut": 5, "autre": 100}}"#;
    let (code, shown) = s.post("/calib.json", body);
    assert_eq!(code, 200);
    assert_eq!(shown, j(r#"{"points": [[600, 150], [850, 360], [640, 570], [430, 360]], "pattern": true, "rings": {"dIn": 161}}"#));
    assert_eq!(s.projector.load_calib(), Some(j(saved)), "un essai ne touche pas au fichier");
    let body = r#"{"points": [[600, 150], [850, 360], [640, 570], [430, 360]], "pattern": true, "projector": {"x": -1, "y": -2, "z": 3},
        "pairs": [{"id": "bull", "mm": [0, 0], "px": [641, 362]}]}"#;
    let (_, shown) = s.post("/calib.json", body);
    assert_eq!(shown.get("pattern"), Some(&Json::Bool(true)));
    let file = s.projector.load_calib().unwrap();
    assert_eq!(file.get("pattern"), Some(&Json::Bool(false)));
    assert_eq!(file.get("projector"), Some(&j(r#"{"x": -1, "y": -2, "z": 3}"#)));
    assert_eq!(file.get("pairs").and_then(Json::arr).map(<[Json]>::len), Some(1));
    // L'ancienne calibration avait plus de points relevés : elle est gardée de côté.
    let backups: Vec<_> = std::fs::read_dir(s.data.join("projector-backups")).unwrap().flatten().collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(Json::parse(&std::fs::read_to_string(backups[0].path()).unwrap()), Some(j(saved)));
    assert!(backups[0].file_name().to_string_lossy().starts_with("projector-20"));
    assert_eq!(s.lights().len(), 2);

    // Calibration guidée de l'app, par les mêmes adresses.
    let state = s.get("/guide");
    assert_eq!(state.get("tab"), Some(&Json::Str("frame".into())));
    assert_eq!(state.get("count").and_then(Json::num), Some(23.0));
    assert_eq!(state.get("done"), Some(&j(r#"["bull"]"#)));
    let (_, state) = s.post("/guide", r#"{"action": "tab", "tab": "points"}"#);
    assert_eq!(state.get("target").and_then(|t| t.get("id")), Some(&Json::Str("20-1".into())));
    let ptr: Vec<f64> = state.get("ptr").unwrap().arr().unwrap().iter().map(|v| v.num().unwrap()).collect();
    assert!((600.0..700.0).contains(&ptr[0]) && (140.0..200.0).contains(&ptr[1]), "croix placée d'après la calibration enregistrée, entre le 20 et le 1 : {ptr:?}");
    println!("projecteur : pages, calibration, événements et pauses des caméras comme projector_server.py");
}
