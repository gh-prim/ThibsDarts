//! Les caméras : une caméra n'est ouverte que si quelqu'un la regarde (aperçu, détection) ou le
//! temps de la reconnaître. Chaque caméra a son fil, qui lit les images compressées (MJPEG) et
//! n'en décode que ce qui sert :
//!
//! - l'aperçu et l'image de calibration renvoient l'image de la caméra telle quelle, sans la décoder ;
//! - le mouvement (main devant la cible) est mesuré sur l'image 1/8, lue sans transformée ;
//! - pendant la détection, la petite image (1/4) de chaque caméra est préparée ici, sur le cœur
//!   de cette caméra ; l'image entière n'est décodée que quand la détection la demande.

use crate::identity::{self, Features};
use crate::Gray;
use dartimg::{blur5, changed, shrink4};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// Secondes sans personne qui regarde avant de fermer la caméra.
pub const IDLE: f64 = 10.0;
/// Une vue est reprise pour la reconnaissance au branchement, puis toutes les 30 s pendant l'aperçu.
pub const VIEW_EVERY: f64 = 30.0;
/// Caméra ouverte le temps de la reconnaître (lent au démarrage du Pi).
pub const PROBE_SECONDS: f64 = 8.0;
/// Caméra pas reconnue : nouvel essai toutes les 10 s.
pub const RETRY_EVERY: f64 = 10.0;
/// Part de l'image qui a bougé au-dessus de laquelle quelque chose passe devant la caméra.
pub const MOVING: f64 = 0.03;

/// Horloge du service, en secondes depuis son démarrage.
pub fn now() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// Une caméra ouverte : rend ses images compressées l'une après l'autre.
pub trait Source: Send {
    fn next(&mut self, out: &mut Vec<u8>) -> std::io::Result<()>;
}

/// D'où viennent les caméras : les prises USB du Pi, ou des images de test.
pub trait Backend: Send + Sync {
    /// Caméras branchées : (identifiant court de la prise, chemin).
    fn list(&self) -> Vec<(String, String)>;
    fn plugged(&self, path: &str) -> bool;
    fn open(&self, path: &str) -> std::io::Result<Box<dyn Source>>;
}

/// Ce qu'une caméra signale au service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Note {
    /// Nouvelle vue pour la reconnaissance.
    View,
    /// Quelque chose s'est mis à bouger, ou s'est arrêté.
    Motion,
}

/// Une image de la caméra.
#[derive(Clone)]
pub struct Shot {
    /// Image compressée, telle qu'envoyée par la caméra.
    pub jpeg: Arc<Vec<u8>>,
    /// Petite image (1/4, floutée) pour la détection, si la détection tourne.
    pub small: Option<Arc<Gray>>,
    pub seq: u64,
    /// Heure d'arrivée (horloge du service).
    pub t: f64,
    pub size: (u32, u32),
}

impl Shot {
    /// Image entière en gris.
    pub fn full(&self, out: &mut Gray) -> bool {
        decode_full(&self.jpeg, out)
    }
}

pub fn decode_full(jpeg: &[u8], out: &mut Gray) -> bool {
    let mut g = dartjpeg::Gray { width: 0, height: 0, data: std::mem::take(&mut out.data) };
    let ok = dartjpeg::Frame::parse(jpeg).and_then(|f| f.luma_full(&mut g)).is_ok();
    (out.width, out.height, out.data) = (g.width, g.height, g.data);
    ok
}

#[derive(Default)]
struct State {
    shot: Option<Shot>,
    preview: Option<Arc<Vec<u8>>>,
    preview_seq: u64,
    fps: f64,
    error: Option<String>,
    last_use: f64,
    detect_until: f64,
    probe_until: f64,
    probed: f64,
    motion: f64,
    view: Option<(Arc<Gray>, Arc<Features>)>,
    /// Heure de la dernière vue ; moins l'infini : à reprendre.
    view_time: f64,
    label: Option<String>,
    matched: u32,
    opened: u32,
    running: bool,
}

/// État d'une caméra, pour les pages et le hub.
#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    pub label: Option<String>,
    pub matched: u32,
    pub motion: f64,
    pub fps: f64,
    pub size: Option<(u32, u32)>,
    pub error: Option<String>,
    pub streaming: bool,
    pub plugged: bool,
}

pub struct Camera {
    pub id: String,
    pub path: String,
    backend: Arc<dyn Backend>,
    notes: Mutex<Sender<Note>>,
    state: Mutex<State>,
    cond: Condvar,
    /// Images par seconde de l'aperçu.
    preview_fps: f64,
    /// Petite image par réduction de l'image entière, exactement comme la version Python
    /// (plus cher) ; sinon lue en 1/4 directement dans le JPEG.
    exact_small: bool,
}

impl Camera {
    pub fn new(id: &str, path: &str, backend: Arc<dyn Backend>, notes: Sender<Note>) -> Arc<Self> {
        let env = |k: &str| std::env::var(k).ok();
        Arc::new(Self {
            id: id.into(),
            path: path.into(),
            backend,
            notes: Mutex::new(notes),
            state: Mutex::new(State { view_time: f64::NEG_INFINITY, ..State::default() }),
            cond: Condvar::new(),
            preview_fps: env("VISION_PREVIEW_FPS").and_then(|v| v.parse().ok()).filter(|v| *v > 0.0).unwrap_or(12.0),
            exact_small: env("VISION_SMALL").as_deref() == Some("exact"),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn note(&self, n: Note) {
        let _ = self.notes.lock().unwrap_or_else(|e| e.into_inner()).send(n);
    }

    pub fn plugged(&self) -> bool {
        self.backend.plugged(&self.path)
    }

    pub fn streaming(&self) -> bool {
        self.lock().running
    }

    fn start(self: &Arc<Self>, s: &mut State) {
        if !s.running {
            s.running = true;
            let me = self.clone();
            if std::thread::Builder::new().name(format!("cam-{}", self.id)).spawn(move || me.run()).is_err() {
                s.running = false;
            }
        }
    }

    /// Un client regarde : démarre la capture si besoin.
    pub fn touch(self: &Arc<Self>) {
        let mut s = self.lock();
        s.last_use = now();
        self.start(&mut s);
    }

    /// La détection regarde : la petite image est préparée à chaque image.
    pub fn touch_detect(self: &Arc<Self>) {
        let mut s = self.lock();
        s.last_use = now();
        s.detect_until = s.last_use + 1.0;
        self.start(&mut s);
    }

    /// Ouvre la caméra quelques secondes, le temps de prendre une vue pour la reconnaître.
    pub fn probe(self: &Arc<Self>) {
        let mut s = self.lock();
        s.view_time = f64::NEG_INFINITY;
        s.probed = now();
        s.probe_until = s.probed + PROBE_SECONDS;
        self.start(&mut s);
    }

    /// Dernier essai de reconnaissance (horloge du service).
    pub fn probed(&self) -> f64 {
        self.lock().probed
    }

    /// Attend une image d'aperçu autre que `after`. Rend la dernière connue si rien n'arrive.
    pub fn wait_preview(&self, after: u64, timeout: f64) -> (u64, Option<Arc<Vec<u8>>>) {
        let (s, _) = self
            .cond
            .wait_timeout_while(self.lock(), Duration::from_secs_f64(timeout), |s| s.preview_seq == after || s.preview.is_none())
            .unwrap_or_else(|e| e.into_inner());
        (s.preview_seq, s.preview.clone())
    }

    /// Attend une vue fraîche pour la reconnaissance : image 640x360 et ses contours.
    pub fn wait_view(&self, timeout: f64) -> Option<(Arc<Gray>, Arc<Features>)> {
        let (s, _) = self
            .cond
            .wait_timeout_while(self.lock(), Duration::from_secs_f64(timeout), |s| s.view.is_none() || !s.view_time.is_finite())
            .unwrap_or_else(|e| e.into_inner());
        if s.view_time.is_finite() {
            s.view.clone()
        } else {
            None
        }
    }

    /// Vue prise il y a moins de `max_age` secondes.
    pub fn fresh_view(&self, max_age: f64) -> Option<(Arc<Gray>, Arc<Features>)> {
        let s = self.lock();
        (now() - s.view_time < max_age).then(|| s.view.clone()).flatten()
    }

    pub fn view(&self) -> Option<Arc<Features>> {
        self.lock().view.as_ref().map(|v| v.1.clone())
    }

    /// Dernière image, si la caméra est ouverte.
    pub fn shot(&self) -> Option<Shot> {
        self.lock().shot.clone()
    }

    /// Dernière image une fois l'exposition stabilisée (plus de 30 images depuis l'ouverture).
    pub fn ready_shot(&self) -> Option<Shot> {
        let s = self.lock();
        (s.opened > 30).then(|| s.shot.clone()).flatten()
    }

    /// Attend que l'exposition soit stabilisée, `timeout` secondes au plus.
    pub fn wait_ready(&self, timeout: f64) -> Option<Shot> {
        let (s, _) = self
            .cond
            .wait_timeout_while(self.lock(), Duration::from_secs_f64(timeout), |s| s.running && (s.opened <= 30 || s.shot.is_none()))
            .unwrap_or_else(|e| e.into_inner());
        (s.opened > 30).then(|| s.shot.clone()).flatten()
    }

    /// Attend une image, même avant que l'exposition soit stabilisée.
    pub fn wait_shot(&self, timeout: f64) -> Option<Shot> {
        let (s, _) = self
            .cond
            .wait_timeout_while(self.lock(), Duration::from_secs_f64(timeout), |s| s.running && s.shot.is_none())
            .unwrap_or_else(|e| e.into_inner());
        s.shot.clone()
    }

    pub fn label(&self) -> Option<String> {
        self.lock().label.clone()
    }

    pub fn set_label(&self, label: Option<String>, matched: u32) {
        let mut s = self.lock();
        (s.label, s.matched) = (label, matched);
    }

    pub fn moving(&self) -> bool {
        self.lock().motion > MOVING
    }

    pub fn info(&self) -> Info {
        let plugged = self.plugged();
        let s = self.lock();
        Info {
            label: s.label.clone(),
            matched: s.matched,
            motion: s.motion,
            fps: s.fps,
            size: s.shot.as_ref().map(|f| f.size),
            error: s.error.clone(),
            streaming: s.running,
            plugged,
        }
    }

    fn set_motion(&self, s: &mut State, value: f64) {
        let was = s.motion > MOVING;
        s.motion = value;
        if was != (value > MOVING) {
            self.note(Note::Motion);
        }
    }

    fn run(self: Arc<Self>) {
        let opened = self.backend.open(&self.path);
        let mut source = match opened {
            Ok(s) => {
                self.lock().error = None;
                Some(s)
            }
            Err(e) => {
                println!("caméra {} : ouverture impossible ({e})", self.id);
                self.lock().error = Some("ouverture impossible".into());
                None
            }
        };
        let (mut frames, mut t0, mut last_preview, mut seq) = (0u32, now(), 0.0f64, 0u64);
        let mut prev: Option<Gray> = None;
        let (mut dc, mut tmp, mut rows) = (dartjpeg::Gray::new(), Gray::new(), Vec::new());
        let mut buf = Vec::new();
        while let Some(src) = source.as_mut() {
            {
                let s = self.lock();
                let t = now();
                if t - s.last_use >= IDLE && t >= s.probe_until {
                    break;
                }
            }
            if let Err(e) = src.next(&mut buf) {
                println!("caméra {} : lecture impossible ({e})", self.id);
                self.lock().error = Some("lecture impossible".into());
                break;
            }
            let t = now();
            let jpeg = Arc::new(std::mem::take(&mut buf));
            let Ok(frame) = dartjpeg::Frame::parse(&jpeg) else {
                continue; // image abîmée (câble, démarrage) : on attend la suivante
            };
            let size = (frame.width() as u32, frame.height() as u32);
            let detect = t < self.lock().detect_until;
            // Petite image pour la détection, préparée ici pour répartir le travail entre les cœurs.
            let small = detect
                .then(|| {
                    let mut q = dartjpeg::Gray::new();
                    if self.exact_small {
                        frame.luma_full(&mut q).ok()?;
                        shrink4(&Gray { width: q.width, height: q.height, data: std::mem::take(&mut q.data) }, &mut tmp);
                    } else {
                        frame.luma_quarter(&mut q).ok()?;
                        tmp = Gray { width: q.width, height: q.height, data: std::mem::take(&mut q.data) };
                    }
                    let mut out = Gray::new();
                    blur5(&tmp, &mut out, &mut rows);
                    Some(Arc::new(out))
                })
                .flatten();
            if detect && small.is_none() {
                continue;
            }
            frames += 1;
            seq += 1;
            let stable = {
                let mut s = self.lock();
                s.opened += 1;
                s.shot = Some(Shot { jpeg: jpeg.clone(), small, seq, t, size });
                if t - t0 >= 1.0 {
                    (s.fps, frames, t0) = (frames as f64 / (t - t0), 0, t);
                }
                self.cond.notify_all();
                s.opened > 20 && t - s.view_time > VIEW_EVERY
            };
            if t - last_preview < 1.0 / self.preview_fps {
                continue;
            }
            last_preview = t;
            // Part de l'image qui a bougé depuis l'aperçu précédent, sur l'image 1/8.
            if frame.luma_dc(&mut dc).is_ok() {
                let g = Gray { width: dc.width, height: dc.height, data: std::mem::take(&mut dc.data) };
                let mut cur = Gray::new();
                blur5(&g, &mut cur, &mut rows);
                dc.data = g.data;
                if let Some(p) = prev.as_ref().filter(|p| (p.width, p.height) == (cur.width, cur.height)) {
                    let moved = changed(&cur, p, 25);
                    self.set_motion(&mut self.lock(), moved);
                }
                prev = Some(cur);
            }
            // Vue pour la reconnaissance, une fois l'exposition stabilisée.
            if stable && !self.moving() {
                let mut full = Gray::new();
                if decode_full(&jpeg, &mut full) {
                    let gray = identity::shrink(&full, identity::REF_SIZE.0, identity::REF_SIZE.1);
                    let feats = identity::features(&gray);
                    {
                        let mut s = self.lock();
                        s.view = Some((Arc::new(gray), Arc::new(feats)));
                        s.view_time = t;
                        self.cond.notify_all();
                    }
                    self.note(Note::View);
                }
            }
            let preview = match dartjpeg::with_standard_tables(&jpeg) {
                Some(fixed) => Arc::new(fixed),
                None => jpeg.clone(),
            };
            let mut s = self.lock();
            s.preview = Some(preview);
            s.preview_seq += 1;
            self.cond.notify_all();
        }
        drop(source);
        let mut s = self.lock();
        (s.fps, s.shot, s.opened, s.running) = (0.0, None, 0, false);
        self.set_motion(&mut s, 0.0);
        self.cond.notify_all();
    }
}

/// Identifiant court de la prise (ex. "0-2"), pour les adresses de flux. Pas un nom de caméra.
pub fn camera_id(path: &str) -> String {
    let parse = || {
        let rest = &path[path.find("xhci-hcd.")? + 9..];
        let n = rest.bytes().take_while(u8::is_ascii_digit).count();
        let port = rest[n..].strip_prefix("-usb-0:")?;
        let m = port.bytes().take_while(|b| b.is_ascii_digit() || *b == b'.').count();
        (n > 0 && m > 0 && port[m..].starts_with(':')).then(|| format!("{}-{}", &rest[..n], &port[..m]))
    };
    parse().unwrap_or_else(|| {
        let base = path.rsplit('/').next().unwrap_or(path);
        let mut out = String::new();
        for c in base.chars() {
            if c.is_alphanumeric() || c == '_' {
                out.push(c);
            } else if !out.ends_with('-') {
                out.push('-');
            }
        }
        out
    })
}

/// Les caméras USB du Pi, par leur prise (`/dev/v4l/by-path`).
#[cfg(target_os = "linux")]
pub struct Usb;

#[cfg(target_os = "linux")]
impl Backend for Usb {
    fn list(&self) -> Vec<(String, String)> {
        // Le noyau crée deux liens par caméra (usb- et usbv2-) : un seul suffit.
        let mut paths: Vec<String> = std::fs::read_dir("/dev/v4l/by-path")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.path().to_str().map(String::from))
            .filter(|p| p.contains("-usb-") && p.ends_with("-video-index0"))
            .collect();
        paths.sort();
        paths.into_iter().map(|p| (camera_id(&p), p)).collect()
    }

    fn plugged(&self, path: &str) -> bool {
        std::path::Path::new(path).exists()
    }

    fn open(&self, path: &str) -> std::io::Result<Box<dyn Source>> {
        struct S(crate::v4l2::Capture);
        impl Source for S {
            fn next(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
                self.0.next(out)
            }
        }
        Ok(Box::new(S(crate::v4l2::Capture::open(path)?)))
    }
}

/// Caméras de test : un dossier par caméra, ses images JPEG rejouées en boucle à 30 images/s.
pub struct Folders(pub std::path::PathBuf);

impl Backend for Folders {
    fn list(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = std::fs::read_dir(&self.0)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| Some((e.file_name().to_str()?.to_string(), e.path().to_str()?.to_string())))
            .collect();
        out.sort();
        out
    }

    fn plugged(&self, path: &str) -> bool {
        std::path::Path::new(path).is_dir()
    }

    fn open(&self, path: &str) -> std::io::Result<Box<dyn Source>> {
        struct S(Vec<std::path::PathBuf>, usize, Instant);
        impl Source for S {
            fn next(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
                self.2 += Duration::from_millis(33);
                std::thread::sleep(self.2.saturating_duration_since(Instant::now()));
                self.2 = self.2.max(Instant::now() - Duration::from_millis(33));
                *out = std::fs::read(&self.0[self.1 % self.0.len()])?;
                self.1 += 1;
                Ok(())
            }
        }
        let mut files: Vec<_> = std::fs::read_dir(path)?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "jpg")).collect();
        files.sort();
        if files.is_empty() {
            return Err(std::io::Error::other("aucune image"));
        }
        Ok(Box::new(S(files, 0, Instant::now())))
    }
}

#[cfg(test)]
mod tests {
    use super::camera_id;

    #[test]
    fn identifiant_de_prise() {
        assert_eq!(camera_id("/dev/v4l/by-path/platform-xhci-hcd.0-usb-0:2:1.0-video-index0"), "0-2");
        assert_eq!(camera_id("/dev/v4l/by-path/platform-xhci-hcd.1-usb-0:1.3:1.0-video-index0"), "1-1.3");
        assert_eq!(camera_id("/dev/v4l/by-path/pci-0000:00:14.0-usb-0:5:1.0-video-index0"), "pci-0000-00-14-0-usb-0-5-1-0-video-index0");
        assert_eq!(camera_id("bas"), "bas");
    }
}
