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
    /// Like Pick, with the preferred order of non-anchor candidate indices.
    RankedPick { index: usize, order: Vec<usize> },
    /// Like Generated, with the preferred order of non-anchor candidate indices.
    RankedGenerated { surface: String, order: Vec<usize> },
    /// Use this generated surface directly and skip `choose` / `generate_spelled`.
    Generated(String),
    /// Generation already ran and did not yield a direct winner: fall back to
    /// `choose()`, and skip a redundant `generate_spelled()` if `choose()` keeps
    /// candidate 0.
    FallbackChooseOnly,
    /// Like [`FastDecision::FallbackChooseOnly`], restricted to the subset of
    /// candidate indices (starting with `0`) whose upper bounds were not
    /// eliminated during draft verification.
    FallbackSubset(Vec<usize>),
}

impl FastDecision {
    /// Keep the anchor at index zero and remap a selected index after
    /// applying the order. Ignore duplicate and out-of-range suggestions.
    fn apply_order(self, candidates: &mut [Conversion]) -> Option<Self> {
        let (decision, order) = match self {
            Self::RankedPick { index, order } => (Self::Pick(index), order),
            Self::RankedGenerated { surface, order } => (Self::Generated(surface), order),
            other => return Some(other),
        };
        let mut indices: Vec<_> = (0..candidates.len()).collect();
        let mut to = 1;
        for from in order {
            if let Some(pos) = (to..candidates.len()).find(|&i| indices[i] == from) {
                candidates.swap(to, pos);
                indices.swap(to, pos);
                to += 1;
            }
        }
        match decision {
            Self::Pick(i) => indices.iter().position(|&x| x == i).map(Self::Pick),
            other => Some(other),
        }
    }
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
    /// Request independent prefix joins for the fast pool. A reranker
    /// can opt in when it can score branches against a shared anchor.
    fn join_prefixes(&self, _left_context: &str) -> bool {
        false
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

fn words_iter(words: &[Word]) -> impl Iterator<Item = (usize, usize, &Word)> {
    words.iter().scan(0, |at, word| {
        let start = *at;
        *at += word.reading.len();
        Some((start, *at, word))
    })
}

/// Words of `c` as (reading start, reading end, word), offsets in bytes.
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

fn raw_word_spans(words: &[Word]) -> Vec<(usize, usize, &str)> {
    words_iter(words)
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

fn personal_spans_in_words(words: &[Word]) -> Vec<(usize, usize, &str)> {
    words_iter(words)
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

fn keeps_personal_in_words(words: &[Word], personal: &[(usize, usize, &str)]) -> bool {
    if personal.is_empty() {
        return true;
    }
    personal.iter().all(|&(ps, pe, psurf)| {
        words_iter(words).any(|(s, e, w)| s == ps && e == pe && w.surface == psurf)
    })
}

/// Alternatives `convert_best` offers the reranker beyond its N-best.
const RERANK_EXTRA: usize = 2;

/// Maximum number of synthesized 2-way crossover candidates combining disjoint
/// single-region alternatives from `diverse`.
const RERANK_CROSSOVER: usize = 3;

type RawCandidate = (i32, String, Vec<Word>);

/// Extracts the maximal contiguous byte spans where `words` differs from `best`.
fn diff_spans(words: &[Word], best: &[(usize, usize, &str)]) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (start, end, word) in words_iter(words) {
        if best.contains(&(start, end, word.surface.as_str())) {
            continue;
        }
        if let Some(last) = out.last_mut()
            && last.1 == start
        {
            last.1 = end;
        } else {
            out.push((start, end));
        }
    }
    out
}

/// Combines disjoint single-region edits onto `base` by taking each
/// edit's words inside its byte span and `base`'s words everywhere else.
/// Returns `None` if any spans overlap or fail to align on word boundaries.
fn crossover_multi_words(base: &[Word], edits: &[(&[Word], (usize, usize))]) -> Option<Vec<Word>> {
    if edits.is_empty() {
        return None;
    }
    let mut ordered: Vec<(&[Word], (usize, usize))> = edits.to_vec();
    ordered.sort_unstable_by_key(|&(_, (start, _))| start);
    for pair in ordered.windows(2) {
        if pair[0].1.1 > pair[1].1.0 {
            return None;
        }
    }
    let slice_words = |src: &[Word], from: usize, to: usize, out: &mut Vec<Word>| -> bool {
        if from == to {
            return true;
        }
        let mut pos = from;
        for (start, end, word) in words_iter(src) {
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
    let total_len: usize = base.iter().map(|w| w.reading.len()).sum();
    let mut out = Vec::with_capacity(base.len());
    let mut cursor = 0usize;
    for (src, (start, end)) in ordered {
        if !slice_words(base, cursor, start, &mut out) || !slice_words(src, start, end, &mut out) {
            return None;
        }
        cursor = end;
    }
    if !slice_words(base, cursor, total_len, &mut out) {
        return None;
    }
    Some(out)
}

/// Maximum number of alternatives for the same byte span placed in the primary
/// `n` reranker slots before deferring to other regions. When a reading has
/// only one ambiguous span, deferred candidates still fill the remaining slots.
const MAX_PER_REGION: usize = 4;

/// Selects diverse raw candidates from the cost-ordered `pool`: up to `n` best
/// candidates without letting one ambiguous span monopolize all slots, then up
/// to [`RERANK_EXTRA`] cheapest alternatives for uncovered regions, plus
/// cost-ordered disjoint 2-way (and up to one 3-way) crossover candidates.
fn diverse_raw(
    conv: &Converter,
    pool: &[RawCandidate],
    n: usize,
    bos_rid: u16,
) -> Vec<RawCandidate> {
    if pool.len() <= 2 {
        return pool.to_vec();
    }
    let base_cost = pool[0].0;
    let best = raw_word_spans(&pool[0].2);
    let personal = personal_spans_in_words(&pool[0].2);
    let (extra_limit, crossover_limit) = if n >= 16 {
        (RERANK_EXTRA * 2, RERANK_CROSSOVER * 2)
    } else {
        (RERANK_EXTRA, RERANK_CROSSOVER)
    };
    type Span = (usize, usize);
    type DeferredCandidate = (usize, Option<Span>, Vec<Span>);
    type SpanEdit = (usize, Span);
    type PairJob = (u8, i32, SpanEdit, SpanEdit);

    let mut picked: Vec<usize> = Vec::with_capacity(n + extra_limit);
    picked.push(0);
    let mut deferred: Vec<DeferredCandidate> = Vec::new();
    let mut region_counts: Vec<(Span, usize)> = Vec::new();
    let mut covered_spans: Vec<Span> = Vec::new();
    let mut single_sources: Vec<(usize, Span, i32)> = Vec::new();

    for (i, (cost, _, words)) in pool.iter().enumerate().skip(1) {
        if picked.len() >= n {
            break;
        }
        if !keeps_personal_in_words(words, &personal) {
            picked.push(i);
            continue;
        }
        let spans = diff_spans(words, &best);
        let single = (spans.len() == 1).then(|| spans[0]);
        if let Some(span) = single {
            if let Some((_, count)) = region_counts.iter_mut().find(|(s, _)| *s == span) {
                if *count >= MAX_PER_REGION {
                    deferred.push((i, single, spans));
                    continue;
                }
                *count += 1;
            } else {
                region_counts.push((span, 1));
            }
            single_sources.push((i, span, (*cost - base_cost).max(0)));
        }
        for &sp in &spans {
            if !covered_spans.contains(&sp) {
                covered_spans.push(sp);
            }
        }
        picked.push(i);
    }
    for (i, single, spans) in deferred {
        if picked.len() >= n {
            break;
        }
        if let Some(span) = single {
            single_sources.push((i, span, (pool[i].0 - base_cost).max(0)));
        }
        for sp in spans {
            if !covered_spans.contains(&sp) {
                covered_spans.push(sp);
            }
        }
        picked.push(i);
    }
    for (i, (cost, _, words)) in pool.iter().enumerate().skip(1) {
        if picked.len() >= n + extra_limit {
            break;
        }
        if picked.contains(&i) || !keeps_personal_in_words(words, &personal) {
            continue;
        }
        let spans = diff_spans(words, &best);
        if spans.is_empty() {
            continue;
        }
        if spans
            .iter()
            .all(|&(rs, re)| !covered_spans.iter().any(|&(a, b)| rs < b && a < re))
        {
            if spans.len() == 1 {
                single_sources.push((i, spans[0], (*cost - base_cost).max(0)));
            }
            for sp in spans {
                covered_spans.push(sp);
            }
            picked.push(i);
        }
    }

    let mut out: Vec<RawCandidate> = picked.iter().map(|&i| pool[i].clone()).collect();
    if single_sources.len() < 2 {
        return out;
    }

    // Group single-region sources by span so the first region's variants cannot
    // exhaust `crossover_limit` before pairs of later regions are considered.
    let mut primary_per_span: Vec<(usize, (usize, usize), i32)> = Vec::new();
    let mut secondary_per_span: Vec<(usize, (usize, usize), i32)> = Vec::new();
    for &(idx, span, delta) in &single_sources {
        if !primary_per_span.iter().any(|&(_, s, _)| s == span) {
            primary_per_span.push((idx, span, delta));
        } else if !secondary_per_span.iter().any(|&(_, s, _)| s == span) {
            secondary_per_span.push((idx, span, delta));
        }
    }

    // Rank disjoint primary-pair combinations by combined cost delta first,
    // followed by primary+secondary pairs if slots remain.
    let mut pair_jobs: Vec<PairJob> = Vec::new();
    for a in 0..primary_per_span.len() {
        for b in (a + 1)..primary_per_span.len() {
            let (ia, ra, da) = primary_per_span[a];
            let (ib, rb, db) = primary_per_span[b];
            if ra.1 <= rb.0 || rb.1 <= ra.0 {
                pair_jobs.push((0, da.saturating_add(db), (ia, ra), (ib, rb)));
            }
        }
    }
    for &(ia, ra, da) in &primary_per_span {
        for &(ib, rb, db) in &secondary_per_span {
            if ra.1 <= rb.0 || rb.1 <= ra.0 {
                pair_jobs.push((1, da.saturating_add(db), (ia, ra), (ib, rb)));
            }
        }
    }
    pair_jobs.sort_by_key(|&(tier, delta, (ia, _), (ib, _))| (tier, delta, ia, ib));

    let mut try_add_crossover = |edits: &[(&[Word], (usize, usize))]| -> bool {
        let Some(words) = crossover_multi_words(&pool[0].2, edits) else {
            return false;
        };
        if !keeps_personal_in_words(&words, &personal) {
            return false;
        }
        let target: String = words.iter().map(|w| w.surface.as_str()).collect();
        if out.iter().any(|(_, s, _)| *s == target) {
            return false;
        }
        if let Some(found) = pool
            .iter()
            .enumerate()
            .skip(1)
            .find(|(idx, (_, s, w))| {
                !picked.contains(idx) && *s == target && keeps_personal_in_words(w, &personal)
            })
            .map(|(idx, _)| idx)
        {
            picked.push(found);
            out.push(pool[found].clone());
            true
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
            out.push((cost, target, words));
            true
        }
    };

    let mut added_crossovers = 0usize;
    for (_, _, (ia, ra), (ib, rb)) in pair_jobs {
        if added_crossovers >= crossover_limit {
            break;
        }
        let edits = [(pool[ia].2.as_slice(), ra), (pool[ib].2.as_slice(), rb)];
        if try_add_crossover(&edits) {
            added_crossovers += 1;
        }
    }

    // When a sentence has 3+ mutually disjoint ambiguous regions, also
    // synthesize the single cheapest 3-way joint combination.
    if primary_per_span.len() >= 3 {
        let mut best_triple: Option<(i32, [SpanEdit; 3])> = None;
        for a in 0..primary_per_span.len() {
            let (ia, ra, da) = primary_per_span[a];
            for b in (a + 1)..primary_per_span.len() {
                let (ib, rb, db) = primary_per_span[b];
                if !(ra.1 <= rb.0 || rb.1 <= ra.0) {
                    continue;
                }
                for &(ic, rc, dc) in &primary_per_span[b + 1..] {
                    if (ra.1 <= rc.0 || rc.1 <= ra.0) && (rb.1 <= rc.0 || rc.1 <= rb.0) {
                        let sum = da.saturating_add(db).saturating_add(dc);
                        if best_triple.is_none_or(|(best_sum, _)| sum < best_sum) {
                            best_triple = Some((sum, [(ia, ra), (ib, rb), (ic, rc)]));
                        }
                    }
                }
            }
        }
        if let Some((_, [(ia, ra), (ib, rb), (ic, rc)])) = best_triple {
            let edits = [
                (pool[ia].2.as_slice(), ra),
                (pool[ib].2.as_slice(), rb),
                (pool[ic].2.as_slice(), rc),
            ];
            let _ = try_add_crossover(&edits);
        }
    }
    out
}

#[cfg(test)]
fn diverse(
    conv: &Converter,
    pool: &[Conversion],
    n: usize,
    boundaries: &[usize],
    bos_rid: u16,
) -> Vec<Conversion> {
    let raw: Vec<RawCandidate> = pool
        .iter()
        .map(|c| {
            let words: Vec<Word> = c
                .segments
                .iter()
                .flat_map(|s| s.words.iter().cloned())
                .collect();
            (c.cost, c.surface(), words)
        })
        .collect();
    diverse_raw(conv, &raw, n, bos_rid)
        .into_iter()
        .map(|(cost, _, words)| Conversion {
            segments: conv.segment(words, boundaries),
            cost,
        })
        .collect()
}

fn homophone_repetitions_in_words(words: &[Word], reading: &str, count: usize) -> Option<usize> {
    let mut spellings = Vec::new();
    let mut pairs = 0;
    for word in words {
        if word.reading == reading && super::kanji_homophone(word) {
            pairs += spellings
                .iter()
                .filter(|&&surface| surface == word.surface)
                .count();
            spellings.push(word.surface.as_str());
        }
    }
    (spellings.len() == count).then_some(pairs)
}

fn homophone_pool_raw(
    pool: &[RawCandidate],
    ordinary: &mut Vec<RawCandidate>,
    reading: &str,
    count: usize,
) {
    let personal = personal_spans_in_words(&pool[0].2);
    let repetitions = homophone_repetitions_in_words(&pool[0].2, reading, count).unwrap_or(0);
    let mut combinations: Vec<(usize, &RawCandidate)> = pool
        .iter()
        .filter_map(|candidate| {
            let repeats = homophone_repetitions_in_words(&candidate.2, reading, count)?;
            ((repeats < repetitions || (repeats == 0 && repetitions == 0))
                && keeps_personal_in_words(&candidate.2, &personal)
                && !ordinary.iter().any(|(_, s, _)| *s == candidate.1))
            .then_some((repeats, candidate))
        })
        .collect();
    combinations.sort_by_key(|(repeats, candidate)| (*repeats, candidate.0));
    let limit = if count >= 3 { 12 } else { 6 };
    ordinary.extend(
        combinations
            .into_iter()
            .take(limit)
            .map(|(_, candidate)| candidate.clone()),
    );
}

// The cache keys include whether the request collects model scores.
/// Reranker key: (reading, left context, candidates, allow_generate, collect_scores).
type RerankKey = std::sync::Arc<(String, String, Vec<Conversion>, bool, bool)>;

/// Fast-path reranker key: (reading, left context, candidates, collect_scores).
type FastKey = std::sync::Arc<(String, String, Vec<Conversion>, bool)>;

/// Generation cache key: (reading, left context, best total cost, best words'
/// `(reading, surface, cost, learned, user)`, collect_scores).
type GenerateKey = std::sync::Arc<(
    String,
    String,
    i32,
    Vec<(String, String, i32, bool, bool)>,
    bool,
)>;

#[derive(Default)]
pub(super) struct RerankState {
    decisions: Mutex<Decisions>,
    done: Condvar,
}

type Scored<V> = (Option<V>, Vec<(String, f32)>);

#[derive(Default)]
struct Decisions {
    /// Recent decisions, oldest first.
    cache: Vec<(RerankKey, Scored<usize>)>,
    /// Runs in progress on some thread.
    running: Vec<RerankKey>,
    /// Recent generation outcomes (including `None`), oldest first.
    gen_cache: Vec<(GenerateKey, Scored<String>)>,
    /// Generation runs in progress on some thread.
    gen_running: Vec<GenerateKey>,
    /// Recent combined fast-path decisions (including `None` fallbacks).
    fast_cache: Vec<(FastKey, Scored<FastDecision>)>,
    /// Fast-path runs in progress on some thread.
    fast_running: Vec<FastKey>,
}

/// How long a conversion waits for another thread's identical reranker run
/// before running it itself.
const RERANK_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

const RERANK_CACHE: usize = 16;

impl Converter {
    /// Recombine the neural and dictionary paths only at shared reading
    /// boundaries. Undo one contiguous change at a time so an unrelated
    /// miss need not discard a useful correction elsewhere.
    fn bridge_edits(&self, res: &mut Vec<Conversion>, bos_rid: u16, text: &str) {
        if res.len() < 2 {
            return;
        }
        let base = word_spans(&res[1]);
        let words: Vec<_> = spans(&res[0]).map(|(_, _, w)| w.clone()).collect();
        let edits = diff_spans(&words, &base);
        if !(2..=5).contains(&edits.len()) {
            return;
        }
        let dict: Vec<_> = spans(&res[1]).map(|(_, _, w)| w.clone()).collect();
        let mut added = 0;
        let mut restore = Vec::new();
        let cost_of = |parts: &[Word]| {
            let mut cost = 0i32;
            let mut rid = bos_rid;
            for w in parts {
                cost = cost
                    .saturating_add(self.dict.connection(rid, w.lid))
                    .saturating_add(w.cost);
                rid = w.rid;
            }
            cost.saturating_add(self.dict.connection(rid, 0))
        };
        let joint = cost_of(&words);
        for edit in edits {
            let Some(parts) = crossover_multi_words(&words, &[(&dict, edit)]) else {
                continue;
            };
            let cost = cost_of(&parts);
            let kanji = |src: &[Word]| {
                words_iter(src)
                    .filter(|(s, e, _)| *s >= edit.0 && *e <= edit.1)
                    .flat_map(|(_, _, w)| w.surface.chars())
                    .filter(|ch| matches!(ch, '一'..='鿿'))
                    .count()
            };
            let loss = joint.saturating_sub(cost);
            // Undo expensive substitutions independently, except when
            // resolving a fragmented kana reading to a more specific spelling.
            if loss > 2000 && kanji(&words) <= kanji(&dict) {
                restore.push((dict.as_slice(), edit));
            }
            let surface: String = parts.iter().map(|w| w.surface.as_str()).collect();
            if let Some(i) = res.iter().position(|c| has_surface(c, &surface)) {
                if i < 2 + added {
                    continue;
                }
                let c = res.remove(i);
                res.insert(2 + added, c);
            } else {
                let c = Conversion {
                    segments: self.segment(parts, &[]),
                    cost,
                };
                if cost > res[1].cost.saturating_add(4500) {
                    continue;
                }
                res.insert(2 + added, c);
            }
            added += 1;
        }
        if !restore.is_empty()
            && let Some(parts) = crossover_multi_words(&words, &restore)
        {
            let surface: String = parts.iter().map(|w| w.surface.as_str()).collect();
            if let Some(i) = res.iter().position(|c| has_surface(c, &surface))
                && !super::negative_adverb::lacks_negation(text, &res[i])
            {
                let c = res.remove(i);
                res.insert(0, c);
            }
        }
    }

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

    /// Converts and collects model log probabilities calculated during conversion.
    pub fn convert_best_with_scores(
        &self,
        text: &str,
        boundaries: &[usize],
        left_context: &str,
    ) -> (Vec<Conversion>, Vec<(String, f32)>) {
        crate::rerank_scores::capture(|| self.convert_best(text, boundaries, left_context))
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

    /// Return dictionary alternatives using the same left context as convert_best.
    pub fn lattice_candidates(&self, text: &str, left_context: &str, n: usize) -> Vec<Conversion> {
        let mut result = self.convert_pool_in_context(text, &[], left_context, n, false);
        widen_conversions_for_context(text, left_context, &mut result);
        result
    }

    /// Best conversion: lattice N-best refined by the reranker if present.
    /// The chosen candidate is first. A reranker can reorder alternatives.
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
        let mut res = self.convert_best_inner(text, boundaries, left_context, still_needed);
        widen_conversions_for_context(text, left_context, &mut res);
        res
    }

    fn convert_best_inner(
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
            let pool =
                self.convert_raw_pool_in_context(text, boundaries, left_context, normal, expand);
            let mut selected =
                diverse_raw(self, &pool[..normal.min(pool.len())], target_n, bos_rid);
            if expand
                && let Some((reading, count)) = pool
                    .first()
                    .and_then(|(_, _, words)| super::lattice::repeated_kanji_in_words(words))
            {
                let reading = reading.to_owned();
                homophone_pool_raw(&pool, &mut selected, &reading, count);
            }
            selected
                .into_iter()
                .map(|(cost, _, words)| Conversion {
                    segments: self.segment(words, boundaries),
                    cost,
                })
                .collect::<Vec<_>>()
        };
        let use_joins = fast_n.is_some_and(|k| k <= 20)
            && !text.contains('ー')
            && self
                .reranker
                .as_ref()
                .is_some_and(|r| r.join_prefixes(left_context));
        let mut used_fast_pool = false;
        let mut res = if let Some(k) = fast_n {
            used_fast_pool = true;
            if !use_joins {
                build_candidates(k, 3)
            } else {
                self.join_drafts(text, left_context, k)
            }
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
                let decision = decision.and_then(|d| d.apply_order(&mut res));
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
                            if i == 0
                                || (!super::negative_adverb::lacks_negation(text, &res[i])
                                    && !self.adds_lone_given_name(&res[i], &res[0])
                                    && !self.replaces_single_kanji_word_with_katakana(
                                        &surface,
                                        Some(&res[i]),
                                        &res[0],
                                    ))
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
                        } else {
                            let conversion = match spelled.into_inner() {
                                Some((scored, conversion)) if scored == surface => conversion,
                                _ => self.spell_in_context(text, &surface, left_context),
                            };
                            let best_cost = res[0].cost;
                            if !conversion
                                .as_ref()
                                .is_some_and(|c| self.adds_lone_given_name(c, &res[0]))
                                && !self.replaces_single_kanji_word_with_katakana(
                                    &surface,
                                    conversion.as_ref(),
                                    &res[0],
                                )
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
                                        None => {
                                            res.insert(0, generated);
                                            if use_joins {
                                                self.bridge_edits(&mut res, bos_rid, text);
                                            }
                                        }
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
                    Some(FastDecision::FallbackSubset(indices)) if !used_fast_pool || use_joins => {
                        let valid: Vec<usize> =
                            indices.into_iter().filter(|&idx| idx < res.len()).collect();
                        if valid.len() <= 1 {
                            return res;
                        }
                        let subset: Vec<Conversion> =
                            valid.iter().map(|&idx| res[idx].clone()).collect();
                        if let Some(si) =
                            self.rerank_index_opt(r.as_ref(), text, left_context, &subset, false)
                            && let Some(&orig_i) = valid.get(si)
                            && orig_i > 0
                        {
                            let c = res.remove(orig_i);
                            res.insert(0, c);
                        }
                        return res;
                    }
                    Some(FastDecision::FallbackSubset(_)) => {
                        skip_generate_if_unchanged = true;
                    }
                    _ => {}
                }
            }
            if used_fast_pool {
                res = build_candidates(full_n, RERANK_POOL);
                if !still_needed() {
                    return Vec::new();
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
            let can_generate = boundaries.is_empty()
                && res.first().is_some_and(|b| personal_spans(b).is_empty())
                && super::extras::casual_phrases(text).next().is_none();
            if let Some(i) =
                self.rerank_index_opt(r.as_ref(), text, left_context, &res, can_generate)
                && i > 0
            {
                let c = res.remove(i);
                res.insert(0, c);
            }
            let spelled = RefCell::new(None);
            if still_needed()
                && can_generate
                && let Some(best) = res.first()
                && personal_spans(best).is_empty()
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
                    || self.replaces_single_kanji_word_with_katakana(
                        &surface,
                        conversion.as_ref(),
                        best,
                    )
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
}

/// Widens ASCII digits in finished candidates when the reading or active
/// context line uses full-width digits exclusively (without literal ASCII digits
/// in `text`), keeping canonical half-width digits during lattice search and
/// neural reranking.
fn widen_conversions_for_context(text: &str, left_context: &str, res: &mut [Conversion]) {
    if res.is_empty() || text.bytes().any(|b| b.is_ascii_digit()) {
        return;
    }
    let ctx_line = super::lattice::active_context_line(left_context);
    let wide = text.chars().any(|c| ('０'..='９').contains(&c))
        || (ctx_line.chars().any(|c| ('０'..='９').contains(&c))
            && !ctx_line.bytes().any(|b| b.is_ascii_digit()));
    if !wide {
        return;
    }
    let widen_str = |s: &str| -> String {
        let bytes = s.as_bytes();
        let mut out = String::with_capacity(s.len() * 2);
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i].is_ascii_alphanumeric() {
                let start = i;
                let mut has_alpha = false;
                while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
                    if bytes[i].is_ascii_alphabetic() {
                        has_alpha = true;
                    }
                    i += 1;
                }
                if has_alpha {
                    out.push_str(&s[start..i]);
                } else {
                    for &b in &bytes[start..i] {
                        out.push(char::from_u32(u32::from(b) + 0xFEE0).unwrap_or(b as char));
                    }
                }
            } else {
                let ch = s[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        out
    };
    for conv in res {
        for seg in &mut conv.segments {
            if seg.words.is_empty() {
                if seg.surface.bytes().any(|b| b.is_ascii_digit()) {
                    seg.surface = widen_str(&seg.surface);
                }
                continue;
            }
            if !seg
                .words
                .iter()
                .any(|w| w.surface.bytes().any(|b| b.is_ascii_digit()))
            {
                if seg.surface.bytes().any(|b| b.is_ascii_digit()) {
                    seg.surface = widen_str(&seg.surface);
                }
                continue;
            }
            let joined: String = seg.words.iter().map(|w| w.surface.as_str()).collect();
            let jbytes = joined.as_bytes();
            let mut widen_byte = vec![false; jbytes.len()];
            let mut i = 0;
            while i < jbytes.len() {
                if jbytes[i].is_ascii_alphanumeric() {
                    let start = i;
                    let mut has_alpha = false;
                    while i < jbytes.len() && jbytes[i].is_ascii_alphanumeric() {
                        if jbytes[i].is_ascii_alphabetic() {
                            has_alpha = true;
                        }
                        i += 1;
                    }
                    if !has_alpha {
                        for flag in &mut widen_byte[start..i] {
                            *flag = true;
                        }
                    }
                } else {
                    i += 1;
                }
            }
            let mut off = 0;
            seg.surface.clear();
            for w in &mut seg.words {
                let wlen = w.surface.len();
                if widen_byte[off..off + wlen].iter().any(|&f| f) {
                    let mut out = String::with_capacity(wlen * 2);
                    for (rel, ch) in w.surface.char_indices() {
                        if widen_byte[off + rel] && ch.is_ascii_digit() {
                            out.push(char::from_u32(u32::from(ch) + 0xFEE0).unwrap_or(ch));
                        } else {
                            out.push(ch);
                        }
                    }
                    w.surface = out;
                }
                seg.surface.push_str(&w.surface);
                off += wlen;
            }
        }
    }
}

impl Converter {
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
        let best_spans: Vec<(usize, usize, &Word)> = spans(best).collect();
        let word_spans_c: Vec<(usize, usize, &Word)> = spans(c).collect();
        word_spans_c
            .iter()
            .enumerate()
            .any(|(i, &(g_start, g_end, w))| {
                if w.lid != given || w.rid != given {
                    return false;
                }
                let after_family = i > 0 && word_spans_c[i - 1].2.rid == family;
                let left_is_kanji = i.checked_sub(1).is_some_and(|p| {
                    word_spans_c[p]
                        .2
                        .surface
                        .chars()
                        .next_back()
                        .is_some_and(is_kanji)
                });
                let right_is_kanji = word_spans_c
                    .get(i + 1)
                    .is_some_and(|n| n.2.surface.chars().next().is_some_and(is_kanji));
                // Do not decompose a single lexicalized all-kanji word already in
                // `best` (e.g. 唖娘 -> 忍 + 娘) using a given-name homophone.
                let splits_best_kanji_word = best_spans.iter().any(|&(bs, be, bw)| {
                    bs <= g_start
                        && g_end <= be
                        && (be - bs) > (g_end - g_start)
                        && bw.surface.chars().all(is_kanji)
                });
                // Do not turn a trailing 1-mora kana suffix/particle after a kanji
                // noun (e.g. 北斗ら -> 北斗羅) into a given name.
                let replaces_trailing_kana_suffix = !right_is_kanji
                    && w.reading.chars().count() == 1
                    && best_spans.iter().any(|&(bs, be, bw)| {
                        bs == g_start && be == g_end && bw.surface == w.reading
                    });
                let in_kanji_compound = (left_is_kanji || right_is_kanji)
                    && !splits_best_kanji_word
                    && !replaces_trailing_kana_suffix;
                !after_family
                    && !in_kanji_compound
                    && !best_spans.iter().any(|&(_, _, b)| b.surface == w.surface)
            })
    }

    /// Rejects out-of-pool neural generations that fall back to phonetic
    /// katakana (unspelled, or fragmented into multiple katakana pieces) over a
    /// span where `best` already has a single kanji-containing dictionary word
    /// (such as 暁に船を出だす -> 暁に船をイダス).
    fn replaces_single_kanji_word_with_katakana(
        &self,
        generated_surface: &str,
        spelled: Option<&Conversion>,
        best: &Conversion,
    ) -> bool {
        let is_kanji = |ch: char| matches!(ch, '一'..='鿿' | '々');
        let is_katakana = |ch: char| matches!(ch, 'ァ'..='ヺ' | 'ー');
        let best_surface = best.surface();
        if best_surface == generated_surface {
            return false;
        }
        // Locate the differing character window on `generated_surface` vs `best_surface`.
        let prefix_chars = best_surface
            .chars()
            .zip(generated_surface.chars())
            .take_while(|(a, b)| a == b)
            .count();
        let best_rem: Vec<char> = best_surface.chars().skip(prefix_chars).collect();
        let gen_rem: Vec<char> = generated_surface.chars().skip(prefix_chars).collect();
        let suffix_chars = best_rem
            .iter()
            .rev()
            .zip(gen_rem.iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let gen_diff = &gen_rem[..gen_rem.len() - suffix_chars];
        let best_diff = &best_rem[..best_rem.len() - suffix_chars];
        if gen_diff.len() < 2
            || !gen_diff.iter().all(|&c| is_katakana(c))
            || !best_diff.iter().copied().any(is_kanji)
        {
            return false;
        }
        match spelled {
            None => {
                // Unspelled pure-katakana replacement over kanji: check whether
                // `best` covered the differing surface window within a single
                // kanji-containing dictionary word.
                let prefix_bytes: usize = best_surface
                    .chars()
                    .take(prefix_chars)
                    .map(char::len_utf8)
                    .sum();
                let diff_bytes: usize = best_diff.iter().copied().map(char::len_utf8).sum();
                let diff_end = prefix_bytes + diff_bytes;
                let mut cur = 0usize;
                for w in best.segments.iter().flat_map(|s| &s.words) {
                    let next = cur + w.surface.len();
                    if cur <= prefix_bytes && diff_end <= next {
                        return w.cost < 11_500 && w.surface.chars().any(is_kanji);
                    }
                    cur = next;
                }
                false
            }
            Some(c) => {
                // Spelled out-of-pool katakana replacement: reject when `c`
                // replaces a single kanji+okurigana dictionary word in `best`
                // with fragmented katakana pieces or a much costlier katakana
                // homophone (e.g. 暁に船を出だす -> 暁に船をイダス).
                let best_words: Vec<(usize, usize, &Word)> = spans(best).collect();
                let gen_words: Vec<(usize, usize, &Word)> = spans(c).collect();
                best_words.iter().any(|&(bs, be, bw)| {
                    bw.cost < 11_500
                        && bw.surface.chars().any(is_kanji)
                        && bw.surface.chars().any(|ch| matches!(ch, 'ぁ'..='ゖ'))
                        && {
                            let covering: Vec<_> = gen_words
                                .iter()
                                .filter(|&&(gs, ge, _)| gs < be && bs < ge)
                                .collect();
                            !covering.is_empty()
                                && (covering.len() >= 2 || c.cost > best.cost.saturating_add(1_200))
                                && covering.first().is_some_and(|&&(gs, _, _)| gs == bs)
                                && covering.last().is_some_and(|&&(_, ge, _)| ge == be)
                                && covering
                                    .iter()
                                    .all(|&&(_, _, gw)| gw.surface.chars().all(is_katakana))
                        }
                })
            }
        }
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

type SplitState<K, V> = fn(&mut Decisions) -> (&mut Vec<(K, Scored<V>)>, &mut Vec<K>);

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
                    drop(st);
                    crate::rerank_scores::record(|| hit.1);
                    return hit.0;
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
            outcome: Option<Scored<V>>,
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
        let (result, scores) = if crate::rerank_scores::enabled() {
            crate::rerank_scores::capture(compute)
        } else {
            (compute(), Vec::new())
        };
        // A cancelled run may have stopped early, so it is not remembered.
        if !crate::cancel::is_cancelled() {
            done.outcome = Some((result.clone(), scores.clone()));
        }
        crate::rerank_scores::record(|| scores);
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
            crate::rerank_scores::enabled(),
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
        let key: GenerateKey = std::sync::Arc::new((
            text.to_string(),
            left_context.to_string(),
            best.cost,
            words,
            crate::rerank_scores::enabled(),
        ));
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
        let key: FastKey = std::sync::Arc::new((
            text.to_string(),
            left_context.to_string(),
            res.to_vec(),
            crate::rerank_scores::enabled(),
        ));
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
        // Splitting a single lexicalized all-kanji word already in `best` or
        // replacing a trailing 1-mora kana suffix with a given-name POS entry
        // is rejected even next to kanji.
        let word = |r: &str, s: &str, lid: u16, rid: u16| Word {
            reading: r.into(),
            surface: s.into(),
            lid,
            rid,
            cost: 5000,
            learned: false,
            user: false,
        };
        let lexical_best = Conversion {
            segments: vec![Segment {
                reading: "おしむすめ".into(),
                surface: "唖娘".into(),
                words: vec![word("おしむすめ", "唖娘", conv.noun_pos, conv.noun_pos)],
            }],
            cost: 5000,
        };
        let split_given = Conversion {
            segments: vec![Segment {
                reading: "おしむすめ".into(),
                surface: "忍娘".into(),
                words: vec![
                    word("おし", "忍", given, given),
                    word("むすめ", "娘", conv.noun_pos, conv.noun_pos),
                ],
            }],
            cost: 7000,
        };
        assert!(conv.adds_lone_given_name(&split_given, &lexical_best));
        let suffix_best = Conversion {
            segments: vec![Segment {
                reading: "ほくとらの".into(),
                surface: "北斗らの".into(),
                words: vec![
                    word("ほくと", "北斗", conv.noun_pos, conv.noun_pos),
                    word("ら", "ら", conv.noun_pos, conv.noun_pos),
                    word("の", "の", conv.noun_pos, conv.noun_pos),
                ],
            }],
            cost: 5000,
        };
        let suffix_given = Conversion {
            segments: vec![Segment {
                reading: "ほくとらの".into(),
                surface: "北斗羅の".into(),
                words: vec![
                    word("ほくと", "北斗", conv.noun_pos, conv.noun_pos),
                    word("ら", "羅", given, given),
                    word("の", "の", conv.noun_pos, conv.noun_pos),
                ],
            }],
            cost: 7000,
        };
        assert!(conv.adds_lone_given_name(&suffix_given, &suffix_best));
        // Out-of-pool fragmented katakana replacing a single kanji+okurigana verb is rejected.
        let boat_best = spell("あかつきにふねをいだす", "暁に船を出だす");
        let boat_gen = conv.spell("あかつきにふねをいだす", "暁に船をイダス");
        assert!(conv.replaces_single_kanji_word_with_katakana(
            "暁に船をイダス",
            boat_gen.as_ref(),
            &boat_best,
        ));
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
    fn bridge_keeps_each_local_edit_once() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/system.dict");
        let Ok(dict) = crate::Dictionary::open(path) else {
            return;
        };
        let conv = Converter::new(dict);
        let text = "こうざをかいせつした";
        // Force common boundaries. A real dictionary may also encode the
        // entire phrase as one indivisible word.
        let path = |noun: &str, verb: &str| {
            let words = [
                ("こうざ", noun),
                ("を", "を"),
                ("かいせつ", verb),
                ("した", "した"),
            ]
            .map(|(reading, surface)| Word {
                reading: reading.into(),
                surface: surface.into(),
                lid: 0,
                rid: 0,
                cost: 0,
                learned: false,
                user: false,
            });
            Conversion {
                segments: conv.segment(words.to_vec(), &[]),
                cost: conv.dict.connection(0, 0) * 5,
            }
        };
        let mut results = vec![
            path("口座", "開設"),
            path("講座", "解説"),
            path("口座", "解説"),
        ];
        conv.bridge_edits(&mut results, 0, text);
        let mut surfaces: Vec<_> = results.iter().map(Conversion::surface).collect();
        surfaces.sort();
        let mut expected = [
            "口座を開設した",
            "講座を解説した",
            "口座を解説した",
            "講座を開設した",
        ];
        expected.sort();
        assert_eq!(surfaces, expected);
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
    fn ordering_keeps_the_anchor_and_tracks_the_winner() {
        let mut candidates = ["a", "b", "c", "d"].map(|s| sample_conversion(s, 0, 0));
        let choice = FastDecision::RankedPick {
            index: 1,
            order: vec![0, 2, 2, 99, 3, 1],
        };
        assert_eq!(
            choice.apply_order(&mut candidates),
            Some(FastDecision::Pick(3))
        );
        assert_eq!(
            candidates.each_ref().map(Conversion::surface),
            ["a", "c", "d", "b"]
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

    #[test]
    fn context_digit_widening_skips_ascii_alphanumeric_tokens() {
        let make = |surface: &str| Conversion {
            segments: vec![Segment {
                reading: "てすと".into(),
                surface: surface.into(),
                words: vec![Word {
                    reading: "てすと".into(),
                    surface: surface.into(),
                    lid: 0,
                    rid: 0,
                    cost: 0,
                    learned: false,
                    user: false,
                }],
            }],
            cost: 0,
        };
        let mut res = vec![
            make("2026年10個"),
            make("Windows11とv2とB5で3回"),
            Conversion {
                segments: vec![Segment {
                    reading: "ぱいそんさんじゅう".into(),
                    surface: "Python30".into(),
                    words: vec![
                        Word {
                            reading: "ぱいそん".into(),
                            surface: "Python".into(),
                            lid: 0,
                            rid: 0,
                            cost: 0,
                            learned: false,
                            user: false,
                        },
                        Word {
                            reading: "さんじゅう".into(),
                            surface: "30".into(),
                            lid: 0,
                            rid: 0,
                            cost: 0,
                            learned: false,
                            user: false,
                        },
                    ],
                }],
                cost: 0,
            },
        ];
        widen_conversions_for_context("てすと", "第１回", &mut res);
        assert_eq!(res[0].surface(), "２０２６年１０個");
        assert_eq!(res[1].surface(), "Windows11とv2とB5で３回");
        assert_eq!(res[2].surface(), "Python30");
        assert_eq!(res[2].segments[0].words[0].surface, "Python");
        assert_eq!(res[2].segments[0].words[1].surface, "30");
    }
}
