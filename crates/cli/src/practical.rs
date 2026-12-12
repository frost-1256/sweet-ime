//! Generic JSONL benchmark runner with exact-match, MinCER, per-category and
//! latency reporting. The Japanese benchmark data lives in the separate
//! `ja-ime-bench` repository: <https://github.com/frost-1256/ja-ime-bench>.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sweet_engine::Converter;

#[derive(Deserialize)]
struct Item {
    id: String,
    category: String,
    #[serde(default)]
    context: String,
    reading: String,
    expected: Vec<String>,
}

#[derive(Default)]
struct Score {
    strict: usize,
    accepted: usize,
    sum_min_cer: f64,
    sum_sq_min_cer: f64,
    elapsed: Vec<Duration>,
}

impl Score {
    fn add(&mut self, strict: bool, accepted: bool, min_cer: f64, elapsed: Duration) {
        self.strict += usize::from(strict);
        self.accepted += usize::from(accepted);
        self.sum_min_cer += min_cer;
        self.sum_sq_min_cer += min_cer * min_cer;
        self.elapsed.push(elapsed);
    }

    fn mean_cer(&self) -> f64 {
        if self.elapsed.is_empty() {
            0.0
        } else {
            self.sum_min_cer / self.elapsed.len() as f64
        }
    }

    fn cer_standard_error(&self) -> f64 {
        let n = self.elapsed.len() as f64;
        if n == 0.0 {
            return 0.0;
        }
        let mean = self.mean_cer();
        let variance = (self.sum_sq_min_cer / n - mean * mean).max(0.0);
        (variance / n).sqrt()
    }

    fn timing(&mut self) -> (f64, f64) {
        if self.elapsed.is_empty() {
            return (0.0, 0.0);
        }
        self.elapsed.sort_unstable();
        let n = self.elapsed.len();
        let mean = self.elapsed.iter().map(Duration::as_secs_f64).sum::<f64>() * 1000.0 / n as f64;
        let p95 = self.elapsed[(95 * n).div_ceil(100) - 1].as_secs_f64() * 1000.0;
        (mean, p95)
    }

    fn print(&mut self, label: &str) {
        let n = self.elapsed.len();
        if n == 0 {
            return;
        }
        let (low, high) = wilson(self.accepted, n);
        let (mean_ms, p95_ms) = self.timing();
        println!(
            "{label:<14} strict {}/{} ({:.1}%)  accepted {}/{} ({:.1}%, 95% CI {:.1}-{:.1}%)  MinCER {:.2}% ± {:.2}  mean {:.2} ms  p95 {:.2} ms",
            self.strict,
            n,
            100.0 * self.strict as f64 / n as f64,
            self.accepted,
            n,
            100.0 * self.accepted as f64 / n as f64,
            100.0 * low,
            100.0 * high,
            100.0 * self.mean_cer(),
            100.0 * 1.96 * self.cer_standard_error(),
            mean_ms,
            p95_ms
        );
    }
}

/// Wilson score interval for a binomial proportion.
fn wilson(correct: usize, n: usize) -> (f64, f64) {
    if n == 0 {
        return (0.0, 0.0);
    }
    let z = 1.959_963_984_540_054_f64;
    let n = n as f64;
    let p = correct as f64 / n;
    let z2 = z * z;
    let denominator = 1.0 + z2 / n;
    let center = (p + z2 / (2.0 * n)) / denominator;
    let margin = z * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt() / denominator;
    ((center - margin).max(0.0), (center + margin).min(1.0))
}

pub fn eval(conv: &Converter, path: &str) -> Result<()> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {path}"))?;
    let mut items = Vec::new();
    let mut ids = BTreeMap::new();
    for (line_number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let item: Item = serde_json::from_str(line)
            .with_context(|| format!("parse {path}:{}", line_number + 1))?;
        ensure!(
            !item.id.is_empty(),
            "item on line {} has no id",
            line_number + 1
        );
        ensure!(
            !item.category.is_empty(),
            "item {} has no category",
            item.id
        );
        ensure!(!item.reading.is_empty(), "item {} has no reading", item.id);
        ensure!(
            !item.expected.is_empty(),
            "item {} has no references",
            item.id
        );
        ensure!(
            ids.insert(item.id.clone(), line_number + 1).is_none(),
            "duplicate item id {}",
            item.id
        );
        items.push(item);
    }
    ensure!(!items.is_empty(), "practical benchmark has no items");

    let verbose = std::env::var_os("SWEET_VERBOSE").is_some();
    // `SWEET_STRICT=1` scores only the authored primary text, so the strict
    // MinCER can be reproduced independently of the accepted variants.
    let strict_only = std::env::var_os("SWEET_STRICT").is_some();
    let mut dump = crate::dump_file()?;
    let mut total = Score::default();
    let mut categories: BTreeMap<String, Score> = BTreeMap::new();
    for item in &items {
        let start = Instant::now();
        let output = conv
            .convert_best(&item.reading, &[], &item.context)
            .first()
            .map_or_else(String::new, |candidate| candidate.surface());
        let elapsed = start.elapsed();
        let references = if strict_only {
            &item.expected[..1]
        } else {
            &item.expected
        };
        let strict = output == item.expected[0];
        let accepted = references.iter().any(|reference| reference == &output);
        let min_cer = references
            .iter()
            .map(|reference| crate::ajimee::cer(reference, &output))
            .fold(f64::INFINITY, f64::min);
        if verbose && !accepted {
            println!(
                "FAIL {} [{}] {:?} -> {:?}  expected {:?}",
                item.id, item.category, item.reading, output, item.expected
            );
        }
        if let Some(dump) = dump.as_mut() {
            crate::dump_line(
                dump,
                serde_json::json!({
                    "id": item.id,
                    "category": item.category,
                    "reading": item.reading,
                    "context": item.context,
                    "expected": item.expected,
                    "output": output,
                    "strict": strict,
                    "accepted": accepted,
                    "min_cer": min_cer,
                    "ms": elapsed.as_secs_f64() * 1000.0,
                }),
            )?;
        }
        total.add(strict, accepted, min_cer, elapsed);
        categories
            .entry(item.category.clone())
            .or_default()
            .add(strict, accepted, min_cer, elapsed);
    }
    total.print("all");
    for (category, score) in &mut categories {
        score.print(category);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::wilson;

    #[test]
    fn wilson_interval_contains_estimate() {
        let (low, high) = wilson(40, 50);
        assert!((low..=high).contains(&0.8));
        assert!((0.0..=1.0).contains(&low));
        assert!((0.0..=1.0).contains(&high));
        assert_eq!(wilson(0, 0), (0.0, 0.0));
    }
}
