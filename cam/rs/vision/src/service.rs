//! Cœur du service vision, sans caméra ni réseau : il reçoit les images et les messages du hub,
//! et rend les messages à publier. Reprend `Registry` de `server.py` (détection pendant une partie
//! ou un test, pause pendant les animations du projecteur, fléchettes et retraits envoyés au hub,
//! apprentissage des corrections).

use crate::board::{dart_at, segment_name};
use crate::debugmode::{self, DebugMode, Shot};
use crate::detector::{Config, Detector, Event, Frames, Throw};
use crate::json::Json;
use crate::learning::{ExObs, Learner, Model};
use crate::mqtt::Message;
use crate::store::CalibStore;
use crate::traces::{Trace, TraceCam};
use crate::{Calibration, Gray, Obs};
use std::path::Path;

pub const DART_TOPIC: &str = "thibsdarts/cam/dart";
pub const TAKEOUT_TOPIC: &str = "thibsdarts/cam/takeout";
pub const STATUS_TOPIC: &str = "thibsdarts/cam/status";
pub const MOTION_TOPIC: &str = "thibsdarts/cam/motion";
pub const CMD_TOPIC: &str = "thibsdarts/cam/cmd";
pub const STATE_TOPIC: &str = "thibsdarts/hub/state";
/// hub -> cam : joueur suivant (fin de tour), non retenu.
pub const TURN_TOPIC: &str = "thibsdarts/hub/turn";
/// Le vidéoprojecteur annonce ses animations : la détection attend que l'image redevienne fixe,
/// plus le temps que l'exposition des caméras se recale.
pub const LIGHT_TOPIC: &str = "thibsdarts/projector/light";
/// Une caméra en bas (6 h), les deux autres à un tiers du tour de chaque côté (10 h et 2 h).
pub const PRESET_NAMES: [&str; 3] = ["Bas", "Haut gauche", "Haut droite"];
/// Mode test de la page /calib : détection active sans partie, pendant 10 min.
pub const TEST_DURATION: f64 = 600.0;
/// Caméras suivies en même temps par la détection.
pub const SLOTS: usize = 6;

/// Image d'une caméra calibrée, pour un pas de détection.
pub struct Input<'a> {
    /// Nom de la caméra ("Bas"...).
    pub label: &'a str,
    /// Numéro de l'image : sert à savoir si elle est nouvelle.
    pub seq: u64,
    /// Petite image (réduite par 4 puis floutée).
    pub small: &'a Gray,
    /// Taille de l'image pleine résolution.
    pub size: (u32, u32),
    /// Donne l'image pleine résolution, seulement quand la détection en a besoin.
    pub full: &'a mut dyn FnMut(&mut Gray),
}

/// Ce que le service doit faire après un pas ou un message.
#[derive(Debug)]
pub enum Out {
    /// Message à publier sur MQTT.
    Publish(Message),
    /// Fléchette comptée : pour la trace et le mode Debug (les images sont encore dans le détecteur).
    Dart { id: String, segment: String, throw: Box<Throw>, cams: Vec<String>, trace: Box<Trace> },
    /// Le statut retenu est à republier.
    Status,
    /// Demande du hub : "poweroff", "reboot", "update" ou "factory-reset".
    Power(String),
    /// Mode Debug, bouton Signaler du hub : garder les images du moment de chaque caméra.
    Mark(Json),
    /// Mode Debug, vérité donnée sur le hub : à ranger avec les photos de la fléchette.
    Truth(Json),
}

pub struct Engine {
    pub calibs: CalibStore,
    pub learner: Learner,
    pub detector: Detector,
    pub debug: DebugMode,
    /// Partie en cours (dit par le hub).
    pub playing: bool,
    /// Fin du mode test (horloge du service, en secondes).
    pub test_until: f64,
    /// ms depuis 1970 : animation du projecteur en cours jusque-là.
    pub light_until: i64,
    /// L'image projetée a changé pour de bon : nouveau fond après la pause.
    pub rebase: bool,
    pub light_settle_ms: i64,
    /// Dernières fléchettes et retraits, pour la page /calib.
    pub events: Vec<Json>,
    /// Nom de la caméra de chaque place du détecteur.
    slots: Vec<String>,
    was: bool,
    seen: Vec<Option<u64>>,
}

fn now_text(v: f64, n: usize) -> String {
    format!("{v:.n$}")
}

/// Identifiant aléatoire au format UUID version 4.
pub fn new_id() -> String {
    use std::io::Read;
    let mut b = [0u8; 16];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).is_err() {
        // Pas de source d'aléa du système : l'heure et un compteur suffisent à ne pas se répéter.
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) as u128;
        b = (t.wrapping_mul(0x9E37_79B9_7F4A_7C15_F39C_C060_5CED_C835) ^ (n << 64) ^ std::process::id() as u128).to_be_bytes();
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// Message d'une fléchette pour le hub (contrat : cam/README.md), écrit comme la version Python.
pub fn dart_message(id: &str, ts: i64, number: u32, multiplier: u32, at: Option<[f64; 2]>, source: &str) -> String {
    let mut m = format!(
        "{{\"id\": {}, \"ts\": {ts}, \"segment\": \"{}\", \"number\": {number}, \"multiplier\": {multiplier}, \"score\": {}, \"source\": {}",
        Json::Str(id.into()).compact(),
        segment_name(number, multiplier),
        number * multiplier,
        Json::Str(source.into()).compact()
    );
    if let Some([x, y]) = at {
        m.push_str(&format!(", \"x\": {}, \"y\": {}", now_text(x, 1), now_text(y, 1)));
    }
    m.push('}');
    m
}

impl Engine {
    pub fn open(data_dir: &Path, cfg: Config) -> Self {
        let mut e = Self {
            calibs: CalibStore::open(data_dir),
            learner: Learner::open(data_dir),
            detector: Detector::new(SLOTS, cfg),
            debug: DebugMode::open(data_dir),
            playing: false,
            test_until: 0.0,
            light_until: 0,
            rebase: false,
            light_settle_ms: std::env::var("LIGHT_SETTLE_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(300),
            events: Vec::new(),
            slots: Vec::new(),
            was: false,
            seen: vec![None; SLOTS],
        };
        e.refresh_model();
        e
    }

    /// "vision" dès qu'une caméra est calibrée, "sim" sinon.
    pub fn mode(&self) -> &'static str {
        if self.calibs.cals.is_empty() {
            "sim"
        } else {
            "vision"
        }
    }

    pub fn detecting(&self, now: f64) -> bool {
        self.mode() == "vision" && (self.playing || now < self.test_until)
    }

    pub fn segment(&self, x: f64, y: f64) -> String {
        let (n, m) = dart_at(x, y, &self.calibs.rings());
        segment_name(n, m)
    }

    /// Le modèle appris (ou aucun s'il est vide) est donné à la détection.
    fn refresh_model(&mut self) {
        let model: Model = self.learner.model.clone();
        if model.is_empty() {
            self.detector.adjust = None;
            return;
        }
        let slots = self.slots.clone();
        self.detector.adjust = Some(Box::new(move |obs: &mut [Obs]| {
            for o in obs {
                let (tip, weight) = model.adjust(slots.get(o.cam).map_or("", String::as_str), o.tip);
                o.tip = tip;
                o.weight = weight;
            }
        }));
    }

    /// Place de cette caméra dans le détecteur. `None` : toutes les places sont prises.
    fn slot_of(&mut self, label: &str) -> Option<usize> {
        if let Some(i) = self.slots.iter().position(|s| s == label) {
            return Some(i);
        }
        let i = if self.slots.len() < SLOTS {
            self.slots.push(label.into());
            self.slots.len() - 1
        } else {
            // Place d'une caméra qui n'est plus calibrée (renommée ou oubliée).
            let i = self.slots.iter().position(|s| self.calibs.get(s).is_none())?;
            self.slots[i] = label.into();
            self.detector.forget(i);
            i
        };
        self.seen[i] = None;
        self.detector.names = self.slots.clone();
        self.refresh_model();
        Some(i)
    }

    /// Faut-il regarder les caméras maintenant ? Hors partie, pendant une animation du projecteur
    /// ou juste après un changement d'image projetée : non.
    /// `now` : horloge du service en secondes ; `now_ms` : ms depuis 1970.
    pub fn ready(&mut self, now: f64, now_ms: i64) -> bool {
        if !self.detecting(now) {
            if self.was {
                self.detector.reset();
            }
            self.was = false;
            return false;
        }
        if !self.was {
            self.detector.reset();
            self.was = true;
        }
        if now_ms < self.light_until + self.light_settle_ms {
            // Image projetée en mouvement : on ne regarde pas, le fond reste celui d'avant.
            return false;
        }
        if self.rebase {
            self.rebase = false;
            self.detector.reset();
            return false;
        }
        true
    }

    /// Un pas de détection sur les caméras calibrées et prêtes. À n'appeler que si `ready()`.
    pub fn step(&mut self, inputs: &mut [Input], now: f64, now_ms: i64) -> Vec<Out> {
        let mut smalls: Vec<Option<&Gray>> = vec![None; SLOTS];
        let mut cals: Vec<Option<&Calibration>> = vec![None; SLOTS];
        type Full<'f> = Option<&'f mut dyn FnMut(&mut Gray)>;
        let mut fulls: Vec<Full> = (0..SLOTS).map(|_| None).collect();
        let mut fresh = false;
        let mut placed = Vec::new();
        for inp in inputs.iter() {
            let ok = self.calibs.get(inp.label).is_some_and(|c| c.size == inp.size);
            placed.push(if ok { self.slot_of(inp.label) } else { None });
        }
        for (inp, slot) in inputs.iter_mut().zip(&placed) {
            let Some(i) = *slot else { continue };
            fresh |= self.seen[i] != Some(inp.seq);
            self.seen[i] = Some(inp.seq);
            smalls[i] = Some(inp.small);
            cals[i] = self.calibs.get(inp.label).map(|c| &c.cal);
            fulls[i] = Some(&mut *inp.full);
        }
        if !fresh {
            return Vec::new();
        }
        let mut full = |i: usize, out: &mut Gray| {
            if let Some(f) = fulls[i].as_mut() {
                f(out)
            }
        };
        let ev = self.detector.step(Frames { smalls: &smalls, cals: &cals, full: &mut full }, now);
        let present: Vec<usize> = placed.iter().flatten().copied().collect();
        let mut outs = Vec::new();
        for m in &self.detector.logs {
            println!("{m}");
            if self.debug.on {
                // Mode Debug : chaque décision garde les photos de chaque caméra.
                let frames: Vec<(String, Shot)> = present
                    .iter()
                    .filter_map(|&i| self.detector.decision_frames(i).map(|(a, b)| (self.slots[i].clone(), Shot::Pair(a.clone(), b.clone()))))
                    .collect();
                if !frames.is_empty() {
                    outs.extend(self.debug.capture(m, frames, Vec::new(), None, now_ms).map(Out::Publish));
                }
            }
        }
        match ev {
            None => {}
            Some(Event::Takeout) => {
                self.event(vec![("type".into(), Json::Str("takeout".into()))], now_ms);
                outs.push(Out::Publish(Message::new(TAKEOUT_TOPIC, format!("{{\"ts\": {now_ms}}}"), 1, false)));
            }
            Some(Event::Dart(t)) => outs.extend(self.on_dart(t, now_ms, &present)),
        }
        outs
    }

    fn on_dart(&mut self, t: Throw, now_ms: i64, present: &[usize]) -> Vec<Out> {
        let (n, m) = dart_at(t.x, t.y, &self.calibs.rings());
        let segment = segment_name(n, m);
        let id = new_id();
        let cams: Vec<String> = t.obs.iter().map(|(i, _)| self.slots[*i].clone()).collect();
        let took = t.delay_ms.map_or(String::new(), |d| format!(" en {d} ms"));
        println!("fléchette {segment} ({:.1}, {:.1}) vue par {}{took}", t.x, t.y, cams.join(", "));
        let round1 = |v: f64| now_text(v, 1).parse().unwrap_or(v);
        self.event(
            vec![
                ("type".into(), Json::Str("dart".into())),
                ("id".into(), Json::Str(id.clone())),
                ("segment".into(), Json::Str(segment.clone())),
                ("x".into(), Json::Num(round1(t.x))),
                ("y".into(), Json::Num(round1(t.y))),
                ("cams".into(), Json::Arr(cams.iter().map(|c| Json::Str(c.clone())).collect())),
                ("delay_ms".into(), t.delay_ms.map_or(Json::Null, |d| Json::Num(d as f64))),
            ],
            now_ms,
        );
        let obs: Vec<ExObs> = t.obs.iter().map(|(i, d)| ExObs { cam: self.slots[*i].clone(), tip: d.tip, dir: d.dir }).collect();
        if let Err(e) = self.learner.add(&id, &obs, t.x, t.y, &segment, now_ms) {
            println!("apprentissage : {e}");
        }
        // Ce que chaque caméra a capté, pour l'écran Corriger du hub.
        let trace_cams = present
            .iter()
            .map(|&i| {
                let (before, after) = self.detector.trace_frames(i);
                let seen = t.obs.iter().find(|(c, _)| *c == i).map(|(_, d)| (d.clone(), self.segment(d.tip[0], d.tip[1])));
                TraceCam {
                    name: self.slots[i].clone(),
                    before: before.clone(),
                    after: after.clone(),
                    change: t.change.get(i).copied().flatten().unwrap_or(0.0),
                    why: t.why.get(i).copied().flatten().map(|w| w.to_string()),
                    seen,
                }
            })
            .collect();
        let trace = Box::new(Trace { id: id.clone(), ts: now_ms, x: t.x, y: t.y, segment: segment.clone(), raw: t.raw, cams: trace_cams });
        let mut outs = vec![Out::Publish(Message::new(DART_TOPIC, dart_message(&id, now_ms, n, m, Some([t.x, t.y]), "vision"), 1, false))];
        if self.debug.on {
            let frames = trace.cams.iter().map(|c| (c.name.clone(), Shot::Pair(c.before.clone(), c.after.clone()))).collect();
            let r4 = |v: f64| Json::Num(now_text(v, 4).parse().unwrap_or(v));
            let seen = trace
                .cams
                .iter()
                .filter_map(|c| {
                    let d = &c.seen.as_ref()?.0;
                    let e = vec![
                        ("tip".to_string(), Json::Arr(vec![Json::Num(round1(d.tip[0])), Json::Num(round1(d.tip[1]))])),
                        ("area".to_string(), Json::Num(d.area as f64)),
                        ("length".to_string(), Json::Num(round1(d.length))),
                    ];
                    Some((c.name.clone(), Json::Obj(e)))
                })
                .collect();
            let extra = vec![
                ("id".to_string(), Json::Str(id.clone())),
                ("delay_ms".to_string(), t.delay_ms.map_or(Json::Null, |d| Json::Num(d as f64))),
                ("change".to_string(), Json::Obj(trace.cams.iter().map(|c| (c.name.clone(), r4(c.change))).collect())),
                ("why".to_string(), Json::Obj(trace.cams.iter().filter_map(|c| Some((c.name.clone(), Json::Str(c.why.clone()?)))).collect())),
                ("obs".to_string(), Json::Obj(seen)),
            ];
            let text = format!("fléchette {segment} ({:.1}, {:.1}) vue par {}", t.x, t.y, cams.join(", "));
            outs.extend(self.debug.capture(&text, frames, extra, Some("flechette"), now_ms).map(Out::Publish));
        }
        outs.push(Out::Dart { id, segment, throw: Box::new(t), cams, trace });
        outs
    }

    fn event(&mut self, mut e: Vec<(String, Json)>, now_ms: i64) {
        e.push(("ts".into(), Json::Num(now_ms as f64)));
        self.events.push(Json::Obj(e));
        if self.events.len() > 20 {
            self.events.remove(0);
        }
    }

    /// Message reçu du hub ou du projecteur.
    pub fn on_message(&mut self, m: &Message, now_ms: i64) -> Vec<Out> {
        let body = std::str::from_utf8(&m.payload).ok().and_then(Json::parse);
        match m.topic.as_str() {
            STATE_TOPIC => {
                let on = body.as_ref().and_then(|b| b.get("playing")).is_some_and(truthy);
                if on != self.playing {
                    println!("hub : partie {}", if on { "en cours" } else { "arrêtée" });
                    self.playing = on;
                    return vec![Out::Status];
                }
            }
            LIGHT_TOPIC => {
                let Some(b) = body.filter(|b| b.obj().is_some()) else { return Vec::new() };
                let until = match b.get("until") {
                    None => 0,
                    Some(Json::Num(v)) => *v as i64,
                    Some(_) => return Vec::new(),
                };
                if b.get("rebase").is_some_and(truthy) {
                    self.rebase = true;
                }
                // Jamais plus de 10 s de pause d'un coup, même si le message est faux.
                self.light_until = until.min(now_ms + 10000);
            }
            TURN_TOPIC => self.detector.end_turn(),
            CMD_TOPIC => {
                // Le hub s'éteint, redémarre ou lance une mise à jour : la cam fait pareil.
                let action = match body.as_ref().and_then(|b| b.get("action")) {
                    Some(Json::Str(a)) => a.clone(),
                    _ => return Vec::new(),
                };
                if !m.retain && ["poweroff", "reboot", "update", "factory-reset"].contains(&action.as_str()) {
                    return vec![Out::Power(action)];
                }
            }
            debugmode::SET_TOPIC => {
                if let Some(d) = body.filter(|b| b.obj().is_some() && !m.retain) {
                    return vec![Out::Publish(self.debug.set(&d))];
                }
            }
            debugmode::MARK_TOPIC => {
                if !m.retain {
                    return vec![Out::Mark(body.filter(|b| b.obj().is_some()).unwrap_or(Json::Obj(Vec::new())))];
                }
            }
            debugmode::TRUTH_TOPIC => {
                if let Some(d) = body.filter(|b| b.obj().is_some() && !m.retain && self.debug.on) {
                    return vec![Out::Truth(d)];
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// Mode test de la page /calib.
    pub fn set_test(&mut self, on: bool, now: f64) {
        self.test_until = if on { now + TEST_DURATION } else { 0.0 };
    }

    /// Correction venue du hub : exemple juste pour l'apprentissage, modèle refait et validé.
    /// `None` : fléchette inconnue.
    pub fn correct(&mut self, id: &str, number: u32, multiplier: u32, truth: Option<[f64; 2]>, now_ms: i64) -> Option<Json> {
        let rings = self.calibs.rings();
        let seg = move |x: f64, y: f64| {
            let (n, m) = dart_at(x, y, &rings);
            segment_name(n, m)
        };
        self.learner.correct(id, &segment_name(number, multiplier), truth, &seg, now_ms).ok()??;
        self.refresh_model();
        Some(self.learner.history.clone())
    }

    /// Calibration refaite ou oubliée pour cette caméra.
    pub fn set_calibration(&mut self, label: &str, cal: Option<crate::calibrate::Calibrated>) -> std::io::Result<()> {
        self.calibs.set(label, cal)?;
        if let Some(i) = self.slots.iter().position(|s| s == label) {
            self.detector.forget(i);
        }
        Ok(())
    }

    /// Oublie les ajustements appris (les exemples restent).
    pub fn reset_learning(&mut self, now_ms: i64) -> std::io::Result<()> {
        self.learner.reset(now_ms)?;
        self.refresh_model();
        Ok(())
    }
}

/// Vrai au sens de Python (`bool(valeur)`).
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
