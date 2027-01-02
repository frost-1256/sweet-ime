//! Compact corpus counts shared by the dictionary and neural draft paths.
use super::Converter;
use std::{io, path::Path};

pub const MAGIC_V1: &[u8; 8] = b"SWCTX001";
pub const MAGIC_V2: &[u8; 8] = b"SWCTX002";
pub const PAIR_MAGIC: &[u8; 8] = b"SWPAIR01";
pub const UNI_MAGIC: &[u8; 8] = b"SWUNI002";
pub const FRM_MAGIC: &[u8; 8] = b"SWFRM002";
pub const WRD_MAGIC: &[u8; 8] = b"SWWRD002";

const BITS: [usize; 3] = [19, 21, 22];
pub const NGRAM_BYTES: usize = 8 + 4 * (65536 + (4 << 19) + (4 << 21) + (4 << 22));
pub const ID_BYTES: usize = 2 * (0xa000 - 0x4e00);
pub const PAIRS_OFF: usize = NGRAM_BYTES + 8 + ID_BYTES;
pub const FILE_BYTES_V1: usize = PAIRS_OFF + 4096 * 4097 / 2;

pub const UNI_BITS: usize = 18;
pub const UNI_OFF: usize = FILE_BYTES_V1;
pub const UNI_TABLE_BYTES: usize = 4 * (4 << UNI_BITS);
pub const FRM_BITS: usize = 19;
pub const FRM_OFF: usize = UNI_OFF + 8 + UNI_TABLE_BYTES;
pub const FRM_TABLE_BYTES: usize = 4 * (4 << FRM_BITS);
pub const WRD_BITS: usize = 19;
pub const WRD_OFF: usize = FRM_OFF + 8 + FRM_TABLE_BYTES;
pub const WRD_TABLE_BYTES: usize = 4 * (4 << WRD_BITS);
pub const FILE_BYTES_V2: usize = WRD_OFF + 8 + WRD_TABLE_BYTES;

#[inline]
fn mix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[derive(Clone, Copy, Default)]
pub(super) struct PrehashedStem<'a> {
    pub(super) stem: &'a str,
    pub(super) hash: u64,
    pub(super) multi: bool,
}

#[inline]
pub(super) fn prehash_stem(stem: &str) -> PrehashedStem<'_> {
    PrehashedStem {
        stem,
        hash: hash_str(stem),
        multi: stem.chars().nth(1).is_some(),
    }
}

#[inline]
pub fn hash_str(s: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in s.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    mix64(h)
}

#[inline]
pub fn uni_hash(surface: &str) -> u64 {
    hash_str(surface)
}

#[inline]
pub fn frame_hash(left_stem: &str, pcode: u8, right_stem: &str) -> u64 {
    frame_hash_ids(hash_str(left_stem), pcode, hash_str(right_stem))
}

#[inline]
pub fn frame_hash_ids(left_h: u64, pcode: u8, right_h: u64) -> u64 {
    mix64(
        left_h.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(17)
            ^ right_h.wrapping_mul(0x517c_c1b7_2722_0a95)
            ^ u64::from(pcode).wrapping_mul(0x94d0_49bb_1331_11eb),
    )
}

#[inline]
pub fn word_pair_hash(a: &str, b: &str) -> u64 {
    if a == b {
        return 0;
    }
    word_pair_hash_ids(hash_str(a), hash_str(b))
}

#[inline]
pub fn word_pair_hash_ids(ha: u64, hb: u64) -> u64 {
    if ha == hb {
        return 0;
    }
    let (lo, hi) = if ha <= hb { (ha, hb) } else { (hb, ha) };
    mix64(
        lo.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ hi.wrapping_mul(0x94d0_49bb_1331_11eb).rotate_left(29),
    )
}

#[inline]
pub fn is_kanji_char(c: char) -> bool {
    matches!(c, '一'..='鿿' | '々')
}

/// Canonical stem for morpheme/particle-frame and clause-window PMI lookups.
pub fn canonical_stem(surface: &str, is_predicate: bool) -> Option<&str> {
    if surface.is_empty() {
        return None;
    }
    if is_predicate {
        if surface.starts_with("なけれ")
            || surface.starts_with("ない")
            || surface.starts_with("なく")
            || surface.starts_with("なかっ")
        {
            return Some("ない");
        }
        let mut kanji_count = 0usize;
        let mut k_bytes = 0usize;
        let mut chars = surface.char_indices();
        let mut first_after = None;
        for (idx, c) in &mut chars {
            if is_kanji_char(c) {
                kanji_count += 1;
                k_bytes = idx + c.len_utf8();
            } else {
                first_after = Some(c);
                break;
            }
        }
        if kanji_count == 0 {
            return None;
        }
        if kanji_count == 1
            && let Some(c2) = first_after
            && matches!(c2, 'ぁ'..='ゖ')
        {
            return Some(&surface[..k_bytes + c2.len_utf8()]);
        }
        return Some(&surface[..k_bytes]);
    }
    if surface.chars().any(is_kanji_char) {
        return Some(surface);
    }
    if surface.chars().nth(1).is_some()
        && surface.chars().all(|c| {
            matches!(c, 'ァ'..='ヺ' | 'ー') || c.is_ascii_uppercase() || c.is_ascii_digit()
        })
    {
        return Some(surface);
    }
    None
}

/// Compact particle code for directed `left_stem + particle + right_stem` frames.
#[inline]
pub fn particle_code(surface: &str) -> Option<u8> {
    match surface {
        "を" => Some(1),
        "が" => Some(2),
        "に" => Some(3),
        "で" => Some(4),
        "の" => Some(5),
        "は" => Some(6),
        "と" => Some(7),
        "へ" => Some(8),
        "から" | "まで" | "より" => Some(9),
        _ => None,
    }
}

pub(super) struct ContextStats {
    bytes: memmap2::Mmap,
    levels: [f32; 256],
    has_v2: bool,
}

impl Converter {
    /// Use a local, read-only corpus table compiled with contrib/context-stats.
    /// Replace the file atomically if updating it while a converter is running.
    pub fn with_context_stats(mut self, path: impl AsRef<Path>) -> io::Result<Self> {
        self.load_context_stats(path)?;
        Ok(self)
    }

    /// Replace the context statistics, leaving the converter unchanged on error.
    pub fn load_context_stats(&mut self, path: impl AsRef<Path>) -> io::Result<()> {
        self.stats = Some(Box::new(ContextStats::open(path)?));
        self.rerank = super::RerankState::default();
        Ok(())
    }
}

impl ContextStats {
    fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = std::fs::File::open(path)?;
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid context counts");
        let len = file.metadata()?.len();
        if len != FILE_BYTES_V1 as u64 && len != FILE_BYTES_V2 as u64 {
            return Err(invalid());
        }
        // SAFETY: as with the dictionary, callers must leave the mapped
        // file intact. All offsets use fixed sizes, never file-supplied sizes.
        let bytes = unsafe { memmap2::Mmap::map(&file)? };
        let is_v1 = bytes.len() == FILE_BYTES_V1 && bytes.starts_with(MAGIC_V1);
        let is_v2 = bytes.len() == FILE_BYTES_V2
            && bytes.starts_with(MAGIC_V2)
            && bytes[UNI_OFF..].starts_with(UNI_MAGIC)
            && bytes[FRM_OFF..].starts_with(FRM_MAGIC)
            && bytes[WRD_OFF..].starts_with(WRD_MAGIC);
        if (!is_v1 && !is_v2)
            || !bytes[NGRAM_BYTES..].starts_with(PAIR_MAGIC)
            || bytes[NGRAM_BYTES + 8..PAIRS_OFF]
                .as_chunks::<2>()
                .0
                .iter()
                .any(|&p| u16::from_le_bytes(p) > 4096)
        {
            return Err(invalid());
        }
        Ok(ContextStats {
            bytes,
            levels: std::array::from_fn(|i| if i == 0 { 0.0 } else { (i as f32 / 8.0).exp2() }),
            has_v2: is_v2,
        })
    }

    #[inline]
    pub(super) fn has_v2(&self) -> bool {
        self.has_v2
    }

    #[inline]
    fn probe_u32(&self, table_off: usize, bits: usize, hash: u64) -> Option<u8> {
        let tag = (hash >> 16) as u32 & 0x00ff_ffff;
        let row = ((hash >> (64 - bits)) as usize) * 16;
        let bucket = &self.bytes[table_off + row..table_off + row + 16];
        for slot in bucket.as_chunks::<4>().0 {
            let v = u32::from_le_bytes(*slot);
            if v != 0 && (v & 0x00ff_ffff) == tag {
                return Some((v >> 24) as u8);
            }
        }
        None
    }

    #[inline]
    pub(super) fn uni_count(&self, surface: &str) -> f32 {
        if !self.has_v2 {
            return 0.0;
        }
        self.probe_u32(UNI_OFF + 8, UNI_BITS, uni_hash(surface))
            .map_or(0.0, |code| self.levels[code as usize])
    }

    /// Log-frequency preference for `alt_surf` over `orig_surf` among
    /// multi-character kanji words present in the corpus unigram table.
    pub(super) fn uni_log_ratio(&self, orig_surf: &str, alt_surf: &str) -> f32 {
        if !self.has_v2
            || orig_surf == alt_surf
            || orig_surf.chars().nth(1).is_none()
            || alt_surf.chars().nth(1).is_none()
            || !orig_surf.chars().any(is_kanji_char)
            || !alt_surf.chars().any(is_kanji_char)
        {
            return 0.0;
        }
        let c0 = self.uni_count(orig_surf);
        let c1 = self.uni_count(alt_surf);
        if c0.max(c1) < 32.0 {
            return 0.0;
        }
        0.40 * ((c1 + 24.0) / (c0 + 24.0)).ln().clamp(-2.5, 2.5)
    }

    /// Directed morpheme/particle-frame PMI lift (`left_stem + pcode + right_stem`).
    #[inline]
    pub(super) fn frame_lift(&self, left_stem: &str, pcode: u8, right_stem: &str) -> f32 {
        if !self.has_v2 {
            return 0.0;
        }
        self.probe_u32(
            FRM_OFF + 8,
            FRM_BITS,
            frame_hash(left_stem, pcode, right_stem),
        )
        .map_or(0.0, |b| b as i8 as f32 / 20.0)
    }

    /// Symmetric clause-window PMI lift across content stems. Requires at
    /// least one stem in each pair to have 2+ characters to avoid noisy
    /// single-kanji collisions outside adjacent particle frames.
    pub(super) fn window_word_lift_prehashed(
        &self,
        span_stems: &[&str],
        outside: &[PrehashedStem<'_>],
    ) -> f32 {
        if !self.has_v2 || span_stems.is_empty() || outside.is_empty() {
            return 0.0;
        }
        let mut total = 0.0f32;
        let mut n = 0usize;
        for &a in span_stems {
            let a_multi = a.chars().nth(1).is_some();
            let ha = hash_str(a);
            let mut best = 0.0f32;
            let mut worst = 0.0f32;
            let mut sum = 0.0f32;
            let mut m = 0usize;
            for b in outside.iter().take(10) {
                if a == b.stem || (!a_multi && !b.multi) {
                    continue;
                }
                let h = word_pair_hash_ids(ha, b.hash);
                if h == 0 {
                    continue;
                }
                let lift = self
                    .probe_u32(WRD_OFF + 8, WRD_BITS, h)
                    .map_or(0.0, |v| v as i8 as f32 / 20.0);
                best = best.max(lift);
                worst = worst.min(lift);
                sum += lift;
                m += 1;
            }
            if m > 0 {
                let avg = sum / m as f32;
                total += 0.5 * (best + worst) + 0.5 * avg;
                n += 1;
            }
        }
        if n == 0 {
            0.0
        } else {
            total / (n as f32).sqrt()
        }
    }

    #[cfg(test)]
    pub(super) fn window_word_lift(&self, span_stems: &[&str], outside_stems: &[&str]) -> f32 {
        if !self.has_v2 || span_stems.is_empty() || outside_stems.is_empty() {
            return 0.0;
        }
        let mut total = 0.0f32;
        let mut n = 0usize;
        for &a in span_stems {
            let a_multi = a.chars().nth(1).is_some();
            let ha = hash_str(a);
            let mut best = 0.0f32;
            let mut worst = 0.0f32;
            let mut sum = 0.0f32;
            let mut m = 0usize;
            for &b in outside_stems.iter().take(10) {
                if a == b || (!a_multi && b.chars().nth(1).is_none()) {
                    continue;
                }
                let h = word_pair_hash_ids(ha, hash_str(b));
                if h == 0 {
                    continue;
                }
                let lift = self
                    .probe_u32(WRD_OFF + 8, WRD_BITS, h)
                    .map_or(0.0, |v| v as i8 as f32 / 20.0);
                best = best.max(lift);
                worst = worst.min(lift);
                sum += lift;
                m += 1;
            }
            if m > 0 {
                let avg = sum / m as f32;
                total += 0.5 * (best + worst) + 0.5 * avg;
                n += 1;
            }
        }
        if n == 0 {
            0.0
        } else {
            total / (n as f32).sqrt()
        }
    }
}

pub(super) fn append(out: &mut Vec<u16>, s: &str) {
    for ch in s.chars() {
        let mut ch = ch as u32;
        if (0xff01..=0xff5e).contains(&ch) {
            ch -= 0xfee0;
        }
        if (48..=57).contains(&ch) {
            if out.last() == Some(&48) {
                continue;
            }
            ch = 48;
        }
        out.push(if ch > 65535 || ch <= 32 { 0 } else { ch as u16 });
    }
}

impl ContextStats {
    #[inline]
    fn count(&self, key: u64, order: usize) -> f32 {
        let read = |i: usize| {
            let p = 8 + i * 4;
            u32::from_le_bytes(self.bytes[p..p + 4].try_into().unwrap())
        };
        if order == 1 {
            return read(key as u16 as usize) as f32;
        }
        let bits = BITS[order - 2];
        let off = [65536, 65536 + (4 << 19), 65536 + (4 << 19) + (4 << 21)][order - 2];
        let h = key.wrapping_mul(0x9e3779b97f4a7c15);
        let tag = (h >> 16) as u32 & 0xffffff;
        let i = off + ((h >> (64 - bits)) as usize) * 4;
        let bucket = &self.bytes[8 + i * 4..8 + (i + 4) * 4];
        for slot in bucket.as_chunks::<4>().0 {
            let v = u32::from_le_bytes(*slot);
            if v & 0xffffff == tag && v != 0 {
                return self.levels[(v >> 24) as usize];
            }
        }
        0.0
    }

    fn id(&self, c: u16) -> usize {
        if !(0x4e00..=0x9fff).contains(&c) {
            return 0;
        }
        let off = NGRAM_BYTES + 8 + 2 * (c as usize - 0x4e00);
        u16::from_le_bytes([self.bytes[off], self.bytes[off + 1]]) as usize
    }

    #[inline]
    pub(super) fn kanji_id(&self, c: u16) -> u16 {
        self.id(c) as u16
    }

    /// Combine the strongest association with the aggregate of weaker ones
    /// over pre-extracted non-zero kanji IDs.
    pub(super) fn connection_ids(&self, word_kanji: &[u16], ctx_kanji: &[u16]) -> f32 {
        if word_kanji.is_empty() || ctx_kanji.is_empty() {
            return 0.0;
        }
        let mut score = 0.0;
        let mut n = 0;
        for &a_u16 in word_kanji {
            let a = a_u16 as usize;
            if a == 0 {
                continue;
            }
            let mut best = 0.0f32;
            let mut sum = 0.0;
            let mut m = 0;
            for &b_u16 in ctx_kanji {
                let b = b_u16 as usize;
                if b == 0 {
                    continue;
                }
                let high = a.max(b);
                let idx = PAIRS_OFF + high * (high - 1) / 2 + a.min(b) - 1;
                let lift = self.bytes[idx] as i8 as f32 / 20.0;
                best = best.max(lift);
                sum += lift;
                m += 1;
            }
            if m > 0 {
                score += best + sum / (m as f32).sqrt();
                n += 1;
            }
        }
        1.5 * score / (n.max(1) as f32).sqrt()
    }

    /// Incremental 4-gram score for appending `word` after up to 3 preceding
    /// UTF-16 code units `hist3`, carrying suffix counts across word
    /// boundaries to avoid repeating hash lookups for `hist3`.
    pub(super) fn score_step_cached(
        &self,
        hist3: &[u16],
        hist_counts: [f32; 3],
        word: &[u16],
    ) -> (f32, [f32; 3]) {
        let mut buf = [0u16; 64];
        let hlen = hist3.len().min(3);
        buf[..hlen].copy_from_slice(&hist3[hist3.len() - hlen..]);
        let max_w = buf.len() - hlen;
        let wlen = word.len().min(max_w);
        buf[hlen..hlen + wlen].copy_from_slice(&word[..wlen]);
        let (total, last_counts) = self.score_with_prev(&buf[..hlen + wlen], hlen, hist_counts);
        let next_counts = if wlen < word.len() {
            [-1.0; 3]
        } else {
            last_counts
        };
        (total, next_counts)
    }

    /// Precomputes suffix counts for up to 3 trailing UTF-16 code units so
    /// the first step of incremental scoring reuses them directly.
    pub(super) fn suffix_counts(&self, hist3: &[u16]) -> [f32; 3] {
        let hlen = hist3.len().min(3);
        let tail = &hist3[hist3.len() - hlen..];
        let mut counts = [-1.0f32; 3];
        let mut key = 0u64;
        for n in 0..hlen {
            key |= (tail[hlen - 1 - n] as u64) << (16 * n);
            counts[n] = self.count(key, n + 1);
        }
        counts
    }

    /// Score the same outside window for an original span and its alternatives
    /// using pre-extracted kanji IDs aligned 1-to-1 with `line`.
    pub(super) fn span_connection_ids(
        &self,
        line_kanji: &[u16],
        ctx_end: usize,
        a: usize,
        b: usize,
        word_kanji: &[u16],
        full_path: bool,
    ) -> f32 {
        const RADIUS: usize = 16;
        let left = &line_kanji[a.saturating_sub(RADIUS)..a.saturating_sub(1)];
        let committed = ctx_end
            .saturating_sub(a.saturating_sub(RADIUS))
            .min(left.len());
        let (history, local) = left.split_at(committed);
        let right = &line_kanji[(b + 1).min(line_kanji.len())..(b + RADIUS).min(line_kanji.len())];
        let mut outside = [0u16; 2 * RADIUS];
        outside[..local.len()].copy_from_slice(local);
        outside[local.len()..local.len() + right.len()].copy_from_slice(right);
        let nearby = self.connection_ids(word_kanji, &outside[..local.len() + right.len()]);
        let previous = if history.is_empty() {
            0.0
        } else {
            self.connection_ids(word_kanji, history)
        };
        previous + if full_path { nearby * 0.5 } else { nearby }
    }

    /// Combine the strongest association with the aggregate of weaker ones.
    #[cfg(test)]
    pub(super) fn connection(&self, word: &[u16], context: &[u16]) -> f32 {
        let mut score = 0.0;
        let mut n = 0;
        for &c in word {
            let a = self.id(c);
            if a == 0 {
                continue;
            }
            let mut best = 0.0f32;
            let mut sum = 0.0;
            let mut m = 0;
            for &d in context {
                let b = self.id(d);
                if b == 0 {
                    continue;
                }
                let high = a.max(b);
                let idx = PAIRS_OFF + high * (high - 1) / 2 + a.min(b) - 1;
                let lift = self.bytes[idx] as i8 as f32 / 20.0;
                best = best.max(lift);
                sum += lift;
                m += 1;
            }
            if m > 0 {
                score += best + sum / (m as f32).sqrt();
                n += 1;
            }
        }
        1.5 * score / (n.max(1) as f32).sqrt()
    }

    /// Back off to a shorter suffix for sparse contexts. The unigram scale
    /// approximates the corpus size. The length term compensates for the
    /// bias of summed log probabilities towards shorter spellings.
    pub(super) fn score(&self, text: &[u16], start: usize) -> f32 {
        self.score_with_prev(text, start, [-1.0; 3]).0
    }

    /// Scores `text[start..]` while reusing the suffix counts (`prev[n - 1]`
    /// is the `n`-gram count ending at `i - 1`, or `< 0.0` if unknown) so
    /// `context = self.count(key >> 16, n)` avoids duplicate table lookups.
    pub(super) fn score_with_prev(
        &self,
        text: &[u16],
        start: usize,
        mut prev: [f32; 3],
    ) -> (f32, [f32; 3]) {
        let mut total = 0.0;
        for i in start..text.len() {
            let mut key = text[i] as u64;
            let c1 = self.count(key, 1);
            let mut cur = [c1, -1.0, -1.0];
            let mut p = (c1 + 1.0) / 4.0e9;
            for n in 1..=3.min(i) {
                key |= (text[i - n] as u64) << (16 * n);
                let cached = prev[n - 1];
                let context = if cached >= 0.0 {
                    cached
                } else {
                    self.count(key >> 16, n)
                };
                if context == 0.0 {
                    break;
                }
                let hits = self.count(key, n + 1);
                if n < 3 {
                    cur[n] = hits;
                }
                if hits > 0.0 || context > 1000.0 {
                    let a = (context * 0.5).clamp(10.0, 3000.0);
                    p = ((hits + a * p) / (context + a)).min(1.0);
                }
            }
            prev = cur;
            total += p.ln() + 3.5;
        }
        (total, prev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_width_and_merge_digits_across_word_boundaries() {
        let mut out = Vec::new();
        append(&mut out, "第１");
        append(&mut out, "23回 ＡＢ");
        assert_eq!(out, "第0回\0AB".encode_utf16().collect::<Vec<_>>());
    }

    #[test]
    fn optional_table_rejects_invalid_headers_and_out_of_range_ids() {
        use std::io::{Seek, SeekFrom, Write};

        let file = std::env::temp_dir().join(format!("sweet-context-{}.ctx", std::process::id()));
        let mut out = std::fs::File::create_new(&file).unwrap();
        out.set_len(FILE_BYTES_V1 as u64).unwrap();
        assert!(ContextStats::open(&file).is_err());
        out.write_all(MAGIC_V1).unwrap();
        out.seek(SeekFrom::Start(NGRAM_BYTES as u64)).unwrap();
        out.write_all(PAIR_MAGIC).unwrap();
        out.write_all(&4097u16.to_le_bytes()).unwrap();
        assert!(ContextStats::open(&file).is_err());
        out.seek(SeekFrom::Start((NGRAM_BYTES + 8) as u64)).unwrap();
        out.write_all(&4096u16.to_le_bytes()).unwrap();
        out.seek(SeekFrom::Start((8 + 4 * 0x4e00) as u64)).unwrap();
        out.write_all(&100_000u32.to_le_bytes()).unwrap();
        // The diagonal entry for id 4096 is the last byte of the file.
        out.seek(SeekFrom::End(-1)).unwrap();
        out.write_all(&[20]).unwrap();
        drop(out);
        let stats = ContextStats::open(&file).unwrap();
        assert!(!stats.has_v2());
        assert_eq!(stats.connection(&[0x4e00], &[0x4e00]), 3.0);
        assert_eq!(stats.connection(&[0x4e00], &[0x4e01]), 0.0);
        assert!(stats.score(&[0x4e00], 0) > stats.score(&[0x4e01], 0));
        assert_eq!(stats.count(u64::MAX, 4), 0.0);
        // Cached suffix counts match fresh scoring across zero-count gaps.
        let seq = [0x4e00, 0x4e01, 0x4e00, 0x4e00, 0x4e02, 0x4e00];
        let full = stats.score(&seq, 2);
        let left = stats.suffix_counts(&seq[..2]);
        assert_eq!(stats.score_with_prev(&seq, 2, left).0, full);
        let (s1, c1) = stats.score_step_cached(&seq[..2], left, &seq[2..4]);
        assert_eq!(s1, stats.score(&seq[..4], 2));
        let (s2, _) = stats.score_step_cached(&seq[1..4], c1, &seq[4..]);
        assert_eq!(s2, stats.score(&seq[1..], 3));
        assert!((s1 + s2 - full).abs() < 1e-5);
        drop(stats);
        std::fs::remove_file(file).unwrap();
    }

    /// Write a table whose only counts are unigram counts for `common`.
    fn unigram_table(name: &str, common: char) -> std::path::PathBuf {
        use std::io::{Seek, SeekFrom, Write};

        let file = std::env::temp_dir().join(format!("sweet-{name}-{}.ctx", std::process::id()));
        let mut out = std::fs::File::create(&file).unwrap();
        out.set_len(FILE_BYTES_V1 as u64).unwrap();
        out.write_all(MAGIC_V1).unwrap();
        out.seek(SeekFrom::Start(8 + 4 * common as u64)).unwrap();
        out.write_all(&1_000_000_000u32.to_le_bytes()).unwrap();
        out.seek(SeekFrom::Start(NGRAM_BYTES as u64)).unwrap();
        out.write_all(PAIR_MAGIC).unwrap();
        file
    }

    fn write_v2_slot(out: &mut std::fs::File, table_off: usize, bits: usize, hash: u64, byte: u8) {
        use std::io::{Seek, SeekFrom, Write};
        let tag = (hash >> 16) as u32 & 0x00ff_ffff;
        let row = ((hash >> (64 - bits)) as usize) * 16;
        let val = (u32::from(byte) << 24) | tag;
        out.seek(SeekFrom::Start((table_off + 8 + row) as u64))
            .unwrap();
        out.write_all(&val.to_le_bytes()).unwrap();
    }

    #[test]
    fn swctx02_frame_and_word_window_disambiguate_homophones() {
        use crate::dict::{self, Dictionary, SourceEntry};
        use std::io::{Seek, SeekFrom, Write};

        let ctx_path =
            std::env::temp_dir().join(format!("sweet-ctx-v2-{}.ctx", std::process::id()));
        let mut out = std::fs::File::create(&ctx_path).unwrap();
        out.set_len(FILE_BYTES_V2 as u64).unwrap();
        out.write_all(MAGIC_V2).unwrap();
        out.seek(SeekFrom::Start(NGRAM_BYTES as u64)).unwrap();
        out.write_all(PAIR_MAGIC).unwrap();
        out.seek(SeekFrom::Start(UNI_OFF as u64)).unwrap();
        out.write_all(UNI_MAGIC).unwrap();
        out.seek(SeekFrom::Start(FRM_OFF as u64)).unwrap();
        out.write_all(FRM_MAGIC).unwrap();
        out.seek(SeekFrom::Start(WRD_OFF as u64)).unwrap();
        out.write_all(WRD_MAGIC).unwrap();

        // Populate uni counts, frame `脂肪+を+減ら` (+3.0 -> 60i8), and window `水道水 <-> 硬水` (+3.0).
        write_v2_slot(&mut out, UNI_OFF, UNI_BITS, uni_hash("死亡"), 80); // 1024
        write_v2_slot(&mut out, UNI_OFF, UNI_BITS, uni_hash("脂肪"), 80); // 1024
        write_v2_slot(
            &mut out,
            FRM_OFF,
            FRM_BITS,
            frame_hash("脂肪", 1, "減ら"),
            60,
        );
        write_v2_slot(
            &mut out,
            WRD_OFF,
            WRD_BITS,
            word_pair_hash("水道水", "硬水"),
            60,
        );
        drop(out);

        let stats = ContextStats::open(&ctx_path).unwrap();
        assert!(stats.has_v2());
        assert_eq!(canonical_stem("減らせ", true), Some("減ら"));
        assert_eq!(canonical_stem("減らす", true), Some("減ら"));
        assert_eq!(canonical_stem("務めて", true), Some("務め"));
        assert!((stats.frame_lift("脂肪", 1, "減ら") - 3.0).abs() < 1e-4);
        assert!((stats.window_word_lift(&["硬水"], &["水道水"]) - 3.0).abs() < 1.0);

        let dict_path =
            std::env::temp_dir().join(format!("sweet-ctx-v2-{}.dict", std::process::id()));
        let entry = |reading: &str, surface: &str, lid: u16, cost: i16| SourceEntry {
            reading: reading.into(),
            lid,
            rid: lid,
            cost,
            surface: surface.into(),
        };
        let mut bytes = Vec::new();
        dict::build(
            &mut bytes,
            vec![
                entry("しぼう", "死亡", 0, 100),
                entry("しぼう", "脂肪", 0, 400),
                entry("を", "を", 1, 50),
                entry("へらす", "減らす", 2, 100),
                entry("すいどうすい", "水道水", 0, 100),
                entry("は", "は", 1, 50),
                entry("こうすい", "降水", 0, 100),
                entry("こうすい", "硬水", 0, 400),
            ],
            &[
                "名詞,一般,*,*,*,*,*".into(),
                "助詞,格助詞,一般,*,*,*,*".into(),
                "動詞,自立,*,*,五段・サ行,基本形,減らす".into(),
            ],
            &[0i16; 9],
        )
        .unwrap();
        std::fs::write(&dict_path, bytes).unwrap();

        let plain = Converter::new(Dictionary::open(&dict_path).unwrap());
        assert_eq!(
            plain.convert("しぼうをへらす", &[], 1)[0].surface(),
            "死亡を減らす"
        );
        assert_eq!(
            plain.convert("すいどうすいはこうすい", &[], 1)[0].surface(),
            "水道水は降水"
        );

        let v2 = Converter::new(Dictionary::open(&dict_path).unwrap())
            .with_context_stats(&ctx_path)
            .unwrap();
        assert_eq!(
            v2.convert("しぼうをへらす", &[], 1)[0].surface(),
            "脂肪を減らす"
        );
        assert_eq!(
            v2.convert("すいどうすいはこうすい", &[], 1)[0].surface(),
            "水道水は硬水"
        );

        drop(stats);
        drop(v2);
        drop(plain);
        let _ = std::fs::remove_file(ctx_path);
        let _ = std::fs::remove_file(dict_path);
    }

    #[test]
    fn supported_replacements_become_cheaper_and_unsupported_ones_do_not() {
        use crate::dict::{self, Dictionary, SourceEntry};

        let entry = |reading: &str, surface: &str, cost| SourceEntry {
            reading: reading.into(),
            lid: 0,
            rid: 0,
            cost,
            surface: surface.into(),
        };
        let mut bytes = Vec::new();
        dict::build(
            &mut bytes,
            vec![
                entry("あ", "あ", 100),
                entry("か", "火", 100),
                entry("か", "科", 200),
            ],
            &["名詞,一般,*,*,*,*,*".into()],
            &[0i16],
        )
        .unwrap();
        let path = std::env::temp_dir().join(format!("sweet-weigh-{}.dict", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        let text = format!("{}か", "あ".repeat(16));
        let convert = |stats: Option<&std::path::Path>| {
            let mut conv = Converter::new(Dictionary::open(&path).unwrap());
            if let Some(stats) = stats {
                conv = conv.with_context_stats(stats).unwrap();
            }
            conv.convert(&text, &[], 1)[0].surface()
        };
        assert!(convert(None).ends_with('火'));
        // The table supports 科, so the dictionary's second choice wins.
        let supported = unigram_table("weigh-supported", '科');
        assert!(convert(Some(&supported)).ends_with('科'));
        // A table that supports the dictionary's choice changes nothing.
        let unsupported = unigram_table("weigh-unsupported", '火');
        assert!(convert(Some(&unsupported)).ends_with('火'));
        // Too short to give evidence on both sides of the replacement.
        let short = Converter::new(Dictionary::open(&path).unwrap())
            .with_context_stats(&supported)
            .unwrap();
        assert!(short.convert("あか", &[], 1)[0].surface().ends_with('火'));
        drop(short);
        for file in [supported, unsupported, path] {
            std::fs::remove_file(file).unwrap();
        }
    }
}
