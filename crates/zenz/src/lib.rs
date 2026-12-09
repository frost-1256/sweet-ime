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
/// Left context is limited to its last N characters.
pub const MAX_CONTEXT_CHARS: usize = 16;

struct PrefixCache {
    tokens: Vec<u32>,
    kv: KvCache,
    /// Greedy next token `(token, log_prob)` predicted from `tokens.last()`
    /// when `tokens` ends at a complete prompt (including `OUTPUT_TAG`).
    next_greedy: Option<(u32, f32)>,
    /// Candidate `(tokens_without_eos, exact_abs_score)` already proven during
    /// `score_tokens` to equal the model's exact greedy output (followed by EOS).
    greedy_match: Option<(Vec<u32>, f32)>,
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
    /// Multi-token encodings of the zenz prompt tags (`\u{EE00}..=\u{EE02}`)
    /// so degenerate generation that loops back into prompt tags stops at once.
    tag_seqs: [Vec<u32>; 3],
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

    fn load_with_cache(path: impl AsRef<Path>, cache: Option<&Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let (mut model, vocab, merges) = if path.is_file() {
            let mut magic = [0u8; 4];
            let is_gguf = std::fs::File::open(path)
                .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut magic))
                .is_ok()
                && &magic == b"GGUF";
            if is_gguf {
                Model::load_gguf(path)?
            } else {
                Model::load_packed(path, cache)?
            }
        } else {
            (
                Model::load(path)?,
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
        let line = active_line(left_context);
        let mut p =
            String::with_capacity(reading.len() + line.len().min(MAX_CONTEXT_CHARS * 3) + 12);
        if !line.is_empty() {
            let ctx = normalize(line);
            let start = ctx
                .char_indices()
                .rev()
                .nth(MAX_CONTEXT_CHARS - 1)
                .map_or(0, |(i, _)| i);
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
        let (out, _, _, _) = kernels::pool().install(|| {
            model::in_pool_with(cancel, || {
                self.generate_tokens_scored(
                    ids,
                    max_tokens,
                    draft_ids,
                    &[],
                    false,
                    None,
                    None,
                    None,
                )
            })
        });
        self.tokenizer.decode(&out)
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_with_draft_tokens_scored(
        &self,
        ids: &[u32],
        max_tokens: usize,
        draft_ids: &[u32],
        alt_drafts: &[Vec<u32>],
        known_draft_score: Option<f32>,
        min_margin: Option<f32>,
        max_chars: Option<usize>,
    ) -> (
        Vec<u32>,
        Option<f32>,
        Option<f32>,
        Option<PruneReason>,
        String,
    ) {
        let cancel = sweet_engine::cancel::current();
        let (out, score, draft_score, pruned) = kernels::pool().install(|| {
            model::in_pool_with(cancel, || {
                self.generate_tokens_scored(
                    ids,
                    max_tokens,
                    draft_ids,
                    alt_drafts,
                    true,
                    known_draft_score,
                    min_margin,
                    max_chars,
                )
            })
        });
        let text = if pruned.is_some() {
            String::new()
        } else {
            self.tokenizer.decode(&out)
        };
        (out, score, draft_score, pruned, text)
    }

    #[allow(clippy::too_many_arguments)]
    fn generate_tokens_scored(
        &self,
        ids: &[u32],
        max_tokens: usize,
        draft_ids: &[u32],
        alt_drafts: &[Vec<u32>],
        track_score: bool,
        known_draft_score: Option<f32>,
        min_margin: Option<f32>,
        max_chars: Option<usize>,
    ) -> (Vec<u32>, Option<f32>, Option<f32>, Option<PruneReason>) {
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
        let mut hit_eos = false;
        let mut pruned: Option<PruneReason> = None;
        // Active draft slice and cursor position within it.
        let mut cur_draft: &[u32] = draft_ids;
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
        let (cache, reuse, cached_first) = match cached {
            Some(mut entry) if entry.tokens == ids && entry.kv.len() == ids.len() => {
                if let Some(fg) = entry.next_greedy {
                    (entry.kv, ids.len(), Some(fg))
                } else {
                    let reuse = ids.len().saturating_sub(1);
                    entry.kv.truncate(reuse);
                    (entry.kv, reuse, None)
                }
            }
            Some(mut entry) => {
                let common = entry
                    .tokens
                    .iter()
                    .zip(&ids[..ids.len().saturating_sub(1)])
                    .take_while(|(a, b)| a == b)
                    .count();
                entry.kv.truncate(common);
                (entry.kv, common, None)
            }
            None => (self.model.new_cache(), 0, None),
        };
        let mut cache = cache;
        let (first_next, first_next_lp, mut next, mut next_lp, prefill_done) =
            if let Some((t, lp)) = cached_first {
                (t, lp, t, lp, false)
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
                let (fn_tok, fn_lp, kept, spec_score, spec_eos, cont, cont_lp, full_draft_lp) =
                    self.model
                        .forward_with_from(&combined, &mut cache, tail_p - 1, |rows| {
                            let (first_tok, first_mx, first_ls) = greedy_with_norm(&rows[..v]);
                            let first_lp = -first_ls;
                            let n = spec.len();
                            let mut sc = 0.0f32;
                            let mut mismatch: Option<(usize, f32, u32, f32, f32, f32)> = None;
                            if first_tok != spec[0] {
                                mismatch = Some((0, 0.0, first_tok, first_lp, first_mx, first_ls));
                            } else {
                                sc = first_lp;
                                if spec[0] == eos {
                                    return (first_tok, first_lp, 1, sc, true, eos, 0.0, None);
                                }
                                for (i, &token) in spec.iter().enumerate().skip(1) {
                                    let row = &rows[i * v..(i + 1) * v];
                                    let (predicted, mx, ls) = greedy_with_norm(row);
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
                            let full_draft_lp = if score_full_draft {
                                let matched = mismatch.map_or(n, |(i, _, _, _, _, _)| i);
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
                                Some(dsc)
                            } else {
                                None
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
                                );
                            }
                            if spec[n - 1] == eos {
                                (first_tok, first_lp, n, sc, true, eos, 0.0, full_draft_lp)
                            } else if n == max_tokens {
                                (first_tok, first_lp, n, sc, false, eos, 0.0, full_draft_lp)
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
                                )
                            }
                        });
                if full_draft_lp.is_some() {
                    draft_score = full_draft_lp;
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
        // generation can never beat the draft by `min_margin`.
        let mut score_floor = draft_score.zip(min_margin).map(|(ds, m)| ds + m - 0.01);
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
            let search_lo = at.min(cur_draft.len());
            let search_hi = cur_draft.len().min(at.max(out.len()) + 12);
            let spec: &[u32] = if cur_draft.get(at) == Some(&next) {
                &cur_draft[at..cur_draft.len().min(at + rem)]
            } else if let Some((alt, pos)) = std::iter::once(draft_ids)
                .filter(|d| !std::ptr::eq(d.as_ptr(), cur_draft.as_ptr()))
                .chain(alt_drafts.iter().map(Vec::as_slice))
                .find_map(|alt| {
                    // Multi-draft switch: if an alternative lattice candidate
                    // (or the original primary draft) has `(prev, next)` near
                    // the current output position, switch drafts and verify the
                    // rest in one batch pass.
                    if let Some(&prev) = out.last() {
                        let lo = out.len().saturating_sub(4).min(alt.len());
                        let hi = (out.len() + 6).min(alt.len());
                        if lo + 1 < hi
                            && let Some(i) = alt[lo..hi]
                                .windows(2)
                                .position(|w| w[0] == prev && w[1] == next)
                        {
                            return Some((alt, lo + i + 1));
                        }
                        None
                    } else {
                        (alt.first() == Some(&next)).then_some((alt, 0))
                    }
                })
            {
                cur_draft = alt;
                at = pos;
                &cur_draft[at..cur_draft.len().min(at + rem)]
            } else if let Some(pos) = out.last().copied().and_then(|prev| {
                let hi = cur_draft.len().min(at.max(out.len()) + 24);
                if search_lo + 1 >= hi {
                    return None;
                }
                cur_draft[search_lo..hi]
                    .windows(2)
                    .position(|w| w[0] == prev && w[1] == next)
                    .map(|i| search_lo + i + 1)
            }) {
                at = pos;
                &cur_draft[at..cur_draft.len().min(at + rem)]
            } else if let Some(i) = cur_draft[search_lo..search_hi]
                .iter()
                .position(|&t| t == next)
            {
                at = search_lo + i;
                &cur_draft[at..cur_draft.len().min(at + rem)]
            } else {
                out.push(next);
                out_chars += tok_chars(next);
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
                && std::ptr::eq(cur_draft.as_ptr(), draft_ids.as_ptr())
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
            if done {
                break;
            }
        }
        // A cancelled pass leaves the cache incomplete; under memory pressure,
        // release the KV cache instead of keeping it resident.
        if sweet_engine::system_load::state().high_memory {
            *self.prefix_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
        } else if prompt_cache_len > 0 && cache.len() >= prompt_cache_len && !cancelled() {
            cache.truncate(prompt_cache_len);
            cache.trim_to(64 * self.model.cfg.n_embd);
            *self.prefix_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(PrefixCache {
                tokens: ids[..prompt_cache_len].to_vec(),
                kv: cache,
                next_greedy: track_score.then_some((first_next, first_next_lp)),
                greedy_match: None,
                cand_scores: Vec::new(),
            });
        }
        let score =
            (track_score && hit_eos && pruned.is_none() && !cancelled()).then_some(total_score);
        let draft_score = (!cancelled()).then_some(draft_score).flatten();
        (out, score, draft_score, pruned)
    }

    /// Looks up any cached greedy-output proof and cached exact candidate score
    /// for `draft_ids` produced by a preceding `score_tokens` on `prompt_ids`.
    fn cached_greedy_and_draft(
        &self,
        prompt_ids: &[u32],
        draft_ids: &[u32],
        max_tokens: usize,
    ) -> (Option<(Vec<u32>, f32)>, Option<f32>) {
        let guard = self.prefix_cache.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.as_ref() else {
            return (None, None);
        };
        if entry.tokens != prompt_ids {
            return (None, None);
        }
        let gm = entry
            .greedy_match
            .as_ref()
            .filter(|(toks, _)| toks.len() < max_tokens)
            .cloned();
        let ds = entry
            .cand_scores
            .iter()
            .find(|(toks, _)| toks.as_slice() == draft_ids)
            .map(|(_, sc)| *sc);
        (gm, ds)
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
        mut ids: Vec<u32>,
        toks: &[Vec<u32>],
        relative: bool,
        check_greedy: bool,
    ) -> Vec<f32> {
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
            return vec![f32::NEG_INFINITY; toks.len()];
        }
        // Cache the full prompt including `OUTPUT_TAG` so an immediate
        // follow-up `generate` on the same prompt reuses all prompt KV states
        // and the first greedy prediction.
        let cacheable_len = prompt_len;
        let max_reuse_prefix = if check_greedy {
            prompt_len.saturating_sub(1)
        } else {
            p - 1
        };
        let cached = self
            .prefix_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let (mut cache, reuse) = match cached {
            Some(mut entry) => {
                let common = entry
                    .tokens
                    .iter()
                    .zip(&ids[..max_reuse_prefix])
                    .take_while(|(a, b)| a == b)
                    .count();
                entry.kv.truncate(common);
                (entry.kv, common)
            }
            None => (self.model.new_cache(), 0),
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
        let mut ends: Vec<Option<usize>> = Vec::with_capacity(toks.len());
        for t in toks {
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
            ends.push(cur);
        }
        let save_kv_prefix = cacheable_len.saturating_sub(reuse);
        let v = self.model.cfg.vocab_size;
        let eos = self.tokenizer.eos as usize;
        let prompt_last_node = (prompt_len - 1).saturating_sub(reuse);
        // Logits are normally only needed from the last shared/prompt token on.
        // When `check_greedy` is set, also include `OUTPUT_TAG` and the shared
        // prefix so we can check whether any candidate is already the model's
        // exact greedy output (eliminating a follow-up `generate` pass).
        let from = if check_greedy {
            prompt_last_node
        } else {
            tail_p - 1
        };
        let capture_first_greedy = check_greedy || (shared == 0 && p == prompt_len);
        let (scores, next_greedy, greedy_match, cand_scores) =
            self.model.forward_tree_caching_with(
                &nodes,
                &parents,
                &mut cache,
                save_kv_prefix,
                from,
                |logits| {
                    let row = |i: usize| -> &[f32] { &logits[(i - from) * v..(i - from + 1) * v] };
                    // A branch can score several child tokens and EOS from the same logits.
                    let normalizers: Vec<_> = if logits.len() >= 4 * v {
                        use rayon::prelude::*;
                        logits
                            .par_chunks_exact(v)
                            .map(model::log_normalizer)
                            .collect()
                    } else {
                        logits.chunks_exact(v).map(model::log_normalizer).collect()
                    };
                    let first_greedy = if capture_first_greedy
                        && prompt_last_node >= from
                        && !normalizers.is_empty()
                    {
                        let first_row = row(prompt_last_node);
                        let (tok, _) = model::argmax_with_max(first_row);
                        let (mx, log_sum) = normalizers[prompt_last_node - from];
                        Some((tok as u32, first_row[tok] - mx - log_sum))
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
                    let scores: Vec<f32> = ends
                        .iter()
                        .map(|&end| {
                            let end = end.expect("non-empty prompt");
                            cum[end] + log_prob(end, eos)
                        })
                        .collect();
                    // When `check_greedy` is set, compute the shared prefix log-prob
                    // so we have exact absolute scores for every candidate, and check
                    // if any candidate path matches greedy decoding at every step
                    // (including trailing EOS) in O(1) per node.
                    let (greedy_match, cand_scores) = if check_greedy && !normalizers.is_empty() {
                        let mut shared_lp = 0.0f32;
                        for step in 0..shared {
                            let par = prompt_last_node + step;
                            let tok = nodes[par + 1] as usize;
                            shared_lp += log_prob(par, tok);
                        }
                        let cand_scores: Vec<(Vec<u32>, f32)> = toks
                            .iter()
                            .zip(&scores)
                            .map(|(t, &sc)| (t.clone(), sc + shared_lp))
                            .collect();
                        let is_strict_argmax = |node_idx: usize, tok: usize| -> bool {
                            let r = row(node_idx);
                            let mx = normalizers[node_idx - from].0;
                            r[tok] == mx && r[..tok].iter().all(|&x| x < mx)
                        };
                        // First verify the shared prefix (if any) from OUTPUT_TAG.
                        let mut shared_ok = true;
                        for step in 0..shared {
                            let par = prompt_last_node + step;
                            let tok = nodes[par + 1] as usize;
                            if tok == eos || !is_strict_argmax(par, tok) {
                                shared_ok = false;
                                break;
                            }
                        }
                        let greedy_match = if shared_ok {
                            let mut node_ok = vec![false; nodes.len()];
                            node_ok[tail_p - 1] = true;
                            for i in tail_p..nodes.len() {
                                let par = parents[i].expect("candidate nodes have a parent");
                                if node_ok[par] {
                                    let tok = nodes[i] as usize;
                                    if tok != eos && is_strict_argmax(par, tok) {
                                        node_ok[i] = true;
                                    }
                                }
                            }
                            ends.iter().enumerate().find_map(|(ci, &end)| {
                                let end = end?;
                                (node_ok[end] && is_strict_argmax(end, eos))
                                    .then(|| (toks[ci].clone(), scores[ci] + shared_lp))
                            })
                        } else {
                            None
                        };
                        (greedy_match, cand_scores)
                    } else {
                        (None, Vec::new())
                    };
                    (scores, first_greedy, greedy_match, cand_scores)
                },
            );
        if sweet_engine::system_load::state().high_memory {
            *self.prefix_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
        } else if !cache.is_empty() && !sweet_engine::cancel::is_cancelled() {
            let cached_len = cache.len().min(prompt_len);
            cache.truncate(cached_len);
            cache.trim_to(64 * self.model.cfg.n_embd);
            *self.prefix_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(PrefixCache {
                tokens: ids[..cached_len].to_vec(),
                kv: cache,
                next_greedy: (cached_len == prompt_len).then_some(next_greedy).flatten(),
                greedy_match: (cached_len == prompt_len).then_some(greedy_match).flatten(),
                cand_scores: if cached_len == prompt_len {
                    cand_scores
                } else {
                    Vec::new()
                },
            });
        }
        scores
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
                (model::Arch::Gpt2, 12, 768, 6000) => (0.35, 0.20, 0.40, 0.25, 0.25),
                (model::Arch::Gpt2, 6, 512, 6000) => (0.80, 1.00, 3.0, 3.0, 2.0),
                (model::Arch::Llama, _, e, _) if e <= 512 => (0.70, 0.35, 3.0, 3.0, 2.0),
                _ => (0.35, 0.20, 0.40, 0.25, 0.25),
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
        }
    }

    fn choose_inner(
        &self,
        reading: &str,
        left_context: &str,
        cands: &[sweet_engine::Conversion],
        allow_check_greedy: bool,
    ) -> Option<usize> {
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
        let cost_window = if active_line(left_context).trim().is_empty() {
            2000
        } else {
            3200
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
            return eligible.first().copied();
        }
        let reading_chars = reading.chars().count();
        let prompt = Zenz::prompt(reading, left_context);
        let mut surfaces: Vec<String> = eligible.iter().map(|&i| cands[i].surface()).collect();
        // On fallback scoring of long sentences, keep the candidate trie
        // bounded so early-branching candidates cannot blow up into a 500+
        // node pass, while still admitting later candidates that share a long
        // prefix and add only a few suffix nodes.
        if !allow_check_greedy && reading_chars >= 48 && eligible.len() > 2 {
            const MAX_FALLBACK_TRIE_NODES: usize = 180;
            let mut children: tokenizer::PairMap<(u32, u32), usize> = Default::default();
            let mut next_node = 1usize;
            let mut kept_eligible = Vec::with_capacity(eligible.len());
            let mut kept_surfaces = Vec::with_capacity(surfaces.len());
            let mut toks_buf = Vec::new();
            let mut parts_buf = Vec::new();
            for (idx, (&cand_i, surface)) in eligible.iter().zip(surfaces.iter()).enumerate() {
                toks_buf.clear();
                let norm = normalize(surface);
                self.zenz
                    .tokenizer
                    .encode_into(&norm, &mut toks_buf, &mut parts_buf);
                // Count marginal new trie nodes this candidate would add.
                let mut cur = 0u32;
                let mut added = 0usize;
                for &tok in &toks_buf {
                    if let Some(&child) = children.get(&(cur, tok)) {
                        cur = child as u32;
                    } else {
                        added += 1;
                        cur = u32::MAX;
                    }
                }
                let current_nodes = next_node - 1;
                if idx < 2 || current_nodes + added <= MAX_FALLBACK_TRIE_NODES {
                    let mut cur = 0u32;
                    for &tok in &toks_buf {
                        let next = *children.entry((cur, tok)).or_insert_with(|| {
                            let id = next_node;
                            next_node += 1;
                            id
                        });
                        cur = next as u32;
                    }
                    kept_eligible.push(cand_i);
                    kept_surfaces.push(surface.clone());
                }
            }
            eligible = kept_eligible;
            surfaces = kept_surfaces;
        }
        let check_greedy = allow_check_greedy
            && (self.generate_min_chars..=self.generate_max_chars).contains(&reading_chars)
            && !reading
                .bytes()
                .any(|b| b.is_ascii_alphabetic() || b.is_ascii_digit())
            && repeated.is_none();
        let scores = self
            .zenz
            .score_candidates_opt(&prompt, &surfaces, true, check_greedy);
        if sweet_engine::cancel::is_cancelled() {
            return None;
        }
        // Repeated readings can make the model copy the first spelling even
        // where another word is plausible. Keep the original as an option, and
        // reduce lattice cost weight so the lattice's repetition bias does not
        // override distinct homophones.
        let mid_sentence = is_mid_sentence(left_context);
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
        let best = (0..eligible.len()).max_by(|&a, &b| ranks[a].total_cmp(&ranks[b]))?;
        // When continuing mid-sentence or converting a long multi-clause
        // sentence, let zenz break ties without requiring an extra margin.
        let mut effective_override = self.effective_override(reading_chars, mid_sentence);
        // When the model's favorite only respells the lattice result, the
        // lattice's words are right. Keep them rather than falling back to a
        // lower candidate that changes other words.
        if best != 0 && respells(&surfaces[0], &surfaces[best]) {
            effective_override += self.script_margin;
        }
        if best != 0 && ranks[best] < ranks[0] + effective_override {
            return Some(eligible[0]);
        }
        Some(eligible[best])
    }

    fn effective_mix(&self, reading_chars: usize, mid_sentence: bool) -> f32 {
        if mid_sentence {
            self.mix.min(0.20)
        } else if reading_chars <= 3 {
            self.mix.max(0.85)
        } else {
            self.mix
        }
    }

    fn effective_override(&self, _reading_chars: usize, mid_sentence: bool) -> f32 {
        if mid_sentence {
            0.0
        } else {
            self.override_margin
        }
    }

    fn effective_spelled_margin(&self, _reading_chars: usize) -> f32 {
        self.generate_spelled_margin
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

/// Whether `other` differs from `lattice` only by writing some kana in the
/// other script (ヤバい and やばい, ホント and ほんと).
fn respells(lattice: &str, other: &str) -> bool {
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

/// Readings shorter than this, in characters, rarely hold more than one
/// ambiguous span.
const SHORT_READING_CHARS: usize = 16;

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

fn is_protected_word(w: &sweet_engine::Word) -> bool {
    protected_spellings().contains(&(w.reading.as_str(), w.surface.as_str()))
        || sweet_engine::english::is_spelling(&w.reading, &w.surface)
}

/// Whether `left_context` continues the same sentence on the current line
/// (non-empty after the last line break and not ending with sentence-ending
/// punctuation).
fn is_mid_sentence(left_context: &str) -> bool {
    let trimmed = active_line(left_context).trim_end();
    !trimmed.is_empty() && !trimmed.ends_with(['。', '．', '！', '？', '.', '!', '?'])
}

impl sweet_engine::Reranker for ZenzReranker {
    fn candidates(&self) -> usize {
        self.n
    }

    fn release_memory(&self) {
        self.zenz.release_memory();
    }

    fn candidates_for(&self, reading: &str, left_context: &str) -> usize {
        // Longer readings can have several independent ambiguous spans.
        const LONG_READING_CHARS: usize = 16;
        const VERY_LONG_READING_CHARS: usize = 24;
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

    fn fast_candidates_for(&self, reading: &str, _left_context: &str) -> Option<usize> {
        let chars = reading.chars().count();
        (self.generate_min_chars..=self.generate_max_chars)
            .contains(&chars)
            .then_some(self.n.min(8))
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
        const LONG_READING_CHARS: usize = 24;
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
        let prompt = Zenz::prompt(reading, left_context);
        let max_tokens = (reading_chars * 2).clamp(16, 80.max(reading_chars + 16));
        let prompt_ids = self.zenz.encode_prompt(&prompt);
        if prompt_ids.is_empty() {
            return None;
        }
        let generate_margin = if reading_chars >= LONG_READING_CHARS {
            self.generate_margin_long
        } else {
            self.generate_margin
        };
        let spelled_margin = self.effective_spelled_margin(reading_chars);
        let min_margin = generate_margin.min(spelled_margin);
        let draft_ids = self.zenz.tokenizer.encode(&normalize(&best_surface));
        // If `choose()` just proved that the model's exact greedy output for
        // this prompt is one of the scored candidates, reuse that result and
        // its exact score directly without running any generation forward pass.
        let (cached_gm, cached_draft_score) =
            self.zenz
                .cached_greedy_and_draft(&prompt_ids, &draft_ids, max_tokens);
        let (raw_ids, raw_score, draft_score, decoded) = if let Some((gm_ids, gm_score)) = cached_gm
        {
            let decoded = self.zenz.tokenizer.decode(&gm_ids);
            (gm_ids, Some(gm_score), cached_draft_score, decoded)
        } else {
            let (raw_ids, raw_score, ds, pruned, decoded) =
                self.zenz.decode_with_draft_tokens_scored(
                    &prompt_ids,
                    max_tokens,
                    &draft_ids,
                    &[],
                    cached_draft_score,
                    Some(min_margin),
                    Some(reading_chars + 2),
                );
            if pruned.is_some() {
                return None;
            }
            (raw_ids, raw_score, ds.or(cached_draft_score), decoded)
        };
        let generated = unify_digit_width(decoded.trim());
        if sweet_engine::cancel::is_cancelled() {
            return None;
        }
        if generated.is_empty()
            || generated == best_surface
            || (has_ascii_or_digit && !preserves_ascii_alnum(reading, &generated))
            || !preserves_delimiters(reading, &generated)
            || invents_unknown_ascii(reading, &best_surface, &generated)
            || generated
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{EE00}'..='\u{EE02}'))
        {
            return None;
        }
        let gen_chars = generated.chars().count();
        if gen_chars < (reading_chars / 3).max(2) || gen_chars > reading_chars + 2 {
            return None;
        }
        // Guard against hallucination: every hiragana character in the
        // generated text must appear in `reading` in order.
        let mut r_iter = reading.chars();
        for ch in generated.chars() {
            if ('ぁ'..='ゖ').contains(&ch) && !r_iter.any(|rc| rc == ch) {
                return None;
            }
        }
        let generated_ids = self.zenz.tokenizer.encode(&normalize(&generated));
        let (best_score, generated_score) = if generated_ids == raw_ids
            && let Some(gen_score) = raw_score
        {
            let best_score = if let Some(ds) = draft_score {
                ds
            } else {
                let scores = self
                    .zenz
                    .score_tokens(prompt_ids, &[draft_ids], false, false);
                if sweet_engine::cancel::is_cancelled() {
                    return None;
                }
                let [best_score] = scores.as_slice() else {
                    return None;
                };
                *best_score
            };
            (best_score, gen_score)
        } else {
            let scores =
                self.zenz
                    .score_tokens(prompt_ids, &[draft_ids, generated_ids], true, false);
            if sweet_engine::cancel::is_cancelled() {
                return None;
            }
            let [best_score, generated_score] = scores.as_slice() else {
                return None;
            };
            (*best_score, *generated_score)
        };
        let (best_score, generated_score) = (&best_score, &generated_score);
        // Skip the lattice search if neither margin could accept this score.
        if *generated_score <= *best_score + min_margin {
            return None;
        }
        // When dictionary words spell the generated text, weigh it like a
        // lattice candidate against the best one. Otherwise accept it only
        // when the model strongly prefers it.
        let margin = match spelled_cost(&generated) {
            Some(cost) => {
                let mix = self.effective_mix(reading_chars, is_mid_sentence(left_context));
                (mix * (cost - best.cost) as f32 / 500.0).max(spelled_margin)
            }
            // A short reading has few ambiguous spans, and the dictionary
            // knows the readings of the kanji a correct conversion uses. Kanji
            // that no dictionary words spell, where the generation departs from
            // the best candidate, were read wrongly (忍娘 for おしむすめ).
            None if reading_chars < SHORT_READING_CHARS
                && changes_kanji(&best_surface, &generated) =>
            {
                return None;
            }
            None => generate_margin,
        };
        if *generated_score > *best_score + margin {
            Some(generated.into_owned())
        } else {
            None
        }
    }

    fn fast_decide(
        &self,
        reading: &str,
        left_context: &str,
        cands: &[sweet_engine::Conversion],
        spelled_cost: &dyn Fn(&str) -> Option<i32>,
    ) -> Option<sweet_engine::FastDecision> {
        use sweet_engine::FastDecision;

        const LONG_READING_CHARS: usize = 24;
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
        let best_surface = first.surface();
        let prompt = Zenz::prompt(reading, left_context);
        let prompt_ids = self.zenz.encode_prompt(&prompt);
        if prompt_ids.is_empty() {
            return None;
        }
        let max_tokens = (reading_chars * 2).clamp(16, 80.max(reading_chars + 16));
        let mid_sentence = is_mid_sentence(left_context);
        let effective_mix = self.effective_mix(reading_chars, mid_sentence);
        let effective_override = self.effective_override(reading_chars, mid_sentence);
        let spelled_margin = self.effective_spelled_margin(reading_chars);
        let generate_margin = if reading_chars >= LONG_READING_CHARS {
            self.generate_margin_long
        } else {
            self.generate_margin
        };
        let prune_margin = effective_override.min(generate_margin).min(spelled_margin);
        let cost_window = if active_line(left_context).trim().is_empty() {
            2000
        } else {
            3200
        };
        let draft_ids = self.zenz.tokenizer.encode(&normalize(&best_surface));
        let alt_drafts: Vec<Vec<u32>> = cands
            .iter()
            .skip(1)
            .take(11)
            .map(|c| self.zenz.tokenizer.encode(&normalize(&c.surface())))
            .collect();
        let (raw_ids, raw_score, draft_score, pruned, decoded) =
            self.zenz.decode_with_draft_tokens_scored(
                &prompt_ids,
                max_tokens,
                &draft_ids,
                &alt_drafts,
                None,
                Some(prune_margin),
                Some(reading_chars + 2),
            );
        if sweet_engine::cancel::is_cancelled() {
            return None;
        }
        match pruned {
            Some(PruneReason::ScoreFloor) => return Some(FastDecision::Pick(0)),
            Some(PruneReason::MaxChars | PruneReason::InvalidToken) => {
                return Some(FastDecision::FallbackChooseOnly);
            }
            None => {}
        }
        let generated = unify_digit_width(decoded.trim());
        if generated == best_surface {
            return Some(FastDecision::Pick(0));
        }
        if generated.is_empty()
            || !preserves_delimiters(reading, &generated)
            || invents_unknown_ascii(reading, &best_surface, &generated)
            || generated
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{EE00}'..='\u{EE02}'))
        {
            return Some(FastDecision::FallbackChooseOnly);
        }
        let gen_chars = generated.chars().count();
        if gen_chars < (reading_chars / 3).max(2) || gen_chars > reading_chars + 2 {
            return Some(FastDecision::FallbackChooseOnly);
        }
        // Guard against hallucination: every hiragana character in the
        // generated text must appear in `reading` in order.
        let mut r_iter = reading.chars();
        for ch in generated.chars() {
            if ('ぁ'..='ゖ').contains(&ch) && !r_iter.any(|rc| rc == ch) {
                return Some(FastDecision::FallbackChooseOnly);
            }
        }
        let generated_ids = self.zenz.tokenizer.encode(&normalize(&generated));
        let (best_score, generated_score) = if generated_ids == raw_ids
            && let Some(gen_score) = raw_score
            && let Some(ds) = draft_score
        {
            (ds, gen_score)
        } else {
            let scores =
                self.zenz
                    .score_tokens(prompt_ids, &[draft_ids, generated_ids], true, false);
            if sweet_engine::cancel::is_cancelled() {
                return None;
            }
            let [best_score, generated_score] = scores.as_slice() else {
                return Some(FastDecision::FallbackChooseOnly);
            };
            (*best_score, *generated_score)
        };
        let min_alt_cost_pen = cands
            .iter()
            .skip(1)
            .map(|c| effective_mix * (c.cost - first.cost).max(0) as f32 / 500.0)
            .reduce(f32::min)
            .unwrap_or(0.0);
        // If the greedy output is already one of the eligible lattice
        // candidates, apply the exact same ranking rule as `choose()`.
        if let Some(k) = cands
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, c)| c.surface() == generated.as_ref())
            .map(|(idx, _)| idx)
            && cands[k].cost <= first.cost.saturating_add(cost_window)
        {
            let cost_pen = effective_mix * (cands[k].cost - first.cost) as f32 / 500.0;
            let is_respell = respells(&best_surface, &generated);
            let mut req = effective_override;
            if is_respell {
                req += self.script_margin;
            }
            if generated_score - best_score >= cost_pen + req {
                return Some(FastDecision::Pick(k));
            }
            if is_respell || generated_score <= best_score + effective_override {
                return Some(FastDecision::Pick(0));
            }
            return Some(FastDecision::FallbackChooseOnly);
        }
        // Only emit novel (out-of-lattice) generations on readings with ASCII
        // or digits when every ASCII letter and digit is preserved intact.
        if has_ascii_or_digit && !preserves_ascii_alnum(reading, &generated) {
            return if generated_score <= best_score + effective_override + min_alt_cost_pen {
                Some(FastDecision::Pick(0))
            } else {
                Some(FastDecision::FallbackChooseOnly)
            };
        }
        // Otherwise apply `generate_spelled`'s acceptance rule.
        let min_gen_margin = generate_margin.min(spelled_margin);
        if generated_score <= best_score + min_gen_margin {
            return if generated_score <= best_score + effective_override + min_alt_cost_pen {
                Some(FastDecision::Pick(0))
            } else {
                Some(FastDecision::FallbackChooseOnly)
            };
        }
        let margin = match spelled_cost(&generated) {
            Some(cost) => (effective_mix * (cost - first.cost) as f32 / 500.0).max(spelled_margin),
            None if reading_chars < SHORT_READING_CHARS
                && changes_kanji(&best_surface, &generated) =>
            {
                return if generated_score <= best_score + effective_override + min_alt_cost_pen {
                    Some(FastDecision::Pick(0))
                } else {
                    Some(FastDecision::FallbackChooseOnly)
                };
            }
            None => generate_margin,
        };
        if generated_score > best_score + margin {
            Some(FastDecision::Generated(generated.into_owned()))
        } else if generated_score <= best_score + effective_override + min_alt_cost_pen {
            Some(FastDecision::Pick(0))
        } else {
            Some(FastDecision::FallbackChooseOnly)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Zenz, ZenzReranker, changes_kanji, is_mid_sentence, respells};
    use sweet_engine::{Converter, Dictionary, Reranker};

    #[test]
    fn mid_sentence_distinguishes_sentence_boundaries() {
        assert!(!is_mid_sentence(""));
        assert!(!is_mid_sentence("   "));
        assert!(!is_mid_sentence("今日は晴れです。"));
        assert!(!is_mid_sentence("本当ですか？ "));
        assert!(!is_mid_sentence("Hello!"));
        assert!(!is_mid_sentence("見出し\n"));
        assert!(!is_mid_sentence("見出し\r\n"));
        assert!(is_mid_sentence("見出し\n今日は"));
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
    fn respelling_kana_in_the_other_script_is_not_another_word() {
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
        // The first load quantizes, writes the cache and maps the model
        // again; the second maps the cache it wrote.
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
        let (_, _, _, pruned, multi) =
            zenz.decode_with_draft_tokens_scored(&prompt_ids, 24, &draft0, &alt, None, None, None);
        assert!(pruned.is_none());
        assert_eq!(multi, plain);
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
    }
}
