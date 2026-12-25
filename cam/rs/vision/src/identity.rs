//! Reconnaître une caméra à ce qu'elle voit.
//!
//! Les 3 caméras sont identiques jusqu'au numéro de série : rien dans le matériel ne les distingue.
//! Quand le propriétaire nomme une caméra ("Bas"), on garde une image de référence de sa vue.
//! Ensuite chaque caméra branchée est comparée aux références et reçoit le nom de celle qui lui
//! ressemble le plus, quel que soit le port USB.
//!
//! Mêmes fichiers que la version Python (`cameras.json`, `cameras/ref-*.png`) : les caméras déjà
//! nommées le restent. La comparaison est plus simple que les points ORB d'OpenCV : les caméras
//! sont fixées autour de la cible, donc la même caméra revoit la même image, à la lumière, aux
//! fléchettes et à quelques pixels près. On compare les contours (insensibles à la lumière) de
//! l'image réduite, en tolérant un petit décalage.

use crate::json::Json;
use crate::traces::slug;
use crate::Gray;
use std::path::{Path, PathBuf};

/// Ressemblance minimale (sur 100) pour dire qu'une vue correspond à une référence.
pub const MIN_SCORE: u32 = 45;
/// Taille des images de référence gardées (celle de l'aperçu de la version Python).
pub const REF_SIZE: (usize, usize) = (640, 360);
const W: usize = 160;
const H: usize = 90;
/// Décalage toléré, en pixels de l'image réduite (un huitième de la pleine résolution).
const SHIFT: i32 = 6;

/// Contours de l'image réduite à 160 x 90 : pente horizontale et verticale de chaque pixel.
#[derive(Debug, Clone, PartialEq)]
pub struct Features {
    gx: Vec<f32>,
    gy: Vec<f32>,
}

/// Réduit une image à `w` x `h` en moyennant chaque zone.
pub fn shrink(src: &Gray, w: usize, h: usize) -> Gray {
    let mut out = Gray { width: w, height: h, data: vec![0; w * h] };
    if src.width == 0 || src.height == 0 {
        return out;
    }
    for y in 0..h {
        let (y0, y1) = (y * src.height / h, ((y + 1) * src.height / h).max(y * src.height / h + 1).min(src.height));
        for x in 0..w {
            let (x0, x1) = (x * src.width / w, ((x + 1) * src.width / w).max(x * src.width / w + 1).min(src.width));
            let mut sum = 0u32;
            for yy in y0..y1 {
                sum += src.data[yy * src.width + x0..yy * src.width + x1].iter().map(|&v| v as u32).sum::<u32>();
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            out.data[y * w + x] = ((sum + n / 2) / n) as u8;
        }
    }
    out
}

pub fn features(gray: &Gray) -> Features {
    let small = shrink(gray, W, H);
    // Léger lissage : le grain de la caméra ne doit pas compter comme un contour.
    let mut soft = vec![0f32; W * H];
    for y in 0..H {
        for x in 0..W {
            let (mut s, mut n) = (0u32, 0u32);
            for yy in y.saturating_sub(1)..(y + 2).min(H) {
                for xx in x.saturating_sub(1)..(x + 2).min(W) {
                    s += small.data[yy * W + xx] as u32;
                    n += 1;
                }
            }
            soft[y * W + x] = s as f32 / n as f32;
        }
    }
    let (mut gx, mut gy) = (vec![0f32; W * H], vec![0f32; W * H]);
    for y in 1..H - 1 {
        for x in 1..W - 1 {
            gx[y * W + x] = soft[y * W + x + 1] - soft[y * W + x - 1];
            gy[y * W + x] = soft[(y + 1) * W + x] - soft[(y - 1) * W + x];
        }
    }
    Features { gx, gy }
}

/// Ressemblance de deux vues, de 0 à 100 : accord des contours, au meilleur petit décalage.
pub fn score(a: &Features, b: &Features) -> u32 {
    let mut best = 0f64;
    for dy in -SHIFT..=SHIFT {
        for dx in -SHIFT..=SHIFT {
            let (mut ab, mut aa, mut bb) = (0f64, 0f64, 0f64);
            for y in SHIFT.max(-dy).max(0) as usize..(H as i32 - SHIFT.max(dy)) as usize {
                let ra = y * W;
                let rb = (y as i32 + dy) as usize * W;
                for x in SHIFT as usize..W - SHIFT as usize {
                    let (i, j) = (ra + x, rb + (x as i32 + dx) as usize);
                    let (ax, ay, bx, by) = (a.gx[i] as f64, a.gy[i] as f64, b.gx[j] as f64, b.gy[j] as f64);
                    ab += ax * bx + ay * by;
                    aa += ax * ax + ay * ay;
                    bb += bx * bx + by * by;
                }
            }
            if aa > 0.0 && bb > 0.0 {
                best = best.max(ab / (aa * bb).sqrt());
            }
        }
    }
    (best * 100.0).round() as u32
}

/// `views` : (identifiant de caméra, contours), `refs` : (nom, contours). Rend pour chaque caméra
/// (nom ou rien, ressemblance).
///
/// Essaie toutes les répartitions et garde celle qui a le meilleur total, chaque nom n'allant
/// qu'à une caméra.
pub fn assign(views: &[(String, &Features)], refs: &[(String, &Features)]) -> Vec<(String, Option<String>, u32)> {
    let scores: Vec<Vec<u32>> = views.iter().map(|v| refs.iter().map(|r| score(v.1, r.1)).collect()).collect();
    // pick[i] : référence donnée à la caméra i.
    fn search(i: usize, scores: &[Vec<u32>], used: &mut Vec<bool>, pick: &mut Vec<Option<usize>>, best: &mut (i64, Vec<Option<usize>>)) {
        if i == scores.len() {
            let total: i64 = pick.iter().enumerate().filter_map(|(c, p)| p.map(|r| scores[c][r] as i64)).filter(|&s| s >= MIN_SCORE as i64).sum();
            if total > best.0 {
                *best = (total, pick.clone());
            }
            return;
        }
        for r in 0..used.len() {
            if !used[r] {
                used[r] = true;
                pick[i] = Some(r);
                search(i + 1, scores, used, pick, best);
                used[r] = false;
            }
        }
        pick[i] = None;
        search(i + 1, scores, used, pick, best);
    }
    let mut best = (-1i64, vec![None; views.len()]);
    search(0, &scores, &mut vec![false; refs.len()], &mut vec![None; views.len()], &mut best);
    views
        .iter()
        .zip(&best.1)
        .enumerate()
        .map(|(c, (v, p))| match p {
            Some(r) if scores[c][*r] >= MIN_SCORE => (v.0.clone(), Some(refs[*r].0.clone()), scores[c][*r]),
            Some(r) => (v.0.clone(), None, scores[c][*r]),
            None => (v.0.clone(), None, 0),
        })
        .collect()
}

/// Images de référence nommées, dans `<dossier>/cameras/` et `cameras.json`.
pub struct RefStore {
    dir: PathBuf,
    file: PathBuf,
    /// (nom, fichier PNG, contours)
    pub refs: Vec<(String, String, Features)>,
}

impl RefStore {
    pub fn open(data_dir: &Path) -> Self {
        let (dir, file) = (data_dir.join("cameras"), data_dir.join("cameras.json"));
        let saved = std::fs::read_to_string(&file).ok().and_then(|t| Json::parse(&t));
        let mut refs = Vec::new();
        for (name, png) in saved.as_ref().and_then(|s| s.get("refs")).and_then(Json::obj).unwrap_or(&[]) {
            let Json::Str(png) = png else { continue };
            // Le nom du fichier vient d'un fichier de réglages : jamais hors du dossier des références.
            if png.contains('/') || png.contains("..") {
                continue;
            }
            if let Some(gray) = std::fs::read(dir.join(png)).ok().and_then(|b| crate::png::read_gray(&b)) {
                refs.push((name.clone(), png.clone(), features(&gray)));
            }
        }
        Self { dir, file, refs }
    }

    pub fn names(&self) -> Vec<String> {
        self.refs.iter().map(|r| r.0.clone()).collect()
    }

    pub fn features(&self) -> Vec<(String, &Features)> {
        self.refs.iter().map(|r| (r.0.clone(), &r.2)).collect()
    }

    /// Garde la vue `gray` comme référence de la caméra `name`.
    pub fn set(&mut self, name: &str, gray: &Gray) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let png = format!("ref-{}.png", slug(name));
        let view = if (gray.width, gray.height) == REF_SIZE { gray.clone() } else { shrink(gray, REF_SIZE.0, REF_SIZE.1) };
        std::fs::write(self.dir.join(&png), crate::png::write_gray(view.width, view.height, &view.data))?;
        let entry = (name.to_string(), png, features(&view));
        match self.refs.iter_mut().find(|r| r.0 == name) {
            Some(r) => *r = entry,
            None => self.refs.push(entry),
        }
        self.save()
    }

    pub fn remove(&mut self, name: &str) -> std::io::Result<()> {
        let before = self.refs.len();
        self.refs.retain(|r| r.0 != name);
        if self.refs.len() != before {
            self.save()?;
        }
        Ok(())
    }

    fn save(&self) -> std::io::Result<()> {
        let refs = self.refs.iter().map(|r| (r.0.clone(), Json::Str(r.1.clone()))).collect();
        let tmp = self.file.with_extension("json.tmp");
        std::fs::write(&tmp, Json::Obj(vec![("refs".into(), Json::Obj(refs))]).pretty())?;
        std::fs::rename(&tmp, &self.file)
    }
}
