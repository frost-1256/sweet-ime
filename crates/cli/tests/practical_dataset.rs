//! Structural checks for the frozen practical benchmark. These run without a
//! dictionary so every CI platform validates the checked-in data.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Deserialize)]
struct Item {
    id: String,
    category: String,
    #[serde(default)]
    context: String,
    reading: String,
    expected: Vec<String>,
}

const CATEGORIES: [&str; 8] = [
    "chat", "email", "schedule", "life", "work", "tech", "news", "study",
];

fn eval_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../eval")
        .join(name)
}

fn is_hiragana(ch: char) -> bool {
    ('\u{3041}'..='\u{3096}').contains(&ch)
}

fn is_reading_char(ch: char) -> bool {
    is_hiragana(ch) || ch == 'ー' || "、。！？".contains(ch) || ch.is_ascii_digit()
}

fn legacy_pairs(path: &Path) -> HashSet<(String, String)> {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    let mut pairs = HashSet::new();
    for line in text.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() >= 5 {
            pairs.insert((fields[1].to_string(), fields[4].to_string()));
        }
    }
    pairs
}

#[test]
fn practical_dataset_is_frozen_and_valid() {
    let path = eval_path("practical.jsonl");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    let mut items = Vec::new();
    for (line_number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let item: Item = serde_json::from_str(line)
            .unwrap_or_else(|error| panic!("parse line {}: {error}", line_number + 1));
        items.push(item);
    }

    assert_eq!(
        items.len(),
        400,
        "practical benchmark must stay at 400 items"
    );
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut ids = HashSet::new();
    let mut readings = HashSet::new();
    let mut expected_sentences = HashSet::new();
    let mut variants = 0;
    for item in &items {
        assert!(ids.insert(item.id.as_str()), "duplicate id {}", item.id);
        assert!(
            readings.insert(item.reading.as_str()),
            "duplicate reading in {}",
            item.id
        );
        assert!(!item.reading.is_empty(), "{} has no reading", item.id);
        assert!(
            item.reading.chars().all(is_reading_char),
            "{} has a non-kana reading: {}",
            item.id,
            item.reading
        );
        assert!(!item.expected.is_empty(), "{} has no references", item.id);
        assert!(
            item.expected.len() <= 2,
            "{} has more than one accepted variant",
            item.id
        );
        variants += item.expected.len() - 1;
        for expected in &item.expected {
            assert!(!expected.is_empty(), "{} has an empty reference", item.id);
            assert!(
                !expected.chars().any(char::is_whitespace),
                "{} has whitespace in a reference",
                item.id
            );
            assert!(
                expected_sentences.insert(expected.as_str()),
                "duplicate reference in {}",
                item.id
            );
        }
        assert!(
            item.context.is_empty(),
            "{} unexpectedly uses context",
            item.id
        );
        let prefix = format!("{}-", item.category);
        assert!(
            item.id.starts_with(&prefix),
            "{} does not match its category",
            item.id
        );
        let number = item.id[prefix.len()..].parse::<usize>();
        assert!(
            number.is_ok_and(|n| (1..=50).contains(&n)),
            "{} does not use a 001-050 suffix",
            item.id
        );
        *counts.entry(item.category.as_str()).or_default() += 1;
    }

    assert_eq!(counts.len(), CATEGORIES.len());
    for category in CATEGORIES {
        assert_eq!(counts.get(category), Some(&50), "{category} item count");
    }
    assert_eq!(variants, 31, "accepted variant count");

    let legacy: HashSet<(String, String)> = legacy_pairs(&eval_path("everyday.tsv"))
        .union(&legacy_pairs(&eval_path("newwords.tsv")))
        .cloned()
        .collect();
    for item in &items {
        for expected in &item.expected {
            assert!(
                !legacy.contains(&(item.reading.clone(), expected.clone())),
                "{} duplicates an everyday/newwords item",
                item.id
            );
        }
    }
}
