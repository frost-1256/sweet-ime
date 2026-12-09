//! Candidate selection and memoization for neural reranking.

use std::cell::RefCell;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Condvar, Mutex};

use super::{Conversion, Converter, Word};

/// Result of an optional combined rerank-and-generate fast path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FastDecision {
    /// Pick candidate `index` from `candidates` and skip `choose` / `generate_spelled`.
    Pick(usize),
    /// Use this generated surface directly and skip `choose` / `generate_spelled`.
    Generated(String),
    /// Generation already ran and did not yield a direct winner: fall back to
    /// `choose()`, and skip a redundant `generate_spelled()` if `choose()` keeps
    /// candidate 0.
    FallbackChooseOnly,
}

/// Picks the best whole-sentence candidate (e.g. with a neural LM).
pub trait Reranker: Send + Sync {
    /// How many lattice candidates to offer.
    fn candidates(&self) -> usize {
        5
    }
    /// Candidate count for a reading with the given left context.
    fn candidates_for(&self, _reading: &str, _left_context: &str) -> usize {
        self.candidates()
    }
    /// Whether to offer additional combinations of repeated homophones.
    fn repeated_homophones(&self) -> bool {
        false
    }
    /// Frees memory kept only to speed up the next request, such as cached
    /// prompt state. Called when the input method goes idle.
    fn release_memory(&self) {}
    /// Returns the index of the best candidate, or `None` to keep the
    /// lattice order.
    fn choose(&self, reading: &str, left_context: &str, candidates: &[Conversion])
    -> Option<usize>;
    /// Like [`Reranker::choose`], when the caller will not run
    /// [`Reranker::generate_spelled`] afterward (allows skipping greedy proofs).
    fn choose_without_generate(
        &self,
        reading: &str,
        left_context: &str,
        candidates: &[Conversion],
    ) -> Option<usize> {
        self.choose(reading, left_context, candidates)
    }
    /// Optional neural-generated conversion when the lattice candidates look
    /// uncertain (e.g. proper nouns or rare compounds outside the N-best pool).
    fn generate(&self, _reading: &str, _left_context: &str, _best: &Conversion) -> Option<String> {
        None
    }
    /// Like [`Reranker::generate`], with `spelled_cost` giving the lattice
    /// cost of a surface that dictionary words can spell for this reading
    /// (`None` when they cannot), so the generated text can be weighed like
    /// a lattice candidate.
    fn generate_spelled(
        &self,
        reading: &str,
        left_context: &str,
        best: &Conversion,
        _spelled_cost: &dyn Fn(&str) -> Option<i32>,
    ) -> Option<String> {
        self.generate(reading, left_context, best)
    }
    /// Optional candidate count for the initial lattice pool when
    /// [`Reranker::fast_decide`] is expected to handle this reading.
    fn fast_candidates_for(&self, _reading: &str, _left_context: &str) -> Option<usize> {
        None
    }
    /// Optional combined fast path that can select a candidate or generate a
    /// surface directly before falling back to [`Reranker::choose`] and
    /// [`Reranker::generate_spelled`].
    fn fast_decide(
        &self,
        _reading: &str,
        _left_context: &str,
        _candidates: &[Conversion],
        _spelled_cost: &dyn Fn(&str) -> Option<i32>,
    ) -> Option<FastDecision> {
        None
    }
}

/// How many lattice candidates per reranker slot `convert_best` draws its
/// diverse candidates from.
const RERANK_POOL: usize = 6;

/// Words of `c` as (reading start, reading end, surface), offsets in bytes.
fn spans(c: &Conversion) -> impl Iterator<Item = (usize, usize, &Word)> {
    c.segments
        .iter()
        .flat_map(|s| &s.words)
        .scan(0, |at, word| {
            let start = *at;
            *at += word.reading.len();
            Some((start, *at, word))
        })
}

fn word_spans(c: &Conversion) -> Vec<(usize, usize, &str)> {
    spans(c)
        .map(|(start, end, word)| (start, end, word.surface.as_str()))
        .collect()
}

fn has_surface(candidate: &Conversion, mut surface: &str) -> bool {
    for segment in &candidate.segments {
        let Some(rest) = surface.strip_prefix(segment.surface.as_str()) else {
            return false;
        };
        surface = rest;
    }
    surface.is_empty()
}

fn personal_spans(c: &Conversion) -> Vec<(usize, usize, &str)> {
    spans(c)
        .filter(|(_, _, word)| word.learned || word.user)
        .map(|(start, end, word)| (start, end, word.surface.as_str()))
        .collect()
}

fn keeps_personal_words(c: &Conversion, personal: &[(usize, usize, &str)]) -> bool {
    if personal.is_empty() {
        return true;
    }
    let words = word_spans(c);
    personal.iter().all(|span| words.contains(span))
}

/// Alternatives `convert_best` offers the reranker beyond its N-best.
const RERANK_EXTRA: usize = 2;

/// Maximum number of synthesized crossover candidates combining disjoint
/// single-region alternatives from `diverse`.
const RERANK_CROSSOVER: usize = 2;

/// Combines two candidates that each differ from `base` in disjoint byte
/// regions by taking `a`'s words in `ra`, `b`'s words in `rb`, and `base`'s
/// words everywhere else. Returns the combined words if the spans align on
/// word boundaries.
fn crossover_words(
    base: &Conversion,
    a: &Conversion,
    ra: (usize, usize),
    b: &Conversion,
    rb: (usize, usize),
) -> Option<Vec<Word>> {
    let (first_c, first_r, second_c, second_r) = if ra.1 <= rb.0 {
        (a, ra, b, rb)
    } else if rb.1 <= ra.0 {
        (b, rb, a, ra)
    } else {
        return None;
    };
    let slice_words = |c: &Conversion, from: usize, to: usize, out: &mut Vec<Word>| -> bool {
        if from == to {
            return true;
        }
        let mut pos = from;
        for (start, end, word) in spans(c) {
            if end <= from {
                continue;
            }
            if start >= to {
                break;
            }
            if start != pos || end > to {
                return false;
            }
            out.push(word.clone());
            pos = end;
        }
        pos == to
    };
    let total_len: usize = spans(base).last().map_or(0, |(_, end, _)| end);
    let mut words = Vec::new();
    if !slice_words(base, 0, first_r.0, &mut words)
        || !slice_words(first_c, first_r.0, first_r.1, &mut words)
        || !slice_words(base, first_r.1, second_r.0, &mut words)
        || !slice_words(second_c, second_r.0, second_r.1, &mut words)
        || !slice_words(base, second_r.1, total_len, &mut words)
    {
        return None;
    }
    Some(words)
}

/// Maximum number of alternatives for the same byte span placed in the primary
/// `n` reranker slots before deferring to other regions. When a reading has
/// only one ambiguous span, deferred candidates still fill the remaining slots.
const MAX_PER_REGION: usize = 4;

/// The reranker's candidates from the cost-ordered `pool`: up to `n` best
/// candidates without letting one ambiguous span monopolize all slots, then up
/// to [`RERANK_EXTRA`] cheapest alternatives for uncovered regions, plus up to
/// [`RERANK_CROSSOVER`] candidates that combine two disjoint single-region
/// alternatives (so multi-ambiguity sentences like 講座/口座 + 解説/開設 don't
/// drop the joint fix even when the combined path falls outside the N-best pool).
fn diverse(
    conv: &Converter,
    pool: &[Conversion],
    n: usize,
    boundaries: &[usize],
    bos_rid: u16,
) -> Vec<Conversion> {
    if pool.len() <= n {
        return pool.to_vec();
    }
    let best = word_spans(&pool[0]);
    let personal = personal_spans(&pool[0]);
    let region = |c: &Conversion| {
        let mut diff = spans(c)
            .map(|(start, end, word)| (start, end, word.surface.as_str()))
            .filter(|w| !best.contains(w));
        let first = diff.next()?;
        Some((first.0, diff.last().unwrap_or(first).1))
    };
    let (extra_limit, crossover_limit) = if n >= 16 {
        (RERANK_EXTRA * 2, RERANK_CROSSOVER * 2)
    } else {
        (RERANK_EXTRA, RERANK_CROSSOVER)
    };
    // Fill the primary `n` slots in cost order, deferring candidates beyond
    // `MAX_PER_REGION` for the same span so a single high-fanout homophone
    // cannot crowd out alternatives in another clause.
    let mut picked: Vec<usize> = Vec::with_capacity(n + extra_limit);
    picked.push(0);
    let mut deferred: Vec<usize> = Vec::new();
    let mut region_counts: Vec<((usize, usize), usize)> = Vec::new();
    let mut region_sources: Vec<(usize, (usize, usize))> = Vec::new();
    for (i, c) in pool.iter().enumerate().skip(1) {
        if picked.len() >= n {
            break;
        }
        let r = keeps_personal_words(c, &personal)
            .then(|| region(c))
            .flatten();
        if let Some(span) = r {
            if let Some((_, count)) = region_counts.iter_mut().find(|(s, _)| *s == span) {
                if *count >= MAX_PER_REGION {
                    deferred.push(i);
                    continue;
                }
                *count += 1;
            } else {
                region_counts.push((span, 1));
            }
            region_sources.push((i, span));
        }
        picked.push(i);
    }
    for i in deferred {
        if picked.len() >= n {
            break;
        }
        if keeps_personal_words(&pool[i], &personal)
            && let Some(span) = region(&pool[i])
        {
            region_sources.push((i, span));
        }
        picked.push(i);
    }
    for (i, c) in pool.iter().enumerate().skip(1) {
        if picked.len() >= n + extra_limit {
            break;
        }
        if picked.contains(&i) || !keeps_personal_words(c, &personal) {
            continue;
        }
        let Some(r) = region(c) else { continue };
        if !region_sources.iter().any(|&(_, (a, b))| r.0 < b && a < r.1) {
            region_sources.push((i, r));
            picked.push(i);
        }
    }
    let mut out: Vec<Conversion> = picked.iter().map(|&i| pool[i].clone()).collect();
    // Combine two disjoint single-region changes: prefer the exact pool entry
    // when present, otherwise synthesize the combined path directly so long
    // sentences with multiple ambiguities don't lose the joint fix.
    let mut added_crossovers = 0;
    'outer: for i in 0..region_sources.len() {
        for j in (i + 1)..region_sources.len() {
            if added_crossovers >= crossover_limit {
                break 'outer;
            }
            let (ia, ra) = region_sources[i];
            let (ib, rb) = region_sources[j];
            let Some(words) = crossover_words(&pool[0], &pool[ia], ra, &pool[ib], rb) else {
                continue;
            };
            let target: String = words.iter().map(|w| w.surface.as_str()).collect();
            if out.iter().any(|c| has_surface(c, &target)) {
                continue;
            }
            if let Some(found) = pool
                .iter()
                .enumerate()
                .skip(1)
                .find(|(idx, c)| {
                    !picked.contains(idx)
                        && keeps_personal_words(c, &personal)
                        && has_surface(c, &target)
                })
                .map(|(idx, _)| idx)
            {
                picked.push(found);
                out.push(pool[found].clone());
                added_crossovers += 1;
            } else {
                let mut cost = 0i32;
                let mut prev_rid = bos_rid;
                for w in &words {
                    cost = cost
                        .saturating_add(conv.dict.connection(prev_rid, w.lid))
                        .saturating_add(w.cost);
                    prev_rid = w.rid;
                }
                cost = cost.saturating_add(conv.dict.connection(prev_rid, 0));
                let segments = conv.segment(words, boundaries);
                let synthesized = Conversion { segments, cost };
                if keeps_personal_words(&synthesized, &personal)
                    && !out.iter().any(|c| has_surface(c, &target))
                {
                    out.push(synthesized);
                    added_crossovers += 1;
                }
            }
        }
    }
    out
}

fn homophone_pool(
    pool: &[Conversion],
    ordinary: &mut Vec<Conversion>,
    reading: &str,
    count: usize,
) {
    let personal = personal_spans(&pool[0]);
    let repetitions = pool[0].homophone_repetitions(reading, count).unwrap_or(0);
    let original: Vec<_> = ordinary.iter().map(Conversion::surface).collect();
    let mut combinations: Vec<_> = pool
        .iter()
        .filter_map(|candidate| {
            let repeats = candidate.homophone_repetitions(reading, count)?;
            ((repeats < repetitions || (repeats == 0 && repetitions == 0))
                && keeps_personal_words(candidate, &personal)
                && !original.contains(&candidate.surface()))
            .then_some((repeats, candidate))
        })
        .collect();
    combinations.sort_by_key(|(repeats, candidate)| (*repeats, candidate.cost));
    let limit = if count >= 3 { 12 } else { 6 };
    ordinary.extend(
        combinations
            .into_iter()
            .take(limit)
            .map(|(_, candidate)| candidate.clone()),
    );
}

/// Reranker key: (reading, left context, candidate surfaces, allow_generate).
type RerankKey = std::sync::Arc<(String, String, Vec<Conversion>, bool)>;

/// Fast-path reranker key: (reading, left context, candidate surfaces).
type FastKey = std::sync::Arc<(String, String, Vec<Conversion>)>;

/// Generation cache key: (reading, left context, best total cost, best words'
/// `(reading, surface, cost, learned, user)`).
type GenerateKey = std::sync::Arc<(String, String, i32, Vec<(String, String, i32, bool, bool)>)>;

#[derive(Default)]
pub(super) struct RerankState {
    decisions: Mutex<Decisions>,
    done: Condvar,
}

#[derive(Default)]
struct Decisions {
    /// Recent decisions, oldest first.
    cache: Vec<(RerankKey, Option<usize>)>,
    /// Runs in progress on some thread.
    running: Vec<RerankKey>,
    /// Recent generation outcomes (including `None`), oldest first.
    gen_cache: Vec<(GenerateKey, Option<String>)>,
    /// Generation runs in progress on some thread.
    gen_running: Vec<GenerateKey>,
    /// Recent combined fast-path decisions (including `None` fallbacks).
    fast_cache: Vec<(FastKey, Option<FastDecision>)>,
    /// Fast-path runs in progress on some thread.
    fast_running: Vec<FastKey>,
}

/// How long a conversion waits for another thread's identical reranker run
/// before running it itself.
const RERANK_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

const RERANK_CACHE: usize = 16;

impl Converter {
    pub fn with_reranker(mut self, r: Box<dyn Reranker>) -> Self {
        self.rerank = RerankState::default();
        self.reranker = Some(r);
        self
    }

    /// Whether neural reranking is available and enabled.
    pub fn has_reranker(&self) -> bool {
        self.reranker.is_some() && self.rerank_on.load(Relaxed)
    }

    /// Whether a reranker is loaded at all (regardless of the switch).
    pub fn reranker_loaded(&self) -> bool {
        self.reranker.is_some()
    }

    /// Frees the reranker's caches while the input method is idle, such as
    /// when the application loses focus. The next conversion is a little
    /// slower while it rebuilds them.
    pub fn release_memory(&self) {
        self.rerank.clear();
        if let Some(reranker) = &self.reranker {
            reranker.release_memory();
        }
    }

    /// Best conversion: lattice N-best refined by the reranker if present.
    /// The chosen candidate is first; the rest follow in lattice order.
    pub fn convert_best(
        &self,
        text: &str,
        boundaries: &[usize],
        left_context: &str,
    ) -> Vec<Conversion> {
        self.convert_best_while(text, boundaries, left_context, || true)
    }

    /// Stops obsolete background requests between conversion stages.
    pub(crate) fn convert_best_while(
        &self,
        text: &str,
        boundaries: &[usize],
        left_context: &str,
        still_needed: impl Fn() -> bool,
    ) -> Vec<Conversion> {
        let full_n = self
            .reranker
            .as_ref()
            .filter(|_| self.has_reranker())
            .map_or(1, |r| r.candidates_for(text, left_context).max(1));
        let fast_n = self
            .reranker
            .as_ref()
            .filter(|_| self.has_reranker() && boundaries.is_empty())
            .and_then(|r| r.fast_candidates_for(text, left_context))
            .map(|k| k.max(2).min(full_n))
            .filter(|&k| k <= full_n && super::extras::casual_phrases(text).next().is_none());
        let bos_rid = self.context_bos_state(left_context).0;
        let build_candidates = |target_n: usize, pool_mult: usize| {
            let normal = target_n * pool_mult;
            let expand = self
                .reranker
                .as_ref()
                .is_some_and(|r| r.repeated_homophones());
            let pool = self.convert_pool_in_context(text, boundaries, left_context, normal, expand);
            let mut candidates = diverse(
                self,
                &pool[..normal.min(pool.len())],
                target_n,
                boundaries,
                bos_rid,
            );
            if expand
                && let Some((reading, count)) =
                    pool.first().and_then(Conversion::repeated_kanji_reading)
            {
                homophone_pool(&pool, &mut candidates, reading, count);
            }
            candidates
        };
        let mut used_fast_pool = false;
        let mut res = if let Some(k) = fast_n {
            used_fast_pool = true;
            build_candidates(k, 3)
        } else if full_n > 1 {
            build_candidates(full_n, RERANK_POOL)
        } else {
            self.convert_pool_in_context(text, boundaries, left_context, 1, false)
        };
        if !still_needed() {
            return Vec::new();
        }
        if let Some(r) = self.reranker.as_ref().filter(|_| self.has_reranker()) {
            // After a version number, でたね is usually a release
            // announcement. Keep the lattice's release phrase when present.
            if super::release_phrase::follows_version(text, left_context)
                && res.first().is_some_and(|c| {
                    c.segments
                        .iter()
                        .flat_map(|segment| &segment.words)
                        .any(|word| {
                            word.reading == super::release_phrase::READING
                                && word.surface == super::release_phrase::SURFACE
                        })
                })
            {
                return res;
            }
            let mut skip_generate_if_unchanged = false;
            if boundaries.is_empty()
                && res.len() >= 2
                && personal_spans(&res[0]).is_empty()
                && super::extras::casual_phrases(text).next().is_none()
            {
                let spelled = RefCell::new(None);
                let decision = self.rerank.cached_fast_decide(
                    r.as_ref(),
                    text,
                    left_context,
                    &res,
                    &|surface| {
                        let conversion = self.spell_in_context(text, surface, left_context);
                        let cost = conversion.as_ref().map(|c| c.cost);
                        *spelled.borrow_mut() = Some((surface.to_owned(), conversion));
                        cost
                    },
                    !self.private_mode(),
                );
                if !still_needed() {
                    return Vec::new();
                }
                match decision {
                    Some(FastDecision::Pick(i))
                        if i < res.len()
                            && (i == 0
                                || !super::negative_adverb::lacks_negation(text, &res[i])) =>
                    {
                        let idx = if self.katakana_on.load(Relaxed) {
                            let key = english_key(&res[i]);
                            res.iter().position(|c| english_key(c) == key).unwrap_or(i)
                        } else {
                            i
                        };
                        if idx > 0 {
                            let c = res.remove(idx);
                            res.insert(0, c);
                        }
                        return res;
                    }
                    Some(FastDecision::Generated(surface)) => {
                        if let Some(i) = res.iter().position(|c| has_surface(c, &surface)) {
                            if i == 0 || !super::negative_adverb::lacks_negation(text, &res[i]) {
                                let idx = if self.katakana_on.load(Relaxed) {
                                    let key = english_key(&res[i]);
                                    res.iter().position(|c| english_key(c) == key).unwrap_or(i)
                                } else {
                                    i
                                };
                                if idx > 0 {
                                    let c = res.remove(idx);
                                    res.insert(0, c);
                                }
                                return res;
                            }
                        } else {
                            let conversion = match spelled.into_inner() {
                                Some((scored, conversion)) if scored == surface => conversion,
                                _ => self.spell_in_context(text, &surface, left_context),
                            };
                            let best_cost = res[0].cost;
                            if !conversion
                                .as_ref()
                                .is_some_and(|c| self.adds_lone_given_name(c, &res[0]))
                            {
                                let segments = conversion.map_or_else(
                                    || {
                                        vec![super::Segment {
                                            reading: text.to_string(),
                                            surface: surface.clone(),
                                            words: vec![Word {
                                                reading: text.to_string(),
                                                surface: surface.clone(),
                                                lid: self.noun_pos,
                                                rid: self.noun_pos,
                                                cost: best_cost,
                                                learned: false,
                                                user: false,
                                            }],
                                        }]
                                    },
                                    |c| c.segments,
                                );
                                let generated = Conversion {
                                    segments,
                                    cost: best_cost,
                                };
                                if !super::negative_adverb::lacks_negation(text, &generated) {
                                    let shown = generated.surface();
                                    match res.iter().position(|c| c.surface() == shown) {
                                        Some(i) => {
                                            let listed = res.remove(i);
                                            res.insert(0, listed);
                                        }
                                        None => res.insert(0, generated),
                                    }
                                    return res;
                                }
                            }
                        }
                        skip_generate_if_unchanged = true;
                    }
                    Some(FastDecision::FallbackChooseOnly) => {
                        skip_generate_if_unchanged = true;
                    }
                    _ => {}
                }
            }
            if skip_generate_if_unchanged {
                if let Some(i) = self.rerank_index_opt(r.as_ref(), text, left_context, &res, false)
                    && i > 0
                {
                    let c = res.remove(i);
                    res.insert(0, c);
                }
                return res;
            }
            if used_fast_pool {
                res = build_candidates(full_n, RERANK_POOL);
                if !still_needed() {
                    return Vec::new();
                }
            }
            if let Some(i) = self.rerank_index(r.as_ref(), text, left_context, &res)
                && i > 0
            {
                let c = res.remove(i);
                res.insert(0, c);
            }
            let spelled = RefCell::new(None);
            if still_needed()
                && boundaries.is_empty()
                && let Some(best) = res.first()
                && personal_spans(best).is_empty()
                && super::extras::casual_phrases(text).next().is_none()
                && let Some(surface) = self.rerank.cached_generate(
                    r.as_ref(),
                    text,
                    left_context,
                    best,
                    &|surface| {
                        let conversion = self.spell_in_context(text, surface, left_context);
                        let cost = conversion.as_ref().map(|c| c.cost);
                        *spelled.borrow_mut() = Some((surface.to_owned(), conversion));
                        cost
                    },
                    !self.private_mode(),
                )
                && !res.iter().any(|c| has_surface(c, &surface))
            {
                // Dictionary words keep their segments for later editing.
                // It keeps the best candidate's cost, as before.
                let conversion = match spelled.into_inner() {
                    Some((scored, conversion)) if scored == surface => conversion,
                    _ => self.spell_in_context(text, &surface, left_context),
                };
                if conversion
                    .as_ref()
                    .is_some_and(|c| self.adds_lone_given_name(c, best))
                {
                    return res;
                }
                let segments = conversion.map_or_else(
                    || {
                        vec![super::Segment {
                            reading: text.to_string(),
                            surface: surface.clone(),
                            words: vec![Word {
                                reading: text.to_string(),
                                surface: surface.clone(),
                                lid: self.noun_pos,
                                rid: self.noun_pos,
                                cost: best.cost,
                                learned: false,
                                user: false,
                            }],
                        }]
                    },
                    |c| c.segments,
                );
                let generated = Conversion {
                    segments,
                    cost: best.cost,
                };
                if !super::negative_adverb::lacks_negation(text, &generated) {
                    // Dictionary words can show the surface another way
                    // (textー as text-): pick that listed candidate instead.
                    let shown = generated.surface();
                    match res.iter().position(|c| c.surface() == shown) {
                        Some(i) => {
                            let listed = res.remove(i);
                            res.insert(0, listed);
                        }
                        None => res.insert(0, generated),
                    }
                }
            }
        }
        res
    }

    /// Whether `c` uses a given name that neither follows a family name, nor
    /// sits inside a contiguous kanji compound, nor appears in `best`. Given
    /// names have many readings, so a model generation can read an ordinary
    /// word as one (正典 for ただのり), whereas `spell()` can also decompose a
    /// rare kanji compound (長船首楼型, 凌波性) using a kanji piece tagged as a
    /// given name.
    fn adds_lone_given_name(&self, c: &Conversion, best: &Conversion) -> bool {
        let Some((family, given)) = self.full_name_pos else {
            return false;
        };
        let is_kanji = |ch: char| matches!(ch, '一'..='鿿' | '々');
        let words: Vec<&Word> = c.segments.iter().flat_map(|s| &s.words).collect();
        words.iter().enumerate().any(|(i, w)| {
            if w.lid != given || w.rid != given {
                return false;
            }
            let after_family = i > 0 && words[i - 1].rid == family;
            let in_kanji_compound = i
                .checked_sub(1)
                .is_some_and(|p| words[p].surface.chars().next_back().is_some_and(is_kanji))
                || words
                    .get(i + 1)
                    .is_some_and(|n| n.surface.chars().next().is_some_and(is_kanji));
            !after_family
                && !in_kanji_compound
                && !best
                    .segments
                    .iter()
                    .flat_map(|s| &s.words)
                    .any(|b| b.surface == w.surface)
        })
    }

    fn rerank_index(
        &self,
        reranker: &dyn Reranker,
        reading: &str,
        context: &str,
        candidates: &[Conversion],
    ) -> Option<usize> {
        self.rerank_index_opt(reranker, reading, context, candidates, true)
    }

    fn rerank_index_opt(
        &self,
        reranker: &dyn Reranker,
        reading: &str,
        context: &str,
        candidates: &[Conversion],
        allow_generate: bool,
    ) -> Option<usize> {
        if candidates.len() < 2 {
            return None;
        }
        let mut protected = personal_spans(&candidates[0]);
        for (start, phrase, _) in super::extras::casual_phrases(reading) {
            let end = start + phrase.len();
            if spans(&candidates[0])
                .any(|(a, b, word)| a == start && b == end && word.surface == phrase)
            {
                protected.push((start, end, phrase));
            }
        }
        let misused: Vec<_> = candidates
            .iter()
            .map(|candidate| super::negative_adverb::lacks_negation(reading, candidate))
            .collect();
        if protected.is_empty() && !misused[1..].contains(&true) {
            return self.choose_ranked(reranker, reading, context, candidates, allow_generate);
        }
        // The model can improve the rest of the sentence while the words
        // learned or registered by the user and casual phrases stay at their original offsets.
        // It may not switch to the adverb 大して without a negative ending.
        let (indices, eligible): (Vec<_>, Vec<_>) = candidates
            .iter()
            .enumerate()
            .filter(|&(index, candidate)| {
                keeps_personal_words(candidate, &protected) && (index == 0 || !misused[index])
            })
            .map(|(index, candidate)| (index, candidate.clone()))
            .unzip();
        if eligible.len() < 2 {
            return None;
        }
        self.choose_ranked(reranker, reading, context, &eligible, allow_generate)
            .map(|index| indices[index])
    }

    fn choose_ranked(
        &self,
        reranker: &dyn Reranker,
        reading: &str,
        context: &str,
        candidates: &[Conversion],
        allow_generate: bool,
    ) -> Option<usize> {
        if candidates.len() < 2 {
            return None;
        }
        let index = self.rerank.cached_choice(
            reranker,
            reading,
            context,
            candidates,
            allow_generate,
            !self.private_mode(),
        )?;
        let picked = candidates.get(index)?;
        if self.katakana_on.load(Relaxed) {
            // Preserve the lattice choice between spellings like best and ベスト.
            let key = english_key(picked);
            return candidates.iter().position(|c| english_key(c) == key);
        }
        Some(index)
    }
}

type SplitState<K, V> = fn(&mut Decisions) -> (&mut Vec<(K, Option<V>)>, &mut Vec<K>);

impl RerankState {
    fn clear(&self) {
        let mut st = self.decisions.lock().unwrap_or_else(|e| e.into_inner());
        st.cache.clear();
        st.gen_cache.clear();
        st.fast_cache.clear();
    }

    fn coalesced_cache<K, V>(
        &self,
        key: K,
        memoize: bool,
        split: SplitState<K, V>,
        compute: impl FnOnce() -> Option<V>,
    ) -> Option<V>
    where
        K: PartialEq + Clone,
        V: Clone,
    {
        if !memoize {
            return compute();
        }
        let mut st = self.decisions.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = std::time::Instant::now() + RERANK_WAIT;
        loop {
            {
                let (cache, _) = split(&mut st);
                if let Some(hit) = cache
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.clone())
                {
                    return hit;
                }
            }
            let now = std::time::Instant::now();
            if !split(&mut st).1.contains(&key) || now >= deadline {
                break;
            }
            st = self
                .done
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        split(&mut st).1.push(key.clone());
        drop(st);
        // Not holding the lock while the model runs. A panic still clears the
        // running entry, so waiters don't stall.
        struct Done<'a, K: PartialEq + Clone, V: Clone> {
            state: &'a RerankState,
            key: &'a K,
            outcome: Option<Option<V>>,
            split: SplitState<K, V>,
        }
        impl<K: PartialEq + Clone, V: Clone> Drop for Done<'_, K, V> {
            fn drop(&mut self) {
                let mut st = self
                    .state
                    .decisions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let (cache, running) = (self.split)(&mut st);
                if let Some(pos) = running.iter().position(|k| k == self.key) {
                    running.swap_remove(pos);
                }
                if let Some(val) = self.outcome.take() {
                    // Other snapshots with the same text and context stay cached.
                    cache.retain(|(k, _)| k != self.key);
                    cache.push((self.key.clone(), val));
                    if cache.len() > RERANK_CACHE {
                        cache.remove(0);
                    }
                }
                drop(st);
                self.state.done.notify_all();
            }
        }
        let mut done = Done {
            state: self,
            key: &key,
            outcome: None,
            split,
        };
        let result = compute();
        // A cancelled run may have stopped early, so it is not remembered.
        if !crate::cancel::is_cancelled() {
            done.outcome = Some(result.clone());
        }
        result
    }

    /// `Reranker::choose`, memoized so that a result computed in the
    /// background (live conversion) makes the following Space instant.
    fn cached_choice(
        &self,
        r: &dyn Reranker,
        text: &str,
        left_context: &str,
        res: &[Conversion],
        allow_generate: bool,
        memoize: bool,
    ) -> Option<usize> {
        // Learning and `allow_generate` can change outcomes without changing surfaces.
        let key: RerankKey = std::sync::Arc::new((
            text.to_string(),
            left_context.to_string(),
            res.to_vec(),
            allow_generate,
        ));
        self.coalesced_cache(
            key,
            memoize,
            |d| (&mut d.cache, &mut d.running),
            || {
                if allow_generate {
                    r.choose(text, left_context, res)
                } else {
                    r.choose_without_generate(text, left_context, res)
                }
            },
        )
    }

    /// `Reranker::generate`, memoized (including `None`) and coalesced across
    /// concurrent identical requests so background live conversion + Space
    /// does not run neural generation twice.
    fn cached_generate(
        &self,
        r: &dyn Reranker,
        text: &str,
        left_context: &str,
        best: &Conversion,
        spelled_cost: &dyn Fn(&str) -> Option<i32>,
        memoize: bool,
    ) -> Option<String> {
        let words = best
            .segments
            .iter()
            .flat_map(|s| &s.words)
            .map(|w| {
                (
                    w.reading.clone(),
                    w.surface.clone(),
                    w.cost,
                    w.learned,
                    w.user,
                )
            })
            .collect();
        let key: GenerateKey =
            std::sync::Arc::new((text.to_string(), left_context.to_string(), best.cost, words));
        self.coalesced_cache(
            key,
            memoize,
            |d| (&mut d.gen_cache, &mut d.gen_running),
            || r.generate_spelled(text, left_context, best, spelled_cost),
        )
    }

    /// `Reranker::fast_decide`, memoized and coalesced across concurrent
    /// identical requests.
    fn cached_fast_decide(
        &self,
        r: &dyn Reranker,
        text: &str,
        left_context: &str,
        res: &[Conversion],
        spelled_cost: &dyn Fn(&str) -> Option<i32>,
        memoize: bool,
    ) -> Option<FastDecision> {
        let key: FastKey =
            std::sync::Arc::new((text.to_string(), left_context.to_string(), res.to_vec()));
        self.coalesced_cache(
            key,
            memoize,
            |d| (&mut d.fast_cache, &mut d.fast_running),
            || r.fast_decide(text, left_context, res, spelled_cost),
        )
    }
}

/// The surface with each listed English word spelled out, so that a word
/// and its katakana loanword compare equal.
fn english_key(c: &Conversion) -> String {
    let index = crate::english::word_index();
    let mut key = String::new();
    for w in c.segments.iter().flat_map(|s| &s.words) {
        match index.get(&w.reading) {
            Some(word)
                if w.surface.eq_ignore_ascii_case(word)
                    || w.surface
                        .chars()
                        .all(|ch| ('\u{30A1}'..='\u{30FC}').contains(&ch)) =>
            {
                key.push_str(word)
            }
            _ => key.push_str(&w.surface),
        }
    }
    key
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    use super::*;
    use crate::converter::Segment;

    fn sample_conversion(surface: &str, cost: i32, word_cost: i32) -> Conversion {
        Conversion {
            segments: vec![Segment {
                reading: "あずみの".into(),
                surface: surface.into(),
                words: vec![Word {
                    reading: "あずみの".into(),
                    surface: surface.into(),
                    lid: 0,
                    rid: 0,
                    cost: word_cost,
                    learned: false,
                    user: false,
                }],
            }],
            cost,
        }
    }

    struct CountingReranker {
        calls: Arc<AtomicUsize>,
        result: Option<String>,
        barrier: Option<Arc<Barrier>>,
    }

    impl Reranker for CountingReranker {
        fn choose(&self, _: &str, _: &str, candidates: &[Conversion]) -> Option<usize> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            candidates
                .iter()
                .enumerate()
                .min_by_key(|(_, candidate)| candidate.cost)
                .map(|(index, _)| index)
        }

        fn generate(&self, _: &str, _: &str, _: &Conversion) -> Option<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(b) = &self.barrier {
                b.wait();
            }
            self.result.clone()
        }
    }

    #[test]
    fn cached_choice_recomputes_when_the_same_surfaces_change_cost() {
        let state = RerankState::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let reranker = CountingReranker {
            calls: calls.clone(),
            result: None,
            barrier: None,
        };
        let mut candidates = [
            sample_conversion("阿曇野", 12000, 9000),
            sample_conversion("安曇野", 13000, 9500),
        ];
        for _ in 0..2 {
            assert_eq!(
                state.cached_choice(&reranker, "あずみの", "", &candidates, true, true),
                Some(0)
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        candidates[1].cost = 11000;
        assert_eq!(
            state.cached_choice(&reranker, "あずみの", "", &candidates, true, true),
            Some(1)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // Changing `allow_generate` uses a distinct cache entry and calls choose_without_generate.
        struct SplitReranker {
            calls: Arc<AtomicUsize>,
        }
        impl Reranker for SplitReranker {
            fn choose(&self, _: &str, _: &str, _: &[Conversion]) -> Option<usize> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Some(0)
            }
            fn choose_without_generate(&self, _: &str, _: &str, _: &[Conversion]) -> Option<usize> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Some(1)
            }
        }
        let split_calls = Arc::new(AtomicUsize::new(0));
        let split = SplitReranker {
            calls: Arc::clone(&split_calls),
        };
        let split_state = RerankState::default();
        assert_eq!(
            split_state.cached_choice(&split, "あずみの", "", &candidates, true, true),
            Some(0)
        );
        assert_eq!(
            split_state.cached_choice(&split, "あずみの", "", &candidates, false, true),
            Some(1)
        );
        assert_eq!(split_calls.load(Ordering::SeqCst), 2);
        // Private mode skips reading and writing cache entries.
        assert_eq!(
            state.cached_choice(&reranker, "あずみの", "", &candidates, true, false),
            Some(1)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn cached_generate_memoizes_some_and_none_and_invalidates_on_cost_change() {
        let state = RerankState::default();
        let best = sample_conversion("阿曇野", 12000, 9000);

        let calls_some = Arc::new(AtomicUsize::new(0));
        let r_some = CountingReranker {
            calls: calls_some.clone(),
            result: Some("安曇野".into()),
            barrier: None,
        };
        assert_eq!(
            state
                .cached_generate(&r_some, "あずみの", "", &best, &|_| None, true)
                .as_deref(),
            Some("安曇野")
        );
        assert_eq!(
            state
                .cached_generate(&r_some, "あずみの", "", &best, &|_| None, true)
                .as_deref(),
            Some("安曇野")
        );
        assert_eq!(calls_some.load(Ordering::SeqCst), 1);

        // Changing word cost invalidates the cached outcome.
        let changed = sample_conversion("阿曇野", 12000, 9500);
        assert_eq!(
            state
                .cached_generate(&r_some, "あずみの", "", &changed, &|_| None, true)
                .as_deref(),
            Some("安曇野")
        );
        assert_eq!(calls_some.load(Ordering::SeqCst), 2);

        // `None` results are cached as well.
        let calls_none = Arc::new(AtomicUsize::new(0));
        let r_none = CountingReranker {
            calls: calls_none.clone(),
            result: None,
            barrier: None,
        };
        assert_eq!(
            state.cached_generate(&r_none, "ほげ", "", &best, &|_| None, true),
            None
        );
        assert_eq!(
            state.cached_generate(&r_none, "ほげ", "", &best, &|_| None, true),
            None
        );
        assert_eq!(calls_none.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cached_generate_coalesces_concurrent_requests() {
        let state = Arc::new(RerankState::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Barrier::new(2));

        struct SlowReranker {
            calls: Arc<AtomicUsize>,
            started: Arc<Barrier>,
        }
        impl Reranker for SlowReranker {
            fn choose(&self, _: &str, _: &str, _: &[Conversion]) -> Option<usize> {
                None
            }
            fn generate(&self, _: &str, _: &str, _: &Conversion) -> Option<String> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.started.wait();
                }
                std::thread::sleep(std::time::Duration::from_millis(40));
                Some("安曇野".into())
            }
        }

        let reranker = Arc::new(SlowReranker {
            calls: calls.clone(),
            started: started.clone(),
        });
        let best = sample_conversion("阿曇野", 12000, 9000);

        let s1 = state.clone();
        let r1 = reranker.clone();
        let b1 = best.clone();
        let t1 = std::thread::spawn(move || {
            s1.cached_generate(r1.as_ref(), "あずみの", "", &b1, &|_| None, true)
        });

        // Wait until t1 has entered `generate` (so key is in `gen_running`), then invoke t2.
        started.wait();
        let res2 = state.cached_generate(reranker.as_ref(), "あずみの", "", &best, &|_| None, true);
        let res1 = t1.join().unwrap();

        assert_eq!(res1.as_deref(), Some("安曇野"));
        assert_eq!(res2.as_deref(), Some("安曇野"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_given_name_is_lone_unless_it_follows_a_family_name_or_is_kept() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/system.dict");
        let Ok(dict) = crate::Dictionary::open(path) else {
            return;
        };
        let conv = Converter::new(dict);
        let spell = |reading, surface| conv.spell(reading, surface).unwrap();
        let best = spell("ただのりはだめ", "タダ乗りはだめ");
        let generated = spell("ただのりはだめ", "正典はだめ");
        assert!(conv.adds_lone_given_name(&generated, &best));
        // The lattice already chose the name.
        assert!(!conv.adds_lone_given_name(&generated, &generated));
        // A family name comes first.
        let full = spell("すずきたかのり", "鈴木孝典");
        let other = spell("すずきたかのり", "鈴木貴教");
        let (family, given) = conv.full_name_pos.unwrap();
        let words: Vec<&Word> = full.segments.iter().flat_map(|s| &s.words).collect();
        assert!(
            words
                .windows(2)
                .any(|w| w[0].rid == family && w[1].lid == given && w[1].rid == given),
            "the fixture must spell a family name followed by a given name"
        );
        assert!(!conv.adds_lone_given_name(&full, &other));
        // A kanji piece inside a contiguous kanji compound (e.g. 長船首楼型,
        // 凌波性) is not a lone given name even when the dictionary tags it as one.
        let ship_reading = "きほんてきにたかいかんげんをもつちょうせんしゅろうがたせんたいでがいようでのりょうはせいはりょうこうであった。";
        let ship_best = conv.convert(ship_reading, &[], 1)[0].clone();
        let ship_gen = spell(
            ship_reading,
            "基本的に高い乾舷を持つ長船首楼型船体で外洋での凌波性は良好であった。",
        );
        assert!(!conv.adds_lone_given_name(&ship_gen, &ship_best));
    }

    #[test]
    fn fallback_choose_only_scores_full_fast_pool() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/system.dict");
        let Ok(dict) = crate::Dictionary::open(path) else {
            return;
        };
        struct FallbackReranker {
            seen_len: Arc<AtomicUsize>,
        }
        impl Reranker for FallbackReranker {
            fn candidates(&self) -> usize {
                8
            }
            fn fast_candidates_for(&self, _: &str, _: &str) -> Option<usize> {
                Some(8)
            }
            fn fast_decide(
                &self,
                _: &str,
                _: &str,
                _: &[Conversion],
                _: &dyn Fn(&str) -> Option<i32>,
            ) -> Option<FastDecision> {
                Some(FastDecision::FallbackChooseOnly)
            }
            fn choose(&self, _: &str, _: &str, _: &[Conversion]) -> Option<usize> {
                panic!("FallbackChooseOnly should call choose_without_generate")
            }
            fn choose_without_generate(
                &self,
                _: &str,
                _: &str,
                candidates: &[Conversion],
            ) -> Option<usize> {
                self.seen_len.store(candidates.len(), Ordering::SeqCst);
                (candidates.len() > 5).then_some(5)
            }
        }
        let seen_len = Arc::new(AtomicUsize::new(0));
        let conv = Converter::new(dict).with_reranker(Box::new(FallbackReranker {
            seen_len: Arc::clone(&seen_len),
        }));
        let reading = "こうせいをかいせつする";
        let plain = conv.convert(reading, &[], 8);
        let res = conv.convert_best(reading, &[], "");
        assert!(
            seen_len.load(Ordering::SeqCst) >= 8,
            "FallbackChooseOnly must not truncate the fast pool to 4 candidates"
        );
        assert_ne!(res[0].surface(), plain[0].surface());
    }

    #[test]
    fn diverse_synthesizes_crossover_when_combined_path_is_outside_pool() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/system.dict");
        let Ok(dict) = crate::Dictionary::open(path) else {
            return;
        };
        let conv = Converter::new(dict);
        let reading = "こうざをかいせつした";
        let base = conv.spell(reading, "講座を解説した").unwrap();
        let fix_a = conv.spell(reading, "口座を解説した").unwrap();
        let fix_b = conv.spell(reading, "講座を開設した").unwrap();
        // Pool omits the joint fix "口座を開設した", yet diverse() must synthesize it.
        let pool = vec![base, fix_a, fix_b];
        let picked = diverse(&conv, &pool, 2, &[], 0);
        assert!(
            picked.iter().any(|c| c.surface() == "口座を開設した"),
            "expected synthesized crossover in {:?}",
            picked.iter().map(Conversion::surface).collect::<Vec<_>>()
        );
    }

    #[test]
    fn diverse_prevents_one_region_from_monopolizing_primary_slots() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/system.dict");
        let Ok(dict) = crate::Dictionary::open(path) else {
            return;
        };
        let conv = Converter::new(dict);
        let reading = "こうせいをかいせつする";
        let base = conv.spell(reading, "構成を解説する").unwrap();
        // 5 alternatives all changing the first word, followed by 2 changing the second word.
        let mut pool = vec![base];
        for s in [
            "校正を解説する",
            "更生を解説する",
            "厚生を解説する",
            "公正を解説する",
            "攻勢を解説する",
            "構成を開設する",
            "構成を回折する",
        ] {
            if let Some(c) = conv.spell(reading, s) {
                pool.push(c);
            }
        }
        // With n=6, MAX_PER_REGION=4 defers the 5th first-word variant so the
        // second-word alternative enters the primary slots.
        let picked = diverse(&conv, &pool, 6, &[], 0);
        assert!(
            picked[..6].iter().any(|c| c.surface() == "構成を開設する"),
            "expected second-region candidate in primary slots: {:?}",
            picked[..6]
                .iter()
                .map(Conversion::surface)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn cached_fast_decide_memoizes_decisions() {
        struct FastReranker {
            fast_calls: Arc<AtomicUsize>,
            decision: Option<FastDecision>,
        }
        impl Reranker for FastReranker {
            fn choose(&self, _: &str, _: &str, _: &[Conversion]) -> Option<usize> {
                panic!("choose should not be called by cached_fast_decide")
            }
            fn fast_decide(
                &self,
                _: &str,
                _: &str,
                _: &[Conversion],
                _: &dyn Fn(&str) -> Option<i32>,
            ) -> Option<FastDecision> {
                self.fast_calls.fetch_add(1, Ordering::SeqCst);
                self.decision.clone()
            }
        }

        let state = RerankState::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let reranker = FastReranker {
            fast_calls: Arc::clone(&calls),
            decision: Some(FastDecision::Pick(1)),
        };
        let cands = vec![
            sample_conversion("安曇野", 100, 100),
            sample_conversion("あずみ野", 200, 200),
        ];
        assert_eq!(
            state.cached_fast_decide(&reranker, "あずみの", "", &cands, &|_| None, true),
            Some(FastDecision::Pick(1))
        );
        assert_eq!(
            state.cached_fast_decide(&reranker, "あずみの", "", &cands, &|_| None, true),
            Some(FastDecision::Pick(1))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        state.clear();
        assert_eq!(
            state.cached_fast_decide(&reranker, "あずみの", "", &cands, &|_| None, true),
            Some(FastDecision::Pick(1))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn private_mode_clears_and_bypasses_rerank_caches_and_typed_words() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/system.dict");
        let Ok(dict) = crate::Dictionary::open(path) else {
            return;
        };
        struct CountingFast {
            calls: Arc<AtomicUsize>,
        }
        impl Reranker for CountingFast {
            fn candidates(&self) -> usize {
                4
            }
            fn choose(&self, _: &str, _: &str, _: &[Conversion]) -> Option<usize> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Some(1)
            }
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let conv = Converter::new(dict).with_reranker(Box::new(CountingFast {
            calls: Arc::clone(&calls),
        }));
        conv.note_typed_word("てすと", "test");
        let _ = conv.convert_best("あずみの", &[], "");
        let _ = conv.convert_best("あずみの", &[], "");
        let after_warm = calls.load(Ordering::SeqCst);
        assert!(after_warm >= 1);

        conv.apply_options(&crate::Options {
            private_mode: true,
            neural: true,
            ..crate::Options::default()
        });
        assert!(conv.typed.lock().unwrap().is_empty());
        conv.note_typed_word("ないしょ", "secret");
        assert!(conv.typed.lock().unwrap().is_empty());
        let _ = conv.convert_best("あずみの", &[], "");
        let _ = conv.convert_best("あずみの", &[], "");
        assert_eq!(calls.load(Ordering::SeqCst), after_warm + 2);
    }
}
