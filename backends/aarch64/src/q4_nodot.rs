//! `Q4_0x4` kernels for CPUs without `FEAT_DotProd` (Cortex-A75/A55 as in the
//! Snapdragon 845).
//!
//! A chunk of the packed layout holds four weights for each of four rows, so
//! one `SMLAL`/`SMLAL2` pair against a repeated 4-byte piece of the activation
//! advances all four rows by four weights. Q4_0 weights are in `-8..=7`, so a
//! product is at most 1024 in magnitude: the eight products a lane collects
//! over a block (8192) and the pairwise sum after it (16384) fit `i16`, and
//! one widening add finishes the block. The sums are exact, and the float
//! operations are those of the other Q4_0 paths in the same order, so results
//! are bit-identical to them.

use crate::neon::{ld_u8x16, load_group_scales, load_s8x16, load_scale, st_f32x4};
use compute::{WeightMatrix, Q4_0X4_GROUP_BLOCK_BYTES, Q8_0_BLOCK_BYTES, QK};
use core::arch::aarch64::*;
use core::ops::Range;

/// The weights of one block of a 4-row group as signed values: chunks `0..4`
/// are elements `0..16`, chunks `4..8` elements `16..32`.
///
/// # Safety
/// Requires `neon`; `bp` must be valid for 72 readable bytes.
#[inline]
#[target_feature(enable = "neon")]
unsafe fn unpack(bp: *const u8) -> [int8x16_t; 8] {
    // SAFETY: four 16-byte chunks follow the 8 bytes of scales.
    let q = unsafe { [8, 24, 40, 56].map(|o| vreinterpretq_s8_u8(ld_u8x16(bp.add(o)))) };
    // The packed nibbles are already two's complement (`(n - 8) & 15`), so
    // arithmetic shifts sign-extend them.
    let lo = |v| vshrq_n_s8::<4>(vshlq_n_s8::<4>(v));
    let hi = |v| vshrq_n_s8::<4>(v);
    [
        lo(q[0]),
        lo(q[1]),
        lo(q[2]),
        lo(q[3]),
        hi(q[0]),
        hi(q[1]),
        hi(q[2]),
        hi(q[3]),
    ]
}

/// The activation block at `xb`, each 4-byte piece repeated four times.
///
/// # Safety
/// Requires `neon`; `xb` must be valid for 34 readable bytes.
#[inline]
#[target_feature(enable = "neon")]
unsafe fn spread(xb: *const u8) -> [int8x16_t; 8] {
    // SAFETY: a Q8_0 block is a 2-byte scale and 32 values.
    let (a, b) = unsafe { (load_s8x16(xb.add(2)), load_s8x16(xb.add(18))) };
    let (a, b) = (vreinterpretq_s32_s8(a), vreinterpretq_s32_s8(b));
    [
        vreinterpretq_s8_s32(vdupq_laneq_s32::<0>(a)),
        vreinterpretq_s8_s32(vdupq_laneq_s32::<1>(a)),
        vreinterpretq_s8_s32(vdupq_laneq_s32::<2>(a)),
        vreinterpretq_s8_s32(vdupq_laneq_s32::<3>(a)),
        vreinterpretq_s8_s32(vdupq_laneq_s32::<0>(b)),
        vreinterpretq_s8_s32(vdupq_laneq_s32::<1>(b)),
        vreinterpretq_s8_s32(vdupq_laneq_s32::<2>(b)),
        vreinterpretq_s8_s32(vdupq_laneq_s32::<3>(b)),
    ]
}

/// Exact sums `[r0, r1, r2, r3]` of one block.
///
/// # Safety
/// Requires `neon`; operands are register values.
#[inline]
#[target_feature(enable = "neon")]
unsafe fn sums(w: &[int8x16_t; 8], x: &[int8x16_t; 8]) -> int32x4_t {
    let mut r01 = vmull_s8(vget_low_s8(w[0]), vget_low_s8(x[0]));
    let mut r23 = vmull_high_s8(w[0], x[0]);
    for k in 1..8 {
        r01 = vmlal_s8(r01, vget_low_s8(w[k]), vget_low_s8(x[k]));
        r23 = vmlal_high_s8(r23, w[k], x[k]);
    }
    vpaddlq_s16(vpaddq_s16(r01, r23))
}

/// `G` groups of four rows times `N` tokens. Token `t` of group `g` goes to
/// `out[t * stride + 4 * g..][..4]`.
///
/// # Safety
/// Requires `neon`. `gp` points at `G` consecutive groups of `nb` blocks,
/// `xp` at `N` activation rows of `nb` blocks each, and `out` at `N` rows
/// of at least `4 * G` values that are `stride` apart.
#[inline]
#[target_feature(enable = "neon")]
unsafe fn tile<const G: usize, const N: usize>(
    gp: *const u8,
    nb: usize,
    xp: *const u8,
    out: *mut f32,
    stride: usize,
) {
    let mut acc = [[vdupq_n_f32(0.0); G]; N];
    for b in 0..nb {
        // SAFETY: all offsets stay inside the buffers described above.
        unsafe {
            let bp: [*const u8; G] =
                core::array::from_fn(|g| gp.add((g * nb + b) * Q4_0X4_GROUP_BLOCK_BYTES));
            let w = bp.map(|p| unpack(p));
            let d = bp.map(|p| load_group_scales(p));
            for (t, acc) in acc.iter_mut().enumerate() {
                let xb = xp.add((t * nb + b) * Q8_0_BLOCK_BYTES);
                let x = spread(xb);
                let dx = load_scale(xb);
                for g in 0..G {
                    let scale = vmulq_n_f32(d[g], dx);
                    let product = vmulq_f32(vcvtq_f32_s32(sums(&w[g], &x)), scale);
                    acc[g] = vaddq_f32(acc[g], product);
                }
            }
        }
    }
    for (t, acc) in acc.iter().enumerate() {
        for (g, a) in acc.iter().enumerate() {
            // SAFETY: `out` holds `N` rows of `4 * G` values.
            unsafe { st_f32x4(out.add(t * stride + 4 * g), *a) };
        }
    }
}

/// One row outside a whole aligned group.
fn row(w: &WeightMatrix<'_>, r: usize, xq: &[u8]) -> f32 {
    let mut acc = 0f32;
    for (b, xb) in xq.chunks_exact(Q8_0_BLOCK_BYTES).enumerate() {
        let block = w.q4_0_block(r, b);
        let mut sum = 0i32;
        for (j, &q) in block[2..].iter().enumerate() {
            sum += (i32::from(q & 15) - 8) * i32::from(xb[2 + j] as i8);
            sum += (i32::from(q >> 4) - 8) * i32::from(xb[18 + j] as i8);
        }
        // SAFETY: both blocks start with their 2-byte scale.
        let scale = unsafe { load_scale(block.as_ptr()) * load_scale(xb.as_ptr()) };
        acc += sum as f32 * scale;
    }
    acc
}

/// `Q4_0x4` weights times `tokens` Q8_0 activation rows.
///
/// # Safety
/// Requires `neon`; `w` is `Q4_0x4`, `xq` holds `tokens` rows of
/// `w.cols() / 32` blocks, `rows` lies inside `w` and `out` has
/// `tokens * rows.len()` values.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn matmul(
    w: &WeightMatrix<'_>,
    xq: &[u8],
    tokens: usize,
    rows: Range<usize>,
    out: &mut [f32],
) {
    let nb = w.cols() / QK;
    let qrow = nb * Q8_0_BLOCK_BYTES;
    let n = rows.len();
    let full = w.rows() / 4 * 4;
    let mut i = 0;
    while i < n {
        let r = rows.start + i;
        if !r.is_multiple_of(4) || r + 4 > full || i + 4 > n {
            for t in 0..tokens {
                out[t * n + i] = row(w, r, &xq[t * qrow..(t + 1) * qrow]);
            }
            i += 1;
            continue;
        }
        let two = r + 8 <= full && i + 8 <= n;
        let mut t = 0;
        while t < tokens {
            // SAFETY: groups `r / 4` (and the next one if `two`) are whole and
            // inside `w`; `t + N <= tokens` and `i + 4 * G <= n` for each tile.
            unsafe {
                let gp = w.data().as_ptr().add(r * w.row_bytes());
                let xp = xq.as_ptr().add(t * qrow);
                let op = out.as_mut_ptr().add(t * n + i);
                if t + 4 <= tokens {
                    if two {
                        tile::<2, 4>(gp, nb, xp, op, n);
                    } else {
                        tile::<1, 4>(gp, nb, xp, op, n);
                    }
                    t += 4;
                } else {
                    if two {
                        tile::<2, 1>(gp, nb, xp, op, n);
                    } else {
                        tile::<1, 1>(gp, nb, xp, op, n);
                    }
                    t += 1;
                }
            }
        }
        i += if two { 8 } else { 4 };
    }
}
