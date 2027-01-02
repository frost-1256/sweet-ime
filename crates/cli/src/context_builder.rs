//! Native streaming corpus compiler for `SWCTX002` context statistics tables.
//!
//! Builds both the legacy `SWCTX001` character 1..4-gram + `SWPAIR01` kanji
//! co-occurrence sections and the `SWCTX002` lexical unigram (`SWUNI002`),
//! directed morpheme/particle-frame PMI (`SWFRM002`), and symmetric
//! clause-window content-word PMI (`SWWRD002`) sections in strictly bounded RAM.

use anyhow::{Result, bail};
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::thread;
use sweet_engine::Converter;
use sweet_engine::context_stats::{
    FILE_BYTES_V1, FRM_BITS, FRM_MAGIC, MAGIC_V1, MAGIC_V2, NGRAM_BYTES, PAIR_MAGIC, UNI_BITS,
    UNI_MAGIC, WRD_BITS, WRD_MAGIC, canonical_stem, frame_hash_ids, hash_str, is_kanji_char,
    particle_code, uni_hash, word_pair_hash_ids,
};

const KANJI_N: usize = 0xa000 - 0x4e00;
const LEX_MAX_CHARS: usize = 8;

#[derive(Default)]
struct FxHasher(u64);

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        let (chunks, rem) = bytes.as_chunks::<8>();
        for c in chunks {
            h = (h.rotate_left(5) ^ u64::from_le_bytes(*c)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        for &b in rem {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        self.0 = h;
    }
}

#[derive(Clone, Copy, Default)]
struct FxBuild;

impl BuildHasher for FxBuild {
    type Hasher = FxHasher;
    #[inline]
    fn build_hasher(&self) -> FxHasher {
        FxHasher(0)
    }
}

#[derive(Clone, Copy)]
struct LexTok {
    /// `0` = non-particle; `1..=9` = particle code.
    pcode: u8,
    /// `true` when surface should be counted in `SWUNI002`.
    is_uni: bool,
    /// `true` when `stem_hash != 0` and stem has >= 2 chars.
    stem_multi: bool,
    stem_hash: u64,
}

struct LexIndex {
    len_mask: HashMap<char, u8, FxBuild>,
    entries: HashMap<Box<str>, LexTok, FxBuild>,
}

impl LexIndex {
    fn from_converter(conv: &Converter) -> Self {
        let dict = conv.dictionary();
        let mut len_mask: HashMap<char, u8, FxBuild> = HashMap::with_hasher(FxBuild);
        let mut entries: HashMap<Box<str>, (LexTok, i16), FxBuild> = HashMap::with_hasher(FxBuild);
        for (_, e) in dict.predictive("", usize::MAX) {
            let surf = e.surface;
            if surf.is_empty() || surf.len() > 24 || e.cost > 11_000 {
                continue;
            }
            let nchars = surf.chars().count();
            if nchars == 0 || nchars > LEX_MAX_CHARS {
                continue;
            }
            let first = surf.chars().next().unwrap();
            let feat = dict.feature(e.lid).unwrap_or("");
            let is_joshi = feat.starts_with("助詞");
            let pcode = if is_joshi {
                particle_code(surf).unwrap_or(0)
            } else {
                0
            };
            let is_pred = !is_joshi && (feat.starts_with("動詞") || feat.starts_with("形容詞"));
            let stem = if is_joshi {
                None
            } else {
                canonical_stem(surf, is_pred)
            };
            let (stem_hash, stem_multi) = match stem {
                Some(s) => (hash_str(s), s.chars().nth(1).is_some()),
                None => (0, false),
            };
            let is_uni = !is_joshi
                && nchars >= 2
                && (surf.chars().any(is_kanji_char)
                    || surf.chars().all(|c| matches!(c, 'ァ'..='ヺ' | 'ー')));
            if stem_hash == 0 && pcode == 0 && !is_uni {
                continue;
            }
            let tok = LexTok {
                pcode,
                is_uni,
                stem_multi,
                stem_hash,
            };
            let replace = match entries.get(surf) {
                Some(&(prev, prev_cost)) => {
                    // Prefer particle entries on exact particle readings so
                    // single-char particles (を, が, に, は) stay tagged as particles.
                    (pcode != 0 && prev.pcode == 0)
                        || (pcode == prev.pcode && e.cost < prev_cost)
                        || (stem_hash != 0 && prev.stem_hash == 0 && prev.pcode == 0)
                }
                None => true,
            };
            if replace {
                entries.insert(surf.into(), (tok, e.cost));
                let mask = len_mask.entry(first).or_insert(0);
                *mask |= 1u8 << (nchars - 1);
            }
        }
        let entries: HashMap<Box<str>, LexTok, FxBuild> =
            entries.into_iter().map(|(k, (tok, _))| (k, tok)).collect();
        eprintln!(
            "lexical index: {} surfaces ({} leading chars)",
            entries.len(),
            len_mask.len()
        );
        Self { len_mask, entries }
    }
}

/// Fixed-memory 4-way Space-Saving heavy-hitter for `u64` keys (unigrams/stems).
struct CountTable {
    bits: usize,
    buckets: Vec<[(u64, u32); 4]>,
}

impl CountTable {
    fn new(bits: usize) -> Self {
        Self {
            bits,
            buckets: vec![[(0, 0); 4]; 1 << bits],
        }
    }

    #[inline]
    fn add(&mut self, key: u64) {
        if key == 0 {
            return;
        }
        let bucket = &mut self.buckets[(key >> (64 - self.bits)) as usize];
        if let Some(slot) = bucket.iter_mut().find(|s| s.0 == key && s.1 > 0) {
            slot.1 = slot.1.saturating_add(1);
        } else if let Some(slot) = bucket.iter_mut().find(|s| s.1 == 0) {
            *slot = (key, 1);
        } else {
            for slot in bucket {
                slot.1 -= 1;
            }
        }
    }

    #[inline]
    fn get(&self, key: u64) -> u32 {
        let bucket = &self.buckets[(key >> (64 - self.bits)) as usize];
        bucket
            .iter()
            .find_map(|&(k, c)| (k == key && c > 0).then_some(c))
            .unwrap_or(0)
    }
}

/// Fixed-memory 4-way Space-Saving heavy-hitter for directed frames.
#[derive(Clone, Copy, Default)]
struct FrameSlot {
    key: u64,
    left: u64,
    right: u64,
    /// Low 4 bits: `pcode` (`0..=9`); high 28 bits: count.
    pcode_cnt: u32,
}

struct FrameTable {
    bits: usize,
    buckets: Vec<[FrameSlot; 4]>,
}

impl FrameTable {
    fn new(bits: usize) -> Self {
        Self {
            bits,
            buckets: vec![[FrameSlot::default(); 4]; 1 << bits],
        }
    }

    #[inline]
    fn add(&mut self, key: u64, left: u64, pcode: u8, right: u64) {
        if key == 0 {
            return;
        }
        let bucket = &mut self.buckets[(key >> (64 - self.bits)) as usize];
        for slot in bucket.iter_mut() {
            let cnt = slot.pcode_cnt >> 4;
            if cnt > 0 && slot.key == key && (slot.pcode_cnt & 0x0f) == u32::from(pcode) {
                let next = cnt.saturating_add(1).min(0x0fff_ffff);
                slot.pcode_cnt = (next << 4) | u32::from(pcode);
                return;
            }
        }
        if let Some(slot) = bucket.iter_mut().find(|s| (s.pcode_cnt >> 4) == 0) {
            *slot = FrameSlot {
                key,
                left,
                right,
                pcode_cnt: (1 << 4) | u32::from(pcode),
            };
        } else {
            for slot in bucket {
                let cnt = slot.pcode_cnt >> 4;
                if cnt > 0 {
                    slot.pcode_cnt = ((cnt - 1) << 4) | (slot.pcode_cnt & 0x0f);
                }
            }
        }
    }
}

/// Fixed-memory 4-way Space-Saving heavy-hitter for unordered content-word pairs.
#[derive(Clone, Copy, Default)]
struct WordPairSlot {
    key: u64,
    ha: u64,
    hb: u64,
    cnt: u32,
}

struct WordPairTable {
    bits: usize,
    buckets: Vec<[WordPairSlot; 4]>,
}

impl WordPairTable {
    fn new(bits: usize) -> Self {
        Self {
            bits,
            buckets: vec![[WordPairSlot::default(); 4]; 1 << bits],
        }
    }

    #[inline]
    fn add(&mut self, key: u64, ha: u64, hb: u64) {
        if key == 0 {
            return;
        }
        let bucket = &mut self.buckets[(key >> (64 - self.bits)) as usize];
        for slot in bucket.iter_mut() {
            if slot.cnt > 0 && slot.key == key {
                slot.cnt = slot.cnt.saturating_add(1);
                return;
            }
        }
        if let Some(slot) = bucket.iter_mut().find(|s| s.cnt == 0) {
            *slot = WordPairSlot {
                key,
                ha,
                hb,
                cnt: 1,
            };
        } else {
            for slot in bucket {
                slot.cnt = slot.cnt.saturating_sub(1);
            }
        }
    }
}

fn count_char_ngrams(order: usize, input: mpsc::Receiver<Arc<Vec<u16>>>) -> Vec<[(u32, u32); 4]> {
    let bits = [0, 0, 21, 23, 24][order];
    let mut buckets = vec![[(0u32, 0u32); 4]; 1 << bits];
    for chunk in input {
        for window in chunk.windows(order) {
            if window.contains(&0) {
                continue;
            }
            let key = window.iter().fold(0u64, |a, &b| (a << 16) | u64::from(b));
            let h = key.wrapping_mul(0x9e3779b97f4a7c15);
            let tag = (h >> 16) as u32;
            let bucket = &mut buckets[(h >> (64 - bits)) as usize];
            if let Some(pair) = bucket.iter_mut().find(|p| p.0 == tag) {
                pair.1 = pair.1.saturating_add(1);
            } else if let Some(pair) = bucket.iter_mut().find(|p| p.1 == 0) {
                *pair = (tag, 1);
            } else {
                for pair in bucket {
                    pair.1 -= 1;
                }
            }
        }
    }
    buckets
}

#[inline]
fn pair_index(a: usize, b: usize) -> usize {
    let high = a.max(b);
    high * (high + 1) / 2 + a.min(b)
}

fn count_kanji_pairs(lines: mpsc::Receiver<Arc<Vec<String>>>) -> Vec<u8> {
    let mut counts = vec![0u32; KANJI_N * (KANJI_N + 1) / 2];
    let mut freq = vec![0u64; KANJI_N];
    let mut chars = Vec::new();
    for batch in lines {
        for line in batch.iter() {
            chars.clear();
            for (pos, ch) in line.chars().enumerate() {
                if matches!(ch, '。' | '！' | '？' | '\t' | '、') {
                    chars.clear();
                }
                if !('一'..='鿿').contains(&ch) {
                    continue;
                }
                let code = ch as usize - 0x4e00;
                for &(i, prev) in chars.iter().rev().take(10) {
                    if pos - i > 16 {
                        break;
                    }
                    if pos - i < 2 {
                        continue;
                    }
                    let count = &mut counts[pair_index(code, prev)];
                    *count = count.saturating_add(1);
                    freq[prev] += 1;
                    freq[code] += 1;
                }
                chars.push((pos, code));
            }
        }
    }
    let mut rank: Vec<usize> = (0..KANJI_N).collect();
    rank.sort_by_key(|&i| std::cmp::Reverse(freq[i]));
    rank.truncate(4096);
    let mut out = Vec::with_capacity(8 + 2 * KANJI_N + 4096 * 4097 / 2);
    out.extend_from_slice(PAIR_MAGIC);
    let mut ids = vec![0u16; KANJI_N];
    for (i, &code) in rank.iter().enumerate() {
        ids[code] = (i + 1) as u16;
    }
    for id in ids {
        out.extend_from_slice(&id.to_le_bytes());
    }
    let total = freq.iter().sum::<u64>() as f64;
    for (i, &a) in rank.iter().enumerate() {
        for &b in &rank[..=i] {
            let observed = counts[pair_index(a, b)] as f64;
            let expected =
                freq[a] as f64 * freq[b] as f64 / total.max(1.0) * if a == b { 0.5 } else { 1.0 };
            let lift = ((observed + 8.0) / (expected + 8.0)).ln();
            out.push((lift * 20.0).round() as i8 as u8);
        }
    }
    out
}

#[derive(Default)]
struct LexEvents {
    unis: Vec<u64>,
    stems: Vec<u64>,
    frames: Vec<(u64, u8, u64)>,
    pairs: Vec<(u64, u64)>,
}

fn segment_lex_batch(lex: &LexIndex, batch: &[String], out: &mut LexEvents) {
    out.unis.clear();
    out.stems.clear();
    out.frames.clear();
    out.pairs.clear();
    let mut window: Vec<(u64, bool)> = Vec::with_capacity(16);
    let mut char_offs: [usize; LEX_MAX_CHARS + 1] = [0; LEX_MAX_CHARS + 1];
    for line in batch {
        for clause in line.split(['。', '！', '？', '!', '?', '\t', '\r', '\n']) {
            if clause.is_empty() {
                continue;
            }
            window.clear();
            let mut prev_stem: Option<u64> = None;
            let mut pending_p: Option<u8> = None;
            let mut pos = 0usize;
            let bytes = clause.as_bytes();
            while pos < bytes.len() {
                let tail = &clause[pos..];
                let ch = tail.chars().next().unwrap();
                if matches!(
                    ch,
                    '、' | '，' | '（' | '）' | '「' | '」' | '『' | '』' | ',' | '(' | ')'
                ) {
                    prev_stem = None;
                    pending_p = None;
                    pos += ch.len_utf8();
                    continue;
                }
                let mut matched: Option<(usize, LexTok)> = None;
                if let Some(&mask) = lex.len_mask.get(&ch) {
                    let mut n = 0usize;
                    let mut end = pos;
                    for c in tail.chars().take(LEX_MAX_CHARS) {
                        end += c.len_utf8();
                        n += 1;
                        char_offs[n] = end;
                    }
                    for len in (1..=n).rev() {
                        if (mask & (1u8 << (len - 1))) == 0 {
                            continue;
                        }
                        if let Some(&tok) = lex.entries.get(&clause[pos..char_offs[len]]) {
                            matched = Some((char_offs[len], tok));
                            break;
                        }
                    }
                }
                let Some((end, tok)) = matched else {
                    prev_stem = None;
                    pending_p = None;
                    pos += ch.len_utf8();
                    continue;
                };
                if tok.is_uni {
                    out.unis.push(uni_hash(&clause[pos..end]));
                }
                if tok.stem_hash != 0 {
                    out.stems.push(tok.stem_hash);
                    if let Some(ps) = prev_stem {
                        out.frames.push((ps, pending_p.unwrap_or(0), tok.stem_hash));
                    }
                    for &(prev_h, prev_multi) in window.iter().rev().take(8) {
                        if prev_h != tok.stem_hash && (tok.stem_multi || prev_multi) {
                            out.pairs.push((prev_h, tok.stem_hash));
                        }
                    }
                    window.push((tok.stem_hash, tok.stem_multi));
                    if window.len() > 8 {
                        window.remove(0);
                    }
                    prev_stem = Some(tok.stem_hash);
                    pending_p = None;
                } else if tok.pcode != 0 {
                    if prev_stem.is_some() && pending_p.is_none() {
                        pending_p = Some(tok.pcode);
                    } else {
                        prev_stem = None;
                        pending_p = None;
                    }
                } else {
                    prev_stem = None;
                    pending_p = None;
                }
                pos = end;
            }
        }
    }
}

/// Reads filtered UTF-8 corpus lines from `stdin` and writes a `SWCTX002` table to `output`.
/// When `base_v1` is provided, preserves its character 1..4-gram and `SWPAIR01` sections.
pub fn build(conv: &Converter, output: &Path, base_v1: Option<&Path>) -> Result<()> {
    let t0 = std::time::Instant::now();
    let base_bytes = if let Some(base_path) = base_v1 {
        let bytes = std::fs::read(base_path)?;
        if bytes.len() < FILE_BYTES_V1
            || (&bytes[..8] != MAGIC_V1 && &bytes[..8] != MAGIC_V2)
            || &bytes[NGRAM_BYTES..NGRAM_BYTES + 8] != PAIR_MAGIC
        {
            bail!("invalid base context stats table: {}", base_path.display());
        }
        eprintln!("reusing v1 n-gram/pair base from {}", base_path.display());
        Some(bytes)
    } else {
        None
    };
    let lex = Arc::new(LexIndex::from_converter(conv));

    let mut uni = vec![0u32; 65536];
    let mut lines_read = 0u64;
    let skip_v1 = base_bytes.is_some();

    let (char_counts, pair_bytes, uni_table, stem_table, frame_table, wrd_table, totals) =
        thread::scope(|s| -> Result<_> {
            let mut ng_senders = Vec::new();
            let mut ng_workers = Vec::new();
            let (pair_tx, pair_worker) = if !skip_v1 {
                for order in 2..=4 {
                    let (tx, rx) = mpsc::sync_channel::<Arc<Vec<u16>>>(6);
                    ng_senders.push(tx);
                    ng_workers.push(s.spawn(move || count_char_ngrams(order, rx)));
                }
                let (ptx, prx) = mpsc::sync_channel::<Arc<Vec<String>>>(8);
                (Some(ptx), Some(s.spawn(move || count_kanji_pairs(prx))))
            } else {
                (None, None)
            };

            let (ev_tx, ev_rx) = mpsc::sync_channel::<LexEvents>(16);
            let mut lex_senders = Vec::new();
            let mut lex_workers = Vec::new();
            for _ in 0..4 {
                let (tx, rx) = mpsc::sync_channel::<Arc<Vec<String>>>(4);
                let lex_ref = Arc::clone(&lex);
                let ev_tx_c = ev_tx.clone();
                lex_senders.push(tx);
                lex_workers.push(s.spawn(move || {
                    for batch in rx {
                        let mut ev = LexEvents::default();
                        segment_lex_batch(&lex_ref, &batch, &mut ev);
                        if ev_tx_c.send(ev).is_err() {
                            break;
                        }
                    }
                }));
            }
            drop(ev_tx);

            let agg_worker = s.spawn(move || {
                let mut uni_tbl = CountTable::new(19);
                let mut stem_tbl = CountTable::new(19);
                let mut frm_tbl = FrameTable::new(21);
                let mut wrd_tbl = WordPairTable::new(21);
                let mut total_stems = 0u64;
                let mut total_frames = 0u64;
                let mut total_pairs = 0u64;
                let mut p_counts = [0u64; 10];
                for ev in ev_rx {
                    for h in ev.unis {
                        uni_tbl.add(h);
                    }
                    for h in ev.stems {
                        stem_tbl.add(h);
                        total_stems += 1;
                    }
                    for (lh, pcode, rh) in ev.frames {
                        let fh = frame_hash_ids(lh, pcode, rh);
                        frm_tbl.add(fh, lh, pcode, rh);
                        p_counts[usize::from(pcode.min(9))] += 1;
                        total_frames += 1;
                    }
                    for (ha, hb) in ev.pairs {
                        let ph = word_pair_hash_ids(ha, hb);
                        wrd_tbl.add(ph, ha, hb);
                        total_pairs += 1;
                    }
                }
                (
                    uni_tbl,
                    stem_tbl,
                    frm_tbl,
                    wrd_tbl,
                    (total_stems, total_frames, total_pairs, p_counts),
                )
            });

            let mut u16_chunk = Vec::with_capacity(if skip_v1 { 0 } else { 524_288 });
            let mut str_batch = Vec::with_capacity(2048);
            let mut next_lex = 0usize;
            for line in io::stdin().lock().lines() {
                let line = line?;
                lines_read += 1;
                if !skip_v1 {
                    let mut digit = false;
                    for ch in line.chars() {
                        let mut ch = ch as u32;
                        if (0xff01..=0xff5e).contains(&ch) {
                            ch -= 0xfee0;
                        }
                        if (48..=57).contains(&ch) {
                            if digit {
                                continue;
                            }
                            ch = 48;
                            digit = true;
                        } else {
                            digit = false;
                        }
                        if ch > 65535 || ch <= 32 {
                            ch = 0;
                        }
                        uni[ch as usize] = uni[ch as usize].saturating_add(1);
                        u16_chunk.push(ch as u16);
                    }
                    u16_chunk.push(0);
                    if u16_chunk.len() >= 524_288 {
                        let data = Arc::new(std::mem::take(&mut u16_chunk));
                        for tx in &ng_senders {
                            tx.send(Arc::clone(&data)).ok();
                        }
                    }
                }
                str_batch.push(line);
                if str_batch.len() >= 2048 {
                    let batch = Arc::new(std::mem::take(&mut str_batch));
                    if let Some(ptx) = &pair_tx {
                        ptx.send(Arc::clone(&batch)).ok();
                    }
                    lex_senders[next_lex % lex_senders.len()].send(batch).ok();
                    next_lex += 1;
                }
            }
            if !u16_chunk.is_empty() {
                let data = Arc::new(u16_chunk);
                for tx in ng_senders {
                    tx.send(Arc::clone(&data)).ok();
                }
            } else {
                drop(ng_senders);
            }
            if !str_batch.is_empty() {
                let batch = Arc::new(str_batch);
                if let Some(ptx) = &pair_tx {
                    ptx.send(Arc::clone(&batch)).ok();
                }
                lex_senders[next_lex % lex_senders.len()].send(batch).ok();
            }
            drop(pair_tx);
            drop(lex_senders);

            let char_counts: Vec<_> = ng_workers.into_iter().map(|w| w.join().unwrap()).collect();
            let pair_bytes = pair_worker.map(|w| w.join().unwrap()).unwrap_or_default();
            for w in lex_workers {
                w.join().unwrap();
            }
            let (uni_table, stem_table, frame_table, wrd_table, totals) =
                agg_worker.join().unwrap();
            Ok((
                char_counts,
                pair_bytes,
                uni_table,
                stem_table,
                frame_table,
                wrd_table,
                totals,
            ))
        })?;

    if lines_read == 0 {
        bail!("no corpus lines read from stdin");
    }
    let (total_stems, total_frames, total_pairs, p_counts) = totals;
    eprintln!(
        "counted {lines_read} lines, stems={total_stems}, frames={total_frames}, pairs={total_pairs} in {:.1?}",
        t0.elapsed()
    );

    let mut out = io::BufWriter::new(std::fs::File::create(output)?);
    out.write_all(MAGIC_V2)?;
    if let Some(bytes) = base_bytes {
        out.write_all(&bytes[8..FILE_BYTES_V1])?;
    } else {
        for n in uni {
            out.write_all(&n.to_le_bytes())?;
        }
        for (i, source) in char_counts.into_iter().enumerate() {
            let bits = [19, 21, 22][i];
            let mut table = vec![[0u32; 4]; 1 << bits];
            let shift = source.len().ilog2() - bits;
            let min_freq = [3u32, 6, 10][i];
            for (idx, bucket) in source.into_iter().enumerate() {
                for (tag, freq) in bucket {
                    if freq < min_freq {
                        continue;
                    }
                    let row = &mut table[idx >> shift];
                    let code = ((f64::from(freq).log2() * 8.0).round() as u32).min(255);
                    let entry = (code << 24) | (tag & 0x00ff_ffff);
                    let min = row.iter_mut().min().unwrap();
                    *min = (*min).max(entry);
                }
            }
            eprintln!(
                "{}-grams: {}",
                i + 2,
                table.iter().flatten().filter(|&&x| x != 0).count()
            );
            for row in table {
                for v in row {
                    out.write_all(&v.to_le_bytes())?;
                }
            }
        }
        out.write_all(&pair_bytes)?;
    }

    // SWUNI002
    let mut uni_out = vec![[0u32; 4]; 1 << UNI_BITS];
    let uni_shift = uni_table.buckets.len().ilog2() - UNI_BITS as u32;
    for (idx, bucket) in uni_table.buckets.into_iter().enumerate() {
        for (h, freq) in bucket {
            if h == 0 || freq < 5 {
                continue;
            }
            let tag = (h >> 16) as u32 & 0x00ff_ffff;
            let code = ((f64::from(freq).log2() * 8.0).round() as u32).clamp(1, 255);
            let entry = (code << 24) | tag;
            let row = &mut uni_out[idx >> uni_shift];
            let min = row.iter_mut().min().unwrap();
            *min = (*min).max(entry);
        }
    }
    eprintln!(
        "SWUNI002 entries: {}",
        uni_out.iter().flatten().filter(|&&x| x != 0).count()
    );
    out.write_all(UNI_MAGIC)?;
    for row in uni_out {
        for v in row {
            out.write_all(&v.to_le_bytes())?;
        }
    }

    // SWFRM002
    let denom_sq = (total_stems as f64).max(1.0).powi(2);
    let mut frm_ranked: Vec<Vec<(u32, u8, u32)>> = vec![Vec::new(); 1 << FRM_BITS];
    let frm_shift = frame_table.buckets.len().ilog2() - FRM_BITS as u32;
    for (idx, bucket) in frame_table.buckets.into_iter().enumerate() {
        let out_idx = idx >> frm_shift;
        for slot in bucket {
            let obs = slot.pcode_cnt >> 4;
            if slot.key == 0 || obs < 5 {
                continue;
            }
            let pcode = (slot.pcode_cnt & 0x0f).min(9) as usize;
            let fl = f64::from(stem_table.get(slot.left).max(obs));
            let fr = f64::from(stem_table.get(slot.right).max(obs));
            let expected = fl * fr * (p_counts[pcode] as f64) / denom_sq;
            let lift = ((f64::from(obs) + 4.0) / (expected + 4.0)).ln();
            let lift_i8 = (lift * 20.0).round().clamp(-127.0, 127.0) as i8;
            if lift_i8.abs() < 6 {
                continue;
            }
            let tag = (slot.key >> 16) as u32 & 0x00ff_ffff;
            let entry = (u32::from(lift_i8 as u8) << 24) | tag;
            frm_ranked[out_idx].push((obs, lift_i8.unsigned_abs(), entry));
        }
    }
    let mut frm_written = 0usize;
    out.write_all(FRM_MAGIC)?;
    for mut row in frm_ranked {
        row.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        let mut out_row = [0u32; 4];
        let mut n = 0usize;
        for &(_, _, entry) in &row {
            let tag = entry & 0x00ff_ffff;
            if out_row[..n].iter().any(|&v| (v & 0x00ff_ffff) == tag) {
                continue;
            }
            out_row[n] = entry;
            n += 1;
            if n == 4 {
                break;
            }
        }
        frm_written += n;
        for v in out_row {
            out.write_all(&v.to_le_bytes())?;
        }
    }
    eprintln!("SWFRM002 entries: {frm_written}");

    // SWWRD002
    let mut wrd_ranked: Vec<Vec<(u32, u8, u32)>> = vec![Vec::new(); 1 << WRD_BITS];
    let wrd_shift = wrd_table.buckets.len().ilog2() - WRD_BITS as u32;
    let total_pairs_f = (total_pairs as f64).max(1.0);
    for (idx, bucket) in wrd_table.buckets.into_iter().enumerate() {
        let out_idx = idx >> wrd_shift;
        for slot in bucket {
            let obs = slot.cnt;
            if slot.key == 0 || obs < 8 {
                continue;
            }
            let fa = f64::from(stem_table.get(slot.ha).max(obs));
            let fb = f64::from(stem_table.get(slot.hb).max(obs));
            let expected = 2.0 * total_pairs_f * fa * fb / denom_sq;
            let lift = ((f64::from(obs) + 6.0) / (expected + 6.0)).ln();
            let lift_i8 = (lift * 20.0).round().clamp(-127.0, 127.0) as i8;
            if lift_i8.abs() < 6 {
                continue;
            }
            let tag = (slot.key >> 16) as u32 & 0x00ff_ffff;
            let entry = (u32::from(lift_i8 as u8) << 24) | tag;
            wrd_ranked[out_idx].push((obs, lift_i8.unsigned_abs(), entry));
        }
    }
    let mut wrd_written = 0usize;
    out.write_all(WRD_MAGIC)?;
    for mut row in wrd_ranked {
        row.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        let mut out_row = [0u32; 4];
        let mut n = 0usize;
        for &(_, _, entry) in &row {
            let tag = entry & 0x00ff_ffff;
            if out_row[..n].iter().any(|&v| (v & 0x00ff_ffff) == tag) {
                continue;
            }
            out_row[n] = entry;
            n += 1;
            if n == 4 {
                break;
            }
        }
        wrd_written += n;
        for v in out_row {
            out.write_all(&v.to_le_bytes())?;
        }
    }
    eprintln!("SWWRD002 entries: {wrd_written}");
    out.flush()?;
    eprintln!("wrote {} in {:.1?}", output.display(), t0.elapsed());
    Ok(())
}
