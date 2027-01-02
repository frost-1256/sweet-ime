//! `eval-bunsetsu`: checks where Space conversion splits a sentence into
//! bunsetsu, as the user sees it in the preedit.
//!
//! Each line of the TSV is `reading<TAB>expected`, where `expected` is the
//! converted text with `|` between bunsetsu, for example
//! `きょうはいいてんきですね<TAB>今日は|いい|天気ですね`.
//! Boundaries are only scored when the converted text matches, so a wrong
//! kanji does not count as a wrong split.

use anyhow::{Context, Result};
use sweet_engine::{Converter, Key, Options, Session};

/// Converts `reading` with Space and returns its bunsetsu.
pub fn segments(conv: &Converter, reading: &str) -> Vec<String> {
    let mut s = Session::new();
    s.options = Options {
        live_conversion: false,
        suggestions: false,
        ..Options::default()
    };
    for ch in reading.chars() {
        s.handle(conv, Key::Char(ch));
    }
    s.handle(conv, Key::Space);
    let p = s.preedit();
    p.spans
        .iter()
        .map(|&(a, b, _)| p.text[a..b].to_string())
        .collect()
}

/// Byte offsets of the boundaries between `parts`.
fn boundaries(parts: &[impl AsRef<str>]) -> Vec<usize> {
    let mut at = 0;
    let mut out = Vec::new();
    for part in &parts[..parts.len().saturating_sub(1)] {
        at += part.as_ref().len();
        out.push(at);
    }
    out
}

pub fn eval(conv: &Converter, path: &str) -> Result<()> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let (mut total, mut exact, mut same_text) = (0, 0, 0);
    let (mut hit, mut got_n, mut want_n) = (0usize, 0usize, 0usize);
    for line in text.lines() {
        let Some((reading, expected)) = line.split_once('\t') else {
            continue;
        };
        if reading.starts_with('#') {
            continue;
        }
        total += 1;
        let want: Vec<&str> = expected.split('|').collect();
        let got = segments(conv, reading);
        let ok = got.iter().map(String::as_str).eq(want.iter().copied());
        if ok {
            exact += 1;
        }
        if got.concat() == want.concat() {
            same_text += 1;
            let (g, w) = (boundaries(&got), boundaries(&want));
            hit += g.iter().filter(|b| w.contains(b)).count();
            got_n += g.len();
            want_n += w.len();
        }
        if !ok {
            let mark = if got.concat() == want.concat() {
                "SPLIT"
            } else {
                "TEXT "
            };
            println!(
                "{mark} {reading}\n      want {}\n      got  {}",
                want.join("|"),
                got.join("|")
            );
            if std::env::var_os("SWEET_BUNSETSU_WORDS").is_some() {
                println!("      words {}", words(conv, reading));
            }
        }
    }
    let pct = |a: usize, b: usize| {
        if b == 0 {
            0.0
        } else {
            100.0 * a as f64 / b as f64
        }
    };
    println!(
        "sentences {total}: exact {exact} ({:.1}%), same text {same_text}",
        pct(exact, total)
    );
    println!(
        "boundaries on same text: precision {:.1}% ({hit}/{got_n}), recall {:.1}% ({hit}/{want_n})",
        pct(hit, got_n),
        pct(hit, want_n)
    );
    Ok(())
}

/// The best conversion's words with their parts of speech, for debugging.
fn words(conv: &Converter, reading: &str) -> String {
    let dict = conv.dictionary();
    conv.convert_best(reading, &[], "")
        .first()
        .map(|best| {
            best.segments
                .iter()
                .flat_map(|s| &s.words)
                .map(|w| {
                    let f = dict.feature(w.lid).unwrap_or("");
                    let pos: Vec<&str> = f.split(',').take(2).collect();
                    let origin = if w.learned {
                        ",learned"
                    } else if w.user {
                        ",user"
                    } else {
                        ""
                    };
                    format!("{}[{}{origin}]", w.surface, pos.join(","))
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

/// Prints `reading<TAB>bunsetsu` for each reading in `path`, one per line,
/// to compare segmentations before and after a change.
pub fn dump(conv: &Converter, path: &str) -> Result<()> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    for reading in text
        .lines()
        .map(|l| l.split('\t').next().unwrap_or("").trim())
    {
        if reading.is_empty() || reading.starts_with('#') {
            continue;
        }
        println!("{reading}\t{}", segments(conv, reading).join("|"));
    }
    Ok(())
}
