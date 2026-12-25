//! dartjpeg : décodeur JPEG spécialisé pour les caméras ThibsDarts.
//!
//! Les caméras envoient du MJPEG 1280x720 (JPEG baseline). La détection n'a besoin que de la
//! luminance, et presque toujours en petit. Trois modes, du moins cher au plus cher :
//!
//! - [`Frame::luma_dc`] (veille) : la moyenne de chaque bloc 8x8, soit une image 1/8. Aucune transformée.
//! - [`Frame::luma_quarter`] (quart) : image 1/4, par une transformée réduite 2x2 par bloc.
//! - [`Frame::luma_roi`] (zone) : pleine résolution, seulement dans le rectangle demandé.
//!
//! La couleur n'est jamais calculée. Les blocs de couleur sont lus (le flux compressé est
//! séquentiel) mais jamais transformés. Si le flux contient des marqueurs de reprise (DRI),
//! le mode zone saute directement aux intervalles utiles.
//!
//! Les résultats sont identiques à ceux de libjpeg-turbo (`djpeg -grayscale`, DCT entière),
//! voir `tests/against_djpeg.rs`.

mod encode;
mod huffman;
mod idct;

pub use encode::{encode_gray, encode_rgb, with_standard_tables};
use huffman::{Bits, Table};

/// Erreur de lecture d'un JPEG.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Le fichier s'arrête avant la fin attendue.
    Truncated,
    /// Pas un JPEG, ou segment mal formé.
    Invalid(&'static str),
    /// JPEG valide mais hors de ce que ce décodeur gère (progressif, 12 bits...).
    Unsupported(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Truncated => write!(f, "JPEG tronqué"),
            Error::Invalid(m) => write!(f, "JPEG invalide : {m}"),
            Error::Unsupported(m) => write!(f, "JPEG non géré : {m}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// Image en niveaux de gris, réutilisable d'une image à l'autre sans réallouer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Gray {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

impl Gray {
    pub fn new() -> Self {
        Self::default()
    }

    fn reset(&mut self, width: usize, height: usize) {
        self.width = width;
        self.height = height;
        self.data.clear();
        self.data.resize(width * height, 0);
    }

    #[inline]
    pub fn row(&self, y: usize) -> &[u8] {
        &self.data[y * self.width..(y + 1) * self.width]
    }
}

/// Rectangle en pixels pleine résolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

#[derive(Debug, Clone, Copy, Default)]
struct Component {
    id: u8,
    h: usize,
    v: usize,
    tq: usize,
    td: usize,
    ta: usize,
}

/// Ordre zigzag : position dans le flux -> position dans le bloc 8x8 (ligne par ligne).
const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21,
    28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61,
    54, 47, 55, 62, 63,
];

/// Un JPEG dont l'en-tête est lu. Les décodages empruntent les octets d'origine, sans copie.
pub struct Frame<'a> {
    width: usize,
    height: usize,
    comps: [Component; 4],
    ncomp: usize,
    /// Tables de quantification, dans l'ordre du bloc (pas en zigzag).
    quant: [[i32; 64]; 4],
    dc: [Option<Table>; 4],
    ac: [Option<Table>; 4],
    restart: usize,
    /// Données compressées du scan, jusqu'à la fin du fichier.
    scan: &'a [u8],
    mcu_w: usize,
    mcu_h: usize,
    mcus_x: usize,
    mcus_y: usize,
}

fn be16(d: &[u8], p: usize) -> Result<usize> {
    if p + 1 >= d.len() {
        return Err(Error::Truncated);
    }
    Ok(((d[p] as usize) << 8) | d[p + 1] as usize)
}

impl<'a> Frame<'a> {
    /// Lit l'en-tête. Ne décode aucun pixel.
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
            return Err(Error::Invalid("pas de marqueur SOI"));
        }
        let mut f = Frame {
            width: 0,
            height: 0,
            comps: [Component::default(); 4],
            ncomp: 0,
            quant: [[0; 64]; 4],
            dc: [None, None, None, None],
            ac: [None, None, None, None],
            restart: 0,
            scan: &[],
            mcu_w: 0,
            mcu_h: 0,
            mcus_x: 0,
            mcus_y: 0,
        };
        let mut p = 2;
        loop {
            // Un marqueur : 0xFF (répétable) puis un octet non nul.
            while p < data.len() && data[p] != 0xFF {
                p += 1;
            }
            while p < data.len() && data[p] == 0xFF {
                p += 1;
            }
            if p >= data.len() {
                return Err(Error::Truncated);
            }
            let m = data[p];
            p += 1;
            match m {
                0xD8 | 0x01 | 0xD0..=0xD7 => continue,
                0xD9 => return Err(Error::Invalid("fin d'image avant le scan")),
                _ => {}
            }
            let len = be16(data, p)?;
            if len < 2 || p + len > data.len() {
                return Err(Error::Truncated);
            }
            let seg = &data[p + 2..p + len];
            match m {
                0xDB => f.read_dqt(seg)?,
                0xC0 | 0xC1 => f.read_sof(seg)?,
                0xC2 => return Err(Error::Unsupported("JPEG progressif")),
                0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => {
                    return Err(Error::Unsupported("codage sans perte ou arithmétique"))
                }
                0xC4 => f.read_dht(seg)?,
                0xDD => {
                    if seg.len() < 2 {
                        return Err(Error::Invalid("DRI trop court"));
                    }
                    f.restart = ((seg[0] as usize) << 8) | seg[1] as usize;
                }
                0xDA => {
                    f.read_sos(seg)?;
                    f.scan = &data[p + len..];
                    break;
                }
                _ => {}
            }
            p += len;
        }
        if f.width == 0 || f.height == 0 {
            return Err(Error::Invalid("pas de segment SOF avant le scan"));
        }
        // Les caméras UVC omettent souvent les tables de Huffman : celles de la norme s'appliquent.
        for c in 0..f.ncomp {
            let (td, ta) = (f.comps[c].td, f.comps[c].ta);
            if f.dc[td].is_none() {
                f.dc[td] = Some(huffman::default_dc(td));
            }
            if f.ac[ta].is_none() {
                f.ac[ta] = Some(huffman::default_ac(ta));
            }
        }
        Ok(f)
    }

    fn read_dqt(&mut self, mut seg: &[u8]) -> Result<()> {
        while !seg.is_empty() {
            let (prec, id) = (seg[0] >> 4, (seg[0] & 15) as usize);
            if id > 3 {
                return Err(Error::Invalid("table de quantification hors limites"));
            }
            let n = if prec == 0 { 64 } else { 128 };
            if seg.len() < 1 + n {
                return Err(Error::Truncated);
            }
            for i in 0..64 {
                let q = if prec == 0 {
                    seg[1 + i] as i32
                } else {
                    ((seg[1 + 2 * i] as i32) << 8) | seg[2 + 2 * i] as i32
                };
                self.quant[id][ZIGZAG[i] as usize] = q;
            }
            seg = &seg[1 + n..];
        }
        Ok(())
    }

    fn read_sof(&mut self, seg: &[u8]) -> Result<()> {
        if seg.len() < 6 {
            return Err(Error::Truncated);
        }
        if seg[0] != 8 {
            return Err(Error::Unsupported("précision autre que 8 bits"));
        }
        self.height = ((seg[1] as usize) << 8) | seg[2] as usize;
        self.width = ((seg[3] as usize) << 8) | seg[4] as usize;
        self.ncomp = seg[5] as usize;
        if self.ncomp == 0 || self.ncomp > 4 || seg.len() < 6 + 3 * self.ncomp {
            return Err(Error::Invalid("nombre de composantes"));
        }
        for c in 0..self.ncomp {
            let s = &seg[6 + 3 * c..];
            let (h, v) = ((s[1] >> 4) as usize, (s[1] & 15) as usize);
            if h == 0 || v == 0 || h > 4 || v > 4 || s[2] > 3 {
                return Err(Error::Invalid("échantillonnage"));
            }
            self.comps[c] = Component { id: s[0], h, v, tq: s[2] as usize, td: 0, ta: 0 };
        }
        Ok(())
    }

    fn read_dht(&mut self, mut seg: &[u8]) -> Result<()> {
        while !seg.is_empty() {
            if seg.len() < 17 {
                return Err(Error::Truncated);
            }
            let (class, id) = (seg[0] >> 4, (seg[0] & 15) as usize);
            if class > 1 || id > 3 {
                return Err(Error::Invalid("table de Huffman hors limites"));
            }
            let mut counts = [0u8; 16];
            counts.copy_from_slice(&seg[1..17]);
            let n: usize = counts.iter().map(|&c| c as usize).sum();
            if n > 256 || seg.len() < 17 + n {
                return Err(Error::Truncated);
            }
            let t = Table::build(&counts, &seg[17..17 + n])?;
            if class == 0 {
                self.dc[id] = Some(t);
            } else {
                self.ac[id] = Some(t);
            }
            seg = &seg[17 + n..];
        }
        Ok(())
    }

    fn read_sos(&mut self, seg: &[u8]) -> Result<()> {
        if seg.is_empty() {
            return Err(Error::Truncated);
        }
        let n = seg[0] as usize;
        if n != self.ncomp {
            return Err(Error::Unsupported("scans séparés par composante"));
        }
        if seg.len() < 1 + 2 * n {
            return Err(Error::Truncated);
        }
        for i in 0..n {
            let (id, t) = (seg[1 + 2 * i], seg[2 + 2 * i]);
            let c = self.comps[..self.ncomp]
                .iter_mut()
                .find(|c| c.id == id)
                .ok_or(Error::Invalid("composante inconnue dans le scan"))?;
            c.td = (t >> 4) as usize;
            c.ta = (t & 15) as usize;
            if c.td > 3 || c.ta > 3 {
                return Err(Error::Invalid("table de Huffman hors limites"));
            }
        }
        // Une seule composante : pas d'entrelacement, un bloc par unité.
        if self.ncomp == 1 {
            self.comps[0].h = 1;
            self.comps[0].v = 1;
        }
        let hmax = self.comps[..self.ncomp].iter().map(|c| c.h).max().unwrap();
        let vmax = self.comps[..self.ncomp].iter().map(|c| c.v).max().unwrap();
        if self.comps[0].h != hmax || self.comps[0].v != vmax {
            return Err(Error::Unsupported("luminance sous-échantillonnée"));
        }
        self.mcu_w = 8 * hmax;
        self.mcu_h = 8 * vmax;
        self.mcus_x = self.width.div_ceil(self.mcu_w);
        self.mcus_y = self.height.div_ceil(self.mcu_h);
        Ok(())
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    /// Nombre d'unités (MCU) entre deux marqueurs de reprise, 0 s'il n'y en a pas.
    pub fn restart_interval(&self) -> usize {
        self.restart
    }

    /// Échantillonnage de la luminance (2x1 pour du 4:2:2, 2x2 pour du 4:2:0, 1x1 sinon).
    pub fn luma_sampling(&self) -> (usize, usize) {
        (self.comps[0].h, self.comps[0].v)
    }

    /// Mode veille : image 1/8, un pixel par bloc 8x8 (sa moyenne). Aucune transformée.
    pub fn luma_dc(&self, out: &mut Gray) -> Result<()> {
        let (bw, bh) = (self.mcus_x * self.comps[0].h, self.mcus_y * self.comps[0].v);
        let (w, h) = (self.width.div_ceil(8), self.height.div_ceil(8));
        out.reset(w, h);
        let q0 = self.quant[self.comps[0].tq][0];
        self.walk(0, self.mcus_x * self.mcus_y, Want::Dc, |bx, by, coef, _| {
            debug_assert!(bx < bw && by < bh);
            if bx < w && by < h {
                // Comme libjpeg (jpeg_idct_1x1) : (DC * q + 4) >> 3, puis +128.
                out.data[by * w + bx] = clamp((coef[0].wrapping_mul(q0).wrapping_add(4) >> 3).wrapping_add(128));
            }
        })
    }

    /// Mode quart : image 1/4, deux pixels par bloc dans chaque sens (transformée réduite 2x2).
    pub fn luma_quarter(&self, out: &mut Gray) -> Result<()> {
        let (w, h) = (self.width.div_ceil(4), self.height.div_ceil(4));
        out.reset(w, h);
        self.walk(0, self.mcus_x * self.mcus_y, Want::All, |bx, by, coef, _| {
            let px = idct::idct_2x2(coef);
            for j in 0..2 {
                let y = by * 2 + j;
                if y >= h {
                    break;
                }
                for i in 0..2 {
                    let x = bx * 2 + i;
                    if x < w {
                        out.data[y * w + x] = px[j * 2 + i];
                    }
                }
            }
        })
    }

    /// Pleine résolution, image entière.
    pub fn luma_full(&self, out: &mut Gray) -> Result<()> {
        self.luma_roi(Rect { x: 0, y: 0, width: self.width, height: self.height }, out)
    }

    /// Mode zone : pleine résolution dans `rect` seulement (rogné à l'image).
    /// Les blocs hors du rectangle ne sont pas transformés. Avec des marqueurs de reprise,
    /// les intervalles hors du rectangle ne sont même pas lus.
    pub fn luma_roi(&self, rect: Rect, out: &mut Gray) -> Result<()> {
        let x0 = rect.x.min(self.width);
        let y0 = rect.y.min(self.height);
        let x1 = (rect.x + rect.width).min(self.width);
        let y1 = (rect.y + rect.height).min(self.height);
        let (w, h) = (x1 - x0, y1 - y0);
        out.reset(w, h);
        if w == 0 || h == 0 {
            return Ok(());
        }
        let (bx0, bx1, by0, by1) = (x0 / 8, (x1 - 1) / 8, y0 / 8, (y1 - 1) / 8);
        let first = (y0 / self.mcu_h) * self.mcus_x;
        let last = ((y1 - 1) / self.mcu_h + 1) * self.mcus_x;
        let want = Want::Blocks { bx0, bx1, by0, by1 };
        self.walk(first, last, want, |bx, by, coef, flat| {
            let mut px = [0u8; 64];
            if flat {
                px = [clamp((coef[0].wrapping_add(4) >> 3).wrapping_add(128)); 64];
            } else {
                idct::idct_8x8(coef, &mut px);
            }
            let (ox, oy) = (bx * 8, by * 8);
            let (cx0, cx1) = (ox.max(x0), (ox + 8).min(x1));
            for y in oy.max(y0)..(oy + 8).min(y1) {
                let src = &px[(y - oy) * 8 + (cx0 - ox)..(y - oy) * 8 + (cx1 - ox)];
                let d = (y - y0) * w + (cx0 - x0);
                out.data[d..d + src.len()].copy_from_slice(src);
            }
        })
    }

    /// Positions (dans `scan`) du début de chaque intervalle de reprise.
    fn restart_offsets(&self) -> Vec<usize> {
        let mut offs = vec![0];
        let d = self.scan;
        let mut p = 0;
        while p + 1 < d.len() {
            if d[p] != 0xFF {
                p += 1;
                continue;
            }
            match d[p + 1] {
                0xD0..=0xD7 => {
                    offs.push(p + 2);
                    p += 2;
                }
                0x00 => p += 2,
                0xFF => p += 1,
                _ => break,
            }
        }
        offs
    }

    /// Parcourt les unités `first..last` et appelle `emit(bloc_x, bloc_y, coefficients, plat)` pour chaque
    /// bloc de luminance voulu. Les coefficients sont déjà déquantifiés, sauf en mode `Dc` (DC brut).
    fn walk<F>(&self, first: usize, last: usize, want: Want, mut emit: F) -> Result<()>
    where
        F: FnMut(usize, usize, &[i32; 64], bool),
    {
        let total = self.mcus_x * self.mcus_y;
        let last = last.min(total);
        let ri = self.restart;
        // Sans marqueur de reprise, il faut lire depuis le début (les DC sont des différences).
        let (mut mcu, mut bits) = if ri > 0 && first >= ri {
            let offs = self.restart_offsets();
            let k = (first / ri).min(offs.len() - 1);
            (k * ri, Bits::new(&self.scan[offs[k]..]))
        } else {
            (0, Bits::new(self.scan))
        };
        let mut pred = [0i32; 4];
        let mut coef = [0i32; 64];
        let luma = self.comps[0];
        let q = &self.quant[luma.tq];
        let tables: Vec<(&Table, &Table)> = (0..self.ncomp)
            .map(|c| (self.dc[self.comps[c].td].as_ref().unwrap(), self.ac[self.comps[c].ta].as_ref().unwrap()))
            .collect();
        // Vrai tant qu'on vient de se placer au début d'un intervalle : pas de marqueur à passer.
        let mut fresh = true;
        while mcu < last {
            if ri > 0 && mcu % ri == 0 && !fresh {
                bits.restart()?;
                pred = [0; 4];
            }
            fresh = false;
            let (mx, my) = (mcu % self.mcus_x, mcu / self.mcus_x);
            let live = mcu >= first;
            // Luminance d'abord : h x v blocs, ligne par ligne.
            for j in 0..luma.v {
                for i in 0..luma.h {
                    let (bx, by) = (mx * luma.h + i, my * luma.v + j);
                    let (dct, act) = tables[0];
                    let need = live
                        && match want {
                            Want::Dc => false,
                            Want::All => true,
                            Want::Blocks { bx0, bx1, by0, by1 } => bx >= bx0 && bx <= bx1 && by >= by0 && by <= by1,
                        };
                    if need {
                        let flat = huffman::block(&mut bits, dct, act, &mut pred[0], q, &mut coef)?;
                        emit(bx, by, &coef, flat);
                    } else {
                        huffman::skip_block(&mut bits, dct, act, &mut pred[0])?;
                        if live && matches!(want, Want::Dc) {
                            coef[0] = pred[0];
                            emit(bx, by, &coef, true);
                        }
                    }
                }
            }
            // Couleur : lue pour avancer dans le flux, jamais transformée.
            for c in 1..self.ncomp {
                let (dct, act) = tables[c];
                for _ in 0..self.comps[c].h * self.comps[c].v {
                    huffman::skip_block(&mut bits, dct, act, &mut pred[c])?;
                }
            }
            mcu += 1;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Want {
    /// Seulement la moyenne de chaque bloc.
    Dc,
    /// Tous les coefficients de tous les blocs.
    All,
    /// Tous les coefficients des blocs de ce rectangle (bornes incluses, en blocs).
    Blocks { bx0: usize, bx1: usize, by0: usize, by1: usize },
}

#[inline(always)]
pub(crate) fn clamp(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}
