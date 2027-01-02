//! Native Rust inference for zenz (GPT-2) kana-kanji conversion models,
//! used to rerank and refine the lattice converter's candidates.
//!
//! zenz-v3 prompt format:
//! `[\u{EE02}<left context>]\u{EE00}<reading in katakana>\u{EE01}<output></s>`

#[cfg(not(target_endian = "little"))]
compile_error!("sweet-zenz requires a little-endian target");

pub mod kernels;
pub mod model;
pub mod tokenizer;

use std::borrow::Cow;
use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use sweet_engine::dict::{TECH_TERMS, VRCHAT_TERMS};

pub use model::{KvCache, Model};
pub use tokenizer::Tokenizer;

const INPUT_TAG: char = '\u{EE00}';
const OUTPUT_TAG: char = '\u{EE01}';
const CONTEXT_TAG: char = '\u{EE02}';
/// Left context is limited to its last N characters (extended by up to 4
/// characters when the cut would otherwise split a contiguous kanji compound,
/// and clamped dynamically to the loaded model's positional window).
pub const MAX_CONTEXT_CHARS: usize = 32;
const DEFAULT_CONTEXT_CHARS: usize = 16;

#[derive(Clone, Debug)]
enum CachedGreedy {
    /// Greedy decoding reached `EOS` inside the scored candidate trie.
    Complete { tokens: Vec<u32>, score: f32 },
    /// Greedy decoding followed the trie for `prefix.len() - 1` tokens and
    /// exited at `*prefix.last()` with cumulative log-prob `prefix_score`
    /// (an exact upper bound on the finished greedy log-probability).
    Exited { prefix: Vec<u32>, prefix_score: f32 },
}

// Retain a few recent scoring passes for edits without duplicating their KV
// tensors. Only the newest pass can supply a greedy trace. Generation and
// explicit release invalidate the whole history.
const SCORE_HISTORY: usize = 4;

struct ScoreSnapshot {
    ids: Vec<u32>,
    prompt_len: usize,
    candidates: Vec<Vec<u32>>,
    mode: (bool, bool, bool),
    scores: Vec<f32>,
    offset: f32,
    trie: Option<ScoredTrie>,
}

/// Scores for every stopping point in a previously evaluated candidate trie.
/// Only valid under the exact prompt and shared trunk. The root is the last
/// prompt/trunk node, and the scores include EOS even at internal nodes.
struct ScoredTrie {
    root: usize,
    children: tokenizer::PairMap<(u32, u32), usize>,
    scores: Vec<f32>,
}

impl ScoredTrie {
    fn lookup(&self, suffix: &[u32]) -> Option<f32> {
        let mut node = self.root;
        for &token in suffix {
            node = *self.children.get(&(node as u32, token))?;
        }
        Some(self.scores[node - self.root])
    }
}

const PRESSURE_KV_BYTES: usize = 1024 * 1024;

struct PrefixCache {
    history: std::collections::VecDeque<ScoreSnapshot>,
    tokens: Vec<u32>,
    /// Number of leading tokens in `tokens` that belong to the prompt itself
    /// (up to and including `OUTPUT_TAG`). Any trailing tokens in `tokens` are
    /// shared-prefix or accepted greedy output tokens whose causal KV states
    /// are also valid in `kv`.
    prompt_len: usize,
    kv: KvCache,
    /// Greedy next token `(token, log_prob)` predicted from `tokens[prompt_len - 1]`.
    next_greedy: Option<(u32, f32)>,
    /// Exact greedy path traced through the candidate trie during `score_tokens`.
    cached_greedy: Option<CachedGreedy>,
    /// Exact absolute log-probabilities (including EOS) of candidates evaluated
    /// during `score_tokens` with `check_greedy = true`.
    cand_scores: Vec<(Vec<u32>, f32)>,
}

pub struct Zenz {
    pub tokenizer: Tokenizer,
    pub model: Model,
    /// Prepend BOS to prompts.
    pub add_bos: bool,
    /// Single-slot KV cache for the prompt prefix so incremental live
    /// conversions reuse K/V states for the unchanged left context & reading.
    prefix_cache: Mutex<Option<PrefixCache>>,
    /// Character count of each vocabulary token's decoded piece, used for
    /// incremental `max_chars` pruning and char-aligned draft resync.
    token_char_len: Vec<u16>,
    /// Tokens whose decoded piece contains an ASCII control character,
    /// allowing instant early-stop on degenerate decode.
    invalid_token: Vec<bool>,
    /// Tokens whose decoded piece is a partial UTF-8 byte-fallback fragment
    /// (`\u{FFFD}` on standalone decode), used to detect rare OOV kanji that a
    /// 6,000-token BPE vocabulary splits into raw UTF-8 bytes.
    byte_fallback_token: Vec<bool>,
    /// Multi-token encodings of the zenz prompt tags (`\u{EE00}..=\u{EE02}`)
    /// so degenerate generation that loops back into prompt tags stops at once.
    tag_seqs: [Vec<u32>; 3],
}

/// Fill just the unverified rows in the draft's preallocated buffer. Each
/// row is independent, but the caller still sums scores in token order.
fn finish_draft_norms(
    norms: &mut Vec<(f32, f32)>,
    rows: usize,
    normalize: impl Fn(usize) -> (f32, f32) + Sync,
) {
    let start = norms.len();
    if start == rows {
        return;
    }
    if rows - start < 4 {
        norms.extend((start..rows).map(normalize));
    } else {
        use rayon::prelude::*;
        norms.resize(rows, (0., 0.));
        norms[start..]
            .par_iter_mut()
            .enumerate()
            .for_each(|(i, slot)| *slot = normalize(start + i));
    }
}

/// Text on the current line before the composition. Line breaks start a new
/// paragraph/line, so earlier lines do not merge directly into the reading.
fn active_line(left_context: &str) -> &str {
    left_context.rsplit(['\n', '\r']).next().unwrap_or("")
}

fn normalize(s: &str) -> Cow<'_, str> {
    if s.contains([' ', '\n', '\r']) {
        Cow::Owned(s.replace(' ', "\u{3000}").replace(['\n', '\r'], ""))
    } else {
        Cow::Borrowed(s)
    }
}

/// The model sometimes mixes digit widths (`３年９月15日`). One conversion
/// keeps a single width: full width when it already uses any full-width digit.
fn unify_digit_width(s: &str) -> Cow<'_, str> {
    if s.chars().any(|c| ('０'..='９').contains(&c)) && s.bytes().any(|b| b.is_ascii_digit()) {
        Cow::Owned(
            s.chars()
                .map(|c| {
                    if c.is_ascii_digit() {
                        char::from_u32(u32::from(c) + 0xFEE0).unwrap_or(c)
                    } else {
                        c
                    }
                })
                .collect(),
        )
    } else {
        Cow::Borrowed(s)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PruneReason {
    ScoreFloor,
    MaxChars,
    InvalidToken,
}

/// How [`Zenz::decode_with_draft`] continues after the prompt.
#[derive(Clone, Copy, Default)]
struct DraftDecode<'a> {
    /// Tokens already decided after the prompt, and their score.
    initial_prefix: Option<(&'a [u32], f32)>,
    max_tokens: usize,
    /// The candidate checked in batches (see [`Zenz::generate_with_draft`]).
    draft_ids: &'a [u32],
    alt_drafts: &'a [Vec<u32>],
    /// Lattice tail outside the scoring window, needed only for resynchronization.
    deferred_drafts: &'a [sweet_engine::Conversion],
    /// Sum the output's log-probability.
    track_score: bool,
    /// The draft's score when an earlier decode already found it.
    known_draft_score: Option<f32>,
    /// Stop once the output falls this far below the draft.
    min_margin: Option<f32>,
    max_chars: Option<usize>,
    /// Alternative first tokens with the score each needs to stay in.
    alt_branches: Option<&'a [(usize, u32, f32)]>,
    gen_floor_margin: Option<f32>,
    /// Speculate `alt_drafts[0]` alongside `draft_ids` in Pass 1 when they
    /// diverge early (e.g., carried greedy output from the previous keystroke).
    prefer_alt0: bool,
}

/// What a draft decode produced.
#[derive(Default)]
struct Decoded {
    tokens: Vec<u32>,
    score: Option<f32>,
    draft_score: Option<f32>,
    pruned: Option<PruneReason>,
    /// Whether each of the `alt_branches` could still win, and its score.
    alt_survives: Option<Vec<(bool, f32, f32)>>,
    /// The decoded text; empty when the decode was pruned.
    text: String,
}

fn is_repeating_tail(out: &[u32]) -> bool {
    let n = out.len();
    if n < 12 {
        return false;
    }
    for period in 1..=4 {
        let span = period * 4;
        if n >= span {
            let tail = &out[n - span..];
            let pat = &tail[span - period..];
            if tail.chunks_exact(period).all(|c| c == pat) {
                return true;
            }
        }
    }
    false
}

impl Zenz {
    /// Loads either a packed `.swz` file or a Hugging Face model directory.
    pub fn load(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::load_with_cache(path, None)
    }

    /// Like [`Zenz::load`], but maps the quantized weights of a packed `.swz`
    /// model from a cache file in `cache`, so processes share one copy.
    pub fn load_cached(path: impl AsRef<Path>, cache: impl AsRef<Path>) -> io::Result<Self> {
        Self::load_with_cache(path, Some(cache.as_ref()))
    }

    /// [`Zenz::load_cached`] when there is a `cache` directory, otherwise
    /// [`Zenz::load`].
    pub fn load_with_cache(path: impl AsRef<Path>, cache: Option<&Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let (mut model, vocab, merges) = if path.is_file() {
            let mut magic = [0u8; 4];
            let is_gguf = std::fs::File::open(path)
                .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut magic))
                .is_ok()
                && &magic == b"GGUF";
            if is_gguf {
                let (m, v, mg) = Model::load_gguf(path)?;
                m.warm_inference_strips();
                (m, v, mg)
            } else {
                Model::load_packed(path, cache)?
            }
        } else {
            (
                Model::load_for_inference(path)?,
                std::fs::read_to_string(path.join("vocab.json"))?,
                std::fs::read_to_string(path.join("merges.txt"))?,
            )
        };
        model.compact_owned();
        let add_bos = model.cfg.arch == model::Arch::Llama;
        let mut tokenizer =
            Tokenizer::from_strings_with_limit(&vocab, &merges, model.cfg.vocab_size)?;
        if let Some(bos) = model.cfg.bos_token_id {
            tokenizer.bos = bos;
        }
        if let Some(eos) = model.cfg.eos_token_id {
            tokenizer.eos = eos;
        }
        let vocab_size = model.cfg.vocab_size;
        let mut token_char_len = vec![0u16; vocab_size];
        let mut invalid_token = vec![false; vocab_size];
        let mut byte_fallback_token = vec![false; vocab_size];
        for id in 0..vocab_size {
            let tid = id as u32;
            if tid == tokenizer.eos || tid == tokenizer.bos {
                continue;
            }
            let piece = tokenizer.decode(&[tid]);
            let mut chars = 0usize;
            let mut bad = false;
            let mut has_replacement = false;
            for c in piece.chars() {
                if c == '\u{FFFD}' {
                    has_replacement = true;
                } else if c.is_control() || matches!(c, '\u{EE00}'..='\u{EE02}') {
                    bad = true;
                }
                chars += 1;
            }
            token_char_len[id] = chars.min(u16::MAX as usize) as u16;
            invalid_token[id] = bad && !has_replacement;
            byte_fallback_token[id] = has_replacement;
        }
        let tag_seqs = [
            tokenizer.encode(&INPUT_TAG.to_string()),
            tokenizer.encode(&OUTPUT_TAG.to_string()),
            tokenizer.encode(&CONTEXT_TAG.to_string()),
        ];
        Ok(Self {
            tokenizer,
            model,
            add_bos,
            prefix_cache: Mutex::new(None),
            token_char_len,
            invalid_token,
            byte_fallback_token,
            tag_seqs,
        })
    }

    /// Frees the prompt state kept for the next conversion and the scratch
    /// buffers, so an idle process holds little more than the shared,
    /// memory-mapped weights. The next conversion computes them again. What
    /// a running conversion holds is kept.
    pub fn release_memory(&self) {
        if let Ok(mut cache) = self.prefix_cache.try_lock() {
            *cache = None;
        }
        model::release_scratch();
    }

    /// Packs either a Hugging Face model directory or a `.gguf` file into a
    /// single `.swz` file.
    pub fn pack(src: &Path, out: &Path) -> io::Result<()> {
        if src.is_file() {
            let (model, vocab, merges) = Model::load_gguf(src)?;
            return model.pack(&vocab, &merges, out);
        }
        let model = Model::load(src)?;
        let vocab = std::fs::read_to_string(src.join("vocab.json"))?;
        let merges = std::fs::read_to_string(src.join("merges.txt"))?;
        model.pack(&vocab, &merges, out)
    }

    /// Like [`Zenz::pack`], but quantizes any F32/F16/BF16 weight matrices into
    /// native `Q8_0` blocks in `SWZENZ02` format (~4x smaller on disk, no `.q8`
    /// cache needed at runtime).
    pub fn pack_q8(src: &Path, out: &Path) -> io::Result<()> {
        if src.is_file() {
            let mut magic = [0u8; 4];
            let is_gguf = std::fs::File::open(src)
                .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut magic))
                .is_ok()
                && &magic == b"GGUF";
            let (model, vocab, merges) = if is_gguf {
                Model::load_gguf(src)?
            } else {
                Model::load_packed(src, None)?
            };
            return model.pack_q8_0(&vocab, &merges, out);
        }
        let model = Model::load(src)?;
        let vocab = std::fs::read_to_string(src.join("vocab.json"))?;
        let merges = std::fs::read_to_string(src.join("merges.txt"))?;
        model.pack_q8_0(&vocab, &merges, out)
    }

    /// Builds the v3 conversion prompt (up to and including the output tag).
    pub fn prompt(reading: &str, left_context: &str) -> String {
        Self::prompt_with_limit(reading, left_context, DEFAULT_CONTEXT_CHARS)
    }

    /// Like [`Zenz::prompt`], clamping the context window so models with compact
    /// positional tables (such as `n_positions = 256`) retain headroom for both
    /// the reading and output tokens.
    pub fn prompt_for(&self, reading: &str, left_context: &str) -> String {
        let reading_chars = reading.chars().count();
        let budget = self
            .model
            .cfg
            .n_positions
            .saturating_sub(reading_chars.saturating_mul(2).saturating_add(24))
            .max(8);
        // Save prefill work on short xsmall prompts. Longer sentences
        // benefit from more context to disambiguate the topic.
        // Keep the 24-character boundary exclusive here: a reading of exactly
        // VERY_LONG_READING_CHARS still uses the short window, while the search
        // heuristics treat that length as long. The values are tuned separately.
        let context = if !self.is_xsmall() || reading_chars > VERY_LONG_READING_CHARS {
            MAX_CONTEXT_CHARS
        } else {
            14
        };
        Self::prompt_with_limit(reading, left_context, context.min(budget))
    }

    fn is_small(&self) -> bool {
        let cfg = &self.model.cfg;
        matches!(
            (cfg.arch, cfg.n_layer, cfg.n_embd, cfg.vocab_size),
            (model::Arch::Gpt2, 12, 768, 6000)
        )
    }

    fn is_xsmall(&self) -> bool {
        let cfg = &self.model.cfg;
        matches!(
            (cfg.arch, cfg.n_layer, cfg.n_embd, cfg.vocab_size),
            (model::Arch::Gpt2, 6, 512, 6000)
        )
    }

    fn prompt_with_limit(reading: &str, left_context: &str, max_context_chars: usize) -> String {
        let is_kanji = |c: char| matches!(c, '一'..='鿿' | '々');
        let line = active_line(left_context);
        let mut p =
            String::with_capacity(reading.len() + line.len().min((max_context_chars + 4) * 3) + 12);
        if !line.is_empty() && max_context_chars > 0 {
            let ctx = normalize(line);
            let mut start = ctx
                .char_indices()
                .rev()
                .nth(max_context_chars - 1)
                .map_or(0, |(i, _)| i);
            // Avoid slicing right through the middle of a kanji compound
            // (e.g. `大学進学率` -> `学率`): extend back by up to 4 kanji chars.
            let mut extra = 0usize;
            while start > 0
                && extra < 4
                && ctx[start..].chars().next().is_some_and(is_kanji)
                && let Some((prev_i, prev_ch)) = ctx[..start].char_indices().next_back()
                && is_kanji(prev_ch)
            {
                start = prev_i;
                extra += 1;
            }
            let tail = &ctx[start..];
            if !tail.is_empty() {
                p.push(CONTEXT_TAG);
                p.push_str(tail);
            }
        }
        p.push(INPUT_TAG);
        for c in reading.chars() {
            match c {
                ' ' => p.push('\u{3000}'),
                '\n' | '\r' => {}
                'ぁ'..='ゖ' => p.push(char::from_u32(c as u32 + 0x60).unwrap_or(c)),
                _ => p.push(c),
            }
        }
        p.push(OUTPUT_TAG);
        p
    }

    pub fn encode_prompt(&self, prompt: &str) -> Vec<u32> {
        let mut ids = Vec::with_capacity(prompt.len() / 2 + 4);
        if self.add_bos {
            ids.push(self.tokenizer.bos);
        }
        let mut parts = Vec::new();
        self.tokenizer.encode_into(prompt, &mut ids, &mut parts);
        ids
    }

    /// Greedy decoding until EOS, reusing the prompt prefix KV cache when
    /// available so uncertain sentences can generate a fallback candidate fast.
    pub fn generate(&self, prompt: &str, max_tokens: usize) -> String {
        self.generate_with_draft(prompt, max_tokens, "")
    }

    /// Greedy decoding that checks `draft` (usually the best lattice
    /// candidate) in batches. Whenever the next greedy token starts the rest
    /// of the draft, one pass scores the following draft tokens and keeps
    /// those the model would have picked anyway, so the output stays the
    /// greedy output while the tokens shared with the draft cost one pass.
    pub fn generate_with_draft(&self, prompt: &str, max_tokens: usize, draft: &str) -> String {
        if max_tokens == 0 {
            return String::new();
        }
        let ids = self.encode_prompt(prompt);
        if ids.is_empty() {
            return String::new();
        }
        // EOS is decided from the preceding token's logits. It never needs
        // its own forward row because decoding stops as soon as it wins.
        let draft_ids = if draft.is_empty() {
            Vec::new()
        } else {
            self.tokenizer.encode(&normalize(draft))
        };
        // Keep all decode steps on the same pool as the matrix kernels.
        self.decode_with_draft_tokens(&ids, max_tokens, &draft_ids)
    }

    fn decode_with_draft_tokens(
        &self,
        ids: &[u32],
        max_tokens: usize,
        draft_ids: &[u32],
    ) -> String {
        let cancel = sweet_engine::cancel::current();
        let decoded = kernels::pool().install(|| {
            model::in_pool_with(cancel, || {
                self.generate_tokens_scored(
                    ids,
                    &DraftDecode {
                        max_tokens,
                        draft_ids,
                        ..DraftDecode::default()
                    },
                )
            })
        });
        self.tokenizer.decode(&decoded.tokens)
    }

    /// Decodes with the score tracked, and the text unless pruned.
    fn decode_with_draft(&self, ids: &[u32], options: DraftDecode) -> Decoded {
        let cancel = sweet_engine::cancel::current();
        let mut decoded = kernels::pool().install(|| {
            model::in_pool_with(cancel, || {
                self.generate_tokens_scored(
                    ids,
                    &DraftDecode {
                        track_score: true,
                        ..options
                    },
                )
            })
        });
        if decoded.pruned.is_none() {
            decoded.text = self.tokenizer.decode(&decoded.tokens);
        }
        decoded
    }

    /// The tokens after the prompt `ids`; `Decoded::text` stays empty.
    fn generate_tokens_scored(&self, ids: &[u32], options: &DraftDecode) -> Decoded {
        let DraftDecode {
            initial_prefix,
            max_tokens,
            draft_ids,
            alt_drafts,
            deferred_drafts,
            track_score,
            known_draft_score,
            min_margin,
            max_chars,
            alt_branches,
            gen_floor_margin,
            prefer_alt0,
        } = *options;
        let eos = self.tokenizer.eos;
        let cached = self
            .prefix_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let v = self.model.cfg.vocab_size;
        let greedy_with_norm = |logits: &[f32]| -> (u32, f32, f32) {
            let (tok, mx) = model::argmax_with_max(logits);
            let log_sum = if track_score {
                -model::log_prob_at_max(logits, mx)
            } else {
                0.0
            };
            (tok as u32, mx, log_sum)
        };
        let greedy = |logits: &[f32]| -> (u32, f32) {
            let (tok, _, log_sum) = greedy_with_norm(logits);
            (tok, -log_sum)
        };
        let mut out = Vec::new();
        let mut out_chars = 0usize;
        let mut total_score = 0.0f32;
        let mut draft_score: Option<f32> = known_draft_score;
        let mut alt_survives: Option<Vec<(bool, f32, f32)>> = None;
        let mut hit_eos = false;
        let mut pruned: Option<PruneReason> = None;
        let mut at = 0;
        let tok_chars = |tok: u32| -> usize {
            self.token_char_len.get(tok as usize).copied().unwrap_or(1) as usize
        };
        let is_invalid = |tok: u32| -> bool {
            self.invalid_token
                .get(tok as usize)
                .copied()
                .unwrap_or(false)
        };
        let ends_with_tag = |out: &[u32], next_tok: u32| -> bool {
            self.tag_seqs.iter().any(|seq| {
                let Some((&last, prefix)) = seq.split_last() else {
                    return false;
                };
                last == next_tok && out.ends_with(prefix)
            })
        };
        let valid_init = initial_prefix.filter(|(p, _)| !p.is_empty() && p.len() < max_tokens);
        let (cache, reuse, cached_first) = match (cached, valid_init) {
            (Some(mut entry), Some((prefix, _))) => {
                if entry.tokens.starts_with(ids) {
                    let extra = entry.tokens[ids.len()..]
                        .iter()
                        .zip(&prefix[..prefix.len() - 1])
                        .take_while(|(a, b)| a == b)
                        .count();
                    let total_reuse = (ids.len() + extra).min(entry.kv.len());
                    entry.kv.truncate(total_reuse);
                    (entry.kv, total_reuse, None)
                } else {
                    let common = entry
                        .tokens
                        .iter()
                        .zip(ids)
                        .take_while(|(a, b)| a == b)
                        .count()
                        .min(entry.kv.len());
                    entry.kv.truncate(common);
                    (entry.kv, common, None)
                }
            }
            (Some(mut entry), None)
                if entry.prompt_len == ids.len()
                    && entry.tokens.starts_with(ids)
                    && entry.kv.len() >= ids.len() =>
            {
                if let Some(fg) = entry.next_greedy {
                    entry.kv.truncate(ids.len());
                    (entry.kv, ids.len(), Some(fg))
                } else {
                    let reuse = ids.len().saturating_sub(1);
                    entry.kv.truncate(reuse);
                    (entry.kv, reuse, None)
                }
            }
            (Some(mut entry), None) => {
                let cap = ids.len().saturating_sub(1);
                let common = entry
                    .tokens
                    .iter()
                    .zip(&ids[..cap])
                    .take_while(|(a, b)| a == b)
                    .count()
                    .min(entry.kv.len());
                entry.kv.truncate(common);
                (entry.kv, common, None)
            }
            (None, _) => (self.model.new_cache(), 0, None),
        };
        let mut cache = cache;
        let (first_next, first_next_lp, mut next, mut next_lp, prefill_done) =
            if let Some((prefix, prefix_score)) = valid_init {
                // Fast continuation from a greedy prefix already proven in
                // `score_tokens`: reuse both prompt and shared-trunk KV states,
                // then fuse the remaining `prefix_tail` and a character-aligned
                // suffix of `draft_ids` into one batch pass.
                let k = prefix.len();
                let prefix_chars: usize = prefix.iter().map(|&t| tok_chars(t)).sum();
                out.extend_from_slice(prefix);
                out_chars = prefix_chars;
                total_score = prefix_score;
                let mut start_idx = 0usize;
                let mut acc_chars = 0usize;
                while start_idx < draft_ids.len() && acc_chars < prefix_chars {
                    acc_chars += tok_chars(draft_ids[start_idx]);
                    start_idx += 1;
                }
                let rem_budget = (max_tokens - k).min(24);
                let suffix = &draft_ids[start_idx..draft_ids.len().min(start_idx + rem_budget)];
                let extra_prefix = reuse.saturating_sub(ids.len());
                let tail_p = ids.len().saturating_sub(reuse);
                let prefix_tail = &prefix[extra_prefix..];
                let mut combined = Vec::with_capacity(tail_p + prefix_tail.len() + suffix.len());
                combined.extend_from_slice(&ids[ids.len() - tail_p..]);
                combined.extend_from_slice(prefix_tail);
                combined.extend_from_slice(suffix);
                let logits_from = tail_p + prefix_tail.len() - 1;
                let (kept, spec_score, spec_eos, cont, cont_lp) =
                    self.model
                        .forward_with_from(&combined, &mut cache, logits_from, |rows| {
                            let (pred0, _, ls0) = greedy_with_norm(&rows[..v]);
                            let lp0 = -ls0;
                            let s = suffix.len();
                            if s == 0 || pred0 != suffix[0] {
                                return (0, 0.0, false, pred0, lp0);
                            }
                            let mut sc = lp0;
                            if suffix[0] == eos {
                                return (1, sc, true, eos, 0.0);
                            }
                            for (j, &token) in suffix.iter().enumerate().skip(1) {
                                let row = &rows[j * v..(j + 1) * v];
                                let (pred, _, ls) = greedy_with_norm(row);
                                let lp = -ls;
                                if pred != token {
                                    return (j, sc, false, pred, lp);
                                }
                                sc += lp;
                                if token == eos {
                                    return (j + 1, sc, true, eos, 0.0);
                                }
                            }
                            if k + s >= max_tokens {
                                (s, sc, false, eos, 0.0)
                            } else {
                                let (end_tok, _, end_ls) =
                                    greedy_with_norm(&rows[s * v..(s + 1) * v]);
                                (s, sc, false, end_tok, -end_ls)
                            }
                        });
                total_score += spec_score;
                let done = spec_eos
                    || suffix[..kept].contains(&eos)
                    || (k + kept >= max_tokens && kept > 0);
                if spec_eos {
                    hit_eos = true;
                }
                for &t in &suffix[..kept] {
                    if t != eos {
                        out.push(t);
                        out_chars += tok_chars(t);
                    }
                }
                cache.truncate(ids.len() + k + kept);
                at = start_idx + kept;
                let (fn_tok, fn_lp) = cached_first.unwrap_or((prefix[0], 0.0));
                (fn_tok, fn_lp, cont, cont_lp, done)
            } else if let Some((t, lp)) = cached_first {
                (t, lp, t, lp, false)
            } else if prefer_alt0
                && track_score
                && !draft_ids.is_empty()
                && !alt_drafts.is_empty()
                && max_tokens > 1
                && {
                    let s_len = draft_ids.len().min(max_tokens);
                    let a_len = alt_drafts[0].len().min(max_tokens);
                    let lcp = draft_ids[..s_len]
                        .iter()
                        .zip(&alt_drafts[0][..a_len])
                        .take_while(|(a, b)| a == b)
                        .count();
                    a_len >= 2
                        && lcp < s_len.saturating_sub(2)
                        && !draft_ids[..s_len].contains(&eos)
                        && !alt_drafts[0][..a_len].contains(&eos)
                }
            {
                let spec_draft = &draft_ids[..draft_ids.len().min(max_tokens)];
                let spec_alt0 = &alt_drafts[0][..alt_drafts[0].len().min(max_tokens)];
                let tail_p = ids.len() - reuse;
                let n_d = spec_draft.len();
                let n_a = spec_alt0.len();
                let lcp = spec_draft
                    .iter()
                    .zip(spec_alt0)
                    .take_while(|(a, b)| a == b)
                    .count();
                let mut nodes = Vec::with_capacity(tail_p + n_a + (n_d - lcp));
                let mut parents = Vec::with_capacity(tail_p + n_a + (n_d - lcp));
                nodes.extend_from_slice(&ids[reuse..]);
                parents.extend((0..tail_p).map(|i| i.checked_sub(1)));
                for &tok in spec_alt0 {
                    parents.push(Some(nodes.len() - 1));
                    nodes.push(tok);
                }
                for (offset, &tok) in spec_draft[lcp..].iter().enumerate() {
                    let par = if offset == 0 {
                        tail_p - 1 + lcp
                    } else {
                        nodes.len() - 1
                    };
                    parents.push(Some(par));
                    nodes.push(tok);
                }
                let save_kv_prefix = tail_p + n_a;
                let draft_base = tail_p + n_a;
                let draft_pred_node = |pos: usize| -> usize {
                    if pos <= lcp {
                        tail_p - 1 + pos
                    } else {
                        draft_base + (pos - lcp - 1)
                    }
                };
                let logits_from = tail_p - 1;
                let (
                    fn_tok,
                    fn_lp,
                    kept,
                    spec_score,
                    spec_eos,
                    cont,
                    cont_lp,
                    full_draft_lp,
                    pass1_survives,
                ) = self.model.forward_tree_caching_with(
                    &nodes,
                    &parents,
                    &mut cache,
                    save_kv_prefix,
                    logits_from,
                    |rows| {
                        let row_at = |node_idx: usize| -> &[f32] {
                            let r = node_idx - logits_from;
                            &rows[r * v..(r + 1) * v]
                        };
                        let (first_tok, first_mx, first_ls) = greedy_with_norm(row_at(tail_p - 1));
                        let first_lp = -first_ls;
                        let mut norms = if alt_branches.is_some() {
                            let mut nv = Vec::with_capacity(n_d + 1);
                            nv.push((first_mx, first_ls));
                            nv
                        } else {
                            Vec::new()
                        };
                        let mut sc = 0.0f32;
                        let mut mismatch: Option<(usize, f32, u32, f32, f32, f32)> = None;
                        if first_tok != spec_alt0[0] {
                            mismatch = Some((0, 0.0, first_tok, first_lp, first_mx, first_ls));
                        } else {
                            sc = first_lp;
                            for (i, &token) in spec_alt0.iter().enumerate().skip(1) {
                                let row = row_at(tail_p - 1 + i);
                                let (predicted, mx, ls) = greedy_with_norm(row);
                                if !norms.is_empty() && i <= lcp {
                                    norms.push((mx, ls));
                                }
                                let lp = -ls;
                                if predicted != token {
                                    mismatch = Some((i, sc, predicted, lp, mx, ls));
                                    break;
                                }
                                sc += lp;
                            }
                        }
                        let (end_tok, _end_mx, end_ls) = if mismatch.is_none() && n_a < max_tokens {
                            let (t, mx, ls) = greedy_with_norm(row_at(tail_p - 1 + n_a));
                            (Some(t), mx, ls)
                        } else {
                            (None, 0.0, 0.0)
                        };
                        // Score full `spec_draft` using either shared trunk norms (`<= lcp`) or its branch (`> lcp`).
                        let (full_draft_lp, surv_vec) = {
                            if !norms.is_empty() {
                                // Greedy verification saved all shared rows up to
                                // and including the first divergent prediction.
                                finish_draft_norms(&mut norms, n_d + 1, |i| {
                                    model::log_normalizer(row_at(draft_pred_node(i)))
                                });
                                let mut cum = Vec::with_capacity(n_d + 1);
                                cum.push(0.0f32);
                                for j in 0..n_d {
                                    let pn = draft_pred_node(j);
                                    let (mx, ls) = norms[j];
                                    let prev = cum[j];
                                    cum.push(prev + (row_at(pn)[spec_draft[j] as usize] - mx - ls));
                                }
                                let (emx, els) = norms[n_d];
                                let dsc = cum[n_d]
                                    + (row_at(draft_pred_node(n_d))[eos as usize] - emx - els);
                                let surv = alt_branches.map(|branches| {
                                    branches
                                        .iter()
                                        .map(|&(b_lcp, btok, req_lb)| {
                                            if b_lcp > n_d {
                                                return (true, 0.0, 0.0);
                                            }
                                            let pn = draft_pred_node(b_lcp);
                                            let row = row_at(pn);
                                            let (mx, ls) = norms[b_lcp];
                                            let ub = cum[b_lcp] + (row[btok as usize] - mx - ls);
                                            let base =
                                                spec_draft.get(b_lcp).copied().unwrap_or(eos);
                                            let gain = row[btok as usize] - row[base as usize];
                                            let excess = ub - dsc - req_lb;
                                            (excess >= -0.03, gain, excess)
                                        })
                                        .collect::<Vec<_>>()
                                });
                                (Some(dsc), surv)
                            } else if n_d + 1 >= 4 {
                                let mut norms = Vec::new();
                                finish_draft_norms(&mut norms, n_d + 1, |i| {
                                    model::log_normalizer(row_at(draft_pred_node(i)))
                                });
                                let mut dsc = 0.0f32;
                                for (j, &tok) in spec_draft.iter().enumerate().take(n_d) {
                                    let pn = draft_pred_node(j);
                                    let (mx, ls) = norms[j];
                                    dsc += row_at(pn)[tok as usize] - mx - ls;
                                }
                                let (emx, els) = norms[n_d];
                                dsc += row_at(draft_pred_node(n_d))[eos as usize] - emx - els;
                                (Some(dsc), None)
                            } else {
                                let mut dsc = 0.0f32;
                                for (j, &tok) in spec_draft.iter().enumerate().take(n_d) {
                                    let pn = draft_pred_node(j);
                                    dsc += model::log_prob(row_at(pn), tok as usize);
                                }
                                dsc += model::log_prob(row_at(draft_pred_node(n_d)), eos as usize);
                                (Some(dsc), None)
                            }
                        };
                        if let Some((i, msc, predicted, lp, _, _)) = mismatch {
                            (
                                first_tok,
                                first_lp,
                                i,
                                msc,
                                false,
                                predicted,
                                lp,
                                full_draft_lp,
                                surv_vec,
                            )
                        } else if n_a == max_tokens {
                            (
                                first_tok,
                                first_lp,
                                n_a,
                                sc,
                                false,
                                eos,
                                0.0,
                                full_draft_lp,
                                surv_vec,
                            )
                        } else {
                            (
                                first_tok,
                                first_lp,
                                n_a,
                                sc,
                                false,
                                end_tok.unwrap_or(eos),
                                -end_ls,
                                full_draft_lp,
                                surv_vec,
                            )
                        }
                    },
                );
                if n_d == draft_ids.len() && full_draft_lp.is_some() {
                    draft_score = full_draft_lp;
                }
                if pass1_survives.is_some() {
                    alt_survives = pass1_survives;
                }
                total_score += spec_score;
                let done = spec_eos || spec_alt0[..kept].contains(&eos);
                if spec_eos {
                    hit_eos = true;
                }
                for &t in &spec_alt0[..kept] {
                    if t != eos {
                        out.push(t);
                        out_chars += tok_chars(t);
                    }
                }
                cache.truncate(ids.len() + kept);
                at = kept;
                (fn_tok, fn_lp, cont, cont_lp, done)
            } else if !draft_ids.is_empty() && max_tokens > 1 {
                // Fuse the uncached prompt tail (including `OUTPUT_TAG`) and the
                // draft tokens into a single forward pass: this eliminates a
                // standalone 1-token `OUTPUT_TAG` pass and yields the exact
                // `draft_score` even if token 0 diverges.
                let spec = &draft_ids[..draft_ids.len().min(max_tokens)];
                let tail_p = ids.len() - reuse;
                let mut combined = Vec::with_capacity(tail_p + spec.len());
                combined.extend_from_slice(&ids[reuse..]);
                combined.extend_from_slice(spec);
                let score_full_draft =
                    track_score && spec.len() == draft_ids.len() && !spec.contains(&eos);
                let (
                    fn_tok,
                    fn_lp,
                    kept,
                    spec_score,
                    spec_eos,
                    cont,
                    cont_lp,
                    full_draft_lp,
                    pass1_survives,
                ) = self
                    .model
                    .forward_with_from(&combined, &mut cache, tail_p - 1, |rows| {
                        let (first_tok, first_mx, first_ls) = greedy_with_norm(&rows[..v]);
                        let first_lp = -first_ls;
                        let n = spec.len();
                        let mut norms = if score_full_draft && alt_branches.is_some() {
                            let mut nv = Vec::with_capacity(n + 1);
                            nv.push((first_mx, first_ls));
                            nv
                        } else {
                            Vec::new()
                        };
                        let mut sc = 0.0f32;
                        let mut mismatch: Option<(usize, f32, u32, f32, f32, f32)> = None;
                        if first_tok != spec[0] {
                            mismatch = Some((0, 0.0, first_tok, first_lp, first_mx, first_ls));
                        } else {
                            sc = first_lp;
                            if spec[0] == eos {
                                return (first_tok, first_lp, 1, sc, true, eos, 0.0, None, None);
                            }
                            for (i, &token) in spec.iter().enumerate().skip(1) {
                                let row = &rows[i * v..(i + 1) * v];
                                let (predicted, mx, ls) = greedy_with_norm(row);
                                if !norms.is_empty() {
                                    norms.push((mx, ls));
                                }
                                let lp = -ls;
                                if predicted != token {
                                    mismatch = Some((i, sc, predicted, lp, mx, ls));
                                    break;
                                }
                                sc += lp;
                                if token == eos {
                                    return (
                                        first_tok,
                                        first_lp,
                                        i + 1,
                                        sc,
                                        true,
                                        eos,
                                        0.0,
                                        None,
                                        None,
                                    );
                                }
                            }
                        }
                        let (end_tok, end_mx, end_ls) =
                            if mismatch.is_none() && spec[n - 1] != eos && n < max_tokens {
                                let (t, mx, ls) = greedy_with_norm(&rows[n * v..(n + 1) * v]);
                                (Some(t), mx, ls)
                            } else {
                                (None, 0.0, 0.0)
                            };
                        let (full_draft_lp, surv_vec) = if score_full_draft {
                            let matched = mismatch.map_or(n, |(i, _, _, _, _, _)| i);
                            if !norms.is_empty() {
                                let mut cum = Vec::with_capacity(n + 1);
                                cum.push(0.0f32);
                                for j in 0..matched {
                                    let prev = cum[j];
                                    cum.push(prev - norms[j].1);
                                }
                                // On a mismatch its row is already in norms. A
                                // complete match may also have predicted EOS.
                                if end_tok.is_some() {
                                    norms.push((end_mx, end_ls));
                                }
                                finish_draft_norms(&mut norms, n + 1, |i| {
                                    model::log_normalizer(&rows[i * v..(i + 1) * v])
                                });
                                for i in matched..n {
                                    let (mx, ls) = norms[i];
                                    let row = &rows[i * v..(i + 1) * v];
                                    cum.push(cum[i] + (row[spec[i] as usize] - mx - ls));
                                }
                                let end_row = &rows[n * v..(n + 1) * v];
                                let (emx, els) = norms[n];
                                let dsc = cum[n] + (end_row[eos as usize] - emx - els);
                                let surv = alt_branches.map(|branches| {
                                    branches
                                        .iter()
                                        .map(|&(lcp, btok, req_lb)| {
                                            if lcp > n {
                                                return (true, 0.0, 0.0);
                                            }
                                            let (mx, ls) = norms[lcp];
                                            let ub = cum[lcp]
                                                + (rows[lcp * v + btok as usize] - mx - ls);
                                            let base = spec.get(lcp).copied().unwrap_or(eos);
                                            let gain = rows[lcp * v + btok as usize]
                                                - rows[lcp * v + base as usize];
                                            let excess = ub - dsc - req_lb;
                                            (excess >= -0.03, gain, excess)
                                        })
                                        .collect::<Vec<_>>()
                                });
                                (Some(dsc), surv)
                            } else if n + 1 - matched >= 4 {
                                let mut tail_norms = Vec::new();
                                finish_draft_norms(&mut tail_norms, n + 1 - matched, |offset| {
                                    let i = matched + offset;
                                    if let Some((mi, _, _, _, mx, ls)) = mismatch
                                        && i == mi
                                    {
                                        (mx, ls)
                                    } else if end_tok.is_some() && i == n {
                                        (end_mx, end_ls)
                                    } else {
                                        model::log_normalizer(&rows[i * v..(i + 1) * v])
                                    }
                                });
                                let mut dsc = sc;
                                for i in matched..n {
                                    let (mx, ls) = tail_norms[i - matched];
                                    let row = &rows[i * v..(i + 1) * v];
                                    dsc += row[spec[i] as usize] - mx - ls;
                                }
                                let (emx, els) = tail_norms[n - matched];
                                dsc += rows[n * v + eos as usize] - emx - els;
                                (Some(dsc), None)
                            } else {
                                let mut dsc = sc;
                                for i in matched..n {
                                    let row = &rows[i * v..(i + 1) * v];
                                    if let Some((mi, _, _, _, mx, ls)) = mismatch
                                        && i == mi
                                    {
                                        dsc += row[spec[i] as usize] - mx - ls;
                                    } else {
                                        dsc += model::log_prob(row, spec[i] as usize);
                                    }
                                }
                                let end_row = &rows[n * v..(n + 1) * v];
                                if end_tok.is_some() {
                                    dsc += end_row[eos as usize] - end_mx - end_ls;
                                } else {
                                    dsc += model::log_prob(end_row, eos as usize);
                                }
                                (Some(dsc), None)
                            }
                        } else {
                            (None, None)
                        };
                        if let Some((i, msc, predicted, lp, _, _)) = mismatch {
                            return (
                                first_tok,
                                first_lp,
                                i,
                                msc,
                                false,
                                predicted,
                                lp,
                                full_draft_lp,
                                surv_vec,
                            );
                        }
                        if spec[n - 1] == eos {
                            (
                                first_tok,
                                first_lp,
                                n,
                                sc,
                                true,
                                eos,
                                0.0,
                                full_draft_lp,
                                surv_vec,
                            )
                        } else if n == max_tokens {
                            (
                                first_tok,
                                first_lp,
                                n,
                                sc,
                                false,
                                eos,
                                0.0,
                                full_draft_lp,
                                surv_vec,
                            )
                        } else {
                            (
                                first_tok,
                                first_lp,
                                n,
                                sc,
                                false,
                                end_tok.unwrap_or(eos),
                                -end_ls,
                                full_draft_lp,
                                surv_vec,
                            )
                        }
                    });
                if full_draft_lp.is_some() {
                    draft_score = full_draft_lp;
                }
                if pass1_survives.is_some() {
                    alt_survives = pass1_survives;
                }
                total_score += spec_score;
                let done = spec_eos || spec[..kept].contains(&eos);
                if spec_eos {
                    hit_eos = true;
                }
                for &t in &spec[..kept] {
                    if t != eos {
                        out.push(t);
                        out_chars += tok_chars(t);
                    }
                }
                cache.truncate(ids.len() + kept);
                at = kept;
                (fn_tok, fn_lp, cont, cont_lp, done)
            } else {
                let (t, lp) = self
                    .model
                    .forward_with(&ids[reuse..], &mut cache, false, greedy);
                (t, lp, t, lp, false)
            };
        let prompt_cache_len = ids.len();
        let cancelled = sweet_engine::cancel::is_cancelled;
        // Exact branch-and-bound: every token log-probability is <= 0, so once
        // `total_score` drops below `draft_score + min_margin`, the finished
        // generation can never beat the draft by `min_margin`. When Pass 1
        // already eliminated lattice alternatives via exact prefix upper bounds,
        // tighten `score_floor` immediately to the minimum surviving requirement.
        let mut score_floor = draft_score.zip(min_margin).map(|(ds, m)| ds + m - 0.01);
        if let (Some(ds), Some(surv), Some(branches), Some(rg)) =
            (draft_score, &alt_survives, alt_branches, gen_floor_margin)
        {
            let min_surv_req = branches
                .iter()
                .zip(surv.iter())
                .filter(|&(_, &(ok, _, _))| ok)
                .map(|(&(_, _, req_lb), _)| req_lb)
                .reduce(f32::min)
                .unwrap_or(f32::INFINITY);
            let tight = min_surv_req.min(rg);
            let tight_floor = ds + tight - 0.01;
            score_floor = Some(score_floor.map_or(tight_floor, |f| f.max(tight_floor)));
        }
        // Precompute cumulative character offsets for `draft_ids` and each
        // `alt_drafts` entry so post-substitution resync matches the token at
        // the aligned character offset across multi-token length changes
        // (e.g. センチメートル -> cm, 摂政 -> 殺生).
        let build_offs = |d: &[u32]| -> Vec<usize> {
            let mut offs = Vec::with_capacity(d.len() + 1);
            let mut acc = 0usize;
            offs.push(0);
            for &t in d {
                acc += tok_chars(t);
                offs.push(acc);
            }
            offs
        };
        // A draft already below the acceptance floor exits at the top of
        // the loop. Avoid allocating offsets for all its alternatives.
        let mut all_drafts = Vec::new();
        let mut deferred_ids = Vec::new();
        if !prefill_done
            && next != eos
            && out.len() < max_tokens
            && !score_floor.is_some_and(|floor| total_score + next_lp <= floor)
        {
            let mut parts = Vec::new();
            for candidate in deferred_drafts {
                let surface = candidate.surface();
                let mut tokens = Vec::with_capacity(surface.len() / 2 + 2);
                self.tokenizer
                    .encode_into(&normalize(&surface), &mut tokens, &mut parts);
                deferred_ids.push(tokens);
            }
            all_drafts.reserve(1 + alt_drafts.len() + deferred_ids.len());
            all_drafts.push((draft_ids, build_offs(draft_ids)));
            for alt in alt_drafts.iter().chain(&deferred_ids) {
                all_drafts.push((alt.as_slice(), build_offs(alt)));
            }
        }
        let (mut cur_di, mut char_drift) =
            if prefer_alt0 && !all_drafts.is_empty() && all_drafts.len() > 1 && at > 0 {
                (1usize, 0isize)
            } else {
                (0usize, 0isize)
            };
        let draft_has_long_ascii = !all_drafts.is_empty()
            && max_chars.is_some()
            && !draft_ids.is_empty()
            && self.tokenizer.has_ascii_run(draft_ids, 5);
        let mut unsynced_ascii_steps = 0usize;
        let mut consecutive_full_resyncs = 0usize;

        while !prefill_done && out.len() < max_tokens {
            if let Some(floor) = score_floor
                && total_score + next_lp <= floor
            {
                pruned = Some(PruneReason::ScoreFloor);
                break;
            }
            if let Some(limit) = max_chars {
                if next != eos && (is_invalid(next) || ends_with_tag(&out, next)) {
                    pruned = Some(PruneReason::InvalidToken);
                    break;
                }
                if is_repeating_tail(&out) {
                    pruned = Some(PruneReason::InvalidToken);
                    break;
                }
                if !draft_has_long_ascii && unsynced_ascii_steps >= 5 {
                    let partial = self.tokenizer.decode(&out);
                    if invents_unknown_ascii("", "", &partial) {
                        pruned = Some(PruneReason::InvalidToken);
                        break;
                    }
                }
                if out_chars > limit && self.tokenizer.decode(&out).trim().chars().count() > limit {
                    pruned = Some(PruneReason::MaxChars);
                    break;
                }
            }
            if next == eos {
                total_score += next_lp;
                hit_eos = true;
                break;
            }
            if cancelled() {
                break;
            }
            let rem = max_tokens - out.len();
            if rem == 1 {
                out.push(next);
                total_score += next_lp;
                break;
            }
            let cur_d = all_drafts[cur_di].0;
            let picked_spec: Option<(usize, usize)> = if cur_d.get(at) == Some(&next)
                && ((cur_di == 0 && at == 0 && out.is_empty()) || at + 1 < cur_d.len())
            {
                Some((cur_di, at))
            } else {
                let expected_chars = (out_chars as isize + char_drift).max(0) as usize;
                // 1) Prefer an exact 2-token `(prev, next)` bigram match near `expected_chars`.
                let bigram_hit = out.last().copied().and_then(|prev| {
                    let mut best_hit: Option<(usize, usize, usize)> = None;
                    for (di, (d, offs)) in all_drafts.iter().enumerate() {
                        if d.len() < 2 {
                            continue;
                        }
                        for pos in 1..d.len() {
                            if d[pos - 1] == prev && d[pos] == next {
                                let dist = offs[pos].abs_diff(expected_chars);
                                if dist == 0 {
                                    return Some((di, pos));
                                }
                                if dist <= 16 && best_hit.is_none_or(|(bd, _, _)| dist < bd) {
                                    best_hit = Some((dist, di, pos));
                                }
                            }
                        }
                    }
                    best_hit.map(|(_, di, pos)| (di, pos))
                });
                // 2) Otherwise resync on the first shared token `next` after a
                // substituted word at a closely aligned character offset.
                bigram_hit.or_else(|| {
                    let max_dist = if tok_chars(next) >= 2 { 8 } else { 4 };
                    let mut best_hit: Option<((usize, usize), usize, usize)> = None;
                    for (di, (d, offs)) in all_drafts.iter().enumerate() {
                        if d.len() < 2 {
                            continue;
                        }
                        for pos in 0..d.len() - 1 {
                            if d[pos] == next {
                                let dist = offs[pos].abs_diff(expected_chars);
                                let key = (dist, usize::from(di != cur_di));
                                if key == (0, 0) {
                                    return Some((di, pos));
                                }
                                if dist <= max_dist && best_hit.is_none_or(|(bk, _, _)| key < bk) {
                                    best_hit = Some((key, di, pos));
                                }
                            }
                        }
                    }
                    best_hit.map(|(_, di, pos)| (di, pos))
                })
            };
            let spec: &[u32] = if let Some((di, pos)) = picked_spec {
                cur_di = di;
                let (cur_draft, cur_offs) = &all_drafts[di];
                char_drift = cur_offs[pos] as isize - out_chars as isize;
                at = pos;
                unsynced_ascii_steps = 0;
                let chunk = if di == 0 && pos == 0 && out.is_empty() {
                    rem
                } else if consecutive_full_resyncs == 0 {
                    rem.min(24)
                } else {
                    rem.min(64)
                };
                &cur_draft[at..cur_draft.len().min(at + chunk)]
            } else {
                let next_ascii_steps = if max_chars.is_some() && !draft_has_long_ascii {
                    let piece = self.tokenizer.piece_bytes(next);
                    if !piece.is_empty() && piece.iter().all(u8::is_ascii_alphabetic) {
                        unsynced_ascii_steps + piece.len()
                    } else if unsynced_ascii_steps >= 5 {
                        out.push(next);
                        let partial = self.tokenizer.decode(&out);
                        if invents_unknown_ascii("", "", &partial) {
                            pruned = Some(PruneReason::InvalidToken);
                            break;
                        }
                        out.pop();
                        0
                    } else {
                        0
                    }
                } else {
                    0
                };
                if rem >= 2 && !all_drafts.is_empty() {
                    const LOOKAHEAD_CAP: usize = 16;
                    let next_end_chars = out_chars + tok_chars(next);
                    let expected_end = (next_end_chars as isize + char_drift).max(0) as usize;
                    let mut lookahead_hit: Option<(usize, usize)> = None;
                    for (di, (d, offs)) in all_drafts.iter().enumerate() {
                        for (pos, &dtok) in d.iter().enumerate() {
                            if dtok != eos && offs[pos] == expected_end {
                                if di == cur_di {
                                    lookahead_hit = Some((di, pos));
                                    break;
                                }
                                if lookahead_hit.is_none() {
                                    lookahead_hit = Some((di, pos));
                                }
                                break;
                            }
                        }
                        if lookahead_hit.is_some_and(|(hdi, _)| hdi == cur_di) {
                            break;
                        }
                    }
                    if let Some((di, pos)) = lookahead_hit {
                        let (d, offs) = &all_drafts[di];
                        let cap = (rem - 1).min(LOOKAHEAD_CAP);
                        let mut spec_buf = Vec::with_capacity(1 + cap);
                        spec_buf.push(next);
                        for &t in &d[pos..] {
                            if spec_buf.len() > cap {
                                break;
                            }
                            spec_buf.push(t);
                            if t == eos {
                                break;
                            }
                        }
                        if spec_buf.len() >= 2 {
                            let base = cache.len();
                            let spec = spec_buf.as_slice();
                            let (kept, spec_score, spec_eos, cont, cont_lp) =
                                self.model.forward_with(spec, &mut cache, true, |rows| {
                                    let mut sc = next_lp;
                                    for (i, &token) in spec.iter().enumerate().skip(1) {
                                        let row = &rows[(i - 1) * v..i * v];
                                        let (predicted, _, ls) = greedy_with_norm(row);
                                        let lp = -ls;
                                        if predicted != token {
                                            return (i, sc, false, predicted, lp);
                                        }
                                        sc += lp;
                                        if token == eos {
                                            return (i + 1, sc, true, eos, 0.0);
                                        }
                                    }
                                    let n = spec.len();
                                    if spec[n - 1] == eos {
                                        (n, sc, true, eos, 0.0)
                                    } else if out.len() + n == max_tokens {
                                        (n, sc, false, eos, 0.0)
                                    } else {
                                        let (end_tok, _, end_ls) =
                                            greedy_with_norm(&rows[(n - 1) * v..n * v]);
                                        (n, sc, false, end_tok, -end_ls)
                                    }
                                });
                            total_score += spec_score;
                            let done = spec_eos || spec[..kept].contains(&eos);
                            if spec_eos {
                                hit_eos = true;
                            }
                            for &t in &spec[..kept] {
                                if t != eos {
                                    out.push(t);
                                    out_chars += tok_chars(t);
                                }
                            }
                            cache.truncate(base + kept);
                            next = cont;
                            next_lp = cont_lp;
                            if kept >= 2 {
                                cur_di = di;
                                char_drift = offs[pos] as isize - next_end_chars as isize;
                                at = pos + (kept - 1);
                                consecutive_full_resyncs = usize::from(kept == spec.len());
                                unsynced_ascii_steps = 0;
                            } else {
                                consecutive_full_resyncs = 0;
                                unsynced_ascii_steps = next_ascii_steps;
                            }
                            if done {
                                break;
                            }
                            continue;
                        }
                    }
                }
                consecutive_full_resyncs = 0;
                out.push(next);
                let tc = tok_chars(next);
                out_chars += tc;
                unsynced_ascii_steps = next_ascii_steps;
                total_score += next_lp;
                let (t, lp) = self.model.forward_with(&[next], &mut cache, false, greedy);
                next = t;
                next_lp = lp;
                continue;
            };
            // When verifying the entire draft from position 0, the forward pass
            // produces logits for every draft token, so we can compute the exact
            // full-draft log-probability without a second scoring pass.
            let score_full_draft = track_score
                && cur_di == 0
                && at == 0
                && out.is_empty()
                && spec.len() == draft_ids.len()
                && !spec.contains(&eos);
            let base = cache.len();
            let (kept, spec_score, spec_eos, continuation, cont_lp, full_draft_lp) =
                self.model.forward_with(spec, &mut cache, true, |rows| {
                    // The first token was already selected by the previous pass.
                    let mut sc = next_lp;
                    let mut mismatch: Option<(usize, f32, u32, f32, f32, f32)> = None;
                    for (i, &token) in spec.iter().enumerate().skip(1) {
                        let row = &rows[(i - 1) * v..i * v];
                        let (predicted, mx, ls) = greedy_with_norm(row);
                        let lp = -ls;
                        if predicted != token {
                            mismatch = Some((i, sc, predicted, lp, mx, ls));
                            break;
                        }
                        sc += lp;
                        if token == eos {
                            return (i + 1, sc, true, eos, 0.0, None);
                        }
                    }
                    let n = spec.len();
                    let (end_tok, end_mx, end_ls) =
                        if mismatch.is_none() && spec[n - 1] != eos && out.len() + n < max_tokens {
                            let (t, mx, ls) = greedy_with_norm(&rows[(n - 1) * v..n * v]);
                            (Some(t), mx, ls)
                        } else {
                            (None, 0.0, 0.0)
                        };
                    let full_draft_lp = if score_full_draft {
                        let matched = mismatch.map_or(n, |(i, _, _, _, _, _)| i);
                        let mut dsc = sc;
                        for i in matched..n {
                            let row = &rows[(i - 1) * v..i * v];
                            if let Some((mi, _, _, _, mx, ls)) = mismatch
                                && i == mi
                            {
                                dsc += row[spec[i] as usize] - mx - ls;
                            } else {
                                dsc += model::log_prob(row, spec[i] as usize);
                            }
                        }
                        let end_row = &rows[(n - 1) * v..n * v];
                        if end_tok.is_some() {
                            dsc += end_row[eos as usize] - end_mx - end_ls;
                        } else {
                            dsc += model::log_prob(end_row, eos as usize);
                        }
                        Some(dsc)
                    } else {
                        None
                    };
                    if let Some((i, msc, predicted, lp, _, _)) = mismatch {
                        return (i, msc, false, predicted, lp, full_draft_lp);
                    }
                    if spec[n - 1] == eos {
                        (n, sc, true, eos, 0.0, full_draft_lp)
                    } else if out.len() + n == max_tokens {
                        (n, sc, false, eos, 0.0, full_draft_lp)
                    } else {
                        (n, sc, false, end_tok.unwrap_or(eos), -end_ls, full_draft_lp)
                    }
                });
            if full_draft_lp.is_some() {
                draft_score = full_draft_lp;
                score_floor = draft_score.zip(min_margin).map(|(ds, m)| ds + m - 0.01);
            }
            total_score += spec_score;
            let done = spec_eos || spec[..kept].contains(&eos);
            if spec_eos {
                hit_eos = true;
            }
            for &t in &spec[..kept] {
                if t != eos {
                    out.push(t);
                    out_chars += tok_chars(t);
                }
            }
            cache.truncate(base + kept);
            next = continuation;
            next_lp = cont_lp;
            at += kept;
            if kept == spec.len() {
                consecutive_full_resyncs += 1;
            } else {
                consecutive_full_resyncs = 0;
            }
            if done {
                break;
            }
        }
        if prompt_cache_len > 0 && cache.len() >= prompt_cache_len && !cancelled() {
            let keep_out = (cache.len() - prompt_cache_len).min(out.len()).min(96);
            cache.truncate(prompt_cache_len + keep_out);
            cache.trim_excess(self.model.cfg.kv_dim());
            let mut cached_tokens = Vec::with_capacity(prompt_cache_len + keep_out);
            cached_tokens.extend_from_slice(&ids[..prompt_cache_len]);
            cached_tokens.extend_from_slice(&out[..keep_out]);
            let mut cand_scores = Vec::new();
            if track_score {
                if let Some(ds) = draft_score
                    && !draft_ids.is_empty()
                {
                    cand_scores.push((draft_ids.to_vec(), ds));
                }
                if hit_eos && pruned.is_none() && out != draft_ids {
                    cand_scores.push((out.clone(), total_score));
                }
            }
            self.store_prefix(PrefixCache {
                tokens: cached_tokens,
                history: Default::default(),
                prompt_len: prompt_cache_len,
                kv: cache,
                next_greedy: (track_score && initial_prefix.is_none())
                    .then_some((first_next, first_next_lp)),
                cached_greedy: None,
                cand_scores,
            });
        }
        let score =
            (track_score && hit_eos && pruned.is_none() && !cancelled()).then_some(total_score);
        let draft_score = (!cancelled()).then_some(draft_score).flatten();
        let alt_survives = (!cancelled()).then_some(alt_survives).flatten();
        Decoded {
            tokens: out,
            score,
            draft_score,
            pruned,
            alt_survives,
            text: String::new(),
        }
    }

    /// Looks up a single cached exact absolute candidate score for `cand_ids`
    /// under `prompt_ids`.
    fn cached_cand_score(&self, prompt_ids: &[u32], cand_ids: &[u32]) -> Option<f32> {
        let guard = self.prefix_cache.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.as_ref()?;
        if entry.prompt_len != prompt_ids.len()
            || entry.tokens.get(..prompt_ids.len()) != Some(prompt_ids)
        {
            return None;
        }
        entry
            .cand_scores
            .iter()
            .find(|(toks, _)| toks.as_slice() == cand_ids)
            .map(|(_, sc)| *sc)
    }

    /// Looks up any cached greedy-path trace, cached exact score for `draft_ids`,
    /// and alternative candidate token sequences produced by a preceding
    /// `score_tokens` on `prompt_ids`.
    fn cached_greedy_and_draft(
        &self,
        prompt_ids: &[u32],
        draft_ids: &[u32],
        max_tokens: usize,
    ) -> (Option<CachedGreedy>, Option<f32>, Vec<Vec<u32>>) {
        let guard = self.prefix_cache.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.as_ref() else {
            return (None, None, Vec::new());
        };
        if entry.prompt_len != prompt_ids.len()
            || entry.tokens.get(..prompt_ids.len()) != Some(prompt_ids)
        {
            return (None, None, Vec::new());
        }
        let cg = entry
            .cached_greedy
            .as_ref()
            .filter(|g| match g {
                CachedGreedy::Complete { tokens, .. } => tokens.len() <= max_tokens,
                CachedGreedy::Exited { .. } => true,
            })
            .cloned();
        let ds = entry
            .cand_scores
            .iter()
            .find(|(toks, _)| toks.as_slice() == draft_ids)
            .map(|(_, sc)| *sc);
        let alt_drafts: Vec<Vec<u32>> = entry
            .cand_scores
            .iter()
            .filter(|(toks, _)| toks.as_slice() != draft_ids)
            .take(16)
            .map(|(toks, _)| toks.clone())
            .collect();
        (cg, ds, alt_drafts)
    }

    /// Continues decoding from the longest reading-valid prefix of `raw_ids`
    /// under `automaton` with exact branch-and-bound pruning against
    /// `score_floor`. Preserves the caller's prompt KV cache and cached scores.
    #[allow(clippy::too_many_arguments)]
    fn decode_constrained_from_divergence(
        &self,
        prompt_ids: &[u32],
        raw_ids: &[u32],
        draft_ids: &[u32],
        automaton: &sweet_engine::SpellAutomaton,
        score_floor: f32,
        max_tokens: usize,
        reading_chars: usize,
    ) -> Option<(String, f32)> {
        enum StepAction {
            Abort,
            FinishEos(f32),
            Advance(u32, f32, sweet_engine::SpellState),
        }

        if prompt_ids.is_empty()
            || max_tokens == 0
            || score_floor.is_nan()
            || sweet_engine::cancel::is_cancelled()
        {
            return None;
        }
        let eos = self.tokenizer.eos;
        let v = self.model.cfg.vocab_size;
        let is_invalid = |tok: u32| -> bool {
            self.invalid_token
                .get(tok as usize)
                .copied()
                .unwrap_or(false)
        };
        let ends_with_tag = |out: &[u32], next_tok: u32| -> bool {
            self.tag_seqs.iter().any(|seq| {
                let Some((&last, prefix)) = seq.split_last() else {
                    return false;
                };
                last == next_tok && out.ends_with(prefix)
            })
        };

        let mut state = automaton.initial_state()?;
        let mut next_state = sweet_engine::SpellState::default();
        let mut out_tokens = Vec::with_capacity(raw_ids.len().min(max_tokens));
        for &tok in raw_ids {
            if tok == eos || is_invalid(tok) || ends_with_tag(&out_tokens, tok) {
                break;
            }
            let piece = self.tokenizer.piece_bytes(tok);
            if piece.is_empty() || !automaton.advance(&state, piece, &mut next_state) {
                break;
            }
            out_tokens.push(tok);
            std::mem::swap(&mut state, &mut next_state);
        }
        let valid_k = out_tokens.len();
        let step_limit = max_tokens.min(valid_k + (reading_chars + 6).min(24));
        if valid_k > step_limit || (valid_k == step_limit && !state.can_finish()) {
            return None;
        }

        let cancel = sweet_engine::cancel::current();
        let (hit_eos, final_score, final_state, out_tokens) = kernels::pool().install(|| {
            model::in_pool_with(cancel, || {
                let cached = self
                    .prefix_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                let (
                    mut cache,
                    reuse,
                    saved_history,
                    saved_next_greedy,
                    saved_cached_greedy,
                    mut saved_cand_scores,
                ) = match cached {
                    Some(mut entry) => {
                        let exact_prompt = entry.prompt_len == prompt_ids.len()
                            && entry.tokens.starts_with(prompt_ids);
                        let (history, next_greedy, cached_greedy, cand_scores) = if exact_prompt {
                            (
                                entry.history,
                                entry.next_greedy,
                                entry.cached_greedy,
                                entry.cand_scores,
                            )
                        } else {
                            (Default::default(), None, None, Vec::new())
                        };
                        let cap = prompt_ids.len().saturating_sub(1);
                        let common = entry
                            .tokens
                            .iter()
                            .zip(&prompt_ids[..cap])
                            .take_while(|(a, b)| a == b)
                            .count()
                            .min(entry.kv.len());
                        entry.kv.truncate(common);
                        (
                            entry.kv,
                            common,
                            history,
                            next_greedy,
                            cached_greedy,
                            cand_scores,
                        )
                    }
                    None => (
                        self.model.new_cache(),
                        0,
                        Default::default(),
                        None,
                        None,
                        Vec::new(),
                    ),
                };

                let mut cands_buf: Vec<(f32, u32)> = Vec::new();
                let pick_constrained_step = |row: &[f32],
                                             running_score: f32,
                                             cur_state: &sweet_engine::SpellState,
                                             cur_out: &[u32],
                                             at_limit: bool,
                                             cands_buf: &mut Vec<(f32, u32)>|
                 -> StepAction {
                    if sweet_engine::cancel::is_cancelled() || running_score <= score_floor {
                        return StepAction::Abort;
                    }
                    let (mx, lse_rel) = model::log_normalizer(row);
                    let log_norm = mx + lse_rel;
                    let min_logit = (score_floor - running_score) + log_norm;
                    if mx <= min_logit {
                        return StepAction::Abort;
                    }
                    let best_eos_lp = (cur_state.can_finish()
                        && (eos as usize) < row.len()
                        && row[eos as usize] > min_logit)
                        .then(|| row[eos as usize] - log_norm);
                    if at_limit {
                        return best_eos_lp.map_or(StepAction::Abort, StepAction::FinishEos);
                    }
                    let byte_mask = automaton.allowed_first_bytes(cur_state);
                    if byte_mask == [0u64; 4] {
                        return best_eos_lp.map_or(StepAction::Abort, StepAction::FinishEos);
                    }
                    let effective_min_logit = best_eos_lp
                        .map_or(min_logit, |_| min_logit.max(row[eos as usize]))
                        .max(mx - 16.0);
                    cands_buf.clear();
                    let limit = row.len().min(v);
                    for (t, &logit) in row[..limit].iter().enumerate() {
                        if logit <= effective_min_logit {
                            continue;
                        }
                        let tok = t as u32;
                        if tok == eos || is_invalid(tok) {
                            continue;
                        }
                        let piece = self.tokenizer.piece_bytes(tok);
                        let Some(&b0) = piece.first() else {
                            continue;
                        };
                        if (byte_mask[usize::from(b0) >> 6] & (1u64 << (b0 & 63))) == 0 {
                            continue;
                        }
                        if ends_with_tag(cur_out, tok) {
                            continue;
                        }
                        cands_buf.push((logit, tok));
                    }
                    if cands_buf.len() > 64 {
                        cands_buf.select_nth_unstable_by(64, |a, b| b.0.total_cmp(&a.0));
                        cands_buf.truncate(64);
                    }
                    cands_buf.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
                    let mut cand_state = sweet_engine::SpellState::default();
                    let mut tail = [0u32; 16];
                    let tail_len = cur_out.len().min(15);
                    if tail_len > 0 {
                        tail[..tail_len].copy_from_slice(&cur_out[cur_out.len() - tail_len..]);
                    }
                    for &(logit, tok) in cands_buf.iter() {
                        let piece = self.tokenizer.piece_bytes(tok);
                        if !automaton.advance(cur_state, piece, &mut cand_state) {
                            continue;
                        }
                        tail[tail_len] = tok;
                        if is_repeating_tail(&tail[..=tail_len]) {
                            continue;
                        }
                        return StepAction::Advance(tok, logit - log_norm, cand_state);
                    }
                    best_eos_lp.map_or(StepAction::Abort, StepAction::FinishEos)
                };

                let on_draft_prefix = !draft_ids.is_empty()
                    && valid_k <= draft_ids.len()
                    && out_tokens.as_slice() == &draft_ids[..valid_k]
                    && !draft_ids.contains(&eos);
                let spec_draft: Option<&[u32]> =
                    on_draft_prefix.then(|| &draft_ids[..draft_ids.len().min(step_limit)]);
                let spec_len = spec_draft.map_or(out_tokens.len(), |s| s.len());
                let tail_p = prompt_ids.len() - reuse;
                let mut combined = Vec::with_capacity(tail_p + spec_len);
                combined.extend_from_slice(&prompt_ids[reuse..]);
                combined.extend_from_slice(spec_draft.unwrap_or(&out_tokens));
                let logits_from = tail_p - 1;
                let (accepted_j, mut running_score, mut out_tokens, mut state, mut action) = self
                    .model
                    .forward_with_from(&combined, &mut cache, logits_from, |rows| {
                        let mut sc = 0.0f32;
                        for (i, &tok) in out_tokens.iter().enumerate() {
                            let row = &rows[i * v..(i + 1) * v];
                            let tok_idx = tok as usize;
                            if tok_idx >= row.len() {
                                return (valid_k, sc, out_tokens, state, StepAction::Abort);
                            }
                            let (mx, lse_rel) = model::log_normalizer(row);
                            sc += row[tok_idx] - (mx + lse_rel);
                        }
                        let mut cur_tokens = out_tokens;
                        let mut cur_state = state;
                        let mut cur_j = valid_k;
                        let act = loop {
                            let next_row = &rows[cur_j * v..(cur_j + 1) * v];
                            let step = pick_constrained_step(
                                next_row,
                                sc,
                                &cur_state,
                                &cur_tokens,
                                cur_j == step_limit,
                                &mut cands_buf,
                            );
                            match step {
                                StepAction::Advance(tok, lp, next_st)
                                    if spec_draft
                                        .and_then(|s| s.get(cur_j))
                                        .is_some_and(|&expected| expected == tok) =>
                                {
                                    cur_tokens.push(tok);
                                    sc += lp;
                                    cur_state = next_st;
                                    cur_j += 1;
                                }
                                StepAction::FinishEos(_)
                                    if !draft_ids.is_empty()
                                        && cur_tokens.as_slice() == draft_ids =>
                                {
                                    break StepAction::Abort;
                                }
                                other => break other,
                            }
                        };
                        (cur_j, sc, cur_tokens, cur_state, act)
                    });
                cache.truncate(prompt_ids.len() + accepted_j);

                while let StepAction::Advance(tok, lp, next_st) = action {
                    out_tokens.push(tok);
                    running_score += lp;
                    state = next_st;
                    let at_limit = out_tokens.len() == step_limit;
                    action = self.model.forward_with_from(&[tok], &mut cache, 0, |row| {
                        pick_constrained_step(
                            row,
                            running_score,
                            &state,
                            &out_tokens,
                            at_limit,
                            &mut cands_buf,
                        )
                    });
                }

                let mut hit_eos = false;
                if let StepAction::FinishEos(elp) = action
                    && (draft_ids.is_empty() || out_tokens.as_slice() != draft_ids)
                {
                    running_score += elp;
                    hit_eos = true;
                }

                if cache.len() >= prompt_ids.len() && !sweet_engine::cancel::is_cancelled() {
                    cache.truncate(prompt_ids.len());
                    cache.trim_excess(self.model.cfg.kv_dim());
                    if hit_eos
                        && !saved_cand_scores
                            .iter()
                            .any(|(toks, _)| toks.as_slice() == out_tokens.as_slice())
                    {
                        saved_cand_scores.push((out_tokens.clone(), running_score));
                    }
                    self.store_prefix(PrefixCache {
                        tokens: prompt_ids.to_vec(),
                        history: saved_history,
                        prompt_len: prompt_ids.len(),
                        kv: cache,
                        next_greedy: saved_next_greedy,
                        cached_greedy: saved_cached_greedy,
                        cand_scores: saved_cand_scores,
                    });
                }

                (hit_eos, running_score, state, out_tokens)
            })
        });

        if !hit_eos || !final_state.can_finish() || sweet_engine::cancel::is_cancelled() {
            return None;
        }
        let raw_text = self.tokenizer.decode(&out_tokens);
        let gen_str = unify_digit_width(raw_text.trim()).into_owned();
        if gen_str.is_empty() {
            return None;
        }
        let canonical_ids = self.tokenizer.encode(&normalize(&gen_str));
        let final_score = if canonical_ids == out_tokens {
            final_score
        } else {
            let scores = self.score_tokens(prompt_ids.to_vec(), &[canonical_ids], false, false);
            if sweet_engine::cancel::is_cancelled() {
                return None;
            }
            *scores.first()?
        };
        (final_score > score_floor).then_some((gen_str, final_score))
    }

    fn store_prefix(&self, mut entry: PrefixCache) {
        if sweet_engine::system_load::state().high_memory {
            entry
                .kv
                .compact_prefix(self.model.cfg.kv_dim(), PRESSURE_KV_BYTES);
            entry.tokens.truncate(entry.kv.len());
            entry.tokens.shrink_to_fit();
            entry.history = Default::default();
            entry.cached_greedy = None;
            entry.cand_scores = Vec::new();
            if entry.tokens.len() < entry.prompt_len {
                entry.next_greedy = None;
            }
        }
        *self.prefix_cache.lock().unwrap_or_else(|e| e.into_inner()) =
            (!entry.kv.is_empty()).then_some(entry);
    }

    /// Counts raw non-UTF-8 byte-fallback tokens in `tokens`.
    fn byte_fallback_count(&self, tokens: &[u32]) -> usize {
        tokens
            .iter()
            .filter(|&&t| {
                self.byte_fallback_token
                    .get(t as usize)
                    .copied()
                    .unwrap_or(false)
            })
            .count()
    }

    /// Log-probability of each candidate (plus the end-of-sequence token)
    /// given the prompt. The candidates form a token trie that is evaluated
    /// in a single tree-attention pass, with the prompt as the trunk.
    pub fn score(&self, prompt: &str, candidates: &[String]) -> Vec<f32> {
        self.score_candidates(prompt, candidates, false)
    }

    fn score_candidates(&self, prompt: &str, candidates: &[String], relative: bool) -> Vec<f32> {
        self.score_candidates_opt(prompt, candidates, relative, false)
    }

    fn score_candidates_opt(
        &self,
        prompt: &str,
        candidates: &[String],
        relative: bool,
        check_greedy: bool,
    ) -> Vec<f32> {
        let mut parts = Vec::new();
        let mut ids = Vec::with_capacity(prompt.len() / 2 + 4);
        if self.add_bos {
            ids.push(self.tokenizer.bos);
        }
        self.tokenizer.encode_into(prompt, &mut ids, &mut parts);
        let toks: Vec<_> = candidates
            .iter()
            .map(|c| {
                let norm = normalize(c);
                let mut v = Vec::with_capacity(norm.len() / 2 + 2);
                self.tokenizer.encode_into(&norm, &mut v, &mut parts);
                v
            })
            .collect();
        self.score_tokens(ids, &toks, relative, check_greedy)
    }

    fn score_tokens(
        &self,
        ids: Vec<u32>,
        toks: &[Vec<u32>],
        relative: bool,
        check_greedy: bool,
    ) -> Vec<f32> {
        self.score_tokens_with_offset(ids, toks, relative, check_greedy, false)
            .0
    }

    fn score_tokens_with_offset(
        &self,
        mut ids: Vec<u32>,
        toks: &[Vec<u32>],
        relative: bool,
        check_greedy: bool,
        export_scores: bool,
    ) -> (Vec<f32>, f32) {
        let prompt_len = ids.len();
        // Shared prefix tokens contribute the same log-probability to every
        // candidate. Keep them in the prompt and skip their vocabulary projections.
        let mut shared = 0;
        if relative
            && toks.len() > 1
            && !ids.is_empty()
            && let Some(first) = toks.first()
        {
            shared = first
                .iter()
                .enumerate()
                .take_while(|&(i, token)| {
                    toks[1..]
                        .iter()
                        .all(|candidate| candidate.get(i) == Some(token))
                })
                .count();
            ids.extend_from_slice(&first[..shared]);
        }
        let p = ids.len();
        if p == 0 {
            return (vec![f32::NEG_INFINITY; toks.len()], 0.0);
        }
        // Cache both the full prompt and any shared candidate prefix `ids[..p]`
        // so an immediate follow-up `generate` on the same prompt reuses all
        // prompt and shared-trunk KV states without recomputing them.
        let cacheable_len = p;
        let max_reuse_prefix = if check_greedy || (export_scores && shared > 0) {
            prompt_len.saturating_sub(1)
        } else {
            p - 1
        };
        let mode = (relative, check_greedy, export_scores);
        let mut reused = Vec::new();
        let cached = {
            let mut slot = self.prefix_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = slot.as_ref()
                && !entry.history.is_empty()
                && !sweet_engine::cancel::is_cancelled()
                && !sweet_engine::system_load::state().high_memory
            {
                for (age, last) in entry.history.iter().enumerate() {
                    // Greedy scoring also populates metadata tied to the current
                    // KV state. Older entries are useful for scores only.
                    if check_greedy && age != 0 {
                        break;
                    }
                    if last.prompt_len != prompt_len || last.mode != mode || last.ids != ids {
                        continue;
                    }
                    if last.candidates == toks {
                        return (last.scores.clone(), last.offset);
                    }
                    if let Some(trie) = &last.trie
                        && toks.len() <= 32
                    {
                        reused.resize(toks.len(), None);
                        for (score, t) in reused.iter_mut().zip(toks) {
                            if score.is_none() {
                                *score = trie.lookup(&t[shared..]);
                            }
                        }
                        if reused.iter().all(Option::is_some) {
                            return (reused.into_iter().flatten().collect(), last.offset);
                        }
                    }
                }
            }
            slot.take()
        };
        let (mut cache, reuse, mut history, prev_cand_scores) = match cached {
            Some(mut entry) => {
                let common = entry
                    .tokens
                    .iter()
                    .zip(&ids[..max_reuse_prefix])
                    .take_while(|(a, b)| a == b)
                    .count();
                entry.kv.truncate(common);
                let prev_scores = if entry.prompt_len == prompt_len
                    && entry.tokens.get(..prompt_len) == Some(&ids[..prompt_len])
                {
                    entry.cand_scores
                } else {
                    Vec::new()
                };
                (entry.kv, common, entry.history, prev_scores)
            }
            None => (self.model.new_cache(), 0, Default::default(), Vec::new()),
        };
        // Suffix of the prompt+shared chain that is not in `cache` yet.
        let tail_p = p - reuse;
        let cand_cap: usize = toks.iter().map(|t| t.len().saturating_sub(shared)).sum();
        let mut nodes: Vec<u32> = Vec::with_capacity(tail_p + cand_cap);
        nodes.extend_from_slice(&ids[reuse..]);
        let mut parents: Vec<Option<usize>> = Vec::with_capacity(tail_p + cand_cap);
        parents.extend((0..tail_p).map(|i| i.checked_sub(1)));
        let mut children: tokenizer::PairMap<(u32, u32), usize> =
            tokenizer::PairMap::with_capacity_and_hasher(cand_cap, Default::default());
        enum End {
            Cached(f32),
            Node(usize),
        }
        let mut ends = Vec::with_capacity(toks.len());
        for (index, t) in toks.iter().enumerate() {
            if let Some(&Some(score)) = reused.get(index) {
                ends.push(End::Cached(score));
                continue;
            }
            let mut cur: Option<usize> = tail_p.checked_sub(1);
            for &tok in &t[shared..] {
                let key = (cur.map_or(u32::MAX, |c| c as u32), tok);
                let next = *children.entry(key).or_insert_with(|| {
                    nodes.push(tok);
                    parents.push(cur);
                    nodes.len() - 1
                });
                cur = Some(next);
            }
            ends.push(End::Node(cur.expect("non-empty prompt")));
        }
        let save_kv_prefix = cacheable_len.saturating_sub(reuse);
        let v = self.model.cfg.vocab_size;
        let eos = self.tokenizer.eos as usize;
        let prompt_last_node = (prompt_len - 1).saturating_sub(reuse);
        // Logits are normally only needed from the last shared/prompt token on.
        // When `check_greedy` is set, also include `OUTPUT_TAG` and the shared
        // prefix so we can check whether any candidate is already the model's
        // exact greedy output (eliminating a follow-up `generate` pass).
        let from = if check_greedy || (export_scores && shared > 0) {
            prompt_last_node
        } else {
            tail_p - 1
        };
        let capture_first_greedy = check_greedy || (shared == 0 && p == prompt_len);
        let pressure = sweet_engine::system_load::state().high_memory;
        let snapshot_ok = !pressure
            && toks.len() <= 32
            && cand_cap <= 1024
            && toks.iter().map(Vec::len).sum::<usize>() <= 1024;
        let mut stopping_scores = None;
        let (scores, next_greedy, cached_greedy, cand_scores, shared_lp) =
            self.model.forward_tree_caching_with(
                &nodes,
                &parents,
                &mut cache,
                save_kv_prefix,
                from,
                |logits| {
                    let row = |i: usize| -> &[f32] { &logits[(i - from) * v..(i - from + 1) * v] };
                    // A branch can score several child tokens and EOS from the same logits.
                    let normalizers: Vec<_> = if logits.len() >= 16 * v
                        && !sweet_engine::system_load::state().high_memory
                    {
                        use rayon::prelude::*;
                        logits
                            .par_chunks_exact(v)
                            .map(model::log_normalizer)
                            .collect()
                    } else {
                        logits.chunks_exact(v).map(model::log_normalizer).collect()
                    };
                    let greedy_at = |node_idx: usize| -> (u32, f32) {
                        let r = row(node_idx);
                        let (mx, log_sum) = normalizers[node_idx - from];
                        let tok = model::find_max_index(r, mx);
                        (tok as u32, r[tok] - mx - log_sum)
                    };
                    let first_greedy = if capture_first_greedy
                        && prompt_last_node >= from
                        && !normalizers.is_empty()
                    {
                        Some(greedy_at(prompt_last_node))
                    } else {
                        None
                    };
                    let log_prob = |i, token| {
                        let (mx, log_sum) = normalizers[i - from];
                        row(i)[token] - mx - log_sum
                    };
                    // Cumulative log-prob of the candidate part of the path to each node.
                    let mut cum = vec![0f32; nodes.len()];
                    for i in tail_p..nodes.len() {
                        let par = parents[i].expect("candidate nodes have a parent");
                        cum[i] = cum[par] + log_prob(par, nodes[i] as usize);
                    }
                    if snapshot_ok && !check_greedy {
                        stopping_scores = Some(
                            (tail_p - 1..nodes.len())
                                .map(|i| cum[i] + log_prob(i, eos))
                                .collect(),
                        );
                    }
                    let scores: Vec<f32> = ends
                        .iter()
                        .map(|end| match *end {
                            End::Cached(score) => score,
                            End::Node(i) => cum[i] + log_prob(i, eos),
                        })
                        .collect();
                    // When `check_greedy` is set, trace the single greedy path
                    // from `prompt_last_node` down the shared trunk and trie
                    // `children`. Either greedy hits `EOS` inside the trie
                    // (`Complete`, 0 ms generation), or it exits at a non-trie
                    // token whose cumulative log-prob is an exact upper bound on
                    // the finished greedy score (`Exited`).
                    let mut shared_lp = 0.0f32;
                    if (check_greedy || export_scores) && !normalizers.is_empty() {
                        for step in 0..shared {
                            let par = prompt_last_node + step;
                            let tok = nodes[par + 1] as usize;
                            shared_lp += log_prob(par, tok);
                        }
                    }
                    let (cached_greedy, cand_scores) = if check_greedy && !normalizers.is_empty() {
                        let cand_scores: Vec<(Vec<u32>, f32)> = toks
                            .iter()
                            .zip(&scores)
                            .map(|(t, &sc)| (t.clone(), sc + shared_lp))
                            .collect();
                        let mut g_tokens: Vec<u32> = Vec::with_capacity(shared + 8);
                        let mut g_score = 0.0f32;
                        let mut cur_node = prompt_last_node;
                        let mut step = 0usize;
                        let mut first_step = first_greedy;
                        let trace = loop {
                            let (gtok, glp) =
                                first_step.take().unwrap_or_else(|| greedy_at(cur_node));
                            if gtok as usize == eos {
                                break CachedGreedy::Complete {
                                    tokens: g_tokens,
                                    score: g_score + glp,
                                };
                            }
                            g_tokens.push(gtok);
                            g_score += glp;
                            if step < shared {
                                let trunk_tok = nodes[prompt_last_node + step + 1];
                                if gtok == trunk_tok {
                                    cur_node = prompt_last_node + step + 1;
                                    step += 1;
                                    continue;
                                }
                                break CachedGreedy::Exited {
                                    prefix: g_tokens,
                                    prefix_score: g_score,
                                };
                            } else if let Some(&next_node) = children.get(&(cur_node as u32, gtok))
                            {
                                cur_node = next_node;
                                step += 1;
                                continue;
                            } else {
                                break CachedGreedy::Exited {
                                    prefix: g_tokens,
                                    prefix_score: g_score,
                                };
                            }
                        };
                        (Some(trace), cand_scores)
                    } else {
                        (None, Vec::new())
                    };
                    (scores, first_greedy, cached_greedy, cand_scores, shared_lp)
                },
            );
        if !cache.is_empty() && !sweet_engine::cancel::is_cancelled() {
            let cached_len = cache.len().min(p);
            cache.truncate(cached_len);
            cache.trim_excess(self.model.cfg.kv_dim());
            let has_full_prompt = cached_len >= prompt_len;
            if cached_len == p && snapshot_ok && p <= 1024 {
                history.truncate(SCORE_HISTORY - 1);
                history.push_front(ScoreSnapshot {
                    ids: ids.clone(),
                    prompt_len,
                    candidates: toks.to_vec(),
                    mode,
                    scores: scores.clone(),
                    offset: shared_lp,
                    trie: stopping_scores.map(|scores| ScoredTrie {
                        root: tail_p - 1,
                        children,
                        scores,
                    }),
                });
            } else {
                history.clear();
            }
            let merged_cand_scores = if has_full_prompt {
                let mut merged = cand_scores;
                for (toks, sc) in prev_cand_scores {
                    if merged.len() >= 16 {
                        break;
                    }
                    if !merged.iter().any(|(existing, _)| existing == &toks) {
                        merged.push((toks, sc));
                    }
                }
                merged
            } else {
                Vec::new()
            };
            self.store_prefix(PrefixCache {
                history,
                tokens: ids[..cached_len].to_vec(),
                prompt_len,
                kv: cache,
                next_greedy: has_full_prompt.then_some(next_greedy).flatten(),
                cached_greedy: has_full_prompt.then_some(cached_greedy).flatten(),
                cand_scores: merged_cand_scores,
            });
        }
        (scores, shared_lp)
    }
}

/// Candidate pool and scoring parameters used by [`ZenzReranker`] for a reading.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CandidateParams {
    pub n: usize,
    pub mid_sentence: bool,
    pub effective_mix: f32,
    pub override_margin: f32,
    pub cost_window: i32,
}

#[allow(clippy::too_many_arguments)]
fn compute_candidate_params(
    reading: &str,
    left_context: &str,
    n: usize,
    n_without_context: usize,
    n_very_long: usize,
    mix: f32,
    override_margin: f32,
    is_small: bool,
    is_xsmall: bool,
) -> CandidateParams {
    const LONG_READING_CHARS: usize = 16;
    let chars = reading.chars().count();
    let mid_sentence = is_mid_sentence(left_context);
    let pool_n = if chars >= VERY_LONG_READING_CHARS {
        n_very_long
    } else if mid_sentence {
        n
    } else if chars >= LONG_READING_CHARS {
        n_without_context
    } else {
        n
    };
    let lattice_weight = if (chars >= 20 && is_xsmall) || (chars >= SHORT_READING_CHARS && is_small)
    {
        0.5
    } else {
        1.0
    };
    let base_mix = if mid_sentence {
        mix.min(0.20)
    } else if chars <= 3 {
        mix.max(0.85)
    } else if chars <= 5 {
        mix.max(0.55)
    } else {
        mix
    };
    let effective_mix = if mid_sentence {
        base_mix
    } else {
        base_mix * lattice_weight
    };
    let effective_override = if mid_sentence {
        0.0
    } else if chars >= SHORT_READING_CHARS && is_small {
        override_margin * 0.25
    } else {
        override_margin * lattice_weight
    };
    CandidateParams {
        n: pool_n,
        mid_sentence,
        effective_mix,
        override_margin: effective_override,
        cost_window: if mid_sentence { 3200 } else { 2000 },
    }
}

/// [`sweet_engine::Reranker`] backed by a zenz model: scores the lattice's
/// N-best sentences and mixes in the lattice cost.
pub struct ZenzReranker {
    pub zenz: Zenz,
    /// Number of lattice candidates to offer in ordinary conversions.
    pub n: usize,
    /// Number of lattice candidates to offer for a long reading without context.
    pub n_without_context: usize,
    /// Number of lattice candidates to offer for a very long reading without
    /// context, where several spans can be ambiguous at once.
    pub n_very_long: usize,
    /// Weight of the lattice cost (in nats, cost / 500) relative to the
    /// model log-probability.
    pub mix: f32,
    /// Shortest reading (in characters) for which the model generates its
    /// own conversion.
    pub generate_min_chars: usize,
    /// How much higher (in nats) the model must score its own conversion
    /// than the best lattice candidate to use it.
    pub generate_margin: f32,
    /// The same margin for readings long enough to combine several ambiguous
    /// spans, where a model generation can beat every lattice candidate.
    pub generate_margin_long: f32,
    /// How much better (in nats) a reranked candidate must score than the
    /// best lattice candidate before it replaces it. Near-ties keep the
    /// lattice order, which carries the dictionary's own preferences.
    pub override_margin: f32,
    /// Extra margin for a reranked candidate that only writes kana of the
    /// lattice best in the other script (やばい for ヤバい). The model leans to
    /// general orthography; the dictionary and the user's history carry the
    /// spelling the user prefers.
    pub script_margin: f32,
    /// The least the model must prefer its own conversion when dictionary
    /// words spell it, on top of the lattice cost difference.
    pub generate_spelled_margin: f32,
    /// Longest reading (in characters) for which the model generates.
    pub generate_max_chars: usize,
    /// Last greedy generation `(reading, tokens)` for speculative carryover across keystrokes.
    last_generated: std::sync::Mutex<Option<(String, Vec<u32>)>>,
}

impl ZenzReranker {
    pub fn new(zenz: Zenz) -> Self {
        // Both model sizes rank best when the model carries more weight than
        // the lattice cost, but only when it clearly prefers its choice: see
        // `override_margin`. Xsmall still needs stronger evidence before its
        // own generation replaces a ranked candidate.
        let cfg = &zenz.model.cfg;
        let (mix, override_margin, generate_margin, generate_margin_long, generate_spelled_margin) =
            match (cfg.arch, cfg.n_layer, cfg.n_embd, cfg.vocab_size) {
                (model::Arch::Gpt2, 12, 768, 6000) => (0.70, 0.80, 2.00, 0.80, 1.20),
                (model::Arch::Gpt2, 6, 512, 6000) => (0.80, 1.00, 3.0, 3.0, 2.0),
                (model::Arch::Llama, _, e, _) if e <= 512 => (0.70, 0.35, 3.0, 3.0, 2.0),
                _ => (0.70, 0.80, 2.00, 0.40, 1.20),
            };
        Self {
            zenz,
            n: 8,
            n_without_context: 10,
            n_very_long: 20,
            mix,
            override_margin,
            script_margin: 0.5,
            generate_min_chars: 10,
            generate_margin,
            generate_margin_long,
            generate_spelled_margin,
            generate_max_chars: 120,
            last_generated: std::sync::Mutex::new(None),
        }
    }

    /// Returns the exact candidate pool size and scoring parameters that this
    /// reranker uses for `(reading, left_context)`.
    pub fn candidate_params(&self, reading: &str, left_context: &str) -> CandidateParams {
        use sweet_engine::Reranker as _;
        let chars = reading.chars().count();
        let mid_sentence = is_mid_sentence(left_context);
        CandidateParams {
            n: self.candidates_for(reading, left_context),
            mid_sentence,
            effective_mix: self.effective_mix(chars, mid_sentence),
            override_margin: self.effective_override(chars, mid_sentence),
            cost_window: if mid_sentence { 3200 } else { 2000 },
        }
    }

    /// Captures this reranker's pool and scoring settings into a closure so
    /// callers such as `sweet-cli dump-lattice` can query exact parameters
    /// after moving the reranker into a `Converter`.
    pub fn candidate_params_resolver(&self) -> impl Fn(&str, &str) -> CandidateParams + 'static {
        let (n, n_without_context, n_very_long) =
            (self.n, self.n_without_context, self.n_very_long);
        let (mix, override_margin) = (self.mix, self.override_margin);
        let (is_small, is_xsmall) = (self.zenz.is_small(), self.zenz.is_xsmall());
        move |reading, left_context| {
            compute_candidate_params(
                reading,
                left_context,
                n,
                n_without_context,
                n_very_long,
                mix,
                override_margin,
                is_small,
                is_xsmall,
            )
        }
    }

    /// Returns the default candidate pool and scoring parameters for
    /// `(reading, left_context)` matching the small (12-layer GPT-2) defaults
    /// without loading a model file.
    pub fn default_candidate_params(
        reading: &str,
        left_context: &str,
        mix: f32,
        override_margin: f32,
    ) -> CandidateParams {
        compute_candidate_params(
            reading,
            left_context,
            8,
            10,
            20,
            mix,
            override_margin,
            true,
            false,
        )
    }

    fn is_confident_lattice(
        &self,
        reading: &str,
        left_context: &str,
        cands: &[sweet_engine::Conversion],
    ) -> bool {
        is_confident_lattice_candidates(reading, left_context, cands)
    }

    fn choose_inner(
        &self,
        reading: &str,
        left_context: &str,
        cands: &[sweet_engine::Conversion],
        allow_check_greedy: bool,
    ) -> Option<usize> {
        self.choose_with_recombine(reading, left_context, cands, allow_check_greedy, None)
            .map(|(idx, _)| idx)
    }

    #[allow(clippy::type_complexity)]
    fn choose_with_recombine(
        &self,
        reading: &str,
        left_context: &str,
        cands: &[sweet_engine::Conversion],
        allow_check_greedy: bool,
        cost_of_words: Option<&dyn Fn(&[sweet_engine::Word]) -> i32>,
    ) -> Option<(usize, Option<(Vec<sweet_engine::Word>, i32)>)> {
        if self.is_confident_lattice(reading, left_context, cands) {
            return Some((0, None));
        }
        // Preserve dictionary spellings such as IME and UdonSharp when the model
        // prefers spelling them phonetically. Still rerank the surrounding text.
        let coverage = |c: &sweet_engine::Conversion| -> usize {
            c.segments
                .iter()
                .flat_map(|s| &s.words)
                .filter(|w| is_protected_word(w))
                .map(|w| w.reading.len())
                .sum()
        };
        // Keep the lattice best's coverage without forcing spellings from other
        // candidates (しょっぴんぐ -> しょっPNG).
        let first = cands.first()?;
        let lattice_coverage = coverage(first);
        let mut eligible: Vec<usize> = (0..cands.len())
            .filter(|&i| lattice_coverage == 0 || i == 0 || coverage(&cands[i]) >= lattice_coverage)
            .collect();
        // Distant lattice paths are usually poor homophones. Left context
        // gives the model more evidence, so keep a wider window in that case.
        let best_cost = eligible.iter().map(|&i| cands[i].cost).min()?;
        let repeated = repeated_homophone_in(reading, first).map(|(reading, count)| {
            (
                reading,
                count,
                first.homophone_repetitions(reading, count).unwrap_or(0),
            )
        });
        let repetitions = |candidate: &sweet_engine::Conversion| {
            repeated.map_or(0, |(reading, count, original)| {
                candidate
                    .homophone_repetitions(reading, count)
                    .unwrap_or(original)
            })
        };
        let mid_sentence = is_mid_sentence(left_context);
        let reading_chars = reading.chars().count();
        // For isolated short readings rely more on the lattice. Keep the
        // wider search for very short, often ambiguous homophones.
        let cost_window = if mid_sentence {
            3200
        } else if (4..=8).contains(&reading_chars)
            && left_context.is_empty()
            && repeated.is_none()
            && self.zenz.is_xsmall()
        {
            800
        } else {
            2000
        };
        eligible.retain(|&i| {
            let candidate = &cands[i];
            let window = if repeated
                .is_some_and(|(_, count, original)| count >= 3 && repetitions(candidate) < original)
            {
                4500
            } else {
                cost_window
            };
            candidate.cost <= best_cost.saturating_add(window)
        });
        if eligible.len() == 1 {
            return eligible.first().copied().map(|i| (i, None));
        }
        let prompt = self.zenz.prompt_for(reading, left_context);
        let prompt_ids = self.zenz.encode_prompt(&prompt);
        if prompt_ids.is_empty() {
            return None;
        }
        let mut surfaces: Vec<String> = Vec::with_capacity(eligible.len());
        let mut cand_toks: Vec<Vec<u32>> = Vec::with_capacity(eligible.len());
        let mut parts_buf = Vec::new();
        for &i in &eligible {
            let surface = cands[i].surface();
            let norm = normalize(&surface);
            let mut v = Vec::with_capacity(norm.len() / 2 + 2);
            self.zenz
                .tokenizer
                .encode_into(&norm, &mut v, &mut parts_buf);
            surfaces.push(surface);
            cand_toks.push(v);
        }
        // Keep the candidate trie bounded on long sentences while admitting
        // one representative per distinct divergence site first so early
        // variants cannot starve late homophones out of the scoring pass.
        let (trie_min_chars, min_keep, max_trie_nodes, low_branch) = if allow_check_greedy {
            (4usize, 6usize, 56usize, 3usize)
        } else {
            (4usize, 5usize, 44usize, 2usize)
        };
        if repeated.is_none() && reading_chars >= trie_min_chars && eligible.len() > min_keep {
            let shared_prefix = cand_toks[0]
                .iter()
                .enumerate()
                .take_while(|&(ti, tok)| cand_toks[1..].iter().all(|c| c.get(ti) == Some(tok)))
                .count();
            let mut seen_lcps: Vec<usize> = Vec::new();
            let mut first_per_site: Vec<usize> = Vec::with_capacity(eligible.len());
            let mut rest_order: Vec<usize> = Vec::with_capacity(eligible.len());
            for (idx, toks) in cand_toks.iter().enumerate().skip(1) {
                let lcp = cand_toks[0]
                    .iter()
                    .zip(toks)
                    .take_while(|(a, b)| a == b)
                    .count();
                if !seen_lcps.contains(&lcp) {
                    seen_lcps.push(lcp);
                    first_per_site.push(idx);
                } else {
                    rest_order.push(idx);
                }
            }
            let mut admission_order = Vec::with_capacity(eligible.len());
            admission_order.push(0usize);
            admission_order.extend(first_per_site);
            admission_order.extend(rest_order);

            let mut children: tokenizer::PairMap<(u32, u32), usize> = Default::default();
            let mut next_node = 1usize;
            let mut admitted: Vec<usize> = Vec::with_capacity(eligible.len());
            for (rank, idx) in admission_order.into_iter().enumerate() {
                let toks = &cand_toks[idx];
                let mut cur = 0u32;
                let mut added = 0usize;
                for &tok in &toks[shared_prefix..] {
                    if let Some(&child) = children.get(&(cur, tok)) {
                        cur = child as u32;
                    } else {
                        added += 1;
                        cur = u32::MAX;
                    }
                }
                let current_nodes = next_node - 1;
                if rank < min_keep
                    || current_nodes + added <= max_trie_nodes
                    || (added <= low_branch && current_nodes + added <= max_trie_nodes + 8)
                {
                    let mut cur = 0u32;
                    for &tok in &toks[shared_prefix..] {
                        let next = *children.entry((cur, tok)).or_insert_with(|| {
                            let id = next_node;
                            next_node += 1;
                            id
                        });
                        cur = next as u32;
                    }
                    admitted.push(idx);
                }
            }
            admitted.sort_unstable();
            let mut keep_idx = 0usize;
            for &idx in &admitted {
                eligible[keep_idx] = eligible[idx];
                surfaces[keep_idx] = std::mem::take(&mut surfaces[idx]);
                cand_toks[keep_idx] = std::mem::take(&mut cand_toks[idx]);
                keep_idx += 1;
            }
            eligible.truncate(keep_idx);
            surfaces.truncate(keep_idx);
            cand_toks.truncate(keep_idx);
        }
        let check_greedy = allow_check_greedy
            && (self.generate_min_chars..=self.generate_max_chars).contains(&reading_chars)
            && !reading
                .bytes()
                .any(|b| b.is_ascii_alphabetic() || b.is_ascii_digit())
            && repeated.is_none();
        let allow_recombine = cost_of_words.is_some() && eligible.len() >= 3 && repeated.is_none();
        let need_offset = sweet_engine::rerank_scores::enabled() || allow_recombine;
        let (scores, offset) = if !allow_check_greedy && !sweet_engine::rerank_scores::enabled() {
            let cached: Vec<Option<f32>> = cand_toks
                .iter()
                .map(|t| self.zenz.cached_cand_score(&prompt_ids, t))
                .collect();
            let misses = cached.iter().filter(|s| s.is_none()).count();
            if misses == 0 {
                (cached.into_iter().map(Option::unwrap).collect(), 0.0)
            } else if misses == 1
                && cand_toks.len() >= 2
                && let Some(miss_idx) = cached.iter().position(Option::is_none)
            {
                let s = self.zenz.score_tokens(
                    prompt_ids.clone(),
                    &[cand_toks[miss_idx].clone()],
                    false,
                    false,
                );
                if sweet_engine::cancel::is_cancelled() {
                    return None;
                }
                let [missed_score] = s.as_slice() else {
                    return None;
                };
                let scores = cached
                    .into_iter()
                    .map(|sc| sc.unwrap_or(*missed_score))
                    .collect();
                (scores, 0.0)
            } else {
                self.zenz.score_tokens_with_offset(
                    prompt_ids.clone(),
                    &cand_toks,
                    true,
                    check_greedy,
                    need_offset,
                )
            }
        } else {
            self.zenz.score_tokens_with_offset(
                prompt_ids.clone(),
                &cand_toks,
                true,
                check_greedy,
                need_offset,
            )
        };
        if sweet_engine::cancel::is_cancelled() {
            return None;
        }
        sweet_engine::rerank_scores::record(|| {
            surfaces
                .iter()
                .cloned()
                .zip(scores.iter().map(|score| score + offset))
        });
        // Repeated readings can make the model copy the first spelling even
        // where another word is plausible. Keep the original as an option, and
        // reduce lattice cost weight so the lattice's repetition bias does not
        // override distinct homophones.
        let (repetition_weight, effective_mix) = match repeated {
            Some((_, count, _)) if count >= 3 => (3.2, self.mix.min(0.12)),
            Some(_) => (2.7, self.mix.min(0.12)),
            None => (2.7, self.effective_mix(reading_chars, mid_sentence)),
        };
        let ranks: Vec<f32> = (0..eligible.len())
            .map(|i| {
                let candidate = &cands[eligible[i]];
                scores[i]
                    - effective_mix * candidate.cost as f32 / 500.0
                    - repetition_weight * repetitions(candidate) as f32
            })
            .collect();
        // When continuing mid-sentence or converting a long multi-clause
        // sentence, let zenz break ties without requiring an extra margin.
        let base_override = self.effective_override(reading_chars, mid_sentence);
        // Apply guard surcharges per challenger rather than only to the raw
        // argmax so a rejected script/kana favorite cannot mask a valid
        // homophone runner-up that still clears its own margin.
        let bf0 = self.lexical_oov_byte_tokens(&cands[eligible[0]]);
        let challenger_surcharge =
            |cand: &sweet_engine::Conversion, cand_surface: &str, cand_toks: &[u32]| -> f32 {
                let mut extra = 0.0f32;
                if respells(&surfaces[0], cand_surface) {
                    extra += self.script_margin;
                }
                if adds_bos_symbol_counter(reading, left_context, &surfaces[0], cand_surface) {
                    extra += 2.0;
                }
                if unsplits_lexical_word(&cands[eligible[0]], cand) {
                    extra += 1.5;
                }
                extra += kanji_to_kana_margin(&cands[eligible[0]], cand);
                if bf0 > 0 {
                    let bf_cand = self.zenz.byte_fallback_count(cand_toks);
                    if bf_cand < bf0 {
                        extra += ((bf0 - bf_cand) as f32 * 2.0).min(6.0);
                    }
                }
                extra
            };
        let penalized_ranks: Vec<f32> = (0..eligible.len())
            .map(|i| {
                if i == 0 {
                    ranks[0]
                } else {
                    ranks[i]
                        - challenger_surcharge(&cands[eligible[i]], &surfaces[i], &cand_toks[i])
                }
            })
            .collect();
        let best = (0..eligible.len())
            .max_by(|&a, &b| penalized_ranks[a].total_cmp(&penalized_ranks[b]))?;
        if best != 0
            && cand_toks[best] != cand_toks[0]
            && penalized_ranks[best] >= ranks[0] + base_override
            && cand_toks[best].len() >= 2
        {
            *self
                .last_generated
                .lock()
                .unwrap_or_else(|e| e.into_inner()) =
                Some((reading.to_owned(), cand_toks[best].clone()));
        }
        if allow_recombine
            && let Some(cost_of_words) = cost_of_words
            && !sweet_engine::cancel::is_cancelled()
            && let Some(joint_words) = recombine_winning_spans(
                &cands[eligible[0]],
                &eligible,
                cands,
                &surfaces,
                &penalized_ranks,
                base_override,
            )
        {
            let joint_surface: String = joint_words.iter().map(|w| w.surface.as_str()).collect();
            if !surfaces.iter().any(|s| s == &joint_surface) {
                let joint_cost = cost_of_words(&joint_words);
                if joint_cost <= best_cost.saturating_add(cost_window.saturating_mul(2)) {
                    let norm_j = normalize(&joint_surface);
                    let mut joint_toks = Vec::with_capacity(norm_j.len() / 2 + 2);
                    self.zenz
                        .tokenizer
                        .encode_into(&norm_j, &mut joint_toks, &mut parts_buf);
                    let cached_abs = self.zenz.cached_cand_score(&prompt_ids, &joint_toks);
                    let joint_abs_score = if let Some(sc) = cached_abs {
                        Some(sc)
                    } else {
                        let jscores =
                            self.zenz
                                .score_tokens(prompt_ids, &[joint_toks.clone()], false, false);
                        (!sweet_engine::cancel::is_cancelled())
                            .then(|| jscores.first().copied())
                            .flatten()
                    };
                    if !sweet_engine::cancel::is_cancelled()
                        && let Some(joint_abs_score) = joint_abs_score
                    {
                        let joint_conv = sweet_engine::Conversion {
                            segments: vec![sweet_engine::Segment {
                                reading: reading.to_owned(),
                                surface: joint_surface.clone(),
                                words: joint_words.clone(),
                            }],
                            cost: joint_cost,
                        };
                        let joint_surcharge =
                            challenger_surcharge(&joint_conv, &joint_surface, &joint_toks);
                        let joint_abs_rank = joint_abs_score
                            - effective_mix * joint_cost as f32 / 500.0
                            - joint_surcharge;
                        let best_abs_rank = penalized_ranks[best] + offset;
                        let rank0_abs = ranks[0] + offset;
                        if joint_abs_rank > best_abs_rank + 0.05
                            && joint_abs_rank >= rank0_abs + base_override
                        {
                            return Some((eligible[best], Some((joint_words, joint_cost))));
                        }
                    }
                }
            }
        }
        if best != 0 && penalized_ranks[best] < ranks[0] + base_override {
            return Some((eligible[0], None));
        }
        Some((eligible[best], None))
    }

    // Xsmall needs strong dictionary priors on isolated words. Once the
    // reading supplies sentence context, relax those priors for alternatives
    // supported by the lattice. Keep the full margins for generated text
    // outside the candidate pool.
    fn lattice_weight(&self, reading_chars: usize) -> f32 {
        if (reading_chars >= 20 && self.zenz.is_xsmall())
            || (reading_chars >= SHORT_READING_CHARS && self.zenz.is_small())
        {
            0.5
        } else {
            1.0
        }
    }

    fn effective_mix(&self, reading_chars: usize, mid_sentence: bool) -> f32 {
        let mix = self.generation_mix(reading_chars, mid_sentence);
        if mid_sentence {
            mix
        } else {
            mix * self.lattice_weight(reading_chars)
        }
    }

    fn generation_mix(&self, reading_chars: usize, mid_sentence: bool) -> f32 {
        if mid_sentence {
            self.mix.min(0.20)
        } else if reading_chars <= 3 {
            self.mix.max(0.85)
        } else if reading_chars <= 5 {
            self.mix.max(0.55)
        } else {
            self.mix
        }
    }

    fn generated_edit_mix(&self, len: usize, mid: bool, best: &str, generated: &str) -> f32 {
        if mid {
            return self.mix * 0.5;
        }
        let mix = self.generation_mix(len, false);
        if self.lattice_weight(len) == 1.0 {
            return mix;
        }
        if self.zenz.is_small() {
            return mix * self.lattice_weight(len);
        }
        // Trust a local correction more than a rewrite that changes
        // several spans and the number of characters at the same time.
        if !separate_edits(best, generated) {
            mix * 0.75
        } else if best.chars().count() != generated.chars().count() {
            mix * 1.25
        } else {
            mix
        }
    }

    fn effective_override(&self, reading_chars: usize, mid_sentence: bool) -> f32 {
        if mid_sentence {
            0.0
        } else if reading_chars >= SHORT_READING_CHARS && self.zenz.is_small() {
            self.override_margin * 0.25
        } else {
            self.override_margin * self.lattice_weight(reading_chars)
        }
    }

    fn effective_spelled_margin(&self, reading_chars: usize) -> f32 {
        if reading_chars >= SHORT_READING_CHARS && self.zenz.is_small() {
            self.generate_spelled_margin * 0.35
        } else {
            self.generate_spelled_margin
        }
    }

    /// Counts raw UTF-8 byte-fallback tokens belonging to multi-character
    /// lexicalized dictionary words in `c` (`chars >= 2`, `cost < 11_500`).
    fn lexical_oov_byte_tokens(&self, c: &sweet_engine::Conversion) -> usize {
        let mut total = 0usize;
        let mut ids = Vec::new();
        let mut parts = Vec::new();
        for w in c.segments.iter().flat_map(|s| &s.words) {
            if w.cost < 11_500
                && w.surface.chars().nth(1).is_some()
                && w.surface.chars().any(|ch| matches!(ch, '一'..='鿿' | '々'))
            {
                ids.clear();
                self.zenz
                    .tokenizer
                    .encode_into(&w.surface, &mut ids, &mut parts);
                total += self.zenz.byte_fallback_count(&ids);
            }
        }
        total
    }
}

fn protected_spellings() -> &'static HashSet<(&'static str, &'static str)> {
    static SPELLINGS: OnceLock<HashSet<(&str, &str)>> = OnceLock::new();
    SPELLINGS.get_or_init(|| {
        VRCHAT_TERMS
            .lines()
            .chain(TECH_TERMS.lines())
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| {
                let mut fields = line.split('\t');
                Some((fields.next()?, fields.next()?))
            })
            .collect()
    })
}

/// Detects intentional homophone-repetition patterns (e.g. `きしゃのきしゃ…`)
/// while ignoring natural noun repetition in long sentences (> 24 chars) where
/// the same noun legitimately appears twice.
fn repeated_homophone_in<'a>(
    reading: &str,
    conv: &'a sweet_engine::Conversion,
) -> Option<(&'a str, usize)> {
    const MAX_PAIR_REPETITION_CHARS: usize = 24;
    const MAX_TRIPLE_REPETITION_CHARS: usize = 40;
    let (r, count) = conv.repeated_kanji_reading()?;
    let chars = reading.chars().count();
    if (count >= 3 && chars <= MAX_TRIPLE_REPETITION_CHARS) || chars <= MAX_PAIR_REPETITION_CHARS {
        Some((r, count))
    } else {
        None
    }
}

/// Whether the lattice top-1 conversion is clearly ahead of the runner-up
/// and free of high-cost, repeated-homophone, or synthesized-digit warning
/// signs, allowing neural reranking and generation to be skipped.
fn is_confident_lattice_candidates(
    reading: &str,
    left_context: &str,
    cands: &[sweet_engine::Conversion],
) -> bool {
    if sweet_engine::rerank_scores::enabled() || cands.len() < 2 || is_mid_sentence(left_context) {
        return false;
    }
    let first = &cands[0];
    let reading_chars = reading.chars().count();
    if reading_chars == 0 || repeated_homophone_in(reading, first).is_some() {
        return false;
    }
    let reading_has_digit = reading.bytes().any(|b| b.is_ascii_digit());
    if first.cost > (reading_chars as i32).saturating_mul(1_900) {
        return false;
    }
    for w in first.segments.iter().flat_map(|s| &s.words) {
        if w.cost >= 7_000 || (!reading_has_digit && w.surface.bytes().any(|b| b.is_ascii_digit()))
        {
            return false;
        }
    }
    let Some(second_cost) = cands[1..].iter().map(|c| c.cost).min() else {
        return false;
    };
    let delta = second_cost.saturating_sub(first.cost);
    let gate = if reading_chars >= SHORT_READING_CHARS {
        1_800
    } else if reading_chars <= 9 {
        900
    } else {
        1_400
    };
    delta >= gate
}

/// Conservative check for disjoint changes at aligned character positions.
fn separate_edits(a: &str, b: &str) -> bool {
    let mut changed = false;
    let mut gap = false;
    for (x, y) in a.chars().zip(b.chars()) {
        if x != y {
            if gap {
                return true;
            }
            changed = true;
        } else if changed {
            gap = true;
        }
    }
    false
}

/// Whether `other` equals `lattice` except for rewriting one Arabic number in kanji.
fn respells_arabic_number(lattice: &str, other: &str) -> bool {
    if !lattice.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    let common = lattice
        .chars()
        .zip(other.chars())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum::<usize>();
    let rest = &lattice[common..];
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0
        && !lattice[..common].ends_with(|c: char| c.is_ascii_digit())
        && !rest.starts_with('0')
        && let Ok(value) = rest[..digits].parse::<u64>()
        && value < 10_000_000_000_000_000
    {
        other[common..].strip_prefix(&sweet_engine::number::to_kanji(value))
            == Some(&rest[digits..])
    } else {
        false
    }
}

/// Whether `generated` turns a standalone reading into a leading unit symbol
/// (`%`, `％`, `℃`) without a preceding digit.
fn adds_bos_symbol_counter(reading: &str, left_context: &str, best: &str, generated: &str) -> bool {
    let starts_sym = |s: &str| s.starts_with(['%', '％', '℃']);
    starts_sym(generated)
        && !starts_sym(best)
        && !starts_sym(reading)
        && !active_line(left_context)
            .trim_end()
            .ends_with(|c: char| c.is_ascii_digit() || ('０'..='９').contains(&c))
}

/// A kana script change or a single Arabic number rewritten in kanji.
fn respells(lattice: &str, other: &str) -> bool {
    if respells_arabic_number(lattice, other) {
        return true;
    }
    let hiragana = |c: char| match c {
        'ァ'..='ヶ' => char::from_u32(u32::from(c) - 0x60).unwrap_or(c),
        c => c,
    };
    lattice != other
        && lattice
            .chars()
            .map(hiragana)
            .eq(other.chars().map(hiragana))
}

/// Extra override margin when `other` replaces lexicalized kanji words in
/// `lattice` with pure kana at a noticeably higher lattice cost.
fn kanji_to_kana_margin(
    lattice: &sweet_engine::Conversion,
    other: &sweet_engine::Conversion,
) -> f32 {
    if other.cost <= lattice.cost.saturating_add(400) {
        return 0.0;
    }
    let is_kanji = |ch: char| matches!(ch, '一'..='鿿' | '々');
    let is_hiragana = |ch: char| matches!(ch, 'ぁ'..='ゖ' | 'ー');
    let is_katakana = |ch: char| matches!(ch, 'ァ'..='ヺ' | 'ー');
    let mut other_spans = Vec::new();
    let mut off = 0usize;
    for w in other.segments.iter().flat_map(|s| &s.words) {
        let end = off + w.reading.len();
        other_spans.push((off, end, w));
        off = end;
    }
    let mut extra = 0.0f32;
    let mut pos = 0usize;
    for w in lattice.segments.iter().flat_map(|s| &s.words) {
        let end = pos + w.reading.len();
        if w.cost < 11_500 && w.surface.chars().any(is_kanji) {
            let mut cur = pos;
            let mut ok = false;
            let mut all_hira = true;
            let mut all_kata = true;
            for &(os, oe, ow) in &other_spans {
                if oe <= pos {
                    continue;
                }
                if os >= end {
                    break;
                }
                if os != cur {
                    ok = false;
                    break;
                }
                if !ow.surface.chars().all(is_hiragana) {
                    all_hira = false;
                }
                if !ow.surface.chars().all(is_katakana) {
                    all_kata = false;
                }
                cur = oe;
                ok = cur == end;
            }
            if ok {
                if w.surface.chars().nth(1).is_some()
                    && w.surface.chars().all(|ch| {
                        is_kanji(ch) || ch.is_ascii_digit() || ('０'..='９').contains(&ch)
                    })
                    && all_kata
                {
                    extra += 2.5;
                } else if w.surface.chars().any(|ch| matches!(ch, 'ぁ'..='ゖ')) && all_hira {
                    extra += 1.2;
                }
            }
        }
        pos = end;
    }
    extra.min(4.0)
}

/// Whether `restored` reunifies a single `>= 4`-char lexicalized dictionary
/// word (`cost < 9000`, containing kanji/alphanumeric or katakana) that
/// `generated` fragmented into two or more non-all-kanji pieces over the same
/// reading span (e.g. `新党さきがけ -> 浸透+先駆け`, `ちゃんこ番 -> ちゃん+小判`,
/// `ショウルーム -> 省+ルーム`). All-kanji compounds (e.g. `乾+舷`, `元+朝`) are
/// excluded because rare kanji compounds legitimately decompose into single-kanji
/// pieces.
fn unsplits_lexical_word(
    restored: &sweet_engine::Conversion,
    generated: &sweet_engine::Conversion,
) -> bool {
    let is_kanji = |ch: char| matches!(ch, '一'..='鿿' | '々');
    let mut gen_spans = Vec::new();
    let mut off = 0usize;
    for w in generated.segments.iter().flat_map(|s| &s.words) {
        let end = off + w.reading.len();
        gen_spans.push((off, end, w));
        off = end;
    }
    let mut pos = 0usize;
    for w in restored.segments.iter().flat_map(|s| &s.words) {
        let end = pos + w.reading.len();
        if w.cost < 9_000 && w.surface.chars().count() >= 4 {
            let is_lexical = !w.surface.chars().all(|ch| matches!(ch, 'ぁ'..='ゖ' | 'ー'));
            if is_lexical {
                let mut cur = pos;
                let mut pieces = 0usize;
                let mut all_kanji = true;
                let mut all_hira = true;
                let mut aligned = false;
                for &(gs, ge, gw) in &gen_spans {
                    if ge <= pos {
                        continue;
                    }
                    if gs >= end {
                        break;
                    }
                    if gs != cur {
                        aligned = false;
                        break;
                    }
                    if !gw.surface.chars().all(is_kanji) {
                        all_kanji = false;
                    }
                    if !gw
                        .surface
                        .chars()
                        .all(|ch| matches!(ch, 'ぁ'..='ゖ' | 'ー'))
                    {
                        all_hira = false;
                    }
                    pieces += 1;
                    cur = ge;
                    aligned = cur == end;
                }
                if aligned && pieces >= 2 && !all_hira && (!all_kanji || w.cost <= 4_800) {
                    return true;
                }
            }
        }
        pos = end;
    }
    false
}

/// Readings shorter than this, in characters, rarely hold more than one
/// ambiguous span.
const SHORT_READING_CHARS: usize = 16;
const VERY_LONG_READING_CHARS: usize = 24;

/// Whether `generated` writes kanji where it departs from `best`.
fn changes_kanji(best: &str, generated: &str) -> bool {
    let prefix_bytes: usize = best
        .chars()
        .zip(generated.chars())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x.len_utf8())
        .sum();
    let best_rest = &best[prefix_bytes..];
    let gen_rest = &generated[prefix_bytes..];
    let suffix_bytes: usize = best_rest
        .chars()
        .rev()
        .zip(gen_rest.chars().rev())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x.len_utf8())
        .sum();
    gen_rest[..gen_rest.len() - suffix_bytes]
        .chars()
        .any(|c| matches!(c, '一'..='鿿' | '々'))
}

/// Whether every ASCII alphanumeric character in `reading` appears in
/// `generated` in the exact same order (and none are dropped or altered).
fn preserves_ascii_alnum(reading: &str, generated: &str) -> bool {
    reading
        .bytes()
        .filter(|b| b.is_ascii_alphanumeric())
        .eq(generated.bytes().filter(|b| b.is_ascii_alphanumeric()))
}

fn canonical_delimiter(c: char) -> Option<char> {
    match c {
        ' ' | '\u{3000}' => Some('\u{3000}'),
        '(' | '（' => Some('（'),
        ')' | '）' => Some('）'),
        '「' | '」' | '『' | '』' | '【' | '】' => Some(c),
        _ => None,
    }
}

/// Whether `generated` invents a long ASCII letter sequence (`>= 5` letters)
/// that appears neither in `reading` nor in `best` and is not a known English
/// word (e.g. hallucinated `SMARTICAL` from `すまーとあいしー`).
fn invents_unknown_ascii(reading: &str, best: &str, generated: &str) -> bool {
    let contains_ascii_ci = |haystack: &str, needle: &str| {
        haystack
            .as_bytes()
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
    };
    let bytes = generated.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            if i - start >= 5 {
                let word = &generated[start..i];
                if !contains_ascii_ci(reading, word)
                    && !contains_ascii_ci(best, word)
                    && !sweet_engine::english::is_known_word(word)
                {
                    return true;
                }
            }
        } else {
            i += 1;
        }
    }
    false
}

/// Whether structural delimiters (spaces and brackets/quotes) typed literally
/// in `reading` are preserved in order in `generated`, and `generated` does not
/// invent Japanese quote/bracket delimiters absent from `reading`.
fn preserves_delimiters(reading: &str, generated: &str) -> bool {
    let mut gen_delims = generated.chars().filter_map(canonical_delimiter);
    for d in reading.chars().filter_map(canonical_delimiter) {
        if !gen_delims.any(|gd| gd == d) {
            return false;
        }
    }
    let mut read_quotes = reading
        .chars()
        .filter(|c| matches!(c, '「' | '」' | '『' | '』' | '【' | '】'));
    for q in generated
        .chars()
        .filter(|c| matches!(c, '「' | '」' | '『' | '』' | '【' | '】'))
    {
        if !read_quotes.any(|rq| rq == q) {
            return false;
        }
    }
    true
}

/// Extends a carried greedy token sequence from an earlier prefix by splicing
/// any matching suffix tokens from the current lattice draft.
fn extend_draft_from_prev(prev: &[u32], draft: &[u32]) -> Vec<u32> {
    if prev.len() >= 2 {
        let min_p = prev.len().saturating_sub(5).max(1);
        for p in (min_p..prev.len()).rev() {
            let min_q = p.saturating_sub(3).max(1);
            for q in min_q..draft.len() {
                if draft[q - 1] == prev[p - 1] && draft[q] == prev[p] && q + 1 < draft.len() {
                    let mut out = Vec::with_capacity(p + 1 + (draft.len() - q - 1));
                    out.extend_from_slice(&prev[..=p]);
                    out.extend_from_slice(&draft[q + 1..]);
                    return out;
                }
            }
        }
    }
    let min_p = prev.len().saturating_sub(4);
    for p in (min_p..prev.len()).rev() {
        let min_q = p.saturating_sub(3);
        for q in min_q..draft.len() {
            if draft[q] == prev[p] && q + 1 < draft.len() {
                let mut out = Vec::with_capacity(p + 1 + (draft.len() - q - 1));
                out.extend_from_slice(&prev[..=p]);
                out.extend_from_slice(&draft[q + 1..]);
                return out;
            }
        }
    }
    prev.to_vec()
}

fn is_protected_word(w: &sweet_engine::Word) -> bool {
    protected_spellings().contains(&(w.reading.as_str(), w.surface.as_str()))
        || sweet_engine::english::is_spelling(&w.reading, &w.surface)
}

/// Whether `left_context` continues the same sentence on the current line
/// (contains at least one word character after the last line break and does
/// not end with sentence-ending punctuation).
fn is_mid_sentence(left_context: &str) -> bool {
    let trimmed = active_line(left_context).trim_end();
    !trimmed.is_empty()
        && !trimmed.ends_with(['。', '．', '！', '？', '.', '!', '?'])
        && trimmed.chars().any(|c| {
            c.is_alphanumeric() || matches!(c, 'ぁ'..='ゖ' | 'ァ'..='ヺ' | '一'..='鿿' | '々')
        })
}

impl sweet_engine::Reranker for ZenzReranker {
    fn candidates(&self) -> usize {
        self.n
    }

    fn release_memory(&self) {
        *self
            .last_generated
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.zenz.release_memory();
    }

    fn candidates_for(&self, reading: &str, left_context: &str) -> usize {
        // Longer readings can have several independent ambiguous spans.
        const LONG_READING_CHARS: usize = 16;
        if reading.chars().nth(VERY_LONG_READING_CHARS - 1).is_some() {
            return self.n_very_long;
        }
        if is_mid_sentence(left_context) {
            return self.n;
        }
        if reading.chars().nth(LONG_READING_CHARS - 1).is_some() {
            self.n_without_context
        } else {
            self.n
        }
    }

    fn repeated_homophones(&self) -> bool {
        true
    }

    fn choose(
        &self,
        reading: &str,
        left_context: &str,
        cands: &[sweet_engine::Conversion],
    ) -> Option<usize> {
        self.choose_inner(reading, left_context, cands, true)
    }

    fn choose_without_generate(
        &self,
        reading: &str,
        left_context: &str,
        cands: &[sweet_engine::Conversion],
    ) -> Option<usize> {
        self.choose_inner(reading, left_context, cands, false)
    }

    #[allow(clippy::type_complexity)]
    fn choose_recombined(
        &self,
        reading: &str,
        left_context: &str,
        cands: &[sweet_engine::Conversion],
        allow_generate: bool,
        cost_of_words: &dyn Fn(&[sweet_engine::Word]) -> i32,
    ) -> Option<(usize, Option<(Vec<sweet_engine::Word>, i32)>)> {
        self.choose_with_recombine(
            reading,
            left_context,
            cands,
            allow_generate,
            Some(cost_of_words),
        )
    }

    fn may_generate(&self, reading: &str) -> bool {
        (self.generate_min_chars..=self.generate_max_chars).contains(&reading.chars().count())
    }

    fn generate(
        &self,
        reading: &str,
        left_context: &str,
        best: &sweet_engine::Conversion,
    ) -> Option<String> {
        self.generate_spelled(reading, left_context, best, &|_| None)
    }

    fn generate_spelled(
        &self,
        reading: &str,
        left_context: &str,
        best: &sweet_engine::Conversion,
        spelled_cost: &dyn Fn(&str) -> Option<i32>,
    ) -> Option<String> {
        self.generate_constrained(reading, left_context, best, spelled_cost, &|| None)
    }

    fn generate_constrained<'a>(
        &self,
        reading: &str,
        left_context: &str,
        best: &sweet_engine::Conversion,
        spelled_cost: &dyn Fn(&str) -> Option<i32>,
        spell_automaton: &dyn Fn() -> Option<&'a sweet_engine::SpellAutomaton>,
    ) -> Option<String> {
        let reading_chars = reading.chars().count();
        // Long readings combine several ambiguous spans, so the model's own
        // conversion often beats every lattice candidate. On short readings
        // it mostly replaces correct dictionary words.
        let has_ascii_or_digit = reading
            .bytes()
            .any(|b| b.is_ascii_alphabetic() || b.is_ascii_digit());
        if !(self.generate_min_chars..=self.generate_max_chars).contains(&reading_chars)
            || repeated_homophone_in(reading, best).is_some()
            || best
                .segments
                .iter()
                .flat_map(|s| &s.words)
                .any(is_protected_word)
        {
            return None;
        }
        let best_surface = best.surface();
        let prompt = self.zenz.prompt_for(reading, left_context);
        let max_tokens = (reading_chars * 2).clamp(16, 80.max(reading_chars + 16));
        let prompt_ids = self.zenz.encode_prompt(&prompt);
        if prompt_ids.is_empty() {
            return None;
        }
        let generate_margin = if reading_chars >= VERY_LONG_READING_CHARS {
            self.generate_margin_long
        } else {
            self.generate_margin
        };
        let spelled_margin = self.effective_spelled_margin(reading_chars);
        let oov_bf_best = self.lexical_oov_byte_tokens(best);
        let min_margin = generate_margin.min(spelled_margin);
        let draft_ids = self.zenz.tokenizer.encode(&normalize(&best_surface));
        let max_chars = reading_chars + 2;
        let try_constrained = |raw_ids: &[u32], known_ds: Option<f32>| -> Option<String> {
            let automaton = spell_automaton()?;
            let best_score = match known_ds {
                Some(ds) => ds,
                None => {
                    let scores = self.zenz.score_tokens(
                        prompt_ids.clone(),
                        std::slice::from_ref(&draft_ids),
                        false,
                        false,
                    );
                    if sweet_engine::cancel::is_cancelled() {
                        return None;
                    }
                    *scores.first()?
                }
            };
            let score_floor = best_score + min_margin - 0.01;
            let (c_surface, c_score) = self.zenz.decode_constrained_from_divergence(
                &prompt_ids,
                raw_ids,
                &draft_ids,
                automaton,
                score_floor,
                max_tokens,
                reading_chars,
            )?;
            if sweet_engine::cancel::is_cancelled() {
                return None;
            }
            if c_surface.is_empty()
                || c_surface == best_surface
                || (has_ascii_or_digit && !preserves_ascii_alnum(reading, &c_surface))
                || !preserves_delimiters(reading, &c_surface)
                || invents_unknown_ascii(reading, &best_surface, &c_surface)
                || adds_bos_symbol_counter(reading, left_context, &best_surface, &c_surface)
                || c_surface
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{EE00}'..='\u{EE02}'))
            {
                return None;
            }
            let c_chars = c_surface.chars().count();
            if c_chars < (reading_chars / 3).max(2) || c_chars > reading_chars + 2 {
                return None;
            }
            let mut r_iter = reading.chars();
            for ch in c_surface.chars() {
                if ('ぁ'..='ゖ').contains(&ch) && !r_iter.any(|rc| rc == ch) {
                    return None;
                }
            }
            let c_ids = self.zenz.tokenizer.encode(&normalize(&c_surface));
            let oov_guard = if oov_bf_best > 0 {
                let bf_c = self.zenz.byte_fallback_count(&c_ids);
                if bf_c < oov_bf_best {
                    ((oov_bf_best - bf_c) as f32 * 2.0).min(6.0)
                } else {
                    0.0
                }
            } else {
                0.0
            };
            if c_score <= best_score + min_margin + oov_guard {
                return None;
            }
            let cost = spelled_cost(&c_surface)?;
            let mix = self.generated_edit_mix(
                reading_chars,
                is_mid_sentence(left_context),
                &best_surface,
                &c_surface,
            );
            let margin = (mix * (cost - best.cost) as f32 / 500.0).max(spelled_margin) + oov_guard;
            (c_score > best_score + margin).then_some(c_surface)
        };
        let (cached_greedy, cached_draft_score, alt_drafts) =
            self.zenz
                .cached_greedy_and_draft(&prompt_ids, &draft_ids, max_tokens);
        let options = DraftDecode {
            max_tokens,
            draft_ids: &draft_ids,
            alt_drafts: &alt_drafts,
            known_draft_score: cached_draft_score,
            min_margin: Some(min_margin),
            max_chars: Some(max_chars),
            ..DraftDecode::default()
        };
        let (raw_ids, raw_score, draft_score, decoded) = match cached_greedy {
            Some(CachedGreedy::Complete { tokens, score }) => {
                if tokens == draft_ids {
                    return None;
                }
                if let Some(ds) = cached_draft_score
                    && score <= ds + min_margin - 0.02
                {
                    return None;
                }
                let decoded = self.zenz.tokenizer.decode(&tokens);
                (tokens, Some(score), cached_draft_score, decoded)
            }
            Some(CachedGreedy::Exited {
                prefix,
                prefix_score,
            }) => {
                // Exact mathematical upper bound: every remaining token (and EOS)
                // adds log-probability <= 0, so `final_score <= prefix_score`.
                if let Some(ds) = cached_draft_score
                    && prefix_score <= ds + min_margin - 0.02
                {
                    return None;
                }
                if prefix.len() >= max_tokens || is_repeating_tail(&prefix) {
                    return try_constrained(&prefix, cached_draft_score);
                }
                let mut p_chars = 0usize;
                for (k, &tok) in prefix.iter().enumerate() {
                    if self
                        .zenz
                        .invalid_token
                        .get(tok as usize)
                        .copied()
                        .unwrap_or(false)
                    {
                        return try_constrained(&prefix, cached_draft_score);
                    }
                    if self.zenz.tag_seqs.iter().any(|seq| {
                        seq.split_last()
                            .is_some_and(|(&last, pre)| last == tok && prefix[..k].ends_with(pre))
                    }) {
                        return try_constrained(&prefix, cached_draft_score);
                    }
                    p_chars += self
                        .zenz
                        .token_char_len
                        .get(tok as usize)
                        .copied()
                        .unwrap_or(1) as usize;
                }
                if p_chars > max_chars
                    && self.zenz.tokenizer.decode(&prefix).trim().chars().count() > max_chars
                {
                    return try_constrained(&prefix, cached_draft_score);
                }
                let d = self.zenz.decode_with_draft(
                    &prompt_ids,
                    DraftDecode {
                        initial_prefix: Some((&prefix, prefix_score)),
                        ..options
                    },
                );
                let ds = d.draft_score.or(cached_draft_score);
                match d.pruned {
                    Some(PruneReason::ScoreFloor) => return None,
                    Some(PruneReason::MaxChars | PruneReason::InvalidToken) => {
                        return try_constrained(&d.tokens, ds);
                    }
                    None => {}
                }
                (d.tokens, d.score, ds, d.text)
            }
            None => {
                let d = self.zenz.decode_with_draft(&prompt_ids, options);
                let ds = d.draft_score.or(cached_draft_score);
                match d.pruned {
                    Some(PruneReason::ScoreFloor) => return None,
                    Some(PruneReason::MaxChars | PruneReason::InvalidToken) => {
                        return try_constrained(&d.tokens, ds);
                    }
                    None => {}
                }
                (d.tokens, d.score, ds, d.text)
            }
        };
        if let Some(score) = draft_score {
            sweet_engine::rerank_scores::record(|| [(best_surface.clone(), score)]);
        }

        let generated = unify_digit_width(decoded.trim());
        if sweet_engine::cancel::is_cancelled() {
            return None;
        }
        if generated == best_surface {
            return None;
        }
        if generated.is_empty()
            || (has_ascii_or_digit && !preserves_ascii_alnum(reading, &generated))
            || !preserves_delimiters(reading, &generated)
            || invents_unknown_ascii(reading, &best_surface, &generated)
            || adds_bos_symbol_counter(reading, left_context, &best_surface, &generated)
            || generated
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{EE00}'..='\u{EE02}'))
        {
            return try_constrained(&raw_ids, draft_score);
        }
        let gen_chars = generated.chars().count();
        if gen_chars < (reading_chars / 3).max(2) || gen_chars > reading_chars + 2 {
            return try_constrained(&raw_ids, draft_score);
        }
        // Guard against hallucination: every hiragana character in the
        // generated text must appear in `reading` in order.
        let mut r_iter = reading.chars();
        for ch in generated.chars() {
            if ('ぁ'..='ゖ').contains(&ch) && !r_iter.any(|rc| rc == ch) {
                return try_constrained(&raw_ids, draft_score);
            }
        }
        let generated_ids = self.zenz.tokenizer.encode(&normalize(&generated));
        let oov_guard = if oov_bf_best > 0 {
            let bf_gen = self.zenz.byte_fallback_count(&generated_ids);
            if bf_gen < oov_bf_best {
                ((oov_bf_best - bf_gen) as f32 * 2.0).min(6.0)
            } else {
                0.0
            }
        } else {
            0.0
        };
        let mut offset = 0.0;
        let (best_score, generated_score) = if generated_ids == raw_ids
            && let Some(gen_score) = raw_score
        {
            let best_score = if let Some(ds) = draft_score {
                ds
            } else {
                let scores = self.zenz.score_tokens(
                    prompt_ids.clone(),
                    std::slice::from_ref(&draft_ids),
                    false,
                    false,
                );
                if sweet_engine::cancel::is_cancelled() {
                    return None;
                }
                let [best_score] = scores.as_slice() else {
                    return None;
                };
                *best_score
            };
            (best_score, gen_score)
        } else if let Some(ds) = draft_score {
            let scores = self
                .zenz
                .score_tokens(prompt_ids.clone(), &[generated_ids], false, false);
            if sweet_engine::cancel::is_cancelled() {
                return None;
            }
            let [generated_score] = scores.as_slice() else {
                return None;
            };
            (ds, *generated_score)
        } else {
            let (scores, shared_lp) = self.zenz.score_tokens_with_offset(
                prompt_ids.clone(),
                &[draft_ids.clone(), generated_ids],
                true,
                false,
                sweet_engine::rerank_scores::enabled(),
            );
            offset = shared_lp;
            if sweet_engine::cancel::is_cancelled() {
                return None;
            }
            let [best_score, generated_score] = scores.as_slice() else {
                return None;
            };
            (*best_score, *generated_score)
        };
        sweet_engine::rerank_scores::record(|| {
            [
                (best_surface.clone(), best_score + offset),
                (generated.to_string(), generated_score + offset),
            ]
        });
        let (best_score, generated_score) = (&best_score, &generated_score);
        // Skip the lattice search if neither margin could accept this score.
        if *generated_score <= *best_score + min_margin + oov_guard {
            return None;
        }
        // When dictionary words spell the generated text, weigh it like a
        // lattice candidate against the best one. Otherwise accept it only
        // when the model strongly prefers it.
        let margin = match spelled_cost(&generated) {
            Some(cost) => {
                let mix = self.generated_edit_mix(
                    reading_chars,
                    is_mid_sentence(left_context),
                    &best_surface,
                    &generated,
                );
                let after_comma = active_line(left_context).trim_end().ends_with(['、', '，']);
                let comma_cliff = if (after_comma || left_context.is_empty())
                    && cost.saturating_sub(best.cost) > 3200
                    && changes_kanji(&best_surface, &generated)
                    && best_surface.chars().count() == generated.chars().count()
                    && !separate_edits(&best_surface, &generated)
                {
                    1.2
                } else {
                    0.0
                };
                (mix * (cost - best.cost) as f32 / 500.0).max(spelled_margin)
                    + oov_guard
                    + comma_cliff
            }
            // A short reading has few ambiguous spans, and the dictionary
            // knows the readings of the kanji a correct conversion uses. Kanji
            // that no dictionary words spell, where the generation departs from
            // the best candidate, were read wrongly (忍娘 for おしむすめ).
            None if reading_chars < SHORT_READING_CHARS
                && changes_kanji(&best_surface, &generated) =>
            {
                return try_constrained(&raw_ids, Some(*best_score));
            }
            None => {
                let margin = generate_margin + oov_guard;
                if *generated_score > *best_score + margin {
                    return Some(generated.into_owned());
                }
                return try_constrained(&raw_ids, Some(*best_score));
            }
        };
        if *generated_score > *best_score + margin {
            Some(generated.into_owned())
        } else {
            None
        }
    }

    fn prefer_bridged(
        &self,
        reading: &str,
        left_context: &str,
        generated: &sweet_engine::Conversion,
        restored: &sweet_engine::Conversion,
    ) -> bool {
        let gen_surface = generated.surface();
        let restored_surface = restored.surface();
        if gen_surface == restored_surface {
            return false;
        }
        let prompt = self.zenz.prompt_for(reading, left_context);
        let prompt_ids = self.zenz.encode_prompt(&prompt);
        if prompt_ids.is_empty() {
            return false;
        }
        let mut parts = Vec::new();
        let norm_restored = normalize(&restored_surface);
        let mut restored_ids = Vec::with_capacity(norm_restored.len() / 2 + 2);
        self.zenz
            .tokenizer
            .encode_into(&norm_restored, &mut restored_ids, &mut parts);
        let norm_gen = normalize(&gen_surface);
        let mut gen_ids = Vec::with_capacity(norm_gen.len() / 2 + 2);
        self.zenz
            .tokenizer
            .encode_into(&norm_gen, &mut gen_ids, &mut parts);
        let cached_restored = self.zenz.cached_cand_score(&prompt_ids, &restored_ids);
        let cached_gen = self.zenz.cached_cand_score(&prompt_ids, &gen_ids);
        let (restored_score, gen_score) = match (cached_restored, cached_gen) {
            (Some(rs), Some(gs)) => (rs, gs),
            (None, Some(gs)) => {
                let s = self
                    .zenz
                    .score_tokens(prompt_ids, &[restored_ids], false, false);
                if sweet_engine::cancel::is_cancelled() {
                    return false;
                }
                let [rs] = s.as_slice() else { return false };
                (*rs, gs)
            }
            (Some(rs), None) => {
                let s = self
                    .zenz
                    .score_tokens(prompt_ids, &[gen_ids.clone()], false, false);
                if sweet_engine::cancel::is_cancelled() {
                    return false;
                }
                let [gs] = s.as_slice() else { return false };
                (rs, *gs)
            }
            (None, None) => {
                let (scores, _) = self.zenz.score_tokens_with_offset(
                    prompt_ids,
                    &[restored_ids, gen_ids.clone()],
                    true,
                    false,
                    false,
                );
                if sweet_engine::cancel::is_cancelled() {
                    return false;
                }
                let [rs, gs] = scores.as_slice() else {
                    return false;
                };
                (*rs, *gs)
            }
        };
        let reading_chars = reading.chars().count();
        let mid_sentence = is_mid_sentence(left_context);
        let unsplits = unsplits_lexical_word(restored, generated);
        let mix = if unsplits {
            self.mix
        } else if self.zenz.is_xsmall() {
            self.mix * self.lattice_weight(reading_chars)
        } else {
            self.effective_mix(reading_chars, mid_sentence)
        };
        let mut req = self.effective_override(reading_chars, mid_sentence)
            + kanji_to_kana_margin(restored, generated)
            + if unsplits { 1.5 } else { 0.0 };
        if respells(&restored_surface, &gen_surface) {
            req += self.script_margin;
        }
        let bf0 = self.lexical_oov_byte_tokens(restored);
        if bf0 > 0 {
            let bf_gen = self.zenz.byte_fallback_count(&gen_ids);
            if bf_gen < bf0 {
                req += ((bf0 - bf_gen) as f32 * 2.0).min(6.0);
            }
        }
        gen_score - mix * (generated.cost - restored.cost) as f32 / 500.0 < restored_score + req
    }

    fn join_prefixes(&self, left_context: &str) -> bool {
        self.zenz.is_xsmall() && !active_line(left_context).trim().is_empty()
    }

    fn fast_candidates_for(&self, reading: &str, left_context: &str) -> Option<usize> {
        // One independent prefix per join is cheap enough to cover up to
        // twenty drafts. The converter still caps this at candidates_for().
        if !self.zenz.is_xsmall() || self.n_very_long <= 4 {
            return None;
        }
        let len = reading.chars().count();
        if !(self.generate_min_chars..=self.generate_max_chars).contains(&len) {
            return None;
        }
        if self.join_prefixes(left_context) {
            (len >= SHORT_READING_CHARS).then_some(20)
        } else {
            (len >= VERY_LONG_READING_CHARS).then_some(4)
        }
    }

    fn fast_decide(
        &self,
        reading: &str,
        left_context: &str,
        cands: &[sweet_engine::Conversion],
        spelled_cost: &dyn Fn(&str) -> Option<i32>,
    ) -> Option<sweet_engine::FastDecision> {
        self.fast_decide_constrained(reading, left_context, cands, spelled_cost, &|| None)
    }

    fn fast_decide_constrained<'a>(
        &self,
        reading: &str,
        left_context: &str,
        cands: &[sweet_engine::Conversion],
        spelled_cost: &dyn Fn(&str) -> Option<i32>,
        spell_automaton: &dyn Fn() -> Option<&'a sweet_engine::SpellAutomaton>,
    ) -> Option<sweet_engine::FastDecision> {
        use sweet_engine::FastDecision;

        let first = cands.first()?;
        let reading_chars = reading.chars().count();
        let has_ascii_or_digit = reading
            .bytes()
            .any(|b| b.is_ascii_alphabetic() || b.is_ascii_digit());
        if cands.len() < 2
            || !(self.generate_min_chars..=self.generate_max_chars).contains(&reading_chars)
            || repeated_homophone_in(reading, first).is_some()
            || first
                .segments
                .iter()
                .flat_map(|s| &s.words)
                .any(is_protected_word)
        {
            return None;
        }
        if self.is_confident_lattice(reading, left_context, cands) {
            return Some(FastDecision::Pick(0));
        }
        let best_surface = first.surface();
        let prompt = self.zenz.prompt_for(reading, left_context);
        let prompt_ids = self.zenz.encode_prompt(&prompt);
        if prompt_ids.is_empty() {
            return None;
        }
        let max_tokens = (reading_chars * 2).clamp(16, 80.max(reading_chars + 16));
        let mid_sentence = is_mid_sentence(left_context);
        let effective_mix = self.effective_mix(reading_chars, mid_sentence);
        let effective_override = self.effective_override(reading_chars, mid_sentence);
        let spelled_margin = self.effective_spelled_margin(reading_chars);
        let generate_margin = if reading_chars >= VERY_LONG_READING_CHARS {
            self.generate_margin_long
        } else {
            self.generate_margin
        };
        let cost_window = if mid_sentence { 3200 } else { 2000 };
        let req_gen = generate_margin.min(spelled_margin);
        let mut parts_buf = Vec::new();
        let norm_best = normalize(&best_surface);
        let mut draft_ids = Vec::with_capacity(norm_best.len() / 2 + 2);
        self.zenz
            .tokenizer
            .encode_into(&norm_best, &mut draft_ids, &mut parts_buf);

        let eos_tok = self.zenz.tokenizer.eos;
        let mut eligible_indices: Vec<usize> = Vec::new();
        let mut alt_drafts: Vec<Vec<u32>> = Vec::new();
        let mut alt_branches: Vec<(usize, u32, f32)> = Vec::new();
        let mut req_alt = f32::INFINITY;
        // Preserve lattice order even if costs are not sorted. Candidates
        // beyond the last eligible branch are only used after a mismatch.
        let cutoff = first.cost.saturating_add(cost_window);
        let eager_end = cands.iter().rposition(|c| c.cost <= cutoff).unwrap_or(0) + 1;
        let deferred_drafts = cands
            .get(eager_end..cands.len().min(25))
            .unwrap_or_default();
        for (idx, c) in cands[..eager_end].iter().enumerate().skip(1) {
            let is_elig = c.cost <= cutoff;
            if !is_elig && alt_drafts.len() >= 24 {
                continue;
            }
            let s = c.surface();
            let norm = normalize(&s);
            let mut v = Vec::with_capacity(norm.len() / 2 + 2);
            self.zenz
                .tokenizer
                .encode_into(&norm, &mut v, &mut parts_buf);
            if is_elig {
                let req_lb = effective_override
                    + effective_mix * (c.cost - first.cost).max(0) as f32 / 500.0;
                req_alt = req_alt.min(req_lb);
                let lcp = draft_ids.iter().zip(&v).take_while(|(a, b)| a == b).count();
                let btok = v.get(lcp).copied().unwrap_or(eos_tok);
                eligible_indices.push(idx);
                alt_branches.push((lcp, btok, req_lb));
            }
            if alt_drafts.len() < 24 {
                alt_drafts.push(v);
            }
        }
        let mut has_carried_draft = false;
        if let Some((prev_reading, prev_ids)) = self
            .last_generated
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|(r, ids)| {
                !ids.is_empty()
                    && reading.starts_with(r.as_str())
                    && ids.as_slice() != draft_ids.as_slice()
            })
        {
            let _ = prev_reading;
            let extended = extend_draft_from_prev(prev_ids, &draft_ids);
            alt_drafts.insert(0, extended);
            has_carried_draft = true;
        }
        let prune_margin = if req_alt.is_infinite() {
            req_gen
        } else {
            req_alt.min(req_gen)
        };
        let Decoded {
            tokens: raw_ids,
            score: raw_score,
            draft_score,
            pruned,
            alt_survives,
            text: decoded,
        } = self.zenz.decode_with_draft(
            &prompt_ids,
            DraftDecode {
                max_tokens,
                draft_ids: &draft_ids,
                alt_drafts: &alt_drafts,
                deferred_drafts,
                min_margin: Some(prune_margin),
                max_chars: Some(reading_chars + 2),
                alt_branches: (!alt_branches.is_empty()).then_some(alt_branches.as_slice()),
                gen_floor_margin: Some(req_gen),
                prefer_alt0: has_carried_draft,
                ..DraftDecode::default()
            },
        );
        if sweet_engine::cancel::is_cancelled() {
            return None;
        }
        if pruned.is_none() && raw_ids.len() >= 2 && raw_ids != draft_ids {
            *self
                .last_generated
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some((reading.to_owned(), raw_ids.clone()));
        }
        if let Some(score) = draft_score {
            sweet_engine::rerank_scores::record(|| [(best_surface.clone(), score)]);
        }
        if let Some(surv) = &alt_survives {
            req_alt = alt_branches
                .iter()
                .zip(surv.iter())
                .filter(|&(_, &(ok, _, _))| ok)
                .map(|(&(_, _, req_lb), _)| req_lb)
                .reduce(f32::min)
                .unwrap_or(f32::INFINITY);
        }
        let rank_branches =
            (self.zenz.is_xsmall() || self.zenz.is_small()) && reading_chars >= SHORT_READING_CHARS;
        // Only change the winner policy for xsmall with left context. The
        // larger model uses token odds solely to order the alternatives.
        let local = rank_branches && self.join_prefixes(left_context);
        // The first divergent token shares its entire history with the
        // draft. Its log odds rank alternatives cheaply, but do not give
        // the likelihood of the rest of the sentence.
        let finish = |decision| {
            let Some(branches) = alt_survives.as_ref().filter(|_| rank_branches) else {
                return Some(decision);
            };
            if !matches!(decision, FastDecision::Pick(_) | FastDecision::Generated(_)) {
                return Some(decision);
            }
            let mut scores = vec![f32::NEG_INFINITY; cands.len()];
            for (&idx, &(_, gain, _)) in eligible_indices.iter().zip(branches) {
                let penalty = cands[idx].cost.saturating_sub(first.cost) as f32 / 500.0;
                scores[idx] = gain.clamp(-6.0, 6.0) - penalty;
            }
            let mut order: Vec<_> = (1..cands.len()).collect();
            order.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]));
            Some(match decision {
                FastDecision::Pick(index) => FastDecision::RankedPick { index, order },
                FastDecision::Generated(surface) => {
                    FastDecision::RankedGenerated { surface, order }
                }
                other => other,
            })
        };
        let make_fallback = |exclude_cand: Option<usize>| -> FastDecision {
            if let Some(surv) = &alt_survives {
                let mut subset = Vec::with_capacity(1 + surv.len());
                subset.push(0);
                for (&cand_i, &(ok, gain, _)) in eligible_indices.iter().zip(surv.iter()) {
                    if ok
                        && Some(cand_i) != exclude_cand
                        && (!local
                            || (reading_chars >= VERY_LONG_READING_CHARS
                                && mid_sentence
                                && gain > 0.0)
                            || gain
                                > (cands[cand_i].cost.saturating_sub(first.cost)) as f32 / 500.0)
                    {
                        subset.push(cand_i);
                    }
                }
                if reading_chars >= VERY_LONG_READING_CHARS
                    && local
                    && (subset.len() > 1 || exclude_cand.is_some())
                {
                    return FastDecision::FallbackChooseOnly;
                }
                if subset.len() <= 1 {
                    FastDecision::Pick(0)
                } else if subset.len() < cands.len() {
                    FastDecision::FallbackSubset(subset)
                } else {
                    FastDecision::FallbackChooseOnly
                }
            } else if req_alt.is_infinite() {
                FastDecision::Pick(0)
            } else {
                FastDecision::FallbackChooseOnly
            }
        };
        let oov_bf_best = self.lexical_oov_byte_tokens(first);
        let try_constrained = |raw_ids: &[u32], known_ds: Option<f32>| -> Option<FastDecision> {
            let automaton = spell_automaton()?;
            let best_score = match known_ds {
                Some(ds) => ds,
                None => {
                    let scores = self.zenz.score_tokens(
                        prompt_ids.clone(),
                        std::slice::from_ref(&draft_ids),
                        false,
                        false,
                    );
                    if sweet_engine::cancel::is_cancelled() {
                        return None;
                    }
                    *scores.first()?
                }
            };
            let score_floor = best_score + req_gen - 0.01;
            let (c_surface, c_score) = self.zenz.decode_constrained_from_divergence(
                &prompt_ids,
                raw_ids,
                &draft_ids,
                automaton,
                score_floor,
                max_tokens,
                reading_chars,
            )?;
            if sweet_engine::cancel::is_cancelled() {
                return None;
            }
            if c_surface.is_empty()
                || c_surface == best_surface
                || !preserves_delimiters(reading, &c_surface)
                || invents_unknown_ascii(reading, &best_surface, &c_surface)
                || adds_bos_symbol_counter(reading, left_context, &best_surface, &c_surface)
                || c_surface
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{EE00}'..='\u{EE02}'))
            {
                return None;
            }
            let c_chars = c_surface.chars().count();
            if c_chars < (reading_chars / 3).max(2) || c_chars > reading_chars + 2 {
                return None;
            }
            let mut r_iter = reading.chars();
            for ch in c_surface.chars() {
                if ('ぁ'..='ゖ').contains(&ch) && !r_iter.any(|rc| rc == ch) {
                    return None;
                }
            }
            let norm_c = normalize(&c_surface);
            let mut c_ids = Vec::with_capacity(norm_c.len() / 2 + 2);
            let mut parts_c = Vec::new();
            self.zenz
                .tokenizer
                .encode_into(&norm_c, &mut c_ids, &mut parts_c);
            let oov_guard = if oov_bf_best > 0 {
                let bf_c = self.zenz.byte_fallback_count(&c_ids);
                if bf_c < oov_bf_best {
                    ((oov_bf_best - bf_c) as f32 * 2.0).min(6.0)
                } else {
                    0.0
                }
            } else {
                0.0
            };
            if local {
                let margin = c_score - best_score;
                let supported = alt_survives.as_ref().is_some_and(|branches| {
                    let mut sites = branches
                        .iter()
                        .zip(&alt_branches)
                        .filter_map(|(&(_, gain, _), &(at, _, _))| (gain > 0.0).then_some(at));
                    sites
                        .next()
                        .is_some_and(|first| sites.any(|other| other != first))
                });
                if (!mid_sentence
                    && reading_chars >= VERY_LONG_READING_CHARS
                    && separate_edits(&best_surface, &c_surface)
                    && !supported
                    && margin < 3.0)
                    || (respells(&best_surface, &c_surface)
                        && best_surface.bytes().any(|b| b.is_ascii_digit()))
                    || (separate_edits(&best_surface, &c_surface) && !supported && margin < 2.0)
                {
                    return None;
                }
            }
            if let Some(k) = cands
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, c)| c.surface() == c_surface.as_str())
                .map(|(idx, _)| idx)
                && (k < 4 || !local || reading_chars < VERY_LONG_READING_CHARS)
                && cands[k].cost <= first.cost.saturating_add(cost_window)
            {
                let multi = !mid_sentence
                    && self.lattice_weight(reading_chars) < 1.0
                    && separate_edits(&best_surface, &c_surface);
                let mix = if multi { self.mix } else { effective_mix };
                let cost_pen = mix * (cands[k].cost - first.cost) as f32 / 500.0;
                let is_respell = respells(&best_surface, &c_surface);
                let mut req = if multi {
                    self.override_margin
                } else {
                    effective_override
                } + oov_guard
                    + kanji_to_kana_margin(first, &cands[k])
                    + if unsplits_lexical_word(first, &cands[k]) {
                        1.5
                    } else {
                        0.0
                    };
                if is_respell {
                    req += self.script_margin;
                }
                if c_score - best_score >= cost_pen + req {
                    return Some(FastDecision::Pick(k));
                }
                return None;
            }
            if has_ascii_or_digit && !preserves_ascii_alnum(reading, &c_surface) {
                return None;
            }
            if c_score <= best_score + req_gen + oov_guard {
                return None;
            }
            let cost = spelled_cost(&c_surface)?;
            let gap = cost.saturating_sub(first.cost);
            if ((local && gap > cost_window)
                || (self.zenz.is_xsmall() && left_context.is_empty() && gap > 3000)
                || (self.zenz.is_small()
                    && left_context.is_empty()
                    && reading_chars < SHORT_READING_CHARS
                    && gap > 3000))
                && changes_kanji(&best_surface, &c_surface)
                && best_surface.chars().count() == c_surface.chars().count()
                && !separate_edits(&best_surface, &c_surface)
            {
                return None;
            }
            let after_comma = active_line(left_context).trim_end().ends_with(['、', '，']);
            let comma_cliff = if (after_comma || left_context.is_empty())
                && gap > 3200
                && changes_kanji(&best_surface, &c_surface)
                && best_surface.chars().count() == c_surface.chars().count()
                && !separate_edits(&best_surface, &c_surface)
            {
                1.2
            } else {
                0.0
            };
            let margin =
                (self.generated_edit_mix(reading_chars, mid_sentence, &best_surface, &c_surface)
                    * (cost - first.cost) as f32
                    / 500.0)
                    .max(spelled_margin)
                    + if respells(&best_surface, &c_surface) {
                        self.script_margin
                    } else {
                        0.0
                    }
                    + oov_guard
                    + comma_cliff;
            (c_score > best_score + margin).then_some(FastDecision::Generated(c_surface))
        };
        let rescue_viable_branches = || -> Option<FastDecision> {
            let surv = alt_survives.as_ref()?;
            let mut ranked: Vec<(f32, usize, usize)> = Vec::new();
            for ((&cand_i, &(ok, gain, excess)), &(lcp, _, _)) in
                eligible_indices.iter().zip(surv).zip(&alt_branches)
            {
                let tail_tokens = draft_ids.len().saturating_sub(lcp).max(1) as f32;
                if ok && lcp < draft_ids.len() && gain > -1.15 && excess >= 0.35 * tail_tokens {
                    ranked.push((excess, lcp, cand_i));
                }
            }
            if ranked.is_empty() {
                return None;
            }
            ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
            let mut seen_sites = Vec::with_capacity(3);
            let mut subset = Vec::with_capacity(4);
            subset.push(0usize);
            for (_, lcp, cand_i) in ranked {
                if seen_sites.contains(&lcp) {
                    continue;
                }
                seen_sites.push(lcp);
                subset.push(cand_i);
                if seen_sites.len() >= 3 {
                    break;
                }
            }
            subset[1..].sort_unstable();
            (subset.len() > 1).then_some(FastDecision::FallbackSubset(subset))
        };
        match pruned {
            Some(PruneReason::ScoreFloor) => {
                return finish(rescue_viable_branches().unwrap_or(FastDecision::Pick(0)));
            }
            Some(PruneReason::MaxChars | PruneReason::InvalidToken) => {
                return finish(
                    try_constrained(&raw_ids, draft_score).unwrap_or_else(|| make_fallback(None)),
                );
            }
            None => {}
        }
        let generated = unify_digit_width(decoded.trim());
        if generated == best_surface {
            return finish(rescue_viable_branches().unwrap_or(FastDecision::Pick(0)));
        }
        if generated.is_empty()
            || !preserves_delimiters(reading, &generated)
            || invents_unknown_ascii(reading, &best_surface, &generated)
            || adds_bos_symbol_counter(reading, left_context, &best_surface, &generated)
            || generated
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{EE00}'..='\u{EE02}'))
        {
            return finish(
                try_constrained(&raw_ids, draft_score).unwrap_or_else(|| make_fallback(None)),
            );
        }
        let gen_chars = generated.chars().count();
        if gen_chars < (reading_chars / 3).max(2) || gen_chars > reading_chars + 2 {
            return finish(
                try_constrained(&raw_ids, draft_score).unwrap_or_else(|| make_fallback(None)),
            );
        }
        let mut r_iter = reading.chars();
        for ch in generated.chars() {
            if ('ぁ'..='ゖ').contains(&ch) && !r_iter.any(|rc| rc == ch) {
                return finish(
                    try_constrained(&raw_ids, draft_score).unwrap_or_else(|| make_fallback(None)),
                );
            }
        }
        let norm_gen = normalize(&generated);
        let mut generated_ids = Vec::with_capacity(norm_gen.len() / 2 + 2);
        self.zenz
            .tokenizer
            .encode_into(&norm_gen, &mut generated_ids, &mut parts_buf);
        let oov_guard = if oov_bf_best > 0 {
            let bf_gen = self.zenz.byte_fallback_count(&generated_ids);
            if bf_gen < oov_bf_best {
                ((oov_bf_best - bf_gen) as f32 * 2.0).min(6.0)
            } else {
                0.0
            }
        } else {
            0.0
        };
        let mut offset = 0.0;
        let (best_score, generated_score) = if generated_ids == raw_ids
            && let Some(gen_score) = raw_score
            && let Some(ds) = draft_score
        {
            (ds, gen_score)
        } else if let Some(ds) = draft_score {
            let scores = self
                .zenz
                .score_tokens(prompt_ids.clone(), &[generated_ids], false, false);
            if sweet_engine::cancel::is_cancelled() {
                return None;
            }
            let [generated_score] = scores.as_slice() else {
                return finish(make_fallback(None));
            };
            (ds, *generated_score)
        } else {
            let (scores, shared_lp) = self.zenz.score_tokens_with_offset(
                prompt_ids.clone(),
                &[draft_ids.clone(), generated_ids],
                true,
                false,
                sweet_engine::rerank_scores::enabled(),
            );
            offset = shared_lp;
            if sweet_engine::cancel::is_cancelled() {
                return None;
            }
            let [best_score, generated_score] = scores.as_slice() else {
                return finish(make_fallback(None));
            };
            (*best_score, *generated_score)
        };
        sweet_engine::rerank_scores::record(|| {
            [
                (best_surface.clone(), best_score + offset),
                (generated.to_string(), generated_score + offset),
            ]
        });
        if local {
            let margin = generated_score - best_score;
            // Two separated edits need support at distinct token sites.
            // Positive odds at a single site can mask a poor second edit.
            let supported = alt_survives.as_ref().is_some_and(|branches| {
                let mut sites = branches
                    .iter()
                    .zip(&alt_branches)
                    .filter_map(|(&(_, gain, _), &(at, _, _))| (gain > 0.0).then_some(at));
                sites
                    .next()
                    .is_some_and(|first| sites.any(|other| other != first))
            });
            if !mid_sentence
                && reading_chars >= VERY_LONG_READING_CHARS
                && separate_edits(&best_surface, &generated)
                && !supported
                && margin < 3.0
            {
                return finish(FastDecision::FallbackChooseOnly);
            }
            if (respells(&best_surface, &generated)
                && best_surface.bytes().any(|b| b.is_ascii_digit()))
                || (separate_edits(&best_surface, &generated) && !supported && margin < 2.0)
            {
                return finish(FastDecision::Pick(0));
            }
        }
        let keep0_or_fallback = |gen_sc: f32, best_sc: f32| {
            if gen_sc <= best_sc + req_alt + oov_guard {
                FastDecision::Pick(0)
            } else {
                make_fallback(None)
            }
        };
        // Compare a greedy lattice candidate against the original best
        // before deciding whether to score the remaining alternatives.
        if let Some(k) = cands
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, c)| c.surface() == generated.as_ref())
            .map(|(idx, _)| idx)
            // The extra joins improve recall. Only the original four
            // cheapest slots qualify for the long-input shortcut.
            && (k < 4 || !local || reading_chars < VERY_LONG_READING_CHARS)
            && cands[k].cost <= first.cost.saturating_add(cost_window)
        {
            // A greedy draft can combine several independent substitutions.
            // Keep the original prior for the shortcut so a strong edit cannot
            // carry an unrelated weak edit past the full candidate comparison.
            let multi = !mid_sentence
                && self.lattice_weight(reading_chars) < 1.0
                && separate_edits(&best_surface, &generated);
            let mix = if multi { self.mix } else { effective_mix };
            let cost_pen = mix * (cands[k].cost - first.cost) as f32 / 500.0;
            let is_respell = respells(&best_surface, &generated);
            let mut req = if multi {
                self.override_margin
            } else {
                effective_override
            } + oov_guard
                + kanji_to_kana_margin(first, &cands[k])
                + if unsplits_lexical_word(first, &cands[k]) {
                    1.5
                } else {
                    0.0
                };
            if is_respell {
                req += self.script_margin;
            }
            if generated_score - best_score >= cost_pen + req {
                return finish(FastDecision::Pick(k));
            }
            if is_respell || generated_score <= best_score + effective_override + oov_guard {
                return finish(FastDecision::Pick(0));
            }
            return finish(make_fallback(Some(k)));
        }
        // Only emit novel (out-of-lattice) generations on readings with ASCII
        // or digits when every ASCII letter and digit is preserved intact.
        if has_ascii_or_digit && !preserves_ascii_alnum(reading, &generated) {
            return finish(
                try_constrained(&raw_ids, Some(best_score))
                    .unwrap_or_else(|| keep0_or_fallback(generated_score, best_score)),
            );
        }
        if generated_score <= best_score + req_gen + oov_guard {
            return finish(keep0_or_fallback(generated_score, best_score));
        }
        let margin = match spelled_cost(&generated) {
            Some(cost) => {
                // A single kanji substitution far outside the lattice
                // window can turn a rare dictionary compound into a
                // phonetic guess, even without committed context.
                let gap = cost.saturating_sub(first.cost);
                if ((local && gap > cost_window)
                    || (self.zenz.is_xsmall() && left_context.is_empty() && gap > 3000)
                    || (self.zenz.is_small()
                        && left_context.is_empty()
                        && reading_chars < SHORT_READING_CHARS
                        && gap > 3000))
                    && changes_kanji(&best_surface, &generated)
                    && best_surface.chars().count() == generated.chars().count()
                    && !separate_edits(&best_surface, &generated)
                {
                    return finish(FastDecision::Pick(0));
                }
                let after_comma = active_line(left_context).trim_end().ends_with(['、', '，']);
                let comma_cliff = if (after_comma || left_context.is_empty())
                    && gap > 3200
                    && changes_kanji(&best_surface, &generated)
                    && best_surface.chars().count() == generated.chars().count()
                    && !separate_edits(&best_surface, &generated)
                {
                    1.2
                } else {
                    0.0
                };
                (self.generated_edit_mix(reading_chars, mid_sentence, &best_surface, &generated)
                    * (cost - first.cost) as f32
                    / 500.0)
                    .max(spelled_margin)
                    + if respells(&best_surface, &generated) {
                        self.script_margin
                    } else {
                        0.0
                    }
                    + oov_guard
                    + comma_cliff
            }
            None if reading_chars < SHORT_READING_CHARS
                && changes_kanji(&best_surface, &generated) =>
            {
                return finish(
                    try_constrained(&raw_ids, Some(best_score))
                        .unwrap_or_else(|| keep0_or_fallback(generated_score, best_score)),
                );
            }
            None => {
                let margin = generate_margin + oov_guard;
                if generated_score > best_score + margin {
                    return finish(FastDecision::Generated(generated.into_owned()));
                }
                return finish(
                    try_constrained(&raw_ids, Some(best_score))
                        .unwrap_or_else(|| keep0_or_fallback(generated_score, best_score)),
                );
            }
        };
        if generated_score > best_score + margin {
            finish(FastDecision::Generated(generated.into_owned()))
        } else {
            finish(keep0_or_fallback(generated_score, best_score))
        }
    }
}

/// Assembles up to 4 mutually disjoint single-span winning edits onto `base`
/// so multi-clause sentences can combine late and early neural wins linearly
/// without enumerating `2^k` whole-sentence combinations.
fn recombine_winning_spans(
    base: &sweet_engine::Conversion,
    eligible: &[usize],
    cands: &[sweet_engine::Conversion],
    surfaces: &[String],
    ranks: &[f32],
    effective_override: f32,
) -> Option<Vec<sweet_engine::Word>> {
    let base_words: Vec<(usize, usize, &sweet_engine::Word)> = base
        .segments
        .iter()
        .flat_map(|s| &s.words)
        .scan(0usize, |pos, w| {
            let start = *pos;
            *pos += w.reading.len();
            Some((start, *pos, w))
        })
        .collect();
    let total_len = base_words.last().map_or(0, |&(_, e, _)| e);
    let min_gain = effective_override.max(0.10);
    let mut edits: Vec<(f32, usize, (usize, usize))> = Vec::new();
    for i in 1..eligible.len() {
        let gain = ranks[i] - ranks[0];
        if gain <= min_gain || respells(&surfaces[0], &surfaces[i]) {
            continue;
        }
        let mut diff: Vec<(usize, usize)> = Vec::new();
        let mut pos = 0usize;
        for w in cands[eligible[i]].segments.iter().flat_map(|s| &s.words) {
            let end = pos + w.reading.len();
            let same = base_words
                .iter()
                .any(|&(bs, be, bw)| bs == pos && be == end && bw.surface == w.surface);
            if !same {
                if let Some(last) = diff.last_mut()
                    && last.1 == pos
                {
                    last.1 = end;
                } else {
                    diff.push((pos, end));
                }
            }
            pos = end;
        }
        if diff.len() == 1 {
            edits.push((gain, i, diff[0]));
        }
    }
    if edits.len() < 2 {
        return None;
    }
    edits.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut picked: Vec<(usize, (usize, usize))> = Vec::new();
    for (_, i, span) in edits {
        if picked.len() >= 4 {
            break;
        }
        if picked.iter().all(|&(_, (a, b))| span.1 <= a || b <= span.0) {
            picked.push((i, span));
        }
    }
    if picked.len() < 2 {
        return None;
    }
    picked.sort_unstable_by_key(|&(_, (s, _))| s);
    let slice_into = |src: &[&sweet_engine::Word],
                      from: usize,
                      to: usize,
                      out: &mut Vec<sweet_engine::Word>|
     -> bool {
        if from == to {
            return true;
        }
        let mut pos = 0usize;
        let mut cur = from;
        for &w in src {
            let end = pos + w.reading.len();
            if end <= from {
                pos = end;
                continue;
            }
            if pos >= to {
                break;
            }
            if pos != cur || end > to {
                return false;
            }
            out.push(w.clone());
            cur = end;
            pos = end;
        }
        cur == to
    };
    let base_refs: Vec<&sweet_engine::Word> = base_words.iter().map(|&(_, _, w)| w).collect();
    let mut out = Vec::with_capacity(base_refs.len());
    let mut cursor = 0usize;
    for (i, (start, end)) in picked {
        let cand_refs: Vec<&sweet_engine::Word> = cands[eligible[i]]
            .segments
            .iter()
            .flat_map(|s| &s.words)
            .collect();
        if !slice_into(&base_refs, cursor, start, &mut out)
            || !slice_into(&cand_refs, start, end, &mut out)
        {
            return None;
        }
        cursor = end;
    }
    if !slice_into(&base_refs, cursor, total_len, &mut out) {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::{DraftDecode, Zenz, ZenzReranker, changes_kanji, is_mid_sentence, respells};
    use sweet_engine::{Converter, Dictionary, Reranker};

    #[test]
    fn draft_normalization_only_fills_missing_rows_in_order() {
        for remaining in [0, 1, 7, 8, 24] {
            let mut norms = vec![(1., 2.); 3];
            super::finish_draft_norms(&mut norms, 3 + remaining, |i| {
                assert!(i >= 3);
                (i as f32, -(i as f32))
            });
            assert_eq!(&norms[..3], &[(1., 2.); 3]);
            assert_eq!(norms.len(), 3 + remaining);
            for (i, &pair) in norms.iter().enumerate().skip(3) {
                assert_eq!(pair, (i as f32, -(i as f32)));
            }
        }
    }

    #[test]
    fn mid_sentence_distinguishes_sentence_boundaries() {
        assert!(!is_mid_sentence(""));
        assert!(!is_mid_sentence("   "));
        assert!(!is_mid_sentence("（"));
        assert!(!is_mid_sentence("「"));
        assert!(!is_mid_sentence("今日は晴れです。"));
        assert!(!is_mid_sentence("本当ですか？ "));
        assert!(!is_mid_sentence("Hello!"));
        assert!(!is_mid_sentence("見出し\n"));
        assert!(!is_mid_sentence("見出し\r\n"));
        assert!(is_mid_sentence("見出し\n今日は"));
        assert!(is_mid_sentence("「今日は"));
        assert!(is_mid_sentence("今日は"));
        assert!(is_mid_sentence("会議の資料を、"));
        // Newlines separate paragraphs in prompts instead of gluing earlier lines.
        assert_eq!(Zenz::prompt("きょう", "見出し\n"), "\u{EE00}キョウ\u{EE01}");
        assert_eq!(
            Zenz::prompt("きょう", "見出し\n前の語"),
            "\u{EE02}前の語\u{EE00}キョウ\u{EE01}"
        );
    }

    #[test]
    fn bos_symbol_counter_lexical_split_and_digit_counter_guards() {
        use sweet_engine::{Conversion, Segment, Word};

        assert!(super::adds_bos_symbol_counter(
            "ぱーせんとに",
            "",
            "パーセントに",
            "％に"
        ));
        assert!(!super::adds_bos_symbol_counter(
            "ぱーせんとに",
            "50",
            "パーセントに",
            "％に"
        ));
        assert!(!super::adds_bos_symbol_counter("%に", "", "%に", "％に"));

        let make = |words: &[(&str, &str, i32)], cost: i32| Conversion {
            segments: vec![Segment {
                reading: words.iter().map(|(r, _, _)| *r).collect(),
                surface: words.iter().map(|(_, s, _)| *s).collect(),
                words: words
                    .iter()
                    .map(|&(r, s, c)| Word {
                        reading: r.into(),
                        surface: s.into(),
                        lid: 0,
                        rid: 0,
                        cost: c,
                        learned: false,
                        user: false,
                    })
                    .collect(),
            }],
            cost,
        };

        // Splitting a >= 4-char lexicalized word into non-all-kanji/non-all-hira pieces triggers.
        assert!(super::unsplits_lexical_word(
            &make(&[("しょうるーむ", "ショウルーム", 7700)], 7700),
            &make(&[("しょう", "省", 4500), ("るーむ", "ルーム", 4500)], 9000),
        ));
        assert!(super::unsplits_lexical_word(
            &make(&[("ちゃんこばん", "ちゃんこ番", 8300)], 8300),
            &make(
                &[("ちゃん", "ちゃん", 4000), ("こばん", "小判", 6000)],
                10000
            ),
        ));
        // Rare 2-kanji compounds and pure-hiragana variants must NOT trigger.
        assert!(!super::unsplits_lexical_word(
            &make(&[("かんげん", "還元", 4500)], 4500),
            &make(&[("かん", "乾", 5000), ("げん", "舷", 6000)], 11000),
        ));
        // Curated 4+-kanji low-cost compounds (cost <= 4800) must be protected.
        assert!(super::unsplits_lexical_word(
            &make(&[("じっこうそくど", "実効速度", 2600)], 2600),
            &make(
                &[("じっこう", "実行", 3434), ("そくど", "速度", 3000)],
                6434
            ),
        ));
        assert!(!super::unsplits_lexical_word(
            &make(&[("わかりやすかった", "分かりやすかった", 5000)], 5000),
            &make(
                &[
                    ("わかり", "わかり", 3000),
                    ("やすかった", "やすかった", 3000)
                ],
                6000
            ),
        ));

        // Replacing a digit+kanji counter with pure katakana adds a margin.
        let counter = make(&[("にこ", "2個", 4000)], 4000);
        let kata = make(&[("にこ", "ニコ", 5000)], 5000);
        assert!(super::kanji_to_kana_margin(&counter, &kata) >= 2.5);
    }

    #[test]
    fn changed_kanji_are_found_only_where_the_generation_departs() {
        assert!(changes_kanji("ポルティチの唖娘", "ポルティチの忍娘"));
        assert!(changes_kanji("今日給料日！", "供給良備！"));
        // Kanji shared with the best candidate are not a change.
        assert!(!changes_kanji(
            "ワイファイに繋がらない",
            "Wi-Fiにつながらない"
        ));
        assert!(!changes_kanji("%に換算すると", "％に換算すると"));
    }

    #[test]
    fn distinguish_script_changes_from_independent_edits() {
        assert!(respells("朝8時に13本", "朝8時に十三本"));
        assert!(!respells("13本", "十二本"));
        assert!(!respells("13本", "十三枚"));
        assert!(!respells("013本", "十三本"));
        assert!(!respells("13本", "1三本"));
        assert!(super::separate_edits("青い花", "赤い鳥"));
        assert!(!super::separate_edits("青い花", "白い花"));
        assert!(respells("それはヤバい", "それはやばい"));
        assert!(respells("ほんとだね", "ホントだね"));
        // Another word, another kanji, or kana for kanji is a real choice.
        assert!(!respells("それはヤバい", "それはヤバい"));
        assert!(!respells("透過", "投下"));
        assert!(!respells("バカだね", "馬鹿だね"));
        assert!(!respells("バレた", "晴れた"));
        assert!(!respells("ないしは", "ない子は"));
    }

    #[test]
    fn prefix_kv_cache_matches_uncached_scores() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(cached) = Zenz::load(path) else { return };
        let Ok(fresh) = Zenz::load(path) else { return };
        // Warm cache with a shorter prefix (simulating incremental live typing).
        let p1 = Zenz::prompt("きょうははしを", "先ほどから");
        let c1 = ["今日は橋を", "今日は箸を"].map(str::to_owned);
        let _ = cached.score_candidates(&p1, &c1, true);

        // Extend the reading with the same left context — must reuse prefix KV.
        let p2 = Zenz::prompt("きょうははしをわたる", "先ほどから");
        let c2 = ["今日は橋を渡る", "今日は箸を渡る"].map(str::to_owned);
        let got = cached.score_candidates(&p2, &c2, true);
        let want = fresh.score_candidates(&p2, &c2, true);
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            assert!((g - w).abs() < 1e-3, "cand {i}: cached={g} vs fresh={w}");
        }
    }

    #[test]
    fn editing_reuses_scores_without_replacing_the_latest_kv_or_greedy_trace() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(z) = Zenz::load(path) else { return };
        let a = z.encode_prompt(&Zenz::prompt("きょう", ""));
        let b = z.encode_prompt(&Zenz::prompt("きょうは", ""));
        let candidates = vec![vec![300, 301], vec![302]];
        let original = z.score_tokens(a.clone(), &candidates, false, false);
        let mut expanded = candidates.clone();
        expanded.push(vec![303]);
        z.score_tokens(a.clone(), &expanded, false, false);
        z.score_tokens(b.clone(), &candidates, false, true);
        let history_len = || {
            z.prefix_cache
                .lock()
                .unwrap()
                .as_ref()
                .map_or(0, |e| e.history.len())
        };
        if history_len() != 3 {
            // Pressure can disable history independently of model availability.
            assert!(sweet_engine::system_load::state().high_memory);
            return;
        }
        assert_eq!(
            z.score_tokens(a.clone(), &candidates, false, false),
            original
        );
        // Assemble a response from two different passes without another forward.
        let mixed = vec![vec![303], vec![300]];
        let got = z.score_tokens(a.clone(), &mixed, false, false);
        assert_eq!(history_len(), 3);
        {
            let guard = z.prefix_cache.lock().unwrap();
            let entry = guard.as_ref().unwrap();
            assert_eq!(entry.tokens, b);
            assert!(entry.cached_greedy.is_some());
        }
        // A greedy request must update the current KV and trace even on a
        // matching older greedy snapshot.
        for ids in [&a, &b, &a] {
            z.score_tokens(ids.clone(), &candidates, false, true);
            let guard = z.prefix_cache.lock().unwrap();
            let entry = guard.as_ref().unwrap();
            assert_eq!(&entry.tokens, ids);
            assert!(entry.history.len() <= super::SCORE_HISTORY);
        }
        z.release_memory();
        assert_eq!(history_len(), 0);
        let fresh = z.score_tokens(a, &mixed, false, false);
        for (x, y) in got.iter().zip(fresh) {
            assert!((x - y).abs() < 1e-3);
        }
    }

    #[test]
    fn cached_stopping_scores_cover_shortened_and_mixed_candidates() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(z) = Zenz::load(path) else { return };
        let prompt = z.encode_prompt(&Zenz::prompt("きょうは", "先ほど"));
        let original = vec![vec![300, 301, 302], vec![300, 303]];
        let mixed = vec![vec![300, 301], vec![304], vec![300, 303], vec![300, 301]];
        let first = z.score_tokens(prompt.clone(), &original, false, false);
        let got = z.score_tokens(prompt.clone(), &mixed, false, false);
        assert_eq!(got[0], got[3]);
        assert_eq!(got[2], first[1]);
        z.release_memory();
        let fresh = z.score_tokens(prompt.clone(), &mixed, false, false);
        for (a, b) in got.iter().zip(fresh) {
            assert!((a - b).abs() < 1e-3, "{a} vs {b}");
        }
        // Relative scores omit the common trunk. A longer common trunk
        // changes the origin and must invalidate the old stopping scores.
        z.score_tokens(prompt.clone(), &original, true, false);
        let longer = vec![vec![300, 301], vec![300, 301, 302]];
        let got = z.score_tokens(prompt.clone(), &longer, true, false);
        z.release_memory();
        let fresh = z.score_tokens(prompt, &longer, true, false);
        for (a, b) in got.iter().zip(fresh) {
            assert!((a - b).abs() < 1e-3);
        }
    }

    #[test]
    fn repeated_scores_preserve_candidate_order_and_scoring_mode() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(z) = Zenz::load(path) else { return };
        let prompt = Zenz::prompt("きょうははしをわたる", "先ほどから");
        let mut candidates = ["今日は橋を渡る", "今日は箸を渡る"].map(str::to_owned);
        let first = z.score(&prompt, &candidates);
        assert_eq!(first, z.score(&prompt, &candidates));
        candidates.reverse();
        let reversed = z.score(&prompt, &candidates);
        for (a, b) in first.iter().rev().zip(&reversed) {
            assert!((a - b).abs() < 1e-3);
        }
        let relative = z.score_candidates_opt(&prompt, &candidates, true, true);
        z.release_memory();
        assert!(z.prefix_cache.lock().unwrap().is_none());
        let fresh = z.score_candidates_opt(&prompt, &candidates, true, true);
        for (a, b) in relative.iter().zip(&fresh) {
            assert!((a - b).abs() < 1e-3);
        }
    }

    #[test]
    fn cancelled_scoring_does_not_fill_the_prefix_cache() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(zenz) = Zenz::load(path) else { return };
        let Ok(fresh) = Zenz::load(path) else { return };
        let prompt = Zenz::prompt("きょうははしをわたる", "先ほどから");
        let candidates = ["今日は橋を渡る", "今日は箸を渡る"].map(str::to_owned);
        let cancelled = Arc::new(AtomicBool::new(true));
        sweet_engine::cancel::with_flag(&cancelled, || {
            let _ = zenz.score_candidates(&prompt, &candidates, true);
        });
        let got = zenz.score_candidates(&prompt, &candidates, true);
        let want = fresh.score_candidates(&prompt, &candidates, true);
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            assert!(
                (g - w).abs() < 1e-3,
                "cand {i}: after cancel={g} vs fresh={w}"
            );
        }
    }

    #[test]
    fn released_memory_rebuilds_to_the_same_scores() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(zenz) = Zenz::load(path) else { return };
        let prompt = Zenz::prompt("きょうははしをわたる", "先ほどから");
        let candidates = ["今日は橋を渡る", "今日は箸を渡る"].map(str::to_owned);
        let before = zenz.score_candidates(&prompt, &candidates, true);
        zenz.release_memory();
        assert!(zenz.prefix_cache.lock().unwrap().is_none());
        let after = zenz.score_candidates(&prompt, &candidates, true);
        for (i, (a, b)) in after.iter().zip(&before).enumerate() {
            assert!(
                (a - b).abs() < 1e-3,
                "cand {i}: after release={a} vs before={b}"
            );
        }
    }

    #[test]
    fn a_model_that_builds_its_cache_scores_like_one_without_it() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(plain) = Zenz::load(path) else { return };
        let cache =
            std::env::temp_dir().join(format!("sweet-zenz-cache-build-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache);
        let prompt = Zenz::prompt("きょうははしをわたる", "先ほどから");
        let candidates = ["今日は橋を渡る", "今日は箸を渡る"].map(str::to_owned);
        let want = plain.score_candidates(&prompt, &candidates, true);
        // The first load builds the cache. The second reuses it.
        for round in ["built", "mapped"] {
            let zenz = Zenz::load_cached(path, &cache).unwrap();
            let got = zenz.score_candidates(&prompt, &candidates, true);
            for (i, (g, w)) in got.iter().zip(&want).enumerate() {
                assert!((g - w).abs() < 1e-3, "{round} cand {i}: {g} vs {w}");
            }
        }
        let cached = std::fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "q8"))
            .count();
        assert_eq!(cached, 1);
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn skipping_unused_final_rows_preserves_logits_and_cache() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(zenz) = Zenz::load(path) else { return };
        let prompt = Zenz::prompt(
            "きょうはいいてんきなのでさんぽにいきます",
            "昨日は朝から雨が降っていました。",
        );
        let tokens = zenz.encode_prompt(&prompt);
        let model = &zenz.model;
        let mut full_cache = model.new_cache();
        let mut tail_cache = model.new_cache();
        let full = model.forward(&tokens, &mut full_cache, true);
        let tail = model.forward(&tokens, &mut tail_cache, false);
        let bits = |row: &[f32]| row.iter().map(|value| value.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(&full[full.len() - tail.len()..]), bits(&tail));
        let next_full = model.forward(&tokens[..1], &mut full_cache, false);
        let next_tail = model.forward(&tokens[..1], &mut tail_cache, false);
        assert_eq!(bits(&next_full), bits(&next_tail));
    }

    #[test]
    fn drafts_do_not_change_the_greedy_output() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(zenz) = Zenz::load(path) else { return };
        let prompt = Zenz::prompt("きょうはいいてんきなのでさんぽにいきます", "");
        let greedy = zenz.generate(&prompt, 40);
        assert!(!greedy.is_empty());
        let replaced = greedy.replacen("今日", "京", 1);
        for draft in [
            greedy.as_str(),
            "今日葉良い天気なので散歩に行きます",
            &replaced,
            "全然違う文章",
        ] {
            assert_eq!(
                zenz.generate_with_draft(&prompt, 40, draft),
                greedy,
                "draft {draft}"
            );
        }
        // Check both the single-token fast path and truncation within a batch.
        for limit in [0, 1, 3] {
            assert_eq!(
                zenz.generate_with_draft(&prompt, limit, &greedy),
                zenz.generate(&prompt, limit)
            );
        }
    }

    #[test]
    fn relative_scores_drop_only_the_shared_prefix_probability() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(zenz) = Zenz::load(path) else { return };
        let prompt = Zenz::prompt("きょうははしをわたる", "");
        let candidates = ["今日は橋を渡る", "今日は箸を渡る", "今日は"].map(str::to_owned);
        let absolute = zenz.score(&prompt, &candidates);
        let relative = zenz.score_candidates(&prompt, &candidates, true);
        assert!(relative[0] > absolute[0]);
        for i in 1..candidates.len() {
            let difference = (absolute[i] - absolute[0]) - (relative[i] - relative[0]);
            assert!(difference.abs() < 1e-3, "{}: {difference}", candidates[i]);
        }
    }

    #[test]
    fn reranks_different_homophones_and_keeps_intentional_repetition() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/");
        let Ok(model) = Zenz::load(format!("{root}zenz-v3.1-xsmall.swz")) else {
            return;
        };
        let Ok(dict) = Dictionary::open(format!("{root}system.dict")) else {
            return;
        };
        let reranker = ZenzReranker::new(model);
        let long = "きしゃのきしゃがきしゃできしゃした";
        let context = "あ".repeat(40);
        assert_eq!(
            reranker.zenz.prompt_for(long, &context),
            Zenz::prompt_with_limit(long, &context, 14)
        );
        let sentence = long.repeat(2);
        assert_eq!(
            reranker.zenz.prompt_for(&sentence, &context),
            Zenz::prompt_with_limit(&sentence, &context, 32)
        );
        assert_eq!(
            Zenz::prompt_with_limit(long, &context, 32)
                .chars()
                .take_while(|&c| c != '\u{EE00}')
                .count(),
            33
        );
        assert_eq!(reranker.fast_candidates_for(long, ""), None);
        assert_eq!(reranker.fast_candidates_for(long, "前文"), Some(20));
        assert_eq!(reranker.fast_candidates_for(long, "前文\n"), None);
        assert_eq!(reranker.fast_candidates_for(&long.repeat(2), ""), Some(4));
        assert_eq!(reranker.fast_candidates_for(&long.repeat(10), ""), None);
        assert_eq!(reranker.effective_mix(10, false), reranker.mix);
        assert_eq!(reranker.effective_mix(20, false), reranker.mix * 0.5);
        let edit = |len, mid, surface| reranker.generated_edit_mix(len, mid, "青い花", surface);
        assert_eq!(edit(19, false, "赤い花"), reranker.mix);
        // Out-of-pool mid-sentence generations keep the 0.5x floor rather than
        // dropping to `generation_mix`'s 0.20 in-pool weight.
        assert_eq!(edit(20, true, "赤い花"), reranker.mix * 0.5);
        assert_eq!(edit(20, false, "赤い花"), reranker.mix * 0.75);
        assert_eq!(edit(20, false, "赤い鳥"), reranker.mix);
        assert_eq!(edit(20, false, "赤い小鳥"), reranker.mix * 1.25);
        assert_eq!(reranker.candidates_for(long, "　"), 10);
        assert_eq!(reranker.candidates_for(&format!("{long}{long}"), "　"), 20);
        assert_eq!(
            reranker.candidates_for(&format!("{long}{long}"), "先ほど、"),
            20
        );
        assert_eq!(reranker.candidates_for(long, "先ほど、"), 8);
        assert_eq!(reranker.candidates_for("へんしんまち", ""), 8);
        let conv = Converter::new(dict).with_reranker(Box::new(reranker));
        for (reading, expected) in [
            (
                "きしゃのきしゃがきしゃできしゃした",
                "貴社の記者が汽車で帰社した",
            ),
            (
                "きかいがあればきかいをしゅうりする",
                "機会があれば機械を修理する",
            ),
            ("きしゃがきしゃにしゅざいした", "記者が記者に取材した"),
            ("こうえんとこうえんをつなぐ", "公園と公園をつなぐ"),
        ] {
            assert_eq!(
                conv.convert_best(reading, &[], "")[0].surface(),
                expected,
                "{reading}"
            );
        }
    }

    #[test]
    fn xsmall_keeps_dictionary_compounds_in_context() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/");
        let Ok(model) = Zenz::load(format!("{root}zenz-v3.1-xsmall.swz")) else {
            return;
        };
        let Ok(dict) = Dictionary::open(format!("{root}system.dict")) else {
            return;
        };
        let has_tokuryu = dict
            .lookup("とくりゅう")
            .iter()
            .any(|e| e.surface == "匿流");
        let conv = Converter::new(dict).with_reranker(Box::new(ZenzReranker::new(model)));
        assert_eq!(
            conv.convert_best("いじょうがみつかった", &[], "")[0].surface(),
            "異常が見つかった"
        );
        if has_tokuryu {
            assert_eq!(
                conv.convert_best("とくりゅうのはんざい", &[], "")[0].surface(),
                "匿流の犯罪"
            );
        }
    }

    #[test]
    fn prefers_kanji_feeling_after_sentence_boundary_and_in_common_phrases() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/");
        let Ok(model) = Zenz::load(format!("{root}zenz-v3.1-small.swz")) else {
            return;
        };
        let Ok(dict) = Dictionary::open(format!("{root}system.dict")) else {
            return;
        };
        let conv = Converter::new(dict).with_reranker(Box::new(ZenzReranker::new(model)));
        for (ctx, reading, expected) in [
            ("", "かんじ", "感じ"),
            ("今日はいい天気です。", "かんじ", "感じ"),
            ("今日はいい天気です。", "かんじにする", "感じにする"),
            ("今日はいい天気です。", "かんじにした", "感じにした"),
            ("日本語の", "かんじ", "漢字"),
            ("ひらがなを", "かんじにする", "漢字にする"),
        ] {
            assert_eq!(
                conv.convert_best(reading, &[], ctx)[0].surface(),
                expected,
                "ctx={ctx:?} reading={reading:?}"
            );
        }
    }

    #[test]
    fn single_candidate_relative_score_matches_absolute_score() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(zenz) = Zenz::load(path) else { return };
        let prompt = Zenz::prompt("きょうはいいてんきですね", "");
        let cand = ["今日はいい天気ですね".to_string()];
        let abs = zenz.score(&prompt, &cand);
        let rel = zenz.score_candidates(&prompt, &cand, true);
        assert!((abs[0] - rel[0]).abs() < 1e-4, "abs={abs:?} rel={rel:?}");
    }

    #[test]
    fn preserves_ascii_alnum_guards_digits_and_letters() {
        use super::preserves_ascii_alnum;
        assert!(preserves_ascii_alnum(
            "あくしゃるSPこんぱくと【いやくようがいげきぶつ】",
            "アクシャルSPコンパクト【医薬用外劇物】"
        ));
        assert!(preserves_ascii_alnum("100mきょうそう", "100m競走"));
        assert!(!preserves_ascii_alnum("5じかん", "五時間"));
        assert!(!preserves_ascii_alnum("100mきょうそう", "100ｍ競走"));
        assert!(!preserves_ascii_alnum(
            "wifiにつながらない",
            "Wi-Fiに繋がらない"
        ));
    }

    #[test]
    fn preserves_delimiters_rejects_dropped_or_invented_brackets() {
        use super::preserves_delimiters;
        assert!(preserves_delimiters(
            "−\u{3000}せつりつ50しゅうねん",
            "−\u{3000}設立50周年"
        ));
        assert!(preserves_delimiters("(てすと)", "（テスト）"));
        assert!(preserves_delimiters("「きょうは」", "「今日は」"));
        // Dropping a full-width space or inventing a bracket is rejected.
        assert!(!preserves_delimiters(
            "−\u{3000}せつりつ50しゅうねん",
            "−「設立50周年"
        ));
        assert!(!preserves_delimiters("てんもんだい\u{3000}（", "天文台S（"));
        assert!(!preserves_delimiters(
            "あさかしはっこう\u{3000}きねん『",
            "朝霞市発行"
        ));
        assert!(!preserves_delimiters("きょうははれ", "「今日は晴れ"));
    }

    #[test]
    fn multi_draft_speculation_matches_greedy_output() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(zenz) = Zenz::load(path) else { return };
        let prompt = Zenz::prompt("きょうははしをわたる", "先ほどから");
        let prompt_ids = zenz.encode_prompt(&prompt);
        let plain = zenz.generate(&prompt, 24);
        let draft0 = zenz.tokenizer.encode("今日は箸を渡る");
        let alt = vec![
            zenz.tokenizer.encode("今日は橋を渡る"),
            zenz.tokenizer.encode("今日は端を渡る"),
        ];
        let decoded = zenz.decode_with_draft(
            &prompt_ids,
            DraftDecode {
                max_tokens: 24,
                draft_ids: &draft0,
                alt_drafts: &alt,
                ..DraftDecode::default()
            },
        );
        assert!(decoded.pruned.is_none());
        assert_eq!(decoded.text, plain);
    }

    #[test]
    fn invents_unknown_ascii_blocks_hallucinated_words_only() {
        use super::invents_unknown_ascii;
        assert!(invents_unknown_ascii(
            "すまーとあいしーからりゅうにゅうした",
            "スマートICから流入した",
            "SMARTICALから流入した"
        ));
        // Short acronyms, known English words, and ASCII from reading/best are allowed.
        assert!(!invents_unknown_ascii(
            "えぬえいちけー",
            "えぬえいちけー",
            "NHK"
        ));
        assert!(!invents_unknown_ascii("わいふぁい", "ワイファイ", "Wi-Fi"));
        assert!(!invents_unknown_ascii("ぱいそん", "パイソン", "Python"));
        assert!(!invents_unknown_ascii(
            "xyzzyをつかう",
            "xyzzyを使う",
            "XYZZYを使う"
        ));
    }

    #[test]
    fn repeating_tail_detects_degenerate_cycles() {
        use super::is_repeating_tail;
        assert!(is_repeating_tail(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 9, 9, 9]));
        assert!(is_repeating_tail(&[
            1, 2, 3, 4, 10, 20, 10, 20, 10, 20, 10, 20
        ]));
        assert!(is_repeating_tail(&[1, 2, 3, 1, 2, 3, 1, 2, 3, 1, 2, 3]));
        assert!(!is_repeating_tail(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]));
        assert!(!is_repeating_tail(&[9, 9, 9, 9]));
    }

    #[test]
    fn draft_resync_speculation_matches_plain_greedy() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(zenz) = Zenz::load(path) else { return };
        let prompt = Zenz::prompt("にせんきゅうねんはちがつついたちより", "");
        let plain = zenz.generate(&prompt, 32);
        // Deliberately supply a kanji-number draft so speculative decoding
        // crosses multi-token numeric substitutions and resyncs on the suffix.
        let drafted = zenz.generate_with_draft(&prompt, 32, "二千九年八月一日より");
        assert_eq!(drafted, plain);
        let prompt_ids = zenz.encode_prompt(&prompt);
        let plain_scored = zenz.decode_with_draft(
            &prompt_ids,
            DraftDecode {
                max_tokens: 32,
                draft_ids: &[],
                ..DraftDecode::default()
            },
        );
        for draft_text in [
            "二千九年八月一日より",
            "二千九年ハチガツ1日より",
            "全然ちがうぜんぶちがうぶんしょう",
        ] {
            let draft_ids = zenz.tokenizer.encode(draft_text);
            let got = zenz.decode_with_draft(
                &prompt_ids,
                DraftDecode {
                    max_tokens: 32,
                    draft_ids: &draft_ids,
                    ..DraftDecode::default()
                },
            );
            assert_eq!(got.tokens, plain_scored.tokens, "draft {draft_text}");
            assert_eq!(got.text, plain_scored.text, "draft {draft_text}");
            assert_eq!(
                got.score.map(f32::to_bits),
                plain_scored.score.map(f32::to_bits),
                "score mismatch for draft {draft_text}"
            );
        }
    }

    #[test]
    fn post_substitution_lookahead_matches_plain_greedy() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(z) = Zenz::load(path) else {
            return;
        };
        for (ctx, reading, draft_text) in [
            (
                "",
                "にほんちーむのえんぎはこのあとすぐです",
                "日本チームの縁起派この後すぐです",
            ),
            ("", "きょうはいいてんきですね", "教派いい転機ですね"),
            (
                "昨日の会議で決まった通り、",
                "にせんきゅうねんはちがつついたちよりかいしします",
                "二千九年ハチガツ1日より開始します",
            ),
            ("", "きょうはあめがふりそうです", "今日は雨降るそうデス"),
        ] {
            let prompt = Zenz::prompt(reading, ctx);
            let prompt_ids = z.encode_prompt(&prompt);
            let draft_ids = z.tokenizer.encode(draft_text);
            let want = z.decode_with_draft(
                &prompt_ids,
                DraftDecode {
                    max_tokens: 48,
                    ..DraftDecode::default()
                },
            );
            let got = z.decode_with_draft(
                &prompt_ids,
                DraftDecode {
                    max_tokens: 48,
                    draft_ids: &draft_ids,
                    ..DraftDecode::default()
                },
            );
            assert_eq!(got.tokens, want.tokens, "reading={reading}");
            assert_eq!(got.text, want.text, "reading={reading}");
            if let (Some(gs), Some(ws)) = (got.score, want.score) {
                assert!(
                    (gs - ws).abs() < 1e-3,
                    "reading={reading}: got={gs} want={ws}"
                );
            } else {
                assert_eq!(got.score, want.score, "reading={reading}");
            }
        }
    }

    #[test]
    fn kanji_to_kana_margin_protects_lexicalized_words_over_costlier_kana() {
        use sweet_engine::{Conversion, Segment, Word};
        let make = |words: &[(&str, &str, i32)], cost: i32| Conversion {
            segments: vec![Segment {
                reading: words.iter().map(|(r, _, _)| *r).collect(),
                surface: words.iter().map(|(_, s, _)| *s).collect(),
                words: words
                    .iter()
                    .map(|&(r, s, c)| Word {
                        reading: r.into(),
                        surface: s.into(),
                        lid: 0,
                        rid: 0,
                        cost: c,
                        learned: false,
                        user: false,
                    })
                    .collect(),
            }],
            cost,
        };
        let tokuryu = make(
            &[("とくりゅう", "匿流", 7500), ("のはんざい", "の犯罪", 5000)],
            13000,
        );
        let tokuryu_kata = make(
            &[
                ("とくりゅう", "トクリュウ", 8700),
                ("のはんざい", "の犯罪", 5000),
            ],
            14200,
        );
        assert_eq!(super::kanji_to_kana_margin(&tokuryu, &tokuryu_kata), 2.5);
        // Cheap/standard loanword alternatives incur no extra margin.
        let tokuryu_cheap = make(
            &[
                ("とくりゅう", "トクリュウ", 7600),
                ("のはんざい", "の犯罪", 5000),
            ],
            13100,
        );
        assert_eq!(super::kanji_to_kana_margin(&tokuryu, &tokuryu_cheap), 0.0);

        let tashimashita = make(&[("たしました", "足しました", 4000)], 8000);
        let tashimashita_hira = make(&[("たし", "たし", 3000), ("ました", "ました", 2000)], 8900);
        assert_eq!(
            super::kanji_to_kana_margin(&tashimashita, &tashimashita_hira),
            1.2
        );
    }

    #[test]
    fn small_preserves_compounds_frames_and_idioms() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/");
        let Ok(model) = Zenz::load(format!("{root}zenz-v3.1-small.swz")) else {
            return;
        };
        let Ok(dict) = Dictionary::open(format!("{root}system.dict")) else {
            return;
        };
        let reranker = ZenzReranker::new(model);
        let context = "あ".repeat(40);
        assert_eq!(
            reranker.zenz.prompt_for("きょうは", &context),
            Zenz::prompt_with_limit("きょうは", &context, 32)
        );
        assert_eq!(reranker.effective_mix(10, false), reranker.mix);
        assert_eq!(reranker.effective_mix(15, false), reranker.mix);
        assert_eq!(reranker.effective_mix(16, false), reranker.mix * 0.5);
        assert_eq!(
            reranker.effective_override(16, false),
            reranker.override_margin * 0.25
        );
        assert_eq!(
            reranker.effective_spelled_margin(16),
            reranker.generate_spelled_margin * 0.35
        );
        let conv = Converter::new(dict).with_reranker(Box::new(reranker));
        for (reading, expected) in [
            ("とくりゅうのはんざい", "匿流の犯罪"),
            ("かんりめいがらにしていされた", "監理銘柄に指定された"),
            ("こうぎをもうしこむ", "抗議を申し込む"),
            ("くるじゃん", "来るじゃん"),
            ("とりひきさきとうちあわせ", "取引先と打ち合わせ"),
            ("じんこうにかいしゃする", "人口に膾炙する"),
        ] {
            assert_eq!(
                conv.convert_best(reading, &[], "")[0].surface(),
                expected,
                "{reading}"
            );
        }
    }

    #[test]
    fn confident_lattice_gate_respects_margin_context_and_health() {
        use sweet_engine::{Conversion, Segment, Word};
        let make = |words: &[(&str, &str, i32)], cost: i32| Conversion {
            segments: vec![Segment {
                reading: words.iter().map(|(r, _, _)| *r).collect(),
                surface: words.iter().map(|(_, s, _)| *s).collect(),
                words: words
                    .iter()
                    .map(|&(r, s, c)| Word {
                        reading: r.into(),
                        surface: s.into(),
                        lid: 0,
                        rid: 0,
                        cost: c,
                        learned: false,
                        user: false,
                    })
                    .collect(),
            }],
            cost,
        };
        let gate = super::is_confident_lattice_candidates;
        // 1..=9 chars require delta >= 900.
        let c0 = make(
            &[("きょうは", "今日は", 2000), ("はれ", "晴れ", 2500)],
            6000,
        );
        assert!(gate(
            "きょうははれ",
            "",
            &[c0.clone(), make(&[("きょうは", "今日は", 2000)], 6900)]
        ));
        assert!(!gate(
            "きょうははれ",
            "",
            &[c0.clone(), make(&[("きょうは", "今日は", 2000)], 6899)]
        ));
        let short = make(&[("あめ", "雨", 2000)], 3500);
        assert!(!gate(
            "あめ",
            "",
            &[short.clone(), make(&[("あめ", "飴", 3000)], 4399)]
        ));
        assert!(gate(
            "あめ",
            "",
            &[short.clone(), make(&[("あめ", "飴", 3000)], 4400)]
        ));
        // 10..=15 chars require delta >= 1400.
        let med_reading = "あ".repeat(10);
        let med0 = make(&[(&med_reading, "あ", 2000)], 6000);
        assert!(!gate(
            &med_reading,
            "",
            &[med0.clone(), make(&[(&med_reading, "い", 3000)], 7399)]
        ));
        assert!(gate(
            &med_reading,
            "",
            &[med0.clone(), make(&[(&med_reading, "い", 3000)], 7400)]
        ));
        // >= 16 chars require delta >= 1800.
        let long_reading = "あ".repeat(16);
        let long0 = make(&[(&long_reading, "あ", 2000)], 10_000);
        assert!(!gate(
            &long_reading,
            "",
            &[long0.clone(), make(&[(&long_reading, "い", 3000)], 11_799)]
        ));
        assert!(gate(
            &long_reading,
            "",
            &[long0.clone(), make(&[(&long_reading, "い", 3000)], 11_800)]
        ));
        // Mid-sentence left context never skips even with large delta.
        assert!(!gate(
            "きょうははれ",
            "日本語の",
            &[c0.clone(), make(&[("きょうは", "今日は", 2000)], 9000)]
        ));
        // Unhealthy top-1 candidates never skip.
        let rare = make(&[("いっぴょう", "一瓢", 7000)], 8000);
        assert!(!gate(
            "いっぴょう",
            "",
            &[rare, make(&[("いっぴょう", "一票", 9000)], 11_000)]
        ));
        let high_total = make(&[("きったん", "切ったん", 3000)], 7601);
        assert!(!gate(
            "きったん",
            "",
            &[high_total, make(&[("きったん", "契丹", 5000)], 10_601)]
        ));
        let synth_digit = make(&[("もう", "もう", 2000), ("ご", "5", 2000)], 5000);
        assert!(!gate(
            "もうご",
            "",
            &[synth_digit, make(&[("もうご", "網語", 4000)], 8000)]
        ));
    }

    #[test]
    fn constrained_continuation_recovers_on_reading_path_after_divergence() {
        let mut dict_bytes = Vec::new();
        let entry = |reading: &str, surface: &str, cost: i16| sweet_engine::dict::SourceEntry {
            reading: reading.to_owned(),
            lid: 0,
            rid: 0,
            cost,
            surface: surface.to_owned(),
        };
        let entries = vec![
            entry("きょうは", "今日は", 2000),
            entry("はし", "橋", 2000),
            entry("はし", "箸", 2100),
            entry("を", "を", 1000),
            entry("わたる", "渡る", 2000),
        ];
        sweet_engine::dict::build(
            &mut dict_bytes,
            entries,
            &["名詞,一般,*,*,*,*,*".into()],
            &[0i16],
        )
        .unwrap();
        let tmp = std::env::temp_dir().join(format!(
            "sweet-zenz-constrained-test-{}-{}.dict",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&tmp, &dict_bytes).unwrap();
        let dict = Dictionary::open(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        let conv = Converter::new(dict);
        let automaton = conv
            .spell_automaton("きょうははしをわたる", "川にかかる")
            .expect("spell automaton");
        let mut st = automaton.initial_state().expect("initial state");
        let mut next = sweet_engine::SpellState::default();
        for piece in ["今日は", "橋", "を", "渡る"] {
            assert!(automaton.advance(&st, piece.as_bytes(), &mut next));
            std::mem::swap(&mut st, &mut next);
        }
        assert!(st.can_finish());
        assert!(!automaton.advance(&st, "雨".as_bytes(), &mut next));

        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/zenz-v3.1-xsmall.swz"
        );
        let Ok(z) = Zenz::load(path) else { return };
        let prompt = Zenz::prompt("きょうははしをわたる", "川にかかる");
        let prompt_ids = z.encode_prompt(&prompt);
        let mut raw_ids = z.tokenizer.encode("今日は");
        raw_ids.extend(z.tokenizer.encode("雨"));
        let (surface, score) = z
            .decode_constrained_from_divergence(
                &prompt_ids,
                &raw_ids,
                &[],
                &automaton,
                f32::NEG_INFINITY,
                32,
                "きょうははしをわたる".chars().count(),
            )
            .expect("constrained continuation should recover an on-reading conversion");
        {
            let guard = z.prefix_cache.lock().unwrap();
            assert_eq!(guard.as_ref().unwrap().tokens, prompt_ids);
        }
        let mut check_st = automaton.initial_state().unwrap();
        assert!(automaton.advance(&check_st, surface.as_bytes(), &mut next));
        std::mem::swap(&mut check_st, &mut next);
        assert!(check_st.can_finish(), "unexpected surface {surface:?}");
        assert!(matches!(
            surface.as_str(),
            "今日は橋を渡る" | "今日は箸を渡る"
        ));
        let want = z.score(&prompt, std::slice::from_ref(&surface))[0];
        assert!(
            (score - want).abs() < 1e-3,
            "score={score} vs want={want} for {surface}"
        );
    }

    #[test]
    fn recombine_winning_spans_merges_two_disjoint_edits() {
        use sweet_engine::{Conversion, Segment, Word};
        let make = |pairs: &[(&str, &str)]| Conversion {
            segments: vec![Segment {
                reading: pairs.iter().map(|(r, _)| *r).collect(),
                surface: pairs.iter().map(|(_, s)| *s).collect(),
                words: pairs
                    .iter()
                    .map(|&(r, s)| Word {
                        reading: r.into(),
                        surface: s.into(),
                        lid: 0,
                        rid: 0,
                        cost: 1000,
                        learned: false,
                        user: false,
                    })
                    .collect(),
            }],
            cost: 4000,
        };
        let cands = [
            make(&[
                ("こうざ", "講座"),
                ("を", "を"),
                ("かいせつ", "解説"),
                ("する", "する"),
            ]),
            make(&[
                ("こうざ", "口座"),
                ("を", "を"),
                ("かいせつ", "解説"),
                ("する", "する"),
            ]),
            make(&[
                ("こうざ", "講座"),
                ("を", "を"),
                ("かいせつ", "開設"),
                ("する", "する"),
            ]),
        ];
        let surfaces: Vec<String> = cands.iter().map(Conversion::surface).collect();
        let joined = super::recombine_winning_spans(
            &cands[0],
            &[0, 1, 2],
            &cands,
            &surfaces,
            &[-3.0, -1.5, -1.2],
            0.2,
        )
        .expect("expected disjoint edits to recombine");
        let text: String = joined.iter().map(|w| w.surface.as_str()).collect();
        assert_eq!(text, "口座を開設する");
    }

    #[test]
    fn penalized_ranks_rescue_valid_runner_up_over_rejected_favorite() {
        // Base rank 0.0; favorite #1 has raw +1.2 with a +1.5 surcharge -> -0.3 (rejected);
        // runner-up #2 has raw +1.1 with 0.0 surcharge -> +1.1 (clears base_override 1.0).
        let raw_ranks = [0.0f32, 1.2, 1.1];
        let surcharges = [0.0f32, 1.5, 0.0];
        let base_override = 1.0f32;
        let penalized: Vec<f32> = raw_ranks
            .iter()
            .zip(surcharges)
            .map(|(&r, s)| r - s)
            .collect();
        let best = (0..penalized.len())
            .max_by(|&a, &b| penalized[a].total_cmp(&penalized[b]))
            .unwrap();
        assert_eq!(best, 2);
        assert!(penalized[best] >= raw_ranks[0] + base_override);
    }
}
