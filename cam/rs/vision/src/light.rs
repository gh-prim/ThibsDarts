//! Comparaisons d'images qui ignorent un changement de lumière d'ensemble.

use dartimg::{changed, Gray};

fn mean(g: &Gray) -> f64 {
    g.data.iter().map(|&v| v as u64).sum::<u64>() as f64 / g.data.len().max(1) as f64
}

fn std_dev(g: &Gray, m: f64) -> f64 {
    let s: f64 = g.data.iter().map(|&v| (v as f64 - m) * (v as f64 - m)).sum();
    (s / g.data.len().max(1) as f64).sqrt()
}

/// Comme `changed`, sans compter un changement de lumière d'ensemble (lampe allumée, soir qui tombe).
pub fn changed_light(a: &Gray, b: &Gray, level: u8, tmp: &mut Gray) -> f64 {
    let shift = (mean(a) - mean(b)) as f32;
    tmp.width = b.width;
    tmp.height = b.height;
    tmp.data.clear();
    tmp.data.extend(b.data.iter().map(|&v| (v as f32 + shift).clamp(0.0, 255.0) as u8));
    changed(a, tmp, level)
}

/// `img` recalée sur la luminosité de `reference` (gain et décalage d'ensemble) : exposition de la
/// caméra qui a bougé, ou éclairage du projecteur pas encore revenu. Une fléchette ou une main restent.
pub fn match_light(reference: &Gray, img: &Gray, out: &mut Gray) {
    let (mr, mi) = (mean(reference), mean(img));
    let si = std_dev(img, mi);
    let gain = if si > 1.0 { std_dev(reference, mr) / si } else { 1.0 };
    let (gain, mr, mi) = (gain.clamp(0.6, 1.6) as f32, mr as f32, mi as f32);
    out.width = img.width;
    out.height = img.height;
    out.data.clear();
    out.data.extend(img.data.iter().map(|&v| (gain * (v as f32 - mi) + mr).clamp(0.0, 255.0) as u8));
}
