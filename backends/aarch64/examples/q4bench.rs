//! Speed of the Q4_0 kernels without `FEAT_DotProd`, on one core.
//!
//! ```text
//! q4bench [cols] [rows]
//! ```
//!
//! Prints the best of several batches as nanoseconds and weight GB/s, for one token (GEMV) and for a batch of
//! eight tokens (GEMM). A small matrix stays in cache and shows the arithmetic; a large one adds memory.

use backend_aarch64::{matmul, Aarch64};
use compute::{
    q4_0x4_scratch_bytes, repack_q4_0x4, GgmlType, WeightMatrix, Q4_0_BLOCK_BYTES,
    Q8_0_BLOCK_BYTES, QK,
};
use platform_api::CpuFeatures;
use std::hint::black_box;
use std::time::Instant;

fn noise(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect()
}

/// Random blocks with a plain scale of 2^-6, so that no NaN or subnormal distorts the timing.
fn blocks(count: usize, bytes: usize, seed: u64) -> Vec<u8> {
    let mut data = noise(count * bytes, seed);
    for b in data.chunks_exact_mut(bytes) {
        b[..2].copy_from_slice(&0x2400u16.to_le_bytes());
    }
    data
}

fn main() {
    let arg = |i: usize, default: usize| {
        std::env::args()
            .nth(i)
            .map_or(default, |v| v.parse().expect("a number"))
    };
    let (cols, rows) = (arg(1, 1024), arg(2, 64));
    let nb = cols / QK;
    let weights = blocks(rows * nb, Q4_0_BLOCK_BYTES, 1);
    let mut packed = weights.clone();
    let mut scratch = vec![0u8; q4_0x4_scratch_bytes(cols).expect("whole blocks")];
    assert!(repack_q4_0x4(
        &mut packed,
        rows,
        cols,
        0..rows / 4,
        &mut scratch
    ));
    let plain = WeightMatrix::new(GgmlType::Q4_0, rows, cols, &weights).expect("shape");
    let packed = WeightMatrix::new(GgmlType::Q4_0x4, rows, cols, &packed).expect("shape");
    let backend = Aarch64::new(CpuFeatures {
        neon: true,
        ..CpuFeatures::default()
    });
    for (name, w, tokens) in [
        ("plain ", &plain, 1usize),
        ("packed", &packed, 1),
        ("plain ", &plain, 8),
        ("packed", &packed, 8),
    ] {
        let x = vec![0f32; tokens * cols];
        let xq = blocks(tokens * nb, Q8_0_BLOCK_BYTES, 2);
        let mut out = vec![0f32; tokens * rows];
        let mut run = || {
            matmul(
                &backend,
                w,
                &x,
                Some(black_box(&xq)),
                None,
                tokens,
                0..rows,
                &mut out,
            );
            black_box(&out);
        };
        run();
        let mut best = f64::INFINITY;
        let reps = (200_000_000 / (weights.len() * tokens * 2)).max(1);
        for _ in 0..12 {
            let t = Instant::now();
            for _ in 0..reps {
                run();
            }
            best = best.min(t.elapsed().as_secs_f64() / reps as f64);
        }
        let blocks_done = (rows * nb * tokens) as f64;
        println!(
            "{name} tokens={tokens} {cols}x{rows}: {:.2} ns/block, {:.2} GB/s of weights",
            best * 1e9 / blocks_done,
            blocks_done * Q4_0_BLOCK_BYTES as f64 / best / 1e9
        );
    }
}
