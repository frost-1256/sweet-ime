//! The adverb 大して ("not very", also written たいして) takes a negative
//! predicate. In affirmative sentences the reading たいして is 対して, but the
//! model often prefers the adverb after と because of phrases such as
//! と大して変わらない.

use crate::Conversion;

const READING: &str = "たいして";
/// Spellings of the adverb.
const SURFACES: &[&str] = &["大して", READING];

/// Negative endings, including colloquial and Kansai forms. Matching too
/// much only keeps the model's choice, as before.
const NEGATIVES: &[&str] = &[
    "ない",
    "なかっ",
    "なく",
    "なけれ",
    "ません",
    "ず",
    "ぬ",
    "ねえ",
    "ねぇ",
    "ねー",
    "へん",
    "らん",
    "せん",
];

/// Whether `c` uses the adverb for たいして with no negative ending after it
/// in `reading`.
pub(super) fn lacks_negation(reading: &str, c: &Conversion) -> bool {
    let mut at = 0;
    for word in c.segments.iter().flat_map(|s| &s.words) {
        let start = at;
        at += word.reading.len();
        if !SURFACES
            .iter()
            .any(|surface| word.surface.contains(surface))
        {
            continue;
        }
        // A generated conversion can be a single word for the whole reading.
        let Some(offset) = word.reading.find(READING) else {
            continue;
        };
        let rest = reading.get(start + offset + READING.len()..).unwrap_or("");
        let clause_rest = rest
            .split(['。', '．', '！', '!', '？', '?', '\n', '\r'])
            .next()
            .unwrap_or("");
        if !NEGATIVES
            .iter()
            .any(|negative| clause_rest.contains(negative))
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::lacks_negation;
    use crate::{Conversion, Segment, Word};

    fn conv(reading: &str, surface: &str) -> Conversion {
        Conversion {
            segments: vec![Segment {
                reading: reading.into(),
                surface: surface.into(),
                words: vec![Word {
                    reading: reading.into(),
                    surface: surface.into(),
                    lid: 0,
                    rid: 0,
                    cost: 0,
                    learned: false,
                    user: false,
                }],
            }],
            cost: 0,
        }
    }

    #[test]
    fn negation_in_a_later_sentence_does_not_license_adverb() {
        let reading = "これにたいしてさんせいだ。もんだいはない。";
        assert!(lacks_negation(
            reading,
            &conv(reading, "これ大して賛成だ。問題はない。")
        ));
        assert!(!lacks_negation(
            reading,
            &conv(reading, "これに対して賛成だ。問題はない。")
        ));
        let single = "たいしておもしろくない。";
        assert!(!lacks_negation(single, &conv(single, "大して面白くない。")));
    }
}
