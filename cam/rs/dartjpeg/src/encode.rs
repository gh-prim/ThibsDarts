//! Écriture de JPEG baseline, pour ce que le service garde ou montre : traces des fléchettes,
//! captures du mode Debug, images avec la cible dessinée. Jamais utilisé pendant la détection,
//! donc écrit pour être simple et juste plutôt que rapide.
//!
//! Tables de quantification et de Huffman de la norme, qualité réglée comme libjpeg (1 à 100).

use crate::huffman::{AC_CHROMA_COUNTS, AC_CHROMA_SYMS, AC_LUMA_COUNTS, AC_LUMA_SYMS, DC_CHROMA, DC_LUMA};
use crate::ZIGZAG;

const Q_LUMA: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17, 22, 29, 51, 87, 80, 62, 18, 22,
    37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];
const Q_CHROMA: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99, 47, 66, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

/// Table de quantification pour cette qualité (ordre naturel), comme `jpeg_set_quality`.
fn quant(base: &[u8; 64], quality: u8) -> [u8; 64] {
    let q = quality.clamp(1, 100) as u32;
    let scale = if q < 50 { 5000 / q } else { 200 - 2 * q };
    let mut t = [0u8; 64];
    for (o, &b) in t.iter_mut().zip(base) {
        *o = ((b as u32 * scale + 50) / 100).clamp(1, 255) as u8;
    }
    t
}

/// Codes de Huffman par symbole : (code, longueur).
fn codes(counts: &[u8; 16], syms: &[u8]) -> [(u16, u8); 256] {
    let mut t = [(0u16, 0u8); 256];
    let (mut code, mut k) = (0u16, 0);
    for (len, &n) in counts.iter().enumerate() {
        for _ in 0..n {
            t[syms[k] as usize] = (code, len as u8 + 1);
            code += 1;
            k += 1;
        }
        code <<= 1;
    }
    t
}

struct Writer<'a> {
    out: &'a mut Vec<u8>,
    acc: u32,
    n: u32,
}

impl Writer<'_> {
    fn put(&mut self, code: u32, len: u32) {
        self.acc = (self.acc << len) | (code & ((1 << len) - 1));
        self.n += len;
        while self.n >= 8 {
            let b = (self.acc >> (self.n - 8)) as u8;
            self.out.push(b);
            if b == 0xFF {
                self.out.push(0);
            }
            self.n -= 8;
        }
    }

    fn flush(&mut self) {
        if self.n > 0 {
            let pad = 8 - self.n;
            self.put((1 << pad) - 1, pad);
        }
    }
}

/// Transformée en cosinus directe d'un bloc 8x8 (valeurs centrées sur 0).
fn fdct(block: &mut [f32; 64]) {
    // c[u][x] = a(u) cos((2x + 1) u pi / 16) / 2
    static COS: std::sync::OnceLock<[[f32; 8]; 8]> = std::sync::OnceLock::new();
    let c = COS.get_or_init(|| {
        let mut c = [[0f32; 8]; 8];
        for (u, row) in c.iter_mut().enumerate() {
            let a = if u == 0 { (0.5f64).sqrt() } else { 1.0 };
            for (x, v) in row.iter_mut().enumerate() {
                *v = (a * ((2 * x + 1) as f64 * u as f64 * std::f64::consts::PI / 16.0).cos() / 2.0) as f32;
            }
        }
        c
    });
    let mut tmp = [0f32; 64];
    for y in 0..8 {
        for u in 0..8 {
            tmp[y * 8 + u] = (0..8).map(|x| block[y * 8 + x] * c[u][x]).sum();
        }
    }
    for u in 0..8 {
        for v in 0..8 {
            block[v * 8 + u] = (0..8).map(|y| tmp[y * 8 + u] * c[v][y]).sum();
        }
    }
}

fn magnitude(v: i32) -> (u32, u32) {
    let a = v.unsigned_abs();
    let size = 32 - a.leading_zeros();
    let bits = if v < 0 { (v - 1) as u32 } else { v as u32 };
    (size, bits)
}

struct Component {
    quant: [u8; 64],
    dc: [(u16, u8); 256],
    ac: [(u16, u8); 256],
    pred: i32,
}

fn encode_block(w: &mut Writer, block: &mut [f32; 64], c: &mut Component) {
    fdct(block);
    let mut q = [0i32; 64];
    for k in 0..64 {
        let z = ZIGZAG[k] as usize;
        q[k] = (block[z] / c.quant[z] as f32).round() as i32;
    }
    let (size, bits) = magnitude(q[0] - c.pred);
    c.pred = q[0];
    let (code, len) = c.dc[size as usize];
    w.put(code as u32, len as u32);
    if size > 0 {
        w.put(bits, size);
    }
    let mut run = 0;
    for &v in &q[1..] {
        if v == 0 {
            run += 1;
            continue;
        }
        while run > 15 {
            let (code, len) = c.ac[0xF0];
            w.put(code as u32, len as u32);
            run -= 16;
        }
        let (size, bits) = magnitude(v);
        let (code, len) = c.ac[(run << 4) | size as usize];
        w.put(code as u32, len as u32);
        w.put(bits, size);
        run = 0;
    }
    if run > 0 {
        let (code, len) = c.ac[0];
        w.put(code as u32, len as u32);
    }
}

fn segment(out: &mut Vec<u8>, marker: u8, body: &[u8]) {
    out.extend_from_slice(&[0xFF, marker]);
    out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(body);
}

/// `planes` : 1 (gris) ou 3 (Y, Cb, Cr) plans de `width` x `height` octets, sans sous-échantillonnage.
fn encode(planes: &[&[u8]], width: usize, height: usize, quality: u8, out: &mut Vec<u8>) {
    assert!(width > 0 && height > 0 && width < 65536 && height < 65536, "taille d'image");
    assert!(planes.iter().all(|p| p.len() == width * height), "plan de la mauvaise taille");
    out.clear();
    out.extend_from_slice(&[0xFF, 0xD8]);
    segment(out, 0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
    let tables = [quant(&Q_LUMA, quality), quant(&Q_CHROMA, quality)];
    let color = planes.len() == 3;
    for (id, t) in tables.iter().enumerate().take(if color { 2 } else { 1 }) {
        let mut b = vec![id as u8];
        b.extend(ZIGZAG.iter().map(|&z| t[z as usize]));
        segment(out, 0xDB, &b);
    }
    let mut sof = vec![8];
    sof.extend_from_slice(&(height as u16).to_be_bytes());
    sof.extend_from_slice(&(width as u16).to_be_bytes());
    sof.push(planes.len() as u8);
    for i in 0..planes.len() {
        sof.extend_from_slice(&[i as u8 + 1, 0x11, (i > 0) as u8]);
    }
    segment(out, 0xC0, &sof);
    let huff: [(u8, &[u8; 16], &[u8]); 4] = [
        (0x00, &DC_LUMA.0, &DC_LUMA.1),
        (0x10, &AC_LUMA_COUNTS, &AC_LUMA_SYMS),
        (0x01, &DC_CHROMA.0, &DC_CHROMA.1),
        (0x11, &AC_CHROMA_COUNTS, &AC_CHROMA_SYMS),
    ];
    for (id, counts, syms) in huff.iter().take(if color { 4 } else { 2 }) {
        let mut b = vec![*id];
        b.extend_from_slice(&counts[..]);
        b.extend_from_slice(syms);
        segment(out, 0xC4, &b);
    }
    let mut sos = vec![planes.len() as u8];
    for i in 0..planes.len() {
        sos.extend_from_slice(&[i as u8 + 1, if i > 0 { 0x11 } else { 0x00 }]);
    }
    sos.extend_from_slice(&[0, 63, 0]);
    segment(out, 0xDA, &sos);
    let mut comps: Vec<Component> = (0..planes.len())
        .map(|i| {
            let k = (i > 0) as usize;
            Component { quant: tables[k], dc: codes(huff[k * 2].1, huff[k * 2].2), ac: codes(huff[k * 2 + 1].1, huff[k * 2 + 1].2), pred: 0 }
        })
        .collect();
    let mut w = Writer { out, acc: 0, n: 0 };
    let mut block = [0f32; 64];
    for by in (0..height).step_by(8) {
        for bx in (0..width).step_by(8) {
            for (plane, c) in planes.iter().zip(&mut comps) {
                for y in 0..8 {
                    // Au bord, la dernière ligne et la dernière colonne sont répétées.
                    let row = &plane[(by + y).min(height - 1) * width..];
                    for x in 0..8 {
                        block[y * 8 + x] = row[(bx + x).min(width - 1)] as f32 - 128.0;
                    }
                }
                encode_block(&mut w, &mut block, c);
            }
        }
    }
    w.flush();
    out.extend_from_slice(&[0xFF, 0xD9]);
}

/// Image grise -> JPEG. `quality` : 1 à 100, comme libjpeg et OpenCV.
pub fn encode_gray(px: &[u8], width: usize, height: usize, quality: u8, out: &mut Vec<u8>) {
    encode(&[px], width, height, quality, out);
}

/// Image couleur (octets R, V, B à la suite) -> JPEG, couleur en pleine résolution.
pub fn encode_rgb(px: &[u8], width: usize, height: usize, quality: u8, out: &mut Vec<u8>) {
    assert_eq!(px.len(), width * height * 3, "image de la mauvaise taille");
    let mut planes = [vec![0u8; width * height], vec![0u8; width * height], vec![0u8; width * height]];
    for (i, p) in px.chunks_exact(3).enumerate() {
        let (r, g, b) = (p[0] as f32, p[1] as f32, p[2] as f32);
        planes[0][i] = (0.299 * r + 0.587 * g + 0.114 * b).round() as u8;
        planes[1][i] = (128.0 - 0.168_735_9 * r - 0.331_264_1 * g + 0.5 * b).round().clamp(0.0, 255.0) as u8;
        planes[2][i] = (128.0 + 0.5 * r - 0.418_687_6 * g - 0.081_312_4 * b).round().clamp(0.0, 255.0) as u8;
    }
    encode(&[&planes[0], &planes[1], &planes[2]], width, height, quality, out);
}

/// Beaucoup de caméras USB envoient du MJPEG sans tables de Huffman (celles de la norme sont
/// sous-entendues), ce que certains navigateurs refusent. Rend une copie de l'image avec les
/// tables de la norme ajoutées, ou `None` si l'image a déjà les siennes (ou n'est pas un JPEG).
pub fn with_standard_tables(jpeg: &[u8]) -> Option<Vec<u8>> {
    if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    while i + 4 <= jpeg.len() {
        if jpeg[i] != 0xFF {
            return None;
        }
        match jpeg[i + 1] {
            0xC4 => return None,
            0xDA => {
                let mut out = Vec::with_capacity(jpeg.len() + 432);
                out.extend_from_slice(&jpeg[..i]);
                let tables: [(u8, &[u8; 16], &[u8]); 4] = [
                    (0x00, &DC_LUMA.0, &DC_LUMA.1),
                    (0x10, &AC_LUMA_COUNTS, &AC_LUMA_SYMS),
                    (0x01, &DC_CHROMA.0, &DC_CHROMA.1),
                    (0x11, &AC_CHROMA_COUNTS, &AC_CHROMA_SYMS),
                ];
                for (id, counts, syms) in tables {
                    let mut b = vec![id];
                    b.extend_from_slice(&counts[..]);
                    b.extend_from_slice(syms);
                    segment(&mut out, 0xC4, &b);
                }
                out.extend_from_slice(&jpeg[i..]);
                return Some(out);
            }
            0xFF => i += 1,
            _ => i += 2 + u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize,
        }
    }
    None
}
