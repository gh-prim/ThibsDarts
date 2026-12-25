//! La détection Rust comparée au détecteur Python (`cam/vision/detector.py`) sur les mêmes images.
//! Il faut un Python avec `cv2` et `numpy` : `DARTIMG_PYTHON=/chemin/python cargo test`, sinon
//! `python3`. Sans OpenCV, le test est sauté.

use std::path::{Path, PathBuf};
use std::process::Command;
use vision::fitline::{fit_line_huber, FitScratch};
use vision::light::{changed_light, match_light};
use vision::calibrate::Calibrated;
use vision::json::Json;
use vision::mqtt::Message;
use vision::plane::{on_plane, PlaneScratch};
use vision::traces::{Trace, TraceCam, TraceStore};
use vision::service::{Engine, Input, Out, CMD_TOPIC, DART_TOPIC, LIGHT_TOPIC, STATE_TOPIC, TAKEOUT_TOPIC, TURN_TOPIC};
use vision::{fuse, pair_agrees, Calibration, Config, Dart, Detector, Event, Finder, Frames, Gray, Obs, Reject};

const NAMES: [&str; 3] = ["Bas", "Haut gauche", "Haut droite"];

fn python() -> Option<String> {
    let py = std::env::var("DARTIMG_PYTHON").unwrap_or_else(|_| "python3".into());
    let ok = Command::new(&py).args(["-c", "import cv2"]).output().map(|o| o.status.success()).unwrap_or(false);
    if !ok {
        eprintln!("pas de Python avec cv2 (DARTIMG_PYTHON) : test sauté");
    }
    ok.then_some(py)
}

fn read_gray(p: &Path) -> Gray {
    let d = std::fs::read(p).unwrap_or_else(|e| panic!("{} : {e}", p.display()));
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
    Gray { width: w, height: h, data: d[i + 1..i + 1 + w * h].to_vec() }
}

/// Lignes « clé valeurs... » de cases.txt, lues une à une.
struct Lines {
    all: Vec<Vec<String>>,
    at: usize,
}

impl Lines {
    fn next(&mut self, key: &str) -> &[String] {
        let l = &self.all[self.at];
        assert_eq!(l[0], key, "ligne {} : attendu {key}", self.at + 1);
        self.at += 1;
        &l[1..]
    }
    fn nums(&mut self, key: &str) -> Vec<f64> {
        self.next(key).iter().map(|v| v.parse().unwrap()).collect()
    }
    fn peek(&self) -> Option<&str> {
        self.all.get(self.at).map(|l| l[0].as_str())
    }
}

fn read_cal(l: &mut Lines) -> Calibration {
    let h = l.nums("H");
    let p = l.nums("P");
    let side = l.nums("side")[0];
    let h3 = std::array::from_fn(|i| std::array::from_fn(|j| h[i * 3 + j]));
    let proj = (p.len() == 12).then(|| std::array::from_fn(|i| std::array::from_fn(|j| p[i * 4 + j])));
    Calibration::new(h3, proj, side).unwrap()
}

#[derive(Default)]
struct Tally {
    darts: usize,
    rejects: usize,
    worst_mm: f64,
    worst_px: f64,
}

/// Compare une fléchette trouvée à la ligne attendue. Tolérances : 0,01 mm et 0,01 px.
fn check(got: &Result<Dart, Reject>, want: &[String], what: &str, t: &mut Tally) {
    if want[0] == "err" {
        let reason = want[1].replace('_', " ");
        match got {
            Err(e) => assert_eq!(e.to_string(), reason, "{what}"),
            Ok(d) => panic!("{what} : Python refuse ({reason}), Rust trouve {d:?}"),
        }
        t.rejects += 1;
        return;
    }
    let v: Vec<f64> = want[1..].iter().map(|s| s.parse().unwrap()).collect();
    let d = got.as_ref().unwrap_or_else(|e| panic!("{what} : Python trouve une fléchette, Rust refuse ({e})"));
    let mm = (d.tip[0] - v[0]).hypot(d.tip[1] - v[1]);
    let dir = d.dir.unwrap_or([f64::NAN; 2]);
    let ddir = if v[2].is_nan() { if dir[0].is_nan() { 0.0 } else { 1.0 } } else { (dir[0] - v[2]).hypot(dir[1] - v[3]) };
    let px = (d.tip_img[0] - v[4]).hypot(d.tip_img[1] - v[5]).max((d.tail_img[0] - v[6]).hypot(d.tail_img[1] - v[7]));
    t.worst_mm = t.worst_mm.max(mm);
    t.worst_px = t.worst_px.max(px);
    t.darts += 1;
    assert!(mm < 0.01 && px < 0.01 && ddir < 1e-4, "{what} : écart {mm:.4} mm, {px:.4} px, direction {ddir:.6}\n  Rust {d:?}\n  Python {v:?}");
    assert_eq!(d.area as f64, v[8], "{what} : surface");
    assert!((d.length - v[9]).abs() < 0.01, "{what} : longueur {} / {}", d.length, v[9]);
    assert_eq!([d.bbox.0, d.bbox.1, d.bbox.2, d.bbox.3].map(|x| x as f64), [v[10], v[11], v[12], v[13]], "{what} : boîte");
    assert_eq!(d.mask.len(), (d.bbox.2 * d.bbox.3) as usize, "{what} : taille du masque");
    let sum: u64 = d.mask.iter().enumerate().filter(|(_, m)| **m > 0).map(|(i, _)| (i as u64 % 65521 + 1) * (i as u64 % 251 + 1)).sum();
    assert_eq!(sum as f64, v[14], "{what} : masque de la tache");
}

/// Deux documents JSON identiques, aux arrondis près ; l'heure du dernier ajustement est ignorée.
fn same_json(a: &vision::json::Json, b: &vision::json::Json, at: &str) {
    use vision::json::Json;
    match (a, b) {
        (Json::Num(x), Json::Num(y)) => assert!((x - y).abs() < 1e-9 || at.ends_with(".ts"), "{at} : {x} au lieu de {y}"),
        (Json::Arr(x), Json::Arr(y)) => {
            assert_eq!(x.len(), y.len(), "{at} : longueur");
            x.iter().zip(y).enumerate().for_each(|(i, (p, q))| same_json(p, q, &format!("{at}[{i}]")));
        }
        (Json::Obj(x), Json::Obj(y)) => {
            assert_eq!(x.len(), y.len(), "{at} : clés {:?} / {:?}", x.iter().map(|e| &e.0).collect::<Vec<_>>(), y.iter().map(|e| &e.0).collect::<Vec<_>>());
            for (k, q) in y {
                same_json(a.get(k).unwrap_or_else(|| panic!("{at} : clé {k} absente")), q, &format!("{at}.{k}"));
            }
        }
        _ => assert_eq!(a, b, "{at}"),
    }
}

fn obs_of(cam: usize, d: &Dart) -> Obs {
    Obs { cam, tip: d.tip, dir: d.dir, weight: 1.0, length: d.length }
}

fn check_fuse(obs: &[Obs], want: &[String], what: &str) {
    if want[0] == "none" {
        assert!(obs.is_empty(), "{what}");
        return;
    }
    let v: Vec<f64> = want.iter().map(|s| s.parse().unwrap()).collect();
    assert_eq!(pair_agrees(obs), v[0] == 1.0, "{what} : accord entre caméras");
    let x = fuse(obs);
    let gap = (x[0] - v[1]).hypot(x[1] - v[2]);
    assert!(gap < 0.01, "{what} : {x:?} au lieu de {:?} ({gap:.4} mm)", &v[1..]);
}

#[test]
fn comme_python() {
    let Some(py) = python() else { return };
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference.py");
    let dir: PathBuf = std::env::temp_dir().join(format!("vision-ref-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = Command::new(&py).arg(&script).arg(&dir).arg("static").output().unwrap();
    assert!(out.status.success(), "reference.py a échoué : {}", String::from_utf8_lossy(&out.stderr));
    let text = std::fs::read_to_string(dir.join("cases.txt")).unwrap();
    let mut l = Lines { all: text.lines().map(|s| s.split(' ').map(String::from).collect()).collect(), at: 0 };
    let img = |name: &str| read_gray(&dir.join(format!("{name}.pgm")));
    let mut finder = Finder::new();
    // Calibrations : acceptées, refusées, pire écart (mm), pire écart d'erreur (px), pire écart d'angle (degrés).
    let mut calib = (0usize, 0usize, 0f64, 0f64, 0f64);
    let mut stores = 0;
    let mut traces_ok = 0;
    let mut pngs: Vec<(String, usize)> = Vec::new();
    // Segments comparés, corrections rejouées, modèles gardés.
    let mut learn = (0usize, 0usize, 0usize);
    let (mut tally, mut fused, mut lines_n, mut flat_bad, mut flat_px, mut light_bad) = (Tally::default(), 0, 0, 0usize, 0usize, 0usize);
    let one_cam = |l: &mut Lines, finder: &mut Finder, tally: &mut Tally| {
        let name = l.next("cam")[0].clone();
        let cal = read_cal(l);
        let (bg, cur) = (img(&format!("{name}_bg")), img(&format!("{name}_cur")));
        let got = finder.find(&bg, &cur, &cal, None);
        check(&got, l.next("plain"), &name, tally);
        (name, cal, bg, cur, got)
    };
    while l.peek().is_some() {
        let kind = l.next("case").to_vec();
        match kind[0].as_str() {
            "single" => {
                let _ = one_cam(&mut l, &mut finder, &mut tally);
            }
            "multi" => {
                let n: usize = kind[1].parse().unwrap();
                let mut cams = Vec::new();
                let (mut obs_plain, mut wants) = (Vec::new(), Vec::new());
                let mut plain: Vec<Option<Dart>> = Vec::new();
                for i in 0..n {
                    let (name, cal, bg, cur, got) = one_cam(&mut l, &mut finder, &mut tally);
                    if let Ok(d) = &got {
                        obs_plain.push(obs_of(i, d));
                    }
                    plain.push(got.ok());
                    let mask = finder.diff(&bg, &cur).clone();
                    assert_eq!(mask.data, img(&format!("{name}_mask")).data, "{name} : masque de différence");
                    wants.push(l.next("removed").to_vec());
                    cams.push((name, cal, bg, cur, mask));
                }
                // Ombres à plat : presque pixel pour pixel (arrondis de l'inversion de matrice au bord des taches).
                let refs: Vec<(&Gray, &Calibration)> = cams.iter().map(|c| (&c.4, &c.1)).collect();
                let (mut flat, mut ps) = (Vec::new(), PlaneScratch::default());
                on_plane(&refs, &mut flat, &mut ps);
                let mut obs_rm = Vec::new();
                for (i, (name, cal, bg, cur, _)) in cams.iter().enumerate() {
                    let want = img(&format!("{name}_flat"));
                    flat_bad += flat[i].data.iter().zip(&want.data).filter(|(a, b)| a != b).count();
                    flat_px += want.data.iter().filter(|&&v| v != 0).count();
                    // La fléchette est cherchée avec le masque d'ombre de Python : la comparaison ne dépend pas du nôtre.
                    let got = finder.find(bg, cur, cal, Some(&want));
                    check(&got, &wants[i], &format!("{name} sans ombre"), &mut tally);
                    if let Ok(d) = &got {
                        obs_rm.push(obs_of(i, d));
                    }
                    // Et avec le nôtre, le résultat doit rester le même à 0,5 mm près.
                    if let (Ok(a), Ok(b)) = (&got, finder.find(bg, cur, cal, Some(&flat[i]))) {
                        let gap = (a.tip[0] - b.tip[0]).hypot(a.tip[1] - b.tip[1]);
                        assert!(gap < 0.5, "{name} : notre masque d'ombre déplace la pointe de {gap:.2} mm");
                    }
                }
                check_fuse(&obs_plain, l.next("fuse_plain"), "croisement");
                check_fuse(&obs_rm, l.next("fuse_removed"), "croisement sans ombre");
                fused += 2;
                if l.peek() == Some("trace") {
                    let t = l.next("trace").to_vec();
                    let (id, x, y): (&str, f64, f64) = (&t[0], t[1].parse().unwrap(), t[2].parse().unwrap());
                    let seg = |x: f64, y: f64| {
                        let (n, m) = vision::board::dart_at(x, y, &Default::default());
                        vision::board::segment_name(n, m)
                    };
                    let trace_cams = cams
                        .iter()
                        .zip(&plain)
                        .enumerate()
                        .map(|(i, (c, d))| TraceCam {
                            name: NAMES[i].into(),
                            before: c.2.clone(),
                            after: c.3.clone(),
                            change: 0.0123 * (i + 1) as f64,
                            why: (i == 2).then(|| "tache trop petite".to_string()),
                            seen: (i < 2).then(|| (d.clone().unwrap(), seg(d.as_ref().unwrap().tip[0], d.as_ref().unwrap().tip[1]))),
                        })
                        .collect();
                    let trace = Trace { id: id.into(), ts: 1, x, y, segment: seg(x, y), raw: [x + 1.26, y - 0.74], cams: trace_cams };
                    let data = dir.join("data-rust");
                    let store = TraceStore::open(&data).unwrap();
                    store.write_now(&trace).unwrap();
                    let theirs = TraceStore::open(&dir.join("data-py")).unwrap();
                    // Même trace.json, et la trace de Python se relit telle quelle.
                    same_json(&store.get(id).unwrap(), &theirs.get(id).unwrap(), "trace");
                    same_json(&store.list(), &theirs.list(), "liste des traces");
                    assert!(store.get("../../etc").is_none() && store.get("0f8fad5b").is_none());
                    // Mêmes fichiers : masques identiques, images fidèles.
                    let mut names: Vec<String> = std::fs::read_dir(theirs.path(id).unwrap()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
                    let mut mine: Vec<String> = std::fs::read_dir(store.path(id).unwrap()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
                    names.sort();
                    mine.sort();
                    assert_eq!(mine, names, "fichiers de la trace");
                    for n in names.iter().filter(|n| n.ends_with(".png")) {
                        let read = |s: &TraceStore| vision::png::read_gray(&std::fs::read(s.path(id).unwrap().join(n)).unwrap()).unwrap();
                        assert_eq!(read(&store).data, read(&theirs).data, "{n}");
                    }
                    // Images aussi fidèles que celles écrites par OpenCV à la même qualité.
                    let loss = |s: &TraceStore| {
                        let jpg = std::fs::read(s.path(id).unwrap().join("haut-gauche-apres.jpg")).unwrap();
                        let mut back = dartjpeg::Gray::new();
                        dartjpeg::Frame::parse(&jpg).unwrap().luma_full(&mut back).unwrap();
                        back.data.iter().zip(&cams[1].3.data).map(|(a, b)| (*a as f64 - *b as f64).powi(2)).sum::<f64>() / back.data.len() as f64
                    };
                    let (ours, cv) = (loss(&store), loss(&theirs));
                    assert!(ours < cv * 1.05, "image de la trace : erreur {ours:.2}, OpenCV {cv:.2}");
                    // Coup fantôme : même ligne que Python, trace copiée à part.
                    let ghost = store.keep_ghost(id, &[("game".to_string(), Json::Str("501".into()))], 2).unwrap();
                    let theirs_line = std::fs::read_to_string(dir.join("data-py/fantomes.jsonl")).unwrap();
                    same_json(&ghost, &Json::parse(theirs_line.trim()).unwrap(), "fantome");
                    assert_eq!(std::fs::read_to_string(data.join("fantomes.jsonl")).unwrap().trim(), ghost.compact());
                    assert!(data.join("fantomes").join(id).join("fantome.json").is_file() && data.join("fantomes").join(id).join("bas-avant.jpg").is_file());
                    // Et la version Python relit la trace écrite par le Rust, jusqu'à l'image avec ses repères.
                    let code = "import sys; sys.path.insert(0, sys.argv[2]); import traces\ns = traces.TraceStore(sys.argv[1], None); t = s.get(sys.argv[3])\nassert t and t['cams']['Bas']['seen'] and not t['cams']['Haut droite']['seen'], t\nassert s.list()[0]['id'] == sys.argv[3]\nfor c in t['cams']:\n    assert s.image(sys.argv[3], c, None), c";
                    let vision_py = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vision");
                    let out = Command::new(&py).args(["-c", code]).arg(&data).arg(vision_py).arg(id).output().unwrap();
                    assert!(out.status.success(), "trace du Rust illisible par Python : {}", String::from_utf8_lossy(&out.stderr));
                    // L'image avec ses repères, dessinée par le Rust à partir de la trace.
                    let json = store.get(id).unwrap();
                    let fake = Calibrated { cal: cams[0].1.clone(), points: vec![[640.0, 360.0]], size: (1280, 720), rings: Default::default(), board: Vec::new(), full: false };
                    let mask = vision::png::read_gray(&std::fs::read(store.path(id).unwrap().join("bas-masque.png")).unwrap()).unwrap();
                    let plain = vision::draw::trace_image(&cams[0].3, &json, "Bas", None, None, false, false).unwrap();
                    assert_eq!(plain, vision::draw::Rgb::from_gray(&cams[0].3), "sans repères : l'image seule");
                    let drawn = vision::draw::trace_image(&cams[0].3, &json, "Bas", Some(&fake), Some(&mask), true, false).unwrap();
                    let changed = drawn.data.chunks(3).zip(plain.data.chunks(3)).filter(|(a, b)| a != b).count();
                    assert!((3000..200_000).contains(&changed), "repères : {changed} pixels dessinés");
                    let d = plain.data.len() / 3;
                    assert!(drawn.data.chunks(3).filter(|p| *p == [255, 255, 255]).count() < d / 50);
                    let zoomed = vision::draw::trace_image(&cams[0].3, &json, "Bas", Some(&fake), Some(&mask), true, true).unwrap();
                    assert_eq!((zoomed.width, zoomed.height), (960, 540));
                    assert!(vision::draw::trace_image(&cams[0].3, &json, "Inconnue", None, None, true, false).is_none());
                    let mut board = vision::draw::Rgb::from_gray(&cams[0].2);
                    vision::draw::draw_board(&mut board, &fake, vision::draw::YELLOW, true);
                    if let Ok(show) = std::env::var("VISION_SHOW") {
                        std::fs::write(Path::new(&show).join("trace.jpg"), drawn.to_jpeg(88)).unwrap();
                        std::fs::write(Path::new(&show).join("zoom.jpg"), zoomed.to_jpeg(88)).unwrap();
                        std::fs::write(Path::new(&show).join("cible.jpg"), board.to_jpeg(88)).unwrap();
                    }
                    traces_ok += 1;
                }
            }
            "fuse" => {
                let n: usize = kind[1].parse().unwrap();
                let obs: Vec<Obs> = (0..n)
                    .map(|i| {
                        let v = l.nums("obs");
                        Obs { cam: i, tip: [v[0], v[1]], dir: (!v[2].is_nan()).then_some([v[2], v[3]]), weight: v[4], length: v[5] }
                    })
                    .collect();
                let at = l.at;
                check_fuse(&obs, l.next("fused"), &format!("croisement ligne {at}"));
                fused += 1;
            }
            "line" => {
                let p = l.nums("pts");
                let pts: Vec<[f32; 2]> = p.chunks(2).map(|c| [c[0] as f32, c[1] as f32]).collect();
                let want = l.nums("line");
                let got = fit_line_huber(&pts, &mut FitScratch::default());
                for k in 0..4 {
                    assert!((got[k] as f64 - want[k]).abs() < 1e-4, "droite ({} points) : {got:?} au lieu de {want:?}", pts.len());
                }
                lines_n += 1;
            }
            "light" => {
                let i = &kind[1];
                let (a, b) = (img(&format!("l{i}_a")), img(&format!("l{i}_b")));
                let want = l.nums("changed_light");
                let mut tmp = Gray::new();
                assert_eq!(changed_light(&a, &b, 28, &mut tmp), want[0], "changed_light {i}");
                assert_eq!(changed_light(&a, &b, 15, &mut tmp), want[1], "changed_light {i}, seuil 15");
                match_light(&a, &b, &mut tmp);
                let w = img(&format!("l{i}_match"));
                // Moyennes calculées en double précision ici, en simple dans numpy : un niveau de gris d'écart au plus.
                for (x, y) in tmp.data.iter().zip(&w.data) {
                    assert!(x.abs_diff(*y) <= 1, "match_light {i} : {x} au lieu de {y}");
                    light_bad += (x != y) as usize;
                }
            }
            "calib" => {
                let p = l.nums("points");
                let pts: Vec<[f64; 2]> = p.chunks(2).map(|c| [c[0], c[1]]).collect();
                let got = vision::calibrate::Calibrated::new(&pts, (1280, 720));
                if l.peek() == Some("refused") {
                    let why = l.next("refused")[0].replace('_', " ");
                    let e = got.err().unwrap_or_else(|| panic!("calibration acceptée, refusée par Python ({why})"));
                    // Le nom de la bande n'est pas écrit pareil : on compare le début du message.
                    assert_eq!(e.to_string().split(' ').next(), why.split(' ').next(), "refus de calibration");
                    calib.1 += 1;
                    continue;
                }
                l.next("accepted");
                let want = read_cal(&mut l);
                let c = got.unwrap_or_else(|e| panic!("calibration refusée ({e}), acceptée par Python"));
                let rings = l.nums("rings");
                for (a, b) in [c.rings.double_in, c.rings.triple_out, c.rings.triple_in].iter().zip(&rings) {
                    calib.2 = calib.2.max((a - b).abs());
                }
                calib.3 = calib.3.max((c.error() - l.nums("error")[0]).abs());
                // Même passage image -> cible partout dans l'image.
                for y in (0..=720).step_by(90) {
                    for x in (0..=1280).step_by(160) {
                        let (a, b) = (c.cal.to_board([x as f64, y as f64]), want.to_board([x as f64, y as f64]));
                        // Loin de la cible (horizon de la caméra), les mm n'ont plus de sens.
                        if a[0].hypot(a[1]) < 400.0 {
                            calib.2 = calib.2.max((a[0] - b[0]).hypot(a[1] - b[1]));
                        }
                    }
                }
                assert_eq!(c.cal.side, want.side, "côté de la caméra");
                let nd = l.nums("normal");
                for (k, q) in [[640.0, 360.0], [200.0, 150.0], [1000.0, 500.0], [640.0, 700.0], [50.0, 360.0]].iter().enumerate() {
                    let d = c.cal.normal_dir(*q);
                    let cross = (d[0] * nd[2 * k + 1] - d[1] * nd[2 * k]).abs();
                    assert!(d[0] * nd[2 * k] + d[1] * nd[2 * k + 1] > 0.0, "direction de l'empennage à l'envers");
                    calib.4 = calib.4.max(cross.asin().to_degrees());
                }
                calib.0 += 1;
            }
            "store" => {
                // Le fichier écrit par la version Python, relu tel quel : mêmes calibrations.
                let mut store = vision::store::CalibStore::open(&dir.join("store"));
                assert_eq!(store.cals.len(), 3, "calibrations relues (l'entrée abîmée est ignorée)");
                let check_store = |store: &vision::store::CalibStore, l: &mut Lines, what: &str| {
                    for _ in 0..3 {
                        let name = l.next("name")[0].replace('_', " ");
                        let want = read_cal(l);
                        let rings = l.nums("rings");
                        let c = store.get(&name).unwrap_or_else(|| panic!("{what} : pas de calibration pour {name}"));
                        for y in (0..=720).step_by(90) {
                            for x in (0..=1280).step_by(160) {
                                let (a, b) = (c.cal.to_board([x as f64, y as f64]), want.to_board([x as f64, y as f64]));
                                assert!(a[0].hypot(a[1]) > 400.0 || (a[0] - b[0]).hypot(a[1] - b[1]) < 1e-3, "{what}, {name} : passage image -> cible différent");
                            }
                        }
                        assert_eq!(c.cal.side, want.side, "{what}, {name}");
                        for (a, b) in [c.rings.double_in, c.rings.triple_out, c.rings.triple_in].iter().zip(&rings) {
                            assert!((a - b).abs() < 1e-3, "{what}, {name} : bandes");
                        }
                    }
                    let m = l.nums("mean_rings");
                    let r = store.rings();
                    assert!((r.double_in - m[0]).abs() < 1e-3 && (r.triple_out - m[1]).abs() < 1e-3 && (r.triple_in - m[2]).abs() < 1e-3, "{what} : bandes moyennes");
                };
                let at = l.at;
                check_store(&store, &mut l, "fichier Python");
                // Réécrit par le Rust puis relu : toujours pareil, et toujours lisible par Python.
                let first = store.cals[0].clone();
                store.set(&first.0, Some(first.1)).unwrap();
                let again = vision::store::CalibStore::open(&dir.join("store"));
                l.at = at;
                check_store(&again, &mut l, "fichier réécrit par le Rust");
                let code = "import json,sys; d=json.load(open(sys.argv[1])); assert len(d)==3 and all(len(c['points']) in (5,17) and len(c['size'])==2 and len(c['rings'])==3 for c in d.values())";
                let ok = Command::new(&py).args(["-c", code]).arg(dir.join("store/calibration.json")).status().unwrap();
                assert!(ok.success(), "le fichier réécrit par le Rust n'est plus lisible par Python");
                stores += 1;
            }
            "segments" => {
                let std = vision::calibrate::Rings::default();
                let house = vision::calibrate::Rings { double_in: 160.5, triple_out: 108.2, triple_in: 97.9 };
                for _ in 0..kind[1].parse::<usize>().unwrap() {
                    let s = l.next("seg").to_vec();
                    let (x, y): (f64, f64) = (s[0].parse().unwrap(), s[1].parse().unwrap());
                    for (rings, want) in [(&std, &s[2]), (&house, &s[3])] {
                        let (n, m) = vision::board::dart_at(x, y, rings);
                        let name = vision::board::segment_name(n, m);
                        assert_eq!(&name, want, "segment en ({x}, {y})");
                        assert_eq!(vision::board::parse_segment(&name), Some((n, if n == 0 { 0 } else { m })), "relecture de {name}");
                    }
                    learn.0 += 1;
                }
            }
            "learning" => {
                use vision::learning::{fuse_example, ExObs, Learner};
                let seg = |x: f64, y: f64| {
                    let (n, m) = vision::board::dart_at(x, y, &vision::calibrate::Rings::default());
                    vision::board::segment_name(n, m)
                };
                let mine = dir.join("learn-rust");
                std::fs::create_dir_all(&mine).unwrap();
                let mut learner = Learner::open(&mine);
                loop {
                    match l.peek().unwrap() {
                        "add" => {
                            let a = l.next("add").to_vec();
                            let (x, y): (f64, f64) = (a[1].parse().unwrap(), a[2].parse().unwrap());
                            let obs: Vec<ExObs> = (0..a[3].parse::<usize>().unwrap())
                                .map(|_| {
                                    let o = l.next("obs").to_vec();
                                    let v: Vec<f64> = o[1..].iter().map(|s| s.parse().unwrap()).collect();
                                    ExObs { cam: o[0].replace('_', " "), tip: [v[0], v[1]], dir: (!v[2].is_nan()).then_some([v[2], v[3]]) }
                                })
                                .collect();
                            // Le modèle du moment, appliqué aux mesures, donne la même position que Python.
                            let p = fuse_example(&learner.model, &obs);
                            assert!((p[0] - x).hypot(p[1] - y) < 1e-6, "fléchette {} : {p:?} au lieu de ({x}, {y})", a[0]);
                            learner.add(&a[0], &obs, x, y, &seg(x, y), 0).unwrap();
                        }
                        "correct" => {
                            let c = l.next("correct").to_vec();
                            let (x, y): (f64, f64) = (c[2].parse().unwrap(), c[3].parse().unwrap());
                            let r = learner.correct(&c[0], &c[1], (!x.is_nan()).then_some([x, y]), &seg, 0).unwrap().unwrap();
                            let h = l.nums("hist");
                            assert_eq!(
                                (r.kept as u8 as f64, r.old_good as f64, r.new_good as f64, r.old_err, r.new_err, r.examples as f64),
                                (h[0], h[1], h[2], h[3], h[4], h[5]),
                                "ajustement après la correction de {}",
                                c[0]
                            );
                            learn.1 += 1;
                            learn.2 += r.kept as usize;
                        }
                        "cancel" => {
                            let c = l.next("cancel").to_vec();
                            assert!(learner.cancel(&c[0], &c[1]).unwrap());
                        }
                        _ => break,
                    }
                }
                assert_eq!(learner.model.is_empty(), l.nums("done")[0] == 1.0);
                // Mêmes faits par caméra, même modèle ; et les fichiers de Python relus donnent la même chose.
                let want = vision::json::Json::parse(&std::fs::read_to_string(dir.join("stats.json")).unwrap()).unwrap();
                same_json(&learner.stats(), &want, "stats");
                same_json(&Learner::open(&mine).stats(), &want, "stats (fichiers Rust relus)");
                same_json(&Learner::open(&dir.join("learn")).stats(), &want, "stats (fichiers Python relus)");
                // Et les fichiers écrits par le Rust sont lisibles par la version Python.
                let code = "import sys,json; sys.path.insert(0, sys.argv[2]); import learning; a=learning.Learner(sys.argv[1], None, None); b=json.load(open(sys.argv[3])); s=a.stats(); assert s['examples']==b['examples'] and s['corrected']==b['corrected'] and s['model']==b['model'], (s, b)";
                let vision_py = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vision");
                let out = Command::new(&py).args(["-c", code]).arg(&mine).arg(vision_py).arg(dir.join("stats.json")).output().unwrap();
                assert!(out.status.success(), "fichiers Rust illisibles par Python : {}", String::from_utf8_lossy(&out.stderr));
            }
            "png" => {
                while l.peek() == Some("png") {
                    let name = l.next("png")[0].clone();
                    let want = read_gray(&dir.join(format!("png/{name}.pgm")));
                    // Fichier d'OpenCV relu par le Rust.
                    let got = vision::png::read_gray(&std::fs::read(dir.join(format!("png/{name}.png"))).unwrap()).unwrap_or_else(|| panic!("{name}.png illisible"));
                    assert_eq!((got.width, got.height), (want.width, want.height), "{name}.png : taille");
                    let worst = got.data.iter().zip(&want.data).map(|(a, b)| (*a as i32 - *b as i32).abs()).max().unwrap();
                    assert!(worst <= if name == "couleur" { 1 } else { 0 }, "{name}.png : écart de {worst} niveaux");
                    // Fichier du Rust relu par le Rust et par OpenCV.
                    let mine = vision::png::write_gray(want.width, want.height, &want.data);
                    assert_eq!(vision::png::read_gray(&mine).unwrap().data, want.data, "{name} : aller-retour");
                    std::fs::write(dir.join(format!("png/{name}-rust.png")), &mine).unwrap();
                    pngs.push((name, mine.len()));
                }
                let code = "import sys,cv2,numpy as np\nfor n in sys.argv[2:]:\n    a=cv2.imread(f'{sys.argv[1]}/{n}-rust.png',cv2.IMREAD_UNCHANGED); b=cv2.imread(f'{sys.argv[1]}/{n}.pgm',cv2.IMREAD_UNCHANGED)\n    assert a is not None and a.shape==b.shape and (a==b).all(), n";
                let out = Command::new(&py).args(["-c", code]).arg(dir.join("png")).args(pngs.iter().map(|p| &p.0)).output().unwrap();
                assert!(out.status.success(), "PNG du Rust illisibles par OpenCV : {}", String::from_utf8_lossy(&out.stderr));
            }
            k => panic!("cas inconnu {k}"),
        }
    }
    eprintln!(
        "{} fléchettes identiques (pire écart {:.5} mm, {:.5} px), {} refus identiques, {fused} croisements, {lines_n} droites, \
         ombres à plat : {flat_bad} pixels différents sur {flat_px} allumés, lumière : {light_bad} pixels à 1 niveau près",
        tally.darts, tally.worst_mm, tally.worst_px, tally.rejects
    );
    eprintln!(
        "{} calibrations identiques et {} refusées : pire écart {:.2e} mm sur la cible, {:.2e} px d'erreur, {:.2e} degré sur la direction de l'empennage",
        calib.0, calib.1, calib.2, calib.3, calib.4
    );
    eprintln!("{} segments identiques, {} corrections rejouées avec le même verdict ({} modèles gardés), fichiers d'apprentissage lus dans les deux sens", learn.0, learn.1, learn.2);
    assert!(learn.1 > 100 && learn.2 > 0, "apprentissage non testé");
    eprintln!("{} PNG d'OpenCV relus à l'identique, et les nôtres relus par OpenCV (octets : {:?})", pngs.len(), pngs);
    assert_eq!(pngs.len(), 6, "PNG non testés");
    assert_eq!(traces_ok, 1, "trace non testée");
    eprintln!("trace d'une fléchette : mêmes fichiers et même contenu que Python, relue dans les deux sens, coup fantôme compris");
    assert_eq!(stores, 1, "fichier calibration.json de la version Python non testé");
    eprintln!("calibration.json de la version Python relu tel quel : 3 caméras identiques (dont une ancienne à 5 points)");
    assert!(calib.2 < 1e-3 && calib.3 < 1e-3 && calib.4 < 0.01, "calibration différente de Python");
    assert!(flat_bad * 200 <= flat_px.max(1), "ombres à plat : trop de pixels différents");
    let _ = std::fs::remove_dir_all(&dir);
}

/// La machine à états des lancers, image par image : mêmes fléchettes, mêmes retraits, au même
/// moment que la version Python, sur des suites d'images (lancers, vibration, main devant la cible,
/// lumière qui change, fin de tour, caméra qui disparaît).
#[test]
fn suites_comme_python() {
    let Some(py) = python() else { return };
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference.py");
    let dir: PathBuf = std::env::temp_dir().join(format!("vision-seq-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = Command::new(&py).arg(&script).arg(&dir).arg("sequences").output().unwrap();
    assert!(out.status.success(), "reference.py a échoué : {}", String::from_utf8_lossy(&out.stderr));
    let text = std::fs::read_to_string(dir.join("cases.txt")).unwrap();
    let mut l = Lines { all: text.lines().map(|s| s.split(' ').map(String::from).collect()).collect(), at: 0 };
    let (mut steps, mut darts, mut takeouts, mut worst, mut decoded) = (0, 0, 0, 0f64, 0usize);
    let mut via_service = 0;
    let (mut seq_no, mut debug_shots) = (0, 0);
    while l.peek().is_some() {
        let cfg = l.nums("seq");
        let cals: Vec<Calibration> = (0..3).map(|_| read_cal(&mut l)).collect();
        let mut det = Detector::new(3, Config { calm_s: cfg[0], early: cfg[1] == 1.0, ..Config::default() });
        // Le même film passe aussi par le cœur du service, comme pendant une partie : il doit
        // envoyer au hub les mêmes fléchettes et les mêmes retraits.
        let data = dir.join(format!("data-{}", l.at));
        std::fs::create_dir_all(&data).unwrap();
        let mut engine = Engine::open(&data, Config { calm_s: cfg[0], early: cfg[1] == 1.0, ..Config::default() });
        for (name, cal) in NAMES.iter().zip(&cals) {
            let c = Calibrated { cal: cal.clone(), points: Vec::new(), size: (1280, 720), rings: Default::default(), board: Vec::new(), full: false };
            engine.calibs.cals.push((name.to_string(), c));
        }
        assert!(!engine.ready(0.0, 0), "pas de partie : pas de détection");
        let started = engine.on_message(&Message::new(STATE_TOPIC, "{\"playing\": true}", 1, false), 0);
        assert!(matches!(started[..], [Out::Status]));
        let mut same_cams = true;
        let mut sent = 0;
        // Un film sur deux passe avec le mode Debug : mêmes fléchettes, et des photos de chaque décision.
        seq_no += 1;
        let debug = seq_no % 2 == 0;
        if debug {
            let set = engine.on_message(&Message::new("thibsdarts/debug/set", "{\"on\": true}", 1, false), 0);
            assert!(matches!(&set[..], [Out::Publish(m)] if m.topic == "thibsdarts/debug/state" && m.retain && m.payload == b"{\"on\": true, \"projector\": true}"));
            assert!(engine.on_message(&Message::new("thibsdarts/debug/set", "{\"on\": false}", 1, true), 0).is_empty(), "réglage retenu ignoré");
            assert!(matches!(&engine.on_message(&Message::new("thibsdarts/debug/mark", "x", 1, false), 0)[..], [Out::Mark(_)]));
        }
        let mut shots: Vec<Json> = Vec::new();
        loop {
            match l.peek().unwrap() {
                "end" => {
                    l.next("end");
                    break;
                }
                "end_turn" => {
                    l.next("end_turn");
                    det.end_turn();
                    engine.on_message(&Message::new(TURN_TOPIC, "{}", 1, false), 0);
                    continue;
                }
                _ => {}
            }
            let st = l.next("step").to_vec();
            let (id, now): (usize, f64) = (st[0].parse().unwrap(), st[1].parse().unwrap());
            let fulls: Vec<Option<Gray>> =
                (0..3).map(|i| (st[2].as_bytes()[i] == b'1').then(|| read_gray(&dir.join(format!("q{id}_{i}.pgm"))))).collect();
            // Petite image comme la version Python : réduction par 4 puis flou.
            let smalls: Vec<Option<Gray>> = fulls
                .iter()
                .map(|g| {
                    g.as_ref().map(|g| {
                        let (mut a, mut b) = (Gray::new(), Gray::new());
                        dartimg::shrink4(g, &mut a);
                        dartimg::blur5(&a, &mut b, &mut Vec::new());
                        b
                    })
                })
                .collect();
            let small_refs: Vec<Option<&Gray>> = smalls.iter().map(|g| g.as_ref()).collect();
            let cal_refs: Vec<Option<&Calibration>> = (0..3).map(|i| (st[3].as_bytes()[i] == b'1').then_some(&cals[i])).collect();
            let mut full = |i: usize, out: &mut Gray| {
                decoded += 1;
                out.clone_from(fulls[i].as_ref().unwrap());
            };
            let ev = det.step(Frames { smalls: &small_refs, cals: &cal_refs, full: &mut full }, now);
            // Le service ne regarde que les caméras calibrées : comparable tant que toutes le sont.
            same_cams &= st[2] == st[3];
            if same_cams {
                let now_ms = (now * 1000.0) as i64 + 1_700_000_000_000;
                assert!(engine.ready(now, now_ms));
                let fulls = &fulls;
                type Decode<'d> = Box<dyn FnMut(&mut Gray) + 'd>;
                let mut decoders: Vec<Decode> = (0..3).map(|i| Box::new(move |out: &mut Gray| out.clone_from(fulls[i].as_ref().unwrap())) as Decode).collect();
                let mut inputs: Vec<Input> = decoders
                    .iter_mut()
                    .enumerate()
                    .filter(|(i, _)| smalls[*i].is_some())
                    .map(|(i, d)| Input { label: NAMES[i], seq: id as u64, small: smalls[i].as_ref().unwrap(), size: (1280, 720), full: &mut **d })
                    .collect();
                let mut outs = engine.step(&mut inputs, now, now_ms);
                outs.retain(|o| match o {
                    Out::Publish(m) if m.topic == "thibsdarts/debug/event" => {
                        assert!(debug && m.qos == 0 && !m.retain);
                        shots.push(Json::parse(std::str::from_utf8(&m.payload).unwrap()).unwrap());
                        false
                    }
                    _ => true,
                });
                match (&ev, &outs[..]) {
                    (None, []) => {}
                    (Some(Event::Takeout), [Out::Publish(m)]) => {
                        assert_eq!((m.topic.as_str(), m.qos, m.retain), (TAKEOUT_TOPIC, 1, false));
                        assert_eq!(Json::parse(std::str::from_utf8(&m.payload).unwrap()).unwrap().get("ts").unwrap().num(), Some(now_ms as f64));
                    }
                    (Some(Event::Dart(t)), [Out::Publish(m), Out::Dart { id: did, segment, cams, .. }]) => {
                        assert_eq!((m.topic.as_str(), m.qos, m.retain), (DART_TOPIC, 1, false));
                        let j = Json::parse(std::str::from_utf8(&m.payload).unwrap()).unwrap();
                        let (n, mult) = vision::board::dart_at(t.x, t.y, &Default::default());
                        let text = |k: &str| match j.get(k) {
                            Some(Json::Str(s)) => s.clone(),
                            other => panic!("{k} : {other:?}"),
                        };
                        let num = |k: &str| j.get(k).and_then(Json::num).unwrap();
                        assert_eq!((text("id"), text("segment"), text("source")), (did.clone(), segment.clone(), "vision".to_string()));
                        assert_eq!(*segment, vision::board::segment_name(n, mult));
                        assert_eq!((num("number"), num("multiplier"), num("score"), num("ts")), (n as f64, mult as f64, (n * mult) as f64, now_ms as f64));
                        assert!((num("x") - t.x).abs() <= 0.0501 && (num("y") - t.y).abs() <= 0.0501, "position arrondie");
                        assert_eq!(did.len(), 36);
                        assert_eq!(cams.len(), t.obs.len());
                        sent += 1;
                        assert_eq!(engine.learner.examples.last().map(|e| (e.id.clone(), e.truth_seg.clone())), Some((did.clone(), segment.clone())));
                    }
                    _ => panic!("image {id} : détecteur {ev:?}, service {outs:?}"),
                }
                assert_eq!(engine.detector.darts(), det.darts());
            }
            let want = l.next("ev").to_vec();
            let what = format!("image {id} (t = {now:.3} s), journal : {:?}", det.logs);
            match (&ev, want[0].as_str()) {
                (None, "none") => {}
                (Some(Event::Takeout), "takeout") => takeouts += 1,
                (Some(Event::Dart(t)), "dart") => {
                    let v: Vec<f64> = want[1..].iter().map(|s| s.parse().unwrap()).collect();
                    let gap = (t.x - v[0]).hypot(t.y - v[1]);
                    worst = worst.max(gap);
                    assert!(gap < 0.01, "{what} : fléchette à {gap:.4} mm de celle de Python");
                    assert_eq!(t.delay_ms.unwrap_or(-1) as f64, v[2], "{what} : délai");
                    assert_eq!(t.obs.len() as f64, v[3], "{what} : nombre de caméras");
                    darts += 1;
                }
                _ => panic!("{what} : Rust {ev:?}, Python {want:?}"),
            }
            let state = l.nums("state");
            assert_eq!((det.darts() as f64, det.turn_over() as u8 as f64), (state[0], state[1]), "{what} : état");
            steps += 1;
        }
        if debug {
            // Chaque décision annoncée au hub a son dossier de photos, comme dans la version Python.
            engine.debug.flush();
            let text = |j: &Json, k: &str| match j.get(k) {
                Some(Json::Str(s)) => s.clone(),
                other => panic!("{k} : {other:?}"),
            };
            let kinds: Vec<String> = shots.iter().map(|s| text(s, "kind")).collect();
            assert!(kinds.iter().filter(|k| *k == "flechette").count() >= sent && !shots.is_empty(), "captures : {kinds:?}");
            for s in &shots {
                let d = data.join("debug").join(text(s, "dir"));
                assert!(text(s, "dir").ends_with(&format!("-{}", text(s, "kind"))) && text(s, "dir").len() > 20);
                let info = Json::parse(&std::fs::read_to_string(d.join("info.json")).unwrap()).unwrap();
                assert_eq!(text(&info, "text"), text(s, "text"));
                assert_eq!(info.get("projector"), Some(&Json::Bool(true)));
                for kind in ["avant", "apres", "diff"] {
                    let jpg = std::fs::read(d.join(format!("bas-{kind}.jpg"))).unwrap_or_else(|_| panic!("{d:?} : bas-{kind}.jpg absent"));
                    let f = dartjpeg::Frame::parse(&jpg).unwrap();
                    assert_eq!((f.width(), f.height()), (1280, 720));
                }
                debug_shots += 1;
            }
            let dart = shots.iter().find(|s| text(s, "text").starts_with("fléchette ") && text(s, "text").contains("vue par")).expect("capture de la fléchette comptée");
            let info = Json::parse(&std::fs::read_to_string(data.join("debug").join(text(dart, "dir")).join("info.json")).unwrap()).unwrap();
            assert!(info.get("obs").and_then(|o| o.get("Bas")).and_then(|b| b.get("area")).is_some() && info.get("id").is_some(), "{info:?}");
            // Le réglage survit à un redémarrage.
            assert!(vision::debugmode::DebugMode::open(&data).on);
        }
        // Les exemples d'apprentissage sont sur le disque, relisibles au prochain démarrage.
        assert_eq!(vision::learning::Learner::open(&data).examples.len(), sent);
        via_service += sent;
        // Animation du projecteur : pause, puis nouveau fond si l'image projetée a changé pour de bon.
        let t = 1_800_000_000_000;
        engine.on_message(&Message::new(LIGHT_TOPIC, format!("{{\"until\": {}, \"rebase\": true}}", t + 99_000), 0, false), t);
        assert_eq!(engine.light_until, t + 10_000, "jamais plus de 10 s de pause");
        assert!(!engine.ready(1e6, t + 10_299), "pause pendant l'animation et 300 ms après");
        assert!(!engine.ready(1e6, t + 10_300), "nouveau fond juste après");
        assert_eq!(engine.detector.darts(), 0);
        assert!(engine.ready(1e6, t + 10_300));
        let off = engine.on_message(&Message::new(CMD_TOPIC, "{\"action\": \"reboot\"}", 1, false), t);
        assert!(matches!(&off[..], [Out::Power(a)] if a == "reboot"));
        assert!(engine.on_message(&Message::new(CMD_TOPIC, "{\"action\": \"reboot\"}", 1, true), t).is_empty(), "ordre retenu ignoré");
        engine.on_message(&Message::new(STATE_TOPIC, "pas du json", 1, false), t);
        assert!(!engine.playing && !engine.ready(1e6, t + 20_000));
    }
    assert!(via_service >= 10, "le service n'a envoyé que {via_service} fléchettes");
    eprintln!("par le cœur du service : {via_service} fléchettes envoyées au hub, identiques ; mode Debug : {debug_shots} décisions avec leurs photos");
    assert!(debug_shots >= 5);
    eprintln!(
        "{steps} images : {darts} fléchettes et {takeouts} retraits aux mêmes moments (pire écart {worst:.5} mm), \
         image pleine résolution demandée {decoded} fois sur {}",
        steps * 3
    );
    let _ = std::fs::remove_dir_all(&dir);
}
