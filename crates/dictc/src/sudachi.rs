//! Words from the SudachiDict lexicon sources (Apache-2.0), added to the Mozc
//! dictionary where it has no such word: newer words (リスキリング, 線状降水帯),
//! names of works and products (呪術廻戦, ちいかわ), full names of people
//! (浜辺美波, 久保建英), and place names.
//!
//! Sudachi's costs are for morphological analysis and do not follow how
//! often a word is used, so each added word gets a fixed cost by the lexicon
//! it comes from. Family and given names alone, which add rare readings of
//! common words (一豹 for いっぴょう), spelling variants, lowercase English
//! words, names in English letters (mostly bands), addresses (あきる野市牛沼),
//! other readings of words Mozc already has, and words in older kanji
//! spellings (昼御飯 for 昼ご飯, 彼方側 for あちら側) are left out.

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use sweet_engine::dict::SourceEntry;

/// The lexicons, from the most to the least common words, with the cost of
/// a word added from each.
const LEXICONS: [(&str, i16); 3] = [
    ("small_lex.csv", 7500),
    ("core_lex.csv", 7800),
    ("notcore_lex.csv", 8100),
];

/// Sudachi parts of speech (POS1 to POS4) and the Mozc feature used for
/// them.
const PARTS: [(&str, &str); 13] = [
    ("名詞,普通名詞,一般,*", "名詞,一般,*,*,*,*,*"),
    ("名詞,普通名詞,サ変可能,*", "名詞,サ変接続,*,*,*,*,*"),
    ("名詞,普通名詞,サ変形状詞可能,*", "名詞,サ変接続,*,*,*,*,*"),
    ("名詞,普通名詞,形状詞可能,*", "名詞,形容動詞語幹,*,*,*,*,*"),
    ("名詞,普通名詞,副詞可能,*", "名詞,副詞可能,*,*,*,*,*"),
    ("名詞,普通名詞,助数詞可能,*", "名詞,一般,*,*,*,*,*"),
    ("名詞,固有名詞,一般,*", "名詞,固有名詞,一般,*,*,*,*"),
    ("感動詞,一般,*,*", "感動詞,*,*,*,*,*,*"),
    ("名詞,固有名詞,人名,一般", "名詞,固有名詞,人名,一般,*,*,*"),
    ("名詞,固有名詞,地名,一般", "名詞,固有名詞,地域,一般,*,*,*"),
    ("名詞,固有名詞,地名,国", "名詞,固有名詞,地域,国,*,*,*"),
    ("形状詞,一般,*,*", "名詞,形容動詞語幹,*,*,*,*,*"),
    ("副詞,*,*,*", "副詞,一般,*,*,*,*,*"),
];

/// A full name (浜辺美波): its long reading rarely spells other words, so it
/// costs this much less than the lexicon's words to come before the family
/// and given names read separately (浜辺みなみ). Twice as much puts names in
/// front of ordinary words (ジロット for じろっと).
const FULL_NAME_BONUS: i16 = 1000;

/// Whether a part of speech names a person or a place.
fn is_name(pos: &str) -> bool {
    pos.starts_with("名詞,固有名詞,人名") || pos.starts_with("名詞,固有名詞,地名")
}

/// Whether a place name is an address: a place inside a prefecture, city,
/// ward, town, village or county (あきる野市牛沼), which is not typed as one
/// word.
fn is_address(surface: &str) -> bool {
    let chars: Vec<char> = surface.chars().collect();
    chars.len() > 2
        && chars[1..chars.len() - 1]
            .iter()
            .any(|c| "都道府県市区町村郡".contains(*c))
}

/// Kanji spellings that are now written in kana (御飯 for ご飯, 此方 for
/// こちら); Mozc has the words in the usual spelling.
const OLD_SPELLINGS: [&str; 5] = ["御", "此", "其", "彼方", "何方"];

/// Readings shorter than this are left out: short readings already have many
/// words, and the ones Sudachi adds there are mostly rare.
const MIN_READING: usize = 3;

/// Bounded frequency tie-breaker derived from Sudachi's morphological cost.
fn cost_tie(raw: &str) -> i16 {
    let raw_cost = raw.parse::<i32>().unwrap_or(10_000);
    (raw_cost.clamp(0, 25_000) / 500) as i16
}

fn is_japanese_or_greek(c: char) -> bool {
    matches!(
        c,
        'ぁ'..='ゖ'
            | 'ァ'..='ヺ'
            | 'ー'
            | '々'
            | '〆'
            | '・'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{3400}'..='\u{4dbf}'
            | 'Α'..='Ω'
            | 'α'..='ω'
    )
}

/// The words in `dir`'s lexicons that `entries` does not have.
pub fn words(dir: &Path, features: &[String], entries: &[SourceEntry]) -> Result<Vec<SourceEntry>> {
    let ids: Vec<(&str, u16)> = PARTS
        .iter()
        .map(|&(sudachi, mozc)| {
            let id = features
                .iter()
                .position(|f| f == mozc)
                .with_context(|| format!("no POS id for {mozc}"))?;
            let id = u16::try_from(id).with_context(|| format!("POS id overflow for {mozc}"))?;
            Ok((sudachi, id))
        })
        .collect::<Result<_>>()?;
    let mut seen = HashSet::new();
    let mut common_surfaces: HashSet<&str> = HashSet::new();
    let mut common_noun_surfaces: HashSet<&str> = HashSet::new();
    let mut exact_pairs: HashSet<(&str, &str)> = HashSet::new();
    for e in entries {
        let feat = features[usize::from(e.lid)].as_str();
        exact_pairs.insert((e.reading.as_str(), e.surface.as_str()));
        let is_person_or_place =
            feat.starts_with("名詞,固有名詞,人名") || feat.starts_with("名詞,固有名詞,地域");
        if !is_person_or_place {
            common_surfaces.insert(e.surface.as_str());
            if feat.starts_with("名詞,") {
                common_noun_surfaces.insert(e.surface.as_str());
            }
        }
    }
    let mut out = Vec::new();
    for (file, cost) in LEXICONS {
        let path = dir.join(file);
        let reader = BufReader::new(File::open(&path).with_context(|| path.display().to_string())?);
        for line in reader.lines().skip(1) {
            let line = line?;
            let f = fields(&line, 13);
            if f.len() < 13 || f[1] == "-1" {
                continue;
            }
            let pos = format!("{},{},{},{}", f[5], f[6], f[7], f[8]);
            let Some(&(_, id)) = ids.iter().find(|(p, _)| *p == pos) else {
                continue;
            };
            let surface = unescape(if f[4].is_empty() { &f[0] } else { &f[4] });
            let Some(reading) = hiragana(&f[11]) else {
                continue;
            };
            let reading_chars = reading.chars().count();
            // A spelling variant of another word (100金 for 百均). Rescue
            // longer alphanumeric+Japanese variants (1次選考, 1000本ノック,
            // 2段階認証) with a mild penalty.
            let normal = f[12].split(',').next().unwrap_or("");
            let variant_penalty: i16 = if !normal.is_empty() && normal != surface {
                let is_alnum_variant = reading_chars >= 5
                    && surface.bytes().any(|b| b.is_ascii_alphanumeric())
                    && surface.chars().any(is_japanese_or_greek);
                if !is_alnum_variant {
                    continue;
                }
                300
            } else {
                0
            };
            let exists = if pos == "名詞,普通名詞,サ変可能,*" {
                common_noun_surfaces.contains(surface.as_str())
            } else if pos.starts_with("名詞,普通名詞,")
                || pos.starts_with("形状詞,")
                || pos.starts_with("副詞,")
            {
                common_surfaces.contains(surface.as_str())
            } else {
                common_surfaces.contains(surface.as_str())
                    || exact_pairs.contains(&(reading.as_str(), surface.as_str()))
            };
            if reading_chars < MIN_READING
                || !usable(&surface, &pos)
                || (is_name(&pos) && surface.is_ascii())
                || (pos.starts_with("名詞,固有名詞,地名") && is_address(&surface))
                || OLD_SPELLINGS.iter().any(|old| surface.contains(old))
                || exists
                || !seen.insert((reading.clone(), surface.clone()))
            {
                continue;
            }
            let discount = if pos == "名詞,固有名詞,人名,一般" {
                FULL_NAME_BONUS
            } else {
                0
            };
            let final_cost =
                (cost - discount + variant_penalty + cost_tie(&f[3])).clamp(3500, 12000);
            out.push(SourceEntry {
                reading,
                lid: id,
                rid: id,
                cost: final_cost,
                surface,
            });
        }
    }
    Ok(out)
}

/// The first `n` comma-separated fields of a CSV line, with quotes removed.
fn fields(line: &str, n: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(n);
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => {
                out.push(std::mem::take(&mut field));
                if out.len() == n {
                    return out;
                }
            }
            _ => field.push(c),
        }
    }
    out.push(field);
    out
}

/// Decodes Sudachi's `\uXXXX` escapes.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("\\u") {
        out.push_str(&rest[..i]);
        let code = rest
            .get(i + 2..i + 6)
            .and_then(|h| u32::from_str_radix(h, 16).ok())
            .and_then(char::from_u32);
        match code {
            Some(c) => {
                out.push(c);
                rest = &rest[i + 6..];
            }
            None => {
                out.push_str("\\u");
                rest = &rest[i + 2..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// A katakana reading in hiragana, if it is all kana.
fn hiragana(katakana: &str) -> Option<String> {
    katakana
        .chars()
        .map(|c| match c {
            'ァ'..='ヶ' => char::from_u32(c as u32 - 0x60),
            'ぁ'..='ゖ' | 'ー' => Some(c),
            _ => None,
        })
        .collect()
}

/// Whether a surface is written in Japanese (kanji, kana, or Greek symbols
/// with letters/digits/basic technical punctuation alongside: 生成AI, α崩壊),
/// is an abbreviation in capitals (SNS, SDGs), or is a proper brand name
/// (Adobe, Unity, AT&T). Lowercase English common words (boring) are left out.
fn usable(surface: &str, pos: &str) -> bool {
    let allowed_punct = |c: char| matches!(c, '-' | '+' | '.' | '/' | '&');
    let mut chars = surface.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let last = surface.chars().next_back().unwrap_or(first);
    if allowed_punct(first) || allowed_punct(last) {
        return false;
    }
    if surface.chars().any(is_japanese_or_greek) {
        return surface
            .chars()
            .all(|c| is_japanese_or_greek(c) || c.is_ascii_alphanumeric() || allowed_punct(c));
    }
    let abbreviation = surface.bytes().filter(u8::is_ascii_uppercase).count() >= 2;
    let proper_brand = pos == "名詞,固有名詞,一般,*"
        && surface.len() >= 3
        && (first.is_ascii_uppercase() || first.is_ascii_digit())
        && surface.bytes().any(|b| b.is_ascii_alphabetic());
    (abbreviation || proper_brand)
        && surface
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || allowed_punct(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_quoted_fields() {
        let f = fields(
            r#"boring,5139,5139,5000,,名詞,普通名詞,一般,*,*,*,ボーリング,"ボーリング,名詞,普通名詞",,x"#,
            13,
        );
        assert_eq!(f.len(), 13);
        assert_eq!(f[11], "ボーリング");
        assert_eq!(f[12], "ボーリング,名詞,普通名詞");
    }

    #[test]
    fn tells_addresses_from_place_names() {
        assert!(is_address("あきる野市牛沼"));
        assert!(is_address("いすみ市岬町東小高"));
        assert!(!is_address("軽井沢"));
        assert!(!is_address("あきる野市"));
        assert!(!is_address("荒川"));
    }

    #[test]
    fn keeps_japanese_surfaces() {
        assert_eq!(unescape(r"a,b"), "a,b");
        assert_eq!(hiragana("リスキリング").as_deref(), Some("りすきりんぐ"));
        assert!(hiragana("ABC").is_none());
        assert!(
            usable("生成AI", "名詞,普通名詞,一般,*")
                && usable("呪術廻戦", "名詞,固有名詞,一般,*")
                && usable("SDGs", "名詞,普通名詞,一般,*")
                && usable("Adobe", "名詞,固有名詞,一般,*")
                && usable("AT&T", "名詞,固有名詞,一般,*")
                && usable("α崩壊", "名詞,普通名詞,一般,*")
                && !usable("boring", "名詞,普通名詞,一般,*")
                && !usable("Tokyo", "名詞,固有名詞,地名,一般")
                && !usable("-bad", "名詞,固有名詞,一般,*")
                && !usable("a b", "名詞,普通名詞,一般,*")
        );
    }

    #[test]
    fn computes_bounded_cost_tie_breaker() {
        assert_eq!(cost_tie("-500"), 0);
        assert_eq!(cost_tie("13385"), 26);
        assert_eq!(cost_tie("21952"), 43);
        assert_eq!(cost_tie("99999"), 50);
        assert_eq!(cost_tie("invalid"), 20);
        assert!(cost_tie("13385") < cost_tie("21952"));
    }
}
