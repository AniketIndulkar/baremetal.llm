//! Loads a language model that is already in memory and writes an answer.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use backend_aarch64::Aarch64;
use compute::GgmlType;
use inference_core::{KvType, Model, Sampler, SamplerConfig, Session, SessionOptions, StepHook};
use model_format::{Gguf, Limits, MetaValue};
use platform_api::WorkerPool;
use platform_qemu_virt::cpu;
use tokenizer::{Tokenizer, Utf8Stream};

use crate::hw::{self, now_ms};
use crate::log::log;

const CONTEXT: usize = 1024;

/// A model inside the kernel, empty if it was built without one. Writable: its
/// weights are rearranged where they are. Aligned as its tensors want.
#[repr(C, align(64))]
struct Embedded<T: ?Sized>(T);
static mut EMBEDDED: Embedded<[u8; include_bytes!(concat!(env!("OUT_DIR"), "/model.gguf")).len()]> =
    Embedded(*include_bytes!(concat!(env!("OUT_DIR"), "/model.gguf")));

/// The model inside the kernel.
///
/// # Safety
/// Call it once: the slice is the only access to it.
pub unsafe fn embedded() -> &'static mut [u8] {
    // SAFETY: the caller promises there is no other reference.
    unsafe {
        let model = &raw mut EMBEDDED;
        &mut (*model).0
    }
}

/// What the model file says about itself.
pub struct About {
    pub name: String,
    pub parameters: u64,
    pub kind: &'static str,
    pub layers: usize,
    pub bytes: usize,
}

fn about(gguf: &Gguf<'_>, bytes: usize, layers: usize) -> About {
    let name = match gguf.get("general.name") {
        Some(MetaValue::Str(name)) => String::from(name),
        _ => String::from("no name"),
    };
    let count = |four_bits: bool| -> u64 {
        gguf.tensors()
            .iter()
            .filter(|t| !four_bits || t.ty == GgmlType::Q4_0)
            .map(|t| t.n_elements())
            .sum()
    };
    let parameters = count(false);
    About {
        name,
        parameters,
        kind: if count(true) * 10 > parameters * 9 {
            "4-bit"
        } else {
            "mixed"
        },
        layers,
        bytes,
    }
}

/// How far an answer is.
#[derive(Clone, Copy)]
pub struct Progress {
    pub tokens: usize,
    pub write_ms: u64,
}

pub struct Answer {
    pub prompt_tokens: usize,
    pub tokens: usize,
    pub load_ms: u64,
    pub read_ms: u64,
    pub write_ms: u64,
}

/// Tokens per second, times ten.
pub fn rate(tokens: usize, ms: u64) -> u64 {
    tokens as u64 * 10_000 / ms.max(1)
}

/// Keeps the watchdog quiet between layers and stops a run that takes too long.
struct Alive {
    until: u64,
}
impl StepHook for Alive {
    fn between_layers(&mut self, _: usize) -> bool {
        hw::pet_watchdog();
        now_ms() < self.until
    }
}

/// A model ready to answer.
pub struct Loaded<'a> {
    pub about: About,
    model: Model<'a>,
    tokenizer: Tokenizer,
    backend: Aarch64,
    load_ms: u64,
}

/// Loads the model file in `bytes`, whose weights are rearranged where they
/// are. `step` is told what is being done.
pub fn load<'a>(bytes: &'a mut [u8], step: &mut dyn FnMut(&str)) -> Result<Loaded<'a>, String> {
    let (start, size) = (now_ms(), bytes.len());
    let mut alive = Alive { until: u64::MAX };
    let limits = Limits::default();
    step("arranging the weights for this chip");
    let packed = inference_core::repack::repack_q4_0x4(&mut [&mut *bytes], &limits, &mut || {
        alive.between_layers(0)
    })
    .map_err(|e| format!("repack: {e:?}"))?;
    step("reading the vocabulary");
    let gguf = Gguf::parse(bytes, &limits).map_err(|e| format!("model file: {e:?}"))?;
    let tokenizer = Tokenizer::from_gguf(&gguf).map_err(|e| format!("tokenizer: {e:?}"))?;
    hw::pet_watchdog();
    let mut model = Model::load(&gguf).map_err(|e| format!("model: {e:?}"))?;
    model
        .adopt_q4_0x4(&packed)
        .map_err(|e| format!("weights: {e:?}"))?;
    Ok(Loaded {
        about: about(&gguf, size, model.config.n_layers),
        model,
        tokenizer,
        backend: Aarch64::new(cpu::detect_features().0),
        load_ms: now_ms() - start,
    })
}

impl Loaded<'_> {
    /// Answers `question` in at most `limit` tokens and `seconds`. `emit` gets
    /// the text as it is written, and returns whether to go on.
    pub fn answer(
        &self,
        pool: &dyn WorkerPool,
        question: &str,
        limit: usize,
        seconds: u64,
        step: &mut dyn FnMut(&str),
        emit: &mut dyn FnMut(&str, Progress) -> bool,
    ) -> Result<Answer, String> {
        let (model, tokenizer, backend) = (&self.model, &self.tokenizer, &self.backend);
        let mut alive = Alive {
            until: now_ms() + seconds * 1000,
        };
        // Qwen's chat format, with the thinking part left empty. A plain model
        // carries on from the text itself.
        let prompt = if model.is_qwen35() {
            format!("<|im_start|>user\n{question}<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n")
        } else {
            String::from(question)
        };
        let context = CONTEXT.min(model.config.max_seq_len);
        let mut tokens = Vec::new();
        tokenizer
            .encode(&prompt, tokenizer.add_bos, context / 2, &mut tokens)
            .map_err(|e| format!("question: {e:?}"))?;
        // The question and the answer share the context.
        let limit = limit.min(context - tokens.len());
        let options = SessionOptions {
            context_len: context,
            max_bytes: 1 << 30,
            kv_type: KvType::F32,
        };
        let mut session = Session::new(model, options).map_err(|e| format!("session: {e:?}"))?;

        step("reading the question");
        let t = now_ms();
        session
            .prefill(&tokens, backend, pool, &mut alive)
            .map_err(|e| format!("reading: {e:?}"))?;
        let read_ms = now_ms() - t;

        step("writing");
        let mut sampler = Sampler::new(SamplerConfig::GREEDY, model.config.vocab_size);
        let mut stream = Utf8Stream::default();
        let mut piece = Vec::new();
        let mut written = Vec::new();
        let t = now_ms();
        let mut next = sampler.sample(session.logits());
        let mut go_on = true;
        while go_on && written.len() < limit && Some(next) != tokenizer.eos {
            written.push(next);
            piece.clear();
            tokenizer.piece_bytes(next, &mut piece);
            let progress = Progress {
                tokens: written.len(),
                write_ms: now_ms() - t,
            };
            stream.push(&piece, &mut |s| go_on &= emit(s, progress));
            crate::cores::check_stacks();
            session
                .decode(next, backend, pool, &mut alive)
                .map_err(|e| format!("writing: {e:?}"))?;
            next = sampler.sample(session.logits());
        }
        log!("PROMPT {tokens:?}");
        log!("TOKENS {written:?}");
        Ok(Answer {
            prompt_tokens: tokens.len(),
            tokens: written.len(),
            load_ms: self.load_ms,
            read_ms,
            write_ms: now_ms() - t,
        })
    }
}
