//! Reconnaissance des caméras : sur de vraies images quand le dossier `captures/debug` (photos du
//! mode Debug, non versionnées) est là, et toujours sur des vues de synthèse.

use std::path::{Path, PathBuf};
use vision::identity::*;
use vision::Gray;

const CAMS: [&str; 3] = ["bas", "haut-gauche", "haut-droite"];

fn load(p: &Path) -> Option<Gray> {
    let mut g = dartjpeg::Gray::new();
    dartjpeg::Frame::parse(&std::fs::read(p).ok()?).ok()?.luma_full(&mut g).ok()?;
    Some(Gray { width: g.width, height: g.height, data: g.data })
}

#[test]
fn vraies_images() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../captures/debug");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&root).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    // Chaque capture : les 3 vues du même instant.
    let shots: Vec<(String, Vec<Features>)> = dirs
        .iter()
        .filter_map(|d| {
            let f: Option<Vec<Features>> = CAMS.iter().map(|c| load(&d.join(format!("{c}-apres.jpg"))).map(|g| features(&g))).collect();
            Some((d.file_name()?.to_str()?.to_string(), f?))
        })
        .collect();
    if shots.len() < 10 {
        eprintln!("pas de captures réelles : test sauté");
        return;
    }
    // Références prises à trois moments (début, milieu, fin), comparées à toutes les captures.
    let (mut same_min, mut other_max, mut wrong, mut total) = (100, 0, 0, 0);
    for r in [0, shots.len() / 2, shots.len() - 1] {
        let refs: Vec<(String, &Features)> = CAMS.iter().zip(&shots[r].1).map(|(c, f)| (c.to_string(), f)).collect();
        for (name, views) in &shots {
            for (i, v) in views.iter().enumerate() {
                for (j, rf) in refs.iter().enumerate() {
                    let s = score(v, rf.1);
                    if i == j {
                        same_min = same_min.min(s);
                    } else {
                        other_max = other_max.max(s);
                    }
                }
            }
            // Caméras branchées dans le désordre : chacune doit retrouver son nom.
            let plugged: Vec<(String, &Features)> = [2usize, 0, 1].iter().map(|&i| (format!("port{i}"), &views[i])).collect();
            let got = assign(&plugged, &refs);
            for (k, &i) in [2usize, 0, 1].iter().enumerate() {
                total += 1;
                if got[k].1.as_deref() != Some(CAMS[i]) {
                    wrong += 1;
                    eprintln!("{name} (références {}) : {} reconnue comme {:?} ({})", shots[r].0, CAMS[i], got[k].1, got[k].2);
                }
            }
        }
    }
    eprintln!(
        "{} captures réelles sur 3 jours : même caméra au moins {same_min} sur 100, autre caméra au plus {other_max}, {wrong} erreurs sur {total} reconnaissances",
        shots.len()
    );
    assert_eq!(wrong, 0);
    assert!(same_min >= MIN_SCORE && other_max < MIN_SCORE, "seuil {MIN_SCORE} mal placé");
}

/// Vue de synthèse : des disques et des barres au hasard, propres à chaque caméra.
fn scene(seed: u32, dx: i32, dy: i32, gain: f32, extra: bool) -> Gray {
    let mut s = seed.wrapping_mul(2654435761).wrapping_add(7);
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        s
    };
    let (w, h) = (640usize, 360usize);
    let mut px = vec![90f32; w * h];
    for _ in 0..14 {
        let (cx, cy, r, v) = ((rnd() % 640) as i32 + dx, (rnd() % 360) as i32 + dy, (rnd() % 60 + 15) as i32, (rnd() % 200) as f32 + 20.0);
        let bar = rnd() % 2 == 0;
        for y in (cy - r).max(0)..(cy + r).min(h as i32) {
            for x in (cx - r * 2).max(0)..(cx + r * 2).min(w as i32) {
                let inside = if bar { (y - cy).abs() < r / 4 } else { (x - cx).pow(2) + (y - cy).pow(2) < r * r };
                if inside {
                    px[y as usize * w + x as usize] = v;
                }
            }
        }
    }
    if extra {
        // Une fléchette de plus et la main du joueur dans un coin.
        for y in 100..260 {
            for x in 300..308 {
                px[y * w + x] = 250.0;
            }
        }
        for y in 250..360 {
            for x in 0..120 {
                px[y * w + x] = 180.0;
            }
        }
    }
    let mut n = seed ^ 0x9E3779B9;
    let data = px
        .iter()
        .map(|v| {
            n = n.wrapping_mul(1664525).wrapping_add(1013904223);
            (v * gain + ((n >> 24) % 9) as f32 - 4.0).clamp(0.0, 255.0) as u8
        })
        .collect();
    Gray { width: w, height: h, data }
}

#[test]
fn references_et_noms() {
    let dir = std::env::temp_dir().join(format!("vision-identity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut store = RefStore::open(&dir);
    assert!(store.names().is_empty());
    for (i, name) in ["Bas", "Haut gauche", "Haut droite"].iter().enumerate() {
        store.set(name, &scene(i as u32 + 1, 0, 0, 1.0, false)).unwrap();
    }
    // Mêmes fichiers que la version Python.
    let json = std::fs::read_to_string(dir.join("cameras.json")).unwrap();
    assert_eq!(json.trim(), "{\n  \"refs\": {\n    \"Bas\": \"ref-bas.png\",\n    \"Haut gauche\": \"ref-haut-gauche.png\",\n    \"Haut droite\": \"ref-haut-droite.png\"\n  }\n}");
    assert!(dir.join("cameras/ref-haut-gauche.png").is_file());
    // Au redémarrage, les noms sont toujours là.
    let store = RefStore::open(&dir);
    assert_eq!(store.names(), ["Bas", "Haut gauche", "Haut droite"]);
    // Caméras rebranchées sur d'autres ports, lumière différente, cible un peu bougée, fléchette et main en plus.
    let views = [features(&scene(3, 9, -6, 0.7, true)), features(&scene(1, -12, 5, 1.25, true)), features(&scene(2, 4, 10, 0.9, false))];
    let plugged: Vec<(String, &Features)> = views.iter().enumerate().map(|(i, f)| (format!("0-{i}"), f)).collect();
    let got = assign(&plugged, &store.features());
    let names: Vec<Option<&str>> = got.iter().map(|g| g.1.as_deref()).collect();
    assert_eq!(names, [Some("Haut droite"), Some("Bas"), Some("Haut gauche")], "{got:?}");
    assert!(got.iter().all(|g| g.2 >= MIN_SCORE));
    // Une caméra qui regarde ailleurs ne prend le nom de personne, et deux caméras n'ont jamais le même nom.
    let other = features(&scene(99, 0, 0, 1.0, false));
    let twin = features(&scene(1, 2, 2, 1.0, false));
    let got = assign(&[("a".into(), &other), ("b".into(), &views[1]), ("c".into(), &twin)], &store.features());
    assert_eq!(got[0].1, None, "{got:?}");
    assert_eq!(got.iter().filter(|g| g.1.as_deref() == Some("Bas")).count(), 1, "{got:?}");
    // Nom oublié.
    let mut store = store;
    store.remove("Bas").unwrap();
    assert_eq!(RefStore::open(&dir).names(), ["Haut gauche", "Haut droite"]);
    // Un fichier de réglages qui pointe hors du dossier est ignoré.
    std::fs::write(dir.join("cameras.json"), "{\"refs\": {\"X\": \"../cameras/ref-bas.png\", \"Haut gauche\": \"ref-haut-gauche.png\"}}").unwrap();
    assert_eq!(RefStore::open(&dir).names(), ["Haut gauche"]);
    let _ = std::fs::remove_dir_all(&dir);
}
