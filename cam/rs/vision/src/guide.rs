//! Calibration guidée du vidéoprojecteur, pilotée depuis l'app iOS (Profil > Projecteur).
//! Reprise de `cam/projector/guide.py`, avec les mêmes actions, le même état et le même fichier.
//!
//! Un point de la cible à la fois : le projecteur montre une croix, on la fait glisser jusqu'aux
//! vrais fils, on valide. Homographie aux moindres carrés sur les points de la cible ; les anneaux
//! (double, triple, bord de cible, surround) donnent leur rayon réel par l'homographie inverse.

use crate::json::Json;

const DOUT: f64 = 170.0;
const CAL: [(f64, f64); 4] = [(0.0, DOUT), (DOUT, 0.0), (0.0, -DOUT), (-DOUT, 0.0)];
const ORDER: [u32; 20] = [20, 1, 18, 4, 13, 6, 10, 15, 2, 17, 3, 19, 7, 16, 8, 11, 14, 9, 12, 5];
const DEF_PROJ: (f64, f64, f64) = (-700.0, -530.0, 1550.0);

/// Anneaux mesurés : clé, rayon officiel (mm), nom, aide.
const RINGS: [(&str, f64, &str, &str); 5] = [
    ("dIn", 162.0, "Double, fil intérieur", "Bord intérieur de la bande des doubles"),
    ("tOut", 107.0, "Triple, fil extérieur", "Bord extérieur de la bande des triples"),
    ("tIn", 99.0, "Triple, fil intérieur", "Bord intérieur de la bande des triples"),
    ("board", 225.5, "Bord de la cible", "Limite entre la cible noire et le surround gris"),
    ("sur", 380.0, "Bord du surround", "Bord extérieur du surround gris"),
];

/// Écart de numéros au-delà duquel un « set » plus ancien est pris pour un écran rouvert.
const SEQ_WINDOW: i64 = 20;

fn ring_name(key: &str) -> &'static str {
    RINGS.iter().find(|r| r.0 == key).map_or("", |r| r.2)
}

/// Un point à régler.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub id: String,
    /// Anneau mesuré par ce point, ou `None` pour un point de la cible (qui fixe l'homographie).
    pub ring: Option<&'static str>,
    pub mm: (f64, f64),
    pub place: String,
    pub hint: &'static str,
}

/// Les points dans l'ordre du réglage : 8 croisements du double, le bull, puis les anneaux.
pub fn targets() -> Vec<Target> {
    let mut out = Vec::new();
    for i in [0usize, 5, 10, 15, 2, 7, 12, 17] {
        let a = (i as f64 * 18.0 + 9.0).to_radians();
        let (n0, n1) = (ORDER[i], ORDER[(i + 1) % 20]);
        out.push(Target {
            id: format!("{n0}-{n1}"),
            ring: None,
            mm: (a.sin() * DOUT, a.cos() * DOUT),
            place: format!("Entre le {n0} et le {n1}"),
            hint: "Croix sur le croisement du fil extérieur du double et du fil de séparation",
        });
    }
    out.push(Target { id: "bull".into(), ring: None, mm: (0.0, 0.0), place: "Centre du bull".into(), hint: "Croix au centre du 50" });
    let faces: [(&str, &[u32]); 5] = [("dIn", &[20, 3]), ("tOut", &[6, 11]), ("tIn", &[20, 3]), ("board", &[20, 6, 3, 11]), ("sur", &[20, 6, 3, 11])];
    for (ring, nums) in faces {
        let (key, radius, name, hint) = *RINGS.iter().find(|r| r.0 == ring).unwrap();
        for &n in nums {
            let a = (ORDER.iter().position(|&o| o == n).unwrap() as f64 * 18.0).to_radians();
            out.push(Target { id: format!("{ring}-{n}"), ring: Some(key), mm: (a.sin() * radius, a.cos() * radius), place: format!("{name}, face au {n}"), hint });
        }
    }
    out
}

/// Homographie aux moindres carrés (4 points ou plus), en coordonnées normalisées.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Model {
    h: [f64; 8],
    sx: f64,
    sd: f64,
    mx: f64,
    my: f64,
}

impl Model {
    #[allow(clippy::needless_range_loop)]
    pub fn fit(src: &[(f64, f64)], dst: &[(f64, f64)]) -> Model {
        let n = src.len().min(dst.len()).max(1) as f64;
        let mx = dst.iter().map(|p| p.0).sum::<f64>() / n;
        let my = dst.iter().map(|p| p.1).sum::<f64>() / n;
        let spread = (dst.iter().map(|p| (p.0 - mx).powi(2) + (p.1 - my).powi(2)).sum::<f64>() / n).sqrt();
        let sd = 1.0 / if spread == 0.0 { 1.0 } else { spread };
        let scale = src.iter().map(|p| p.0.abs() + p.1.abs()).sum::<f64>() / (2.0 * n);
        let sx = 1.0 / if scale == 0.0 { 1.0 } else { scale };
        let mut m = [[0.0f64; 9]; 8];
        for (&(sx0, sy0), &(u0, v0)) in src.iter().zip(dst) {
            let (x, y, u, v) = (sx0 * sx, sy0 * sx, (u0 - mx) * sd, (v0 - my) * sd);
            for r in [[x, y, 1.0, 0.0, 0.0, 0.0, -u * x, -u * y, u], [0.0, 0.0, 0.0, x, y, 1.0, -v * x, -v * y, v]] {
                for a in 0..8 {
                    for b in 0..9 {
                        m[a][b] += r[a] * r[b];
                    }
                }
            }
        }
        for c in 0..8 {
            // Premier plus grand pivot, comme `max()` de Python.
            let mut p = c;
            for r in c + 1..8 {
                if m[r][c].abs() > m[p][c].abs() {
                    p = r;
                }
            }
            m.swap(c, p);
            for r in 0..8 {
                if r != c && m[c][c] != 0.0 {
                    let f = m[r][c] / m[c][c];
                    for k in c..9 {
                        m[r][k] -= f * m[c][k];
                    }
                }
            }
        }
        let mut h = [0.0; 8];
        for (i, v) in h.iter_mut().enumerate() {
            *v = if m[i][i] != 0.0 { m[i][8] / m[i][i] } else { 0.0 };
        }
        Model { h, sx, sd, mx, my }
    }

    pub fn apply(&self, p: (f64, f64)) -> (f64, f64) {
        let (h, x, y) = (&self.h, p.0 * self.sx, p.1 * self.sx);
        let w = h[6] * x + h[7] * y + 1.0;
        ((h[0] * x + h[1] * y + h[2]) / w / self.sd + self.mx, (h[3] * x + h[4] * y + h[5]) / w / self.sd + self.my)
    }
}

/// Ce dont la calibration guidée a besoin autour d'elle : l'écran, la page projetée, le fichier.
pub trait Host {
    /// Taille de l'image projetée, en pixels.
    fn screen(&self) -> (f64, f64);
    /// Message pour la page projetée (pointeur, calibration).
    fn send(&self, kind: &str, data: Json);
    fn load(&self) -> Option<Json>;
    fn save(&self, data: &Json);
}

/// Arrondi à un chiffre après la virgule, comme `round(v, 1)` de Python (sur la valeur exacte du nombre).
fn round1(v: f64) -> f64 {
    format!("{v:.1}").parse().unwrap_or(v)
}

fn pt(p: (f64, f64)) -> Json {
    Json::Arr(vec![Json::Num(p.0), Json::Num(p.1)])
}

fn obj(v: Vec<(&str, Json)>) -> Json {
    Json::Obj(v.into_iter().map(|(k, e)| (k.to_string(), e)).collect())
}

fn text(v: &str) -> Json {
    Json::Str(v.into())
}

fn pair_of(j: &Json) -> Option<(f64, f64)> {
    match j.arr()? {
        [a, b] => Some((a.num()?, b.num()?)),
        _ => None,
    }
}

/// Un calibrage à la fois : l'iPhone envoie des actions et lit l'état.
pub struct Guide {
    targets: Vec<Target>,
    tab: &'static str,
    cur: usize,
    ptr: (f64, f64),
    /// Points validés, dans l'ordre où ils l'ont été : identifiant, pixel visé.
    pairs: Vec<(String, (f64, f64))>,
    skipped: Vec<String>,
    base: Option<Vec<(f64, f64)>>,
    proj: Json,
    loaded: bool,
    seq: i64,
}

impl Default for Guide {
    fn default() -> Self {
        Self::new()
    }
}

impl Guide {
    pub fn new() -> Self {
        Self {
            targets: targets(),
            tab: "frame",
            cur: 0,
            ptr: (640.0, 360.0),
            pairs: Vec::new(),
            skipped: Vec::new(),
            base: None,
            proj: Self::default_projector(),
            loaded: false,
            seq: 0,
        }
    }

    fn default_projector() -> Json {
        obj(vec![("x", Json::Num(DEF_PROJ.0)), ("y", Json::Num(DEF_PROJ.1)), ("z", Json::Num(DEF_PROJ.2))])
    }

    fn target(&self, id: &str) -> Option<&Target> {
        self.targets.iter().find(|t| t.id == id)
    }

    fn px(&self, id: &str) -> Option<(f64, f64)> {
        self.pairs.iter().find(|p| p.0 == id).map(|p| p.1)
    }

    /// Points de la cible validés (pas les anneaux) : position sur la cible, pixel visé.
    fn fixed(&self) -> Vec<((f64, f64), (f64, f64))> {
        self.pairs.iter().filter_map(|(id, px)| self.target(id).filter(|t| t.ring.is_none()).map(|t| (t.mm, *px))).collect()
    }

    fn default_points(&self, host: &dyn Host) -> Vec<(f64, f64)> {
        let ((w, h), s) = (host.screen(), 514.0 / 451.0);
        CAL.iter().map(|&(x, y)| (w / 2.0 + x * s, h / 2.0 - y * s)).collect()
    }

    fn model(&self, host: &dyn Host) -> Model {
        let fixed = self.fixed();
        if fixed.len() >= 4 {
            let (mm, px): (Vec<_>, Vec<_>) = fixed.into_iter().unzip();
            return Model::fit(&mm, &px);
        }
        Model::fit(&CAL, &self.base.clone().unwrap_or_else(|| self.default_points(host)))
    }

    /// Rayons réels des anneaux mesurés (mm), dans l'ordre où ils ont été relevés.
    fn rings(&self) -> Vec<(&'static str, f64)> {
        let fixed = self.fixed();
        if fixed.len() < 4 {
            return Vec::new();
        }
        let (mm, px): (Vec<_>, Vec<_>) = fixed.into_iter().map(|(mm, px)| (mm, (px.0 / 4.0, px.1 / 4.0))).unzip();
        let inv = Model::fit(&px, &mm);
        let mut acc: Vec<(&'static str, Vec<f64>)> = Vec::new();
        for (id, px) in &self.pairs {
            let Some(ring) = self.target(id).and_then(|t| t.ring) else { continue };
            let (x, y) = inv.apply((px.0 / 4.0, px.1 / 4.0));
            match acc.iter_mut().find(|a| a.0 == ring) {
                Some(a) => a.1.push(x.hypot(y)),
                None => acc.push((ring, vec![x.hypot(y)])),
            }
        }
        acc.into_iter().map(|(k, v)| (k, round1(v.iter().sum::<f64>() / v.len() as f64))).collect()
    }

    fn done_except(&self, id: &str) -> Json {
        Json::Arr(self.pairs.iter().filter(|p| p.0 != id).map(|p| pt(p.1)).collect())
    }

    fn pointer(&self, host: &dyn Host) {
        match self.tab {
            "frame" => host.send("pointer", obj(vec![("grid", Json::Bool(true))])),
            "points" => host.send(
                "pointer",
                obj(vec![("x", Json::Num(self.ptr.0)), ("y", Json::Num(self.ptr.1)), ("done", self.done_except(&self.targets[self.cur].id))]),
            ),
            _ => host.send("pointer", obj(vec![("off", Json::Bool(true))])),
        }
    }

    /// Enregistre la calibration et l'envoie à la page projetée (avec ou sans la mire).
    fn store(&mut self, host: &dyn Host, pattern: bool) {
        let m = self.model(host);
        let points: Vec<(f64, f64)> = CAL.iter().map(|&p| m.apply(p)).collect();
        let pairs = self
            .pairs
            .iter()
            .map(|(id, px)| obj(vec![("id", text(id)), ("mm", pt(self.target(id).map_or((0.0, 0.0), |t| t.mm))), ("px", pt(*px))]))
            .collect();
        let rings = Json::Obj(self.rings().into_iter().map(|(k, v)| (k.to_string(), Json::Num(v))).collect());
        let data = |pattern: bool| {
            obj(vec![
                ("points", Json::Arr(points.iter().map(|&p| pt(p)).collect())),
                ("pattern", Json::Bool(pattern)),
                ("projector", self.proj.clone()),
                ("pairs", Json::Arr(Vec::clone(&pairs))),
                ("rings", rings.clone()),
            ])
        };
        host.save(&data(false));
        host.send("calib", data(pattern));
        self.base = Some(points);
    }

    fn goto(&mut self, host: &dyn Host, i: i64) {
        self.cur = i.clamp(0, self.targets.len() as i64 - 1) as usize;
        let t = &self.targets[self.cur];
        self.ptr = self.px(&t.id).unwrap_or_else(|| self.model(host).apply(t.mm));
    }

    fn first_missing(&self) -> usize {
        self.targets.iter().position(|t| self.px(&t.id).is_none()).unwrap_or(0)
    }

    fn ensure(&mut self, host: &dyn Host) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let d = host.load().unwrap_or(Json::Null);
        if let Some(points) = d.get("points").and_then(Json::arr).filter(|p| !p.is_empty()) {
            self.base = points.iter().map(pair_of).collect();
        }
        if let Some(p @ Json::Obj(_)) = d.get("projector") {
            self.proj = p.clone();
        }
        for p in d.get("pairs").and_then(Json::arr).unwrap_or(&[]) {
            let id = match p.get("id") {
                Some(Json::Str(id)) => id.clone(),
                _ => continue,
            };
            let (true, Some(px)) = (self.target(&id).is_some(), p.get("px").and_then(pair_of)) else { continue };
            match self.pairs.iter_mut().find(|q| q.0 == id) {
                Some(q) => q.1 = px,
                None => self.pairs.push((id, px)),
            }
        }
        self.goto(host, self.first_missing() as i64);
    }

    pub fn state(&mut self, host: &dyn Host) -> Json {
        self.ensure(host);
        self.state_now(host)
    }

    fn state_now(&self, host: &dyn Host) -> Json {
        let t = &self.targets[self.cur];
        let fixed = self.fixed();
        let error = if fixed.len() >= 5 {
            let m = self.model(host);
            let e: Vec<f64> = fixed.iter().map(|&(mm, px)| (m.apply(mm).0 - px.0).hypot(m.apply(mm).1 - px.1)).collect();
            obj(vec![("mean", Json::Num(round1(e.iter().sum::<f64>() / e.len() as f64))), ("max", Json::Num(round1(e.iter().cloned().fold(0.0, f64::max))))])
        } else {
            Json::Null
        };
        let mut skipped = self.skipped.clone();
        skipped.sort();
        let status = |t: &Target| if self.px(&t.id).is_some() { "done" } else if self.skipped.contains(&t.id) { "skip" } else { "" };
        obj(vec![
            ("tab", text(self.tab)),
            ("index", Json::Num(self.cur as f64)),
            ("count", Json::Num(self.targets.len() as f64)),
            ("ptr", pt((round1(self.ptr.0), round1(self.ptr.1)))),
            (
                "target",
                obj(vec![("id", text(&t.id)), ("where", text(&t.place)), ("hint", text(t.hint)), ("mm", pt(t.mm)), ("ring", t.ring.map_or(Json::Null, text))]),
            ),
            ("done", Json::Arr(self.pairs.iter().map(|p| text(&p.0)).collect())),
            ("skipped", Json::Arr(skipped.iter().map(|s| text(s)).collect())),
            ("fixed", Json::Num(fixed.len() as f64)),
            ("status", Json::Arr(self.targets.iter().map(|t| text(status(t))).collect())),
            ("error", error),
            ("rings", Json::Obj(self.rings().into_iter().map(|(k, v)| (ring_name(k).to_string(), Json::Num(v))).collect())),
        ])
    }

    /// Une action de l'iPhone. Rend le nouvel état.
    pub fn action(&mut self, host: &dyn Host, b: &Json) -> Json {
        self.ensure(host);
        let num = |k: &str| b.get(k).and_then(Json::num).unwrap_or(0.0);
        let action = match b.get("action") {
            Some(Json::Str(a)) => a.as_str(),
            _ => "",
        };
        let mut msg = None;
        if action != "set" {
            self.seq = 0; // nouvel écran ou nouvelle étape : la numérotation repart de zéro
        }
        let (w, h) = host.screen();
        match action {
            "tab" => {
                let tab = match b.get("tab") {
                    Some(Json::Str(t)) => ["frame", "points", "check"].into_iter().find(|k| k == t),
                    _ => None,
                };
                if let Some(tab) = tab {
                    self.tab = tab;
                    if tab == "points" {
                        self.goto(host, self.cur as i64);
                    }
                    if tab == "check" {
                        self.store(host, true);
                    }
                }
            }
            "move" => self.ptr = ((self.ptr.0 + num("dx")).clamp(0.0, w), (self.ptr.1 + num("dy")).clamp(0.0, h)),
            "set" => {
                // Position absolue envoyée en continu par l'iPhone ; une requête plus ancienne arrivée
                // en retard est ignorée (numéro de séquence). L'iPhone envoie au plus 3 requêtes à la fois :
                // un numéro bien plus petit vient d'un écran rouvert, qui repart de 1, et il est accepté.
                let seq = num("seq") as i64;
                if seq != 0 && seq < self.seq && seq >= self.seq - SEQ_WINDOW {
                    return obj(vec![("ptr", pt(self.ptr)), ("seq", Json::Num(self.seq as f64))]);
                }
                self.seq = seq;
                self.ptr = (num("x").clamp(0.0, w), num("y").clamp(0.0, h));
                host.send("pointer", obj(vec![("x", Json::Num(self.ptr.0)), ("y", Json::Num(self.ptr.1)), ("done", self.done_except(&self.targets[self.cur].id))]));
                return obj(vec![("ptr", pt(self.ptr)), ("seq", Json::Num(seq as f64))]);
            }
            "goto" => self.goto(host, num("index") as i64),
            "ok" => {
                let t = self.targets[self.cur].clone();
                if t.ring.is_some() && self.fixed().len() < 4 {
                    msg = Some("4 points de la cible avant les anneaux");
                } else if !(0.5 < self.ptr.0 && self.ptr.0 < w - 0.5 && 0.5 < self.ptr.1 && self.ptr.1 < h - 0.5) {
                    msg = Some("Point hors de l'image : passe-le");
                } else {
                    match self.pairs.iter_mut().find(|p| p.0 == t.id) {
                        Some(p) => p.1 = self.ptr,
                        None => self.pairs.push((t.id.clone(), self.ptr)),
                    }
                    self.skipped.retain(|s| *s != t.id);
                    msg = self.next(host);
                }
            }
            "skip" => {
                let id = self.targets[self.cur].id.clone();
                self.pairs.retain(|p| p.0 != id);
                if !self.skipped.contains(&id) {
                    self.skipped.push(id);
                }
                msg = self.next(host);
            }
            "redo" => {
                self.pairs.clear();
                self.skipped.clear();
                self.tab = "points";
                self.goto(host, 0);
            }
            "reset" => {
                self.pairs.clear();
                self.skipped.clear();
                self.base = None;
                self.proj = Self::default_projector();
                self.store(host, self.tab == "check");
                self.goto(host, 0);
            }
            "leave" => {
                // Fin de calibration : on enregistre et on quitte la mire pour revenir au jeu.
                self.tab = "check";
                host.send("pointer", obj(vec![("off", Json::Bool(true))]));
                self.store(host, false);
                return self.state_now(host);
            }
            _ => {}
        }
        self.pointer(host);
        let mut state = self.state_now(host);
        if let (Some(m), Json::Obj(o)) = (msg, &mut state) {
            o.push(("message".into(), text(m)));
        }
        state
    }

    /// Après un point validé ou passé : le suivant à faire, ou la vérification quand tout est fait.
    fn next(&mut self, host: &dyn Host) -> Option<&'static str> {
        let enough = self.fixed().len() >= 4;
        if enough {
            self.store(host, false);
        }
        let todo = (self.cur + 1..self.targets.len()).find(|&i| {
            let id = &self.targets[i].id;
            self.px(id).is_none() && !self.skipped.contains(id)
        });
        if let Some(i) = todo {
            self.goto(host, i as i64);
            return None;
        }
        if enough {
            self.tab = "check";
            self.store(host, true);
            return None;
        }
        self.goto(host, self.first_missing() as i64);
        Some("4 points minimum")
    }
}
