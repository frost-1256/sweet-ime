//! External dictionaries against the real system dictionary.
//! Skipped when data/system.dict has not been built.

use std::path::{Path, PathBuf};

use sweet_engine::external_dict::{self, ExternalDictionaries};
use sweet_engine::{Converter, Dictionary};

fn converter_with(dir: &Path, settings: &Path) -> Option<Converter> {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/system.dict");
    let dict = Dictionary::open(p).ok()?;
    Some(
        Converter::new(dict).with_external_dictionaries(ExternalDictionaries::new(
            dir.to_path_buf(),
            settings.to_path_buf(),
        )),
    )
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sweet-ime-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn best(conv: &Converter, reading: &str) -> String {
    conv.convert(reading, &[], 1)
        .first()
        .map(|r| r.surface())
        .unwrap_or_default()
}

#[test]
fn external_words_convert_and_predict_until_turned_off() {
    let dir = temp_dir("external-dict");
    let settings = dir.join("dictionaries.txt");
    let Some(conv) = converter_with(&dir, &settings) else {
        return;
    };

    // Before the file exists, the word is unknown.
    assert_ne!(best(&conv, "ぽむぽむさん"), "ポムポム燦");

    let (bytes, count) = external_dict::compile(
        "ぽむぽむさん\tポムポム燦\t固有名詞\nぽむぽむさん\tぽむ燦々\tサジェストのみ\n",
    )
    .unwrap();
    assert_eq!(count, 2);
    std::fs::write(dir.join("sweet.dict"), bytes).unwrap();
    // The folder is checked again after a short delay.
    std::thread::sleep(std::time::Duration::from_millis(600));

    assert_eq!(best(&conv, "ぽむぽむさん"), "ポムポム燦");
    assert_eq!(conv.external_dictionaries(), [("sweet.dict".to_owned(), 2)]);
    let predicted = conv.predict("ぽむぽむ", 9);
    assert!(
        predicted.contains(&"ポムポム燦".to_owned()),
        "{predicted:?}"
    );
    // A suggestion-only word is predicted but never converted.
    assert!(predicted.contains(&"ぽむ燦々".to_owned()), "{predicted:?}");
    assert!(
        !conv
            .convert("ぽむぽむさん", &[], 10)
            .iter()
            .any(|r| r.surface() == "ぽむ燦々")
    );
    // Ordinary words keep converting as before.
    assert_eq!(
        best(&conv, "きょうはいいてんきですね"),
        "今日はいい天気ですね"
    );

    external_dict::set_enabled(&settings, "sweet.dict", false).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(600));
    assert_ne!(best(&conv, "ぽむぽむさん"), "ポムポム燦");
    assert!(conv.external_dictionaries().is_empty());

    drop(conv);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn external_dictionaries_open_only_when_first_needed() {
    let dir = temp_dir("external-dict-lazy");
    let settings = dir.join("dictionaries.txt");
    let (bytes, _) = external_dict::compile("ぽむ\tポム\t名詞\n").unwrap();
    std::fs::write(dir.join("pom.dict"), bytes).unwrap();
    let dictionaries = ExternalDictionaries::new(dir.clone(), settings);
    assert!(!dictionaries.is_loaded());
    // A file that is not a lexicon is skipped, not an error.
    std::fs::write(dir.join("broken.dict"), b"not a dictionary").unwrap();
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/system.dict");
    let Ok(dict) = Dictionary::open(p) else {
        return;
    };
    let conv = Converter::new(dict).with_external_dictionaries(dictionaries);
    assert_eq!(conv.external_dictionaries(), [("pom.dict".to_owned(), 1)]);
    drop(conv);
    std::fs::remove_dir_all(&dir).unwrap();
}
