//! Érosion et dilatation par un carré plein, comme `cv2.erode` / `cv2.dilate` / `cv2.morphologyEx`
//! avec `np.ones((k, k))`. Ce qui est hors de l'image ne compte pas (bord par défaut d'OpenCV).

use crate::{reset, Gray};

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Min,
    Max,
}

/// dst[i] = min ou max de dst[i] et src[i], sur toute la tranche (vectorisable).
#[inline(always)]
fn fold(dst: &mut [u8], src: &[u8], op: Op) {
    match op {
        Op::Min => dst.iter_mut().zip(src).for_each(|(d, &s)| *d = (*d).min(s)),
        Op::Max => dst.iter_mut().zip(src).for_each(|(d, &s)| *d = (*d).max(s)),
    }
}

fn run(src: &Gray, k: usize, dst: &mut Gray, tmp: &mut Gray, op: Op) {
    assert!(k % 2 == 1, "taille de carré impaire attendue");
    let (w, h, r) = (src.width, src.height, k / 2);
    reset(dst, w, h);
    reset(tmp, w, h);
    if w == 0 || h == 0 {
        return;
    }
    // Horizontal : src -> tmp.
    for y in 0..h {
        let s = src.row(y);
        let d = &mut tmp.data[y * w..(y + 1) * w];
        d.copy_from_slice(s);
        for off in 1..=r.min(w - 1) {
            fold(&mut d[off..], &s[..w - off], op);
            fold(&mut d[..w - off], &s[off..], op);
        }
    }
    // Vertical : tmp -> dst.
    for y in 0..h {
        let d = &mut dst.data[y * w..(y + 1) * w];
        d.copy_from_slice(tmp.row(y));
        for yy in y.saturating_sub(r)..=(y + r).min(h - 1) {
            if yy != y {
                fold(d, tmp.row(yy), op);
            }
        }
    }
}

/// Érosion par un carré `k` x `k` : un pixel reste allumé si tout son voisinage l'est.
pub fn erode(src: &Gray, k: usize, dst: &mut Gray, tmp: &mut Gray) {
    run(src, k, dst, tmp, Op::Min)
}

/// Dilatation par un carré `k` x `k` : un pixel s'allume si un voisin l'est.
pub fn dilate(src: &Gray, k: usize, dst: &mut Gray, tmp: &mut Gray) {
    run(src, k, dst, tmp, Op::Max)
}

/// Ouverture (érosion puis dilatation) : retire les points isolés.
pub fn open(src: &Gray, k: usize, dst: &mut Gray, tmp: &mut Gray) {
    let mut mid = Gray::new();
    erode(src, k, &mut mid, tmp);
    dilate(&mid, k, dst, tmp);
}

/// Fermeture (dilatation puis érosion) : bouche les trous et recolle les morceaux proches.
pub fn close(src: &Gray, k: usize, dst: &mut Gray, tmp: &mut Gray) {
    let mut mid = Gray::new();
    dilate(src, k, &mut mid, tmp);
    erode(&mid, k, dst, tmp);
}
