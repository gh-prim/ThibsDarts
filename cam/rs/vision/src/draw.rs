//! Repères dessinés sur une image : la cible calibrée (pour vérifier une calibration) et ce que
//! chaque caméra a vu d'une fléchette (écran Corriger du hub). Dessiné à la demande, jamais
//! pendant le jeu.

use crate::board::SECTORS;
use crate::calibrate::Calibrated;
use crate::json::Json;
use crate::Gray;

/// Image couleur : octets rouge, vert, bleu à la suite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rgb {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

pub type Color = [u8; 3];
pub const YELLOW: Color = [255, 255, 0];
pub const MAGENTA: Color = [255, 0, 255];
pub const RED: Color = [255, 0, 0];
pub const WHITE: Color = [255, 255, 255];
/// Jaune orangé de la cible sur les images des traces.
pub const AMBER: Color = [255, 200, 0];
/// Une couleur par caméra, la même que sur le hub.
pub fn cam_color(name: &str) -> Color {
    match name {
        "Bas" => [40, 200, 255],
        "Haut gauche" => [255, 80, 200],
        "Haut droite" => [80, 220, 80],
        _ => [180, 180, 180],
    }
}

// Chiffres 5 x 7, une ligne par octet (bit de poids fort à gauche sur 5 bits).
const DIGITS: [[u8; 7]; 10] = [
    [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
    [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
    [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
    [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
    [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
    [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
    [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
    [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
    [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
    [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
];

impl Rgb {
    pub fn from_gray(g: &Gray) -> Self {
        Self { width: g.width, height: g.height, data: g.data.iter().flat_map(|&v| [v, v, v]).collect() }
    }

    pub fn set(&mut self, x: i64, y: i64, c: Color) {
        if x >= 0 && y >= 0 && (x as usize) < self.width && (y as usize) < self.height {
            let i = (y as usize * self.width + x as usize) * 3;
            self.data[i..i + 3].copy_from_slice(&c);
        }
    }

    fn dot(&mut self, x: i64, y: i64, thick: i64, c: Color) {
        let (a, b) = (-(thick - 1) / 2, thick / 2);
        for dy in a..=b {
            for dx in a..=b {
                self.set(x + dx, y + dy, c);
            }
        }
    }

    /// Trait de `thick` pixels d'épaisseur. Les bouts hors de l'image sont ignorés.
    pub fn line(&mut self, p: [f64; 2], q: [f64; 2], c: Color, thick: i64) {
        if !(p[0].is_finite() && p[1].is_finite() && q[0].is_finite() && q[1].is_finite()) {
            return;
        }
        let far = (self.width + self.height) as f64 * 4.0;
        if [p[0], p[1], q[0], q[1]].iter().any(|v| v.abs() > far) {
            return;
        }
        let steps = (q[0] - p[0]).abs().max((q[1] - p[1]).abs()).ceil().max(1.0) as i64;
        for i in 0..=steps {
            let t = i as f64 / steps as f64;
            self.dot((p[0] + (q[0] - p[0]) * t).round() as i64, (p[1] + (q[1] - p[1]) * t).round() as i64, thick, c);
        }
    }

    pub fn circle(&mut self, center: [f64; 2], radius: f64, c: Color, thick: i64) {
        let n = (radius * 8.0).max(16.0) as usize;
        let at = |i: usize| {
            let a = i as f64 / n as f64 * std::f64::consts::TAU;
            [center[0] + radius * a.cos(), center[1] + radius * a.sin()]
        };
        for i in 0..n {
            self.line(at(i), at(i + 1), c, thick);
        }
    }

    /// Croix droite (`tilted` : en X) de `size` pixels de large.
    pub fn marker(&mut self, p: [f64; 2], c: Color, size: f64, tilted: bool) {
        let h = size / 2.0;
        if tilted {
            self.line([p[0] - h, p[1] - h], [p[0] + h, p[1] + h], c, 2);
            self.line([p[0] - h, p[1] + h], [p[0] + h, p[1] - h], c, 2);
        } else {
            self.line([p[0] - h, p[1]], [p[0] + h, p[1]], c, 2);
            self.line([p[0], p[1] - h], [p[0], p[1] + h], c, 2);
        }
    }

    /// Nombre écrit en petits chiffres, coin haut gauche en (x, y).
    pub fn number(&mut self, n: u32, x: i64, y: i64, c: Color) {
        for (k, ch) in n.to_string().bytes().enumerate() {
            let glyph = DIGITS[(ch - b'0') as usize];
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..5 {
                    if bits & (0x10 >> col) != 0 {
                        // Chiffres doublés : 10 x 14 pixels, lisibles sur une image 720p.
                        let (px, py) = (x + (k as i64 * 6 + col) * 2, y + row as i64 * 2);
                        self.dot(px, py, 2, c);
                    }
                }
            }
        }
    }

    /// Partie de l'image (rognée aux bords), agrandie `scale` fois sans lissage.
    pub fn zoom(&self, x0: usize, y0: usize, w: usize, h: usize, scale: usize) -> Rgb {
        let mut out = Rgb { width: w * scale, height: h * scale, data: Vec::with_capacity(w * h * scale * scale * 3) };
        for y in 0..h * scale {
            for x in 0..w * scale {
                let i = ((y0 + y / scale).min(self.height - 1) * self.width + (x0 + x / scale).min(self.width - 1)) * 3;
                out.data.extend_from_slice(&self.data[i..i + 3]);
            }
        }
        out
    }

    pub fn to_jpeg(&self, quality: u8) -> Vec<u8> {
        let mut out = Vec::new();
        dartjpeg::encode_rgb(&self.data, self.width, self.height, quality, &mut out);
        out
    }
}

/// Dessine les anneaux et les secteurs de la cible vus par la caméra. `points` : aussi les points cliqués.
pub fn draw_board(img: &mut Rgb, cal: &Calibrated, color: Color, points: bool) {
    let at = |r: f64, a: f64| cal.cal.to_image([r * a.sin(), -r * a.cos()]);
    for r in cal.rings.radii() {
        for i in 0..120 {
            let (a, b) = (i as f64 / 119.0 * std::f64::consts::TAU, (i + 1) as f64 / 119.0 * std::f64::consts::TAU);
            img.line(at(r, a), at(r, b), color, 1);
        }
    }
    for (i, &sector) in SECTORS.iter().enumerate() {
        let a = (i as f64 * 18.0 + 9.0).to_radians();
        img.line(at(15.9, a), at(170.0, a), color, 1);
        let t = at(190.0, (i as f64 * 18.0).to_radians());
        if t[0].is_finite() && t[1].is_finite() && t[0].abs() < 1e6 && t[1].abs() < 1e6 {
            img.number(sector, t[0] as i64 - 10, t[1] as i64 - 7, color);
        }
    }
    if points {
        for p in &cal.points {
            img.circle([p[0].floor(), p[1].floor()], 5.0, MAGENTA, 2);
        }
    }
}

fn pair(j: Option<&Json>) -> Option<[f64; 2]> {
    let a = j?.arr()?;
    Some([a.first()?.num()?, a.get(1)?.num()?])
}

/// Image d'une caméra pour une fléchette, avec ses repères : la cible, la tache retenue, l'axe et
/// la pointe vus par cette caméra, les pointes vues par les autres et le point retenu.
/// `trace` : le contenu de trace.json ; `mask` : le masque de la tache (boîte englobante).
/// `zoom` : seulement le quart de l'image autour de la pointe, agrandi 3 fois.
pub fn trace_image(gray: &Gray, trace: &Json, cam: &str, cal: Option<&Calibrated>, mask: Option<&Gray>, overlay: bool, zoom: bool) -> Option<Rgb> {
    let cams = trace.get("cams")?.obj()?;
    let c = &cams.iter().find(|(n, _)| n == cam)?.1;
    let seen = c.get("seen") == Some(&Json::Bool(true));
    let mut img = Rgb::from_gray(gray);
    let mut focus = None;
    if overlay {
        if let Some(cal) = cal {
            draw_board(&mut img, cal, AMBER, false);
        }
        if seen {
            let bbox: Vec<usize> = c.get("bbox").and_then(Json::arr).unwrap_or(&[]).iter().filter_map(|v| v.num().map(|n| n as usize)).collect();
            if let (Some(mask), &[x, y, w, h]) = (mask, &bbox[..]) {
                if (mask.width, mask.height) == (w, h) && x + w <= img.width && y + h <= img.height {
                    // Tache retenue : teintée en orange.
                    for my in 0..h {
                        for mx in 0..w {
                            if mask.data[my * w + mx] > 0 {
                                let i = ((y + my) * img.width + x + mx) * 3;
                                for (k, tint) in [255.0, 120.0, 0.0].iter().enumerate() {
                                    img.data[i + k] = (img.data[i + k] as f64 * 0.45 + tint * 0.55) as u8;
                                }
                            }
                        }
                    }
                }
            }
            if let (Some(tip), Some(tail)) = (pair(c.get("tip_img")), pair(c.get("tail_img"))) {
                let (tip, tail) = ([tip[0].trunc(), tip[1].trunc()], [tail[0].trunc(), tail[1].trunc()]);
                img.line(tip, tail, cam_color(cam), 2);
                img.circle(tip, 6.0, RED, 2);
                focus = pair(c.get("tip_img"));
            }
        }
        if let Some(cal) = cal {
            // Pointes vues par les autres caméras et point retenu, ramenés dans cette image.
            for (other, oc) in cams {
                if other != cam && oc.get("seen") == Some(&Json::Bool(true)) {
                    if let Some(tip) = pair(oc.get("tip")) {
                        img.marker(cal.cal.to_image(tip), cam_color(other), 14.0, true);
                    }
                }
            }
            if let (Some(x), Some(y)) = (trace.get("x").and_then(Json::num), trace.get("y").and_then(Json::num)) {
                let p = cal.cal.to_image([x, y]);
                img.marker(p, WHITE, 22.0, false);
                focus = focus.or(Some(p));
            }
        }
    } else if seen {
        focus = pair(c.get("tip_img"));
    }
    if zoom {
        let (w, h) = (img.width, img.height);
        let (cw, ch) = (w / 4, h / 4);
        let f = focus.filter(|f| f[0].is_finite() && f[1].is_finite()).unwrap_or([w as f64 / 2.0, h as f64 / 2.0]);
        let x0 = (f[0] - cw as f64 / 2.0).clamp(0.0, (w - cw) as f64) as usize;
        let y0 = (f[1] - ch as f64 / 2.0).clamp(0.0, (h - ch) as f64) as usize;
        img = img.zoom(x0, y0, cw, ch, 3);
    }
    Some(img)
}
