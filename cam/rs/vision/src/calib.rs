//! Calibration d'une caméra : homographie image -> cible (mm) et projection 3D -> image.

pub type M3 = [[f64; 3]; 3];

/// Inverse d'une matrice 3x3 (cofacteurs divisés par le déterminant, comme `cv::invert`).
pub fn inv3(m: &M3) -> Option<M3> {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    if det == 0.0 || !det.is_finite() {
        return None;
    }
    let d = 1.0 / det;
    Some([
        [
            (m[1][1] * m[2][2] - m[1][2] * m[2][1]) * d,
            (m[0][2] * m[2][1] - m[0][1] * m[2][2]) * d,
            (m[0][1] * m[1][2] - m[0][2] * m[1][1]) * d,
        ],
        [
            (m[1][2] * m[2][0] - m[1][0] * m[2][2]) * d,
            (m[0][0] * m[2][2] - m[0][2] * m[2][0]) * d,
            (m[0][2] * m[1][0] - m[0][0] * m[1][2]) * d,
        ],
        [
            (m[1][0] * m[2][1] - m[1][1] * m[2][0]) * d,
            (m[0][1] * m[2][0] - m[0][0] * m[2][1]) * d,
            (m[0][0] * m[1][1] - m[0][1] * m[1][0]) * d,
        ],
    ])
}

pub fn mul3(a: &M3, b: &M3) -> M3 {
    let mut o = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            o[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
        }
    }
    o
}

fn apply(m: &M3, p: [f64; 2]) -> [f64; 2] {
    let w = m[2][0] * p[0] + m[2][1] * p[1] + m[2][2];
    [(m[0][0] * p[0] + m[0][1] * p[1] + m[0][2]) / w, (m[1][0] * p[0] + m[1][1] * p[1] + m[1][2]) / w]
}

#[derive(Debug, Clone)]
pub struct Calibration {
    /// Image (px) -> cible (mm, centre au bull, x à droite, y en bas).
    pub h: M3,
    pub hinv: M3,
    /// Projection d'un point (x, y, z) de la cible vers l'image : K [R | t]. Absente si la pose
    /// de la caméra n'a pas pu être estimée.
    pub proj: Option<[[f64; 4]; 3]>,
    /// +1 si la caméra est du côté z > 0 de la cible, -1 sinon.
    pub side: f64,
}

impl Calibration {
    pub fn new(h: M3, proj: Option<[[f64; 4]; 3]>, side: f64) -> Option<Self> {
        Some(Self { h, hinv: inv3(&h)?, proj, side })
    }

    pub fn to_board(&self, p: [f64; 2]) -> [f64; 2] {
        apply(&self.h, p)
    }

    pub fn to_image(&self, xy: [f64; 2]) -> [f64; 2] {
        apply(&self.hinv, xy)
    }

    /// Direction, dans l'image, d'une fléchette plantée en `img_pt` (de la pointe vers l'empennage).
    pub fn normal_dir(&self, img_pt: [f64; 2]) -> [f64; 2] {
        let Some(p) = &self.proj else { return [0.0, -1.0] };
        let [x, y] = self.to_board(img_pt);
        let project = |z: f64| {
            let r: [f64; 3] = std::array::from_fn(|i| p[i][0] * x + p[i][1] * y + p[i][2] * z + p[i][3]);
            [r[0] / r[2], r[1] / r[2]]
        };
        let (a, b) = (project(0.0), project(40.0 * self.side));
        let d = [b[0] - a[0], b[1] - a[1]];
        let n = d[0].hypot(d[1]);
        if n > 1e-6 && n.is_finite() {
            [d[0] / n, d[1] / n]
        } else {
            [0.0, -1.0]
        }
    }
}
