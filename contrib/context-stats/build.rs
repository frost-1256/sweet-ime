mod pairs;
use std::io::{self, BufRead, Write};
use std::sync::{Arc, mpsc};
use std::thread;

// Fixed-memory heavy hitters. A miss in a full row cancels one vote
// from every occupant. Keep the four strongest remaining estimates per
// output row; inference needs only a single contiguous 16-byte probe.
fn count(order: usize, input: mpsc::Receiver<Arc<Vec<u16>>>) -> Vec<[(u32, u32); 4]> {
    let bits = [0, 0, 21, 23, 24][order];
    let mut buckets = vec![[(0u32, 0u32); 4]; 1 << bits];
    for chunk in input {
        for window in chunk.windows(order) {
            if window.contains(&0) {
                continue;
            }
            let key = window.iter().fold(0u64, |a, &b| (a << 16) | u64::from(b));
            let h = key.wrapping_mul(0x9e3779b97f4a7c15);
            let tag = (h >> 16) as u32;
            let bucket = &mut buckets[(h >> (64 - bits)) as usize];
            if let Some(pair) = bucket.iter_mut().find(|p| p.0 == tag) {
                pair.1 = pair.1.saturating_add(1);
            } else if let Some(pair) = bucket.iter_mut().find(|p| p.1 == 0) {
                *pair = (tag, 1);
            } else {
                for pair in bucket {
                    pair.1 -= 1;
                }
            }
        }
    }
    buckets
}

fn main() -> io::Result<()> {
    let mut senders = Vec::new();
    let mut workers = Vec::new();
    for order in 2..=4 {
        let (tx, rx) = mpsc::sync_channel(6);
        senders.push(tx);
        workers.push(thread::spawn(move || count(order, rx)));
    }
    let (tx, rx) = mpsc::sync_channel(256);
    let pairs = thread::spawn(move || pairs::count(rx));
    let mut uni = vec![0u32; 65536];
    let mut chunk = Vec::with_capacity(524288);
    for line in io::stdin().lock().lines() {
        let mut digit = false;
        let line = line?;
        for ch in line.chars() {
            let mut ch = ch as u32;
            if (0xff01..=0xff5e).contains(&ch) {
                ch -= 0xfee0;
            }
            if (48..=57).contains(&ch) {
                if digit {
                    continue;
                }
                ch = 48;
                digit = true;
            } else {
                digit = false;
            }
            if ch > 65535 || ch <= 32 {
                ch = 0;
            }
            uni[ch as usize] = uni[ch as usize].saturating_add(1);
            chunk.push(ch as u16);
        }
        tx.send(line).unwrap();
        chunk.push(0);
        if chunk.len() >= 524288 {
            let data = Arc::new(std::mem::take(&mut chunk));
            for tx in &senders {
                tx.send(data.clone()).unwrap();
            }
        }
    }
    drop(tx);
    let data = Arc::new(chunk);
    for tx in senders {
        tx.send(data.clone()).unwrap();
    }
    let mut out = io::BufWriter::new(std::fs::File::create(std::env::args_os().nth(1).unwrap())?);
    out.write_all(b"SWCTX001")?;
    for n in uni {
        out.write_all(&n.to_le_bytes())?;
    }
    for (i, worker) in workers.into_iter().enumerate() {
        let bits = [19, 21, 22][i];
        let mut table = vec![[0u32; 4]; 1 << bits];
        let source = worker.join().unwrap();
        let shift = source.len().ilog2() - bits;
        for (idx, bucket) in source.into_iter().enumerate() {
            for (tag, freq) in bucket {
                if freq < [3, 6, 10][i] {
                    continue;
                }
                let row = &mut table[idx >> shift];
                let code = ((f64::from(freq).log2() * 8.0).round() as u32).min(255);
                let entry = (code << 24) | (tag & 0xffffff);
                let min = row.iter_mut().min().unwrap();
                *min = (*min).max(entry);
            }
        }
        eprintln!(
            "{}-grams: {}",
            i + 2,
            table.iter().flatten().filter(|&&x| x != 0).count()
        );
        for row in table {
            for v in row {
                out.write_all(&v.to_le_bytes())?;
            }
        }
    }
    out.write_all(&pairs.join().unwrap())?;
    out.flush()
}
