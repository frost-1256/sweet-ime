//! Offline layer probe. Run with SWEET_ZENZ, SWEET_IME_DICT, SWEET_PROBE_INPUT
//! (JSONL with reading, optional context and expected string array), SWEET_PROBE_OUT.
//! cargo test --release -p sweet-zenz --lib probe_early_exit -- --ignored --nocapture
//! Set SWEET_PROBE_HEAD_ONLY=1 in a separate run to estimate scoring overhead
//! including embeddings, normalization, the vocabulary projection and softmax.
//! SWEET_PROBE_SKIP instead selects layer ablations. Example: "0,5,6,5+6"
//! compares the full model (0), two single skips and a pair (one-based).
//! The mixed rank omits generation, trie pruning and spelling-specific overrides.
use crate::{Zenz, ZenzReranker, is_mid_sentence};
use serde_json::{Value, json};
use std::{
    env,
    fs::File,
    io::{BufRead, BufReader, BufWriter, Write},
    time::Instant,
};
use sweet_engine::{Converter, Dictionary, Reranker};

#[test]
#[ignore = "requires a local small model, dictionary and evaluation set"]
fn probe_early_exit() {
    let path = |key| env::var(key).unwrap();
    let variants = probe_variants();
    let model = path("SWEET_ZENZ");
    let conv = Converter::new(Dictionary::open(path("SWEET_IME_DICT")).unwrap());
    let full = ZenzReranker::new(Zenz::load(&model).unwrap());
    assert!(full.zenz.is_small());
    let mut cases = Vec::new();
    let input = BufReader::new(File::open(path("SWEET_PROBE_INPUT")).unwrap());
    for (index, line) in input.lines().enumerate() {
        let row: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let reading = row["reading"].as_str().unwrap();
        let context = row["context"].as_str().unwrap_or_default();
        let mid = is_mid_sentence(context);
        let pool = conv.lattice_candidates(reading, context, full.candidates_for(reading, context));
        if full.is_confident_lattice(reading, context, &pool) {
            continue;
        }
        let Some(cost) = pool.iter().map(|c| c.cost).min() else {
            continue;
        };
        let mut surfaces = Vec::new();
        let mut penalties = Vec::new();
        let mix = full.effective_mix(reading.chars().count(), mid);
        for c in pool {
            let delta = c.cost.saturating_sub(cost);
            if delta > if mid { 3200 } else { 2000 } {
                continue;
            }
            let surface = c.surface();
            if surfaces.contains(&surface) {
                continue;
            }
            surfaces.push(surface);
            penalties.push(mix * delta as f32 / 500.);
        }
        if surfaces.len() < 2 {
            continue;
        }
        let correct: Vec<_> = surfaces
            .iter()
            .map(|s| {
                row["expected"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == s))
            })
            .collect();
        cases.push((
            index,
            full.zenz.prompt_for(reading, context),
            surfaces,
            penalties,
            correct,
        ));
    }
    assert!(!cases.is_empty());
    drop(full);
    let mut out = BufWriter::new(File::create(path("SWEET_PROBE_OUT")).unwrap());
    for skipped in variants {
        // Remove corresponding parameters in descending order so indices
        // always refer to the original model. Never reuse KV caches across masks.
        let mut z = Zenz::load(&model).unwrap();
        for &layer in skipped.iter().rev() {
            z.model.layers.remove(layer - 1);
            z.model.weight_layers.remove(layer - 1);
        }
        let depth = z.model.layers.len();
        z.model.cfg.n_layer = depth;
        let mut elapsed = 0.;
        for (index, prompt, surfaces, penalties, correct) in &cases {
            let start = Instant::now();
            let scores = z.score_candidates(prompt, surfaces, true);
            let ms = start.elapsed().as_secs_f64() * 1000.;
            elapsed += ms;
            assert_eq!(scores.len(), surfaces.len());
            assert!(scores.iter().all(|v| v.is_finite()));
            let mixed: Vec<_> = scores.iter().zip(penalties).map(|(s, p)| s - p).collect();
            let record = json!({
                "index": index, "depth": depth, "skipped": skipped, "ms": ms,
                "scores": scores, "mixed": mixed, "correct": correct,
            });
            writeln!(out, "{record}").unwrap();
        }
        out.flush().unwrap();
        eprintln!(
            "depth {depth} skipped {skipped:?} cases {} mean {:.3} ms",
            cases.len(),
            elapsed / cases.len() as f64
        );
    }
}

fn probe_variants() -> Vec<Vec<usize>> {
    if let Ok(spec) = env::var("SWEET_PROBE_SKIP") {
        return parse_skips(&spec);
    }
    if env::var("SWEET_PROBE_HEAD_ONLY").as_deref() == Ok("1") {
        return vec![(1..=12).collect()];
    }
    (1..=12).map(|depth| (depth + 1..=12).collect()).collect()
}

fn parse_skips(spec: &str) -> Vec<Vec<usize>> {
    spec.split(',')
        .map(|part| {
            if part == "0" {
                return Vec::new();
            }
            let mut layers: Vec<usize> = part.split('+').map(|v| v.parse().unwrap()).collect();
            layers.sort_unstable();
            assert!(layers.iter().all(|l| (1..=12).contains(l)));
            assert!(layers.windows(2).all(|w| w[0] != w[1]));
            assert!(layers.len() < 12);
            layers
        })
        .collect()
}

#[test]
fn skips_reference_original_one_based_layers() {
    assert_eq!(parse_skips("0,12,9+5"), [vec![], vec![12], vec![5, 9]]);
}

#[test]
#[should_panic]
fn duplicate_layers_are_not_removed_twice() {
    parse_skips("5+5");
}
