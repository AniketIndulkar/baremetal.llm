//! Loads a language model that is already in memory and writes an answer.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use backend_aarch64::Aarch64;
use backend_api::{CpuExecutor, OpCounters};
use compute::GgmlType;
use inference_core::audio::AudioEncoder;
use inference_core::chat::{self, ChatTemplate};
use inference_core::{KvType, Model, Sampler, SamplerConfig, Session, SessionOptions, StepHook};
use model_format::{Gguf, Limits, MetaValue};
use platform_api::WorkerPool;
use platform_qemu_virt::cpu;
use tokenizer::{Tokenizer, Utf8Stream};

use crate::hw::{self, now_ms};
use crate::log::log;

const CONTEXT: usize = 1024;
/// The model's own words for dictation, as a system message. Asked by a user to
/// write down a question, it answers the question.
const WRITE_DOWN: &str = "Perform ASR.";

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

/// The part of a speech model that turns sound into what the model reads.
pub struct Ears<'a>(AudioEncoder<'a>);

/// Whether the file holds such a part, and not a model.
pub fn is_ears(bytes: &[u8]) -> bool {
    Gguf::parse(bytes, &Limits::default())
        .is_ok_and(|g| matches!(g.get("general.architecture"), Some(MetaValue::Str("clip"))))
}

impl<'a> Ears<'a> {
    pub fn load(bytes: &'a mut [u8]) -> Result<Self, String> {
        let limits = Limits::default();
        let mut alive = Alive { until: u64::MAX };
        let packed =
            inference_core::repack::repack_q4_0x4(&mut [&mut *bytes], &limits, &mut || {
                alive.between_layers(0)
            })
            .map_err(|e| format!("repack: {e:?}"))?;
        let gguf = Gguf::parse(bytes, &limits).map_err(|e| format!("encoder file: {e:?}"))?;
        let mut encoder = AudioEncoder::load(&gguf).map_err(|e| format!("encoder: {e:?}"))?;
        encoder
            .adopt_q4_0x4(&packed)
            .map_err(|e| format!("weights: {e:?}"))?;
        Ok(Self(encoder))
    }
}

/// What the model is given.
#[derive(Clone, Copy)]
pub enum Ask<'q> {
    /// A question to answer.
    Text(&'q str),
    /// Somebody speaking, to write down: samples of 16 kHz.
    Sound(&'q Ears<'q>, &'q [f32]),
}

/// A model ready to answer.
pub struct Loaded<'a> {
    pub about: About,
    model: Model<'a>,
    tokenizer: Tokenizer,
    template: ChatTemplate,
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
    let template = match gguf.get("tokenizer.chat_template") {
        Some(MetaValue::Str(template)) => ChatTemplate::detect(Some(template)),
        _ => ChatTemplate::Raw,
    };
    Ok(Loaded {
        template,
        about: about(&gguf, size, model.config.n_layers),
        model,
        tokenizer,
        backend: Aarch64::new(cpu::detect_features().0),
        load_ms: now_ms() - start,
    })
}

impl Loaded<'_> {
    /// Whether it can be given [`Ears`].
    pub fn can_hear(&self) -> bool {
        self.model.is_lfm3() && self.tokenizer.token_id("<|image|>").is_some()
    }

    /// The model's chat format around a question. A plain model carries on
    /// from the text itself.
    fn prompt(&self, question: &str) -> Result<Vec<u32>, String> {
        let tokenizer = &self.tokenizer;
        if self.model.is_lfm3() {
            return Ok(chat::user_turn_tokens(
                self.template,
                tokenizer,
                question,
                true,
            ));
        }
        // Qwen's, with the thinking part left empty.
        let prompt = if self.model.is_qwen35() {
            format!("<|im_start|>user\n{question}<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n")
        } else {
            String::from(question)
        };
        let mut tokens = Vec::new();
        tokenizer
            .encode(&prompt, tokenizer.add_bos, CONTEXT / 2, &mut tokens)
            .map_err(|e| format!("question: {e:?}"))?;
        Ok(tokens)
    }

    /// The tokens for a sound to be written down, with room for the sound, and
    /// where that room begins.
    fn sound_prompt(&self, samples: usize) -> Result<(Vec<u32>, usize), String> {
        let rows = AudioEncoder::tokens(samples).ok_or("the recording is too long")?;
        let id = |name| {
            let id = self.tokenizer.token_id(name);
            id.ok_or("this model takes text only")
        };
        let mut tokens = Vec::new();
        tokens.extend(self.tokenizer.bos);
        let words = |text: &str, tokens: &mut Vec<u32>| {
            let encoded = self.tokenizer.encode(text, false, CONTEXT, tokens);
            encoded.map_err(|e| format!("question: {e:?}"))
        };
        let before = format!("<|im_start|>system\n{WRITE_DOWN}<|im_end|>\n<|im_start|>user\n");
        words(&before, &mut tokens)?;
        tokens.push(id("<|vision_start|>")?);
        let at = tokens.len();
        tokens.extend(core::iter::repeat_n(id("<|image|>")?, rows));
        tokens.push(id("<|vision_end|>")?);
        let after = "<|im_end|>\n<|im_start|>assistant\n<think></think>";
        words(after, &mut tokens)?;
        Ok((tokens, at))
    }

    /// Answers `ask` in at most `limit` tokens and `seconds`. `emit` gets the
    /// text as it is written, and returns whether to go on.
    pub fn answer(
        &self,
        pool: &dyn WorkerPool,
        ask: Ask<'_>,
        limit: usize,
        seconds: u64,
        step: &mut dyn FnMut(&str),
        emit: &mut dyn FnMut(&str, Progress) -> bool,
    ) -> Result<Answer, String> {
        let (model, tokenizer, backend) = (&self.model, &self.tokenizer, &self.backend);
        let mut alive = Alive {
            until: now_ms() + seconds * 1000,
        };
        let (tokens, heard) = match ask {
            Ask::Text(question) => (self.prompt(question)?, None),
            Ask::Sound(ears, samples) => {
                let (tokens, at) = self.sound_prompt(samples.len())?;
                step("listening to the recording");
                let counters = OpCounters::new();
                let backend: &dyn compute::Backend = backend;
                let exec = CpuExecutor::new(backend, &counters);
                let rows = ears
                    .0
                    .encode(&exec, pool, samples, &mut |step, _| {
                        alive.between_layers(step)
                    })
                    .map_err(|e| format!("listening: {e:?}"))?;
                (tokens, Some((at, rows)))
            }
        };
        let context = CONTEXT.min(model.config.max_seq_len);
        if tokens.len() > context / 2 {
            return Err(String::from("the question is too long"));
        }
        // The question and the answer share the context.
        let limit = limit.min(context - tokens.len());
        let stop = chat::end_of_turn_token(self.template, tokenizer);
        let options = SessionOptions {
            context_len: context,
            max_bytes: 1 << 30,
            kv_type: KvType::F32,
        };
        let mut session = Session::new(model, options).map_err(|e| format!("session: {e:?}"))?;

        if let Some((at, rows)) = heard {
            session
                .set_media(at, rows)
                .map_err(|e| format!("sound: {e:?}"))?;
        }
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
        let ends = |token| [tokenizer.eos, stop].contains(&Some(token));
        while go_on && written.len() < limit && !ends(next) {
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
