//! Mesure sur de vraies captures : la petite image tirée directement du JPEG (mode quart de dartjpeg)
//! donne-t-elle les mêmes mesures de changement que la réduction par 4 de l'image entière ?
//! `cargo run --release -p vision --example small_compare -- ../../captures/debug`

use dartimg::{blur5, changed, shrink4, Gray};

fn main() {
    let root = std::env::args().nth(1).expect("dossier des captures");
    let mut dirs: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    let (mut n, mut worst_px, mut sum_px, mut worst_change, mut flips) = (0, 0i32, 0f64, 0f64, 0);
    let (mut t_full, mut t_quarter) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
    for d in &dirs {
        for cam in ["bas", "haut-gauche", "haut-droite"] {
            let mut smalls = Vec::new();
            for kind in ["avant", "apres"] {
                let Ok(jpg) = std::fs::read(d.join(format!("{cam}-{kind}.jpg"))) else { continue };
                let Ok(f) = dartjpeg::Frame::parse(&jpg) else { continue };
                let (mut full, mut q) = (dartjpeg::Gray::new(), dartjpeg::Gray::new());
                let t = std::time::Instant::now();
                f.luma_full(&mut full).unwrap();
                t_full += t.elapsed();
                let t = std::time::Instant::now();
                f.luma_quarter(&mut q).unwrap();
                t_quarter += t.elapsed();
                let full = Gray { width: full.width, height: full.height, data: full.data };
                let q = Gray { width: q.width, height: q.height, data: q.data };
                let (mut s, mut a, mut b) = (Gray::new(), Gray::new(), Gray::new());
                shrink4(&full, &mut s);
                blur5(&s, &mut a, &mut Vec::new());
                blur5(&q, &mut b, &mut Vec::new());
                for (x, y) in a.data.iter().zip(&b.data) {
                    let e = (*x as i32 - *y as i32).abs();
                    worst_px = worst_px.max(e);
                    sum_px += e as f64;
                }
                n += a.data.len();
                smalls.push((a, b));
            }
            if smalls.len() == 2 {
                let (ca, cb) = (changed(&smalls[0].0, &smalls[1].0, 28), changed(&smalls[0].1, &smalls[1].1, 28));
                worst_change = worst_change.max((ca - cb).abs());
                // Seuils de la détection : 0.0006 (quelque chose a changé) et 0.05 (gros changement).
                if (ca > 0.0006) != (cb > 0.0006) || (ca > 0.05) != (cb > 0.05) {
                    flips += 1;
                    println!("{} {cam} : {ca:.5} contre {cb:.5}", d.file_name().unwrap().to_string_lossy());
                }
            }
        }
    }
    println!("écart moyen {:.3} niveau, pire {worst_px} ; pire écart de changement {worst_change:.5} ; {flips} décisions différentes", sum_px / n as f64);
    println!("décodage entier {:?}, quart {:?}", t_full, t_quarter);
}
