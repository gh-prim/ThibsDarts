//! Mode Debug : chaque décision de la détection (fléchette comptée, tache ignorée, changement sans
//! fléchette, gros changement, retrait) garde ses photos pour qu'on puisse les relire après coup.
//! Mêmes fichiers et mêmes messages que `debugmode.py`.
//!
//! Réglages dans `<données>/debug.json`, gardés après un redémarrage ou une mise à jour :
//!   on        : captures actives
//!   projector : vidéoprojecteur allumé (false : image noire, pour tester la détection sans lui)
//!
//! Captures dans `<données>/debug/<AAAAMMJJ-HHMMSS-mmm>-<type>/` :
//!   <caméra>-avant.jpg, <caméra>-apres.jpg, <caméra>-diff.jpg (écart x4), info.json
//! « Signaler » (bouton du hub) écrit un dossier ...-SIGNALE avec les images du moment.
//! Les 400 dernières captures sont gardées. Écriture dans un fil à part : la détection n'attend pas.

use crate::json::Json;
use crate::mqtt::Message;
use crate::traces::slug;
use crate::Gray;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

/// hub -> cam : {on?, projector?}
pub const SET_TOPIC: &str = "thibsdarts/debug/set";
/// cam -> tous, retenu : {on, projector}
pub const STATE_TOPIC: &str = "thibsdarts/debug/state";
/// hub -> cam : bouton Signaler, {game?}
pub const MARK_TOPIC: &str = "thibsdarts/debug/mark";
/// cam -> hub : {ts, kind, text, dir}
pub const EVENT_TOPIC: &str = "thibsdarts/debug/event";
/// hub -> cam : la vérité donnée par le joueur (correction, fantome, manuelle)
pub const TRUTH_TOPIC: &str = "thibsdarts/debug/truth";
pub const KEEP: usize = 400;

/// Images d'une caméra pour une capture.
#[derive(Debug, Clone)]
pub enum Shot {
    /// Avant et après la décision.
    Pair(Gray, Gray),
    /// Image du moment (Signaler).
    One(Gray),
}

/// Type de capture d'après le texte du journal.
pub fn kind_of(text: &str) -> &'static str {
    let t = text.to_lowercase();
    for (key, kind) in [
        ("tache ignorée", "ignore"),
        ("sans fléchette", "rien"),
        ("gros changement", "gros"),
        ("retirée", "retrait"),
        ("nouveau tour", "tour"),
        ("fléchette", "flechette"),
    ] {
        if t.contains(key) {
            return kind;
        }
    }
    "autre"
}

#[repr(C)]
struct Tm {
    sec: i32,
    min: i32,
    hour: i32,
    mday: i32,
    mon: i32,
    year: i32,
    wday: i32,
    yday: i32,
    isdst: i32,
    gmtoff: std::ffi::c_long,
    zone: *const std::ffi::c_char,
}

extern "C" {
    fn localtime_r(t: *const i64, out: *mut Tm) -> *mut Tm;
}

/// Heure locale du système : (année, mois, jour, heure, minute, seconde).
pub fn local_time(epoch_s: i64) -> [i32; 6] {
    let mut tm = std::mem::MaybeUninit::<Tm>::zeroed();
    // SAFETY : `localtime_r` remplit la structure fournie, de la forme attendue sur Linux et macOS 64 bits.
    let tm = unsafe {
        if localtime_r(&epoch_s, tm.as_mut_ptr()).is_null() {
            return [1970, 1, 1, 0, 0, 0];
        }
        tm.assume_init()
    };
    [tm.year + 1900, tm.mon + 1, tm.mday, tm.hour, tm.min, tm.sec]
}

struct Job {
    name: String,
    frames: Vec<(String, Shot)>,
    info: Json,
}

fn write(dir: &Path, job: &Job) -> std::io::Result<()> {
    let d = dir.join(&job.name);
    std::fs::create_dir_all(&d)?;
    let mut jpg = Vec::new();
    let mut save = |g: &Gray, file: String| {
        dartjpeg::encode_gray(&g.data, g.width, g.height, 88, &mut jpg);
        std::fs::write(d.join(file), &jpg)
    };
    for (cam, shot) in &job.frames {
        let s = slug_x(cam);
        match shot {
            Shot::Pair(before, after) => {
                save(before, format!("{s}-avant.jpg"))?;
                save(after, format!("{s}-apres.jpg"))?;
                if before.data.len() == after.data.len() {
                    // Écart entre les deux images, multiplié par 4 pour qu'il se voie.
                    let diff = Gray {
                        width: after.width,
                        height: after.height,
                        data: after.data.iter().zip(&before.data).map(|(a, b)| (a.abs_diff(*b) as u32 * 4).min(255) as u8).collect(),
                    };
                    save(&diff, format!("{s}-diff.jpg"))?;
                }
            }
            Shot::One(img) => save(img, format!("{s}.jpg"))?,
        }
    }
    std::fs::write(d.join("info.json"), job.info.pretty())
}

fn slug_x(name: &str) -> String {
    let s = slug(name);
    // Seule différence avec les traces : une caméra sans nom s'appelle « x ».
    if s == "camera" && !name.to_lowercase().contains("camera") {
        "x".into()
    } else {
        s
    }
}

fn prune(dir: &Path) {
    let mut names: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    names.sort();
    for p in &names[..names.len().saturating_sub(KEEP)] {
        let _ = std::fs::remove_dir_all(p);
    }
}

pub struct DebugMode {
    file: PathBuf,
    pub dir: PathBuf,
    pub on: bool,
    pub projector: bool,
    queue: mpsc::SyncSender<Job>,
    done: mpsc::Receiver<()>,
    pending: usize,
    /// Milliseconde de la dernière capture : deux captures n'ont jamais le même dossier.
    last_ms: i64,
}

impl DebugMode {
    pub fn open(data_dir: &Path) -> Self {
        let (file, dir) = (data_dir.join("debug.json"), data_dir.join("debug"));
        let saved = std::fs::read_to_string(&file).ok().and_then(|t| Json::parse(&t));
        let flag = |k: &str, default: bool| match saved.as_ref().and_then(|s| s.get(k)) {
            Some(Json::Bool(b)) => *b,
            Some(Json::Null) => false,
            Some(Json::Num(n)) => *n != 0.0,
            _ => default,
        };
        let (queue, rx) = mpsc::sync_channel::<Job>(16);
        let (done_tx, done) = mpsc::channel();
        let to = dir.clone();
        let _ = std::thread::Builder::new().name("debug".into()).spawn(move || {
            for job in rx {
                match write(&to, &job) {
                    Ok(()) => prune(&to),
                    Err(e) => println!("debug {} : {e}", job.name),
                }
                let _ = done_tx.send(());
            }
        });
        Self { file, dir, on: flag("on", false), projector: flag("projector", true), queue, done, pending: 0, last_ms: 0 }
    }

    pub fn state(&self) -> String {
        format!("{{\"on\": {}, \"projector\": {}}}", self.on, self.projector)
    }

    /// Message retenu qui annonce les réglages.
    pub fn state_message(&self) -> Message {
        Message::new(STATE_TOPIC, self.state(), 1, true)
    }

    /// Réglages demandés par le hub : {on?, projector?}. Rend le message d'état à publier.
    pub fn set(&mut self, d: &Json) -> Message {
        let truthy = |j: &Json| !matches!(j, Json::Null | Json::Bool(false)) && j.num() != Some(0.0) && *j != Json::Str(String::new());
        if let Some(v) = d.get("on") {
            self.on = truthy(v);
        }
        if let Some(v) = d.get("projector") {
            self.projector = truthy(v);
        }
        let tmp = self.file.with_extension("json.tmp");
        if std::fs::write(&tmp, self.state()).and_then(|_| std::fs::rename(&tmp, &self.file)).is_err() {
            println!("debug : réglages non enregistrés");
        }
        println!("debug : {}, projecteur {}", if self.on { "actif" } else { "arrêté" }, if self.projector { "allumé" } else { "éteint" });
        self.state_message()
    }

    /// Garde les photos d'une décision. `extra` : champs en plus dans info.json. `kind` : type
    /// de capture, déduit du texte sinon. Rend le message à publier pour le hub, rien si le mode
    /// est arrêté ou le disque trop lent.
    pub fn capture(&mut self, text: &str, frames: Vec<(String, Shot)>, extra: Vec<(String, Json)>, kind: Option<&str>, now_ms: i64) -> Option<Message> {
        if !self.on {
            return None;
        }
        let kind = kind.unwrap_or_else(|| kind_of(text));
        // Deux décisions sur la même image : la seconde est rangée une milliseconde plus tard.
        let now_ms = now_ms.max(self.last_ms + 1);
        self.last_ms = now_ms;
        let t = local_time(now_ms.div_euclid(1000));
        let name = format!("{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}-{kind}", t[0], t[1], t[2], t[3], t[4], t[5], now_ms.rem_euclid(1000));
        let mut info = extra;
        info.retain(|(k, _)| !["text", "ts", "projector"].contains(&k.as_str()));
        info.push(("text".into(), Json::Str(text.into())));
        info.push(("ts".into(), Json::Str(format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t[0], t[1], t[2], t[3], t[4], t[5]))));
        info.push(("projector".into(), Json::Bool(self.projector)));
        if self.queue.try_send(Job { name: name.clone(), frames, info: Json::Obj(info) }).is_err() {
            println!("debug : capture perdue (disque trop lent)");
            return None;
        }
        self.pending += 1;
        let event = Json::Obj(vec![
            ("ts".into(), Json::Num(now_ms as f64)),
            ("kind".into(), Json::Str(kind.into())),
            ("text".into(), Json::Str(text.into())),
            ("dir".into(), Json::Str(name)),
        ]);
        Some(Message::new(EVENT_TOPIC, event.compact(), 0, false))
    }

    /// Attend que les captures en file soient sur le disque (tests, arrêt propre).
    pub fn flush(&mut self) {
        while self.pending > 0 && self.done.recv_timeout(std::time::Duration::from_secs(20)).is_ok() {
            self.pending -= 1;
        }
    }
}
