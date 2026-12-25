//! Ce qui a changé À PLAT sur la cible : `on_plane()` du détecteur Python.
//!
//! L'ombre d'une fléchette (vidéoprojecteur) est collée à la cible : toutes les caméras la voient
//! au même endroit en mm. La fléchette, elle, dépasse de la cible : chaque caméra la voit partir
//! dans une direction différente, et seule sa pointe coïncide.

use crate::calib::{inv3, mul3, Calibration, M3};
use dartimg::{dilate, Gray};

/// Demi-côté de la grille « vue de face » : 1 px = 1 mm, centre au milieu.
pub const PLANE_R: usize = 240;
/// Tolérance de calibration entre caméras (mm).
pub const SHADOW_GROW_MM: usize = 7;

/// `cv2.warpPerspective(src, m, (w, h), flags=cv2.INTER_NEAREST)` : `m` envoie la source vers la
/// destination ; chaque pixel de destination prend le pixel source le plus proche, 0 hors image.
pub fn warp_nearest(src: &Gray, m: &M3, w: usize, h: usize, dst: &mut Gray) {
    dst.width = w;
    dst.height = h;
    dst.data.clear();
    dst.data.resize(w * h, 0);
    let Some(i) = inv3(m) else { return };
    // Mêmes calculs qu'OpenCV, par pavés : le point de départ de chaque pavé est recalculé.
    let bh0 = 16.min(h.max(1));
    let bw = (1024 / bh0).min(w.max(1));
    let (sw, sh) = (src.width as i64, src.height as i64);
    for y in 0..h {
        let row = &mut dst.data[y * w..(y + 1) * w];
        for (xb, chunk) in row.chunks_mut(bw).enumerate() {
            let x = (xb * bw) as f64;
            let x0 = i[0][0] * x + i[0][1] * y as f64 + i[0][2];
            let y0 = i[1][0] * x + i[1][1] * y as f64 + i[1][2];
            let w0 = i[2][0] * x + i[2][1] * y as f64 + i[2][2];
            for (x1, d) in chunk.iter_mut().enumerate() {
                let x1 = x1 as f64;
                let wv = w0 + i[2][0] * x1;
                let wv = if wv != 0.0 { 1.0 / wv } else { 0.0 };
                let fx = ((x0 + i[0][0] * x1) * wv).clamp(i32::MIN as f64, i32::MAX as f64);
                let fy = ((y0 + i[1][0] * x1) * wv).clamp(i32::MIN as f64, i32::MAX as f64);
                let (sx, sy) = (fx.round_ties_even() as i64, fy.round_ties_even() as i64);
                if sx >= 0 && sx < sw && sy >= 0 && sy < sh {
                    *d = src.data[(sy * sw + sx) as usize];
                }
            }
        }
    }
}

/// Tampons de `on_plane`.
#[derive(Default)]
pub struct PlaneScratch {
    warped: Vec<Gray>,
    raw: Gray,
    tmp: Gray,
    common: Gray,
    grown: Gray,
}

/// Pour chaque caméra (masque de pixels changés + calibration), le masque image de ce que deux
/// caméras au moins voient au même endroit de la cible. Vide s'il y a moins de 2 caméras.
/// Les masques de sortie sont dans le même ordre que `cams`.
pub fn on_plane(cams: &[(&Gray, &Calibration)], out: &mut Vec<Gray>, s: &mut PlaneScratch) {
    if cams.len() < 2 {
        out.clear();
        return;
    }
    let size = 2 * PLANE_R;
    let t: M3 = [[1.0, 0.0, PLANE_R as f64], [0.0, 1.0, PLANE_R as f64], [0.0, 0.0, 1.0]];
    s.warped.resize_with(cams.len(), Gray::default);
    for ((mask, cal), w) in cams.iter().zip(s.warped.iter_mut()) {
        warp_nearest(mask, &mul3(&t, &cal.h), size, size, &mut s.raw);
        dilate(&s.raw, SHADOW_GROW_MM, w, &mut s.tmp);
    }
    s.common.width = size;
    s.common.height = size;
    s.common.data.clear();
    s.common.data.resize(size * size, 0);
    for (i, c) in s.common.data.iter_mut().enumerate() {
        let seen = s.warped.iter().filter(|w| w.data[i] != 0).count();
        *c = if seen >= 2 { 255 } else { 0 };
    }
    dilate(&s.common, SHADOW_GROW_MM, &mut s.grown, &mut s.tmp);
    out.resize_with(cams.len(), Gray::default);
    for ((mask, cal), o) in cams.iter().zip(out.iter_mut()) {
        // Retour vers l'image : l'inverse de (grille <- image).
        match inv3(&mul3(&t, &cal.h)) {
            Some(back) => warp_nearest(&s.grown, &back, mask.width, mask.height, o),
            None => {
                o.width = mask.width;
                o.height = mask.height;
                o.data.clear();
                o.data.resize(mask.width * mask.height, 0);
            }
        }
    }
}
