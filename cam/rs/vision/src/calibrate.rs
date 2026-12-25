//! Calibration d'une caméra à partir des points cliqués sur la cible : `Calibration.__init__` du
//! détecteur Python.
//!
//! Le propriétaire clique des points connus de la cible (le centre, puis l'extérieur du double,
//! l'intérieur du double et les deux bords du triple à 4 repères). On en tire l'homographie
//! image -> cible (mm), l'épaisseur réelle des bandes, et une pose approximative de la caméra
//! (pour savoir de quel côté part l'empennage d'une fléchette).

use crate::calib::{inv3, Calibration, M3};
use crate::linalg::{eigen_sym, solve};

/// Rayon du bord extérieur du double, en mm : il fixe l'échelle.
pub const R_EDGE: f64 = 170.0;
/// Repères : les fils entre 20/1, 6/10, 3/19 et 11/14 (angle depuis le haut, sens horaire).
pub const CALIB_ANGLES: [f64; 4] = [9.0, 99.0, 189.0, 279.0];

/// Rayons des bords des bandes (mm). La cible de la maison peut différer de l'officielle : la calibration les mesure.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rings {
    pub double_in: f64,
    pub triple_out: f64,
    pub triple_in: f64,
}

impl Default for Rings {
    /// Rayons officiels.
    fn default() -> Self {
        Self { double_in: 162.0, triple_out: 107.0, triple_in: 99.0 }
    }
}

impl Rings {
    /// Les 6 cercles de la cible, du bull vers l'extérieur.
    pub fn radii(&self) -> [f64; 6] {
        [6.35, 15.9, self.triple_in, self.triple_out, self.double_in, R_EDGE]
    }
}

/// Bande d'un point à cliquer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Center,
    DoubleOut,
    DoubleIn,
    TripleOut,
    TripleIn,
}

/// Points à cliquer, dans l'ordre : le centre et l'extérieur du double aux 4 repères (la cible se
/// place), puis à chaque repère l'intérieur du double et les 2 bords du triple (l'épaisseur des bandes).
/// `full` : les 17 points ; sinon les 5 premiers (anciennes calibrations).
pub fn spec(full: bool) -> Vec<(Key, f64)> {
    let mut s = vec![(Key::Center, 0.0)];
    s.extend(CALIB_ANGLES.iter().map(|&a| (Key::DoubleOut, a)));
    if full {
        for &a in &CALIB_ANGLES {
            s.extend([(Key::DoubleIn, a), (Key::TripleOut, a), (Key::TripleIn, a)]);
        }
    }
    s
}

fn spec_point(key: Key, angle: f64, rings: &Rings) -> [f64; 2] {
    let r = match key {
        Key::Center => 0.0,
        Key::DoubleOut => R_EDGE,
        Key::DoubleIn => rings.double_in,
        Key::TripleOut => rings.triple_out,
        Key::TripleIn => rings.triple_in,
    };
    let a = angle.to_radians();
    [r * a.sin(), -r * a.cos()]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibError {
    /// Ni 5 ni 17 points.
    PointCount,
    /// Points alignés ou confondus : pas d'homographie.
    Inconsistent,
    /// Une bande mesurée à plus de 25 mm de sa place officielle.
    Ring(Key),
}

impl std::fmt::Display for CalibError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CalibError::PointCount => f.write_str("nombre de points"),
            CalibError::Inconsistent => f.write_str("points de calibration incohérents"),
            CalibError::Ring(k) => write!(f, "bande {k:?} mal placée"),
        }
    }
}

fn apply(h: &M3, p: [f64; 2]) -> [f64; 2] {
    let w = h[2][0] * p[0] + h[2][1] * p[1] + h[2][2];
    [(h[0][0] * p[0] + h[0][1] * p[1] + h[0][2]) / w, (h[1][0] * p[0] + h[1][1] * p[1] + h[1][2]) / w]
}

/// Homographie qui envoie `src` sur `dst` au mieux (moindres carrés sur l'écart en `dst`), comme
/// `cv2.findHomography(src, dst, 0)` : solution directe, puis affinage.
pub fn find_homography(src: &[[f64; 2]], dst: &[[f64; 2]]) -> Option<M3> {
    let n = src.len();
    if n < 4 || dst.len() != n {
        return None;
    }
    // Points ramenés autour de zéro, à l'échelle 1, pour un système bien conditionné.
    let norm = |p: &[[f64; 2]]| {
        let k = p.len() as f64;
        let c = [p.iter().map(|q| q[0]).sum::<f64>() / k, p.iter().map(|q| q[1]).sum::<f64>() / k];
        let sx = p.iter().map(|q| (q[0] - c[0]).abs()).sum::<f64>();
        let sy = p.iter().map(|q| (q[1] - c[1]).abs()).sum::<f64>();
        (c, [k / sx, k / sy])
    };
    let ((cs, ss), (cd, sd)) = (norm(src), norm(dst));
    if ![ss[0], ss[1], sd[0], sd[1]].iter().all(|v| v.is_finite()) {
        return None;
    }
    let mut ltl = [0.0f64; 81];
    for (s, d) in src.iter().zip(dst) {
        let (xs, ys) = ((s[0] - cs[0]) * ss[0], (s[1] - cs[1]) * ss[1]);
        let (x, y) = ((d[0] - cd[0]) * sd[0], (d[1] - cd[1]) * sd[1]);
        let lx = [xs, ys, 1.0, 0.0, 0.0, 0.0, -x * xs, -x * ys, -x];
        let ly = [0.0, 0.0, 0.0, xs, ys, 1.0, -y * xs, -y * ys, -y];
        for i in 0..9 {
            for j in 0..9 {
                ltl[i * 9 + j] += lx[i] * lx[j] + ly[i] * ly[j];
            }
        }
    }
    let (_, vecs) = eigen_sym(&ltl, 9);
    let h0 = &vecs[0];
    let hn: M3 = std::array::from_fn(|i| std::array::from_fn(|j| h0[i * 3 + j]));
    let inv_dst: M3 = [[1.0 / sd[0], 0.0, cd[0]], [0.0, 1.0 / sd[1], cd[1]], [0.0, 0.0, 1.0]];
    let norm_src: M3 = [[ss[0], 0.0, -cs[0] * ss[0]], [0.0, ss[1], -cs[1] * ss[1]], [0.0, 0.0, 1.0]];
    let h = crate::calib::mul3(&crate::calib::mul3(&inv_dst, &hn), &norm_src);
    if h[2][2].abs() < 1e-300 {
        return None;
    }
    let mut p: [f64; 8] = std::array::from_fn(|k| h[k / 3][k % 3] / h[2][2]);
    if !p.iter().all(|v| v.is_finite()) {
        return None;
    }
    // Affinage (Levenberg-Marquardt) de l'écart géométrique, h22 = 1.
    let cost = |p: &[f64; 8]| -> f64 {
        src.iter()
            .zip(dst)
            .map(|(s, d)| {
                let w = p[6] * s[0] + p[7] * s[1] + 1.0;
                let (ex, ey) = ((p[0] * s[0] + p[1] * s[1] + p[2]) / w - d[0], (p[3] * s[0] + p[4] * s[1] + p[5]) / w - d[1]);
                ex * ex + ey * ey
            })
            .sum()
    };
    if n > 4 {
        let (mut lambda, mut err) = (1e-3, cost(&p));
        for _ in 0..200 {
            let (mut jtj, mut jte) = ([0.0f64; 64], [0.0f64; 8]);
            for (s, d) in src.iter().zip(dst) {
                let w = 1.0 / (p[6] * s[0] + p[7] * s[1] + 1.0);
                let (x, y) = ((p[0] * s[0] + p[1] * s[1] + p[2]) * w, (p[3] * s[0] + p[4] * s[1] + p[5]) * w);
                let jx = [s[0] * w, s[1] * w, w, 0.0, 0.0, 0.0, -s[0] * w * x, -s[1] * w * x];
                let jy = [0.0, 0.0, 0.0, s[0] * w, s[1] * w, w, -s[0] * w * y, -s[1] * w * y];
                let (ex, ey) = (x - d[0], y - d[1]);
                for i in 0..8 {
                    for j in 0..8 {
                        jtj[i * 8 + j] += jx[i] * jx[j] + jy[i] * jy[j];
                    }
                    jte[i] += jx[i] * ex + jy[i] * ey;
                }
            }
            let mut moved = false;
            for _ in 0..30 {
                let mut a = jtj;
                for i in 0..8 {
                    a[i * 9] *= 1.0 + lambda;
                }
                let Some(step) = solve(&a, &jte, 8) else {
                    lambda *= 10.0;
                    continue;
                };
                let q: [f64; 8] = std::array::from_fn(|i| p[i] - step[i]);
                let e2 = cost(&q);
                if e2.is_finite() && e2 <= err {
                    let small = step.iter().zip(&p).all(|(s, v)| s.abs() <= 1e-14 * (v.abs() + 1e-14));
                    let flat = err - e2 <= 1e-28 * err;
                    p = q;
                    err = e2;
                    lambda = (lambda * 0.1).max(1e-12);
                    moved = !(small || flat);
                    break;
                }
                lambda *= 10.0;
            }
            if !moved {
                break;
            }
        }
    }
    Some([[p[0], p[1], p[2]], [p[3], p[4], p[5]], [p[6], p[7], 1.0]])
}

/// Homographie cible -> image normalisée par la méthode de Harker et O'Leary (celle d'IPPE).
fn homography_ho(obj: &[[f64; 2]], img: &[[f64; 2]]) -> Option<M3> {
    let n = obj.len();
    let iso = |p: &[[f64; 2]]| {
        let k = p.len() as f64;
        let m = [p.iter().map(|q| q[0]).sum::<f64>() / k, p.iter().map(|q| q[1]).sum::<f64>() / k];
        let kappa = p.iter().map(|q| (q[0] - m[0]).powi(2) + (q[1] - m[1]).powi(2)).sum::<f64>() / k;
        let beta = (2.0 / kappa).sqrt();
        let data: Vec<[f64; 2]> = p.iter().map(|q| [(q[0] - m[0]) * beta, (q[1] - m[1]) * beta]).collect();
        (data, m, beta)
    };
    let (a, ma, ba) = iso(obj);
    let (b, mb, bb) = iso(img);
    if !ba.is_finite() || !bb.is_finite() {
        return None;
    }
    let k = n as f64;
    let mut mc = [0.0f64; 4];
    for i in 0..n {
        mc[0] += -b[i][0] * a[i][0];
        mc[1] += -b[i][0] * a[i][1];
        mc[2] += -b[i][1] * a[i][0];
        mc[3] += -b[i][1] * a[i][1];
    }
    for v in mc.iter_mut() {
        *v /= k;
    }
    let mx: Vec<[f64; 3]> = (0..n).map(|i| [-b[i][0] * a[i][0] - mc[0], -b[i][0] * a[i][1] - mc[1], -b[i][0]]).collect();
    let my: Vec<[f64; 3]> = (0..n).map(|i| [-b[i][1] * a[i][0] - mc[2], -b[i][1] * a[i][1] - mc[3], -b[i][1]]).collect();
    let (mut s00, mut s01, mut s11) = (0.0, 0.0, 0.0);
    for q in &a {
        s00 += q[0] * q[0];
        s01 += q[0] * q[1];
        s11 += q[1] * q[1];
    }
    let dt = s00 * s11 - s01 * s01;
    let inv = [[s11 / dt, -s01 / dt], [-s01 / dt, s00 / dt]];
    // Pp = inv * A (2 x n), puis Bx = Pp * Mx, By = Pp * My (2 x 3).
    let (mut bx, mut by) = ([[0.0f64; 3]; 2], [[0.0f64; 3]; 2]);
    for i in 0..n {
        for r in 0..2 {
            let pp = inv[r][0] * a[i][0] + inv[r][1] * a[i][1];
            for j in 0..3 {
                bx[r][j] += pp * mx[i][j];
                by[r][j] += pp * my[i][j];
            }
        }
    }
    let mut ddt = [0.0f64; 9];
    for i in 0..n {
        let dx: [f64; 3] = std::array::from_fn(|j| mx[i][j] - (a[i][0] * bx[0][j] + a[i][1] * bx[1][j]));
        let dy: [f64; 3] = std::array::from_fn(|j| my[i][j] - (a[i][0] * by[0][j] + a[i][1] * by[1][j]));
        for r in 0..3 {
            for c in 0..3 {
                ddt[r * 3 + c] += dx[r] * dx[c] + dy[r] * dy[c];
            }
        }
    }
    let (_, vecs) = eigen_sym(&ddt, 3);
    let h789 = &vecs[0];
    let h12: [f64; 2] = std::array::from_fn(|r| -(bx[r][0] * h789[0] + bx[r][1] * h789[1] + bx[r][2] * h789[2]));
    let h45: [f64; 2] = std::array::from_fn(|r| -(by[r][0] * h789[0] + by[r][1] * h789[1] + by[r][2] * h789[2]));
    let h3 = -(mc[0] * h789[0] + mc[1] * h789[1]);
    let h6 = -(mc[2] * h789[0] + mc[3] * h789[1]);
    let h: M3 = [[h12[0], h12[1], h3], [h45[0], h45[1], h6], [h789[0], h789[1], h789[2]]];
    let tb: M3 = [[1.0 / bb, 0.0, mb[0]], [0.0, 1.0 / bb, mb[1]], [0.0, 0.0, 1.0]];
    let tai: M3 = [[ba, 0.0, -ba * ma[0]], [0.0, ba, -ba * ma[1]], [0.0, 0.0, 1.0]];
    let h = crate::calib::mul3(&crate::calib::mul3(&tb, &h), &tai);
    let s = 1.0 / h[2][2];
    s.is_finite().then(|| h.map(|r| r.map(|v| v * s)))
}

/// Pose de la caméra devant une cible plane (z = 0) : `cv2.solvePnP(..., flags=cv2.SOLVEPNP_IPPE)`.
/// `obj` : points de la cible (mm) ; `img` : les mêmes dans l'image normalisée ((px - centre) / focale).
/// Renvoie la rotation et la translation cible -> caméra.
pub fn pose_ippe(obj: &[[f64; 2]], img: &[[f64; 2]]) -> Option<(M3, [f64; 3])> {
    let n = obj.len();
    if n < 4 || img.len() != n {
        return None;
    }
    let k = n as f64;
    let mean = [obj.iter().map(|q| q[0]).sum::<f64>() / k, obj.iter().map(|q| q[1]).sum::<f64>() / k];
    let can: Vec<[f64; 2]> = obj.iter().map(|q| [q[0] - mean[0], q[1] - mean[1]]).collect();
    let h = homography_ho(&can, img)?;
    // Jacobienne de l'homographie à l'origine, et image de l'origine.
    let (j00, j01) = (h[0][0] - h[2][0] * h[0][2], h[0][1] - h[2][1] * h[0][2]);
    let (j10, j11) = (h[1][0] - h[2][0] * h[1][2], h[1][1] - h[2][1] * h[1][2]);
    let (p, q) = (h[0][2], h[1][2]);
    // Rotation qui amène le rayon (p, q, 1) sur l'axe optique, transposée.
    let nrm = (p * p + q * q + 1.0).sqrt();
    let (ax, ay, az) = (p / nrm, q / nrm, 1.0 / nrm);
    let d = 1.0 / (1.0 + az);
    let ra: M3 = [[1.0 - ax * ax * d, -ax * ay * d, -ax], [-ax * ay * d, 1.0 - ay * ay * d, -ay], [ax, ay, 1.0 - (ax * ax + ay * ay) * d]];
    let rv: M3 = std::array::from_fn(|i| std::array::from_fn(|j| ra[j][i]));
    let (b00, b01) = (rv[0][0] - p * rv[2][0], rv[0][1] - p * rv[2][1]);
    let (b10, b11) = (rv[1][0] - q * rv[2][0], rv[1][1] - q * rv[2][1]);
    let dtinv = 1.0 / (b00 * b11 - b01 * b10);
    let (i00, i01, i10, i11) = (dtinv * b11, -dtinv * b01, -dtinv * b10, dtinv * b00);
    let (a00, a01) = (i00 * j00 + i01 * j10, i00 * j01 + i01 * j11);
    let (a10, a11) = (i10 * j00 + i11 * j10, i10 * j01 + i11 * j11);
    let (ata00, ata01, ata11) = (a00 * a00 + a01 * a01, a00 * a10 + a01 * a11, a10 * a10 + a11 * a11);
    let gamma2 = 0.5 * (ata00 + ata11 + ((ata00 - ata11) * (ata00 - ata11) + 4.0 * ata01 * ata01).sqrt());
    if !(gamma2 > 0.0) {
        return None;
    }
    let gamma = gamma2.sqrt();
    let (r00, r01, r10, r11) = (a00 / gamma, a01 / gamma, a10 / gamma, a11 / gamma);
    let b0 = (1.0 - r00 * r00 - r10 * r10).max(0.0).sqrt();
    let mut b1 = (1.0 - r01 * r01 - r11 * r11).max(0.0).sqrt();
    if -r00 * r01 - r10 * r11 < 0.0 {
        b1 = -b1;
    }
    let build = |b0: f64, b1: f64| -> M3 {
        let c1 = [r00, r10, b0];
        let c2 = [r01, r11, b1];
        let c3 = [b1 * r10 - b0 * r11, b0 * r01 - b1 * r00, r00 * r11 - r01 * r10];
        std::array::from_fn(|i| {
            [
                c1[0] * rv[i][0] + c1[1] * rv[i][1] + c1[2] * rv[i][2],
                c2[0] * rv[i][0] + c2[1] * rv[i][1] + c2[2] * rv[i][2],
                c3[0] * rv[i][0] + c3[1] * rv[i][1] + c3[2] * rv[i][2],
            ]
        })
    };
    // Pour chaque rotation possible, la translation au mieux, puis l'écart de reprojection.
    let mut best: Option<(f64, M3, [f64; 3])> = None;
    for r in [build(b0, b1), build(-b0, -b1)] {
        let (mut ata, mut atb) = ([0.0f64; 9], [0.0f64; 3]);
        ata[0] = k;
        ata[4] = k;
        for (o, im) in can.iter().zip(img) {
            let rx = r[0][0] * o[0] + r[0][1] * o[1];
            let ry = r[1][0] * o[0] + r[1][1] * o[1];
            let rz = r[2][0] * o[0] + r[2][1] * o[1];
            let (a2, b2) = (-im[0], -im[1]);
            ata[2] += a2;
            ata[5] += b2;
            ata[6] += a2;
            ata[7] += b2;
            ata[8] += a2 * a2 + b2 * b2;
            let (bx, by) = (-a2 * rz - rx, -b2 * rz - ry);
            atb[0] += bx;
            atb[1] += by;
            atb[2] += a2 * bx + b2 * by;
        }
        let Some(t) = solve(&ata, &atb, 3) else { continue };
        let mut err = 0.0;
        for (o, im) in can.iter().zip(img) {
            let x = r[0][0] * o[0] + r[0][1] * o[1] + t[0];
            let y = r[1][0] * o[0] + r[1][1] * o[1] + t[1];
            let z = r[2][0] * o[0] + r[2][1] * o[1] + t[2];
            err += (x / z - im[0]).powi(2) + (y / z - im[1]).powi(2);
        }
        if err.is_finite() && best.as_ref().is_none_or(|b| err < b.0) {
            best = Some((err, r, [t[0], t[1], t[2]]));
        }
    }
    let (_, r, t) = best?;
    // Retour aux points d'origine (non centrés).
    let t = std::array::from_fn(|i| t[i] - (r[i][0] * mean[0] + r[i][1] * mean[1]));
    Some((r, t))
}

/// Résultat complet d'une calibration.
#[derive(Debug, Clone)]
pub struct Calibrated {
    pub cal: Calibration,
    /// Points cliqués (px).
    pub points: Vec<[f64; 2]>,
    /// Taille de l'image de calibration.
    pub size: (u32, u32),
    pub rings: Rings,
    /// Position attendue de chaque point sur la cible (mm).
    pub board: Vec<[f64; 2]>,
    /// Les 17 points ont été cliqués : les bandes sont mesurées.
    pub full: bool,
}

impl Calibrated {
    pub fn new(points: &[[f64; 2]], size: (u32, u32)) -> Result<Self, CalibError> {
        let full = match points.len() {
            17 => true,
            5 => false,
            _ => return Err(CalibError::PointCount),
        };
        let spec = spec(full);
        // Comme la version Python : les points passent en simple précision pour l'homographie et la pose.
        let f32r = |p: [f64; 2]| [p[0] as f32 as f64, p[1] as f32 as f64];
        let img: Vec<[f64; 2]> = points.iter().map(|&p| f32r(p)).collect();
        // Homographie et rayons des bandes ajustés ensemble. D'abord le centre et l'extérieur du double
        // (rayon connu) ; on mesure chaque bande (moyenne des repères), puis on refait l'homographie
        // avec tous les points et ces rayons, quelques fois.
        let mut rings = Rings::default();
        let (mut h, mut board) = ([[0.0; 3]; 3], Vec::new());
        for i in 0..6 {
            board = spec.iter().map(|&(k, a)| f32r(spec_point(k, a, &rings))).collect();
            let used: Vec<usize> = (0..spec.len()).filter(|&j| i > 0 || matches!(spec[j].0, Key::Center | Key::DoubleOut)).collect();
            let (s, d): (Vec<[f64; 2]>, Vec<[f64; 2]>) = used.iter().map(|&j| (img[j], board[j])).unzip();
            h = find_homography(&s, &d).ok_or(CalibError::Inconsistent)?;
            // Moyenne pondérée : un repère loin de la caméra (beaucoup de mm par pixel) compte moins.
            let mut acc = [(0.0f64, 0.0f64); 5];
            for (&(key, _), p) in spec.iter().zip(points) {
                let (a, b) = (apply(&h, *p), apply(&h, [p[0], p[1] + 1.0]));
                let mm_per_px = (b[0] - a[0]).hypot(b[1] - a[1]) + 1e-6;
                let w = 1.0 / (mm_per_px * mm_per_px);
                let e = &mut acc[key as usize];
                e.0 += a[0].hypot(a[1]) * w;
                e.1 += w;
            }
            let mean = |k: Key| (acc[k as usize].1 > 0.0).then(|| acc[k as usize].0 / acc[k as usize].1);
            let scale = R_EDGE / mean(Key::DoubleOut).ok_or(CalibError::Inconsistent)?;
            if let Some(m) = mean(Key::DoubleIn) {
                rings.double_in = m * scale;
            }
            if let Some(m) = mean(Key::TripleOut) {
                rings.triple_out = m * scale;
            }
            if let Some(m) = mean(Key::TripleIn) {
                rings.triple_in = m * scale;
            }
        }
        let std = Rings::default();
        for (k, got, want) in [
            (Key::DoubleIn, rings.double_in, std.double_in),
            (Key::TripleOut, rings.triple_out, std.triple_out),
            (Key::TripleIn, rings.triple_in, std.triple_in),
        ] {
            if !((got - want).abs() <= 25.0) {
                return Err(CalibError::Ring(k));
            }
        }
        inv3(&h).ok_or(CalibError::Inconsistent)?;
        // Pose approximative : objectif de 100 degrés en diagonale, centre optique au milieu de l'image.
        let (w, hgt) = (size.0 as f64, size.1 as f64);
        let f = w.hypot(hgt) / 2.0 / 50f64.to_radians().tan();
        let norm: Vec<[f64; 2]> = img.iter().map(|p| [(p[0] - w / 2.0) / f, (p[1] - hgt / 2.0) / f]).collect();
        let (proj, side) = match pose_ippe(&board, &norm) {
            Some((r, t)) => {
                // K [R | t], et de quel côté de la cible est la caméra (z de -R^T t).
                let k: M3 = [[f, 0.0, w / 2.0], [0.0, f, hgt / 2.0], [0.0, 0.0, 1.0]];
                let rt: [[f64; 4]; 3] = std::array::from_fn(|i| [r[i][0], r[i][1], r[i][2], t[i]]);
                let p: [[f64; 4]; 3] = std::array::from_fn(|i| std::array::from_fn(|j| k[i][0] * rt[0][j] + k[i][1] * rt[1][j] + k[i][2] * rt[2][j]));
                let cam_z = -(r[0][2] * t[0] + r[1][2] * t[1] + r[2][2] * t[2]);
                (Some(p), if cam_z > 0.0 { 1.0 } else { -1.0 })
            }
            None => (None, -1.0),
        };
        let cal = Calibration::new(h, proj, side).ok_or(CalibError::Inconsistent)?;
        Ok(Self { cal, points: points.to_vec(), size, rings, board, full })
    }

    /// Écart moyen (px) entre les points cliqués et la cible reprojetée.
    pub fn error(&self) -> f64 {
        let s: f64 = self.points.iter().zip(&self.board).map(|(p, b)| {
            let q = self.cal.to_image(*b);
            (q[0] - p[0]).hypot(q[1] - p[1])
        }).sum();
        s / self.points.len() as f64
    }
}
