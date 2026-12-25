//! Lecture du flux compressé : bits, tables de Huffman, blocs de coefficients.

use crate::{Error, Result, ZIGZAG};

const LOOK: u32 = 9;

/// Table de Huffman avec accès direct pour les codes courts (9 bits ou moins, presque tous).
pub struct Table {
    /// Pour chaque préfixe de 9 bits : (longueur << 8) | symbole, 0 si le code est plus long.
    fast: [u16; 1 << LOOK],
    /// Pour sauter un coefficient sans le lire : (bits du code + bits d'amplitude) << 8 | avance dans
    /// le bloc (64 pour une fin de bloc). 0 si le code est plus long que 9 bits.
    skip: [u16; 1 << LOOK],
    /// Plus grand code de chaque longueur, aligné à gauche sur 16 bits, +1. 0 = aucune.
    maxcode: [u32; 18],
    /// Décalage vers `symbols` pour chaque longueur.
    delta: [i32; 17],
    symbols: [u8; 256],
}

impl Table {
    pub fn build(counts: &[u8; 16], syms: &[u8]) -> Result<Table> {
        let mut t = Table { fast: [0; 1 << LOOK], skip: [0; 1 << LOOK], maxcode: [0; 18], delta: [0; 17], symbols: [0; 256] };
        t.symbols[..syms.len()].copy_from_slice(syms);
        let (mut code, mut k) = (0u32, 0usize);
        for len in 1..=16u32 {
            let n = counts[len as usize - 1] as u32;
            t.delta[len as usize] = k as i32 - code as i32;
            if code + n > (1 << len) {
                return Err(Error::Invalid("table de Huffman incohérente"));
            }
            if len <= LOOK {
                for i in 0..n {
                    let sym = syms[k + i as usize] as u16;
                    let base = ((code + i) << (LOOK - len)) as usize;
                    let (r, s) = (sym >> 4, sym & 15);
                    let step = if s == 0 && r != 15 { 64 } else { r + 1 };
                    for f in 0..(1usize << (LOOK - len)) {
                        t.fast[base + f] = ((len as u16) << 8) | sym;
                        t.skip[base + f] = ((len as u16 + s) << 8) | step;
                    }
                }
            }
            code += n;
            k += n as usize;
            t.maxcode[len as usize] = code << (16 - len);
            code <<= 1;
        }
        t.maxcode[17] = u32::MAX;
        Ok(t)
    }
}

/// Lecteur de bits. Retire les octets de bourrage (0xFF 0x00) et s'arrête sur un marqueur.
pub struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    n: u32,
}

impl<'a> Bits<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Bits { data, pos: 0, buf: 0, n: 0 }
    }

    /// Garantit au moins 33 bits dans le tampon (un symbole et son amplitude en demandent 31 au plus).
    #[inline(always)]
    fn refill(&mut self) {
        if self.n > 32 {
            return;
        }
        // Chemin rapide : 4 octets d'un coup s'il n'y a aucun 0xFF parmi eux.
        if let Some(c) = self.data.get(self.pos..self.pos + 4) {
            let w = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
            let y = !w;
            if y.wrapping_sub(0x0101_0101) & !y & 0x8080_8080 == 0 {
                self.buf |= (w as u64) << (32 - self.n);
                self.n += 32;
                self.pos += 4;
                return;
            }
        }
        self.refill_slow();
    }

    #[inline(never)]
    fn refill_slow(&mut self) {
        while self.n <= 56 {
            let b = match self.data.get(self.pos) {
                Some(&0xFF) => match self.data.get(self.pos + 1) {
                    Some(&0x00) => {
                        self.pos += 2;
                        0xFF
                    }
                    // Marqueur (ou fin) : on ne le passe pas, la suite se lit comme des zéros.
                    _ => 0,
                },
                Some(&b) => {
                    self.pos += 1;
                    b
                }
                None => 0,
            };
            self.buf |= (b as u64) << (56 - self.n);
            self.n += 8;
        }
    }

    #[inline(always)]
    fn peek(&self, k: u32) -> u32 {
        (self.buf >> (64 - k)) as u32
    }

    #[inline(always)]
    fn consume(&mut self, k: u32) {
        self.buf <<= k;
        self.n -= k;
    }

    /// Valeur signée de `s` bits (codage JPEG des amplitudes).
    #[inline(always)]
    fn receive_extend(&mut self, s: u32) -> i32 {
        let v = self.peek(s) as i32;
        self.consume(s);
        if v < (1 << (s - 1)) {
            v - (1 << s) + 1
        } else {
            v
        }
    }

    #[inline(always)]
    fn decode(&mut self, t: &Table) -> Result<u8> {
        let e = t.fast[self.peek(LOOK) as usize];
        if e != 0 {
            self.consume((e >> 8) as u32);
            return Ok(e as u8);
        }
        let v = self.peek(16);
        let mut len = LOOK as usize + 1;
        while v >= t.maxcode[len] {
            len += 1;
        }
        if len > 16 {
            return Err(Error::Invalid("code de Huffman inconnu"));
        }
        self.consume(len as u32);
        let idx = (v >> (16 - len)) as i32 + t.delta[len];
        Ok(t.symbols[(idx & 255) as usize])
    }

    /// Passe le marqueur de reprise et repart sur un octet entier.
    pub fn restart(&mut self) -> Result<()> {
        let d = self.data;
        let mut p = self.pos;
        while p + 1 < d.len() {
            if d[p] == 0xFF && (0xD0..=0xD7).contains(&d[p + 1]) {
                self.pos = p + 2;
                self.buf = 0;
                self.n = 0;
                return Ok(());
            }
            p += 1;
        }
        Err(Error::Truncated)
    }
}

/// Lit un bloc et le déquantifie dans `coef` (ordre du bloc). Renvoie vrai si le bloc est plat
/// (aucun coefficient hors de la moyenne).
#[inline]
pub fn block(
    bits: &mut Bits,
    dc: &Table,
    ac: &Table,
    pred: &mut i32,
    q: &[i32; 64],
    coef: &mut [i32; 64],
) -> Result<bool> {
    *coef = [0; 64];
    bits.refill();
    let s = bits.decode(dc)? as u32;
    if s > 11 {
        return Err(Error::Invalid("différence DC trop grande"));
    }
    if s > 0 {
        *pred = pred.wrapping_add(bits.receive_extend(s));
    }
    coef[0] = pred.wrapping_mul(q[0]);
    let mut flat = true;
    let mut k = 1;
    while k < 64 {
        bits.refill();
        let rs = bits.decode(ac)? as u32;
        let (r, s) = (rs >> 4, rs & 15);
        if s == 0 {
            if r != 15 {
                break;
            }
            k += 16;
            continue;
        }
        k += r as usize;
        if k > 63 {
            return Err(Error::Invalid("coefficient hors du bloc"));
        }
        let z = ZIGZAG[k] as usize;
        coef[z] = bits.receive_extend(s) * q[z];
        flat = false;
        k += 1;
    }
    Ok(flat)
}

/// Lit un bloc sans rien garder d'autre que la moyenne (dans `pred`).
#[inline]
pub fn skip_block(bits: &mut Bits, dc: &Table, ac: &Table, pred: &mut i32) -> Result<()> {
    bits.refill();
    let s = bits.decode(dc)? as u32;
    if s > 11 {
        return Err(Error::Invalid("différence DC trop grande"));
    }
    if s > 0 {
        *pred = pred.wrapping_add(bits.receive_extend(s));
    }
    let mut k = 1;
    while k < 64 {
        bits.refill();
        // Presque toujours : code court, on avale le code et son amplitude d'un seul coup.
        let e = ac.skip[bits.peek(LOOK) as usize];
        if e != 0 {
            bits.consume((e >> 8) as u32);
            k += (e & 0xFF) as usize;
            continue;
        }
        let rs = bits.decode(ac)? as u32;
        let (r, s) = (rs >> 4, rs & 15);
        if s == 0 {
            if r != 15 {
                break;
            }
            k += 16;
            continue;
        }
        bits.consume(s);
        k += r as usize + 1;
    }
    Ok(())
}

// Tables de Huffman de la norme (annexe K), pour les flux MJPEG qui n'en portent pas.
pub(crate) const DC_LUMA: ([u8; 16], [u8; 12]) =
    ([0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0], [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
pub(crate) const DC_CHROMA: ([u8; 16], [u8; 12]) =
    ([0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0], [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
pub(crate) const AC_LUMA_COUNTS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
pub(crate) const AC_LUMA_SYMS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22, 0x71,
    0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72,
    0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37,
    0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59,
    0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83,
    0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3,
    0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];
pub(crate) const AC_CHROMA_COUNTS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
pub(crate) const AC_CHROMA_SYMS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71, 0x13, 0x22,
    0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0, 0x15, 0x62, 0x72, 0xd1,
    0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x35, 0x36,
    0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58,
    0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a,
    0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a,
    0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba,
    0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];

pub fn default_dc(id: usize) -> Table {
    let (c, s) = if id == 0 { DC_LUMA } else { DC_CHROMA };
    Table::build(&c, &s).expect("table de la norme")
}

pub fn default_ac(id: usize) -> Table {
    if id == 0 {
        Table::build(&AC_LUMA_COUNTS, &AC_LUMA_SYMS).expect("table de la norme")
    } else {
        Table::build(&AC_CHROMA_COUNTS, &AC_CHROMA_SYMS).expect("table de la norme")
    }
}
