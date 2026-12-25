//! Trace des dernières fléchettes : ce que chaque caméra a capté, pour l'écran Corriger du hub.
//! Mêmes fichiers que `traces.py` : dans `<données>/traces/<id>/`, les images avant et après de
//! chaque caméra (JPEG gris), le masque de la tache retenue (PNG) et `trace.json` avec les mesures.
//! Les 30 dernières sont gardées. L'écriture se fait dans un fil à part : la détection n'attend
//! pas le disque.

use crate::json::Json;
use crate::{Dart, Gray};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

pub const KEEP: usize = 30;
/// Coups fantômes gardés pour l'analyse (hors des 30 dernières traces).
pub const KEEP_GHOSTS: usize = 300;

/// Nom de fichier d'une caméra : "Haut gauche" -> "haut-gauche".
pub fn slug(name: &str) -> String {
    let mut s = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            s.push(c);
        } else if !s.ends_with('-') {
            s.push('-');
        }
    }
    let s = s.trim_matches('-');
    if s.is_empty() {
        "camera".into()
    } else {
        s.into()
    }
}

/// Ce qu'une caméra a capté pour une fléchette.
#[derive(Debug, Clone)]
pub struct TraceCam {
    pub name: String,
    /// Image d'avant la fléchette et image de la décision, pleine résolution.
    pub before: Gray,
    pub after: Gray,
    /// Part de la petite image qui a changé.
    pub change: f64,
    /// Pourquoi la caméra n'a rien retenu, si on le sait.
    pub why: Option<String>,
    /// La fléchette vue par cette caméra et le segment où elle la place.
    pub seen: Option<(Dart, String)>,
}

#[derive(Debug, Clone)]
pub struct Trace {
    pub id: String,
    /// ms depuis 1970.
    pub ts: i64,
    pub x: f64,
    pub y: f64,
    pub segment: String,
    /// Position sans les ajustements appris.
    pub raw: [f64; 2],
    pub cams: Vec<TraceCam>,
}

fn round(v: f64, n: usize) -> Json {
    Json::Num(format!("{v:.n$}").parse().unwrap_or(v))
}

fn pair(v: [f64; 2], n: usize) -> Json {
    Json::Arr(vec![round(v[0], n), round(v[1], n)])
}

impl Trace {
    pub fn to_json(&self) -> Json {
        let cams = self
            .cams
            .iter()
            .map(|c| {
                let mut e = vec![("seen".to_string(), Json::Bool(c.seen.is_some())), ("change".to_string(), round(c.change, 4))];
                match &c.seen {
                    None => {
                        if let Some(w) = &c.why {
                            e.push(("why".into(), Json::Str(w.clone())));
                        }
                    }
                    Some((d, segment)) => e.extend([
                        ("tip".to_string(), pair(d.tip, 1)),
                        ("segment".to_string(), Json::Str(segment.clone())),
                        ("dir".to_string(), d.dir.map_or(Json::Null, |v| pair(v, 4))),
                        ("tip_img".to_string(), pair(d.tip_img, 1)),
                        ("tail_img".to_string(), pair(d.tail_img, 1)),
                        ("area".to_string(), Json::Num(d.area as f64)),
                        ("length".to_string(), round(d.length, 1)),
                        ("bbox".to_string(), Json::Arr([d.bbox.0, d.bbox.1, d.bbox.2, d.bbox.3].iter().map(|&v| Json::Num(v as f64)).collect())),
                    ]),
                }
                (c.name.clone(), Json::Obj(e))
            })
            .collect();
        Json::Obj(vec![
            ("id".into(), Json::Str(self.id.clone())),
            ("ts".into(), Json::Num(self.ts as f64)),
            ("x".into(), round(self.x, 1)),
            ("y".into(), round(self.y, 1)),
            ("segment".into(), Json::Str(self.segment.clone())),
            ("raw".into(), pair(self.raw, 1)),
            ("cams".into(), Json::Obj(cams)),
        ])
    }
}

/// Dossiers de `root`, du plus ancien au plus récent.
fn dirs_by_age(root: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    dirs.sort();
    dirs.into_iter().map(|d| d.1).collect()
}

fn prune(root: &Path, keep: usize) {
    let dirs = dirs_by_age(root);
    for d in &dirs[..dirs.len().saturating_sub(keep)] {
        let _ = std::fs::remove_dir_all(d);
    }
}

fn write(dir: &Path, t: &Trace) -> std::io::Result<()> {
    let d = dir.join(&t.id);
    std::fs::create_dir_all(&d)?;
    let mut jpg = Vec::new();
    for c in &t.cams {
        let s = slug(&c.name);
        for (img, kind) in [(&c.before, "avant"), (&c.after, "apres")] {
            dartjpeg::encode_gray(&img.data, img.width, img.height, 90, &mut jpg);
            std::fs::write(d.join(format!("{s}-{kind}.jpg")), &jpg)?;
        }
        if let Some((dart, _)) = &c.seen {
            std::fs::write(d.join(format!("{s}-masque.png")), crate::png::write_gray(dart.bbox.2 as usize, dart.bbox.3 as usize, &dart.mask))?;
        }
    }
    std::fs::write(d.join("trace.json"), t.to_json().compact())
}

pub struct TraceStore {
    pub dir: PathBuf,
    queue: mpsc::SyncSender<Box<Trace>>,
}

impl TraceStore {
    pub fn open(data_dir: &Path) -> std::io::Result<Self> {
        let dir = data_dir.join("traces");
        std::fs::create_dir_all(&dir)?;
        let (queue, rx) = mpsc::sync_channel::<Box<Trace>>(8);
        let to = dir.clone();
        std::thread::Builder::new().name("traces".into()).spawn(move || {
            for t in rx {
                match write(&to, &t) {
                    Ok(()) => prune(&to, KEEP),
                    Err(e) => println!("trace {} : {e}", t.id),
                }
            }
        })?;
        Ok(Self { dir, queue })
    }

    /// Appelé par la détection : met la trace en file, sans bloquer. Disque trop lent : trace perdue.
    pub fn save(&self, t: Box<Trace>) {
        let _ = self.queue.try_send(t);
    }

    /// Écrit tout de suite (tests, outils).
    pub fn write_now(&self, t: &Trace) -> std::io::Result<()> {
        write(&self.dir, t)?;
        prune(&self.dir, KEEP);
        Ok(())
    }

    /// Dossier de cette trace. L'identifiant vient du réseau : rien d'autre qu'un identifiant n'est accepté.
    pub fn path(&self, id: &str) -> Option<PathBuf> {
        let ok = (8..=40).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-');
        let d = self.dir.join(id);
        (ok && d.is_dir()).then_some(d)
    }

    pub fn get(&self, id: &str) -> Option<Json> {
        Json::parse(&std::fs::read_to_string(self.path(id)?.join("trace.json")).ok()?)
    }

    /// Les traces gardées, la plus récente d'abord : [{id, ts, segment}].
    pub fn list(&self) -> Json {
        let mut out = Vec::new();
        for d in dirs_by_age(&self.dir).iter().rev() {
            let Some(t) = d.file_name().and_then(|n| n.to_str()).and_then(|n| self.get(n)) else { continue };
            let field = |k: &str| (k.to_string(), t.get(k).cloned().unwrap_or(Json::Null));
            out.push(Json::Obj(vec![field("id"), field("ts"), field("segment")]));
        }
        Json::Arr(out)
    }

    /// Coup fantôme signalé sur le hub : la trace est copiée dans `<données>/fantomes/` (gardée),
    /// une ligne ajoutée à `<données>/fantomes.jsonl`. Rend la ligne, `None` si la trace est inconnue.
    pub fn keep_ghost(&self, id: &str, extra: &[(String, Json)], now_ms: i64) -> Option<Json> {
        let (d, trace) = (self.path(id)?, self.get(id)?);
        let data = self.dir.parent()?;
        let root = data.join("fantomes");
        let dest = root.join(id);
        std::fs::create_dir_all(&dest).ok()?;
        for e in std::fs::read_dir(&d).ok()?.flatten() {
            if e.path().is_file() {
                std::fs::copy(e.path(), dest.join(e.file_name())).ok()?;
            }
        }
        let cams = trace
            .get("cams")
            .and_then(Json::obj)
            .unwrap_or(&[])
            .iter()
            .map(|(name, c)| {
                let seen = c.get("seen") == Some(&Json::Bool(true));
                (name.clone(), if seen { c.get("segment").cloned().unwrap_or(Json::Null) } else { Json::Null })
            })
            .collect();
        let field = |k: &str| (k.to_string(), trace.get(k).cloned().unwrap_or(Json::Null));
        let mut line = vec![("id".to_string(), Json::Str(id.into())), ("ts".to_string(), Json::Num(now_ms as f64)), field("segment"), field("x"), field("y"), ("cams".to_string(), Json::Obj(cams))];
        line.extend(extra.iter().cloned());
        let line = Json::Obj(line);
        std::fs::write(dest.join("fantome.json"), line.compact()).ok()?;
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(data.join("fantomes.jsonl")).ok()?;
        writeln!(f, "{}", line.compact()).ok()?;
        prune(&root, KEEP_GHOSTS);
        Some(line)
    }
}
