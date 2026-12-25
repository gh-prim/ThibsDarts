//! La fléchette vue par une caméra : `find_dart()`, `_dart_from()` et `_extend_tip()` du détecteur Python.

use crate::calib::Calibration;
use crate::fitline::{fit_line_huber, FitScratch};
use crate::{BOARD_LIMIT, DART_MAX_AREA, DART_MIN_AREA, DIFF_MIN, PIECE_GAP};
use dartimg::{close, components, diff_mask, Components, Gray, Scratch};

/// Ce qu'une caméra a vu d'une fléchette.
#[derive(Debug, Clone, PartialEq)]
pub struct Dart {
    /// Pointe sur la cible (mm).
    pub tip: [f64; 2],
    /// Direction de la fléchette sur la cible, de la pointe vers l'empennage.
    pub dir: Option<[f64; 2]>,
    /// Pointe et bout de l'empennage dans l'image (px).
    pub tip_img: [f64; 2],
    pub tail_img: [f64; 2],
    /// Pixels de la tache retenue.
    pub area: u32,
    /// Longueur de la tache le long de son axe (px).
    pub length: f64,
    /// Boîte englobante de la tache : x, y, largeur, hauteur.
    pub bbox: (u32, u32, u32, u32),
    /// Tache retenue, découpée à sa boîte englobante (0 ou 255, ligne par ligne) : pour la trace.
    pub mask: Vec<u8>,
}

/// Pourquoi aucune fléchette n'a été retenue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    NoBlob,
    TooSmall,
    TooBig,
    TooShort,
    OffBoard,
}

impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Reject::NoBlob => "aucune tache",
            Reject::TooSmall => "tache trop petite",
            Reject::TooBig => "tache trop grande",
            Reject::TooShort => "tache trop courte",
            Reject::OffBoard => "pointe hors cible",
        })
    }
}

fn dot(a: [f64; 2], b: [f64; 2]) -> f64 {
    a[0] * b[0] + a[1] * b[1]
}

fn norm(a: [f64; 2]) -> f64 {
    a[0].hypot(a[1])
}

/// Recherche de fléchette pour une caméra. Garde ses tampons d'un appel à l'autre.
#[derive(Default)]
pub struct Finder {
    scratch: Scratch,
    mask: Gray,
    full: Gray,
    closed: Gray,
    tmp: Gray,
    comps: Components,
    pts: Vec<[f32; 2]>,
    fit_pts: Vec<[f32; 2]>,
    proj: Vec<f64>,
    keep: Vec<bool>,
    fit: FitScratch,
}

impl Finder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Masque calculé par le dernier `diff`.
    pub fn mask(&self) -> &Gray {
        &self.mask
    }

    /// Pixels changés entre le fond et l'image du moment, avant retrait des ombres (pour `plane::on_plane`).
    pub fn diff(&mut self, bg: &Gray, cur: &Gray) -> &Gray {
        diff_mask(bg, cur, DIFF_MIN, &mut self.mask, &mut self.scratch);
        &self.mask
    }

    /// Nouvelle fléchette entre deux images grises pleine résolution.
    /// `remove` : pixels à ignorer (ombre portée, vue à plat par plusieurs caméras).
    pub fn find(&mut self, bg: &Gray, cur: &Gray, cal: &Calibration, remove: Option<&Gray>) -> Result<Dart, Reject> {
        diff_mask(bg, cur, DIFF_MIN, &mut self.mask, &mut self.scratch);
        self.find_in_mask(cal, remove)
    }

    /// Comme `find`, à partir du masque déjà calculé par `diff` (que cet appel modifie).
    pub fn find_in_mask(&mut self, cal: &Calibration, remove: Option<&Gray>) -> Result<Dart, Reject> {
        let has_full = remove.is_some();
        if let Some(rm) = remove {
            assert_eq!((rm.width, rm.height), (self.mask.width, self.mask.height), "masque d'ombre de mauvaise taille");
            close(&self.mask, 9, &mut self.full, &mut self.tmp);
            for (m, &r) in self.mask.data.iter_mut().zip(&rm.data) {
                *m &= !r;
            }
        }
        close(&self.mask, 9, &mut self.closed, &mut self.tmp);
        components(&self.closed, &mut self.comps);
        // Plusieurs taches possibles (fléchette, ombre, câble, reflet) : on essaie les plus grosses
        // et on garde la plus grosse fléchette plausible, pas juste la plus grosse tache.
        let mut cands: Vec<u32> =
            (1..=self.comps.len() as u32).filter(|&i| self.comps.stat(i).area >= DART_MIN_AREA / 3).collect();
        cands.sort_by_key(|&i| std::cmp::Reverse(self.comps.stat(i).area));
        cands.truncate(6);
        let limit = BOARD_LIMIT + if has_full { 60.0 } else { 0.0 };
        let (mut first_reason, mut best): (Option<Reject>, Option<Dart>) = (None, None);
        for main in cands {
            let mut r = self.dart_from(main, cal, limit);
            if has_full {
                r = r.and_then(|d| extend_tip(d, &self.full, cal));
            }
            match r {
                Err(e) => {
                    first_reason.get_or_insert(e);
                }
                Ok(d) => {
                    if best.as_ref().is_none_or(|b| d.area > b.area) {
                        best = Some(d);
                    }
                }
            }
        }
        best.ok_or(first_reason.unwrap_or(Reject::NoBlob))
    }

    /// Fléchette construite autour de la tache `main`, ou la raison du refus.
    fn dart_from(&mut self, main: u32, cal: &Calibration, limit: f64) -> Result<Dart, Reject> {
        let comps = &self.comps;
        let n = comps.len() as u32;
        let st = *comps.stat(main);
        let c0 = [st.cx, st.cy];
        let up = cal.normal_dir(c0); // direction attendue pointe -> empennage dans l'image
        let pts = &mut self.pts;
        pts.clear();
        comps.for_each_pixel(|l| l == main, |x, y| pts.push([x as f32, y as f32]));
        let (mut axis, mut axis_is_up) = (up, true);
        if pts.len() >= 5 {
            // Axe principal de la tache (covariance des pixels).
            let k = pts.len() as f64;
            let (mut mx, mut my) = (0f64, 0f64);
            for p in pts.iter() {
                mx += p[0] as f64;
                my += p[1] as f64;
            }
            mx /= k;
            my /= k;
            let (mut a, mut b, mut c) = (0f64, 0f64, 0f64);
            for p in pts.iter() {
                let (dx, dy) = (p[0] as f64 - mx, p[1] as f64 - my);
                a += dx * dx;
                b += dx * dy;
                c += dy * dy;
            }
            a /= k - 1.0;
            b /= k - 1.0;
            c /= k - 1.0;
            let half = ((a - c) / 2.0).hypot(b);
            let (lo, hi) = ((a + c) / 2.0 - half, (a + c) / 2.0 + half);
            let mut v = if (hi - a).abs() >= (hi - c).abs() { [b, hi - a] } else { [hi - c, b] };
            let nv = norm(v);
            v = if nv > 0.0 { [v[0] / nv, v[1] / nv] } else if a >= c { [1.0, 0.0] } else { [0.0, 1.0] };
            // Tache allongée (fût) : son axe. Tache ronde (empennage seul) : la direction attendue.
            if hi > 9.0 * lo.max(1e-6) && dot(v, up).abs() > 0.5 {
                axis = if dot(v, up) > 0.0 { v } else { [-v[0], -v[1]] };
                axis_is_up = false;
            }
        }
        // Le fût, fin, se coupe souvent en morceaux : on garde ceux qui sont dans l'axe de la fléchette.
        // Les morceaux doivent se suivre (trou de moins de PIECE_GAP px) : des petites taches de bruit
        // alignées par hasard de l'autre côté de la cible ne doivent pas rallonger la fléchette.
        let (mut lo, mut hi) = (f64::MAX, f64::MIN);
        for p in pts.iter() {
            let t = dot([p[0] as f64 - c0[0], p[1] as f64 - c0[1]], axis);
            lo = lo.min(t);
            hi = hi.max(t);
        }
        let mut near_axis: Vec<(u32, f64, f64)> = Vec::new();
        for i in 1..=n {
            let s = comps.stat(i);
            if i == main || s.area < 15 {
                continue;
            }
            let c = [s.cx - c0[0], s.cy - c0[1]];
            let along = dot(c, axis);
            if (c[0] * axis[1] - c[1] * axis[0]).abs() < (10.0 + 0.15 * along.abs()).min(40.0) && along.abs() < 450.0 {
                // Étendue du morceau le long de l'axe, depuis sa boîte englobante.
                let (x, y, w, h) = (s.x as f64, s.y as f64, s.width as f64, s.height as f64);
                let (mut a, mut b) = (f64::MAX, f64::MIN);
                for corner in [[x, y], [x + w, y], [x, y + h], [x + w, y + h]] {
                    let t = dot([corner[0] - c0[0], corner[1] - c0[1]], axis);
                    a = a.min(t);
                    b = b.max(t);
                }
                near_axis.push((i, a, b));
            }
        }
        let keep = &mut self.keep;
        keep.clear();
        keep.resize(n as usize + 1, false);
        keep[main as usize] = true;
        let (mut area, mut pieces) = (st.area as u64, 1usize);
        let mut grown = true;
        while grown {
            grown = false;
            near_axis.retain(|&(i, a, b)| {
                if a <= hi + PIECE_GAP && b >= lo - PIECE_GAP {
                    keep[i as usize] = true;
                    area += comps.stat(i).area as u64;
                    pieces += 1;
                    lo = lo.min(a);
                    hi = hi.max(b);
                    grown = true;
                    false
                } else {
                    true
                }
            });
        }
        if area < DART_MIN_AREA as u64 {
            return Err(Reject::TooSmall);
        }
        if area > DART_MAX_AREA as u64 {
            return Err(Reject::TooBig);
        }
        pts.clear();
        comps.for_each_pixel(|l| keep[l as usize], |x, y| pts.push([x as f32, y as f32]));
        let mut line = if pieces > 1 && axis_is_up {
            // Empennage + morceaux de fût : l'axe passe par le centre de l'empennage et le fût.
            let fit_pts = &mut self.fit_pts;
            fit_pts.clear();
            comps.for_each_pixel(|l| l != main && keep[l as usize], |x, y| fit_pts.push([x as f32, y as f32]));
            let rep = fit_pts.len().min(200);
            fit_pts.extend(std::iter::repeat_n([c0[0] as f32, c0[1] as f32], rep));
            fit_line_huber(fit_pts, &mut self.fit)
        } else {
            fit_line_huber(pts, &mut self.fit)
        };
        let mut v = [line[0] as f64, line[1] as f64];
        let mut p0 = [line[2] as f64, line[3] as f64];
        if dot(v, up) < 0.0 {
            v = [-v[0], -v[1]];
        }
        let proj = &mut self.proj;
        let project = |proj: &mut Vec<f64>, p0: [f64; 2], v: [f64; 2]| {
            proj.clear();
            let (mut lo, mut hi) = (f64::MAX, f64::MIN);
            for p in pts.iter() {
                let t = dot([p[0] as f64 - p0[0], p[1] as f64 - p0[1]], v);
                lo = lo.min(t);
                hi = hi.max(t);
                proj.push(t);
            }
            (lo, hi)
        };
        let (mut pmin, mut pmax) = project(proj, p0, v);
        let mut length = pmax - pmin;
        if length < 12.0 {
            return Err(Reject::TooShort);
        }
        // L'axe final vient du bout côté cible (fût et pointe) : l'empennage, gros et souvent vu de biais
        // ou mêlé à une autre fléchette, décale la droite de plusieurs mm.
        let cut = pmin + (0.4 * length).max(30.0);
        let near = &mut self.fit_pts;
        near.clear();
        near.extend(pts.iter().zip(proj.iter()).filter(|(_, &t)| t <= cut).map(|(p, _)| *p));
        if near.len() >= 30 {
            line = fit_line_huber(near, &mut self.fit);
            let v2 = [line[0] as f64, line[1] as f64];
            if dot(v2, v).abs() > 0.8 {
                v = if dot(v2, up) > 0.0 { v2 } else { [-v2[0], -v2[1]] };
                p0 = [line[2] as f64, line[3] as f64];
                (pmin, pmax) = project(proj, p0, v);
                length = pmax - pmin;
            }
        }
        // La pointe est le bout opposé à l'empennage (qui part vers le joueur, donc vers la caméra).
        let tip = [p0[0] + v[0] * pmin, p0[1] + v[1] * pmin];
        let tail = [p0[0] + v[0] * pmax, p0[1] + v[1] * pmax];
        let tip_mm = cal.to_board(tip);
        if !(norm(tip_mm) <= limit) {
            return Err(Reject::OffBoard);
        }
        let dir = board_dir(cal, tip, tail, tip_mm, length);
        let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0u32, 0u32);
        for i in (1..=n).filter(|&i| keep[i as usize]) {
            let s = comps.stat(i);
            x0 = x0.min(s.x);
            y0 = y0.min(s.y);
            x1 = x1.max(s.x + s.width);
            y1 = y1.max(s.y + s.height);
        }
        let (bw, bh) = ((x1 - x0) as usize, (y1 - y0) as usize);
        let mut mask = vec![0u8; bw * bh];
        for p in pts.iter() {
            mask[(p[1] as usize - y0 as usize) * bw + (p[0] as usize - x0 as usize)] = 255;
        }
        Ok(Dart { tip: tip_mm, dir, tip_img: tip, tail_img: tail, area: area as u32, length, bbox: (x0, y0, x1 - x0, y1 - y0), mask })
    }
}

/// Direction de la fléchette sur la cible : un petit pas depuis la pointe vers l'empennage, vu en mm.
fn board_dir(cal: &Calibration, tip: [f64; 2], tail: [f64; 2], tip_mm: [f64; 2], length: f64) -> Option<[f64; 2]> {
    let d = [tail[0] - tip[0], tail[1] - tip[1]];
    let k = (length / 2.0).min(25.0) / norm(d).max(1e-6);
    let q = cal.to_board([tip[0] + d[0] * k, tip[1] + d[1] * k]);
    let dir = [q[0] - tip_mm[0], q[1] - tip_mm[1]];
    let nd = norm(dir);
    (nd > 1e-6).then(|| [dir[0] / nd, dir[1] / nd])
}

/// Après retrait de l'ombre, le bout du fût près de la pointe (vu au même endroit par toutes les
/// caméras) a été retiré aussi : on reprend la pointe sur le masque complet, dans l'axe du fût.
/// L'ombre part dans une autre direction : la marche s'arrête à la vraie pointe.
fn extend_tip(mut r: Dart, full: &Gray, cal: &Calibration) -> Result<Dart, Reject> {
    let (tip, tail) = (r.tip_img, r.tail_img);
    let mut v = [tip[0] - tail[0], tip[1] - tail[1]];
    let nv = norm(v);
    if nv < 1e-6 {
        return Ok(r);
    }
    v = [v[0] / nv, v[1] / nv];
    let perp = [-v[1], v[0]];
    let (w, h) = (full.width as i64, full.height as i64);
    let (mut last, mut miss) = (tip, 0);
    for k in 1..=120 {
        let p = [tip[0] + v[0] * k as f64, tip[1] + v[1] * k as f64];
        let hit = [-2.0, -1.0, 0.0, 1.0, 2.0].iter().any(|off| {
            let x = (p[0] + perp[0] * off).round_ties_even() as i64;
            let y = (p[1] + perp[1] * off).round_ties_even() as i64;
            x >= 0 && x < w && y >= 0 && y < h && full.data[(y * w + x) as usize] != 0
        });
        if hit {
            last = p;
            miss = 0;
        } else {
            miss += 1;
            if miss > 3 {
                break;
            }
        }
    }
    let tip_mm = cal.to_board(last);
    if !(norm(tip_mm) <= BOARD_LIMIT) {
        return Err(Reject::OffBoard);
    }
    r.tip_img = last;
    r.tip = tip_mm;
    if let Some(d) = board_dir(cal, last, tail, tip_mm, r.length) {
        r.dir = Some(d);
    }
    Ok(r)
}
