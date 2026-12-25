//! Machine à états des lancers : la classe `Detector` du détecteur Python.
//!
//! Chaque caméra garde une image de fond. Quand quelque chose a bougé puis que tout est de nouveau
//! immobile, on compare chaque vue à son fond : une petite tache allongée est une fléchette.
//! Une cible redevenue comme au début du tour : fléchettes retirées.
//!
//! `step()` reçoit à chaque tour les petites images (320x180) des caméras. L'image pleine
//! résolution n'est demandée (par la fonction `full`) que lorsqu'il y a quelque chose à regarder :
//! tant que rien ne bouge, elle n'est jamais décodée.

use crate::calib::Calibration;
use crate::dart::{Dart, Finder, Reject};
use crate::fuse::{fuse, pair_agrees, Obs};
use crate::light::{changed_light, match_light};
use crate::plane::{on_plane, PlaneScratch};
use dartimg::{blur5, changed, shrink4, Gray};

/// Part de l'image (petite) changée pour lancer une analyse.
pub const CHANGE_MIN: f64 = 0.0006;
/// Au-dessus : ça bouge encore.
pub const MOTION_MAX: f64 = 0.0008;
/// Secondes après le 1er mouvement : fléchette arrivée, plus en vol.
pub const EARLY_AFTER: f64 = 0.05;
/// Au-dessus : une main, pas une fléchette qui vibre.
pub const EARLY_MOTION_MAX: f64 = 0.05;
/// Tache vue au calme à moins de ça (mm) de la fléchette comptée en avance : la même.
pub const SETTLE_MM: f64 = 25.0;
/// Main ou bras devant la caméra.
pub const BIG_CHANGE: f64 = 0.05;
/// Cible « vide » : presque pareille qu'au début du tour.
pub const EMPTY_MAX: f64 = 0.004;

/// Réglages (variables d'environnement VISION_* de la version Python).
#[derive(Debug, Clone)]
pub struct Config {
    /// Durée d'immobilité avant de décider (s). Jugée sur une durée, pas sur un nombre d'images :
    /// la même attente quelle que soit la cadence.
    pub calm_s: f64,
    /// Au moins ça d'images calmes, même si la durée est atteinte.
    pub calm_frames: u32,
    /// Décision anticipée : la pointe est plantée dès l'impact, seul l'empennage vibre. On compte la
    /// fléchette dès que la position trouvée ne bouge plus sur `early_n` images (à `early_mm` près).
    pub early: bool,
    pub early_n: usize,
    pub early_mm: f64,
    /// Retrait des ombres vues à plat par plusieurs caméras.
    pub shadows: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self { calm_s: 0.15, calm_frames: 2, early: true, early_n: 3, early_mm: 3.0, shadows: true }
    }
}

impl Config {
    pub fn from_env() -> Self {
        let get = |k: &str| std::env::var(k).ok();
        let mut c = Self::default();
        if let Some(v) = get("VISION_CALM_MS").and_then(|v| v.parse::<f64>().ok()) {
            c.calm_s = v / 1000.0;
        }
        c.early = get("VISION_EARLY").as_deref() != Some("0");
        if let Some(v) = get("VISION_EARLY_N").and_then(|v| v.parse().ok()) {
            c.early_n = v;
        }
        if let Some(v) = get("VISION_EARLY_MM").and_then(|v| v.parse().ok()) {
            c.early_mm = v;
        }
        c.shadows = get("VISION_SHADOWS").as_deref() != Some("0");
        c
    }
}

/// Pourquoi une caméra n'a pas vu de fléchette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    WeakChange,
    Reject(Reject),
}

impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Why::WeakChange => f.write_str("changement trop faible"),
            Why::Reject(r) => r.fmt(f),
        }
    }
}

/// Une fléchette comptée.
#[derive(Debug, Clone)]
pub struct Throw {
    /// Pointe sur la cible (mm), après les ajustements appris.
    pub x: f64,
    pub y: f64,
    /// Pointe sans les ajustements appris.
    pub raw: [f64; 2],
    /// Ce que chaque caméra a vu (numéro de caméra, fléchette).
    pub obs: Vec<(usize, Dart)>,
    /// Part de la petite image changée, par caméra.
    pub change: Vec<Option<f64>>,
    pub why: Vec<Option<Why>>,
    /// Temps depuis le premier mouvement (ms).
    pub delay_ms: Option<i64>,
    /// Comptée pendant la vibration, avant l'image calme.
    pub early: bool,
}

#[derive(Debug, Clone)]
pub enum Event {
    Dart(Throw),
    /// Fléchettes retirées de la cible.
    Takeout,
}

/// Ce que `step()` reçoit.
pub struct Frames<'a> {
    /// Petite image (320x180, floutée) de chaque caméra ; `None` : caméra absente ce tour-ci.
    pub smalls: &'a [Option<&'a Gray>],
    pub cals: &'a [Option<&'a Calibration>],
    /// Remplit l'image grise pleine résolution de la caméra demandée.
    pub full: &'a mut dyn FnMut(usize, &mut Gray),
}

#[derive(Default)]
struct Cam {
    has_bg: bool,
    bg: Gray,
    bg_small: Gray,
    empty_small: Option<Gray>,
    prev: Gray,
    prev_old: Gray,
    /// Petite image du début de la période calme.
    calm: Option<Gray>,
    /// Image pleine résolution de ce tour, si elle a été demandée.
    cur: Gray,
    cur_loaded: bool,
    /// Le fond a été remplacé pendant ce pas : l'ancien est dans `before`.
    rebased: bool,
    /// Fond d'avant le dernier changement de fond.
    before: Gray,
    /// Image d'avant la fléchette comptée en avance.
    pre: Option<Gray>,
    finder: Finder,
}

/// Zone d'une fléchette en place vue par une caméra, et son image d'avant la fléchette.
struct Crop {
    cam: usize,
    rect: (usize, usize, usize, usize),
    pre: Vec<u8>,
}

/// Ajustements appris des corrections : reçoit les observations, peut déplacer les pointes et changer les poids.
pub type Adjust = Box<dyn Fn(&mut [Obs]) + Send>;

pub struct Detector {
    pub cfg: Config,
    pub adjust: Option<Adjust>,
    /// Messages du dernier `step()` (pour le journal).
    pub logs: Vec<String>,
    /// Nom de chaque caméra, pour le journal ("Bas"...). Sans nom : « caméra 0 ».
    pub names: Vec<String>,
    cams: Vec<Cam>,
    darts: u32,
    calm_t: Option<f64>,
    calm_frames: u32,
    motion_at: Option<f64>,
    prev_t: Option<f64>,
    first_motion: Option<f64>,
    motion_log: Vec<(i64, f64)>,
    early_hist: Vec<[f64; 2]>,
    settling: Option<[f64; 2]>,
    quiet_since: Option<f64>,
    turn_over: bool,
    placed: Vec<Vec<Crop>>,
    plane: PlaneScratch,
    flat: Vec<Gray>,
    tmp: Gray,
    tmp2: Gray,
    rows: Vec<u16>,
}

fn dist(a: [f64; 2], b: [f64; 2]) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

fn max_change(change: &[Option<f64>]) -> f64 {
    change.iter().flatten().fold(0.0, |m: f64, &c| m.max(c))
}

impl Detector {
    /// `cameras` : nombre de caméras (les images arrivent toujours dans le même ordre).
    pub fn new(cameras: usize, cfg: Config) -> Self {
        let mut d = Self {
            cfg,
            adjust: None,
            logs: Vec::new(),
            names: Vec::new(),
            cams: Vec::new(),
            darts: 0,
            calm_t: None,
            calm_frames: 0,
            motion_at: None,
            prev_t: None,
            first_motion: None,
            motion_log: Vec::new(),
            early_hist: Vec::new(),
            settling: None,
            quiet_since: None,
            turn_over: false,
            placed: Vec::new(),
            plane: PlaneScratch::default(),
            flat: Vec::new(),
            tmp: Gray::new(),
            tmp2: Gray::new(),
            rows: Vec::new(),
        };
        d.cams.resize_with(cameras, Cam::default);
        d
    }

    pub fn reset(&mut self) {
        for c in &mut self.cams {
            c.has_bg = false;
            c.empty_small = None;
            c.calm = None;
            c.pre = None;
        }
        self.darts = 0;
        self.calm_t = None;
        self.calm_frames = 0;
        self.motion_at = None;
        self.prev_t = None;
        self.first_motion = None;
        self.motion_log.clear();
        self.early_hist.clear();
        self.settling = None;
        self.quiet_since = None;
        self.turn_over = false;
        self.placed.clear();
    }

    /// Fléchettes en place sur la cible.
    pub fn darts(&self) -> u32 {
        self.darts
    }

    pub fn turn_over(&self) -> bool {
        self.turn_over
    }

    /// Le hub est passé au joueur suivant (bouton Fin de tour) : les fléchettes en place sont de
    /// l'ancien tour. Le prochain retrait ou la prochaine fléchette repart d'une cible vide.
    pub fn end_turn(&mut self) {
        if self.darts > 0 {
            self.turn_over = true;
        }
    }

    fn name(&self, cam: usize) -> String {
        self.names.get(cam).filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| format!("caméra {cam}"))
    }

    /// Image d'avant et image du moment d'une caméra, si la dernière décision les a regardées
    /// en pleine résolution (mode Debug).
    pub fn decision_frames(&self, cam: usize) -> Option<(&Gray, &Gray)> {
        let c = &self.cams[cam];
        (c.cur_loaded && c.has_bg).then_some((if c.rebased { &c.before } else { &c.bg }, &c.cur))
    }

    /// Oublie le fond d'une caméra (calibration refaite) : elle repart de sa prochaine image.
    pub fn forget(&mut self, cam: usize) {
        self.cams[cam].has_bg = false;
        self.cams[cam].empty_small = None;
    }

    /// Fond d'avant la dernière décision et image de la décision, pour la trace d'une caméra.
    pub fn trace_frames(&self, cam: usize) -> (&Gray, &Gray) {
        (&self.cams[cam].before, &self.cams[cam].cur)
    }

    fn load(&mut self, i: usize, f: &mut Frames) {
        let c = &mut self.cams[i];
        if !c.cur_loaded {
            (f.full)(i, &mut c.cur);
            c.cur_loaded = true;
        }
    }

    /// `small_gray()` de la version Python : réduction par 4 puis flou.
    fn small_of(full: &Gray, tmp: &mut Gray, rows: &mut Vec<u16>, out: &mut Gray) {
        shrink4(full, tmp);
        blur5(tmp, out, rows);
    }

    /// `now` : instant des images, en secondes (horloge qui ne recule jamais).
    pub fn step(&mut self, mut f: Frames, now: f64) -> Option<Event> {
        let f = &mut f;
        let n = self.cams.len();
        assert!(f.smalls.len() == n && f.cals.len() == n, "une entrée par caméra");
        self.logs.clear();
        let quiet_since = *self.quiet_since.get_or_insert(now);
        let present: Vec<usize> = (0..n).filter(|&i| f.smalls[i].is_some()).collect();
        let small = |i: usize| f.smalls[i].unwrap();
        let mut is_new = vec![false; n];
        for i in 0..n {
            self.cams[i].cur_loaded = false;
            self.cams[i].rebased = false;
            if f.smalls[i].is_none() {
                // Caméra disparue : on l'oublie.
                self.cams[i].has_bg = false;
                self.cams[i].empty_small = None;
            }
        }
        for &i in &present {
            if !self.cams[i].has_bg {
                is_new[i] = true;
                self.load(i, f);
                let c = &mut self.cams[i];
                c.has_bg = true;
                c.bg.clone_from(&c.cur);
                c.bg_small.clone_from(f.smalls[i].unwrap());
                c.prev.clone_from(f.smalls[i].unwrap());
                if self.darts == 0 {
                    c.empty_small = Some(f.smalls[i].unwrap().clone());
                }
            }
        }
        let mut motion = 0f64;
        for &i in &present {
            if !is_new[i] {
                motion = motion.max(changed(small(i), &self.cams[i].prev, 15));
            }
        }
        let prev_t = self.prev_t;
        for &i in &present {
            let c = &mut self.cams[i];
            std::mem::swap(&mut c.prev, &mut c.prev_old);
            c.prev.clone_from(small(i));
        }
        self.prev_t = Some(now);
        if self.first_motion.is_none() && motion > MOTION_MAX {
            self.first_motion = Some(now);
            self.motion_log.clear();
        }
        if let Some(t0) = self.first_motion {
            if self.motion_log.len() < 90 {
                self.motion_log.push((((now - t0) * 1000.0).round_ties_even() as i64, (motion * 1e4).round_ties_even() / 1e4));
            }
        }
        if self.cfg.early {
            if let Some(e) = self.early(f, &present, now, motion) {
                return Some(e);
            }
        }
        if motion > MOTION_MAX {
            if self.calm_t.is_some() || self.motion_at.is_none() {
                self.motion_at = Some(now);
            }
            self.calm_t = None;
            self.calm_frames = 0;
            return None;
        }
        match self.calm_t {
            None => {
                // L'image d'avant est déjà pareille : le calme commence avec elle.
                self.calm_t = Some(prev_t.unwrap_or(now));
                for i in 0..n {
                    let c = &mut self.cams[i];
                    c.calm = f.smalls[i].map(|_| c.prev_old.clone());
                }
            }
            Some(_) => {
                let mut drift = 0f64;
                for &i in &present {
                    if let Some(r) = &self.cams[i].calm {
                        drift = drift.max(changed(small(i), r, 15));
                    }
                }
                if drift > MOTION_MAX {
                    // Ça bouge encore, lentement : le calme repart d'ici.
                    self.calm_t = Some(now);
                    self.calm_frames = 0;
                    for i in 0..n {
                        self.cams[i].calm = f.smalls[i].cloned();
                    }
                    return None;
                }
            }
        }
        self.calm_frames += 1;
        if self.calm_frames < self.cfg.calm_frames || now - self.calm_t.unwrap() < self.cfg.calm_s {
            return None;
        }
        let (first_motion, motion_log) = (self.first_motion, self.motion_log.clone());
        let settling = self.settling.take();
        let mut change: Vec<Option<f64>> = vec![None; n];
        for &i in &present {
            change[i] = Some(changed(small(i), &self.cams[i].bg_small, crate::DIFF_MIN));
        }
        if max_change(&change) < CHANGE_MIN {
            // Rien de neuf : on suit doucement la lumière.
            if now - quiet_since > 5.0 {
                self.rebase(f, &present, now, self.darts == 0);
            }
            return None;
        }
        self.quiet_since = Some(now);
        // Cible redevenue comme au début du tour : fléchettes retirées.
        let mut empty: Option<f64> = None;
        for &i in &present {
            if let Some(e) = &self.cams[i].empty_small {
                let v = changed_light(small(i), e, crate::DIFF_MIN, &mut self.tmp);
                empty = Some(empty.map_or(v, |m: f64| m.max(v)));
            }
        }
        let empty = empty.unwrap_or(1.0);
        if self.darts > 0 && empty < EMPTY_MAX && empty < 0.5 * max_change(&change) {
            return Some(self.takeout(f, &present, now, &format!("écart {empty:.4}")));
        }
        if max_change(&change) > BIG_CHANGE {
            // Une caméra dont toute l'image a changé de luminosité (exposition, lumière du projecteur
            // pas encore revenue après une animation) n'est pas une main : on la recale sur le fond.
            for &i in &present {
                let c0 = change[i].unwrap();
                if c0 > BIG_CHANGE {
                    // Le fond est recalé sur l'image du moment (pas l'inverse) : le prochain fond reste une vraie image.
                    match_light(small(i), &self.cams[i].bg_small, &mut self.tmp);
                    let c2 = changed(small(i), &self.tmp, crate::DIFF_MIN);
                    if c2 < BIG_CHANGE {
                        self.logs.push(format!("lumière recalée sur {} ({c0:.3} -> {c2:.3})", self.name(i)));
                        self.load(i, f);
                        let c = &mut self.cams[i];
                        match_light(&c.cur, &c.bg, &mut self.tmp2);
                        std::mem::swap(&mut c.bg, &mut self.tmp2);
                        std::mem::swap(&mut c.bg_small, &mut self.tmp);
                        change[i] = Some(c2);
                    }
                }
            }
        }
        if max_change(&change) > BIG_CHANGE {
            if self.turn_over {
                // Tour fini à la main, puis main devant la cible : c'est le retrait.
                return Some(self.takeout(f, &present, now, "main après fin de tour"));
            }
            // Main ou objet resté devant une caméra : on repart de cette image, sans rien compter.
            self.logs.push(format!("gros changement ignoré ({:.3}, écart vide {empty:.4})", max_change(&change)));
            self.rebase(f, &present, now, self.darts == 0);
            return None;
        }
        let (obs, why) = self.observe(f, &present, &change, false);
        let usable = present.iter().filter(|&&i| f.cals[i].is_some()).count();
        if !obs.is_empty() && usable >= 2 && !pair_agrees(&to_obs(&obs)) {
            // Une vraie fléchette est vue par au moins 2 caméras qui concordent. Une seule caméra,
            // c'est presque toujours la lumière projetée (ombre de quelqu'un devant le projecteur,
            // reflet sur un logo imprimé) : on ne compte rien.
            let cams: Vec<String> = obs.iter().map(|o| self.name(o.0)).collect();
            let what = if obs.len() < 2 { "une seule caméra" } else { "caméras en désaccord" };
            self.logs.push(format!("tache ignorée ({what} : {})", cams.join(", ")));
            self.rebase(f, &present, now, self.darts == 0);
            return None;
        }
        if let Some(pos) = settling {
            // Fléchette déjà comptée pendant sa vibration : on la revoit au calme, par rapport à l'image
            // d'avant elle. Même endroit : l'image calme devient le fond, rien de neuf.
            let weak: Vec<Option<f64>> = (0..n).map(|i| f.smalls[i].map(|_| CHANGE_MIN)).collect();
            let (calm, _) = self.observe(f, &present, &weak, true);
            let calm = to_obs(&calm);
            let gap = pair_agrees(&calm).then(|| dist(fuse(&calm), pos));
            // Une autre fléchette arrivée avant le calme (caméras en pause pendant l'animation de la
            // première, ou lancer très rapproché) : vue par rapport à l'image où la première a été
            // comptée, ailleurs qu'elle. Sans ce contrôle, le nouveau fond l'avalait sans la compter.
            let o = to_obs(&obs);
            let other = (!o.is_empty() && pair_agrees(&o)).then(|| dist(fuse(&o), pos));
            if gap.is_none_or(|g| g < SETTLE_MM) && other.is_none_or(|g| g < SETTLE_MM) {
                self.logs.push(match gap {
                    Some(g) => format!("fléchette au calme : {g:.1} mm de la position comptée"),
                    None => "fléchette au calme : pas revue".into(),
                });
                self.rebase(f, &present, now, false);
                return None;
            }
            if let Some(o) = other.filter(|&o| o >= SETTLE_MM) {
                self.logs.push(format!("fléchette au calme, et une autre arrivée entre-temps à {o:.0} mm"));
            }
        }
        let gone = if obs.is_empty() { None } else { self.removed(f, &present) };
        if let Some(g) = gone {
            // Une fléchette en place a été retirée (sa zone est redevenue comme avant elle) : pas une nouvelle.
            self.placed.remove(g);
            self.darts = self.darts.saturating_sub(1);
            if self.darts == 0 {
                return Some(self.takeout(f, &present, now, "dernière fléchette retirée"));
            }
            self.logs.push("fléchette retirée".into());
            self.rebase(f, &present, now, false);
            return None;
        }
        if self.turn_over {
            if obs.is_empty() {
                return Some(self.takeout(f, &present, now, "retrait après fin de tour"));
            }
            // Fléchette du joueur suivant : la cible d'avant était donc déjà vide.
            self.logs.push("nouveau tour : cible d'avant prise comme vide".into());
            self.turn_over = false;
            self.darts = 0;
            self.placed.clear();
            self.empty_from_bg(&present);
        }
        self.rebase(f, &present, now, self.darts == 0 && obs.is_empty());
        if obs.is_empty() {
            let parts: Vec<String> = present.iter().map(|&i| format!("{} {:.4}", self.name(i), change[i].unwrap())).collect();
            self.logs.push(format!("changement sans fléchette ({})", parts.join(", ")));
            return None;
        }
        Some(self.commit(obs, why, change, now, first_motion, &motion_log, false))
    }

    /// Le fond « cible vide » devient le fond du moment (réduit), pour les caméras présentes.
    fn empty_from_bg(&mut self, present: &[usize]) {
        for &i in present {
            let c = &mut self.cams[i];
            let mut e = c.empty_small.take().unwrap_or_default();
            Self::small_of(&c.bg, &mut self.tmp, &mut self.rows, &mut e);
            c.empty_small = Some(e);
        }
    }

    /// Fléchette vue par chaque caméra (différence avec le fond), sans l'ombre portée.
    /// `from_pre` : par rapport à l'image d'avant la fléchette comptée en avance, au lieu du fond.
    fn observe(&mut self, f: &mut Frames, present: &[usize], change: &[Option<f64>], from_pre: bool) -> (Vec<(usize, Dart)>, Vec<Option<Why>>) {
        let n = self.cams.len();
        let mut why: Vec<Option<Why>> = vec![None; n];
        let mut todo = Vec::new();
        for &i in present {
            let has = if from_pre { self.cams[i].pre.is_some() } else { self.cams[i].has_bg };
            if f.cals[i].is_none() || !has || change[i].unwrap_or(0.0) < CHANGE_MIN / 3.0 {
                if f.cals[i].is_some() {
                    why[i] = Some(Why::WeakChange);
                }
                continue;
            }
            todo.push(i);
        }
        for &i in &todo {
            self.load(i, f);
            let c = &mut self.cams[i];
            let bg = if from_pre { c.pre.as_ref().unwrap() } else { &c.bg };
            c.finder.diff(bg, &c.cur);
        }
        // Ombre portée (vidéoprojecteur) : ce que plusieurs caméras voient au même endroit de la cible.
        let shadows = self.cfg.shadows && todo.len() >= 2;
        if shadows {
            let refs: Vec<(&Gray, &Calibration)> = todo.iter().map(|&i| (self.cams[i].finder.mask(), f.cals[i].unwrap())).collect();
            on_plane(&refs, &mut self.flat, &mut self.plane);
        }
        let mut obs = Vec::new();
        for (k, &i) in todo.iter().enumerate() {
            let remove = shadows.then(|| &self.flat[k]);
            match self.cams[i].finder.find_in_mask(f.cals[i].unwrap(), remove) {
                Ok(d) => obs.push((i, d)),
                Err(e) => why[i] = Some(Why::Reject(e)),
            }
        }
        (obs, why)
    }

    /// Pendant la vibration : compte la fléchette dès que sa position trouvée est stable.
    fn early(&mut self, f: &mut Frames, present: &[usize], now: f64, motion: f64) -> Option<Event> {
        let first = self.first_motion?;
        if self.settling.is_some()
            || self.turn_over
            || now - first < EARLY_AFTER
            || motion > EARLY_MOTION_MAX
            || present.iter().filter(|&&i| f.cals[i].is_some()).count() < 2
        {
            return None;
        }
        let mut change: Vec<Option<f64>> = vec![None; self.cams.len()];
        for &i in present {
            change[i] = Some(changed(f.smalls[i].unwrap(), &self.cams[i].bg_small, crate::DIFF_MIN));
        }
        let m = max_change(&change);
        if !(CHANGE_MIN..=BIG_CHANGE).contains(&m) {
            return None;
        }
        let (obs, why) = self.observe(f, present, &change, false);
        let o = to_obs(&obs);
        if !pair_agrees(&o) || self.removed(f, present).is_some() {
            self.early_hist.clear();
            return None;
        }
        let p = fuse(&o);
        self.early_hist.push(p);
        if self.early_hist.len() > self.cfg.early_n {
            self.early_hist.remove(0);
        }
        if self.early_hist.len() < self.cfg.early_n {
            return None;
        }
        let k = self.early_hist.len() as f64;
        let mid = [self.early_hist.iter().map(|q| q[0]).sum::<f64>() / k, self.early_hist.iter().map(|q| q[1]).sum::<f64>() / k];
        if self.early_hist.iter().any(|&q| dist(q, mid) > self.cfg.early_mm) {
            return None;
        }
        let (first_motion, motion_log) = (self.first_motion, self.motion_log.clone());
        let was_empty = self.darts == 0;
        if was_empty {
            // Le fond « cible vide » reste celui d'avant la fléchette.
            self.empty_from_bg(present);
        }
        self.rebase(f, present, now, false);
        for i in 0..self.cams.len() {
            let c = &mut self.cams[i];
            c.pre = present.contains(&i).then(|| c.before.clone());
        }
        self.settling = Some(p);
        self.calm_t = None;
        self.calm_frames = 0;
        Some(self.commit(obs, why, change, now, first_motion, &motion_log, true))
    }

    #[allow(clippy::too_many_arguments)]
    fn commit(&mut self, obs: Vec<(usize, Dart)>, why: Vec<Option<Why>>, change: Vec<Option<f64>>, now: f64, first_motion: Option<f64>, motion_log: &[(i64, f64)], early: bool) -> Event {
        let mut o = to_obs(&obs);
        let raw = fuse(&o);
        let xy = match &self.adjust {
            Some(a) => {
                a(&mut o);
                fuse(&o)
            }
            None => raw,
        };
        self.darts += 1;
        let mut crops = Vec::new();
        for (cam, d) in &obs {
            let g = &self.cams[*cam].before;
            let (bx, by, bw, bh) = (d.bbox.0 as usize, d.bbox.1 as usize, d.bbox.2 as usize, d.bbox.3 as usize);
            let (x0, y0) = (bx.saturating_sub(10), by.saturating_sub(10));
            let (x1, y1) = ((bx + bw + 10).min(g.width), (by + bh + 10).min(g.height));
            let mut pre = Vec::with_capacity((x1 - x0) * (y1 - y0));
            for y in y0..y1 {
                pre.extend_from_slice(&g.row(y)[x0..x1]);
            }
            crops.push(Crop { cam: *cam, rect: (x0, y0, x1, y1), pre });
        }
        self.placed.push(crops);
        let delay_ms = first_motion.map(|t| ((now - t) * 1000.0).round_ties_even() as i64);
        if let Some(delay) = delay_ms {
            let mut bursts = motion_log.windows(2).filter(|w| w[0].1 <= MOTION_MAX && w[1].1 > MOTION_MAX).count();
            bursts += motion_log.first().is_some_and(|m| m.1 > MOTION_MAX) as usize;
            let moves: Vec<String> = motion_log.iter().map(|(t, m)| format!("{t}:{m}")).collect();
            self.logs.push(format!(
                "mesure : {delay} ms depuis le 1er mouvement ({}), {bursts} reprises, mouvements {}",
                if early { "en vibration" } else { "au calme" },
                moves.join(" ")
            ));
        }
        Event::Dart(Throw { x: xy[0], y: xy[1], raw, obs, change, why, delay_ms, early })
    }

    /// Fléchette en place dont la zone ressemble de nouveau à l'image d'avant elle (son rang), ou rien.
    fn removed(&mut self, f: &mut Frames, present: &[usize]) -> Option<usize> {
        for p in (0..self.placed.len()).rev() {
            let (mut votes, mut yes) = (0usize, 0usize);
            for k in 0..self.placed[p].len() {
                let cam = self.placed[p][k].cam;
                if !present.contains(&cam) || !self.cams[cam].has_bg {
                    continue;
                }
                self.load(cam, f);
                let crop = &self.placed[p][k];
                let c = &self.cams[cam];
                let (x0, y0, x1, y1) = crop.rect;
                let (mut d_pre, mut d_bg) = (0u64, 0u64);
                if c.cur.width == c.bg.width && c.cur.height == c.bg.height && x1 <= c.cur.width && y1 <= c.cur.height {
                    for (j, y) in (y0..y1).enumerate() {
                        let (cur, bg) = (&c.cur.row(y)[x0..x1], &c.bg.row(y)[x0..x1]);
                        let pre = &crop.pre[j * (x1 - x0)..(j + 1) * (x1 - x0)];
                        for ((&a, &b), &q) in cur.iter().zip(pre).zip(bg) {
                            d_pre += a.abs_diff(b) as u64;
                            d_bg += a.abs_diff(q) as u64;
                        }
                    }
                }
                votes += 1;
                // Moyennes sur la même zone : comparer les sommes revient au même.
                yes += ((d_pre as f64) < 0.5 * d_bg as f64) as usize;
            }
            if votes > 0 && yes * 2 > votes {
                return Some(p);
            }
        }
        None
    }

    fn takeout(&mut self, f: &mut Frames, present: &[usize], now: f64, why: &str) -> Event {
        self.logs.push(format!("fléchettes retirées ({why})"));
        self.settling = None;
        self.placed.clear();
        self.darts = 0;
        self.turn_over = false;
        self.rebase(f, present, now, true);
        Event::Takeout
    }

    /// L'image du moment devient le fond. L'ancien fond reste disponible dans `before`.
    fn rebase(&mut self, f: &mut Frames, present: &[usize], now: f64, empty: bool) {
        self.first_motion = None;
        self.motion_log.clear();
        self.early_hist.clear();
        for &i in present {
            self.load(i, f);
            let c = &mut self.cams[i];
            std::mem::swap(&mut c.bg, &mut c.before);
            c.rebased = true;
            c.bg.clone_from(&c.cur);
            c.bg_small.clone_from(f.smalls[i].unwrap());
            if empty {
                c.empty_small = Some(f.smalls[i].unwrap().clone());
            }
        }
        self.quiet_since = Some(now);
    }
}

fn to_obs(obs: &[(usize, Dart)]) -> Vec<Obs> {
    obs.iter().map(|(cam, d)| Obs { cam: *cam, tip: d.tip, dir: d.dir, weight: 1.0, length: d.length }).collect()
}
