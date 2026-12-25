//! Vidéoprojecteur : sert la page projetée (port 8082) et la relie au hub. Reprise de
//! `cam/projector/projector_server.py`, avec les mêmes adresses et le même `projector.json`.
//!
//! La page `projector.html` tourne en plein écran sur la sortie HDMI. Elle reçoit ici, en flux
//! d'événements (`/events`), les fléchettes, les retraits et l'état du hub. La calibration (où
//! tombe la cible dans l'image du projecteur) se règle depuis `/calib` ou depuis l'app.
//!
//! Pendant une animation, la page prévient (`POST /light`) : on publie
//! `thibsdarts/projector/light` pour que la détection mette les caméras en pause. Entre deux
//! animations l'image projetée ne change pas.

use crate::debugmode::{self, local_time};
use crate::guide::{Guide, Host};
use crate::http::{Reply, Request};
use crate::json::Json;
use crate::mqtt::Message;
use crate::service::{DART_TOPIC, LIGHT_TOPIC, STATE_TOPIC, TAKEOUT_TOPIC, TURN_TOPIC};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// hub -> projecteur : écran du hub, nom du jeu, check-out proposé.
pub const HUB_PROJECTOR_TOPIC: &str = "thibsdarts/hub/projector";
/// hub -> projecteur : événements ponctuels, {"kind": "180", "volee0", "plein20" ou "bust"}.
pub const HUB_FX_TOPIC: &str = "thibsdarts/hub/fx";
/// Une animation ne met jamais les caméras en pause plus longtemps que ça.
pub const MAX_BUSY_MS: f64 = 8000.0;
/// Sujets suivis pour la page projetée, et le nom de l'événement envoyé à la page.
pub const TOPICS: [(&str, &str); 7] = [
    (DART_TOPIC, "dart"),
    (TAKEOUT_TOPIC, "takeout"),
    (STATE_TOPIC, "state"),
    (TURN_TOPIC, "turn"),
    (HUB_PROJECTOR_TOPIC, "game"),
    (HUB_FX_TOPIC, "fx"),
    (debugmode::STATE_TOPIC, "debug"),
];

const PAGE: &str = include_str!("../../../projector/projector.html");
const CALIB_PAGE: &str = include_str!("../../../projector/calib.html");
const FX_SCRIPT: &str = include_str!("../../../projector/fx.js");
const FONT: &[u8] = include_bytes!("../../../projector/fonts/PermanentMarker.woff2");

macro_rules! files {
    ($dir:literal, $ext:literal, [$($name:literal),*]) => {
        &[$(($name, include_bytes!(concat!("../../../projector/", $dir, "/", $name, $ext)) as &[u8])),*]
    };
}

/// Têtes affichées par les animations.
const HEADS: &[(&str, &[u8])] =
    files!("heads", ".png", ["p01", "p02", "p03", "p04", "p05", "p06", "p07", "p08", "p09", "p10", "p11", "p12", "p13", "p14", "p15", "p16", "p17", "p18"]);
/// Clips de fête.
const MEDIA: &[(&str, &[u8])] = files!("media", ".mp4", ["bust", "fete180", "plein20", "volee0"]);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn obj(v: Vec<(&str, Json)>) -> Json {
    Json::Obj(v.into_iter().map(|(k, e)| (k.to_string(), e)).collect())
}

fn truthy(j: &Json) -> bool {
    match j {
        Json::Null => false,
        Json::Bool(b) => *b,
        Json::Num(n) => *n != 0.0,
        Json::Str(s) => !s.is_empty(),
        Json::Arr(a) => !a.is_empty(),
        Json::Obj(o) => !o.is_empty(),
    }
}

fn epoch_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn point(j: &Json) -> Option<Json> {
    match j.arr()? {
        [a, b] => Some(Json::Arr(vec![Json::Num(a.num()?), Json::Num(b.num()?)])),
        _ => None,
    }
}

/// Fléchettes d'essai de la page /calib : (numéro, multiplicateur).
fn test_segment(kind: &str) -> (f64, f64) {
    match kind {
        "D16" => (16.0, 2.0),
        "S5" => (5.0, 1.0),
        "DB" => (25.0, 2.0),
        "SB" => (25.0, 1.0),
        "MISS" => (0.0, 0.0),
        _ => (20.0, 3.0),
    }
}

#[derive(Default)]
struct Inner {
    /// Pages branchées sur /events.
    clients: Vec<mpsc::Sender<Arc<Vec<u8>>>>,
    /// Dernier état connu de chaque sorte, renvoyé à chaque nouvelle page.
    last: Vec<(String, Json, Arc<Vec<u8>>)>,
    playing: Option<bool>,
    decor: Option<String>,
}

pub struct Projector {
    data_dir: PathBuf,
    inner: Mutex<Inner>,
    /// Taille de la page projetée, envoyée par elle au chargement.
    screen: Mutex<(i64, i64)>,
    guide: Mutex<Guide>,
    /// Vers le hub et la détection (MQTT). Absent : rien n'est publié.
    pub out: OnceLock<Box<dyn Fn(Message) + Send + Sync>>,
}

impl Host for Projector {
    fn screen(&self) -> (f64, f64) {
        let (w, h) = *lock(&self.screen);
        (w as f64, h as f64)
    }
    fn send(&self, kind: &str, data: Json) {
        Projector::send(self, kind, &data, true);
    }
    fn load(&self) -> Option<Json> {
        self.load_calib()
    }
    fn save(&self, data: &Json) {
        if let Err(e) = self.save_calib(data) {
            println!("projecteur : calibration non enregistrée ({e})");
        }
    }
}

impl Projector {
    /// Ouvre le projecteur sur le dossier de données ; la calibration enregistrée part vers la page.
    pub fn open(data_dir: &Path) -> Arc<Self> {
        let p = Arc::new(Self {
            data_dir: data_dir.into(),
            inner: Mutex::default(),
            screen: Mutex::new((1280, 720)),
            guide: Mutex::new(Guide::new()),
            out: OnceLock::new(),
        });
        if let Some(calib) = p.load_calib().filter(truthy) {
            p.send("calib", &calib, true);
        }
        p
    }

    fn calib_file(&self) -> PathBuf {
        self.data_dir.join("projector.json")
    }

    pub fn load_calib(&self) -> Option<Json> {
        Json::parse(&std::fs::read_to_string(self.calib_file()).ok()?)
    }

    /// Enregistre la calibration. Une calibration guidée n'est jamais perdue : si l'enregistrement
    /// en efface des points, l'ancienne est d'abord copiée dans projector-backups/ (les 20 dernières).
    pub fn save_calib(&self, data: &Json) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        let pairs = |j: &Json| j.get("pairs").and_then(Json::arr).map_or(0, <[Json]>::len);
        if let Some(old) = self.load_calib().filter(|old| pairs(old) > pairs(data)) {
            let dir = self.data_dir.join("projector-backups");
            std::fs::create_dir_all(&dir)?;
            let t = local_time(epoch_ms() / 1000);
            std::fs::write(dir.join(format!("projector-{:04}{:02}{:02}-{:02}{:02}{:02}.json", t[0], t[1], t[2], t[3], t[4], t[5])), old.compact())?;
            let mut names: Vec<_> = std::fs::read_dir(&dir)?.flatten().map(|e| e.path()).collect();
            names.sort();
            for old in names.iter().rev().skip(20) {
                let _ = std::fs::remove_file(old);
            }
        }
        let tmp = self.data_dir.join("projector.json.tmp");
        std::fs::write(&tmp, data.compact())?;
        std::fs::rename(tmp, self.calib_file())
    }

    /// Dernier message gardé d'une sorte (état de la partie, mode Debug...).
    pub fn last(&self, kind: &str) -> Option<Json> {
        lock(&self.inner).last.iter().find(|l| l.0 == kind).map(|l| l.1.clone())
    }

    /// Envoie un événement aux pages branchées. `keep` : il est aussi renvoyé aux pages qui arrivent ensuite.
    pub fn send(&self, kind: &str, data: &Json, keep: bool) {
        let msg = Arc::new(format!("event: {kind}\ndata: {}\n\n", data.compact()).into_bytes());
        let mut changed = matches!(kind, "pointer" | "calib" | "debug");
        {
            let mut s = lock(&self.inner);
            if let Json::Obj(_) = data {
                // Partie lancée ou arrêtée : l'éclairage de la cible change d'intensité.
                if kind == "state" {
                    let playing = data.get("playing").is_some_and(truthy);
                    changed |= s.playing.is_some_and(|p| p != playing);
                    s.playing = Some(playing);
                }
                // Message du hub : nouvel écran ou nouveau jeu = le décor fixe change (nouveau fond).
                // Le numéro visé (Around the clock) et le check-out ne changent pas le décor fixe.
                // Statistiques : une autre cible choisie = nouvelle heatmap, donc nouveau fond aussi.
                if kind == "game" {
                    let part = |k: &str| data.get(k).cloned().unwrap_or(Json::Null);
                    let heat = data.get("heat").and_then(Json::arr).map_or(0, <[Json]>::len);
                    let decor = Json::Arr(vec![part("scene"), part("title"), part("aim"), Json::Num(heat as f64)]).compact();
                    changed |= s.decor.as_deref() != Some(&decor);
                    s.decor = Some(decor);
                }
            }
            if keep {
                match s.last.iter_mut().find(|l| l.0 == kind) {
                    Some(l) => (l.1, l.2) = (data.clone(), msg.clone()),
                    None => s.last.push((kind.into(), data.clone(), msg.clone())),
                }
            }
            s.clients.retain(|c| c.send(msg.clone()).is_ok());
        }
        if let (true, Some(out)) = (changed, self.out.get()) {
            // L'image projetée change pour de bon (croix, mire, nouveau calage) : caméras en pause,
            // puis nouveau fond, sinon la différence est prise pour une fléchette.
            out(Message::new(LIGHT_TOPIC, format!("{{\"until\": {}, \"rebase\": true}}", epoch_ms() + 1500), 0, false));
        }
    }

    /// Un message du hub ou des caméras, à passer à la page projetée.
    pub fn on_message(&self, m: &Message) {
        let Some((_, kind)) = TOPICS.iter().find(|t| t.0 == m.topic) else { return };
        let Some(data) = std::str::from_utf8(&m.payload).ok().and_then(Json::parse) else { return };
        // L'état de la partie et du hub est gardé pour une page qui (re)démarre.
        self.send(kind, &data, matches!(*kind, "state" | "game" | "debug"));
    }

    /// Branche une page : elle reçoit d'abord le dernier état connu, puis chaque événement.
    pub fn subscribe(&self) -> mpsc::Receiver<Arc<Vec<u8>>> {
        let (tx, rx) = mpsc::channel();
        let mut s = lock(&self.inner);
        for l in &s.last {
            let _ = tx.send(l.2.clone());
        }
        s.clients.push(tx);
        rx
    }

    fn screen_json(&self) -> Json {
        let (w, h) = *lock(&self.screen);
        Json::Arr(vec![Json::Num(w as f64), Json::Num(h as f64)])
    }

    /// Calibration réglée depuis la page /calib : 4 points, et ce que la calibration guidée a relevé.
    fn set_calib(&self, body: &Json) -> Option<Json> {
        let points: Vec<Json> = body.get("points")?.arr().filter(|p| p.len() == 4)?.iter().map(point).collect::<Option<_>>()?;
        let mut data = vec![("points", Json::Arr(points)), ("pattern", Json::Bool(body.get("pattern").is_some_and(truthy)))];
        // Correspondances relevées en calibration guidée (point de la cible en mm, pixel visé).
        let pair = |q: &Json| {
            let id = match q.get("id") {
                Some(Json::Str(id)) => id.clone(),
                Some(other) => other.compact(),
                None => String::new(),
            };
            Some(obj(vec![("id", Json::Str(id)), ("mm", point(q.get("mm")?)?), ("px", point(q.get("px")?)?)]))
        };
        if let Some(pairs) = body.get("pairs").and_then(Json::arr).and_then(|p| p.iter().map(pair).collect::<Option<Vec<_>>>()) {
            data.push(("pairs", Json::Arr(pairs.into_iter().take(64).collect())));
        }
        // Rayons réels mesurés (mm) : fil intérieur du double, fils du triple, bord de cible, surround.
        if let Some(rings) = body.get("rings").and_then(Json::obj) {
            let ok = rings.iter().filter(|(k, v)| ["dIn", "tOut", "tIn", "board", "sur"].contains(&k.as_str()) && v.num().is_some_and(|v| 20.0 < v && v < 600.0));
            data.push(("rings", Json::Obj(ok.cloned().collect())));
        }
        if let Some(pr) = body.get("projector") {
            let axis = |k: &'static str| pr.get(k).and_then(Json::num).map(|v| (k, Json::Num(v)));
            if let (Some(x), Some(y), Some(z)) = (axis("x"), axis("y"), axis("z")) {
                data.push(("projector", obj(vec![x, y, z])));
            }
        }
        let data = obj(data);
        if body.get("save").is_none_or(truthy) {
            // Au démarrage, jamais la mire.
            let mut saved = data.clone();
            if let Json::Obj(o) = &mut saved {
                o.iter_mut().filter(|e| e.0 == "pattern").for_each(|e| e.1 = Json::Bool(false));
            }
            Host::save(self, &saved);
        }
        self.send("calib", &data, true);
        Some(data)
    }

    /// Pointeur de la calibration guidée, en pixels d'écran ; {"off": true} le retire.
    fn set_pointer(&self, body: &Json) -> Json {
        let data = if body.get("grid").is_some_and(truthy) {
            obj(vec![("grid", Json::Bool(true))]) // mire rectangulaire plein écran, pour placer le projecteur
        } else if let (false, Some(x), Some(y)) = (body.get("off").is_some_and(truthy), body.get("x").and_then(Json::num), body.get("y").and_then(Json::num)) {
            let list = |k: &str| body.get(k).and_then(Json::arr).unwrap_or(&[]);
            let done = list("done").iter().filter_map(point).take(64).collect();
            let shape = list("shape").iter().filter_map(Json::arr).map(|pl| Json::Arr(pl.iter().filter_map(point).take(80).collect())).take(8).collect();
            obj(vec![("x", Json::Num(x)), ("y", Json::Num(y)), ("done", Json::Arr(done)), ("shape", Json::Arr(shape))])
        } else {
            obj(vec![("off", Json::Bool(true))])
        };
        self.send("pointer", &data, true);
        data
    }

    /// Une requête HTTP du port 8082 : page projetée, page /calib, calibration guidée de l'app.
    pub fn handle(&self, req: &Request, reply: &mut Reply) -> std::io::Result<()> {
        let parts = req.parts();
        let json = |reply: &mut Reply, j: &Json| reply.json(200, &j.compact());
        let file = |list: &'static [(&str, &[u8])], name: &str, ext: &str| name.strip_suffix(ext).and_then(|n| list.iter().find(|f| f.0 == n)).map(|f| f.1);
        if req.method == "GET" {
            return match &parts[..] {
                [] => reply.send(200, "text/html; charset=utf-8", PAGE.as_bytes()),
                ["calib"] => reply.send(200, "text/html; charset=utf-8", CALIB_PAGE.as_bytes()),
                ["fx.js"] => reply.send(200, "text/javascript; charset=utf-8", FX_SCRIPT.as_bytes()),
                ["fonts", "PermanentMarker.woff2"] => reply.send(200, "font/woff2", FONT),
                ["heads", name] => match file(HEADS, name, ".png") {
                    Some(bytes) => reply.send(200, "image/png", bytes),
                    None => reply.json(404, "{\"error\": \"inconnu\"}"),
                },
                ["media", name] => match file(MEDIA, name, ".mp4") {
                    Some(bytes) => reply.send(200, "video/mp4", bytes),
                    None => reply.json(404, "{\"error\": \"inconnu\"}"),
                },
                ["calib.json"] => {
                    let mut calib = match self.load_calib() {
                        Some(Json::Obj(o)) => o,
                        _ => Vec::new(),
                    };
                    calib.retain(|e| e.0 != "screen");
                    calib.push(("screen".into(), self.screen_json()));
                    json(reply, &Json::Obj(calib))
                }
                ["guide"] => json(reply, &lock(&self.guide).state(self)),
                ["events"] => {
                    let rx = self.subscribe();
                    let ping = Arc::new(b": ping\n\n".to_vec());
                    reply.events(|| match rx.recv_timeout(Duration::from_secs(15)) {
                        Ok(msg) => Some(msg),
                        Err(RecvTimeoutError::Timeout) => Some(ping.clone()),
                        Err(RecvTimeoutError::Disconnected) => None,
                    })
                }
                _ => reply.json(404, "{\"error\": \"inconnu\"}"),
            };
        }
        if req.method != "POST" {
            return reply.json(404, "{\"error\": \"inconnu\"}");
        }
        let text = std::str::from_utf8(&req.body).unwrap_or("!");
        let Some(body) = (if text.trim().is_empty() { Some(Json::Obj(Vec::new())) } else { Json::parse(text) }) else {
            return reply.json(400, "{\"error\": \"json\"}");
        };
        match &parts[..] {
            ["calib.json"] => match self.set_calib(&body) {
                Some(data) => json(reply, &data),
                None => reply.json(400, "{\"error\": \"4 points [x, y] attendus\"}"),
            },
            // Essai depuis /calib : une fléchette ou un 180 joués sur l'image seulement (rien n'est envoyé au hub).
            ["test"] => {
                let kind = match body.get("kind") {
                    Some(Json::Str(k)) => k.as_str(),
                    _ => "",
                };
                if kind == "180" {
                    self.send("test", &obj(vec![("kind", Json::Str("180".into()))]), false);
                } else {
                    let (n, m) = test_segment(kind);
                    self.send("dart", &obj(vec![("number", Json::Num(n)), ("multiplier", Json::Num(m)), ("test", Json::Bool(true))]), false);
                }
                reply.json(200, "{\"ok\": true}")
            }
            ["guide"] => json(reply, &lock(&self.guide).action(self, &body)),
            ["pointer"] => json(reply, &self.set_pointer(&body)),
            ["screen"] => {
                let size = |k: &str| body.get(k).and_then(Json::num).filter(|v| 100.0 < *v && *v < 10000.0);
                if let (Some(w), Some(h)) = (size("w"), size("h")) {
                    *lock(&self.screen) = (w as i64, h as i64);
                }
                json(reply, &obj(vec![("screen", self.screen_json())]))
            }
            ["light"] => {
                let ms = body.get("ms").and_then(Json::num).unwrap_or(0.0).clamp(0.0, MAX_BUSY_MS);
                let until = epoch_ms() + ms as i64;
                if let Some(out) = self.out.get() {
                    out(Message::new(LIGHT_TOPIC, format!("{{\"until\": {until}}}"), 0, false));
                }
                reply.json(200, &format!("{{\"until\": {until}}}"))
            }
            _ => reply.json(404, "{\"error\": \"inconnu\"}"),
        }
    }
}
