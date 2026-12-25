//! Calibrations des caméras, dans `<dossier>/calibration.json` : le même fichier que la version
//! Python, lu et écrit dans le même format. Une calibration faite avec la version Python reste
//! valable telle quelle : on relit les points cliqués et on refait le même calcul.

use crate::calibrate::{Calibrated, Rings};
use crate::json::Json;
use std::path::{Path, PathBuf};

/// Calibrations par nom de caméra (« Bas », « Haut gauche », « Haut droite »).
pub struct CalibStore {
    file: PathBuf,
    /// Dans l'ordre du fichier.
    pub cals: Vec<(String, Calibrated)>,
}

impl CalibStore {
    /// Lit le fichier. Fichier absent ou illisible : aucune calibration. Une caméra dont les
    /// points sont incohérents est ignorée, les autres sont gardées.
    pub fn open(data_dir: &Path) -> Self {
        let file = data_dir.join("calibration.json");
        let mut cals = Vec::new();
        if let Some(Json::Obj(all)) = std::fs::read_to_string(&file).ok().and_then(|t| Json::parse(&t)) {
            for (name, c) in &all {
                if let Some(cal) = read_one(c) {
                    cals.push((name.clone(), cal));
                }
            }
        }
        Self { file, cals }
    }

    pub fn get(&self, name: &str) -> Option<&Calibrated> {
        self.cals.iter().find(|(n, _)| n == name).map(|(_, c)| c)
    }

    /// Rayons des bandes de la cible : moyenne des caméras qui les ont mesurés.
    pub fn rings(&self) -> Rings {
        let m: Vec<&Rings> = self.cals.iter().filter(|(_, c)| c.full).map(|(_, c)| &c.rings).collect();
        if m.is_empty() {
            return Rings::default();
        }
        let k = m.len() as f64;
        Rings {
            double_in: m.iter().map(|r| r.double_in).sum::<f64>() / k,
            triple_out: m.iter().map(|r| r.triple_out).sum::<f64>() / k,
            triple_in: m.iter().map(|r| r.triple_in).sum::<f64>() / k,
        }
    }

    /// Enregistre (ou retire, avec `None`) la calibration d'une caméra, puis réécrit le fichier
    /// (fichier temporaire puis renommage : jamais de fichier à moitié écrit).
    pub fn set(&mut self, name: &str, cal: Option<Calibrated>) -> std::io::Result<()> {
        let at = self.cals.iter().position(|(n, _)| n == name);
        match (at, cal) {
            (Some(i), Some(c)) => self.cals[i].1 = c,
            (Some(i), None) => {
                self.cals.remove(i);
            }
            (None, Some(c)) => self.cals.push((name.to_string(), c)),
            (None, None) => {}
        }
        let round1 = |v: f64| Json::Num((v * 10.0).round_ties_even() / 10.0);
        let all = self
            .cals
            .iter()
            .map(|(n, c)| {
                let points = c.points.iter().map(|p| Json::Arr(vec![Json::Num(p[0]), Json::Num(p[1])])).collect();
                let rings = vec![
                    ("double_in".to_string(), round1(c.rings.double_in)),
                    ("triple_out".to_string(), round1(c.rings.triple_out)),
                    ("triple_in".to_string(), round1(c.rings.triple_in)),
                ];
                let entry = vec![
                    ("points".to_string(), Json::Arr(points)),
                    ("size".to_string(), Json::Arr(vec![Json::Num(c.size.0 as f64), Json::Num(c.size.1 as f64)])),
                    ("rings".to_string(), Json::Obj(rings)),
                ];
                (n.clone(), Json::Obj(entry))
            })
            .collect();
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.file.with_extension("json.tmp");
        std::fs::write(&tmp, Json::Obj(all).pretty())?;
        std::fs::rename(&tmp, &self.file)
    }
}

fn read_one(c: &Json) -> Option<Calibrated> {
    let points: Vec<[f64; 2]> = c
        .get("points")?
        .arr()?
        .iter()
        .map(|p| {
            let p = p.arr()?;
            Some([p.first()?.num()?, p.get(1)?.num()?])
        })
        .collect::<Option<_>>()?;
    let size = match c.get("size").and_then(|s| s.arr()) {
        Some(s) => (s.first()?.num()? as u32, s.get(1)?.num()? as u32),
        None => (1280, 720),
    };
    Calibrated::new(&points, size).ok()
}
