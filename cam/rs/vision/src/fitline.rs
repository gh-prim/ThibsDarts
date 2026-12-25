//! Droite robuste par un nuage de points : `cv2.fitLine(pts, cv2.DIST_HUBER, 0, 0.01, 0.01)`.
//!
//! Même méthode qu'OpenCV, au tirage aléatoire près : 20 départs sur 10 points pris au hasard,
//! chacun affiné par moindres carrés repondérés (les points loin de la droite pèsent moins).
//! Le générateur est celui d'OpenCV avec la même graine : mêmes tirages, même droite.

/// Générateur d'OpenCV (`cv::RNG`).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 = (self.0 as u32 as u64).wrapping_mul(4164903690).wrapping_add(self.0 >> 32);
        self.0 as u32
    }
}

/// Tampons réutilisés d'un appel à l'autre.
#[derive(Default)]
pub struct FitScratch {
    w: Vec<f32>,
    r: Vec<f32>,
}

/// Moindres carrés pondérés : direction (vx, vy) puis point (x0, y0).
fn weighted(pts: &[[f32; 2]], weights: Option<&[f32]>) -> [f32; 4] {
    let (mut x, mut y, mut x2, mut y2, mut xy, mut w) = (0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
    match weights {
        None => {
            for p in pts {
                x += p[0] as f64;
                y += p[1] as f64;
                x2 += (p[0] * p[0]) as f64;
                y2 += (p[1] * p[1]) as f64;
                xy += (p[0] * p[1]) as f64;
            }
            w = pts.len() as f32 as f64;
        }
        Some(ws) => {
            for (p, &k) in pts.iter().zip(ws) {
                x += (k * p[0]) as f64;
                y += (k * p[1]) as f64;
                x2 += (k * p[0] * p[0]) as f64;
                y2 += (k * p[1] * p[1]) as f64;
                xy += (k * p[0] * p[1]) as f64;
                w += k as f64;
            }
        }
    }
    x /= w;
    y /= w;
    x2 /= w;
    y2 /= w;
    xy /= w;
    let (dx2, dy2, dxy) = (x2 - x * x, y2 - y * y, xy - x * y);
    let t = ((2.0 * dxy).atan2(dx2 - dy2) as f32) / 2.0;
    [(t as f64).cos() as f32, (t as f64).sin() as f32, x as f32, y as f32]
}

/// Distance de chaque point à la droite ; renvoie leur somme.
fn distances(pts: &[[f32; 2]], line: &[f32; 4], dist: &mut [f32]) -> f64 {
    let (px, py, nx, ny) = (line[2], line[3], line[1], -line[0]);
    let mut sum = 0f64;
    for (p, d) in pts.iter().zip(dist.iter_mut()) {
        *d = (nx * (p[0] - px) + ny * (p[1] - py)).abs();
        sum += *d as f64;
    }
    sum
}

/// Droite (vx, vy, x0, y0) par les points `pts`. Il en faut au moins un.
pub fn fit_line_huber(pts: &[[f32; 2]], s: &mut FitScratch) -> [f32; 4] {
    const C: f32 = 1.345;
    const RDELTA: f32 = 0.01;
    const ADELTA: f64 = 0.01f32 as f64;
    let count = pts.len();
    let mut line = [0f32; 4];
    if count == 0 {
        return line;
    }
    let eps = count as f64 * f32::EPSILON as f64;
    let (mut min_err, mut err) = (f64::MAX, 0f64);
    let mut rng = Rng(u64::MAX);
    s.w.resize(count, 0.0);
    s.r.resize(count, 0.0);
    let (w, r) = (&mut s.w[..count], &mut s.r[..count]);
    let mut prev = [0f32; 4];
    'starts: for _ in 0..20 {
        w.fill(0.0);
        let mut i = 0;
        while i < count.min(10) {
            let j = (rng.next() % count as u32) as usize;
            if w[j] < f32::EPSILON {
                w[j] = 1.0;
                i += 1;
            }
        }
        let mut cur = weighted(pts, Some(w));
        for step in 0..30 {
            if step > 0 {
                let t = ((cur[0] * prev[0] + cur[1] * prev[1]) as f64).clamp(-1.0, 1.0);
                if t.acos().abs() < ADELTA {
                    let d = (cur[2] - prev[2]).abs().max((cur[3] - prev[3]).abs());
                    if d < RDELTA {
                        break;
                    }
                }
            }
            err = distances(pts, &cur, r);
            if err < min_err {
                min_err = err;
                line = cur;
                if err < eps {
                    break;
                }
            }
            for (wi, &d) in w.iter_mut().zip(r.iter()) {
                *wi = if d < C { 1.0 } else { C / d };
            }
            let sum: f64 = w.iter().map(|&v| v as f64).sum();
            if sum.abs() > f32::EPSILON as f64 {
                let k = 1.0 / sum;
                for wi in w.iter_mut() {
                    *wi = (*wi as f64 * k) as f32;
                }
            } else {
                w.fill(1.0);
            }
            prev = cur;
            cur = weighted(pts, Some(w));
        }
        if err < min_err {
            min_err = err;
            line = cur;
            if err < eps {
                break 'starts;
            }
        }
    }
    line
}
