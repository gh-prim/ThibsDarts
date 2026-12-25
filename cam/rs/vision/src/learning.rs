//! Apprendre des corrections, sans toucher à la calibration : `learning.py` de la version Python,
//! avec les mêmes fichiers (`examples.jsonl`, `adjustments.json`) : ce qui a déjà été appris reste.
//!
//! Chaque fléchette détectée devient un exemple (les mesures de chaque caméra, pas les images).
//! Sans correction, on suppose que le segment détecté était le bon. Quand le joueur corrige en
//! touchant l'endroit exact sur la cible, l'exemple reçoit la vraie position.
//!
//! À partir des exemples corrigés, on calcule :
//! - un décalage sur le côté de l'axe, par caméra et par zone de la cible (6 zones de 60°), si au
//!   moins MIN_SAMPLES corrections vont dans le même sens, limité à MAX_OFFSET mm ;
//! - un poids par caméra : celle dont l'axe passe souvent loin de la vraie pointe compte moins.
//!
//! Un nouveau modèle n'est gardé que s'il retrouve plus de segments justes que l'ancien sur tous
//! les exemples enregistrés (rejeu).

use crate::fuse::{fuse, Obs};
use crate::json::Json;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const MIN_SAMPLES: usize = 5;
pub const MAX_OFFSET: f64 = 8.0;
pub const MAX_EXAMPLES: usize = 1000;
pub const ZONES: usize = 6;
/// Écart médian (mm) au-delà duquel on conseille de recalibrer une caméra.
pub const RECALIBRATE_MM: f64 = 10.0;

pub fn zone_of(x: f64, y: f64) -> usize {
    let a = x.atan2(-y).to_degrees().rem_euclid(360.0);
    ((a / (360.0 / ZONES as f64)).floor() as usize).min(ZONES - 1)
}

/// Arrondi décimal comme `round(v, n)` de Python.
fn round_dec(v: f64, n: usize) -> f64 {
    format!("{v:.n$}").parse().unwrap_or(v)
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

/// Mesure d'une caméra gardée dans un exemple.
#[derive(Debug, Clone, PartialEq)]
pub struct ExObs {
    pub cam: String,
    pub tip: [f64; 2],
    pub dir: Option<[f64; 2]>,
}

/// Distance (mm) entre la vraie pointe et l'axe vu par la caméra (ou sa pointe si pas d'axe).
pub fn lateral(o: &ExObs, truth: [f64; 2]) -> f64 {
    let v = [truth[0] - o.tip[0], truth[1] - o.tip[1]];
    match o.dir {
        None => v[0].hypot(v[1]),
        Some(d) => (v[0] * d[1] - v[1] * d[0]).abs(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Example {
    pub id: String,
    pub ts: i64,
    pub obs: Vec<ExObs>,
    pub fused: [f64; 2],
    /// Vraie position, si le joueur l'a touchée sur la cible.
    pub truth: Option<[f64; 2]>,
    pub truth_seg: String,
    pub corrected: bool,
    /// Fléchette annulée sur le hub : "fantome" ou "annulation".
    pub cancelled: Option<String>,
}

fn pair(v: [f64; 2]) -> Json {
    Json::Arr(vec![Json::Num(v[0]), Json::Num(v[1])])
}

fn read_pair(j: &Json) -> Option<[f64; 2]> {
    let a = j.arr()?;
    Some([a.first()?.num()?, a.get(1)?.num()?])
}

impl Example {
    fn to_json(&self) -> Json {
        let obs = self
            .obs
            .iter()
            .map(|o| {
                Json::Obj(vec![
                    ("cam".into(), Json::Str(o.cam.clone())),
                    ("tip".into(), pair(o.tip)),
                    ("dir".into(), o.dir.map_or(Json::Null, pair)),
                ])
            })
            .collect();
        let mut e = vec![
            ("id".to_string(), Json::Str(self.id.clone())),
            ("ts".to_string(), Json::Num(self.ts as f64)),
            ("obs".to_string(), Json::Arr(obs)),
            ("fused".to_string(), pair(self.fused)),
            ("truth".to_string(), self.truth.map_or(Json::Null, pair)),
            ("truth_seg".to_string(), Json::Str(self.truth_seg.clone())),
            ("corrected".to_string(), Json::Bool(self.corrected)),
        ];
        if let Some(c) = &self.cancelled {
            e.push(("cancelled".to_string(), Json::Str(c.clone())));
        }
        Json::Obj(e)
    }

    fn from_json(j: &Json) -> Option<Self> {
        let text = |k: &str| match j.get(k) {
            Some(Json::Str(s)) => Some(s.clone()),
            _ => None,
        };
        let obs = j
            .get("obs")?
            .arr()?
            .iter()
            .map(|o| {
                let cam = match o.get("cam")? {
                    Json::Str(s) => s.clone(),
                    _ => return None,
                };
                Some(ExObs { cam, tip: read_pair(o.get("tip")?)?, dir: o.get("dir").and_then(read_pair) })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            id: text("id")?,
            ts: j.get("ts").and_then(Json::num).unwrap_or(0.0) as i64,
            obs,
            fused: j.get("fused").and_then(read_pair).unwrap_or([0.0, 0.0]),
            truth: j.get("truth").and_then(read_pair),
            truth_seg: text("truth_seg")?,
            corrected: j.get("corrected") == Some(&Json::Bool(true)),
            cancelled: text("cancelled"),
        })
    }
}

/// Décalages par (caméra, zone) et poids par caméra.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Model {
    /// (caméra, zone, dx, dy, nombre de corrections)
    pub offsets: Vec<(String, usize, f64, f64, usize)>,
    pub weights: Vec<(String, f64)>,
}

impl Model {
    pub fn is_empty(&self) -> bool {
        self.offsets.is_empty() && self.weights.iter().all(|(_, w)| (w - 1.0).abs() < 1e-6)
    }

    pub fn weight(&self, cam: &str) -> f64 {
        self.weights.iter().find(|(c, _)| c == cam).map_or(1.0, |(_, w)| *w)
    }

    /// Pointe décalée et poids de la caméra `cam` pour une pointe vue en `tip`.
    pub fn adjust(&self, cam: &str, tip: [f64; 2]) -> ([f64; 2], f64) {
        let z = zone_of(tip[0], tip[1]);
        let tip = match self.offsets.iter().find(|o| o.0 == cam && o.1 == z) {
            Some(o) => [tip[0] + o.2, tip[1] + o.3],
            None => tip,
        };
        (tip, self.weight(cam))
    }

    pub fn to_json(&self) -> Json {
        let mut cams: Vec<(String, Json)> = Vec::new();
        for o in &self.offsets {
            let entry = Json::Arr(vec![Json::Num(round_dec(o.2, 2)), Json::Num(round_dec(o.3, 2)), Json::Num(o.4 as f64)]);
            match cams.iter_mut().find(|(c, _)| *c == o.0) {
                Some((_, Json::Obj(zs))) => zs.push((o.1.to_string(), entry)),
                _ => cams.push((o.0.clone(), Json::Obj(vec![(o.1.to_string(), entry)]))),
            }
        }
        let weights = self.weights.iter().map(|(c, w)| (c.clone(), Json::Num(round_dec(*w, 3)))).collect();
        Json::Obj(vec![("offsets".into(), Json::Obj(cams)), ("weights".into(), Json::Obj(weights))])
    }

    pub fn from_json(j: &Json) -> Self {
        let mut m = Model::default();
        for (cam, zs) in j.get("offsets").and_then(Json::obj).unwrap_or(&[]) {
            for (z, v) in zs.obj().unwrap_or(&[]) {
                let (Ok(z), Some(v)) = (z.parse::<usize>(), v.arr()) else { continue };
                if let (Some(dx), Some(dy)) = (v.first().and_then(Json::num), v.get(1).and_then(Json::num)) {
                    m.offsets.push((cam.clone(), z, dx, dy, v.get(2).and_then(Json::num).unwrap_or(0.0) as usize));
                }
            }
        }
        for (cam, w) in j.get("weights").and_then(Json::obj).unwrap_or(&[]) {
            if let Some(w) = w.num() {
                m.weights.push((cam.clone(), w));
            }
        }
        m
    }
}

/// Nouveau modèle à partir des exemples corrigés (avec vraie position).
pub fn fit(examples: &[Example]) -> Model {
    // (caméra, zone) -> résidus
    type Residuals = Vec<((String, usize), Vec<[f64; 2]>)>;
    let mut per: Residuals = Vec::new();
    let mut lat: Vec<(String, Vec<f64>)> = Vec::new();
    for e in examples {
        let Some(t) = e.truth else { continue };
        for o in &e.obs {
            let mut res = [t[0] - o.tip[0], t[1] - o.tip[1]];
            if let Some(d) = o.dir {
                // Seul l'écart sur le côté compte : en profondeur (le long de l'axe), la caméra est
                // toujours imprécise et la fusion ne s'en sert presque pas.
                let along = res[0] * d[0] + res[1] * d[1];
                res = [res[0] - along * d[0], res[1] - along * d[1]];
            }
            let key = (o.cam.clone(), zone_of(o.tip[0], o.tip[1]));
            match per.iter_mut().find(|(k, _)| *k == key) {
                Some((_, v)) => v.push(res),
                None => per.push((key, vec![res])),
            }
            match lat.iter_mut().find(|(c, _)| *c == o.cam) {
                Some((_, v)) => v.push(lateral(o, t)),
                None => lat.push((o.cam.clone(), vec![lateral(o, t)])),
            }
        }
    }
    let mut model = Model::default();
    for ((cam, z), rs) in &per {
        if rs.len() < MIN_SAMPLES {
            continue;
        }
        let mut med = [median(&mut rs.iter().map(|r| r[0]).collect::<Vec<_>>()), median(&mut rs.iter().map(|r| r[1]).collect::<Vec<_>>())];
        let spread = median(&mut rs.iter().map(|r| (r[0] - med[0]).hypot(r[1] - med[1])).collect::<Vec<_>>());
        let n = med[0].hypot(med[1]);
        // Décalage seulement s'il est net (plus grand que la dispersion) et utile (> 1,5 mm).
        if n < 1.5 || spread > n * 1.5 {
            continue;
        }
        if n > MAX_OFFSET {
            med = [med[0] / n * MAX_OFFSET, med[1] / n * MAX_OFFSET];
        }
        model.offsets.push((cam.clone(), *z, med[0], med[1], rs.len()));
    }
    let mut meds: Vec<(String, f64)> = lat.iter_mut().filter(|(_, v)| v.len() >= MIN_SAMPLES).map(|(c, v)| (c.clone(), median(v))).collect();
    if !meds.is_empty() {
        let reference = median(&mut meds.iter().map(|m| m.1).collect::<Vec<_>>());
        for (cam, m) in meds.drain(..) {
            model.weights.push((cam, (reference.max(1.0) / m.max(1.0)).powi(2).clamp(0.3, 1.0)));
        }
    }
    model
}

/// Position donnée par le croisement des caméras pour un exemple, avec ce modèle.
pub fn fuse_example(model: &Model, obs: &[ExObs]) -> [f64; 2] {
    let o: Vec<Obs> = obs
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let (tip, weight) = model.adjust(&o.cam, o.tip);
            Obs { cam: i, tip, dir: o.dir, weight, length: 0.0 }
        })
        .collect();
    fuse(&o)
}

/// (segments justes, erreur moyenne en mm sur les exemples corrigés) avec ce modèle.
pub fn score(model: &Model, examples: &[Example], segment: &dyn Fn(f64, f64) -> String) -> (usize, f64) {
    let (mut good, mut errs) = (0, Vec::new());
    for e in examples {
        if e.cancelled.is_some() || e.obs.is_empty() {
            continue;
        }
        let p = fuse_example(model, &e.obs);
        if segment(p[0], p[1]) == e.truth_seg {
            good += 1;
        }
        if let Some(t) = e.truth {
            errs.push((p[0] - t[0]).hypot(p[1] - t[1]));
        }
    }
    (good, if errs.is_empty() { 0.0 } else { errs.iter().sum::<f64>() / errs.len() as f64 })
}

/// Résultat du dernier ajustement.
#[derive(Debug, Clone, PartialEq)]
pub struct Refit {
    pub ts: i64,
    pub kept: bool,
    pub old_good: usize,
    pub new_good: usize,
    pub old_err: f64,
    pub new_err: f64,
    pub examples: usize,
}

/// Exemples (examples.jsonl) et modèle retenu (adjustments.json) dans le dossier de données.
pub struct Learner {
    examples_file: PathBuf,
    model_file: PathBuf,
    pub examples: Vec<Example>,
    pub model: Model,
    /// Dernier ajustement, tel qu'écrit dans le fichier.
    pub history: Json,
}

impl Learner {
    pub fn open(data_dir: &Path) -> Self {
        let (examples_file, model_file) = (data_dir.join("examples.jsonl"), data_dir.join("adjustments.json"));
        let mut examples: Vec<Example> = std::fs::read_to_string(&examples_file)
            .map(|t| t.lines().filter(|l| !l.trim().is_empty()).filter_map(|l| Example::from_json(&Json::parse(l)?)).collect())
            .unwrap_or_default();
        if examples.len() > MAX_EXAMPLES {
            examples.drain(..examples.len() - MAX_EXAMPLES);
        }
        let saved = std::fs::read_to_string(&model_file).ok().and_then(|t| Json::parse(&t));
        let model = saved.as_ref().and_then(|s| s.get("model")).map(Model::from_json).unwrap_or_default();
        let history = saved.as_ref().and_then(|s| s.get("last")).cloned().unwrap_or(Json::Obj(Vec::new()));
        Self { examples_file, model_file, examples, model, history }
    }

    /// Nouvelle fléchette détectée : exemple supposé juste tant qu'il n'est pas corrigé.
    pub fn add(&mut self, id: &str, obs: &[ExObs], x: f64, y: f64, segment: &str, ts: i64) -> std::io::Result<()> {
        let obs = obs
            .iter()
            .map(|o| ExObs {
                cam: o.cam.clone(),
                tip: [round_dec(o.tip[0], 2), round_dec(o.tip[1], 2)],
                dir: o.dir.map(|d| [round_dec(d[0], 4), round_dec(d[1], 4)]),
            })
            .collect();
        let e = Example { id: id.into(), ts, obs, fused: [round_dec(x, 2), round_dec(y, 2)], truth: None, truth_seg: segment.into(), corrected: false, cancelled: None };
        let line = e.to_json().compact();
        self.examples.push(e);
        if self.examples.len() > MAX_EXAMPLES + 200 {
            self.examples.drain(..self.examples.len() - MAX_EXAMPLES);
            self.save_examples()
        } else {
            // Ajout en fin de fichier : pas de réécriture à chaque fléchette (carte SD).
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&self.examples_file)?;
            writeln!(f, "{line}")
        }
    }

    /// Correction du joueur : vrai segment, et vraie position s'il l'a touchée sur la cible.
    /// `None` : fléchette inconnue.
    pub fn correct(&mut self, id: &str, seg: &str, truth: Option<[f64; 2]>, segment: &dyn Fn(f64, f64) -> String, ts: i64) -> std::io::Result<Option<Refit>> {
        let Some(e) = self.examples.iter_mut().rev().find(|e| e.id == id) else { return Ok(None) };
        e.truth_seg = seg.into();
        e.truth = truth;
        e.corrected = true;
        self.save_examples()?;
        let candidate = fit(&self.examples);
        let old = score(&self.model, &self.examples, segment);
        let new = score(&candidate, &self.examples, segment);
        let kept = new.0 > old.0 || (new.0 == old.0 && new.1 < old.1 - 0.2);
        if kept {
            self.model = candidate;
        }
        let r = Refit { ts, kept, old_good: old.0, new_good: new.0, old_err: round_dec(old.1, 1), new_err: round_dec(new.1, 1), examples: self.examples.len() };
        self.history = Json::Obj(vec![
            ("ts".into(), Json::Num(ts as f64)),
            ("kept".into(), Json::Bool(kept)),
            ("old_good".into(), Json::Num(r.old_good as f64)),
            ("new_good".into(), Json::Num(r.new_good as f64)),
            ("old_err".into(), Json::Num(r.old_err)),
            ("new_err".into(), Json::Num(r.new_err)),
            ("examples".into(), Json::Num(r.examples as f64)),
        ]);
        self.save_model()?;
        Ok(Some(r))
    }

    /// Fléchette annulée sur le hub (fantôme, annulation) : sa valeur n'est plus supposée juste,
    /// elle sort de la validation. Rien à apprendre de sa position. `false` : fléchette inconnue.
    pub fn cancel(&mut self, id: &str, reason: &str) -> std::io::Result<bool> {
        let Some(e) = self.examples.iter_mut().rev().find(|e| e.id == id) else { return Ok(false) };
        e.cancelled = Some(reason.into());
        e.truth = None;
        self.save_examples()?;
        Ok(true)
    }

    /// Oublie les ajustements appris (les exemples restent).
    pub fn reset(&mut self, ts: i64) -> std::io::Result<()> {
        self.model = Model::default();
        self.history = Json::Obj(vec![("reset".into(), Json::Num(ts as f64))]);
        self.save_model()
    }

    /// Faits par caméra : corrections, écart médian à la vraie pointe, poids, zones ajustées.
    pub fn stats(&self) -> Json {
        let mut per: Vec<(String, Vec<f64>)> = Vec::new();
        let mut with_position = 0;
        for e in &self.examples {
            let Some(t) = e.truth else { continue };
            with_position += 1;
            for o in &e.obs {
                match per.iter_mut().find(|(c, _)| *c == o.cam) {
                    Some((_, v)) => v.push(lateral(o, t)),
                    None => per.push((o.cam.clone(), vec![lateral(o, t)])),
                }
            }
        }
        let mut names: Vec<String> = per.iter().map(|p| p.0.clone()).collect();
        for c in self.model.weights.iter().map(|w| &w.0).chain(self.model.offsets.iter().map(|o| &o.0)) {
            if !names.contains(c) {
                names.push(c.clone());
            }
        }
        let cams = names
            .iter()
            .map(|cam| {
                let mut v = per.iter().find(|p| p.0 == *cam).map(|p| p.1.clone()).unwrap_or_default();
                let med = (!v.is_empty()).then(|| median(&mut v));
                let entry = Json::Obj(vec![
                    ("corrections".into(), Json::Num(v.len() as f64)),
                    ("median_mm".into(), med.map_or(Json::Null, |m| Json::Num(round_dec(m, 1)))),
                    ("weight".into(), Json::Num(round_dec(self.model.weight(cam), 2))),
                    ("zones".into(), Json::Num(self.model.offsets.iter().filter(|o| o.0 == *cam).count() as f64)),
                    ("recalibrate".into(), Json::Bool(med.is_some_and(|m| v.len() >= MIN_SAMPLES && m > RECALIBRATE_MM))),
                ]);
                (cam.clone(), entry)
            })
            .collect();
        Json::Obj(vec![
            ("examples".into(), Json::Num(self.examples.len() as f64)),
            ("corrected".into(), Json::Num(self.examples.iter().filter(|e| e.corrected).count() as f64)),
            ("ghosts".into(), Json::Num(self.examples.iter().filter(|e| e.cancelled.as_deref() == Some("fantome")).count() as f64)),
            ("with_position".into(), Json::Num(with_position as f64)),
            ("cams".into(), Json::Obj(cams)),
            ("model".into(), self.model.to_json()),
            ("last".into(), self.history.clone()),
        ])
    }

    fn save_examples(&self) -> std::io::Result<()> {
        let tmp = self.examples_file.with_extension("jsonl.tmp");
        let mut text = String::new();
        for e in &self.examples {
            text.push_str(&e.to_json().compact());
            text.push('\n');
        }
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.examples_file)
    }

    fn save_model(&self) -> std::io::Result<()> {
        let tmp = self.model_file.with_extension("json.tmp");
        let all = Json::Obj(vec![("model".into(), self.model.to_json()), ("last".into(), self.history.clone())]);
        std::fs::write(&tmp, all.pretty())?;
        std::fs::rename(&tmp, &self.model_file)
    }
}
