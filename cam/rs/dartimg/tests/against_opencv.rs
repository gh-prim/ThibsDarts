//! dartimg comparé à OpenCV, pixel pour pixel.
//! Il faut un Python avec `cv2` : `DARTIMG_PYTHON=/chemin/python cargo test`, sinon `python3`.
//! Sans OpenCV, les tests de comparaison sont sautés.

use dartimg::*;
use std::path::{Path, PathBuf};
use std::process::Command;

fn python() -> Option<String> {
    let py = std::env::var("DARTIMG_PYTHON").unwrap_or_else(|_| "python3".into());
    let ok = Command::new(&py).args(["-c", "import cv2"]).output().map(|o| o.status.success()).unwrap_or(false);
    if !ok {
        eprintln!("pas de Python avec cv2 (DARTIMG_PYTHON) : test sauté");
    }
    ok.then_some(py)
}

struct Rng(u32);
impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }
}

fn write_pgm(p: &Path, g: &Gray) {
    let mut d = format!("P5\n{} {}\n255\n", g.width, g.height).into_bytes();
    d.extend_from_slice(&g.data);
    std::fs::write(p, d).unwrap();
}

fn read_pgm(p: &Path) -> (usize, usize, Vec<u32>) {
    let d = std::fs::read(p).unwrap();
    let (mut fields, mut i) = (Vec::new(), 0);
    while fields.len() < 4 {
        while d[i].is_ascii_whitespace() {
            i += 1;
        }
        let s = i;
        while !d[i].is_ascii_whitespace() {
            i += 1;
        }
        fields.push(std::str::from_utf8(&d[s..i]).unwrap().to_string());
    }
    let (w, h): (usize, usize) = (fields[1].parse().unwrap(), fields[2].parse().unwrap());
    let body = &d[i + 1..];
    let wide = fields[3].parse::<u32>().unwrap() > 255;
    let px = if wide {
        body.chunks(2).take(w * h).map(|c| ((c[0] as u32) << 8) | c[1] as u32).collect()
    } else {
        body[..w * h].iter().map(|&v| v as u32).collect()
    };
    (w, h, px)
}

fn read_gray(p: &Path) -> Gray {
    let (w, h, px) = read_pgm(p);
    Gray { width: w, height: h, data: px.into_iter().map(|v| v as u8).collect() }
}

/// Scène : fond texturé, la même avec du bruit et des objets ajoutés, et un masque de taches variées.
fn scene(w: usize, h: usize, seed: u32) -> (Gray, Gray, Gray) {
    let mut r = Rng(seed.wrapping_mul(2654435761) | 1);
    let mut a = Gray { width: w, height: h, data: vec![0; w * h] };
    for y in 0..h {
        for x in 0..w {
            let base = if ((x / 13) + (y / 9)) % 2 == 0 { 190 } else { 50 };
            a.data[y * w + x] = (base + (x * 40 / w.max(1)) as i32 + (r.next() % 25) as i32 - 12).clamp(0, 255) as u8;
        }
    }
    let mut b = a.clone();
    for v in b.data.iter_mut() {
        *v = (*v as i32 + (r.next() % 9) as i32 - 4).clamp(0, 255) as u8;
    }
    let mut mask = Gray { width: w, height: h, data: vec![0; w * h] };
    // Traits fins inclinés (fûts), pavés (empennages), points isolés, taches au bord.
    for k in 0..(w * h / 4000).max(3) {
        let (x0, y0) = ((r.next() as usize) % w, (r.next() as usize) % h);
        let (len, thick) = (5 + (r.next() as usize) % 60, 1 + (r.next() as usize) % 4);
        let slope = (r.next() % 7) as isize - 3;
        for t in 0..len {
            for u in 0..thick {
                let (x, y) = (x0 as isize + t as isize, y0 as isize + (t as isize * slope) / 3 + u as isize);
                if x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < h {
                    mask.data[y as usize * w + x as usize] = 255;
                    b.data[y as usize * w + x as usize] = if k % 2 == 0 { 255 } else { 0 };
                }
            }
        }
    }
    for _ in 0..w * h / 300 {
        let i = (r.next() as usize) % (w * h);
        mask.data[i] = 255;
    }
    (a, b, mask)
}

fn same(got: &Gray, want_path: &Path, what: &str) {
    let want = read_gray(want_path);
    assert_eq!((got.width, got.height), (want.width, want.height), "{what} : taille");
    let bad = got.data.iter().zip(&want.data).filter(|(a, b)| a != b).count();
    assert_eq!(bad, 0, "{what} : {bad} pixels différents sur {}", got.data.len());
}

#[test]
fn comme_opencv() {
    let Some(py) = python() else { return };
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference.py");
    for (n, &(w, h)) in [(320usize, 180usize), (1280, 720), (203, 97), (16, 12), (5, 3), (2, 2), (1, 1)].iter().enumerate() {
        let dir: PathBuf = std::env::temp_dir().join(format!("dartimg-{}-{w}x{h}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b, mask) = scene(w, h, n as u32 + 1);
        write_pgm(&dir.join("a.pgm"), &a);
        write_pgm(&dir.join("b.pgm"), &b);
        write_pgm(&dir.join("mask.pgm"), &mask);
        let st = Command::new(&py).arg(&script).arg(&dir).status().unwrap();
        assert!(st.success(), "reference.py a échoué");
        let tag = |s: &str| format!("{s} {w}x{h}");
        let (mut out, mut tmp, mut rows) = (Gray::new(), Gray::new(), Vec::new());

        blur5(&a, &mut out, &mut rows);
        same(&out, &dir.join("blur.pgm"), &tag("flou"));
        diff_threshold(&a, &b, 28, &mut out);
        same(&out, &dir.join("thr.pgm"), &tag("seuil"));
        for k in [3, 7, 9] {
            erode(&mask, k, &mut out, &mut tmp);
            same(&out, &dir.join(format!("erode{k}.pgm")), &tag(&format!("érosion {k}")));
            dilate(&mask, k, &mut out, &mut tmp);
            same(&out, &dir.join(format!("dilate{k}.pgm")), &tag(&format!("dilatation {k}")));
            open(&mask, k, &mut out, &mut tmp);
            same(&out, &dir.join(format!("open{k}.pgm")), &tag(&format!("ouverture {k}")));
            close(&mask, k, &mut out, &mut tmp);
            same(&out, &dir.join(format!("close{k}.pgm")), &tag(&format!("fermeture {k}")));
        }
        diff_mask(&a, &b, 28, &mut out, &mut Scratch::new());
        same(&out, &dir.join("diffmask.pgm"), &tag("diff_mask"));
        if w % 4 == 0 && h % 4 == 0 {
            shrink4(&a, &mut out);
            same(&out, &dir.join("shrink4.pgm"), &tag("réduction par 4"));
        }

        // Taches : mêmes pixels, mêmes mesures.
        let json = std::fs::read_to_string(dir.join("out.json")).unwrap();
        let num = |s: &str| -> Vec<f64> {
            s.split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == 'e'))
                .filter(|t| !t.is_empty())
                .map(|t| t.parse().unwrap())
                .collect()
        };
        let field = |name: &str| -> &str {
            let s = &json[json.find(&format!("\"{name}\"")).unwrap()..];
            let s = &s[s.find(':').unwrap() + 1..];
            let end = s.find("], \"").or_else(|| s.find(", \"")).unwrap_or(s.len() - 1);
            &s[..end]
        };
        let changed_ref = num(field("changed"))[0];
        assert!((changed(&a, &b, 28) - changed_ref).abs() < 1e-12, "{}", tag("changed"));
        let stats = num(field("stats"));
        let order: Vec<usize> = num(field("order")).into_iter().map(|v| v as usize).collect();
        let mut c = Components::new();
        components(&mask, &mut c);
        assert_eq!(c.len(), stats.len() / 7, "{}", tag("nombre de taches"));
        assert_eq!(c.len(), order.len());
        for (i, s) in c.stats.iter().enumerate() {
            // OpenCV : x, y, largeur, hauteur, aire, cx, cy, dans son propre ordre.
            let o = &stats[(order[i] - 1) * 7..order[i] * 7];
            assert_eq!([s.x, s.y, s.width, s.height, s.area].map(|v| v as f64), o[..5], "{} tache {i}", tag("mesures"));
            assert!((s.cx - o[5]).abs() < 1e-9 && (s.cy - o[6]).abs() < 1e-9, "{} centre {i}", tag("mesures"));
        }
        let (lw, lh, labels) = read_pgm(&dir.join("labels.pgm"));
        assert_eq!((lw, lh), (w, h));
        let mut mine = vec![0u32; w * h];
        for l in 1..=c.len() as u32 {
            c.for_each_pixel(|k| k == l, |x, y| mine[y as usize * w + x as usize] = l);
        }
        assert!(mine == labels, "{}", tag("étiquettes"));
        assert_eq!(count_nonzero(&mask), c.stats.iter().map(|s| s.area as usize).sum::<usize>());
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[test]
fn images_vides() {
    let e = Gray::new();
    let (mut out, mut tmp) = (Gray::new(), Gray::new());
    blur5(&e, &mut out, &mut Vec::new());
    erode(&e, 3, &mut out, &mut tmp);
    close(&e, 9, &mut out, &mut tmp);
    let mut c = Components::new();
    components(&e, &mut c);
    assert!(c.is_empty());
    assert_eq!(changed(&e, &e, 28), 0.0);
}
