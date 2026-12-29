//! Rewrites a mixed "Q4_0" GGUF so that every Q4_1, Q5_K and Q6_K matrix becomes plain Q4_0, and adds the
//! `qwen35.nextn_predict_layers = 0` key that baremetal.llm requires.
//!
//! The SD845 has no SDOT instruction, and without it the engine only has fast code for Q4_0 and Q8_0.
//! Re-quantizing an already quantized file costs some quality, so use this for speed tests; for real use,
//! quantize from the original F16 weights.
//!
//! A model that is F32 throughout (Stories15M) gets its matrices turned into Q4_0 too.
//!
//! Usage: to-q4-0 INPUT.gguf OUTPUT.gguf
use compute::{dequantize_row, GgmlType};
use std::{env, fs, fs::File, io::BufWriter, io::Write};

const ALIGN: usize = 32;
const NEXTN: &str = "qwen35.nextn_predict_layers";

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> &'a [u8] {
        let out = &self.data[self.at..self.at + n];
        self.at += n;
        out
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.bytes(4).try_into().unwrap())
    }
    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.bytes(8).try_into().unwrap())
    }
    fn string(&mut self) -> &'a str {
        let n = self.u64() as usize;
        std::str::from_utf8(self.bytes(n)).expect("UTF-8 name")
    }
    fn skip_value(&mut self, ty: u32) {
        match ty {
            0 | 1 | 7 => self.at += 1,
            2 | 3 => self.at += 2,
            4..=6 => self.at += 4,
            10..=12 => self.at += 8,
            8 => {
                let n = self.u64() as usize;
                self.at += n;
            }
            9 => {
                let elem = self.u32();
                for _ in 0..self.u64() {
                    self.skip_value(elem);
                }
            }
            _ => panic!("unknown metadata type {ty}"),
        }
    }
}

struct Tensor<'a> {
    name: &'a str,
    dims: Vec<u64>,
    ty: u32,
    offset: usize,
}

/// (bytes per block, values per block)
fn block(ty: u32) -> (usize, usize) {
    match ty {
        0 => (4, 1),
        1 => (2, 1),
        2 => (18, 32),
        3 => (20, 32),
        8 => (34, 32),
        13 => (176, 256),
        14 => (210, 256),
        _ => panic!("tensor type {ty} is not handled"),
    }
}

impl Tensor<'_> {
    fn converts(&self, floats: bool) -> bool {
        let matrix = self.dims.len() == 2 && self.dims[0] % 32 == 0 && self.dims[1] >= 4;
        matches!(self.ty, 3 | 13 | 14) || (floats && self.ty == 0 && matrix)
    }
    fn size_as(&self, ty: u32) -> usize {
        let (bytes, values) = block(ty);
        self.dims.iter().product::<u64>() as usize / values * bytes
    }
}

/// Same rounding as ggml's reference Q4_0: the value with the largest magnitude maps to -8.
fn quantize_q4_0(x: &[f32], out: &mut Vec<u8>) {
    for b in x.chunks_exact(32) {
        let peak = b
            .iter()
            .copied()
            .fold(0f32, |m, v| if v.abs() > m.abs() { v } else { m });
        let scale = peak / -8.0;
        let inv = if scale == 0.0 { 0.0 } else { 1.0 / scale };
        let q = |v: f32| ((v * inv + 8.5) as u8).min(15);
        out.extend_from_slice(&f32_to_f16(scale).to_le_bytes());
        out.extend((0..16).map(|i| q(b[i]) | q(b[i + 16]) << 4));
    }
}

/// Round-to-nearest-even conversion; block scales are always finite and far below the f16 maximum.
fn f32_to_f16(v: f32) -> u16 {
    let sign = ((v.to_bits() >> 16) & 0x8000) as u16;
    let a = v.abs();
    assert!(a < 65504.0, "scale out of range");
    let magnitude = if a < 6.103_515_6e-5 {
        (a * 16_777_216.0).round_ties_even() as u32
    } else {
        let bits = a.to_bits() - (112 << 23);
        let (base, rest) = (bits >> 13, bits & 0x1fff);
        base + u32::from(rest > 0x1000 || (rest == 0x1000 && base & 1 == 1))
    };
    sign | magnitude as u16
}

fn pad(n: usize) -> usize {
    n.next_multiple_of(ALIGN)
}

fn main() {
    let args: Vec<String> = env::args().collect();
    assert_eq!(args.len(), 3, "usage: to-q4-0 INPUT.gguf OUTPUT.gguf");
    let data = fs::read(&args[1]).expect("read input");
    let mut r = Reader { data: &data, at: 0 };
    assert_eq!(r.bytes(4), b"GGUF");
    assert_eq!(r.u32(), 3, "GGUF version");
    let (n_tensors, n_kv) = (r.u64(), r.u64());

    let kv_start = r.at;
    let mut has_nextn = false;
    let mut qwen = false;
    for _ in 0..n_kv {
        let key = r.string();
        assert_ne!(key, "general.alignment", "custom alignment is not handled");
        has_nextn |= key == NEXTN;
        qwen |= key.starts_with("qwen35.");
        let ty = r.u32();
        r.skip_value(ty);
    }
    let kv = &data[kv_start..r.at];

    let tensors: Vec<Tensor> = (0..n_tensors)
        .map(|_| Tensor {
            name: r.string(),
            dims: (0..r.u32()).map(|_| r.u64()).collect(),
            ty: r.u32(),
            offset: r.u64() as usize,
        })
        .collect();
    let base = pad(r.at);
    let floats = tensors.iter().all(|t| t.ty == 0);
    let add_nextn = qwen && !has_nextn;

    let mut head = Vec::new();
    head.extend_from_slice(b"GGUF");
    head.extend_from_slice(&3u32.to_le_bytes());
    head.extend_from_slice(&n_tensors.to_le_bytes());
    head.extend_from_slice(&(n_kv + u64::from(add_nextn)).to_le_bytes());
    head.extend_from_slice(kv);
    if add_nextn {
        head.extend_from_slice(&(NEXTN.len() as u64).to_le_bytes());
        head.extend_from_slice(NEXTN.as_bytes());
        head.extend_from_slice(&4u32.to_le_bytes());
        head.extend_from_slice(&0u32.to_le_bytes());
    }
    let mut offset = 0;
    for t in &tensors {
        let ty = if t.converts(floats) { 2 } else { t.ty };
        head.extend_from_slice(&(t.name.len() as u64).to_le_bytes());
        head.extend_from_slice(t.name.as_bytes());
        head.extend_from_slice(&(t.dims.len() as u32).to_le_bytes());
        t.dims
            .iter()
            .for_each(|d| head.extend_from_slice(&d.to_le_bytes()));
        head.extend_from_slice(&ty.to_le_bytes());
        head.extend_from_slice(&(offset as u64).to_le_bytes());
        offset += pad(t.size_as(ty));
    }
    head.resize(pad(head.len()), 0);

    let mut out = BufWriter::new(File::create(&args[2]).expect("create output"));
    out.write_all(&head).unwrap();
    for t in &tensors {
        let src = &data[base + t.offset..][..t.size_as(t.ty)];
        let mut bytes = Vec::new();
        if t.converts(floats) {
            let ty = GgmlType::from_id(t.ty).unwrap();
            let width = t.dims[0] as usize;
            let (block_bytes, values) = block(t.ty);
            let (mut row, mut err, mut power) = (vec![0f32; width], 0f64, 0f64);
            for packed in src.chunks_exact(width / values * block_bytes) {
                if t.ty == 0 {
                    for (v, b) in row.iter_mut().zip(packed.chunks_exact(4)) {
                        *v = f32::from_le_bytes(b.try_into().unwrap());
                    }
                } else {
                    dequantize_row(ty, packed, &mut row);
                }
                let start = bytes.len();
                quantize_q4_0(&row, &mut bytes);
                let mut back = vec![0f32; width];
                dequantize_row(GgmlType::Q4_0, &bytes[start..], &mut back);
                for (a, b) in row.iter().zip(&back) {
                    err += f64::from(a - b).powi(2);
                    power += f64::from(*a).powi(2);
                }
            }
            println!(
                "{:<28} {ty:?} -> Q4_0, relative error {:.3}",
                t.name,
                (err / power).sqrt()
            );
        } else {
            bytes.extend_from_slice(src);
        }
        bytes.resize(pad(bytes.len()), 0);
        out.write_all(&bytes).unwrap();
    }
    out.flush().unwrap();
}
