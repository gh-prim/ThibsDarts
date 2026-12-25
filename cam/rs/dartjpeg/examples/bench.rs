//! Banc d'essai : temps par image de chaque mode sur un ou plusieurs JPEG.
//! `cargo run --release --example bench -- image.jpg [image2.jpg ...]`

use dartjpeg::{Frame, Gray, Rect};
use std::time::Instant;

fn time(label: &str, rounds: u32, mut f: impl FnMut()) {
    // Tour de chauffe, puis le meilleur de 5 séries (le moins perturbé par le reste de la machine).
    f();
    let mut best = f64::MAX;
    for _ in 0..5 {
        let t = Instant::now();
        for _ in 0..rounds {
            f();
        }
        best = best.min(t.elapsed().as_secs_f64() / rounds as f64);
    }
    println!("  {label:<34} {:>8.3} ms   ({:>6.0} images/s sur un cœur)", best * 1e3, 1.0 / best);
}

fn main() {
    let paths: Vec<String> = std::env::args().skip(1).collect();
    if paths.is_empty() {
        eprintln!("usage : bench image.jpg [...]");
        std::process::exit(2);
    }
    for p in paths {
        let data = std::fs::read(&p).expect("lecture du fichier");
        let f = Frame::parse(&data).expect("JPEG illisible");
        let (h, v) = f.luma_sampling();
        println!(
            "{p} : {}x{}, {} octets, luminance {h}x{v}, intervalle de reprise {}",
            f.width(),
            f.height(),
            data.len(),
            f.restart_interval()
        );
        let mut g = Gray::new();
        time("en-tête seul", 2000, || {
            std::hint::black_box(Frame::parse(std::hint::black_box(&data)).unwrap());
        });
        time("veille (1/8)", 200, || {
            Frame::parse(&data).unwrap().luma_dc(&mut g).unwrap();
        });
        time("quart (1/4)", 200, || {
            Frame::parse(&data).unwrap().luma_quarter(&mut g).unwrap();
        });
        let (w, hh) = (f.width(), f.height());
        let roi = Rect { x: w / 2 - w / 10, y: hh / 2 - hh / 10, width: w / 5, height: hh / 5 };
        time("zone (1/5 x 1/5 au centre)", 200, || {
            Frame::parse(&data).unwrap().luma_roi(roi, &mut g).unwrap();
        });
        time("pleine résolution", 100, || {
            Frame::parse(&data).unwrap().luma_full(&mut g).unwrap();
        });
    }
}
