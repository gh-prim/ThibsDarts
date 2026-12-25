//! Temps de la recherche de fléchette sur une image 1280x720 : `cargo run --release -p vision --example bench`.

use std::time::Instant;
use vision::plane::{on_plane, PlaneScratch};
use vision::{Calibration, Finder, Gray};

fn main() {
    let (w, h) = (1280usize, 720usize);
    let mut seed = 12345u32;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    let mut bg = Gray { width: w, height: h, data: vec![0; w * h] };
    for y in 0..h {
        for x in 0..w {
            let base = if ((x / 40) + (y / 40)) % 2 == 0 { 200 } else { 40 };
            bg.data[y * w + x] = (base + (rnd() % 9) as i32 - 4) as u8;
        }
    }
    // Fléchette : fût fin incliné, empennage épais au bout.
    let mut cur = bg.clone();
    for v in cur.data.iter_mut() {
        *v = (*v as i32 + (rnd() % 9) as i32 - 4).clamp(0, 255) as u8;
    }
    for t in 0..220 {
        let (x, y) = (640 + t / 3, 420 - t);
        let half = if t > 150 { 9 } else { 2 };
        for dx in -half..=half {
            cur.data[y as usize * w + (x + dx) as usize] = 128;
        }
    }
    // Caméra de face : 2 px par mm, centre de la cible au milieu de l'image.
    let hm = [[0.5, 0.0, -320.0], [0.0, 0.5, -180.0], [0.0, 0.0, 1.0]];
    let cal = Calibration::new(hm, None, 1.0).unwrap();
    let mut f = Finder::new();
    let n = 200;
    println!("{:?}", f.find(&bg, &cur, &cal, None));
    let t = Instant::now();
    for _ in 0..n {
        std::hint::black_box(f.find(&bg, &cur, &cal, None).ok());
    }
    println!("recherche de fléchette, une caméra 1280x720 : {:.3} ms", t.elapsed().as_secs_f64() * 1e3 / n as f64);
    let mask = f.diff(&bg, &cur).clone();
    let cams = [(&mask, &cal), (&mask, &cal), (&mask, &cal)];
    let (mut out, mut s) = (Vec::new(), PlaneScratch::default());
    let t = Instant::now();
    for _ in 0..n {
        on_plane(&cams, &mut out, &mut s);
    }
    println!("ombres à plat, 3 caméras : {:.3} ms", t.elapsed().as_secs_f64() * 1e3 / n as f64);
    let t = Instant::now();
    for _ in 0..n {
        std::hint::black_box(f.find(&bg, &cur, &cal, Some(&out[0])).ok());
    }
    println!("recherche avec retrait des ombres : {:.3} ms", t.elapsed().as_secs_f64() * 1e3 / n as f64);
}
