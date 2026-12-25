//! Le service caméras : possède les caméras, sert les pages et les images sur HTTP (port 8081),
//! parle au hub par MQTT et fait tourner la détection pendant une partie. Mêmes adresses, mêmes
//! messages et mêmes fichiers que `server.py`.

use crate::calibrate::{spec, Calibrated, Key, Rings};
use crate::camera::{self, now, Backend, Camera, Note};
use crate::debugmode::Shot;
use crate::draw;
use crate::http::{Reply, Request};
use crate::identity::{self, RefStore};
use crate::json::Json;
use crate::mqtt::Message;
use crate::projector::Projector;
use crate::service::{Engine, Input, Out, MOTION_TOPIC, PRESET_NAMES, STATUS_TOPIC};
use crate::traces::{slug, TraceStore};
use crate::{Config, Gray};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

const CALIB_PAGE: &str = include_str!("../../../vision/calib.html");

pub struct Settings {
    pub data_dir: PathBuf,
    pub port: u16,
    pub version: String,
    /// Adresse du hub : sert à trouver notre propre adresse sur le réseau.
    pub mqtt: (String, u16),
    /// Cadence de la détection (les caméras donnent 30 images/s).
    pub detect_fps: f64,
    /// Les demandes d'extinction sont notées sans rien éteindre (essais).
    pub dry_power: bool,
}

impl Settings {
    /// Réglages lus dans l'environnement, comme la version Python.
    pub fn from_env() -> Self {
        let env = |k: &str| std::env::var(k).ok();
        Self {
            data_dir: env("DARTOS_DATA").unwrap_or_else(|| "/data/thibsdarts".into()).into(),
            port: env("CAM_HTTP_PORT").and_then(|v| v.parse().ok()).unwrap_or(8081),
            version: release_version(),
            mqtt: (env("MQTT_HOST").unwrap_or_else(|| "192.168.1.239".into()), env("MQTT_PORT").and_then(|v| v.parse().ok()).unwrap_or(1883)),
            detect_fps: env("VISION_DETECT_FPS").and_then(|v| v.parse().ok()).filter(|v| *v > 0.0).unwrap_or(30.0),
            dry_power: env("DARTOS_DRY_POWER").as_deref() == Some("1"),
        }
    }
}

/// Tag de la release installée (fichier VERSION à la racine du paquet), "dev" sinon.
fn release_version() -> String {
    let exe = std::env::current_exe().ok();
    let mut dir = exe.as_deref().and_then(Path::parent);
    for _ in 0..5 {
        let Some(d) = dir else { break };
        if let Ok(v) = std::fs::read_to_string(d.join("VERSION")) {
            if !v.trim().is_empty() {
                return v.trim().to_string();
            }
        }
        dir = d.parent();
    }
    "dev".into()
}

pub fn epoch_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn s(v: &str) -> Json {
    Json::Str(v.into())
}

fn obj(v: Vec<(&str, Json)>) -> Json {
    Json::Obj(v.into_iter().map(|(k, e)| (k.to_string(), e)).collect())
}

fn opt<T>(v: Option<T>, f: impl FnOnce(T) -> Json) -> Json {
    v.map_or(Json::Null, f)
}

fn round(v: f64, digits: i32) -> Json {
    let k = 10f64.powi(digits);
    Json::Num((v * k).round_ties_even() / k)
}

/// Valeur écrite comme le ferait `str()` en Python, pour les textes du mode Debug.
fn text_of(j: Option<&Json>) -> String {
    match j {
        None | Some(Json::Null) => "None".into(),
        Some(Json::Str(v)) => v.clone(),
        Some(other) => other.compact(),
    }
}

fn rings_json(r: &Rings, digits: Option<i32>) -> Json {
    let f = |v: f64| digits.map_or(Json::Num(v), |d| round(v, d));
    obj(vec![("double_in", f(r.double_in)), ("triple_out", f(r.triple_out)), ("triple_in", f(r.triple_in))])
}

fn spec_json(full: bool) -> Json {
    let name = |k: Key| match k {
        Key::Center => "center",
        Key::DoubleOut => "double_out",
        Key::DoubleIn => "double_in",
        Key::TripleOut => "triple_out",
        Key::TripleIn => "triple_in",
    };
    Json::Arr(spec(full).into_iter().map(|(k, a)| Json::Arr(vec![s(name(k)), Json::Num(a)])).collect())
}

/// Texte d'aide de chaque point à cliquer, dans l'ordre.
fn calib_help() -> Json {
    let mut out = vec![s("centre (bull)")];
    for (k, a) in spec(true).into_iter().skip(1) {
        let band = match k {
            Key::DoubleOut => "extérieur du double",
            Key::DoubleIn => "intérieur du double",
            Key::TripleOut => "extérieur du triple",
            _ => "intérieur du triple",
        };
        let wire = match a as u32 {
            9 => "20 et 1",
            99 => "6 et 10",
            189 => "3 et 19",
            _ => "11 et 14",
        };
        out.push(Json::Str(format!("{band} entre {wire}")));
    }
    Json::Arr(out)
}

pub struct App {
    pub settings: Settings,
    pub engine: Mutex<Engine>,
    pub traces: TraceStore,
    pub refs: Mutex<RefStore>,
    cams: Mutex<BTreeMap<String, Arc<Camera>>>,
    backend: Arc<dyn Backend>,
    notes: Mutex<mpsc::Sender<Note>>,
    /// Vers le hub (MQTT). Absent : les messages sont perdus (essais).
    pub out: OnceLock<Box<dyn Fn(Message) + Send + Sync>>,
    /// Vidéoprojecteur du même service, s'il tourne (mesure du retard des caméras).
    pub projector: OnceLock<Arc<Projector>>,
    health: Mutex<(f64, Vec<(String, Json)>)>,
    stop: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl App {
    /// Ouvre les données et démarre les fils du service : surveillance des prises, détection.
    pub fn start(settings: Settings, backend: Arc<dyn Backend>) -> std::io::Result<Arc<App>> {
        let (tx, rx) = mpsc::channel();
        let app = Arc::new(App {
            engine: Mutex::new(Engine::open(&settings.data_dir, Config::default())),
            traces: TraceStore::open(&settings.data_dir)?,
            refs: Mutex::new(RefStore::open(&settings.data_dir)),
            cams: Mutex::new(BTreeMap::new()),
            backend,
            notes: Mutex::new(tx),
            out: OnceLock::new(),
            projector: OnceLock::new(),
            health: Mutex::new((f64::MIN, Vec::new())),
            stop: AtomicBool::new(false),
            settings,
        });
        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| std::thread::Builder::new().name(name.into()).spawn(f).map(|_| ());
        let a = app.clone();
        spawn(
            "cameras",
            Box::new(move || {
                for note in rx {
                    match note {
                        Note::View => a.reassign(),
                        Note::Motion => a.publish_motion(),
                    }
                }
            }),
        )?;
        let a = app.clone();
        spawn(
            "prises",
            Box::new(move || {
                let mut n = 0u32;
                while !a.stop.load(Ordering::Relaxed) {
                    a.scan();
                    a.retry_unknown();
                    n += 1;
                    if n.is_multiple_of(10) {
                        a.publish_status("online"); // température à jour toutes les 30 s
                    }
                    for _ in 0..30 {
                        if a.stop.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }),
        )?;
        let a = app.clone();
        spawn("detection", Box::new(move || a.detect_loop()))?;
        Ok(app)
    }

    /// Arrête les fils du service (essais).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn engine(&self) -> MutexGuard<'_, Engine> {
        lock(&self.engine)
    }

    pub fn publish(&self, m: Message) {
        if let Some(f) = self.out.get() {
            f(m);
        }
    }

    pub fn ordered(&self) -> Vec<Arc<Camera>> {
        lock(&self.cams).values().cloned().collect()
    }

    pub fn get(&self, id: &str) -> Option<Arc<Camera>> {
        lock(&self.cams).get(id).cloned()
    }

    /// Ajoute les caméras branchées, retire celles qui ont disparu.
    pub fn scan(&self) {
        let found = self.backend.list();
        let mut changed = false;
        {
            let mut cams = lock(&self.cams);
            for (id, path) in found {
                if let std::collections::btree_map::Entry::Vacant(slot) = cams.entry(id) {
                    let cam = Camera::new(slot.key(), &path, self.backend.clone(), lock(&self.notes).clone());
                    cam.probe();
                    slot.insert(cam);
                    changed = true;
                }
            }
            let gone: Vec<String> = cams.iter().filter(|(_, c)| !c.plugged() && !c.streaming()).map(|(id, _)| id.clone()).collect();
            for id in gone {
                cams.remove(&id);
                changed = true;
            }
        }
        if changed {
            self.reassign();
        }
    }

    /// Caméra branchée mais pas reconnue (démarrage lent, exposition pas stable, erreur) : on réessaie.
    pub fn retry_unknown(&self) {
        let names = lock(&self.refs).names();
        if names.is_empty() {
            return;
        }
        let cams = self.ordered();
        let named: Vec<String> = cams.iter().filter_map(|c| c.label()).collect();
        if names.iter().all(|n| named.contains(n)) {
            return;
        }
        for c in cams {
            let info = c.info();
            if info.label.is_none() && info.plugged && !info.streaming && now() - c.probed() >= camera::RETRY_EVERY {
                println!("caméra {} pas reconnue{} : nouvel essai", c.id, info.error.map(|e| format!(" ({e})")).unwrap_or_default());
                c.probe();
            }
        }
    }

    /// Redonne son nom à chaque caméra d'après ce qu'elle voit.
    pub fn reassign(&self) {
        {
            let cams = lock(&self.cams);
            let refs = lock(&self.refs);
            let views: Vec<(String, Arc<identity::Features>)> = cams.values().filter_map(|c| Some((c.id.clone(), c.view()?))).collect();
            let seen: Vec<(String, &identity::Features)> = views.iter().map(|(id, f)| (id.clone(), &**f)).collect();
            let result = if seen.is_empty() || refs.refs.is_empty() { Vec::new() } else { identity::assign(&seen, &refs.features()) };
            for c in cams.values() {
                match result.iter().find(|r| r.0 == c.id) {
                    Some((_, label, score)) => c.set_label(label.clone(), *score),
                    None => c.set_label(None, 0),
                }
            }
        }
        self.publish_status("online");
    }

    /// Nomme la caméra d'après sa vue actuelle. Vide : oublie son nom. Faux : pas d'image.
    pub fn rename(&self, cam: &Arc<Camera>, name: &str) -> bool {
        let view = cam.fresh_view(5.0).or_else(|| {
            cam.probe();
            cam.wait_view(6.0)
        });
        {
            let mut refs = lock(&self.refs);
            if let Some(old) = cam.label().filter(|o| o != name) {
                let _ = refs.remove(&old);
            }
            if let (false, Some(v)) = (name.is_empty(), &view) {
                if let Err(e) = refs.set(name, &v.0) {
                    println!("nom de caméra non enregistré : {e}");
                }
            }
        }
        self.reassign();
        view.is_some() || name.is_empty()
    }

    /// Température du Pi et alertes d'alimentation (vcgencmd get_throttled), relues au plus toutes les 10 s.
    fn health(&self) -> Json {
        let mut h = lock(&self.health);
        if now() - h.0 >= 10.0 {
            let mut out = Vec::new();
            if let Some(t) = std::fs::read_to_string("/sys/class/thermal/thermal_zone0/temp").ok().and_then(|t| t.trim().parse::<f64>().ok()) {
                out.push(("temp".to_string(), round(t / 1000.0, 1)));
            }
            let flags = std::process::Command::new("vcgencmd").arg("get_throttled").output().ok().and_then(|o| {
                let text = String::from_utf8_lossy(&o.stdout).trim().to_string();
                u32::from_str_radix(text.split('=').nth(1)?.trim_start_matches("0x"), 16).ok()
            });
            if let Some(f) = flags {
                out.push(("undervoltage".into(), Json::Bool(f & 0x1 != 0)));
                out.push(("throttled".into(), Json::Bool(f & 0x6 != 0)));
                out.push(("undervoltageSinceBoot".into(), Json::Bool(f & 0x10000 != 0)));
            }
            *h = (now(), out);
        }
        Json::Obj(h.1.clone())
    }

    /// Notre adresse sur le réseau du hub.
    pub fn base_url(&self) -> String {
        let ip = std::net::UdpSocket::bind("0.0.0.0:0")
            .and_then(|u| {
                u.connect((self.settings.mqtt.0.as_str(), self.settings.mqtt.1))?;
                u.local_addr()
            })
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|_| std::fs::read_to_string("/etc/hostname").map(|h| h.trim().to_string()).unwrap_or_else(|_| "localhost".into()));
        format!("http://{ip}:{}", self.settings.port)
    }

    /// Statut annoncé au hub (message retenu).
    pub fn status(&self, state: &str) -> String {
        let (mode, detecting) = {
            let e = self.engine();
            (e.mode(), e.detecting(now()))
        };
        let cams = self.ordered().iter().map(|c| (c.id.clone(), opt(c.label(), Json::Str))).collect();
        obj(vec![
            ("state", s(state)),
            ("mode", s(mode)),
            ("detecting", Json::Bool(detecting)),
            ("version", s(&self.settings.version)),
            ("preview", Json::Str(self.base_url())),
            ("cams", Json::Obj(cams)),
            ("health", self.health()),
        ])
        .compact()
    }

    pub fn publish_status(&self, state: &str) {
        self.publish(Message::new(STATUS_TOPIC, self.status(state), 1, true));
    }

    fn publish_motion(&self) {
        let cams = self.ordered().iter().map(|c| (c.id.clone(), Json::Bool(c.moving()))).collect();
        self.publish(Message::new(MOTION_TOPIC, Json::Obj(cams).compact(), 0, false));
    }

    fn cam_status(&self, cam: &Camera, engine: &Engine) -> Json {
        let info = cam.info();
        let cal = info.label.as_deref().and_then(|l| engine.calibs.get(l));
        obj(vec![
            ("id", s(&cam.id)),
            ("label", opt(info.label.clone(), Json::Str)),
            ("calibrated", Json::Bool(cal.is_some())),
            ("calib", opt(cal, calib_json)),
            ("error_px", opt(cal, |c| round(c.error(), 1))),
            ("recognized", Json::Bool(info.label.is_some())),
            ("match", Json::Num(info.matched as f64)),
            ("motion", round(info.motion, 3)),
            ("moving", Json::Bool(info.motion > camera::MOVING)),
            ("online", Json::Bool(info.plugged && info.error.is_none())),
            ("streaming", Json::Bool(info.streaming)),
            ("fps", round(info.fps, 1)),
            ("width", opt(info.size, |z| Json::Num(z.0 as f64))),
            ("height", opt(info.size, |z| Json::Num(z.1 as f64))),
            ("error", opt(info.error, Json::Str)),
        ])
    }

    fn cams_status(&self, engine: &Engine) -> Json {
        Json::Arr(self.ordered().iter().map(|c| self.cam_status(c, engine)).collect())
    }

    /// État de la détection, pour la page /calib.
    pub fn detect_status(&self) -> Json {
        let e = self.engine();
        let t = now();
        obj(vec![
            ("mode", s(e.mode())),
            ("detecting", Json::Bool(e.detecting(t))),
            ("playing", Json::Bool(e.playing)),
            ("test", Json::Num((e.test_until - t).max(0.0).floor())),
            ("darts", Json::Num(e.detector.darts() as f64)),
            ("events", Json::Arr(e.events.clone())),
            ("points", calib_help()),
            ("spec", spec_json(true)),
            ("legacy", spec_json(false)),
            ("rings", rings_json(&e.calibs.rings(), None)),
            ("rings_standard", rings_json(&Rings::default(), None)),
            ("cams", self.cams_status(&e)),
        ])
    }

    /// Ce que le cœur du service demande : messages pour le hub, trace à garder, extinction.
    pub fn dispatch(self: &Arc<Self>, outs: Vec<Out>) {
        for o in outs {
            match o {
                Out::Publish(m) => self.publish(m),
                Out::Dart { trace, .. } => self.traces.save(trace),
                Out::Status => self.publish_status("online"),
                Out::Power(action) => self.power(&action),
                // Les images du moment demandent d'attendre les caméras : dans un fil à part.
                Out::Mark(d) => {
                    let a = self.clone();
                    std::thread::spawn(move || a.mark(&d));
                }
                Out::Truth(d) => {
                    let a = self.clone();
                    std::thread::spawn(move || a.truth(&d));
                }
            }
        }
    }

    /// Message reçu du hub ou du projecteur.
    pub fn on_message(self: &Arc<Self>, m: &Message) {
        let outs = self.engine().on_message(m, epoch_ms());
        self.dispatch(outs);
    }

    /// À dire au hub à chaque connexion : notre statut et les réglages du mode Debug.
    pub fn hello(&self) -> Vec<Message> {
        vec![Message::new(STATUS_TOPIC, self.status("online"), 1, true), self.engine().debug.state_message()]
    }

    fn power(&self, action: &str) {
        let dry = self.settings.dry_power;
        let run = |args: &[&str]| {
            if !dry {
                if let Err(e) = std::process::Command::new("sudo").arg("-n").args(args).spawn() {
                    println!("demande du hub : commande refusée ({e})");
                }
            }
        };
        match action {
            // Mise à jour et reset usine : dans leur propre unité systemd, pour survivre à l'arrêt de ce service.
            "update" | "factory-reset" => {
                println!("demande du hub : {action}{}", if dry { " (essai)" } else { "" });
                if action == "factory-reset" {
                    self.publish_status("offline");
                }
                let unit = format!("--unit=thibsdarts-{action}-now");
                if action == "update" {
                    run(&["systemd-run", "--collect", &unit, "/usr/local/sbin/thibsdarts-update", "--force"]);
                } else {
                    run(&["systemd-run", "--collect", &unit, "/usr/local/sbin/thibsdarts-factory-reset"]);
                }
            }
            "poweroff" | "reboot" => {
                println!("demande du hub : {action}{}", if dry { " (essai, rien ne s’éteint)" } else { "" });
                self.publish_status("offline");
                run(&["systemctl", action]);
            }
            _ => {}
        }
    }

    /// Images du moment de chaque caméra branchée (hors partie, elles dorment : on les réveille).
    fn now_frames(&self) -> Vec<(String, Shot)> {
        let cams: Vec<Arc<Camera>> = self.ordered().into_iter().filter(|c| c.plugged()).collect();
        for c in &cams {
            c.touch();
        }
        let mut out = Vec::new();
        for c in &cams {
            let mut g = Gray::new();
            if c.wait_shot(3.0).is_some_and(|shot| shot.full(&mut g)) {
                out.push((c.label().unwrap_or_default(), Shot::One(g)));
            }
        }
        out
    }

    fn last_events(&self) -> Json {
        let e = self.engine();
        Json::Arr(e.events[e.events.len().saturating_sub(5)..].to_vec())
    }

    fn capture(&self, text: &str, frames: Vec<(String, Shot)>, extra: Vec<(String, Json)>, kind: &str) {
        let m = self.engine().debug.capture(text, frames, extra, Some(kind), epoch_ms());
        if let Some(m) = m {
            self.publish(m);
        }
    }

    /// Bouton Signaler du hub (mode Debug) : images du moment de chaque caméra.
    pub fn mark(&self, d: &Json) {
        println!("debug : signalé depuis le hub");
        let extra = vec![("game".to_string(), d.get("game").cloned().unwrap_or(Json::Null)), ("derniers".to_string(), self.last_events())];
        self.capture("signalé depuis le hub", self.now_frames(), extra, "SIGNALE");
    }

    /// Vérité donnée sur le hub en mode Debug : rangée avec les photos de la fléchette détectée
    /// (trace), ou celles du moment pour une fléchette que les caméras n'ont pas vue.
    pub fn truth(&self, d: &Json) {
        let kind = match d.get("kind") {
            None => "?".to_string(),
            k => text_of(k),
        };
        let (detected, real) = (text_of(d.get("detected")), text_of(d.get("real")));
        let text = match kind.as_str() {
            "correction" => format!("correction : détectée {detected}, en vrai {real}"),
            "fantome" => format!("fantôme : {detected} détectée alors que rien n'a été tiré"),
            "manuelle" => format!("pas détectée : {real} posée à la main"),
            _ => format!("vérité {kind}"),
        };
        println!("debug : {text}");
        let mut frames = Vec::new();
        let trace = match d.get("trace") {
            Some(Json::Str(id)) if id.len() == 36 => self.traces.path(id),
            _ => None,
        };
        if let Some(dir) = trace {
            for name in PRESET_NAMES {
                let read = |k: &str| {
                    let mut g = Gray::new();
                    let jpg = std::fs::read(dir.join(format!("{}-{k}.jpg", slug(name)))).ok()?;
                    camera::decode_full(&jpg, &mut g).then_some(g)
                };
                if let (Some(a), Some(b)) = (read("avant"), read("apres")) {
                    frames.push((name.to_string(), Shot::Pair(a, b)));
                }
            }
        }
        if frames.is_empty() {
            frames = self.now_frames();
        }
        let extra = vec![("verite".to_string(), d.clone()), ("derniers".to_string(), self.last_events())];
        self.capture(&text, frames, extra, &format!("verite-{kind}"));
    }

    /// Fléchette annulée sur le hub : sortie de l'apprentissage ; un coup fantôme garde sa trace.
    pub fn cancel(&self, id: &str, reason: &str, game: Option<String>) -> Option<Json> {
        let found = self.engine().learner.cancel(id, reason).unwrap_or(false);
        let mut ghost = None;
        if reason == "fantome" {
            let extra: Vec<(String, Json)> = game.into_iter().map(|g| ("game".to_string(), Json::Str(g))).collect();
            ghost = self.traces.keep_ghost(id, &extra, epoch_ms());
            let what = ghost.as_ref().and_then(|g| g.get("segment")).map_or(id.to_string(), |v| text_of(Some(v)));
            println!("coup fantôme signalé : {what}");
            self.engine().event(vec![("type".into(), s("fantome")), ("id".into(), s(id))], epoch_ms());
        }
        (found || ghost.is_some()).then(|| obj(vec![("id", s(id)), ("reason", s(reason)), ("kept", Json::Bool(ghost.is_some()))]))
    }

    /// Lit les caméras calibrées à la cadence de détection et les passe au détecteur.
    fn detect_loop(self: Arc<Self>) {
        let period = 1.0 / self.settings.detect_fps;
        let mut tick = now();
        while !self.stop.load(Ordering::Relaxed) {
            // Cadence fixe (le temps de calcul est compté dedans), sans dépasser celle des caméras.
            tick = (tick + period).max(now());
            std::thread::sleep(Duration::from_secs_f64((tick - now()).max(0.0)));
            let now_ms = epoch_ms();
            let mut engine = self.engine();
            if !engine.ready(now(), now_ms) {
                continue;
            }
            let mut shots = Vec::new();
            for cam in self.ordered() {
                let Some(label) = cam.label() else { continue };
                if engine.calibs.get(&label).is_none() || !cam.plugged() {
                    continue;
                }
                cam.touch_detect();
                if let Some(shot) = cam.ready_shot().filter(|f| f.small.is_some()) {
                    shots.push((label, shot));
                }
            }
            if shots.is_empty() {
                continue;
            }
            type Full = Box<dyn FnMut(&mut Gray)>;
            let mut fulls: Vec<Full> = shots
                .iter()
                .map(|(_, shot)| {
                    let jpeg = shot.jpeg.clone();
                    Box::new(move |out: &mut Gray| {
                        camera::decode_full(&jpeg, out);
                    }) as Full
                })
                .collect();
            let mut inputs: Vec<Input> = shots
                .iter()
                .zip(fulls.iter_mut())
                .filter_map(|((label, shot), full)| Some(Input { label, seq: shot.seq, small: shot.small.as_deref()?, size: shot.size, full: full.as_mut() }))
                .collect();
            let outs = engine.step(&mut inputs, now(), now_ms);
            drop(inputs);
            drop(engine);
            self.dispatch(outs);
        }
    }

    fn body(req: &Request) -> Option<Json> {
        let text = std::str::from_utf8(&req.body).ok()?;
        let j = if text.trim().is_empty() { Json::Obj(Vec::new()) } else { Json::parse(text)? };
        j.obj().is_some().then_some(j)
    }

    /// Retard des caméras : la page du projecteur passe au noir (puis revient) à un instant connu,
    /// on mesure quand chaque caméra le voit arriver ici. Compte aussi l'affichage de la page et
    /// du projecteur (quelques dizaines de ms).
    pub fn lag_test(self: &Arc<Self>, rounds: usize) -> Json {
        let Some(projector) = self.projector.get() else { return obj(vec![("error", s("projecteur absent"))]) };
        let before = projector.last("debug").unwrap_or_else(|| obj(vec![("on", Json::Bool(false)), ("projector", Json::Bool(true))]));
        let with = |on: bool| {
            let mut d = before.clone();
            if let Json::Obj(o) = &mut d {
                o.retain(|e| e.0 != "projector");
                o.push(("projector".into(), Json::Bool(on)));
            }
            d
        };
        let cams: Vec<Arc<Camera>> = self.ordered().into_iter().filter(|c| c.plugged()).collect();
        let name = |c: &Camera| c.label().unwrap_or_else(|| c.id.clone());
        let touch = || cams.iter().for_each(|c| c.touch());
        let pause = |seconds: f64| {
            let end = now() + seconds;
            while now() < end {
                touch();
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        // Luminosité du milieu de l'image (lue en 1/8 dans le JPEG : presque rien à calculer).
        let mut dc = Gray::new();
        let mut level = |shot: &camera::Shot| {
            dartjpeg::Frame::parse(&shot.jpeg).ok()?.luma_dc(&mut dc).ok()?;
            let (w, h) = (dc.width, dc.height);
            let (mut sum, mut n) = (0u64, 0u64);
            for y in h / 4..3 * h / 4 {
                for &v in &dc.row(y)[w / 4..3 * w / 4] {
                    sum += v as u64;
                    n += 1;
                }
            }
            (n > 0).then(|| sum as f64 / n as f64)
        };
        pause(1.0);
        let mut out: Vec<Vec<Json>> = vec![Vec::new(); cams.len()];
        for r in 0..rounds * 2 {
            let dark = r % 2 == 0;
            let shots: Vec<Option<camera::Shot>> = cams.iter().map(|c| c.shot()).collect();
            let base: Vec<Option<f64>> = shots.iter().map(|s| s.as_ref().and_then(&mut level)).collect();
            let mut seen: Vec<u64> = shots.iter().map(|s| s.as_ref().map_or(0, |s| s.seq)).collect();
            let mut found: Vec<Option<f64>> = vec![None; cams.len()];
            let t0 = now();
            projector.send("debug", &with(!dark), false);
            while found.iter().any(Option::is_none) && now() - t0 < 3.0 {
                touch();
                for (k, c) in cams.iter().enumerate() {
                    let Some(shot) = c.shot().filter(|s| found[k].is_none() && s.seq != seen[k]) else { continue };
                    seen[k] = shot.seq;
                    if let (Some(v), Some(b)) = (level(&shot), base[k]) {
                        if (v - b).abs() > f64::max(8.0, 0.12 * b) {
                            found[k] = Some(((shot.t - t0) * 1000.0).round());
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(3));
            }
            for (k, f) in found.iter().enumerate() {
                out[k].push(obj(vec![(if dark { "noir" } else { "retour" }, opt(*f, Json::Num))]));
            }
            pause(1.5);
        }
        projector.send("debug", &before, true);
        obj(vec![
            ("cams", Json::Obj(cams.iter().zip(out).map(|(c, v)| (name(c), Json::Arr(v))).collect())),
            ("fps", Json::Obj(cams.iter().map(|c| (name(c), round(c.info().fps, 1))).collect())),
        ])
    }

    /// Une requête HTTP : pages, images et réglages.
    pub fn handle(self: &Arc<Self>, req: &Request, reply: &mut Reply) -> std::io::Result<()> {
        let parts = req.parts();
        let json = |reply: &mut Reply, j: &Json| reply.json(200, &j.compact());
        match (req.method.as_str(), &parts[..]) {
            ("GET", [] | ["calib"]) => reply.send(200, "text/html; charset=utf-8", CALIB_PAGE.as_bytes()),
            ("GET", ["detect"]) => json(reply, &self.detect_status()),
            ("GET", ["lagtest"]) => json(reply, &self.lag_test(3)),
            ("GET", ["status"]) => {
                let cams = self.cams_status(&self.engine());
                let known = lock(&self.refs).names().into_iter().map(Json::Str).collect();
                let body = obj(vec![
                    ("version", s(&self.settings.version)),
                    ("preview", Json::Str(self.base_url())),
                    ("presets", Json::Arr(PRESET_NAMES.iter().map(|n| s(n)).collect())),
                    ("known", Json::Arr(known)),
                    ("cams", cams),
                ]);
                json(reply, &body)
            }
            ("GET", ["traces"]) => json(reply, &self.traces.list()),
            // Coups fantômes signalés depuis le hub (le plus récent en premier).
            ("GET", ["fantomes"]) => {
                let text = std::fs::read_to_string(self.settings.data_dir.join("fantomes.jsonl")).unwrap_or_default();
                let lines: Option<Vec<Json>> = text.lines().filter(|l| !l.trim().is_empty()).map(Json::parse).collect();
                let mut lines = lines.unwrap_or_default();
                lines.reverse();
                lines.truncate(200);
                json(reply, &Json::Arr(lines))
            }
            ("GET", ["learning"]) => json(reply, &self.engine().learner.stats()),
            // Mesures de chaque caméra pour cette fléchette.
            ("GET", ["trace", id]) => match self.traces.get(id) {
                Some(t) => json(reply, &t),
                None => reply.json(404, "{\"error\": \"trace introuvable\"}"),
            },
            // Image de la caméra pour cette fléchette, repères dessinés à la demande.
            ("GET", ["trace", id, file]) if file.ends_with(".jpg") => match self.trace_image(id, &file[..file.len() - 4], req) {
                Some(jpg) => reply.send(200, "image/jpeg", &jpg),
                None => reply.json(404, "{\"error\": \"image introuvable\"}"),
            },
            ("GET", ["cam", file]) => {
                let (id, ext) = file.split_once('.').unwrap_or((file, ""));
                match (self.get(id), ext) {
                    (Some(cam), "jpg") => self.snapshot(&cam, reply),
                    (Some(cam), "mjpg") => self.stream(&cam, reply),
                    _ => reply.json(404, "{\"error\": \"introuvable\"}"),
                }
            }
            ("GET", ["cam", id, file @ ("full.jpg" | "calib.jpg")]) => match self.get(id) {
                Some(cam) => self.full(&cam, *file == "calib.jpg", reply),
                None => reply.json(404, "{\"error\": \"introuvable\"}"),
            },
            // Détection active 10 min sans partie (page /calib).
            ("POST", ["detect"]) => {
                let Some(b) = Self::body(req) else { return reply.json(400, "{\"error\": \"json\"}") };
                let on = b.get("test").is_some_and(|v| !matches!(v, Json::Null | Json::Bool(false)) && v.num() != Some(0.0));
                self.engine().set_test(on, now());
                self.publish_status("online");
                json(reply, &self.detect_status())
            }
            // Vraie fléchette donnée sur le hub (x, y si touchée sur la cible).
            ("POST", ["trace", id, "correct"]) => {
                let int = |b: &Json, k: &str| b.get(k).and_then(Json::num).filter(|v| v.fract() == 0.0 && (0.0..=60.0).contains(v)).map(|v| v as u32);
                let parsed = Self::body(req).and_then(|b| {
                    let at = |k: &str| match b.get(k) {
                        None | Some(Json::Null) => Some(None),
                        Some(v) => v.num().map(Some),
                    };
                    Some((int(&b, "number")?, int(&b, "multiplier")?, at("x")?, at("y")?))
                });
                let Some((n, m, x, y)) = parsed else { return reply.json(400, "{\"error\": \"correction\"}") };
                let truth = x.zip(y).map(|(x, y)| [x, y]);
                let result = self.engine().correct(id, n, m, truth, epoch_ms());
                match result {
                    Some(r) => json(reply, &r),
                    None => reply.json(404, "{\"error\": \"fléchette inconnue\"}"),
                }
            }
            // Fléchette annulée sur le hub.
            ("POST", ["trace", id, "cancel"]) => {
                let Some(b) = Self::body(req) else { return reply.json(400, "{\"error\": \"json\"}") };
                let reason = match b.get("reason") {
                    Some(Json::Str(r)) if !r.is_empty() => r.clone(),
                    None | Some(Json::Null | Json::Bool(false)) => "annulation".into(),
                    Some(Json::Str(_)) => "annulation".into(),
                    Some(other) => other.compact(),
                };
                if reason != "fantome" && reason != "annulation" {
                    return reply.json(400, "{\"error\": \"raison\"}");
                }
                let game = b.get("game").filter(|g| !matches!(g, Json::Null | Json::Bool(false))).map(|g| text_of(Some(g)).chars().take(80).collect::<String>());
                match self.cancel(id, &reason, game.filter(|g| !g.is_empty())) {
                    Some(r) => json(reply, &r),
                    None => reply.json(404, "{\"error\": \"fléchette inconnue\"}"),
                }
            }
            // Oublie les ajustements appris (les exemples restent).
            ("POST", ["learning", "reset"]) => {
                let mut e = self.engine();
                if let Err(err) = e.reset_learning(epoch_ms()) {
                    println!("apprentissage : {err}");
                }
                json(reply, &e.learner.stats())
            }
            // Points cliqués (pleine résolution) ; [] : oublie la calibration.
            ("POST", ["cam", id, "calib"]) => match self.get(id) {
                Some(cam) => self.calibrate(&cam, req, reply),
                None => reply.json(404, "{\"error\": \"introuvable\"}"),
            },
            // La caméra garde ce nom même changée de prise.
            ("POST", ["cam", id, "name"]) => {
                let Some(cam) = self.get(id) else { return reply.json(404, "{\"error\": \"introuvable\"}") };
                let Some(b) = Self::body(req) else { return reply.json(400, "{\"error\": \"nom\"}") };
                let name: String = match b.get("name") {
                    Some(Json::Str(n)) => n.trim().chars().take(24).collect(),
                    _ => String::new(),
                };
                if !self.rename(&cam, &name) {
                    return reply.json(503, "{\"error\": \"camera\"}");
                }
                json(reply, &self.cam_status(&cam, &self.engine()))
            }
            _ => reply.json(404, "{\"error\": \"introuvable\"}"),
        }
    }

    fn trace_image(&self, id: &str, want: &str, req: &Request) -> Option<Vec<u8>> {
        let (dir, trace) = (self.traces.path(id)?, self.traces.get(id)?);
        let name = trace.get("cams")?.obj()?.iter().map(|(n, _)| n.clone()).find(|n| slug(n) == want)?;
        let view = if req.param("view") == Some("avant") { "avant" } else { "apres" };
        let (overlay, zoom) = (req.param("overlay") != Some("0"), req.param("zoom") == Some("1"));
        let jpg = std::fs::read(dir.join(format!("{want}-{view}.jpg"))).ok()?;
        if !overlay && !zoom {
            return Some(jpg); // l'image telle qu'elle a été gardée
        }
        let mut gray = Gray::new();
        if !camera::decode_full(&jpg, &mut gray) {
            return None;
        }
        let mask = std::fs::read(dir.join(format!("{want}-masque.png"))).ok().and_then(|p| crate::png::read_gray(&p));
        let cal = self.engine().calibs.get(&name).cloned();
        Some(draw::trace_image(&gray, &trace, &name, cal.as_ref(), mask.as_ref(), overlay, zoom)?.to_jpeg(88))
    }

    fn calibrate(&self, cam: &Arc<Camera>, req: &Request, reply: &mut Reply) -> std::io::Result<()> {
        let info = cam.info();
        let Some(label) = info.label else { return reply.json(409, "{\"error\": \"nomme d'abord la caméra\"}") };
        let bad = "{\"error\": \"points incohérents (5 ou 8 points, sur les bonnes bandes)\"}";
        let points: Option<Vec<[f64; 2]>> = Self::body(req).and_then(|b| match b.get("points") {
            None | Some(Json::Null) => Some(Vec::new()),
            Some(p) => p
                .arr()?
                .iter()
                .map(|p| {
                    let p = p.arr()?;
                    Some([p.first()?.num()?, p.get(1)?.num()?])
                })
                .collect(),
        });
        let Some(points) = points else { return reply.json(400, bad) };
        let cal = if points.is_empty() {
            None
        } else {
            match Calibrated::new(&points, info.size.unwrap_or((1280, 720))) {
                Ok(c) => Some(c),
                Err(_) => return reply.json(400, bad),
            }
        };
        let error_px = opt(cal.as_ref(), |c| round(c.error(), 1));
        if let Err(e) = self.engine().set_calibration(&label, cal) {
            println!("calibration non enregistrée : {e}");
        }
        self.publish_status("online");
        let mut body = self.cam_status(cam, &self.engine());
        if let Json::Obj(fields) = &mut body {
            if let Some(f) = fields.iter_mut().find(|(k, _)| k == "error_px") {
                f.1 = error_px;
            }
        }
        reply.json(200, &body.compact())
    }

    /// Image pleine résolution, avec la cible calibrée dessinée par-dessus si `overlay`.
    fn full(&self, cam: &Arc<Camera>, overlay: bool, reply: &mut Reply) -> std::io::Result<()> {
        let unavailable = "{\"error\": \"camera\"}";
        if !cam.plugged() {
            return reply.json(503, unavailable);
        }
        cam.touch();
        let Some(shot) = cam.wait_ready(8.0).or_else(|| cam.shot()) else { return reply.json(503, unavailable) };
        let cal = if overlay { cam.label().and_then(|l| self.engine().calibs.get(&l).cloned()) } else { None };
        let Some(cal) = cal else {
            // Sans repères : l'image de la caméra telle quelle, en couleur, sans la décoder.
            let fixed = dartjpeg::with_standard_tables(&shot.jpeg);
            return reply.send(200, "image/jpeg", fixed.as_deref().unwrap_or(&shot.jpeg));
        };
        let mut gray = Gray::new();
        if !shot.full(&mut gray) {
            return reply.json(503, unavailable);
        }
        let mut img = draw::Rgb::from_gray(&gray);
        draw::draw_board(&mut img, &cal, draw::YELLOW, true);
        reply.send(200, "image/jpeg", &img.to_jpeg(88))
    }

    fn snapshot(&self, cam: &Arc<Camera>, reply: &mut Reply) -> std::io::Result<()> {
        if !cam.plugged() {
            return reply.json(503, "{\"error\": \"camera\"}");
        }
        cam.touch();
        let seq = cam.wait_preview(u64::MAX, 0.0).0;
        match cam.wait_preview(seq, 8.0).1 {
            Some(jpeg) => reply.send(200, "image/jpeg", &jpeg),
            None => reply.json(503, "{\"error\": \"camera\"}"),
        }
    }

    fn stream(&self, cam: &Arc<Camera>, reply: &mut Reply) -> std::io::Result<()> {
        if !cam.plugged() {
            return reply.json(503, "{\"error\": \"camera\"}");
        }
        let mut seq = u64::MAX;
        reply.mjpeg(|| loop {
            if !cam.plugged() || self.stop.load(Ordering::Relaxed) {
                return None;
            }
            cam.touch();
            let (new, jpeg) = cam.wait_preview(seq, 3.0);
            match jpeg {
                Some(j) if new != seq => {
                    seq = new;
                    return Some(j);
                }
                _ => {
                    let info = cam.info();
                    if !info.streaming && info.error.is_some() {
                        return None;
                    }
                }
            }
        })
    }
}

fn calib_json(c: &Calibrated) -> Json {
    obj(vec![
        ("points", Json::Arr(c.points.iter().map(|p| Json::Arr(vec![Json::Num(p[0]), Json::Num(p[1])])).collect())),
        ("size", Json::Arr(vec![Json::Num(c.size.0 as f64), Json::Num(c.size.1 as f64)])),
        ("rings", rings_json(&c.rings, Some(1))),
    ])
}
