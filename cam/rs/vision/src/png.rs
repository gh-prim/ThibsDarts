//! PNG en niveaux de gris 8 bits : le masque de la tache dans les traces et les images de
//! référence des caméras. Lit les fichiers écrits par OpenCV (version Python) et en écrit que
//! OpenCV relit.

use crate::Gray;

const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn crc32(data: &[u8], mut crc: u32) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (n, v) in t.iter_mut().enumerate() {
            let mut c = n as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *v = c;
        }
        t
    });
    crc = !crc;
    for &b in data {
        crc = t[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &x in chunk {
            a += x as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out.extend_from_slice(&crc32(body, crc32(kind, 0)).to_be_bytes());
}

/// Compression « deflate » simple : répétitions de l'octet précédent (suffisant pour un masque,
/// presque tout noir) et codes fixes de la norme.
fn deflate(data: &[u8]) -> Vec<u8> {
    struct W {
        out: Vec<u8>,
        acc: u32,
        n: u32,
    }
    impl W {
        // Bits de poids faible d'abord.
        fn bits(&mut self, v: u32, len: u32) {
            self.acc |= v << self.n;
            self.n += len;
            while self.n >= 8 {
                self.out.push(self.acc as u8);
                self.acc >>= 8;
                self.n -= 8;
            }
        }
        // Code de Huffman : bit de poids fort d'abord.
        fn code(&mut self, code: u32, len: u32) {
            for i in (0..len).rev() {
                self.bits((code >> i) & 1, 1);
            }
        }
        fn symbol(&mut self, s: u32) {
            match s {
                0..=143 => self.code(0x30 + s, 8),
                144..=255 => self.code(0x190 + s - 144, 9),
                256..=279 => self.code(s - 256, 7),
                _ => self.code(0xC0 + s - 280, 8),
            }
        }
    }
    let mut w = W { out: Vec::with_capacity(data.len() / 8 + 64), acc: 0, n: 0 };
    w.bits(1, 1); // dernier bloc
    w.bits(1, 2); // codes fixes
    let mut i = 0;
    while i < data.len() {
        let mut run = 0;
        if i > 0 {
            while i + run < data.len() && data[i + run] == data[i - 1] && run < 258 {
                run += 1;
            }
        }
        if run >= 3 {
            // Longueur `run`, distance 1.
            let (sym, extra, base) = match run {
                3..=10 => (257 + run as u32 - 3, 0, run as u32),
                258 => (285, 0, 258),
                _ => {
                    let e = (usize::BITS - 1 - (run - 3).leading_zeros()) - 2;
                    let group = ((run - 3) >> e) & 3;
                    let sym = 261 + 4 * e + group as u32;
                    (sym, e, 3 + ((4 + group as u32) << e))
                }
            };
            w.symbol(sym);
            if extra > 0 {
                w.bits(run as u32 - base, extra);
            }
            w.code(0, 5);
            i += run;
        } else {
            w.symbol(data[i] as u32);
            i += 1;
        }
    }
    w.symbol(256);
    if w.n > 0 {
        w.bits(0, 8 - w.n);
    }
    w.out
}

/// Image grise -> fichier PNG.
pub fn write_gray(width: usize, height: usize, data: &[u8]) -> Vec<u8> {
    assert_eq!(data.len(), width * height, "image de la mauvaise taille");
    let mut raw = Vec::with_capacity((width + 1) * height);
    for y in 0..height {
        raw.push(0); // ligne sans filtre
        raw.extend_from_slice(&data[y * width..(y + 1) * width]);
    }
    let mut z = vec![0x78, 0x01];
    z.extend(deflate(&raw));
    z.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut out = SIGNATURE.to_vec();
    let mut head = Vec::new();
    head.extend_from_slice(&(width as u32).to_be_bytes());
    head.extend_from_slice(&(height as u32).to_be_bytes());
    head.extend_from_slice(&[8, 0, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &head);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    acc: u32,
    n: u32,
}

impl Bits<'_> {
    fn take(&mut self, len: u32) -> Option<u32> {
        while self.n < len {
            self.acc |= (*self.data.get(self.pos)? as u32) << self.n;
            self.pos += 1;
            self.n += 8;
        }
        let v = self.acc & ((1u32 << len) - 1);
        self.acc >>= len;
        self.n -= len;
        Some(v)
    }
}

/// Table de Huffman canonique : nombre de codes par longueur, symboles dans l'ordre des codes.
struct Huff {
    counts: [u16; 16],
    syms: Vec<u16>,
}

impl Huff {
    fn new(lens: &[u8]) -> Self {
        let mut counts = [0u16; 16];
        for &l in lens {
            counts[l as usize] += 1;
        }
        counts[0] = 0;
        let mut offs = [0u16; 16];
        for i in 1..16 {
            offs[i] = offs[i - 1] + counts[i - 1];
        }
        let mut syms = vec![0u16; lens.len()];
        for (s, &l) in lens.iter().enumerate() {
            if l != 0 {
                syms[offs[l as usize] as usize] = s as u16;
                offs[l as usize] += 1;
            }
        }
        Self { counts, syms }
    }

    fn decode(&self, b: &mut Bits) -> Option<u16> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= b.take(1)? as i32;
            let count = self.counts[len] as i32;
            if code - count < first {
                return self.syms.get((index + code - first) as usize).copied();
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        None
    }
}

const LEN_BASE: [u16; 29] = [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DIST_BASE: [u16; 30] =
    [1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577];
const DIST_EXTRA: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];

/// Décompresse un flux « deflate » (RFC 1951). `limit` : taille attendue, pour ne pas gonfler sans fin.
fn inflate(data: &[u8], limit: usize) -> Option<Vec<u8>> {
    let mut b = Bits { data, pos: 0, acc: 0, n: 0 };
    let mut out = Vec::with_capacity(limit);
    loop {
        let last = b.take(1)?;
        match b.take(2)? {
            0 => {
                b.acc = 0;
                b.n = 0;
                let len = u16::from_le_bytes([*data.get(b.pos)?, *data.get(b.pos + 1)?]) as usize;
                b.pos += 4;
                out.extend_from_slice(data.get(b.pos..b.pos + len)?);
                b.pos += len;
            }
            kind @ (1 | 2) => {
                let (lit, dist) = if kind == 1 {
                    let mut l = [8u8; 288];
                    l[144..256].fill(9);
                    l[256..280].fill(7);
                    (Huff::new(&l), Huff::new(&[5u8; 30]))
                } else {
                    let (hlit, hdist, hclen) = (b.take(5)? as usize + 257, b.take(5)? as usize + 1, b.take(4)? as usize + 4);
                    let mut cl = [0u8; 19];
                    for &i in [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15].iter().take(hclen) {
                        cl[i] = b.take(3)? as u8;
                    }
                    let clh = Huff::new(&cl);
                    let mut lens = Vec::with_capacity(hlit + hdist);
                    while lens.len() < hlit + hdist {
                        match clh.decode(&mut b)? {
                            s @ 0..=15 => lens.push(s as u8),
                            16 => {
                                let prev = *lens.last()?;
                                let n = 3 + b.take(2)? as usize;
                                lens.extend(std::iter::repeat_n(prev, n));
                            }
                            17 => {
                                let n = 3 + b.take(3)? as usize;
                                lens.extend(std::iter::repeat_n(0, n));
                            }
                            _ => {
                                let n = 11 + b.take(7)? as usize;
                                lens.extend(std::iter::repeat_n(0, n));
                            }
                        }
                    }
                    if lens.len() != hlit + hdist {
                        return None;
                    }
                    (Huff::new(&lens[..hlit]), Huff::new(&lens[hlit..]))
                };
                loop {
                    let s = lit.decode(&mut b)? as usize;
                    if s < 256 {
                        out.push(s as u8);
                    } else if s == 256 {
                        break;
                    } else {
                        let len = *LEN_BASE.get(s - 257)? as usize + b.take(LEN_EXTRA[s - 257] as u32)? as usize;
                        let d = dist.decode(&mut b)? as usize;
                        let d = *DIST_BASE.get(d)? as usize + b.take(DIST_EXTRA[d] as u32)? as usize;
                        if d > out.len() {
                            return None;
                        }
                        for _ in 0..len {
                            out.push(out[out.len() - d]);
                        }
                    }
                    if out.len() > limit {
                        return None;
                    }
                }
            }
            _ => return None,
        }
        if out.len() > limit {
            return None;
        }
        if last == 1 {
            return Some(out);
        }
    }
}

/// Fichier PNG -> image grise. Les images en couleur sont converties (comme `cv2.IMREAD_GRAYSCALE`,
/// à un niveau près). `None` : fichier illisible ou format non géré (entrelacé, palette, 16 bits).
pub fn read_gray(file: &[u8]) -> Option<Gray> {
    if file.get(..8)? != SIGNATURE {
        return None;
    }
    let (mut at, mut head, mut z) = (8, None, Vec::new());
    while at + 8 <= file.len() {
        let len = u32::from_be_bytes(file[at..at + 4].try_into().ok()?) as usize;
        let kind = &file[at + 4..at + 8];
        let body = file.get(at + 8..at + 8 + len)?;
        match kind {
            b"IHDR" => head = Some(body),
            b"IDAT" => z.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        at += 12 + len;
    }
    let head = head.filter(|h| h.len() == 13)?;
    let (width, height) = (u32::from_be_bytes(head[..4].try_into().ok()?) as usize, u32::from_be_bytes(head[4..8].try_into().ok()?) as usize);
    let channels = match (head[8], head[9], head[12]) {
        (8, 0, 0) => 1,
        (8, 4, 0) => 2,
        (8, 2, 0) => 3,
        (8, 6, 0) => 4,
        _ => return None,
    };
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return None;
    }
    let stride = width * channels;
    let mut raw = inflate(z.get(2..)?, (stride + 1) * height)?;
    if raw.len() != (stride + 1) * height {
        return None;
    }
    // Chaque ligne est filtrée d'après sa voisine de gauche et celle du dessus.
    for y in 0..height {
        let (before, rest) = raw.split_at_mut(y * (stride + 1));
        let filter = rest[0];
        let line = &mut rest[1..=stride];
        let up = if y > 0 { Some(&before[(y - 1) * (stride + 1) + 1..]) } else { None };
        for x in 0..stride {
            let a = if x >= channels { line[x - channels] as i32 } else { 0 };
            let b = up.map_or(0, |u| u[x] as i32);
            let c = if x >= channels { up.map_or(0, |u| u[x - channels] as i32) } else { 0 };
            let add = match filter {
                0 => 0,
                1 => a,
                2 => b,
                3 => (a + b) / 2,
                4 => {
                    let p = a + b - c;
                    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                    if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    }
                }
                _ => return None,
            };
            line[x] = line[x].wrapping_add(add as u8);
        }
    }
    let mut g = Gray { width, height, data: Vec::with_capacity(width * height) };
    for y in 0..height {
        let line = &raw[y * (stride + 1) + 1..][..stride];
        match channels {
            1 => g.data.extend_from_slice(line),
            2 => g.data.extend(line.chunks_exact(2).map(|p| p[0])),
            _ => g.data.extend(line.chunks_exact(channels).map(|p| ((p[0] as u32 * 4899 + p[1] as u32 * 9617 + p[2] as u32 * 1868 + 8192) >> 14) as u8)),
        }
    }
    Some(g)
}
