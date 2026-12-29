//! Replay kana prefixes with up to four lattice candidates from the workspace root.
//! BENCH_SUBSET=1 also times rescoring a subset of each candidate list.
//! SWEET_ZENZ overrides the default model. Use BENCH_COLD=1 for a cold reference.
use std::time::Instant;
use sweet_engine::{Converter, Dictionary};
use sweet_zenz::Zenz;

fn report(name: &str, mut times: Vec<u128>) {
    times.sort_unstable();
    let n = times.len();
    println!(
        "{name} n={n} mean={} p50={} p95={} us",
        times.iter().sum::<u128>() / n as u128,
        times[n / 2],
        times[(95 * n).div_ceil(100) - 1]
    );
}
fn main() {
    let cold = std::env::var_os("BENCH_COLD").is_some();
    let subsets = std::env::var_os("BENCH_SUBSET").is_some();
    let path = std::env::var_os("SWEET_ZENZ").unwrap_or_else(|| "data/zenz-v3.1-small.swz".into());
    let z = Zenz::load(path).unwrap();
    let conv = Converter::new(Dictionary::open("data/system.dict").unwrap());
    let mut cases = Vec::new();
    for r in include_str!("../../../eval/everyday.tsv")
        .lines()
        .filter(|l| l.starts_with("OK:"))
        .filter_map(|l| l.split('\t').nth(1))
    {
        for (i, (pos, ch)) in r.char_indices().enumerate() {
            let input = &r[..pos + ch.len_utf8()];
            let c: Vec<_> = conv
                .convert(input, &[], 4)
                .iter()
                .map(|x| x.surface())
                .collect();
            if !c.is_empty() {
                cases.push((i, z.prompt_for(input, ""), c));
            }
        }
    }
    for (_, p, c) in cases.iter().take(16) {
        z.score(p, c);
    }
    println!("initial {:?}", sweet_engine::system_load::state());

    let mut warm = vec![];
    let mut subset = vec![];
    let mut previous = Vec::new();
    let mut hits = 0;
    let mut possible = 0;
    let mut rows = 0;
    let mut top = Vec::new();
    for (i, p, c) in cases.iter().take(512) {
        if *i == 0 {
            z.release_memory();
            previous.clear();
        }
        let ids = z.encode_prompt(p);
        let common = ids
            .iter()
            .zip(&previous)
            .take_while(|(a, b)| a == b)
            .count();
        hits += usize::from(common > 0);
        rows += common;
        possible += ids.len();
        previous = ids;
        if cold {
            z.release_memory();
        }
        let now = Instant::now();
        let a = z.score(p, c);
        warm.push(now.elapsed().as_micros());
        top.push(
            (0..a.len())
                .max_by(|&a1, &b| a[a1].total_cmp(&a[b]))
                .unwrap(),
        );
        if subsets && c.len() > 1 {
            let now = Instant::now();
            let b = z.score(p, &c[1..]);
            subset.push(now.elapsed().as_micros());
            assert!(b.iter().zip(&a[1..]).all(|(x, y)| (x - y).abs() < 0.01));
        }
    }
    println!(
        "potential prefix matches {hits}/{} rows {rows}/{possible}",
        warm.len()
    );
    report(if cold { "cold" } else { "typing" }, warm);
    if !subset.is_empty() {
        report("subset", subset);
    }
    let mut hash = std::hash::DefaultHasher::new();
    std::hash::Hash::hash(&top, &mut hash);
    println!("top-1 checksum {:016x}", std::hash::Hasher::finish(&hash));
}
