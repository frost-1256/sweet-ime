//! Symmetric kanji co-occurrence in a short window.
use std::io::Write;
const N: usize = 0xa000 - 0x4e00;
fn index(a: usize, b: usize) -> usize {
    let high = a.max(b);
    high * (high + 1) / 2 + a.min(b)
}
pub fn count(lines: std::sync::mpsc::Receiver<String>) -> Vec<u8> {
    let mut counts = vec![0u32; N * (N + 1) / 2];
    let mut freq = vec![0u64; N];
    let mut chars = Vec::new();
    for line in lines {
        chars.clear();
        for (pos, ch) in line.chars().enumerate() {
            if matches!(ch, '。' | '！' | '？' | '\t' | '、') {
                chars.clear();
            }
            if !('一'..='鿿').contains(&ch) {
                continue;
            }
            let code = ch as usize - 0x4e00;
            for &(i, prev) in chars.iter().rev().take(10) {
                if pos - i > 16 {
                    break;
                }
                if pos - i < 2 {
                    continue;
                }
                let count = &mut counts[index(code, prev)];
                *count = count.saturating_add(1);
                freq[prev] += 1;
                freq[code] += 1;
            }
            chars.push((pos, code));
        }
    }
    let mut rank: Vec<usize> = (0..N).collect();
    rank.sort_by_key(|&i| std::cmp::Reverse(freq[i]));
    rank.truncate(4096);
    let mut out = Vec::new();
    out.write_all(b"SWPAIR01").unwrap();
    let mut ids = vec![0u16; N];
    for (i, &code) in rank.iter().enumerate() {
        ids[code] = (i + 1) as u16;
    }
    for id in ids {
        out.write_all(&id.to_le_bytes()).unwrap();
    }
    let total = freq.iter().sum::<u64>() as f64;
    for (i, &a) in rank.iter().enumerate() {
        for &b in &rank[..=i] {
            let observed = counts[index(a, b)] as f64;
            let expected =
                freq[a] as f64 * freq[b] as f64 / total.max(1.0) * if a == b { 0.5 } else { 1.0 };
            let lift = ((observed + 8.0) / (expected + 8.0)).ln();
            out.write_all(&[(lift * 20.0).round() as i8 as u8]).unwrap();
        }
    }
    out
}
