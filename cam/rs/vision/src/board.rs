//! Géométrie de la cible : quel segment est touché en (x, y) mm. Reprend `dartlink.py`.
//! Centre de la cible à l'origine, x vers la droite, y vers le bas.

use crate::calibrate::Rings;

/// Ordre des secteurs en partant du haut, sens horaire (comme le hub).
pub const SECTORS: [u32; 20] = [20, 1, 18, 4, 13, 6, 10, 15, 2, 17, 3, 19, 7, 16, 8, 11, 14, 9, 12, 5];
pub const R_BULL: f64 = 6.35;
pub const R_OUTER_BULL: f64 = 15.9;
pub const R_DOUBLE_OUT: f64 = 170.0;

/// (numéro, multiplicateur) touché en (x, y). (0, 0) : hors de la cible.
/// `rings` : rayons mesurés des bandes de la cible.
pub fn dart_at(x: f64, y: f64, rings: &Rings) -> (u32, u32) {
    let r = x.hypot(y);
    if r <= R_BULL {
        return (25, 2);
    }
    if r <= R_OUTER_BULL {
        return (25, 1);
    }
    if !(r <= R_DOUBLE_OUT) {
        return (0, 0);
    }
    let a = x.atan2(-y).to_degrees().rem_euclid(360.0);
    let number = SECTORS[(((a + 9.0) / 18.0).floor() as usize) % 20];
    if rings.triple_in <= r && r <= rings.triple_out {
        (number, 3)
    } else if r >= rings.double_in {
        (number, 2)
    } else {
        (number, 1)
    }
}

/// Nom du segment : T20, D16, S5, SB, DB, MISS.
pub fn segment_name(number: u32, multiplier: u32) -> String {
    if number == 0 || multiplier == 0 {
        return "MISS".into();
    }
    if number == 25 {
        return if multiplier == 2 { "DB" } else { "SB" }.into();
    }
    format!("{}{number}", ["S", "D", "T"][(multiplier as usize - 1).min(2)])
}

/// T20, D16, S5, 5, SB/25, DB/BULL, MISS -> (numéro, multiplicateur).
pub fn parse_segment(text: &str) -> Option<(u32, u32)> {
    let t = text.trim().to_uppercase();
    match t.as_str() {
        "MISS" | "0" => return Some((0, 0)),
        "SB" | "25" => return Some((25, 1)),
        "DB" | "BULL" | "50" => return Some((25, 2)),
        _ => {}
    }
    let (mult, rest) = match t.chars().next()? {
        'S' => (1, &t[1..]),
        'D' => (2, &t[1..]),
        'T' => (3, &t[1..]),
        _ => (1, &t[..]),
    };
    let n: u32 = rest.parse().ok()?;
    (1..=20).contains(&n).then_some((n, mult))
}

/// Centre du segment visé, en mm.
pub fn target_point(number: u32, multiplier: u32) -> Option<[f64; 2]> {
    if number == 25 {
        return Some([0.0, 0.0]);
    }
    let r = match multiplier {
        3 => 103.0,
        2 => 166.0,
        _ => 135.0,
    };
    let a = (SECTORS.iter().position(|&s| s == number)? as f64 * 18.0).to_radians();
    Some([r * a.sin(), -r * a.cos()])
}
