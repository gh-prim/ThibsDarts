//! Transformées inverses, en entiers, identiques à celles de libjpeg (jidctint.c, jidctred.c).

use crate::clamp;
use std::num::Wrapping as W;

// Toute l'arithmétique est enveloppante : un flux abîmé donne des pixels faux, jamais un plantage.
// Sur un flux valide, rien ne déborde et le résultat est celui de libjpeg.

const CONST_BITS: usize = 13;
const PASS1_BITS: usize = 2;

const FIX_0_298631336: W<i32> = W(2446);
const FIX_0_390180644: W<i32> = W(3196);
const FIX_0_541196100: W<i32> = W(4433);
const FIX_0_765366865: W<i32> = W(6270);
const FIX_0_899976223: W<i32> = W(7373);
const FIX_1_175875602: W<i32> = W(9633);
const FIX_1_501321110: W<i32> = W(12299);
const FIX_1_847759065: W<i32> = W(15137);
const FIX_1_961570560: W<i32> = W(16069);
const FIX_2_053119869: W<i32> = W(16819);
const FIX_2_562915447: W<i32> = W(20995);
const FIX_3_072711026: W<i32> = W(25172);

#[inline(always)]
fn descale(x: W<i32>, n: usize) -> W<i32> {
    (x + W(1 << (n - 1))) >> n
}

/// Une dimension de la transformée 8 points (Loeffler, Ligtenberg, Moschytz).
#[inline(always)]
fn pass(i: [W<i32>; 8], shift: usize) -> [W<i32>; 8] {
    let z1 = (i[2] + i[6]) * FIX_0_541196100;
    let tmp2 = z1 + i[6] * -FIX_1_847759065;
    let tmp3 = z1 + i[2] * FIX_0_765366865;
    let tmp0 = (i[0] + i[4]) << CONST_BITS;
    let tmp1 = (i[0] - i[4]) << CONST_BITS;
    let (tmp10, tmp13, tmp11, tmp12) = (tmp0 + tmp3, tmp0 - tmp3, tmp1 + tmp2, tmp1 - tmp2);

    let (mut t0, mut t1, mut t2, mut t3) = (i[7], i[5], i[3], i[1]);
    let (mut z1, mut z2, mut z3, mut z4) = (t0 + t3, t1 + t2, t0 + t2, t1 + t3);
    let z5 = (z3 + z4) * FIX_1_175875602;
    t0 *= FIX_0_298631336;
    t1 *= FIX_2_053119869;
    t2 *= FIX_3_072711026;
    t3 *= FIX_1_501321110;
    z1 *= -FIX_0_899976223;
    z2 *= -FIX_2_562915447;
    z3 *= -FIX_1_961570560;
    z4 *= -FIX_0_390180644;
    z3 += z5;
    z4 += z5;
    t0 += z1 + z3;
    t1 += z2 + z4;
    t2 += z2 + z3;
    t3 += z1 + z4;
    [
        descale(tmp10 + t3, shift),
        descale(tmp11 + t2, shift),
        descale(tmp12 + t1, shift),
        descale(tmp13 + t0, shift),
        descale(tmp13 - t0, shift),
        descale(tmp12 - t1, shift),
        descale(tmp11 - t2, shift),
        descale(tmp10 - t3, shift),
    ]
}

/// Bloc 8x8 de coefficients déquantifiés -> 64 pixels.
pub fn idct_8x8(coef: &[i32; 64], out: &mut [u8; 64]) {
    let mut ws = [W(0i32); 64];
    for c in 0..8 {
        let col: [W<i32>; 8] = std::array::from_fn(|r| W(coef[r * 8 + c]));
        if col[1..].iter().all(|&v| v.0 == 0) {
            // Colonne plate : raccourci de libjpeg.
            let dc = col[0] << PASS1_BITS;
            for r in 0..8 {
                ws[r * 8 + c] = dc;
            }
            continue;
        }
        let o = pass(col, CONST_BITS - PASS1_BITS);
        for r in 0..8 {
            ws[r * 8 + c] = o[r];
        }
    }
    for r in 0..8 {
        let row: [W<i32>; 8] = ws[r * 8..r * 8 + 8].try_into().unwrap();
        let o = pass(row, CONST_BITS + PASS1_BITS + 3);
        for c in 0..8 {
            out[r * 8 + c] = clamp(o[c].0.wrapping_add(128));
        }
    }
}

const R_0_720959822: W<i32> = W(5906);
const R_0_850430095: W<i32> = W(6967);
const R_1_272758580: W<i32> = W(10426);
const R_3_624509785: W<i32> = W(29692);

/// Bloc 8x8 -> 2x2 pixels (jpeg_idct_2x2 de libjpeg). Les colonnes 2, 4 et 6 ne servent pas.
pub fn idct_2x2(coef: &[i32; 64]) -> [u8; 4] {
    let mut ws = [W(0i32); 16];
    for c in [0usize, 1, 3, 5, 7] {
        let (c0, c1, c3, c5, c7) = (W(coef[c]), W(coef[8 + c]), W(coef[24 + c]), W(coef[40 + c]), W(coef[56 + c]));
        if c1.0 == 0 && c3.0 == 0 && c5.0 == 0 && c7.0 == 0 {
            let dc = c0 << PASS1_BITS;
            ws[c] = dc;
            ws[8 + c] = dc;
            continue;
        }
        let tmp10 = c0 << (CONST_BITS + 2);
        let tmp0 = c7 * -R_0_720959822 + c5 * R_0_850430095 + c3 * -R_1_272758580 + c1 * R_3_624509785;
        ws[c] = descale(tmp10 + tmp0, CONST_BITS - PASS1_BITS + 2);
        ws[8 + c] = descale(tmp10 - tmp0, CONST_BITS - PASS1_BITS + 2);
    }
    let mut out = [0u8; 4];
    for r in 0..2 {
        let w = &ws[r * 8..r * 8 + 8];
        let tmp10 = w[0] << (CONST_BITS + 2);
        let tmp0 = w[7] * -R_0_720959822 + w[5] * R_0_850430095 + w[3] * -R_1_272758580 + w[1] * R_3_624509785;
        out[r * 2] = clamp(descale(tmp10 + tmp0, CONST_BITS + PASS1_BITS + 3 + 2).0.wrapping_add(128));
        out[r * 2 + 1] = clamp(descale(tmp10 - tmp0, CONST_BITS + PASS1_BITS + 3 + 2).0.wrapping_add(128));
    }
    out
}
