//! Conversion entry points: best and N-best conversions, typo scoring,
//! spelling, learning and per-segment candidates.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;

use crate::converter::extras::Origin;
use crate::converter::{Conversion, Converter, Word};

use super::{
    BOS, CostPrefix, CostReuse, EOS, Lattice, MAX_HOMOPHONE_CANDIDATES, NONE, UNKNOWN_CHAR_COST,
    ascii_hyphens, repeated_kanji_in_words, with_viterbi_scratch,
};

type RawPoolResult = (Vec<(i32, String, Vec<Rc<Word>>)>, usize);

impl Converter {
    /// Returns kana byte ranges `(start, end)` on the Viterbi best path where
    /// `connection(prev, node) + node.wcost >= min_step_cost`, indicating a
    /// likely typo-damaged region.
    pub fn suspicious_kana_spans(&self, text: &str, min_step_cost: i32) -> Vec<(usize, usize)> {
        if text.is_empty() {
            return Vec::new();
        }
        if self.active_context_stats(text, &[], "").is_none() {
            let extras = self.extras_in_context(text, "");
            if let Some((_, _, spans)) =
                self.convert_single_incremental(text, &extras, "", Some(min_step_cost))
            {
                return spans;
            }
        }
        self.with_suspicious_path(text, min_step_cost, |_, _, spans| spans)
            .unwrap_or_default()
    }

    /// Runs a single lattice + Viterbi pass to return both the best conversion
    /// and any high-cost spans along that path.
    pub fn convert_with_suspicious_spans(
        &self,
        text: &str,
        min_step_cost: i32,
    ) -> (Option<Conversion>, Vec<(usize, usize)>) {
        self.convert_with_suspicious_spans_in_context(text, "", min_step_cost)
    }

    /// Like [`convert_with_suspicious_spans`], applying `left_context` to the
    /// lattice in the same single pass.
    pub(crate) fn convert_with_suspicious_spans_in_context(
        &self,
        text: &str,
        left_context: &str,
        min_step_cost: i32,
    ) -> (Option<Conversion>, Vec<(usize, usize)>) {
        if text.is_empty() {
            return (None, Vec::new());
        }
        if self.active_context_stats(text, &[], left_context).is_none() {
            let extras = self.extras_in_context(text, left_context);
            if let Some((words, cost, spans)) =
                self.convert_single_incremental(text, &extras, left_context, Some(min_step_cost))
            {
                let segments = self.segment(words, &[]);
                return (Some(Conversion { segments, cost }), spans);
            }
        }
        self.with_suspicious_path_in_context(
            text,
            left_context,
            min_step_cost,
            |lat, path, spans| {
                let segments = self.segment(self.to_words(lat, text, path), &[]);
                let conversion = Conversion {
                    segments,
                    cost: lat.nodes[EOS as usize].best,
                };
                (Some(conversion), spans)
            },
        )
        .unwrap_or_default()
    }

    /// Finds the best path for `text` and the spans along it whose step
    /// costs at least `min_step_cost`, and passes them to `f` with the lattice.
    fn with_suspicious_path<R>(
        &self,
        text: &str,
        min_step_cost: i32,
        f: impl FnOnce(&Lattice<'_>, &[u32], Vec<(usize, usize)>) -> R,
    ) -> Option<R> {
        self.with_suspicious_path_in_context(text, "", min_step_cost, f)
    }

    fn with_suspicious_path_in_context<R>(
        &self,
        text: &str,
        left_context: &str,
        min_step_cost: i32,
        f: impl FnOnce(&Lattice<'_>, &[u32], Vec<(usize, usize)>) -> R,
    ) -> Option<R> {
        if text.is_empty() {
            return None;
        }
        let extras = self.extras_in_context(text, left_context);
        let mut lat = self.build_lattice_in_context(text, &[], &extras, left_context);
        self.viterbi(&mut lat);
        let path = self.best_path(&lat)?;
        let mut spans = Vec::new();
        let mut prev_rid = lat.nodes[BOS as usize].rid;
        let mut prev_start = 0usize;
        for &id in &path {
            let node = &lat.nodes[id as usize];
            let step = self.dict.connection(prev_rid, node.lid) + node.wcost;
            if step >= min_step_cost {
                spans.push((prev_start, node.end));
            }
            prev_rid = node.rid;
            prev_start = node.start;
        }
        let eos_step = self.dict.connection(prev_rid, lat.nodes[EOS as usize].lid);
        if eos_step >= min_step_cost {
            spans.push((prev_start, text.len()));
        }
        Some(f(&lat, &path, spans))
    }

    /// Scores typo variants against the same history, checking its file once.
    pub(crate) fn score_typos<T>(
        &self,
        evaluate: impl FnOnce(&mut dyn FnMut(&str) -> i32) -> T,
    ) -> T {
        self.score_typos_bounded(|score| evaluate(&mut |text| score(text, i32::MAX)))
    }

    /// Like [`score_typos`], but each call supplies an exclusive `upper_bound`:
    /// any variant with cost `>= upper_bound` may return any value `>= upper_bound`.
    pub(crate) fn score_typos_bounded<T>(
        &self,
        evaluate: impl FnOnce(&mut dyn FnMut(&str, i32) -> i32) -> T,
    ) -> T {
        let mut history =
            (self.learning_enabled() && self.history_active.load(Relaxed)).then(|| self.history());
        if let Some(h) = history.as_mut() {
            h.reload_if_stale();
        }
        // Lock `user_dict` after `history` (matching `learned_extras_into`) and
        // hold it once across every typo variant instead of locking per variant.
        let user_dict = (history.as_ref().is_some_and(|h| !h.is_empty())
            && !self.private_mode()
            && self.user_dict_active.load(Relaxed))
        .then(|| self.user_dict());
        let mut extras = Vec::new();
        let mut hits = Vec::new();
        // The first text scored (what was typed) is the base the variants
        // share a prefix with.
        let mut base: Option<CostPrefix> = None;
        let mut suffix_ready = false;
        let mut keys = Vec::new();
        with_viterbi_scratch(|scratch| {
            let mut lat = std::mem::take(&mut scratch.cost_lattice);
            let mut suffix = std::mem::take(&mut scratch.suffix);
            suffix.reset();
            let res = evaluate(&mut |text, upper_bound| {
                if let Some(h) = history.as_ref() {
                    self.learned_extras_with_user_dict(
                        text,
                        "",
                        h,
                        user_dict.as_deref(),
                        &mut extras,
                        &mut hits,
                    );
                } else {
                    extras.clear();
                }
                // An unresolved ASCII key prevents suffix reuse. Once a
                // complete kana candidate arrives, retain its exact lattice
                // instead. The caller still compares against the typed cost.
                if let Some(record) = &mut base
                    && record.kana_prefix_len != record.text.len()
                    && !text.is_empty()
                    && text.len() <= 256
                    && text.chars().all(super::is_kana)
                {
                    record.reset(text, &extras);
                    suffix_ready = false;
                    return self.build_and_score_cost_lattice(
                        text,
                        &extras,
                        &mut lat,
                        scratch,
                        CostReuse::Record(record),
                    );
                }
                // The first lattice still holds all its nodes until the
                // second call. Avoid a reverse sweep for standalone costs.
                if let Some(base) = &base
                    && !suffix_ready
                {
                    suffix.record(&self.dict, base, &mut lat);
                    suffix_ready = true;
                }
                let reuse = match &mut base {
                    Some(base) => {
                        let shared = base.shared_len(text, &extras, &mut keys);
                        if let Some(cost) =
                            suffix.score(&self.dict, base, text, shared, &extras, upper_bound)
                        {
                            return cost;
                        }
                        match shared {
                            0 => CostReuse::None,
                            shared => CostReuse::From(base, shared),
                        }
                    }
                    None => {
                        let record = base.insert(CostPrefix::default());
                        record.reset(text, &extras);
                        CostReuse::Record(record)
                    }
                };
                self.build_and_score_cost_lattice(text, &extras, &mut lat, scratch, reuse)
            });
            scratch.cost_lattice = lat;
            scratch.suffix = suffix;
            res
        })
    }

    /// Convert `text` (hiragana) into up to `n` whole-sentence candidates.
    /// `boundaries` are byte offsets that segments must break at (user-resized
    /// bunsetsu); pass `&[]` for automatic segmentation.
    pub fn convert(&self, text: &str, boundaries: &[usize], n: usize) -> Vec<Conversion> {
        self.convert_pool_in_context(text, boundaries, "", n, false)
    }

    pub(in crate::converter) fn convert_pool_in_context(
        &self,
        text: &str,
        boundaries: &[usize],
        left_context: &str,
        n: usize,
        expand_homophones: bool,
    ) -> Vec<Conversion> {
        if text.is_empty() {
            return Vec::new();
        }
        let single = n == 1
            && boundaries.is_empty()
            && self
                .active_context_stats(text, boundaries, left_context)
                .is_none();
        let dynamic = self.mutable_extras_in_context(text, left_context);
        // ASCII spellings depend on the keys typed in this composition.
        // Cache only pure kana, with no learned, user or external edges.
        let cacheable = single
            && left_context.is_empty()
            && dynamic.is_empty()
            && text.len() <= 96
            && !self.private_mode()
            && text.chars().all(super::is_kana);
        let english = self.english_words_enabled();
        if cacheable
            && let Ok(last) = self.last_kana.try_lock()
            && let Some((reading, enabled, best)) = last.as_ref()
            && *enabled == english
            && reading == text
        {
            return vec![best.clone()];
        }
        let mut extras = self.append_system_extras(text, left_context, dynamic);
        if n > 1 && boundaries.is_empty() {
            self.traditional_extras(text, &mut extras);
            self.contracted_counter_extras(text, &mut extras);
        }

        if single
            && let Some((words, cost, _)) =
                self.convert_single_incremental(text, &extras, left_context, None)
        {
            let segments = self.segment(words, boundaries);
            let best = Conversion { segments, cost };
            if cacheable
                && let Ok(mut last) = self.last_kana.try_lock()
                && !self.private_mode()
                && english == self.english_words_enabled()
            {
                *last = Some((text.to_owned(), english, best.clone()));
            }
            return vec![best];
        }
        let mut lat = self.build_for_search(text, boundaries, &extras, left_context, n == 1);
        self.viterbi(&mut lat);
        if n == 1 {
            let Some(path) = self.best_path(&lat) else {
                return Vec::new();
            };
            let segments = self.segment(self.to_words(&lat, text, &path), boundaries);
            return vec![Conversion {
                segments,
                cost: lat.nodes[EOS as usize].best,
            }];
        }
        let initial_cap = n.min(MAX_HOMOPHONE_CANDIDATES);
        let mut seen = HashSet::with_capacity(initial_cap);
        let mut res = Vec::with_capacity(initial_cap);
        let mut limit = n;
        let maximum = if expand_homophones {
            n.max(MAX_HOMOPHONE_CANDIDATES)
        } else {
            n
        };
        let mut surface_buf = String::with_capacity(text.len());
        let text_has_prolonged = text.contains('ー');
        let mut index = 0usize;
        self.for_each_nbest_path(&lat, maximum.saturating_mul(3), |cost, path| {
            if index >= limit.saturating_mul(3) {
                return false;
            }
            index += 1;
            // Fast path: assemble the raw surface into a reusable buffer and
            // skip duplicate paths before allocating `Word`s and running
            // `to_words()`. Only fall back when the path could be rewritten by
            // `ascii_hyphens` (contains both `ー` and an ASCII byte).
            surface_buf.clear();
            for &id in path {
                let nd = &lat.nodes[id as usize];
                surface_buf.push_str(
                    std::str::from_utf8(nd.surface_bytes)
                        .unwrap_or_else(|_| &text[nd.start..nd.end]),
                );
            }
            let maybe_ascii_hyphen = text_has_prolonged
                && surface_buf.contains('ー')
                && surface_buf.bytes().any(|b| b.is_ascii_alphanumeric());
            let words = if maybe_ascii_hyphen {
                // Compare candidates after applying the displayed hyphens.
                let mut words = self.to_words(&lat, text, path);
                ascii_hyphens(&mut words);
                surface_buf.clear();
                for word in &words {
                    surface_buf.push_str(&word.surface);
                }
                Some(words)
            } else {
                None
            };
            if !seen.contains(&surface_buf) {
                seen.insert(surface_buf.clone());
                let words = words.unwrap_or_else(|| self.to_words(&lat, text, path));
                let segments = self.segment(words, boundaries);
                let candidate = Conversion { segments, cost };
                if expand_homophones
                    && res.is_empty()
                    && let Some((_, occurrences)) = candidate.repeated_kanji_reading()
                {
                    let chars = text.chars().count();
                    if (occurrences >= 3 && chars <= 40) || chars <= 24 {
                        // Several occurrences can require several simultaneous replacements.
                        limit = limit.max(if occurrences >= 4 {
                            MAX_HOMOPHONE_CANDIDATES
                        } else {
                            64
                        });
                    }
                }
                res.push(candidate);
                if res.len() >= limit {
                    return false;
                }
            }
            true
        });
        res
    }

    /// Build drafts around independent joins on the dictionary spine. Each
    /// alternative arrives at the join via its own optimal prefix and shares
    /// the suffix. A cheap ambiguity early in a sentence cannot multiply the
    /// work at later joins. The language model can still propose joint edits.
    #[cfg(test)]
    pub(in crate::converter) fn join_drafts(
        &self,
        text: &str,
        left_context: &str,
        limit: usize,
    ) -> Vec<Conversion> {
        let extras = self.extras_in_context(text, left_context);
        let mut lat = self.build_lattice_in_context(text, &[], &extras, left_context);
        self.viterbi(&mut lat);
        self.join_drafts_on_lattice(text, &lat, limit)
    }

    pub(in crate::converter) fn join_drafts_on_lattice(
        &self,
        text: &str,
        lat: &Lattice<'_>,
        limit: usize,
    ) -> Vec<Conversion> {
        let Some(spine) = self.best_path(lat) else {
            return Vec::new();
        };
        let best_cost = lat.nodes[EOS as usize].best;
        let mut edges = Vec::new();
        for (join, &winner) in spine.iter().enumerate() {
            let next = spine.get(join + 1).copied().unwrap_or(EOS);
            let node = &lat.nodes[next as usize];
            for id in lat.ends_at(node.start) {
                let prev = &lat.nodes[id as usize];
                if id == winner || prev.best == i32::MAX {
                    continue;
                }
                let cost = prev
                    .best
                    .saturating_add(self.dict.connection(prev.rid, node.lid))
                    .saturating_add(node.wcost);
                let delta = cost.saturating_sub(node.best);
                if delta <= 3200 {
                    edges.push((delta, join, Reverse(id)));
                }
            }
        }
        edges.sort_unstable();
        let mut out = Vec::with_capacity(limit);
        let mut seen = Vec::with_capacity(limit);
        let mut path = Vec::with_capacity(spine.len());
        let mut surface = String::with_capacity(text.len());
        let mut add = |path: &[u32], cost| {
            surface.clear();
            for &id in path {
                surface.push_str(lat.nodes[id as usize].surface());
            }
            if seen.contains(&surface) {
                return false;
            }
            let segments = self.segment(self.to_words(lat, text, path), &[]);
            seen.push(surface.clone());
            out.push(Conversion { segments, cost });
            seen.len() >= limit
        };
        if add(&spine, best_cost) {
            return out;
        }
        for (delta, join, Reverse(mut id)) in edges.into_iter().take(limit * 4) {
            path.clear();
            while id != BOS {
                path.push(id);
                id = lat.nodes[id as usize].best_prev;
            }
            path.reverse();
            path.extend_from_slice(&spine[join + 1..]);
            if add(&path, best_cost.saturating_add(delta)) {
                break;
            }
        }
        out
    }

    /// Like [`Converter::convert_pool_in_context`], returning unsegmented
    /// `(cost, surface, words)` candidates so `diverse()` can filter a large
    /// reranker pool before allocating bunsetsu [`Segment`]s for discarded items.
    #[cfg(test)]
    pub(in crate::converter) fn convert_raw_pool_in_context(
        &self,
        text: &str,
        boundaries: &[usize],
        left_context: &str,
        n: usize,
        expand_homophones: bool,
    ) -> Vec<(i32, String, Vec<Rc<Word>>)> {
        self.convert_raw_pool_inner(text, boundaries, left_context, n, expand_homophones, false)
            .0
    }

    pub(in crate::converter) fn convert_raw_pool_for_rerank(
        &self,
        text: &str,
        boundaries: &[usize],
        left_context: &str,
        n: usize,
        expand_homophones: bool,
    ) -> RawPoolResult {
        self.convert_raw_pool_inner(text, boundaries, left_context, n, expand_homophones, true)
    }

    fn convert_raw_pool_inner(
        &self,
        text: &str,
        boundaries: &[usize],
        left_context: &str,
        n: usize,
        expand_homophones: bool,
        include_local_alts: bool,
    ) -> RawPoolResult {
        if text.is_empty() || n == 0 {
            return (Vec::new(), 0);
        }
        let extras = self.extras_in_context(text, left_context);
        let mut lat = self.build_lattice_in_context(text, boundaries, &extras, left_context);
        self.viterbi(&mut lat);
        self.convert_raw_pool_on_lattice(
            text,
            boundaries,
            &lat,
            n,
            expand_homophones,
            include_local_alts,
        )
    }

    pub(in crate::converter) fn convert_raw_pool_on_lattice(
        &self,
        text: &str,
        boundaries: &[usize],
        lat: &Lattice<'_>,
        n: usize,
        expand_homophones: bool,
        include_local_alts: bool,
    ) -> RawPoolResult {
        if text.is_empty() || n == 0 {
            return (Vec::new(), 0);
        }
        if n == 1 {
            let Some(path) = self.best_path(lat) else {
                return (Vec::new(), 0);
            };
            let mut words = self.to_words(lat, text, &path);
            ascii_hyphens(&mut words);
            let surface: String = words.iter().map(|w| w.surface.as_str()).collect();
            return (
                vec![(
                    lat.nodes[EOS as usize].best,
                    surface,
                    words.into_iter().map(Rc::new).collect(),
                )],
                1,
            );
        }
        let initial_cap = n.min(MAX_HOMOPHONE_CANDIDATES);
        // Small draft pools fit in a linear scan. Compare against the stored
        // surfaces directly to avoid a second String allocation and two hashes.
        let mut seen = (n > 24).then(|| HashSet::with_capacity(initial_cap));
        let mut res: Vec<(i32, String, Vec<Rc<Word>>)> = Vec::with_capacity(initial_cap);
        let mut limit = n;
        let maximum = if expand_homophones {
            n.max(MAX_HOMOPHONE_CANDIDATES)
        } else {
            n
        };
        let mut surface_buf = String::with_capacity(text.len());
        let text_has_prolonged = text.contains('ー');
        // Paths in the reranking pool commonly differ by just one word.
        // Share node strings until the final candidates have been selected.
        let mut cached = vec![None::<Rc<Word>>; lat.nodes.len()];
        let mut index = 0usize;
        self.for_each_nbest_path(lat, maximum.saturating_mul(3), |cost, path| {
            if index >= limit.saturating_mul(3) {
                return false;
            }
            index += 1;
            surface_buf.clear();
            for &id in path {
                let nd = &lat.nodes[id as usize];
                surface_buf.push_str(
                    std::str::from_utf8(nd.surface_bytes)
                        .unwrap_or_else(|_| &text[nd.start..nd.end]),
                );
            }
            let maybe_ascii_hyphen = text_has_prolonged
                && surface_buf.contains('ー')
                && surface_buf.bytes().any(|b| b.is_ascii_alphanumeric());
            let duplicate = |s: &str| match &seen {
                Some(set) => set.contains(s),
                None => res.iter().any(|(_, surface, _)| surface == s),
            };
            let (words, surface) = if maybe_ascii_hyphen {
                let mut words = self.to_words(lat, text, path);
                ascii_hyphens(&mut words);
                let surface: String = words.iter().map(|w| w.surface.as_str()).collect();
                if duplicate(&surface) {
                    return true;
                }
                (words.into_iter().map(Rc::new).collect(), surface)
            } else {
                if duplicate(&surface_buf) {
                    return true;
                }
                let mut words = Vec::with_capacity(path.len());
                for &id in path {
                    let slot = &mut cached[id as usize];
                    if let Some(word) = slot.as_ref() {
                        words.push(Rc::clone(word));
                        continue;
                    }
                    let word = lat.nodes[id as usize].to_word(text);
                    if let Some(parts) = self.split_motion_compound(&word) {
                        words.extend(parts.into_iter().map(Rc::new));
                    } else {
                        words.push(Rc::clone(slot.insert(Rc::new(word))));
                    }
                }
                (words, surface_buf.clone())
            };
            if seen.as_mut().is_none_or(|set| set.insert(surface.clone())) {
                if expand_homophones
                    && res.is_empty()
                    && let Some((_, occurrences)) = repeated_kanji_in_words(&words)
                {
                    let chars = text.chars().count();
                    if (occurrences >= 3 && chars <= 40) || chars <= 24 {
                        limit = limit.max(if occurrences >= 4 {
                            MAX_HOMOPHONE_CANDIDATES
                        } else {
                            64
                        });
                    }
                }
                if limit > 24 && seen.is_none() {
                    // Repeated homophones can expand a small initial pool.
                    let mut set = HashSet::with_capacity(limit);
                    set.insert(surface.clone());
                    seen = Some(set);
                }
                res.push((cost, surface, words));
                if res.len() >= limit {
                    return false;
                }
            }
            true
        });
        // Harvest local spine confusion-set alternatives so multi-clause sentences
        // cannot starve late homophones out of the candidate pool via early
        // combinatorial explosion. Insert them right after `n` (before any
        // repeated-homophone tail) so `diverse_raw` always considers them.
        let mut diverse_len = n.min(res.len());
        if include_local_alts
            && n > 1
            && boundaries.is_empty()
            && !res.is_empty()
            && let Some(spine) = self.best_path(lat)
        {
            let insert_at = diverse_len;
            let mut harvested: Vec<(i32, String, Vec<Rc<Word>>)> = Vec::new();
            let best_cost = lat.nodes[EOS as usize].best;
            let spine_starts: Vec<usize> = spine
                .iter()
                .map(|&id| lat.nodes[id as usize].start)
                .collect();
            let mut local_alts: Vec<(i32, usize, usize, [u32; 4], usize)> = Vec::new();
            for join_idx in 0..spine.len() {
                let winner = spine[join_idx];
                let next_id = spine.get(join_idx + 1).copied().unwrap_or(EOS);
                let next_node = &lat.nodes[next_id as usize];
                let mut per_join: [(i32, usize, [u32; 4], usize); 2] =
                    [(i32::MAX, 0, [0; 4], 0); 2];
                let mut per_join_len = 0usize;
                for alt_id in lat.ends_at(next_node.start) {
                    if alt_id == winner {
                        continue;
                    }
                    let alt_node = &lat.nodes[alt_id as usize];
                    if alt_node.best == i32::MAX {
                        continue;
                    }
                    let approx_delta = alt_node
                        .best
                        .saturating_add(self.dict.connection(alt_node.rid, next_node.lid))
                        .saturating_add(next_node.wcost)
                        .saturating_sub(next_node.best);
                    if !(0..=2800).contains(&approx_delta) {
                        continue;
                    }
                    let mut branch = [0u32; 4];
                    let mut blen = 0usize;
                    let mut cur_id = alt_id;
                    let mut matched_s = None;
                    while blen < 4 {
                        let cnode = &lat.nodes[cur_id as usize];
                        branch[blen] = cur_id;
                        blen += 1;
                        if cur_id == BOS {
                            matched_s = None;
                            break;
                        }
                        if let Ok(s_idx) = spine_starts[..=join_idx].binary_search(&cnode.start) {
                            matched_s = Some(s_idx);
                            break;
                        }
                        let prev = cnode.best_prev;
                        if prev == NONE || prev == BOS {
                            if prev == BOS && cnode.start == 0 {
                                matched_s = Some(0);
                            }
                            break;
                        }
                        cur_id = prev;
                    }
                    let Some(s_idx) = matched_s else {
                        continue;
                    };
                    let prev_rid = if s_idx == 0 {
                        lat.nodes[BOS as usize].rid
                    } else {
                        lat.nodes[spine[s_idx - 1] as usize].rid
                    };
                    let mut branch_cost = 0i32;
                    let mut rid = prev_rid;
                    for &bid in branch[..blen].iter().rev() {
                        let bnode = &lat.nodes[bid as usize];
                        branch_cost = branch_cost
                            .saturating_add(self.dict.connection(rid, bnode.lid))
                            .saturating_add(bnode.wcost);
                        rid = bnode.rid;
                    }
                    branch_cost =
                        branch_cost.saturating_add(self.dict.connection(rid, next_node.lid));
                    let mut spine_slice_cost = 0i32;
                    let mut srid = prev_rid;
                    for &sid in &spine[s_idx..=join_idx] {
                        let snode = &lat.nodes[sid as usize];
                        spine_slice_cost = spine_slice_cost
                            .saturating_add(self.dict.connection(srid, snode.lid))
                            .saturating_add(snode.wcost);
                        srid = snode.rid;
                    }
                    spine_slice_cost =
                        spine_slice_cost.saturating_add(self.dict.connection(srid, next_node.lid));
                    let delta = branch_cost.saturating_sub(spine_slice_cost);
                    if !(0..=2800).contains(&delta) {
                        continue;
                    }
                    if per_join_len == 2 && delta >= per_join[1].0 {
                        continue;
                    }
                    if per_join_len == 0 {
                        per_join[0] = (delta, s_idx, branch, blen);
                        per_join_len = 1;
                    } else if per_join_len == 1 {
                        if delta < per_join[0].0 {
                            per_join[1] = per_join[0];
                            per_join[0] = (delta, s_idx, branch, blen);
                        } else {
                            per_join[1] = (delta, s_idx, branch, blen);
                        }
                        per_join_len = 2;
                    } else if delta < per_join[0].0 {
                        per_join[1] = per_join[0];
                        per_join[0] = (delta, s_idx, branch, blen);
                    } else {
                        per_join[1] = (delta, s_idx, branch, blen);
                    }
                }
                for &(delta, s_idx, branch, blen) in &per_join[..per_join_len] {
                    local_alts.push((delta, join_idx, s_idx, branch, blen));
                }
            }
            local_alts.sort_unstable_by_key(|&(delta, join_idx, _, _, _)| (delta, join_idx));
            let mut spliced: Vec<u32> = Vec::with_capacity(spine.len() + 4);
            let mut added_local = 0usize;
            for (delta, join_idx, s_idx, branch, blen) in local_alts {
                if added_local >= 24 {
                    break;
                }
                spliced.clear();
                spliced.extend_from_slice(&spine[..s_idx]);
                for &bid in branch[..blen].iter().rev() {
                    spliced.push(bid);
                }
                spliced.extend_from_slice(&spine[join_idx + 1..]);
                surface_buf.clear();
                for &id in &spliced {
                    let nd = &lat.nodes[id as usize];
                    surface_buf.push_str(
                        std::str::from_utf8(nd.surface_bytes)
                            .unwrap_or_else(|_| &text[nd.start..nd.end]),
                    );
                }
                let maybe_ascii_hyphen = text_has_prolonged
                    && surface_buf.contains('ー')
                    && surface_buf.bytes().any(|b| b.is_ascii_alphanumeric());
                let duplicate = |s: &str| match &seen {
                    Some(set) => set.contains(s),
                    None => res.iter().any(|(_, surface, _)| surface == s),
                };
                let (words, surface) = if maybe_ascii_hyphen {
                    let mut words = self.to_words(lat, text, &spliced);
                    ascii_hyphens(&mut words);
                    let surface: String = words.iter().map(|w| w.surface.as_str()).collect();
                    if duplicate(&surface) {
                        continue;
                    }
                    (words.into_iter().map(Rc::new).collect(), surface)
                } else {
                    if duplicate(&surface_buf) {
                        continue;
                    }
                    let mut words = Vec::with_capacity(spliced.len());
                    for &id in &spliced {
                        let slot = &mut cached[id as usize];
                        if let Some(word) = slot.as_ref() {
                            words.push(Rc::clone(word));
                            continue;
                        }
                        let word = lat.nodes[id as usize].to_word(text);
                        if let Some(parts) = self.split_motion_compound(&word) {
                            words.extend(parts.into_iter().map(Rc::new));
                        } else {
                            words.push(Rc::clone(slot.insert(Rc::new(word))));
                        }
                    }
                    (words, surface_buf.clone())
                };
                if seen.as_mut().is_none_or(|set| set.insert(surface.clone())) {
                    harvested.push((best_cost.saturating_add(delta), surface, words));
                    added_local += 1;
                }
            }
            diverse_len += harvested.len();
            if !harvested.is_empty() {
                res.splice(insert_at..insert_at, harvested);
            }
        }
        (res, diverse_len)
    }

    /// The cheapest lattice path for `text` whose words spell `surface`, or
    /// `None` when no path does. Matches ASCII digits in lattice nodes against
    /// full-width digits in `surface` while preserving `surface`'s exact text.
    #[cfg(test)]
    pub(in crate::converter) fn spell(&self, text: &str, surface: &str) -> Option<Conversion> {
        self.spell_in_context(text, surface, "")
    }
}

/// State tracking active byte-trie positions inside a [`SpellAutomaton`].
#[derive(Clone, Debug, Default)]
pub struct SpellState {
    active_nodes: Vec<u32>,
    scratch: Vec<u32>,
    can_finish: bool,
}

impl PartialEq for SpellState {
    fn eq(&self, other: &Self) -> bool {
        self.can_finish == other.can_finish && self.active_nodes == other.active_nodes
    }
}

impl Eq for SpellState {}

impl SpellState {
    /// True iff the exact byte sequence fed so far spells a complete path
    /// from byte 0 to the end of the reading.
    #[inline]
    pub fn can_finish(&self) -> bool {
        self.can_finish
    }
}

struct ByteTrieNode {
    mask: [u64; 4],
    edges: Vec<(u8, u32)>,
    ends: Vec<u16>,
}

impl ByteTrieNode {
    #[inline]
    fn new() -> Self {
        Self {
            mask: [0; 4],
            edges: Vec::new(),
            ends: Vec::new(),
        }
    }

    #[inline]
    fn child(&self, b: u8) -> Option<u32> {
        if (self.mask[usize::from(b) >> 6] & (1u64 << (b & 63))) == 0 {
            return None;
        }
        self.edges
            .iter()
            .find_map(|&(eb, cid)| (eb == b).then_some(cid))
    }

    #[inline]
    fn set_edge(&mut self, b: u8, cid: u32) {
        self.mask[usize::from(b) >> 6] |= 1u64 << (b & 63);
        if let Some((_, existing)) = self.edges.iter_mut().find(|(eb, _)| *eb == b) {
            *existing = cid;
        } else {
            self.edges.push((b, cid));
        }
    }
}

/// Byte-level finite automaton accepting the exact set of normalized surfaces
/// (allowing full-width ASCII digits and full-width space `\u{3000}`) that can
/// be spelled by a complete path through the conversion lattice.
pub struct SpellAutomaton {
    reading_len: u16,
    pos_root: Vec<u32>,
    nodes: Vec<ByteTrieNode>,
}

const MAX_SPELL_NODES: usize = 16_384;

impl SpellAutomaton {
    #[inline]
    fn push_node(&mut self) -> Option<u32> {
        if self.nodes.len() >= MAX_SPELL_NODES {
            return None;
        }
        let id = self.nodes.len() as u32;
        self.nodes.push(ByteTrieNode::new());
        Some(id)
    }

    fn insert_word(&mut self, root: u32, end_off: u16, surface: &str) -> Option<()> {
        let mut frontier: Vec<u32> = vec![root];
        let mut next_frontier: Vec<u32> = Vec::new();
        let mut utf8_buf = [0u8; 4];
        let mut full_buf = [0u8; 4];
        for ch in surface.chars() {
            let allow_full = frontier.len() <= 8 && (ch == ' ' || ch.is_ascii_alphanumeric());
            let primary = ch.encode_utf8(&mut utf8_buf).as_bytes();
            next_frontier.clear();
            for &nid in &frontier {
                let mut cur = nid;
                for &b in primary {
                    let cid = if let Some(c) = self.nodes[cur as usize].child(b) {
                        c
                    } else {
                        let c = self.push_node()?;
                        self.nodes[cur as usize].set_edge(b, c);
                        c
                    };
                    cur = cid;
                }
                next_frontier.push(cur);
                if allow_full {
                    let full_ch = if ch == ' ' {
                        '\u{3000}'
                    } else {
                        char::from_u32(u32::from(ch) + 0xFEE0).unwrap_or(ch)
                    };
                    let alt = full_ch.encode_utf8(&mut full_buf).as_bytes();
                    let mut cur_alt = nid;
                    for &b in alt {
                        let cid = if let Some(c) = self.nodes[cur_alt as usize].child(b) {
                            c
                        } else {
                            let c = self.push_node()?;
                            self.nodes[cur_alt as usize].set_edge(b, c);
                            c
                        };
                        cur_alt = cid;
                    }
                    next_frontier.push(cur_alt);
                }
            }
            next_frontier.sort_unstable();
            next_frontier.dedup();
            std::mem::swap(&mut frontier, &mut next_frontier);
        }
        for nid in frontier {
            let ends = &mut self.nodes[nid as usize].ends;
            if !ends.contains(&end_off) {
                ends.push(end_off);
            }
        }
        Some(())
    }

    /// Returns the starting state at reading byte 0, or `None` if no node
    /// starts at byte 0.
    pub fn initial_state(&self) -> Option<SpellState> {
        let root = self.pos_root.first().copied().unwrap_or(NONE);
        if root == NONE {
            return None;
        }
        Some(SpellState {
            active_nodes: vec![root],
            scratch: Vec::new(),
            can_finish: false,
        })
    }

    /// Returns a 256-bit mask of valid next bytes from `state`.
    #[inline]
    pub fn allowed_first_bytes(&self, state: &SpellState) -> [u64; 4] {
        let mut mask = [0u64; 4];
        for &nid in &state.active_nodes {
            let m = self.nodes[nid as usize].mask;
            mask[0] |= m[0];
            mask[1] |= m[1];
            mask[2] |= m[2];
            mask[3] |= m[3];
        }
        mask
    }

    /// Advances `state` by the raw bytes in `piece`, writing the resulting
    /// state into `out`. Returns `true` iff `piece` keeps at least one valid
    /// lattice prefix or complete full-reading path alive.
    pub fn advance(&self, state: &SpellState, piece: &[u8], out: &mut SpellState) -> bool {
        if piece.is_empty() || state.active_nodes.is_empty() {
            out.active_nodes.clear();
            out.can_finish = false;
            return false;
        }
        let mut next = std::mem::take(&mut out.active_nodes);
        let mut cur = std::mem::take(&mut out.scratch);
        let mut final_finish = false;
        for (idx, &b) in piece.iter().enumerate() {
            let src: &[u32] = if idx == 0 { &state.active_nodes } else { &cur };
            next.clear();
            let mut finish = false;
            for &nid in src {
                let Some(cid) = self.nodes[nid as usize].child(b) else {
                    continue;
                };
                let child = &self.nodes[cid as usize];
                if !child.edges.is_empty() {
                    next.push(cid);
                }
                for &end_off in &child.ends {
                    if end_off == self.reading_len {
                        finish = true;
                    } else if let Some(&root) = self.pos_root.get(usize::from(end_off))
                        && root != NONE
                    {
                        next.push(root);
                    }
                }
            }
            if next.is_empty() {
                out.active_nodes = next;
                out.scratch = cur;
                out.can_finish = finish && idx + 1 == piece.len();
                return out.can_finish;
            }
            next.sort_unstable();
            next.dedup();
            final_finish = finish;
            std::mem::swap(&mut cur, &mut next);
        }
        out.can_finish = final_finish;
        out.active_nodes = cur;
        out.scratch = next;
        !out.active_nodes.is_empty() || out.can_finish
    }
}

impl Converter {
    /// Builds a [`SpellAutomaton`] accepting every normalized surface string
    /// that can be spelled by a complete lattice path for `(text, left_context)`.
    pub fn spell_automaton(&self, text: &str, left_context: &str) -> Option<SpellAutomaton> {
        if text.is_empty() || text.len() > 256 {
            return None;
        }
        let extras = self.extras_in_context(text, left_context);
        let lat = self.build_lattice_in_context(text, &[], &extras, left_context);
        self.spell_automaton_on_lattice(text, &lat)
    }

    pub(in crate::converter) fn spell_automaton_on_lattice(
        &self,
        text: &str,
        lat: &Lattice<'_>,
    ) -> Option<SpellAutomaton> {
        if text.is_empty() || text.len() > 256 {
            return None;
        }
        let mut auto = SpellAutomaton {
            reading_len: text.len() as u16,
            pos_root: vec![NONE; text.len()],
            nodes: Vec::with_capacity(text.len() * 8),
        };
        let mut seen: HashSet<(usize, &[u8])> = HashSet::new();
        for pos in 0..text.len() {
            if lat.begin_head[pos].is_empty() {
                continue;
            }
            seen.clear();
            let mut root = NONE;
            for node_id in lat.begin_head[pos].ids(&lat.extra_links) {
                let node = &lat.nodes[node_id as usize];
                let surf = node.surface();
                if node.end <= node.start || surf.is_empty() {
                    continue;
                }
                if !seen.insert((node.end, surf.as_bytes())) {
                    continue;
                }
                if root == NONE {
                    root = auto.push_node()?;
                    auto.pos_root[pos] = root;
                }
                auto.insert_word(root, node.end as u16, surf)?;
            }
        }
        if auto.pos_root.first().copied().unwrap_or(NONE) == NONE {
            return None;
        }
        Some(auto)
    }

    #[cfg(test)]
    pub(in crate::converter) fn spell_in_context(
        &self,
        text: &str,
        surface: &str,
        left_context: &str,
    ) -> Option<Conversion> {
        if text.is_empty() || surface.is_empty() {
            return None;
        }
        let extras = self.extras_in_context(text, left_context);
        let lat = self.build_lattice_in_context(text, &[], &extras, left_context);
        self.spell_on_lattice(text, surface, &lat)
    }

    pub(in crate::converter) fn spell_on_lattice(
        &self,
        text: &str,
        surface: &str,
        lat: &Lattice<'_>,
    ) -> Option<Conversion> {
        if text.is_empty() || surface.is_empty() {
            return None;
        }
        // A state is a node and the length of `surface` spelled through it.
        let mut best: std::collections::HashMap<(u32, usize), (i32, (u32, usize))> =
            std::collections::HashMap::with_capacity(text.len() * 2);
        let mut ending: Vec<Vec<(u32, usize)>> = vec![Vec::new(); text.len() + 1];
        best.insert((BOS, 0), (0, (NONE, 0)));
        ending[0].push((BOS, 0));
        let mut end: Option<(i32, (u32, usize))> = None;
        for pos in 0..=text.len() {
            for (prev, spelled) in std::mem::take(&mut ending[pos]) {
                let cost = best[&(prev, spelled)].0;
                let rid = lat.nodes[prev as usize].rid;
                if pos == text.len() {
                    if spelled == surface.len() {
                        let c = cost
                            .saturating_add(self.dict.connection(rid, lat.nodes[EOS as usize].lid));
                        if end.is_none_or(|(e, _)| c < e) {
                            end = Some((c, (prev, spelled)));
                        }
                    }
                    continue;
                }
                for node_id in lat.begin_head[pos].ids(&lat.extra_links) {
                    let node = &lat.nodes[node_id as usize];
                    let node_surface = node.surface();
                    if node.end <= node.start || node_surface.is_empty() {
                        continue;
                    }
                    let Some(matched_len) = match_surface_prefix(&surface[spelled..], node_surface)
                    else {
                        continue;
                    };
                    let key = (node_id, spelled + matched_len);
                    let c = cost
                        .saturating_add(self.dict.connection(rid, node.lid))
                        .saturating_add(node.wcost);
                    match best.entry(key) {
                        std::collections::hash_map::Entry::Occupied(mut e) => {
                            if c < e.get().0 {
                                e.insert((c, (prev, spelled)));
                            }
                        }
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert((c, (prev, spelled)));
                            ending[node.end].push(key);
                        }
                    }
                }
            }
        }
        let (cost, mut back) = end?;
        let mut path = Vec::new();
        while back.0 != BOS {
            let prev = best[&back].1;
            path.push((back.0, prev.1, back.1));
            back = prev;
        }
        path.reverse();
        let mut words = Vec::with_capacity(path.len());
        for (i, s_start, s_end) in path {
            let n = &lat.nodes[i as usize];
            let word = Word {
                reading: text[n.start..n.end].to_string(),
                surface: surface[s_start..s_end].to_string(),
                lid: n.lid,
                rid: n.rid,
                cost: n.wcost,
                learned: n.origin == Some(Origin::Learned),
                user: n.origin == Some(Origin::User),
            };
            if let Some(parts) = self.split_motion_compound(&word) {
                words.extend(parts);
            } else {
                words.push(word);
            }
        }
        let segments = self.segment(words, &[]);
        Some(Conversion { segments, cost })
    }

    /// Remembers that the user chose `surface` for `reading`.
    /// The typo cost of `reading`, for callers that cannot pass the closure
    /// used by [`Converter::score_typos`] across a process boundary.
    pub fn typo_cost(&self, reading: &str) -> i32 {
        self.score_typos(|cost| cost(reading))
    }

    pub fn learn(&self, reading: &str, surface: &str) {
        self.learn_in_context("", reading, surface);
    }

    pub fn learn_in_context(&self, left_context: &str, reading: &str, surface: &str) {
        if reading == surface
            || !self.learning_enabled()
            || crate::special::is_ephemeral_candidate(reading, surface)
        {
            return; // plain hiragana or ephemeral date/time/calc needs no learning
        }
        // Left/right POS ids: from a lattice path producing exactly this
        // surface, else a dictionary entry, else the unknown-word id.
        let (mut lid, mut rid) = (self.dict.unknown_id(), self.dict.unknown_id());
        let mut lat = self.build_lattice(reading, &[], &[]);
        self.viterbi(&mut lat);
        let mut found = false;
        self.for_each_nbest_path(&lat, 30, |_, path| {
            if !path.is_empty() && lat.path_matches_surface(path, surface) {
                lid = lat.nodes[path[0] as usize].lid;
                rid = lat.nodes[*path.last().unwrap() as usize].rid;
                found = true;
                return false;
            }
            true
        });
        if !found
            && let Some(e) = self
                .dict
                .lookup_entries(reading)
                .find(|e| e.surface == surface)
        {
            lid = e.lid;
            rid = e.rid;
        }
        self.history_active.store(true, Relaxed);
        self.history()
            .learn_with_context(left_context, reading, surface, lid, rid);
    }

    /// Rolls back a just-committed learning event (`rollback = true`) or
    /// immediately demotes a misfiring learned candidate (`rollback = false`).
    pub fn unlearn(&self, left_context: &str, reading: &str, surface: &str, rollback: bool) {
        if !self.learning_enabled() {
            return;
        }
        let mut h = self.history();
        if rollback {
            h.rollback_learn(left_context, reading, surface);
        } else {
            h.demote(reading, surface);
        }
    }

    /// Candidate surfaces for a single bunsetsu reading, best first.
    pub fn segment_candidates(&self, reading: &str, n: usize) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut add = |s: String, out: &mut Vec<String>| {
            if !s.is_empty() && seen.insert(s.clone()) {
                out.push(s);
            }
        };
        // Learned surfaces for this exact reading come first (most recent first).
        if self.learning_enabled() && self.history_active.load(Relaxed) {
            for e in self.history().lookup(reading) {
                add(e.surface.clone(), &mut out);
            }
        }
        // Then user dictionary words for exactly this reading.
        let mut extras = Vec::new();
        self.user_extras(reading, &mut extras);
        for x in extras
            .iter()
            .filter(|x| x.start == 0 && x.end == reading.len())
        {
            add(x.surface.clone(), &mut out);
        }
        // Abbreviations are offered only for their exact reading.
        for surface in self.abbreviations(reading) {
            add(surface, &mut out);
        }
        self.external_extras(reading, &mut extras);
        // A name written both ways: katakana, then English (エヌビディア, NVIDIA).
        if let Some((katakana, spelling)) = crate::english::katakana_name(reading) {
            add(katakana.to_string(), &mut out);
            add(spelling.to_string(), &mut out);
        }
        self.number_extras(reading, &mut extras);
        self.spelling_extras(reading, &mut extras);
        self.long_vowel_extras(reading, &mut extras);
        if n > 1 {
            self.traditional_extras(reading, &mut extras);
            self.contracted_counter_extras(reading, &mut extras);
        }
        let mut lat = self.build_lattice(reading, &[], &extras);
        self.viterbi(&mut lat);
        self.for_each_nbest_path(&lat, n.saturating_mul(2), |_, path| {
            // Drop paths that fall back to single unknown characters
            // (e.g. "き者"); the plain hiragana candidate covers them.
            if path
                .iter()
                .any(|&i| lat.nodes[i as usize].wcost == UNKNOWN_CHAR_COST)
            {
                return true;
            }
            let s: String = lat.path_surface(path);
            add(s, &mut out);
            out.len() < n
        });
        add(crate::romaji::to_katakana(reading), &mut out);
        if !reading.is_empty() {
            let target = 6.min(out.len());
            match out.iter().position(|s| s == reading) {
                Some(idx) if idx >= 9 => {
                    let plain = out.remove(idx);
                    out.insert(target, plain);
                }
                None => out.insert(target, reading.to_string()),
                _ => {}
            }
        }
        if self.english_words_enabled() {
            loanword_spellings(reading, &mut out);
        }
        out
    }

    /// Adds exact dictionary matches that did not make the ranked lattice list.
    pub fn append_exact_candidates(&self, reading: &str, candidates: &mut Vec<String>) {
        let mut seen: HashSet<_> = candidates.iter().map(String::as_str).collect();
        let missing: Vec<_> = self
            .dict
            .lookup_entries(reading)
            .filter(|entry| !entry.surface.is_empty() && seen.insert(entry.surface))
            .map(|entry| entry.surface.to_owned())
            .collect();
        candidates.extend(missing);
    }
}

/// Puts the English word right after a common katakana loanword among the
/// candidates (テスト, test), also before trailing hiragana such as a
/// particle (テストを, testを). Where the katakana ranks does not change.
fn loanword_spellings(reading: &str, out: &mut Vec<String>) {
    let ends = std::iter::once(reading.len()).chain(
        reading
            .char_indices()
            .rev()
            .map(|(i, _)| i)
            .filter(|&i| i > 0),
    );
    for at in ends {
        let (head, tail) = reading.split_at(at);
        if !tail.chars().all(|c| matches!(c, 'ぁ'..='ゖ')) {
            // Only hiragana can follow the loanword.
            return;
        }
        let mut spellings = crate::english::loanword_spellings(head).peekable();
        if spellings.peek().is_none() {
            continue;
        }
        let katakana = format!("{}{tail}", crate::romaji::to_katakana(head));
        let Some(mut pos) = out.iter().position(|s| *s == katakana) else {
            return;
        };
        for spelling in spellings {
            let text = format!("{spelling}{tail}");
            if !out.contains(&text) {
                pos += 1;
                out.insert(pos, text);
            }
        }
        return;
    }
}

/// Matches `node` at the start of `target`, treating ASCII digits in `node`
/// as equivalent to full-width digits in `target`. Returns the matched byte
/// Matches `node` against a prefix of `target`, allowing full-width digits
/// (`０`..=`９`) and full-width spaces (`\u{3000}`) in `target` to match ASCII
/// digits and spaces in `node`. Returns the matched byte length in `target`.
fn match_surface_prefix(target: &str, node: &str) -> Option<usize> {
    if target.starts_with(node) {
        return Some(node.len());
    }
    if !node.bytes().any(|b| b.is_ascii_alphanumeric() || b == b' ') {
        return None;
    }
    let mut t_chars = target.char_indices();
    let mut matched = 0;
    for nc in node.chars() {
        let (idx, tc) = t_chars.next()?;
        let alnum_eq = nc.is_ascii_alphanumeric() && u32::from(tc) == u32::from(nc) + 0xFEE0;
        let space_eq = nc == ' ' && tc == '\u{3000}';
        if tc != nc && !alnum_eq && !space_eq {
            return None;
        }
        matched = idx + tc.len_utf8();
    }
    Some(matched)
}

#[cfg(test)]
mod spell_automaton_tests {
    use super::*;

    fn test_conv() -> Option<Converter> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/system.dict");
        crate::Dictionary::open(path).ok().map(Converter::new)
    }

    #[test]
    fn spell_automaton_accepts_full_paths_byte_splits_and_rejects_off_reading() {
        let Some(conv) = test_conv() else { return };
        let auto = conv.spell_automaton("きかいをなおす", "").unwrap();
        let init = auto.initial_state().unwrap();

        for valid in ["機械を直す", "機会を直す", "きかいをなおす"] {
            // Whole string.
            let mut st = SpellState::default();
            assert!(auto.advance(&init, valid.as_bytes(), &mut st), "{valid}");
            assert!(st.can_finish(), "{valid} must finish");

            // 1-byte steps (splitting multi-byte UTF-8 characters).
            let mut cur = init.clone();
            let mut next = SpellState::default();
            for (i, &b) in valid.as_bytes().iter().enumerate() {
                assert!(
                    auto.advance(&cur, &[b], &mut next),
                    "{valid} byte {i} ({b:#x})"
                );
                if i + 1 < valid.len() {
                    // Partial prefix must not claim to finish unless a valid prefix happens to.
                    let _ = next.can_finish();
                }
                std::mem::swap(&mut cur, &mut next);
            }
            assert!(cur.can_finish(), "{valid} 1-byte stream must finish");

            // 2-byte chunks.
            let mut cur = init.clone();
            for chunk in valid.as_bytes().chunks(2) {
                assert!(auto.advance(&cur, chunk, &mut next), "{valid} 2-byte chunk");
                std::mem::swap(&mut cur, &mut next);
            }
            assert!(cur.can_finish(), "{valid} 2-byte stream must finish");
        }

        // Prefix only must not finish.
        let mut st = SpellState::default();
        assert!(auto.advance(&init, "機械を".as_bytes(), &mut st));
        assert!(!st.can_finish());

        // Off-reading string must be rejected.
        assert!(!auto.advance(&init, "電気を直す".as_bytes(), &mut st));
        assert!(!st.can_finish());

        // Complete string followed by extra byte resets can_finish to false.
        let mut st_full = SpellState::default();
        assert!(auto.advance(&init, "機械を直す".as_bytes(), &mut st_full));
        assert!(st_full.can_finish());
        let mut st_extra = SpellState::default();
        assert!(!auto.advance(&st_full, "！".as_bytes(), &mut st_extra));
        assert!(!st_extra.can_finish());
    }

    #[test]
    fn spell_automaton_handles_fullwidth_digits_and_space() {
        let Some(conv) = test_conv() else { return };
        let auto = conv.spell_automaton("ごねん", "").unwrap();
        let init = auto.initial_state().unwrap();
        for s in ["5年", "５年", "五年"] {
            let mut st = SpellState::default();
            assert!(auto.advance(&init, s.as_bytes(), &mut st), "{s}");
            assert!(st.can_finish(), "{s}");
        }
        // Space <-> full-width space in match_surface_prefix.
        assert_eq!(
            match_surface_prefix("VS\u{3000}Code", "VS Code"),
            Some("VS\u{3000}Code".len())
        );
        assert_eq!(match_surface_prefix("VS Code", "VS Code"), Some(7));
        assert_eq!(match_surface_prefix("ＮＨＫ", "NHK"), Some("ＮＨＫ".len()));
        assert_eq!(match_surface_prefix("ＩＣ", "IC"), Some("ＩＣ".len()));
    }
}
