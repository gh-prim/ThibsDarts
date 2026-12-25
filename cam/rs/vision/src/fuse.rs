//! Position de la pointe à partir des observations de plusieurs caméras : `fuse()` du détecteur Python.
//!
//! Chaque caméra donne la pointe et la droite de la fléchette sur la cible. Les droites des
//! différentes caméras se croisent à la pointe : c'est plus précis que la pointe d'une seule caméra.

/// Une caméra est d'accord si sa pointe est à moins de ça (mm) du point trouvé.
pub const AGREE_MM: f64 = 40.0;
/// Pointe à plus de ça du point où les autres caméras concordent : caméra écartée.
pub const OUTLIER_MM: f64 = 80.0;
/// ... ou si sa droite passe à moins de ça (une caméra est précise de côté, pas en profondeur).
pub const LINE_MM: f64 = 8.0;

/// Observation d'une caméra, en mm sur la cible.
#[derive(Debug, Clone, PartialEq)]
pub struct Obs {
    /// Numéro de la caméra (au choix de l'appelant).
    pub cam: usize,
    pub tip: [f64; 2],
    pub dir: Option<[f64; 2]>,
    pub weight: f64,
    pub length: f64,
}

fn dist(a: [f64; 2], b: [f64; 2]) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

fn intersect(obs: &[&Obs]) -> [f64; 2] {
    if obs.len() == 1 {
        return obs[0].tip;
    }
    let solve = |tip_w: &[f64]| -> [f64; 2] {
        let (mut a, mut b) = ([[0f64; 2]; 2], [0f64; 2]);
        for o in obs {
            let Some(d) = o.dir else { continue };
            let p = [[(1.0 - d[0] * d[0]) * o.weight, (-d[0] * d[1]) * o.weight], [(-d[1] * d[0]) * o.weight, (1.0 - d[1] * d[1]) * o.weight]];
            for i in 0..2 {
                a[i][0] += p[i][0];
                a[i][1] += p[i][1];
                b[i] += p[i][0] * o.tip[0] + p[i][1] * o.tip[1];
            }
        }
        // Un peu de poids aux pointes : évite l'instabilité si les droites sont presque parallèles.
        let mut sum = 0.0;
        for (o, tw) in obs.iter().zip(tip_w) {
            sum += tw * o.weight;
        }
        a[0][0] += sum;
        a[1][1] += sum;
        for (o, tw) in obs.iter().zip(tip_w) {
            b[0] += tw * o.weight * o.tip[0];
            b[1] += tw * o.weight * o.tip[1];
        }
        let det = a[0][0] * a[1][1] - a[0][1] * a[1][0];
        [(b[0] * a[1][1] - b[1] * a[0][1]) / det, (a[0][0] * b[1] - a[1][0] * b[0]) / det]
    };
    // D'abord les droites seules, puis le petit poids des pointes, mais seulement pour les pointes
    // proches : une pointe aberrante (caméra qui voit la fléchette hors cible) ne doit pas tirer le résultat.
    let x = solve(&vec![1e-3; obs.len()]);
    let mut near: Vec<f64> = obs.iter().map(|o| if dist(o.tip, x) <= AGREE_MM { 0.05 } else { 0.0 }).collect();
    if near.iter().all(|&v| v == 0.0) {
        near.fill(0.05);
    }
    solve(&near)
}

/// Distance (mm) entre x et l'observation : à sa droite si elle en a une, sinon à sa pointe.
fn residual(x: [f64; 2], o: &Obs) -> f64 {
    let Some(d) = o.dir else { return dist(o.tip, x) };
    let v = [x[0] - o.tip[0], x[1] - o.tip[1]];
    let along = v[0] * d[0] + v[1] * d[1];
    (v[0] - along * d[0]).hypot(v[1] - along * d[1])
}

fn min_tip(x: [f64; 2], obs: &[&Obs]) -> f64 {
    obs.iter().map(|o| dist(o.tip, x)).fold(f64::MAX, f64::min)
}

/// Toutes les caméras collent : droite à moins de LINE_MM, et au moins une pointe à moins de AGREE_MM.
fn agree(x: [f64; 2], obs: &[&Obs]) -> bool {
    if !(min_tip(x, obs) <= AGREE_MM) {
        return false;
    }
    obs.len() == 1 || obs.iter().all(|o| residual(x, o) <= LINE_MM)
}

fn without<'a>(obs: &[&'a Obs], out: usize) -> Vec<&'a Obs> {
    obs.iter().enumerate().filter(|&(i, _)| i != out).map(|(_, o)| *o).collect()
}

/// 3 caméras ou plus : celle dont la pointe est très loin du point où les autres concordent
/// (pointes à moins de AGREE_MM) est écartée, même si sa droite passe pas loin.
fn drop_outlier(obs: Vec<&Obs>) -> Vec<&Obs> {
    if obs.len() < 3 {
        return obs;
    }
    let mut best: Option<(f64, Vec<&Obs>)> = None;
    for out in 0..obs.len() {
        let rest = without(&obs, out);
        let x = intersect(&rest);
        let spread = rest.iter().map(|o| dist(o.tip, x)).fold(f64::MIN, f64::max);
        let far = dist(obs[out].tip, x);
        if spread <= AGREE_MM && far > OUTLIER_MM && best.as_ref().is_none_or(|b| spread < b.0) {
            best = Some((spread, rest));
        }
    }
    best.map_or(obs, |b| b.1)
}

/// Au moins 2 caméras dont les droites et pointes concordent.
pub fn pair_agrees(obs: &[Obs]) -> bool {
    (0..obs.len()).any(|i| {
        (i + 1..obs.len()).any(|j| {
            let pair = [&obs[i], &obs[j]];
            agree(intersect(&pair), &pair)
        })
    })
}

/// Position de la pointe (mm) à partir des observations de plusieurs caméras (une au moins).
pub fn fuse(obs: &[Obs]) -> [f64; 2] {
    let obs = drop_outlier(obs.iter().collect());
    let x = intersect(&obs);
    if obs.len() == 1 || agree(x, &obs) {
        return x;
    }
    // Caméras en désaccord, 3 caméras : si 2 sont d'accord, on écarte la troisième.
    if obs.len() >= 3 {
        let mut best: Option<(f64, [f64; 2])> = None;
        for out in 0..obs.len() {
            let s = without(&obs, out);
            let x2 = intersect(&s);
            if agree(x2, &s) {
                let worst = s.iter().map(|o| residual(x2, o)).fold(f64::MIN, f64::max);
                if best.is_none_or(|b| worst < b.0) {
                    best = Some((worst, x2));
                }
            }
        }
        if let Some((_, x2)) = best {
            return x2;
        }
    }
    // Aucun accord net : l'intersection si une pointe la confirme, sinon la plus longue tache
    // (fléchette vue en entier) plutôt que de couper la poire en deux.
    if min_tip(x, &obs) <= AGREE_MM {
        return x;
    }
    let mut best = obs[0];
    for o in &obs[1..] {
        if o.length * o.weight > best.length * best.weight {
            best = o;
        }
    }
    best.tip
}
