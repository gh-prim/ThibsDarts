//! dartjpeg comparé à libjpeg-turbo (`cjpeg` / `djpeg`), pixel par pixel.
//! Les tests sont sautés si ces outils ne sont pas installés (`brew install jpeg-turbo`,
//! `apt install libjpeg-turbo-progs`).

use dartjpeg::{Frame, Gray, Rect};
use std::path::{Path, PathBuf};
use std::process::Command;

fn have_tools() -> bool {
    let ok = |t: &str| Command::new(t).arg("-version").output().is_ok();
    let have = ok("cjpeg") && ok("djpeg");
    if !have {
        eprintln!("cjpeg / djpeg absents : test sauté");
    }
    have
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dartjpeg-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d.join(name)
}

/// Image de synthèse qui ressemble à une cible : anneaux, secteurs, dégradé, grain, traits fins.
fn scene(w: usize, h: usize, seed: u32) -> Vec<u8> {
    let mut s = seed.wrapping_mul(2654435761).wrapping_add(1);
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        s
    };
    let (cx, cy) = (w as f32 * 0.52, h as f32 * 0.47);
    let mut px = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let (dx, dy) = (x as f32 - cx, y as f32 - cy);
            let r = (dx * dx + dy * dy).sqrt();
            let a = dy.atan2(dx);
            let ring = ((r / 23.0) as i32) % 2 == 0;
            let sector = (((a + 3.2) * 20.0 / 6.3) as i32) % 2 == 0;
            let base = if ring ^ sector { 200.0 } else { 40.0 };
            let grad = x as f32 / w as f32 * 50.0;
            let wire = if (x + 2 * y) % 97 == 0 { 120.0 } else { 0.0 };
            let noise = (rnd() % 17) as f32 - 8.0;
            let v = base + grad - wire + noise;
            px.push(v.clamp(0.0, 255.0) as u8);
            px.push((v * 0.8 + (y as f32 / h as f32) * 60.0).clamp(0.0, 255.0) as u8);
            px.push((255.0 - v * 0.7).clamp(0.0, 255.0) as u8);
        }
    }
    px
}

fn encode(w: usize, h: usize, seed: u32, args: &[&str], tag: &str) -> Vec<u8> {
    let ppm = tmp(&format!("{tag}.ppm"));
    let mut data = format!("P6\n{w} {h}\n255\n").into_bytes();
    data.extend(scene(w, h, seed));
    std::fs::write(&ppm, data).unwrap();
    let jpg = tmp(&format!("{tag}.jpg"));
    let st = Command::new("cjpeg").args(args).arg("-outfile").arg(&jpg).arg(&ppm).status().unwrap();
    assert!(st.success(), "cjpeg {args:?}");
    std::fs::read(&jpg).unwrap()
}

/// Référence : djpeg en gris, DCT entière, à l'échelle demandée.
fn reference(jpg: &[u8], scale: &str, tag: &str) -> Gray {
    let src = tmp(&format!("{tag}-ref.jpg"));
    std::fs::write(&src, jpg).unwrap();
    let out = tmp(&format!("{tag}-{}.pgm", scale.replace('/', "_")));
    let st = Command::new("djpeg")
        .args(["-grayscale", "-dct", "int", "-scale", scale, "-pnm", "-outfile"])
        .arg(&out)
        .arg(&src)
        .status()
        .unwrap();
    assert!(st.success());
    read_pgm(&out)
}

fn read_pgm(p: &Path) -> Gray {
    let d = std::fs::read(p).unwrap();
    let mut fields = Vec::new();
    let mut i = 0;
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
    assert_eq!(fields[0], "P5");
    let (w, h): (usize, usize) = (fields[1].parse().unwrap(), fields[2].parse().unwrap());
    Gray { width: w, height: h, data: d[i + 1..i + 1 + w * h].to_vec() }
}

fn assert_same(got: &Gray, want: &Gray, what: &str) {
    assert_eq!((got.width, got.height), (want.width, want.height), "{what} : taille");
    let bad = got.data.iter().zip(&want.data).filter(|(a, b)| a != b).count();
    let worst = got.data.iter().zip(&want.data).map(|(a, b)| (*a as i32 - *b as i32).abs()).max().unwrap_or(0);
    assert_eq!(bad, 0, "{what} : {bad} pixels différents, écart max {worst}");
}

/// Toutes les variantes de flux qu'une caméra peut envoyer.
fn variants() -> Vec<(&'static str, Vec<&'static str>)> {
    vec![
        ("422", vec!["-quality", "85", "-sample", "2x1"]),
        ("420", vec!["-quality", "80", "-sample", "2x2"]),
        ("444", vec!["-quality", "92", "-sample", "1x1"]),
        ("gris", vec!["-quality", "85", "-grayscale"]),
        ("422-reprise", vec!["-quality", "85", "-sample", "2x1", "-restart", "1"]),
        ("422-reprise-blocs", vec!["-quality", "70", "-sample", "2x1", "-restart", "7B"]),
        ("420-optimise", vec!["-quality", "60", "-sample", "2x2", "-optimize"]),
        ("422-q100", vec!["-quality", "100", "-sample", "2x1"]),
        ("422-q20", vec!["-quality", "20", "-sample", "2x1"]),
    ]
}

const SIZES: [(usize, usize); 3] = [(1280, 720), (331, 187), (64, 48)];

#[test]
fn pleine_resolution() {
    if !have_tools() {
        return;
    }
    for (name, args) in variants() {
        for (n, &(w, h)) in SIZES.iter().enumerate() {
            let tag = format!("full-{name}-{w}");
            let jpg = encode(w, h, n as u32 + 1, &args, &tag);
            let f = Frame::parse(&jpg).unwrap();
            assert_eq!((f.width(), f.height()), (w, h));
            let mut g = Gray::new();
            f.luma_full(&mut g).unwrap();
            assert_same(&g, &reference(&jpg, "1/1", &tag), &tag);
        }
    }
}

#[test]
fn veille_un_huitieme() {
    if !have_tools() {
        return;
    }
    for (name, args) in variants() {
        for (n, &(w, h)) in SIZES.iter().enumerate() {
            let tag = format!("dc-{name}-{w}");
            let jpg = encode(w, h, n as u32 + 11, &args, &tag);
            let mut g = Gray::new();
            Frame::parse(&jpg).unwrap().luma_dc(&mut g).unwrap();
            assert_same(&g, &reference(&jpg, "1/8", &tag), &tag);
        }
    }
}

#[test]
fn quart() {
    if !have_tools() {
        return;
    }
    for (name, args) in variants() {
        for (n, &(w, h)) in SIZES.iter().enumerate() {
            let tag = format!("q-{name}-{w}");
            let jpg = encode(w, h, n as u32 + 21, &args, &tag);
            let mut g = Gray::new();
            Frame::parse(&jpg).unwrap().luma_quarter(&mut g).unwrap();
            assert_same(&g, &reference(&jpg, "1/4", &tag), &tag);
        }
    }
}

#[test]
fn zone() {
    if !have_tools() {
        return;
    }
    let rects = [
        Rect { x: 0, y: 0, width: 1, height: 1 },
        Rect { x: 601, y: 333, width: 97, height: 61 },
        Rect { x: 1200, y: 650, width: 500, height: 500 },
        Rect { x: 8, y: 16, width: 16, height: 8 },
        Rect { x: 3, y: 700, width: 1270, height: 20 },
        Rect { x: 5000, y: 5000, width: 10, height: 10 },
    ];
    for (name, args) in variants() {
        let tag = format!("roi-{name}");
        let jpg = encode(1280, 720, 31, &args, &tag);
        let full = reference(&jpg, "1/1", &tag);
        let f = Frame::parse(&jpg).unwrap();
        let mut g = Gray::new();
        for r in rects {
            f.luma_roi(r, &mut g).unwrap();
            let (x0, y0) = (r.x.min(1280), r.y.min(720));
            let (x1, y1) = ((r.x + r.width).min(1280), (r.y + r.height).min(720));
            assert_eq!((g.width, g.height), (x1 - x0, y1 - y0), "{tag} {r:?}");
            for y in y0..y1 {
                assert_eq!(g.row(y - y0), &full.row(y)[x0..x1], "{tag} {r:?} ligne {y}");
            }
        }
    }
}

/// Les caméras UVC envoient souvent du MJPEG sans tables de Huffman : celles de la norme s'appliquent.
#[test]
fn sans_tables_de_huffman() {
    if !have_tools() {
        return;
    }
    let jpg = encode(640, 360, 41, &["-quality", "85", "-sample", "2x1"], "nodht");
    // Retire les segments DHT (0xFFC4) de l'en-tête.
    let mut out = jpg[..2].to_vec();
    let mut p = 2;
    loop {
        let (m, len) = (jpg[p + 1], ((jpg[p + 2] as usize) << 8) | jpg[p + 3] as usize);
        if m != 0xC4 {
            out.extend_from_slice(&jpg[p..p + 2 + len]);
        }
        p += 2 + len;
        if m == 0xDA {
            break;
        }
    }
    out.extend_from_slice(&jpg[p..]);
    assert!(out.len() < jpg.len());
    let mut g = Gray::new();
    Frame::parse(&out).unwrap().luma_full(&mut g).unwrap();
    assert_same(&g, &reference(&jpg, "1/1", "nodht"), "sans DHT");
}

#[test]
fn entrees_invalides() {
    assert!(Frame::parse(b"").is_err());
    assert!(Frame::parse(b"pas un jpeg du tout").is_err());
    assert!(Frame::parse(&[0xFF, 0xD8, 0xFF, 0xD9]).is_err());
    if !have_tools() {
        return;
    }
    let jpg = encode(64, 48, 51, &["-quality", "85"], "bad");
    // Tronqué n'importe où : une erreur ou une image, jamais de plantage.
    let mut g = Gray::new();
    for cut in (0..jpg.len()).step_by(7) {
        if let Ok(f) = Frame::parse(&jpg[..cut]) {
            let _ = f.luma_full(&mut g);
            let _ = f.luma_dc(&mut g);
            let _ = f.luma_quarter(&mut g);
        }
    }
    // Octets abîmés : pareil.
    for i in (20..jpg.len()).step_by(3) {
        let mut bad = jpg.clone();
        bad[i] ^= 0x5A;
        if let Ok(f) = Frame::parse(&bad) {
            let _ = f.luma_full(&mut g);
        }
    }
    let prog = encode(64, 48, 52, &["-progressive"], "prog");
    assert!(matches!(Frame::parse(&prog), Err(dartjpeg::Error::Unsupported(_))));
}

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let mse: f64 = a.iter().zip(b).map(|(x, y)| (*x as f64 - *y as f64).powi(2)).sum::<f64>() / a.len() as f64;
    10.0 * (255.0f64 * 255.0 / mse.max(1e-9)).log10()
}

/// L'encodeur : ce qu'il écrit est relu par libjpeg-turbo et par notre décodeur, à l'identique,
/// avec la même fidélité et le même poids que cjpeg à qualité égale.
#[test]
fn encodeur() {
    if !have_tools() {
        return;
    }
    for (w, h, q) in [(1280usize, 720usize, 90u8), (333, 211, 70), (640, 360, 88), (8, 8, 50), (17, 1, 100)] {
        let rgb = scene(w, h, 7);
        let gray: Vec<u8> = rgb.chunks_exact(3).map(|p| p[0]).collect();
        let tag = format!("enc-{w}x{h}-{q}");
        let mut jpg = Vec::new();
        dartjpeg::encode_gray(&gray, w, h, q, &mut jpg);
        let theirs = reference(&jpg, "1/1", &tag);
        let mut ours = Gray::new();
        Frame::parse(&jpg).unwrap().luma_full(&mut ours).unwrap();
        assert_same(&ours, &theirs, &format!("{tag} relu par les deux décodeurs"));
        // Même image passée par cjpeg, à la même qualité.
        let pgm = tmp(&format!("{tag}.pgm"));
        let mut data = format!("P5\n{w} {h}\n255\n").into_bytes();
        data.extend(&gray);
        std::fs::write(&pgm, data).unwrap();
        let cj = tmp(&format!("{tag}-cjpeg.jpg"));
        assert!(Command::new("cjpeg").args(["-quality", &q.to_string(), "-outfile"]).arg(&cj).arg(&pgm).status().unwrap().success());
        let cj = std::fs::read(&cj).unwrap();
        let cj_px = reference(&cj, "1/1", &format!("{tag}-cjpeg"));
        let (mine, lib) = (psnr(&theirs.data, &gray), psnr(&cj_px.data, &gray));
        eprintln!("{tag} : {} octets et {mine:.2} dB, cjpeg {} octets et {lib:.2} dB", jpg.len(), cj.len());
        assert!(mine > lib - 0.3, "{tag} : {mine:.2} dB contre {lib:.2} dB pour cjpeg");
        if w * h > 10_000 {
            // Mêmes tables de la norme que cjpeg : même poids, à l'arrondi de la transformée près.
            let ratio = jpg.len() as f64 / cj.len() as f64;
            assert!((0.97..1.03).contains(&ratio), "{tag} : poids {ratio:.3} fois celui de cjpeg");
        }
        // Couleur : relue par djpeg, aussi fidèle que cjpeg à la même qualité (couleur en pleine résolution).
        let mut cjpg = Vec::new();
        dartjpeg::encode_rgb(&rgb, w, h, q, &mut cjpg);
        let decode = |jpg: &[u8], name: &str| {
            let src = tmp(&format!("{tag}-{name}.jpg"));
            std::fs::write(&src, jpg).unwrap();
            let ppm = tmp(&format!("{tag}-{name}.ppm"));
            assert!(Command::new("djpeg").args(["-dct", "int", "-pnm", "-outfile"]).arg(&ppm).arg(&src).status().unwrap().success());
            let d = std::fs::read(&ppm).unwrap();
            assert!(d.starts_with(b"P6"), "{tag} : djpeg doit rendre de la couleur");
            d[d.len() - w * h * 3..].to_vec()
        };
        let lib_jpg = encode(w, h, 7, &["-quality", &q.to_string(), "-sample", "1x1"], &format!("{tag}-lib"));
        let (mine, lib) = (psnr(&decode(&cjpg, "rgb"), &rgb), psnr(&decode(&lib_jpg, "librgb"), &rgb));
        eprintln!("{tag} couleur : {} octets et {mine:.2} dB, cjpeg {} octets et {lib:.2} dB", cjpg.len(), lib_jpg.len());
        assert!(mine > lib - 0.3, "{tag} couleur : {mine:.2} dB contre {lib:.2} dB pour cjpeg");
    }
}

/// Une image de caméra USB sans tables de Huffman : on ajoute celles de la norme, et djpeg la lit.
#[test]
fn tables_ajoutees() {
    let (w, h) = (64usize, 48usize);
    let px: Vec<u8> = (0..w * h).map(|i| ((i * 7 + i / w * 13) % 256) as u8).collect();
    let mut jpg = Vec::new();
    dartjpeg::encode_gray(&px, w, h, 85, &mut jpg);
    assert!(dartjpeg::with_standard_tables(&jpg).is_none(), "tables déjà là : image laissée telle quelle");
    // On retire les tables, comme le fait une caméra USB.
    let mut bare = Vec::new();
    let mut i = 2;
    bare.extend_from_slice(&jpg[..2]);
    loop {
        let len = 2 + u16::from_be_bytes([jpg[i + 2], jpg[i + 3]]) as usize;
        if jpg[i + 1] == 0xDA {
            bare.extend_from_slice(&jpg[i..]);
            break;
        }
        if jpg[i + 1] != 0xC4 {
            bare.extend_from_slice(&jpg[i..i + len]);
        }
        i += len;
    }
    assert!(bare.len() < jpg.len());
    let fixed = dartjpeg::with_standard_tables(&bare).expect("tables ajoutées");
    let (mut a, mut b, mut c) = (dartjpeg::Gray::new(), dartjpeg::Gray::new(), dartjpeg::Gray::new());
    dartjpeg::Frame::parse(&jpg).unwrap().luma_full(&mut a).unwrap();
    dartjpeg::Frame::parse(&bare).unwrap().luma_full(&mut b).unwrap();
    dartjpeg::Frame::parse(&fixed).unwrap().luma_full(&mut c).unwrap();
    assert!(a.data == b.data && a.data == c.data);
    assert!(dartjpeg::with_standard_tables(b"pas un jpeg").is_none());
}
