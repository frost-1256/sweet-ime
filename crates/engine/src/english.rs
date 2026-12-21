//! English words typed by their spelling in romaji mode. Keys such as
//! "github" are not romaji and read as ぎてゅb; the spellings below give
//! those readings back their word, also inside a sentence ("githubni" ->
//! GitHubに).

use std::sync::OnceLock;

use crate::dict::{TECH_TERMS, VRCHAT_TERMS};
use crate::{romaji, word_keys};

/// English words matched by their typed spelling only (not dictionary
/// entries with a Japanese reading).
pub const ENGLISH_WORDS: &str = include_str!("english.tsv");

/// Common lowercase English words (SCOWL size 35), one per line. Only the
/// ones whose keys are not romaji are used ("test" reads てst; "sushi" stays
/// すし).
pub const WORD_LIST: &str = include_str!("english_words.txt");

/// Bundled spellings with their optional kana candidate: technical and
/// VRChat terms first (in file order), then the English word list.
pub fn spellings() -> impl Iterator<Item = (&'static str, Option<&'static str>)> {
    word_keys::bundled_spellings(TECH_TERMS, VRCHAT_TERMS, ENGLISH_WORDS)
}

/// Names written both in katakana and in English (アマゾン, Amazon): the
/// katakana and the spelling for a hiragana reading of the katakana. The
/// katakana comes first among the candidates, then the spelling.
pub fn katakana_name(reading: &str) -> Option<(&'static str, &'static str)> {
    struct Names {
        arena: Box<str>,
        entries: Box<[(u32, u16, &'static str, &'static str)]>,
    }
    static NAMES: OnceLock<Names> = OnceLock::new();
    let names = NAMES.get_or_init(|| {
        let mut pairs: Vec<(String, &'static str, &'static str)> = Vec::new();
        for line in ENGLISH_WORDS.lines().filter(|line| !line.starts_with('#')) {
            if let Some((spelling, kana)) =
                line.split_once('\t').filter(|(_, kana)| !kana.is_empty())
            {
                pairs.push((to_hiragana(kana), kana, spelling));
            }
        }
        // Stable sort + dedup keeps the first occurrence in file order.
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs.dedup_by(|a, b| a.0 == b.0);
        let mut arena = String::with_capacity(pairs.iter().map(|p| p.0.len()).sum());
        let mut entries = Vec::with_capacity(pairs.len());
        for (hira, kana, spelling) in pairs {
            let off = arena.len() as u32;
            let len = hira.len() as u16;
            arena.push_str(&hira);
            entries.push((off, len, kana, spelling));
        }
        Names {
            arena: arena.into_boxed_str(),
            entries: entries.into_boxed_slice(),
        }
    });
    names
        .entries
        .binary_search_by(|&(off, len, ..)| {
            names.arena[off as usize..off as usize + len as usize].cmp(reading)
        })
        .ok()
        .map(|i| {
            let (.., kana, spelling) = names.entries[i];
            (kana, spelling)
        })
}

/// Common katakana loanwords with the English words they come from.
pub const LOANWORDS: &str = include_str!("loanwords.tsv");

/// English spellings of the loanword whose katakana reads `reading`
/// (てすと -> test), in file order.
pub fn loanword_spellings(reading: &str) -> impl Iterator<Item = &'static str> {
    static INDEX: OnceLock<Vec<(String, &'static str)>> = OnceLock::new();
    let index = INDEX.get_or_init(|| {
        let mut pairs: Vec<(String, &'static str)> = LOANWORDS
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.split_once('\t'))
            .filter(|(kana, spelling)| !kana.is_empty() && !spelling.is_empty())
            .map(|(kana, spelling)| (to_hiragana(kana), spelling))
            .collect();
        // A stable sort keeps each reading's spellings in file order.
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs.dedup();
        pairs
    });
    let start = index.partition_point(|(r, _)| r.as_str() < reading);
    index[start..]
        .iter()
        .take_while(move |(r, _)| r == reading)
        .map(|&(_, spelling)| spelling)
}

fn to_hiragana(katakana: &str) -> String {
    katakana
        .chars()
        .map(|c| match c {
            'ァ'..='ヶ' => char::from_u32(c as u32 - 0x60).unwrap_or(c),
            _ => c,
        })
        .collect()
}

/// Whether `word` is a bundled spelling or on the word list, in any case
/// (Google, github, Test).
pub fn is_known_word(word: &str) -> bool {
    canonical_spelling(word).is_some() || in_word_list(&word.to_ascii_lowercase())
}

// The bundled spelling list starts at four letters. Short function words
// are evidence of English only within a phrase, never in isolation.
fn function_word(word: &str) -> bool {
    const WORDS: &str = "a an the at in as of on out up by per via for to off no not nor so if or and but yet \
        i me my we us our you he his him she her it its one all any few who why how now then this that \
        these those here there will would could should can may might must do did does is am are was were \
        be has had have let please what where when";
    WORDS
        .split_ascii_whitespace()
        .any(|w| w.eq_ignore_ascii_case(word))
}

/// A space after a Shift-started word may separate English words.
/// Check both sides of the space. A lone product name must not swallow
/// the following Japanese particle.
pub(crate) fn continues_phrase(left: &str, raw: &str) -> bool {
    let Some(prefix) = left.strip_suffix(' ') else {
        return false;
    };
    let token = raw.trim_end_matches(['.', ',', '?', '!', ':', ';']);
    if token.is_empty()
        || token.len() > 64
        || !token
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'\'' | b'-'))
    {
        return false;
    }
    let mut words = prefix.rsplit([' ', '\r', '\n']);
    let last = words
        .next()
        .unwrap_or_default()
        .trim_end_matches([',', ':', ';']);
    let english_word = |s: &str| {
        !s.is_empty()
            && s.bytes().any(|b| b.is_ascii_alphabetic())
            && s.bytes()
                .all(|b| b.is_ascii_alphabetic() || matches!(b, b'\'' | b'-'))
    };
    let previous = words
        .next()
        .unwrap_or_default()
        .trim_end_matches([',', ':', ';']);
    let established = english_word(previous);
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !english_word(last) && !(established && number(last)) {
        return false;
    }
    if !established && !last.starts_with(|c: char| c.is_ascii_uppercase()) {
        return false;
    }
    let sentence = established || function_word(last);
    let title_case = last.as_bytes()[0].is_ascii_uppercase()
        && last.as_bytes()[1..].iter().all(u8::is_ascii_lowercase);
    let lexical_start = title_case && in_word_list(&last.to_ascii_lowercase());
    if number(token) {
        return sentence;
    }
    if token.len() <= 3 && !sentence && !lexical_start {
        return false;
    }
    if is_known_word(token) || ((sentence || lexical_start) && function_word(token)) {
        return true;
    }
    // Preserve unlisted spellings when romaji leaves unresolved letters.
    // Require a known preceding word at the beginning of a phrase.
    (sentence || is_known_word(last))
        && (token.contains('\'')
            || crate::romaji::to_hiragana(token)
                .bytes()
                .any(|b| b.is_ascii_alphabetic()))
}

/// Only correct an unlisted lowercase word with one unambiguous
/// keyboard repair. Never change a prefix of a longer known spelling.
pub(crate) fn phrase_correction(raw: &str) -> Option<String> {
    let word = raw.trim_end_matches(['.', ',', '?', '!', ':', ';']);
    if !(5..=24).contains(&word.len())
        || !word.bytes().all(|b| b.is_ascii_lowercase())
        || is_known_word(word)
        || starts_spelling(word)
    {
        return None;
    }
    // Keep regular inflections of words missing from the small list.
    if ["s", "es", "ed", "ing", "ly"]
        .iter()
        .any(|suffix| word.strip_suffix(suffix).is_some_and(in_word_list))
    {
        return None;
    }
    let mut winner: Option<String> = None;
    let mut candidate = String::with_capacity(word.len());
    for (i, b) in word.bytes().enumerate() {
        let mut check = |edit: &str, skip: usize| {
            candidate.clear();
            candidate.push_str(&word[..i]);
            candidate.push_str(edit);
            candidate.push_str(&word[i + skip..]);
            if !in_word_list(&candidate) {
                return true;
            }
            if let Some(prev) = &winner {
                return prev == &candidate;
            }
            winner = Some(candidate.clone());
            true
        };
        // A missing internal letter or an extra key. Do not guess at
        // suffixes of names by adding or removing a final character.
        if i > 0 {
            for insert in 'a'..='z' {
                if !check(insert.encode_utf8(&mut [0; 4]), 0) {
                    return None;
                }
            }
        }
        let c = char::from(b);
        if let Some(&next) = word.as_bytes().get(i + 1) {
            if i > 0 && !check("", 1) {
                return None;
            }
            if b != next && !check(std::str::from_utf8(&[next, b]).ok()?, 2) {
                return None;
            }
        }
        for replacement in crate::typo::neighbours(c).chars() {
            if !check(replacement.encode_utf8(&mut [0; 4]), 1) {
                return None;
            }
        }
    }
    winner.map(|mut fixed| {
        fixed.push_str(&raw[word.len()..]);
        fixed
    })
}

type Spelling = (&'static str, Option<&'static str>);

/// Keep spellings in file order, including ones with an optional leading
/// separator (both "." and "n" can start ".NET").
fn spelling_candidates(raw: &str) -> &'static [Spelling] {
    static BY_FIRST: [OnceLock<Vec<Spelling>>; 129] = [const { OnceLock::new() }; 129];
    let first = raw.chars().next();
    let index = match first.map(typed_spelling_char) {
        Some(ch) if ch.is_ascii() => ch.to_ascii_lowercase() as usize,
        Some(_) => return &[],
        None => 128,
    };
    BY_FIRST[index].get_or_init(|| {
        let prefix = &raw[..first.map_or(0, char::len_utf8)];
        spellings()
            .filter(|(spelling, _)| matches_spelling(spelling, prefix, true))
            .collect()
    })
}

pub(crate) fn matching_spellings(raw: &str) -> impl Iterator<Item = Spelling> {
    spelling_candidates(raw)
        .iter()
        .copied()
        .filter(move |(spelling, _)| spells(spelling, raw))
}

pub(crate) fn canonical_spelling(raw: &str) -> Option<&'static str> {
    matching_spellings(raw).next().map(|(spelling, _)| spelling)
}

pub(crate) fn starts_spelling(raw: &str) -> bool {
    spelling_candidates(raw)
        .iter()
        .any(|(spelling, _)| matches_spelling(spelling, raw, true))
}

/// Whether the word list has `word` (lowercase). The list is sorted, so
/// this is a binary search over its lines.
fn in_word_list(word: &str) -> bool {
    let list = WORD_LIST.as_bytes();
    let mut body = 0;
    while list[body..].starts_with(b"#") {
        body = list[body..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(list.len(), |p| body + p + 1);
    }
    let text = &list[body..];
    let line_at = |i: usize| {
        let start = text[..i]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |p| p + 1);
        let end = text[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(text.len(), |p| start + p);
        (start, end)
    };
    let (mut lo, mut hi) = (0, text.len());
    while lo < hi {
        let (start, end) = line_at((lo + hi) / 2);
        let line = std::str::from_utf8(&text[start..end])
            .unwrap_or("")
            .trim_end_matches('\r');
        match line.cmp(word) {
            std::cmp::Ordering::Equal => return true,
            std::cmp::Ordering::Less => lo = (end + 1).min(text.len()),
            std::cmp::Ordering::Greater => hi = start,
        }
    }
    false
}

/// Detect a listed spelling at a kana boundary, including between two
/// other spans ("testnobest" reads てstのべst).
pub(crate) fn has_listed_part(raw: &str, reading: &str) -> bool {
    if in_word_list(&raw.to_ascii_lowercase()) {
        return false;
    }
    let index = word_index();
    let kana = |ch| matches!(ch, 'ぁ'..='ゖ' | 'ー');
    reading.char_indices().any(|(start, _)| {
        if start > 0 && !reading[..start].ends_with(kana) {
            return false;
        }
        let rest = &reading[start..];
        rest.char_indices()
            .map(|(i, ch)| i + ch.len_utf8())
            .take_while(|&end| end <= index.max_len)
            .any(|end| {
                let tail = &rest[end..];
                (start > 0 || !tail.is_empty())
                    && (tail.is_empty() || tail.starts_with(kana))
                    && index.get(&rest[..end]).is_some()
            })
    })
}

/// Whether `raw` types `spelling`, including its punctuation when present.
/// Spaces, dots, hyphens and underscores may be left out ("vscode" types
/// "VS Code"), while symbols like the # in C# identify the entry.
pub fn spells(spelling: &str, raw: &str) -> bool {
    matches_spelling(spelling, raw, false)
}

fn typed_spelling_char(ch: char) -> char {
    match crate::width::half_ascii_char(ch) {
        '。' | '｡' => '.',
        'ー' | '−' => '-',
        ch => ch,
    }
}

fn matches_spelling(spelling: &str, raw: &str, prefix: bool) -> bool {
    if !spelling.is_ascii() || !spelling.bytes().any(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    let mut keys = raw.chars().map(typed_spelling_char).peekable();
    for ch in spelling.chars() {
        if prefix && keys.peek().is_none() {
            return true;
        }
        if keys.next_if(|key| key.eq_ignore_ascii_case(&ch)).is_none()
            && !matches!(ch, ' ' | '.' | '-' | '_')
        {
            return false;
        }
    }
    keys.next().is_none()
}

/// A dedicated symbol key can stay in the composition if it is at a
/// punctuation position in a bundled spelling, even before it is complete.
pub(crate) fn accepts_spelling_symbol(raw: &str, symbol: char) -> bool {
    if raw.is_empty() || !typed_spelling_char(symbol).is_ascii_punctuation() {
        return false;
    }
    let mut keys = raw.to_owned();
    keys.push(symbol);
    starts_spelling(&keys)
}

/// (reading, spelling) for each bundled spelling whose keys are not romaji:
/// the reading is what typing the spelling gives (ぎてゅb for GitHub), so a
/// lattice can place the word there. Spellings that are also romaji (IME,
/// いめ) are left out so they don't take over Japanese input.
pub fn romaji_readings() -> &'static [(String, &'static str)] {
    static READINGS: OnceLock<Vec<(String, &'static str)>> = OnceLock::new();
    READINGS.get_or_init(|| {
        let _canonical = romaji::PunctuationScope::canonical();
        word_keys::bundled_readings(spellings())
    })
}

pub(crate) struct RomajiReadingIndex {
    entries: Box<[(&'static str, &'static str)]>,
    pub(crate) max_len: usize,
}

impl RomajiReadingIndex {
    #[inline]
    pub(crate) fn lookup_all(&self, reading: &str) -> &[(&'static str, &'static str)] {
        if reading.len() > self.max_len {
            return &[];
        }
        let reading = &*romaji::canonical_punctuation(reading);
        let lo = self.entries.partition_point(|&(r, _)| r < reading);
        if self.entries.get(lo).map(|&(r, _)| r) != Some(reading) {
            return &[];
        }
        let mut hi = lo + 1;
        while hi < self.entries.len() && self.entries[hi].0 == reading {
            hi += 1;
        }
        &self.entries[lo..hi]
    }

    #[inline]
    pub(crate) fn get(&self, reading: &str) -> Option<&'static str> {
        self.lookup_all(reading).first().map(|&(_, s)| s)
    }

    #[inline]
    pub(crate) fn contains_pair(&self, reading: &str, surface: &str) -> bool {
        self.lookup_all(reading).iter().any(|&(_, s)| s == surface)
    }
}

pub(crate) fn romaji_reading_index() -> &'static RomajiReadingIndex {
    static INDEX: OnceLock<RomajiReadingIndex> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut entries: Vec<(&'static str, &'static str)> = romaji_readings()
            .iter()
            .map(|(r, s)| (r.as_str(), *s))
            .collect();
        let max_len = entries.iter().map(|(r, _)| r.len()).max().unwrap_or(0);
        entries.sort_by_key(|&(r, _)| r);
        RomajiReadingIndex {
            entries: entries.into_boxed_slice(),
            max_len,
        }
    })
}

/// A registered spelling adjacent to kana should be converted as part of
/// the sentence, even if the entire sequence could be an unlisted word.
pub(crate) fn has_bundled_part(text: &str) -> bool {
    let kana = |ch: char| ('ぁ'..='ゖ').contains(&ch);
    let adjoins_kana =
        |start: usize, end: usize| text[..start].ends_with(kana) || text[end..].starts_with(kana);
    if text.bytes().any(|b| b.is_ascii_alphabetic()) {
        let idx = romaji_reading_index();
        for (start, _) in text.char_indices() {
            let rest = &text[start..];
            for (i, c) in rest.char_indices() {
                let len = i + c.len_utf8();
                if len > idx.max_len {
                    break;
                }
                if !idx.lookup_all(&rest[..len]).is_empty() && adjoins_kana(start, start + len) {
                    return true;
                }
            }
        }
    }
    marked_spelling_matches(text).any(|(start, end, _)| adjoins_kana(start, end))
}

fn marked_spellings() -> &'static [(String, &'static str)] {
    static READINGS: OnceLock<Vec<(String, &'static str)>> = OnceLock::new();
    READINGS.get_or_init(|| {
        let _canonical = romaji::PunctuationScope::canonical();
        let mut readings = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (spelling, _) in spellings().filter(|(s, _)| {
            s.is_ascii()
                && s.bytes()
                    .any(|b| b.is_ascii_digit() || b.is_ascii_punctuation())
        }) {
            let mut inputs = vec![String::new()];
            for key in spelling.bytes().filter(|&key| key != b' ') {
                if matches!(key, b'.' | b'-' | b'_') {
                    let omitted = inputs.clone();
                    for input in &mut inputs {
                        input.push(char::from(key));
                    }
                    inputs.extend(omitted);
                } else {
                    for input in &mut inputs {
                        input.push(char::from(key.to_ascii_lowercase()));
                    }
                }
            }
            for input in inputs {
                // Compact spellings without any markers already use the word index.
                if !input
                    .bytes()
                    .any(|b| b.is_ascii_digit() || b.is_ascii_punctuation())
                {
                    continue;
                }
                let reading = romaji::to_hiragana(&input);
                let doubled = word_keys::doubled_final_consonant(&reading);
                for reading in std::iter::once(reading).chain(doubled) {
                    if seen.insert(reading.clone()) {
                        readings.push((reading, spelling));
                    }
                }
            }
        }
        readings
    })
}

type MarkingPair = (String, &'static str);
type MarkingSlice = &'static [MarkingPair];

fn marked_spellings_split() -> (MarkingSlice, MarkingSlice) {
    static SPLIT: OnceLock<(Vec<MarkingPair>, Vec<MarkingPair>)> = OnceLock::new();
    let (non_ascii, ascii) = SPLIT.get_or_init(|| {
        let mut non_ascii = Vec::new();
        let mut ascii = Vec::new();
        for (reading, spelling) in marked_spellings() {
            if reading
                .bytes()
                .any(|b| b.is_ascii_alphanumeric() || b.is_ascii_punctuation())
            {
                ascii.push((reading.clone(), *spelling));
            } else {
                non_ascii.push((reading.clone(), *spelling));
            }
        }
        (non_ascii, ascii)
    });
    (non_ascii, ascii)
}

pub(crate) fn marked_spelling_matches(
    text: &str,
) -> impl Iterator<Item = (usize, usize, &'static str)> {
    let has_ascii_mark = text
        .bytes()
        .any(|b| b.is_ascii_digit() || b.is_ascii_punctuation());
    let has_jp_mark = text.contains(['。', '．', 'ー', '・']);
    if !has_ascii_mark && !has_jp_mark {
        return Vec::new().into_iter();
    }
    let has_ascii = has_ascii_mark || text.bytes().any(|b| b.is_ascii_alphanumeric());
    // The readings use 、 and 。; offsets into `text` stay the same.
    let canonical = romaji::canonical_punctuation(text);
    let (non_ascii, ascii) = marked_spellings_split();
    let slices: [&[(String, &'static str)]; 2] = if has_ascii {
        [non_ascii, ascii]
    } else {
        [non_ascii, &[]]
    };
    let mut matches = Vec::new();
    let text = &*canonical;
    let in_identifier = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    for slice in slices {
        for (reading, spelling) in slice {
            for (start, _) in text.match_indices(reading.as_str()) {
                let end = start + reading.len();
                if !text[..start].ends_with(in_identifier)
                    && !text[end..].starts_with(in_identifier)
                {
                    matches.push((start, end, *spelling));
                }
            }
        }
    }
    matches.into_iter()
}

/// (reading, spelling) for each bundled spelling whose keys are all romaji
/// (ime reads いめ for IME). These only convert at the start of the text,
/// where Japanese rarely begins with such kana.
pub fn kana_spelled_readings() -> &'static [(String, &'static str)] {
    static READINGS: OnceLock<Vec<(String, &'static str)>> = OnceLock::new();
    READINGS.get_or_init(|| {
        let mut out: Vec<(String, &'static str)> = Vec::new();
        for (spelling, _) in spellings() {
            let keys: String = spelling
                .chars()
                .filter(|c| !matches!(c, ' ' | '.' | '-'))
                .collect();
            if keys.len() < 3 || !keys.bytes().all(|b| b.is_ascii_alphabetic()) {
                continue;
            }
            let reading = romaji::to_hiragana(&keys.to_ascii_lowercase());
            // Typing "amazon" is typing the reading of アマゾン: the katakana
            // comes first there (katakana_name).
            if katakana_name(&reading).is_some() {
                continue;
            }
            // A doubled first kana is usually Japanese (aao reads ああお,
            // as in ああおいしい).
            let mut kana = reading.chars();
            if kana.next() == kana.next() {
                continue;
            }
            if !reading.bytes().any(|b| b.is_ascii_alphabetic())
                && !out.iter().any(|(r, _)| *r == reading)
            {
                out.push((reading, spelling));
            }
        }
        out
    })
}

/// Words in typed keys whose letters romaji splits around a little kana
/// ("kyouhasystemctl" reads きょうはsysてmctl): letter runs that are not
/// romaji, joined across at most two kana between them. Returns (reading,
/// keys) for each, when `raw` types exactly `reading`.
pub fn split_words(raw: &str, reading: &str) -> Vec<(String, String)> {
    let chars: Vec<(usize, char)> = reading.char_indices().collect();
    let letter = |c: char| c.is_ascii_alphabetic();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !letter(chars[i].1) {
            i += 1;
            continue;
        }
        // A letter run, then (≤2 kana, letter run) pairs.
        let start = i;
        let mut end = i;
        while end < chars.len() && letter(chars[end].1) {
            end += 1;
        }
        let mut joined = false;
        loop {
            let mut k = end;
            while k < chars.len() && !letter(chars[k].1) && k - end < 3 {
                k += 1;
            }
            let gap = k - end;
            if gap == 0 || gap > 2 || k >= chars.len() || !letter(chars[k].1) {
                break;
            }
            end = k;
            while end < chars.len() && letter(chars[end].1) {
                end += 1;
            }
            joined = true;
        }
        if joined {
            let (from, to) = (
                chars[start].0,
                chars.get(end).map_or(reading.len(), |c| c.0),
            );
            let span = &reading[from..to];
            // Bundled and listed words already convert with their spelling.
            let known =
                romaji_reading_index().get(span).is_some() || word_index().get(span).is_some();
            if let Some(keys) = keys_for(raw, &reading[..from], &reading[..to]).filter(|_| !known) {
                out.push((span.to_string(), keys));
            }
        }
        i = end;
    }
    out
}

/// The keys of `raw` that type the part of the reading between the
/// prefixes `before` and `upto`.
fn keys_for(raw: &str, before: &str, upto: &str) -> Option<String> {
    let prefix = |text: &str| {
        (0..=raw.len())
            .filter(|&i| raw.is_char_boundary(i))
            .find(|&i| romaji::to_hiragana(&raw[..i]) == text)
    };
    let (a, b) = (prefix(before)?, prefix(upto)?);
    (a < b).then(|| raw[a..b].to_string())
}

/// Readings of the word list's words whose keys are not romaji, mapped to
/// the word (てst -> test). Bundled spellings are not included. The build
/// script builds it (see `word_keys::build_index`), so it is read-only data
/// shared by every process using the IME.
pub struct WordIndex {
    readings: &'static str,
    /// `word_keys::ENTRY_BYTES` per entry, sorted by reading.
    entries: &'static [u8],
    /// Longest reading, in bytes.
    pub max_len: usize,
}

static INDEX: WordIndex = WordIndex {
    readings: include_str!(concat!(env!("OUT_DIR"), "/word_readings.txt")),
    entries: include_bytes!(concat!(env!("OUT_DIR"), "/word_entries.bin")),
    max_len: include!(concat!(env!("OUT_DIR"), "/word_max_len.rs")),
};

impl WordIndex {
    fn reading(&self, i: usize) -> &'static str {
        let (start, len, ..) = word_keys::decode(self.entries, i);
        &self.readings[start as usize..start as usize + len as usize]
    }

    pub fn get(&self, reading: &str) -> Option<&'static str> {
        if reading.len() > self.max_len {
            return None;
        }
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            match self.reading(mid).cmp(reading) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    let (.., start, len) = word_keys::decode(self.entries, mid);
                    return Some(&WORD_LIST[start as usize..start as usize + len as usize]);
                }
            }
        }
        None
    }

    pub fn len(&self) -> usize {
        self.entries.len() / word_keys::ENTRY_BYTES
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

pub fn word_index() -> &'static WordIndex {
    &INDEX
}

/// Guesses at the kana reading of an English word as a katakana loanword,
/// by filling in vowels the way loanwords do (best -> べすと, desk -> ですく,
/// check -> ちぇっく). Most guesses are wrong or not words; check them
/// against a dictionary.
pub fn loanword_readings(word: &str) -> Vec<String> {
    const MAX: usize = 16;
    let w: Vec<char> = word.to_ascii_lowercase().chars().collect();
    if w.iter().any(|c| !c.is_ascii_lowercase()) {
        return Vec::new();
    }
    let vowel = |c: char| "aeiou".contains(c);
    let vowel_at = |i: usize| w.get(i).is_some_and(|&c| vowel(c));
    // Only words read as spelled: vowel pairs (real, tail), th, w, ir/ur
    // (firm), a silent final e and plural -s (bucks) give wrong guesses
    // that are still words (レアル, タイル, フィルム, ブックス).
    let spelled = !w
        .windows(2)
        .any(|p| (vowel(p[0]) && vowel(p[1])) || matches!(p, ['t', 'h'] | ['i' | 'u', 'r']))
        && !w.contains(&'w')
        && !matches!(w.last(), Some('e' | 's'));
    if !spelled {
        return Vec::new();
    }
    let mut outs = vec![String::new()];
    let mut i = 0;
    while i < w.len() {
        let c = w[i];
        let last = i == w.len() - 1;
        let rest = &w[i..];
        let starts = |s: &str| rest.iter().copied().take(s.len()).eq(s.chars());
        let (opts, step): (Vec<String>, usize) =
            if rest.len() == 2 && matches!(rest, ['e' | 'o' | 'a', 'r']) {
                (vec!["a-".into()], 2)
            } else if starts("tion") {
                (vec!["shon".into()], 4)
            } else if starts("sh") || starts("ch") {
                let base: String = rest[..2].iter().collect();
                (
                    vec![if vowel_at(i + 2) {
                        base
                    } else {
                        format!("{base}i")
                    }],
                    2,
                )
            } else if starts("th") {
                (
                    vec![if vowel_at(i + 2) {
                        "s".into()
                    } else {
                        "su".into()
                    }],
                    2,
                )
            } else if starts("ck") {
                (vec!["kku".into()], 2)
            } else if c == 'y' && last {
                (vec!["i-".into(), "i".into()], 1)
            } else if vowel(c) {
                (vec![c.to_string()], 1)
            } else if c == 'x' {
                (vec!["kusu".into()], 1)
            } else {
                let next = w.get(i + 1).copied();
                let k = match c {
                    'l' => 'r',
                    'v' => 'b',
                    'q' => 'k',
                    'c' if next.is_some_and(|n| "eiy".contains(n)) => 's',
                    'c' => 'k',
                    x => x,
                };
                let opts = if vowel_at(i + 1) || (k == 'n' && !vowel_at(i + 1)) {
                    vec![k.to_string()]
                } else if next == Some(c) {
                    vec!["xtu".into()]
                } else if matches!(k, 't' | 'd') {
                    let mut v = vec![format!("{k}o")];
                    if last {
                        v.push(format!("xtu{k}o"));
                    }
                    v
                } else {
                    let mut v = vec![format!("{k}u")];
                    if last && matches!(k, 'k' | 'p' | 'g' | 'b') {
                        v.push(format!("xtu{k}u"));
                    }
                    v
                };
                (opts, 1)
            };
        let mut next_outs = Vec::with_capacity(MAX);
        'fill: for o in &outs {
            for p in &opts {
                if next_outs.len() == MAX {
                    break 'fill;
                }
                next_outs.push(format!("{o}{p}"));
            }
        }
        outs = next_outs;
        i += step;
    }
    outs.into_iter()
        .map(|r| romaji::to_hiragana(&r))
        .filter(|r| !r.bytes().any(|b| b.is_ascii_alphabetic()))
        .collect()
}

/// Whether every letter left in `reading` (keys that aren't romaji) is part
/// of an English word typed by its spelling: a bundled one, or with
/// `listed`, one from the word list. Such letters are a word, not a typo
/// ("busydesu" reads ぶsyです: busy, not 部署).
pub fn covers_letters(reading: &str, listed: bool) -> bool {
    if !reading.bytes().any(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    let index = word_index();
    let bundled = romaji_reading_index();
    let max_scan = if listed {
        bundled.max_len.max(index.max_len)
    } else {
        bundled.max_len
    };
    let mut covered = vec![false; reading.len()];
    let mut mark = |start: usize, len: usize| {
        covered[start..start + len]
            .iter_mut()
            .for_each(|c| *c = true)
    };
    for (start, _) in reading.char_indices() {
        let rest = &reading[start..];
        let mut has_ascii = false;
        for (i, c) in rest.char_indices() {
            let end = i + c.len_utf8();
            if end > max_scan {
                break;
            }
            if c.is_ascii_alphabetic() {
                has_ascii = true;
            }
            if !has_ascii {
                continue;
            }
            let sub = &rest[..end];
            if bundled.get(sub).is_some() || (listed && index.get(sub).is_some()) {
                mark(start, end);
            }
        }
    }
    for (start, end, _) in marked_spelling_matches(reading) {
        mark(start, end - start);
    }
    for (merged, suffix_ch) in [("しゃ", 's'), ("ちゃ", 'c')] {
        if !reading.contains(merged) {
            continue;
        }
        let max_stem = max_scan.max(32);
        let mut probe = String::new();
        for (pos, _) in reading.match_indices(merged) {
            let prefix = &reading[..pos];
            for (start, _) in prefix.char_indices().rev() {
                if pos - start > max_stem {
                    break;
                }
                probe.clear();
                probe.push_str(&prefix[start..]);
                probe.push(suffix_ch);
                let matched =
                    bundled.get(&probe).is_some() || (listed && index.get(&probe).is_some());
                if matched {
                    mark(start, pos - start);
                }
            }
        }
    }
    reading
        .bytes()
        .zip(&covered)
        .all(|(b, c)| !b.is_ascii_alphabetic() || *c)
}

/// Whether `text` ends with a suffix that can match [`is_spelling`] with at
/// least one ASCII letter. Used to avoid a full conversion on pending consonant
/// keystrokes that cannot complete an English spelling.
pub fn has_spelling_suffix(text: &str, listed: bool) -> bool {
    if !text.bytes().any(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    let bundled = romaji_reading_index();
    let index = word_index();
    let max_scan = if listed {
        bundled.max_len.max(index.max_len)
    } else {
        bundled.max_len
    };
    let mut has_ascii = false;
    for (start, c) in text.char_indices().rev() {
        let len = text.len() - start;
        if len > max_scan {
            break;
        }
        if c.is_ascii_alphabetic() {
            has_ascii = true;
        }
        if !has_ascii {
            continue;
        }
        let sub = &text[start..];
        if bundled.get(sub).is_some() || (listed && index.get(sub).is_some()) {
            return true;
        }
    }
    let canonical = romaji::canonical_punctuation(text);
    marked_spellings()
        .iter()
        .any(|(r, _)| canonical.ends_with(r.as_str()))
        || kana_spelled_readings()
            .iter()
            .any(|(r, _)| text.ends_with(r.as_str()))
}

/// Whether `surface` is a bundled spelling or listed word typed as
/// `reading` (for keeping such words when reranking).
pub fn is_spelling(reading: &str, surface: &str) -> bool {
    let has_letters = reading.bytes().any(|b| b.is_ascii_alphabetic());
    // The word index and bundled lists yield ASCII spellings. Only the
    // loanword rule can protect a non-ASCII surface.
    if !surface.is_ascii() {
        return has_letters && surface.chars().all(|c| matches!(c, 'ァ'..='ヺ' | 'ー'));
    }
    (has_letters
        && (word_index().get(reading) == Some(surface)
            || romaji_reading_index().contains_pair(reading, surface)))
        || {
            let reading = romaji::canonical_punctuation(reading);
            marked_spellings()
                .iter()
                .any(|(r, s)| *r == reading && *s == surface)
        }
        || kana_spelled_readings()
            .iter()
            .any(|(r, s)| r == reading && *s == surface)
}

/// Whether `surface` is the English word typed as `reading`: ASCII
/// letters whose keys are not romaji ("test" for てst; not "kore" for これ).
pub fn typed_word(reading: &str, surface: &str) -> bool {
    surface.len() >= 3
        && surface.bytes().all(|b| b.is_ascii_alphabetic())
        && reading.bytes().any(|b| b.is_ascii_alphabetic())
        && romaji::to_hiragana(&surface.to_ascii_lowercase()) == reading
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marked_spellings_match_every_punctuation_style() {
        use crate::romaji::{PunctuationScope, PunctuationStyle};
        // Whichever style first builds the cache, both must match.
        for style in [
            PunctuationStyle::Fullwidth,
            PunctuationStyle::Japanese,
            PunctuationStyle::Fullwidth,
        ] {
            let _style = PunctuationScope::enter(style);
            for (typed, spelling) in [("node.js", "Node.js"), ("m.2", "M.2")] {
                let reading = romaji::to_hiragana(typed);
                assert!(
                    marked_spelling_matches(&reading).any(|(_, _, s)| s == spelling),
                    "{style:?} {reading}"
                );
                assert!(is_spelling(&reading, spelling), "{style:?} {reading}");
                assert!(has_spelling_suffix(&reading, false), "{style:?} {reading}");
            }
        }
    }

    #[test]
    fn spellings_accept_optional_separators_and_normalize_width() {
        assert!(spells("GitHub", "github"));
        assert!(spells("VS Code", "vscode"));
        assert!(spells("Node.js", "nodejs"));
        assert!(spells("M.2", "ｍ。２"));
        assert!(spells("GLM-5.3", "glm5。3"));
        assert!(spells("Q4_K_M", "q4km"));
        assert!(spells("C#", "c＃"));
        assert!(!spells("M.2", "m-2"));
        assert!(!spells("GGUF", "gg.uf"));
        assert!(!spells("GitHub", "githu"));
        assert!(!spells("C#", "c"));
    }

    #[test]
    fn indexed_spellings_match_the_file_order() {
        let variants = ["", ".", "。Ｎ", "ＮＥＴ", "ｍ。２", "q4km", "日本語"];
        for raw in spellings().map(|(word, _)| word).chain(variants) {
            let expected: Vec<_> = spellings().filter(|(word, _)| spells(word, raw)).collect();
            assert_eq!(
                matching_spellings(raw).collect::<Vec<_>>(),
                expected,
                "{raw}"
            );
            assert_eq!(
                starts_spelling(raw),
                spellings().any(|(word, _)| matches_spelling(word, raw, true)),
                "{raw}"
            );
        }
    }

    #[test]
    fn readings_are_only_for_keys_that_are_not_romaji() {
        let r = romaji_readings();
        assert!(
            r.iter()
                .any(|(reading, s)| reading == "ぎてゅb" && *s == "GitHub")
        );
        assert!(r.iter().any(|(_, s)| *s == "Discord"));
        // "ime" is also いめ; it stays Japanese.
        assert!(!r.iter().any(|(_, s)| *s == "IME"));
    }

    #[test]
    fn word_list_keeps_only_words_that_are_not_romaji() {
        let w = word_index();
        assert!(w.len() > 10_000, "{}", w.len());
        assert_eq!(w.get("てst"), Some("test"));
        assert_eq!(w.get("てsっ"), Some("test"));
        assert!(w.get("すし").is_none());
        assert!(w.get("からおけ").is_none());
        // Bundled spellings keep their own case.
        assert!(w.get("ぎてゅb").is_none());
        assert!(is_spelling("ぎてゅb", "GitHub"));
        assert!(is_spelling("てst", "test"));
        assert!(typed_word("てst", "test"));
        assert!(!typed_word("これ", "kore"));
        assert!(loanword_readings("best").contains(&"べすと".to_string()));
        assert!(loanword_readings("desktop").contains(&"ですくとっぷ".to_string()));
        assert!(loanword_readings("check").contains(&"ちぇっく".to_string()));
        assert!(covers_letters("こんしゅうはぶsyです", true));
        assert!(!covers_letters("こんしゅうはぶsyです", false));
        assert!(covers_letters("んぎんxをつかう", false));
        assert!(!covers_letters("しgとお", true));
        assert!(!covers_letters("これ", true));
    }
}

#[cfg(test)]
mod split_tests {
    use super::*;

    #[test]
    fn prebuilt_index_matches_the_word_list() {
        let bundled: std::collections::HashSet<&str> =
            romaji_readings().iter().map(|(r, _)| r.as_str()).collect();
        let (readings, entries) = word_keys::build_index(WORD_LIST, &bundled);
        assert_eq!(readings, INDEX.readings);
        assert_eq!(word_keys::encode(&entries), INDEX.entries);
        assert!(INDEX.len() > 50_000, "{}", INDEX.len());
        assert_eq!(INDEX.get("てst"), Some("test"));
        assert_eq!(INDEX.get("ぶsy"), Some("busy"));
        assert_eq!(INDEX.get("これ"), None);
    }

    #[test]
    fn word_list_lookup_finds_every_word() {
        let words: Vec<&str> = WORD_LIST
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
            .collect();
        for w in &words {
            assert!(in_word_list(w), "{w}");
        }
        for w in ["", "a", "zzzzzz", "helloo", "aaaaa"] {
            assert!(!in_word_list(w), "{w}");
        }
        assert!(is_known_word("Hello") && is_known_word("GitHub") && !is_known_word("Hellowo"));
    }

    #[test]
    fn letter_runs_join_across_little_kana() {
        let raw = "kyouhasystemctl";
        let reading = romaji::to_hiragana(raw);
        assert_eq!(
            split_words(raw, &reading),
            vec![("sysてmctl".to_string(), "systemctl".to_string())]
        );
        // One run alone, or runs far apart, are not joined.
        assert!(split_words("kinoutest", &romaji::to_hiragana("kinoutest")).is_empty());
        let raw = "bxkaisyanox";
        assert!(split_words(raw, &romaji::to_hiragana(raw)).is_empty());
    }
}
