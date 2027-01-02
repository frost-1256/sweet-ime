//! Compact corpus counts shared by the dictionary and neural draft paths.
use super::Converter;
use std::{io, path::Path};

const BITS: [usize; 3] = [19, 21, 22];
const NGRAM_BYTES: usize = 8 + 4 * (65536 + (4 << 19) + (4 << 21) + (4 << 22));
const ID_BYTES: usize = 2 * (0xa000 - 0x4e00);
const PAIRS: usize = NGRAM_BYTES + 8 + ID_BYTES;
const FILE_BYTES: usize = PAIRS + 4096 * 4097 / 2;
pub(super) struct ContextStats {
    bytes: memmap2::Mmap,
    levels: [f32; 256],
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
        if file.metadata()?.len() != FILE_BYTES as u64 {
            return Err(invalid());
        }
        // SAFETY: as with the dictionary, callers must leave the mapped
        // file intact. All offsets use fixed sizes, never file-supplied sizes.
        let bytes = unsafe { memmap2::Mmap::map(&file)? };
        if bytes.len() != FILE_BYTES
            || !bytes.starts_with(b"SWCTX001")
            || !bytes[NGRAM_BYTES..].starts_with(b"SWPAIR01")
            || bytes[NGRAM_BYTES + 8..PAIRS]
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
        })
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
                let idx = PAIRS + high * (high - 1) / 2 + a.min(b) - 1;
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
                let idx = PAIRS + high * (high - 1) / 2 + a.min(b) - 1;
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
        out.set_len(FILE_BYTES as u64).unwrap();
        assert!(ContextStats::open(&file).is_err());
        out.write_all(b"SWCTX001").unwrap();
        out.seek(SeekFrom::Start(NGRAM_BYTES as u64)).unwrap();
        out.write_all(b"SWPAIR01").unwrap();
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
        out.set_len(FILE_BYTES as u64).unwrap();
        out.write_all(b"SWCTX001").unwrap();
        out.seek(SeekFrom::Start(8 + 4 * common as u64)).unwrap();
        out.write_all(&1_000_000_000u32.to_le_bytes()).unwrap();
        out.seek(SeekFrom::Start(NGRAM_BYTES as u64)).unwrap();
        out.write_all(b"SWPAIR01").unwrap();
        file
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
