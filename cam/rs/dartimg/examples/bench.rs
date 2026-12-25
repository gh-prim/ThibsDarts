//! Banc d'essai : temps de la chaîne de détection sur une image pleine et sur une zone.
//! `cargo run --release -p dartimg --example bench`

use dartimg::*;
use std::time::Instant;

fn time(label: &str, rounds: u32, mut f: impl FnMut()) {
    f();
    let mut best = f64::MAX;
    for _ in 0..5 {
        let t = Instant::now();
        for _ in 0..rounds {
            f();
        }
        best = best.min(t.elapsed().as_secs_f64() / rounds as f64);
    }
    println!("  {label:<40} {:>8.3} ms", best * 1e3);
}

fn scene(w: usize, h: usize) -> (Gray, Gray) {
    let mut s = 12345u32;
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        s
    };
    let mut a = Gray { width: w, height: h, data: vec![0; w * h] };
    for y in 0..h {
        for x in 0..w {
            let base = if ((x / 40) + (y / 30)) % 2 == 0 { 180 } else { 60 };
            a.data[y * w + x] = (base + (rnd() % 13) as i32 - 6) as u8;
        }
    }
    let mut b = a.clone();
    for v in b.data.iter_mut() {
        *v = (*v as i32 + (rnd() % 7) as i32 - 3).clamp(0, 255) as u8;
    }
    // Une fléchette : fût fin incliné et empennage.
    for t in 0..(h / 3) {
        for u in 0..4 {
            b.data[(h / 3 + t) * w + w / 2 + t / 3 + u] = 250;
        }
    }
    for y in 0..h / 12 {
        for x in 0..w / 30 {
            b.data[(2 * h / 3 + y) * w + w / 2 + h / 9 + x] = 250;
        }
    }
    (a, b)
}

fn main() {
    for (w, h) in [(1280usize, 720usize), (320, 320), (320, 180)] {
        println!("{w}x{h}");
        let (a, b) = scene(w, h);
        let (mut m, mut m2, mut tmp, mut rows) = (Gray::new(), Gray::new(), Gray::new(), Vec::new());
        let mut s = Scratch::new();
        let mut c = Components::new();
        time("flou 5x5", 50, || blur5(&a, &mut m, &mut rows));
        time("part de pixels changés", 200, || {
            std::hint::black_box(changed(&a, &b, 28));
        });
        time("masque de différence (diff_mask)", 50, || diff_mask(&a, &b, 28, &mut m, &mut s));
        time("fermeture 9x9", 50, || close(&m, 9, &mut m2, &mut tmp));
        time("taches", 200, || components(&m2, &mut c));
        time("chaîne complète de find_dart", 50, || {
            diff_mask(&a, &b, 28, &mut m, &mut s);
            close(&m, 9, &mut m2, &mut tmp);
            components(&m2, &mut c);
        });
        println!("  ({} taches)", c.len());
    }
}
