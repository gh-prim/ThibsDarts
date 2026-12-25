//! dartimg : les quelques traitements d'image dont la détection a besoin, et rien d'autre.
//!
//! Chaque fonction donne exactement le résultat de son équivalent OpenCV utilisé par la version
//! Python (`cam/vision/detector.py`), pixel pour pixel : voir `tests/against_opencv.rs`.
//! Les boucles sont écrites sur des tranches entières, sans test de bord à l'intérieur, pour que
//! le compilateur les vectorise (NEON sur le Pi).
//!
//! Toutes les fonctions écrivent dans des tampons fournis par l'appelant : aucune allocation
//! une fois les tampons à la bonne taille.

mod components;
mod morph;

pub use components::{components, Components, Run, Stat};
pub use dartjpeg::Gray;
pub use morph::{close, dilate, erode, open};

fn reset(g: &mut Gray, width: usize, height: usize) {
    g.width = width;
    g.height = height;
    g.data.resize(width * height, 0);
}

/// Tampons de travail réutilisés d'un appel à l'autre.
#[derive(Default)]
pub struct Scratch {
    rows: Vec<u16>,
    a: Gray,
    b: Gray,
    c: Gray,
}

impl Scratch {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Flou gaussien 5x5 (noyau 1 4 6 4 1, bords en miroir) : `cv2.GaussianBlur(src, (5, 5), 0)`.
pub fn blur5(src: &Gray, dst: &mut Gray, rows: &mut Vec<u16>) {
    let (w, h) = (src.width, src.height);
    reset(dst, w, h);
    if w == 0 || h == 0 {
        return;
    }
    // Passe horizontale : sommes sur 16 bits (4080 au plus).
    rows.resize(w * h, 0);
    // Miroir sans répéter le bord (BORDER_REFLECT_101), valable aussi pour les images minuscules.
    let mirror = |i: isize, n: usize| -> usize {
        if n == 1 {
            return 0;
        }
        let m = 2 * (n as isize - 1);
        let i = i.rem_euclid(m);
        (if i >= n as isize { m - i } else { i }) as usize
    };
    for y in 0..h {
        let s = src.row(y);
        let d = &mut rows[y * w..(y + 1) * w];
        if w >= 5 {
            let n = w - 4;
            let (a, b, c, e, f) = (&s[..n], &s[1..n + 1], &s[2..n + 2], &s[3..n + 3], &s[4..n + 4]);
            for (i, o) in d[2..w - 2].iter_mut().enumerate() {
                *o = a[i] as u16 + f[i] as u16 + 4 * (b[i] as u16 + e[i] as u16) + 6 * c[i] as u16;
            }
        }
        let edge = |x: usize| -> u16 {
            let p = |k: isize| s[mirror(x as isize + k, w)] as u16;
            p(-2) + p(2) + 4 * (p(-1) + p(1)) + 6 * p(0)
        };
        for x in (0..w.min(2)).chain(w.saturating_sub(2).max(2)..w) {
            d[x] = edge(x);
        }
    }
    // Passe verticale, puis arrondi au plus proche : (somme + 128) / 256. Tout tient sur 16 bits.
    for y in 0..h {
        let r = |k: isize| {
            let yy = mirror(y as isize + k, h);
            &rows[yy * w..(yy + 1) * w]
        };
        let (a, b, c, e, f) = (r(-2), r(-1), r(0), r(1), r(2));
        let d = &mut dst.data[y * w..(y + 1) * w];
        for i in 0..w {
            let s = a[i] + f[i] + 4 * (b[i] + e[i]) + 6 * c[i] + 128;
            d[i] = (s >> 8) as u8;
        }
    }
}

/// 255 là où les deux images diffèrent de plus de `level`, 0 ailleurs :
/// `cv2.threshold(cv2.absdiff(a, b), level, 255, cv2.THRESH_BINARY)`.
pub fn diff_threshold(a: &Gray, b: &Gray, level: u8, dst: &mut Gray) {
    assert_eq!((a.width, a.height), (b.width, b.height), "images de tailles différentes");
    reset(dst, a.width, a.height);
    for ((d, &x), &y) in dst.data.iter_mut().zip(&a.data).zip(&b.data) {
        *d = if x.abs_diff(y) > level { 255 } else { 0 };
    }
}

/// Part des pixels qui diffèrent de plus de `level` (0.0 à 1.0) : `changed()` de la version Python.
pub fn changed(a: &Gray, b: &Gray, level: u8) -> f64 {
    assert_eq!((a.width, a.height), (b.width, b.height), "images de tailles différentes");
    if a.data.is_empty() {
        return 0.0;
    }
    // Compte par paquets pour rester sur 8 bits dans la boucle (vectorisable).
    let mut n = 0usize;
    for (ca, cb) in a.data.chunks(255).zip(b.data.chunks(255)) {
        let mut k = 0u8;
        for (&x, &y) in ca.iter().zip(cb) {
            k += (x.abs_diff(y) > level) as u8;
        }
        n += k as usize;
    }
    n as f64 / a.data.len() as f64
}

/// Nombre de pixels non nuls.
pub fn count_nonzero(m: &Gray) -> usize {
    m.data.chunks(255).map(|c| c.iter().map(|&v| (v != 0) as u8).sum::<u8>() as usize).sum()
}

/// Pixels changés entre deux images grises (255), nettoyés : `diff_mask()` de la version Python.
/// Flou 5x5 des deux images, différence, seuil, puis ouverture 3x3 qui retire les points isolés.
pub fn diff_mask(bg: &Gray, cur: &Gray, level: u8, dst: &mut Gray, s: &mut Scratch) {
    blur5(cur, &mut s.a, &mut s.rows);
    blur5(bg, &mut s.b, &mut s.rows);
    diff_threshold(&s.a, &s.b, level, &mut s.c);
    open(&s.c, 3, dst, &mut s.a);
}

/// Réduction par 4 dans chaque sens, moyenne de chaque pavé 4x4 :
/// `cv2.resize(src, (w / 4, h / 4), interpolation=cv2.INTER_AREA)`.
pub fn shrink4(src: &Gray, dst: &mut Gray) {
    let (w, h) = (src.width / 4, src.height / 4);
    reset(dst, w, h);
    for y in 0..h {
        let r: [&[u8]; 4] = std::array::from_fn(|k| src.row(4 * y + k));
        let d = &mut dst.data[y * w..(y + 1) * w];
        for (x, o) in d.iter_mut().enumerate() {
            let mut s = 0u16;
            for row in r {
                let p = &row[4 * x..4 * x + 4];
                s += p[0] as u16 + p[1] as u16 + p[2] as u16 + p[3] as u16;
            }
            // Arrondi au plus proche, le demi vers le pair (comme OpenCV).
            let (q, rem) = (s >> 4, s & 15);
            *o = (q + (rem > 8 || (rem == 8 && q & 1 == 1)) as u16) as u8;
        }
    }
}
