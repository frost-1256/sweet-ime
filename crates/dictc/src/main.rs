//! Compiles the Mozc OSS dictionary sources, and optionally the SudachiDict
//! lexicon sources, into a sweet-ime dictionary, or a word list into an
//! external dictionary.
//!
//! Usage: sweet-dictc <dictionary_oss dir> <output.dict> [<sudachidict dir>]
//!        sweet-dictc --external <words.tsv> <output.dict>

use anyhow::{Context, Result, bail};
use std::fs;
use std::io::BufWriter;
use std::path::Path;
use sweet_engine::dict::{NET_SLANG, SourceEntry, TECH_TERMS, VRCHAT_TERMS, build};
use sweet_engine::romaji;

mod sudachi;

/// Compiles a word list in the user dictionary's format (also the exports of
/// Mozc, Google Japanese Input and Microsoft IME) into an external
/// dictionary.
fn external(input: &Path, output: &Path) -> Result<()> {
    let bytes = fs::read(input).with_context(|| input.display().to_string())?;
    let text = sweet_engine::text_file::decode_text(&bytes)
        .with_context(|| input.display().to_string())?;
    let (lexicon, count) =
        sweet_engine::external_dict::compile(&text).context("no words to add")?;
    fs::write(output, lexicon).with_context(|| output.display().to_string())?;
    eprintln!("{count} words -> {}", output.display());
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--external") {
        if args.len() != 4 {
            bail!("usage: sweet-dictc --external <words.tsv> <output.dict>");
        }
        return external(Path::new(&args[2]), Path::new(&args[3]));
    }
    if !(3..=4).contains(&args.len()) {
        bail!(
            "usage: sweet-dictc <dictionary_oss dir> <output.dict> [<sudachidict dir>]\n       \
             sweet-dictc --external <words.tsv> <output.dict>"
        );
    }
    let src = Path::new(&args[1]);
    let t0 = std::time::Instant::now();

    let id_def = fs::read_to_string(src.join("id.def")).context("id.def")?;
    let mut features = Vec::new();
    for (i, line) in id_def.lines().enumerate() {
        let (id, feat) = line.split_once(' ').context("bad id.def line")?;
        if id.parse::<usize>()? != i {
            bail!("id.def is not dense at line {i}");
        }
        features.push(feat.to_string());
    }
    let dim = features.len();

    let conn = fs::read_to_string(src.join("connection_single_column.txt"))?;
    let mut it = conn.lines();
    let n: usize = it.next().context("empty matrix")?.trim().parse()?;
    if n != dim {
        bail!("matrix dim {n} != id.def count {dim}");
    }
    let mut matrix: Vec<i16> = it
        .map(|l| {
            l.trim()
                .parse::<i32>()
                .map(|v| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16)
        })
        .collect::<Result<_, _>>()?;
    drop(conn);
    let expected_matrix = dim.checked_mul(dim).context("matrix dimension overflow")?;
    if dim == 0 || dim > usize::from(u16::MAX) {
        bail!("POS id count {dim} out of range");
    }
    if matrix.len() != expected_matrix {
        bail!(
            "matrix has {} values, expected {expected_matrix}",
            matrix.len()
        );
    }

    let mut entries = Vec::new();
    for i in 0..10 {
        let path = src.join(format!("dictionary{i:02}.txt"));
        let text = fs::read_to_string(&path).with_context(|| path.display().to_string())?;
        for (line_no, line) in text.lines().enumerate() {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() < 5 {
                continue;
            }
            let lid: u16 = f[1].parse()?;
            let rid: u16 = f[2].parse()?;
            if usize::from(lid) >= dim || usize::from(rid) >= dim {
                bail!(
                    "{}:{}: POS id ({lid}, {rid}) out of range ({dim})",
                    path.display(),
                    line_no + 1
                );
            }
            entries.push(SourceEntry {
                reading: f[0].to_string(),
                lid,
                rid,
                cost: f[3].parse::<i32>()?.clamp(0, i16::MAX as i32) as i16,
                surface: f[4].to_string(),
            });
        }
    }
    // Mozc's aux dictionary: words that take the POS and cost of a base
    // entry, plus an offset (身に覚え from 見に覚え, -1), so that they win.
    if let Ok(aux) = fs::read_to_string(src.join("aux_dictionary.tsv")) {
        let mut added = Vec::new();
        for (i, line) in aux.lines().enumerate() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let f: Vec<&str> = line.split('\t').collect();
            let [key, value, base_key, base_value, offset] = f[..] else {
                bail!("aux_dictionary.tsv:{}: expected 5 fields", i + 1);
            };
            let offset: i32 = offset
                .parse()
                .with_context(|| format!("aux_dictionary.tsv:{}: invalid cost offset", i + 1))?;
            for e in entries
                .iter()
                .filter(|e| e.reading == base_key && e.surface == base_value)
            {
                added.push(SourceEntry {
                    reading: key.into(),
                    surface: value.into(),
                    cost: (e.cost as i32 + offset).clamp(0, i16::MAX as i32) as i16,
                    ..e.clone()
                });
            }
        }
        entries.extend(added);
    }
    normalize_connection_matrix(&mut matrix, &features);
    normalize_mozc_entries(&mut entries, &features);
    add_missing_forms(&mut entries, &features);
    add_compounds(&mut entries, &matrix, dim, include_str!("compounds.tsv"))?;
    if let Some(noun) = features.iter().position(|f| f == "名詞,一般,*,*,*,*,*") {
        let noun = u16::try_from(noun).context("noun POS id overflow")?;
        for (file, terms) in [
            ("vrchat.tsv", VRCHAT_TERMS),
            ("tech_terms.tsv", TECH_TERMS),
            ("net_slang.tsv", NET_SLANG),
        ] {
            for (i, line) in terms.lines().enumerate() {
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let mut fields = line.split('\t');
                let (Some(reading), Some(surface), Some(cost)) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    bail!("{file}:{}: expected reading, surface and cost", i + 1);
                };
                let kana = fields.next();
                if fields.next().is_some() {
                    bail!(
                        "{file}:{}: expected at most one kana candidate per row",
                        i + 1
                    );
                }
                let entry = SourceEntry {
                    reading: reading.into(),
                    lid: noun,
                    rid: noun,
                    cost: cost
                        .parse()
                        .with_context(|| format!("{file}:{}: invalid cost", i + 1))?,
                    surface: surface.into(),
                };
                if let Some(kana) = kana.filter(|s| !s.is_empty()) {
                    let katakana = romaji::to_katakana(reading);
                    if katakana != reading && katakana != kana {
                        entries.push(SourceEntry {
                            reading: katakana,
                            ..entry.clone()
                        });
                    }
                    if kana != reading {
                        entries.push(SourceEntry {
                            reading: kana.into(),
                            ..entry.clone()
                        });
                    }
                }
                entries.push(entry);
            }
        }
    }
    add_domain_terms(&mut entries, &features, include_str!("domain_terms.tsv"))?;
    if let Some(dir) = args.get(3) {
        let added = sudachi::words(Path::new(dir), &features, &entries)?;
        eprintln!("{} words from SudachiDict", added.len());
        entries.extend(added);
    }
    adjust_costs(&mut entries)?;
    let count = entries.len();
    let out = fs::File::create(&args[2])?;
    let mut w = BufWriter::new(out);
    build(&mut w, entries, &features, &matrix)?;
    drop(w);
    let size = fs::metadata(&args[2])?.len();
    eprintln!(
        "{count} entries, {dim} POS ids -> {} ({:.1} MiB) in {:.2?}",
        args[2],
        size as f64 / 1048576.0,
        t0.elapsed()
    );
    Ok(())
}

/// Discourages bare generic prefixes (`今`, `耐`, `準`, `反`, ...) and
/// lexicalized temporal adverbial nouns (`今`, `今日`, ...) from gluing
/// directly onto bare noun suffixes (`液`, `死`, `視`, `医`, ...) without a stem,
/// and repairs Mozc's corrupted `名詞,副詞可能,*` -> `駅` transition penalty.
fn normalize_connection_matrix(matrix: &mut [i16], features: &[String]) {
    let dim = features.len();
    if let Some(prefix_id) = features
        .iter()
        .position(|f| f == "接頭詞,名詞接続,*,*,*,*,*")
    {
        for (suf_id, feat) in features.iter().enumerate() {
            if feat.starts_with("名詞,接尾,一般,")
                || feat.starts_with("名詞,接尾,サ変接続,")
                || feat.starts_with("名詞,接尾,地域,")
            {
                let idx = prefix_id * dim + suf_id;
                if let Some(cell) = matrix.get_mut(idx) {
                    *cell =
                        (i32::from(*cell) + 5000).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                }
            }
        }
    }
    let suf_ids: Vec<usize> = features
        .iter()
        .enumerate()
        .filter_map(|(id, feat)| {
            (feat.starts_with("名詞,接尾,一般,")
                || feat.starts_with("名詞,接尾,サ変接続,")
                || feat.starts_with("名詞,接尾,地域,"))
            .then_some(id)
        })
        .collect();
    for (adv_id, feat) in features.iter().enumerate() {
        if feat.starts_with("名詞,副詞可能,") && !feat.ends_with(",*") {
            for &suf_id in &suf_ids {
                let idx = adv_id * dim + suf_id;
                if let Some(cell) = matrix.get_mut(idx) {
                    *cell =
                        (i32::from(*cell) + 4000).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                }
            }
        }
    }
    if let (Some(noun_id), Some(eki_id)) = (
        features.iter().position(|f| f == "名詞,一般,*,*,*,*,*"),
        features.iter().position(|f| f == "名詞,一般,*,*,*,*,駅"),
    ) {
        let bos_diff = i32::from(matrix[eki_id]) - i32::from(matrix[noun_id]);
        let eki_offset = if bos_diff > 0 { bos_diff } else { 3717 };
        for (adv_id, feat) in features.iter().enumerate() {
            if feat.starts_with("名詞,副詞可能,") && !feat.ends_with(",いま") {
                let cap = (i32::from(matrix[adv_id * dim + noun_id]) + eki_offset)
                    .clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                let cell = &mut matrix[adv_id * dim + eki_id];
                if *cell > cap {
                    *cell = cap;
                }
            }
        }
    }
}

/// Applies systemic cost cleanups to Mozc entries before compound building.
fn normalize_mozc_entries(entries: &mut [SourceEntry], features: &[String]) {
    for e in entries {
        let feat = features[usize::from(e.lid)].as_str();
        // Mozc lists rendaku だか as an independent adjective, causing splits
        // such as えらんだかさ -> 選ん高さ.
        if e.reading == "だか" && e.surface == "高" && feat.starts_with("形容詞,自立,") {
            e.cost = (e.cost as i32 + 4000).clamp(0, i16::MAX as i32) as i16;
        }
        // Raise morbid or misleading ultra-cheap noun suffixes so unattested
        // compounds do not turn into 大量+死+署名 or 君主+医. Full words such as
        // 医師, 外科医, 死刑, etc. remain unaffected.
        if feat.starts_with("名詞,接尾,") {
            let penalty = match (e.reading.as_str(), e.surface.as_str()) {
                ("し", "死") => 2600,
                ("し", "視") => 1800,
                ("けい", "刑") => 2200,
                ("い", "医") => 700,
                _ => 0,
            };
            if penalty > 0 {
                e.cost = (e.cost as i32 + penalty).clamp(0, i16::MAX as i32) as i16;
            }
        }
        // Archaic JIS-2 cost=0 verb suffixes (剳す, 扠す, 扨す, 箚す).
        if feat.starts_with("動詞,接尾,") && e.surface.starts_with(['剳', '扠', '扨', '箚'])
        {
            e.cost = (e.cost as i32 + 6000).clamp(0, i16::MAX as i32) as i16;
        }
        // Cap bloated costs of productive prefixes on the generic prefix POS so
        // novel prefixed technical compounds (耐量子, 準同型, 脱炭素, ...) win.
        // Conversely, prefix 今 is normally read こん; いま before a noun is
        // the temporal adverbial noun 今 (今|駅に|着いた). Likewise, prefix 共
        // read きょう rarely precedes standalone 学校 (今日|学校に|行く).
        if feat == "接頭詞,名詞接続,*,*,*,*,*" {
            let prefix_penalty = match (e.reading.as_str(), e.surface.as_str()) {
                ("いま", "今") => 2600,
                ("きょう", "共") => 2500,
                _ => 0,
            };
            if prefix_penalty > 0 {
                e.cost = (e.cost as i32 + prefix_penalty).clamp(0, i16::MAX as i32) as i16;
            }
            let cap = match (e.reading.as_str(), e.surface.as_str()) {
                ("たい", "耐") => Some(900),
                ("じゅん", "準") => Some(1000),
                ("はん", "反") | ("た", "多") => Some(1100),
                ("だつ", "脱") | ("い", "異") => Some(1200),
                ("び", "微") => Some(1300),
                ("たん", "単") => Some(1400),
                _ => None,
            };
            if let Some(target) = cap {
                e.cost = e.cost.min(target);
            }
        }
        // Prefer un-dotted pure katakana common/sahen nouns when the user did
        // not type a middle dot; keep proper nouns (e.g. ハリー・ポッター) intact.
        if !e.reading.contains('・')
            && e.surface.contains('・')
            && e.surface
                .chars()
                .all(|c| matches!(c, 'ァ'..='ヺ' | '・' | 'ー'))
            && matches!(feat, "名詞,一般,*,*,*,*,*" | "名詞,サ変接続,*,*,*,*,*")
        {
            e.cost = (e.cost as i32 + 900).clamp(0, i16::MAX as i32) as i16;
        }
    }
}

/// Synthesizes common inflected/POS forms omitted by Mozc OSS.
fn add_missing_forms(entries: &mut Vec<SourceEntry>, features: &[String]) {
    let mut added = Vec::new();
    // Mozc has 沿う (五段) and 添える (一段) but omits the potential verb 沿える
    // (ご要望に沿える, 期待に沿えない). Clone 添える's ichidan paradigms slightly
    // more expensive so 添える remains default in neutral contexts.
    let has_soeru = entries
        .iter()
        .any(|e| e.reading == "そえる" && e.surface == "沿える");
    if !has_soeru {
        for e in entries.iter() {
            if e.reading.starts_with("そえ")
                && let Some(tail) = e.surface.strip_prefix('添')
                && features[usize::from(e.lid)].starts_with("動詞,自立,*,*,一段,")
            {
                added.push(SourceEntry {
                    reading: e.reading.clone(),
                    lid: e.lid,
                    rid: e.rid,
                    cost: (e.cost as i32 + 150).clamp(0, i16::MAX as i32) as i16,
                    surface: format!("沿{tail}"),
                });
            }
        }
    }
    // Mozc lists 寝落ち and 書き取り only as verb stems, not sahen nouns,
    // causing compounds/objects such as 寝落ち通話 and 書き取りを to lose.
    if let Some(sahen) = features
        .iter()
        .position(|f| f == "名詞,サ変接続,*,*,*,*,*")
        .and_then(|id| u16::try_from(id).ok())
    {
        for (reading, surface, cost) in [("ねおち", "寝落ち", 5200), ("かきとり", "書き取り", 5100)]
        {
            if !entries
                .iter()
                .any(|e| e.reading == reading && e.surface == surface && e.lid == sahen)
            {
                added.push(SourceEntry {
                    reading: reading.into(),
                    lid: sahen,
                    rid: sahen,
                    cost,
                    surface: surface.into(),
                });
            }
        }
    }
    // Colloquial まっふたつ for 真っ二つ (otherwise parsed as まっ+2+つ).
    if !entries
        .iter()
        .any(|e| e.reading == "まっふたつ" && e.surface == "真っ二つ")
    {
        if let Some(base) = entries
            .iter()
            .find(|e| e.reading == "まっぷたつ" && e.surface == "真っ二つ")
            .cloned()
        {
            added.push(SourceEntry {
                reading: "まっふたつ".into(),
                ..base
            });
        } else if let Some(noun) = features
            .iter()
            .position(|f| f == "名詞,一般,*,*,*,*,*")
            .and_then(|id| u16::try_from(id).ok())
        {
            added.push(SourceEntry {
                reading: "まっふたつ".into(),
                lid: noun,
                rid: noun,
                cost: 5200,
                surface: "真っ二つ".into(),
            });
        }
    }
    entries.extend(added);
}

/// Inserts curated multi-domain vocabulary (`reading\tsurface\tpos_tag\tcost`).
/// When an entry with the exact `(reading, surface, lid)` already exists, its
/// cost is lowered to `min(existing, cost)` so curated domain terms win over
/// inflated or surname-only costs without duplicating entries.
fn add_domain_terms(entries: &mut Vec<SourceEntry>, features: &[String], tsv: &str) -> Result<()> {
    let find_pos = |feat: &str| -> Result<u16> {
        let id = features
            .iter()
            .position(|f| f == feat)
            .with_context(|| format!("missing POS id for {feat}"))?;
        u16::try_from(id).with_context(|| format!("POS id overflow for {feat}"))
    };
    let pos_general = find_pos("名詞,一般,*,*,*,*,*")?;
    let pos_sahen = find_pos("名詞,サ変接続,*,*,*,*,*")?;
    let pos_keiyodoshi = find_pos("名詞,形容動詞語幹,*,*,*,*,*")?;
    let pos_proper = find_pos("名詞,固有名詞,一般,*,*,*,*")?;
    let pos_adverb = find_pos("副詞,一般,*,*,*,*,*")?;

    let mut index: std::collections::HashMap<(String, String, u16), usize> =
        std::collections::HashMap::new();
    let mut wanted: Vec<(&str, &str, u16, i16)> = Vec::new();
    for (i, line) in tsv.lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        let [reading, surface, pos_tag, cost_str] = parts[..] else {
            bail!(
                "domain_terms.tsv:{}: expected reading, surface, pos_tag, cost",
                i + 1
            );
        };
        let lid = match pos_tag {
            "一般" => pos_general,
            "サ変" => pos_sahen,
            "形動" => pos_keiyodoshi,
            "固有名" => pos_proper,
            "副詞" => pos_adverb,
            other => bail!("domain_terms.tsv:{}: unknown pos_tag {other}", i + 1),
        };
        let cost: i16 = cost_str
            .parse()
            .with_context(|| format!("domain_terms.tsv:{}: invalid cost", i + 1))?;
        index.insert((reading.to_owned(), surface.to_owned(), lid), usize::MAX);
        wanted.push((reading, surface, lid, cost));
    }
    for (idx, e) in entries.iter().enumerate() {
        if let Some(slot) = index.get_mut(&(e.reading.clone(), e.surface.clone(), e.lid)) {
            *slot = idx;
        }
    }
    for (reading, surface, lid, cost) in wanted {
        let key = (reading.to_owned(), surface.to_owned(), lid);
        match index.get(&key).copied() {
            Some(idx) if idx != usize::MAX => {
                entries[idx].cost = entries[idx].cost.min(cost);
            }
            _ => {
                let new_idx = entries.len();
                entries.push(SourceEntry {
                    reading: reading.to_owned(),
                    lid,
                    rid: lid,
                    cost,
                    surface: surface.to_owned(),
                });
                index.insert(key, new_idx);
            }
        }
    }
    Ok(())
}

/// Builds compounds using the outer connection IDs of the best component path.
fn add_compounds(
    entries: &mut Vec<SourceEntry>,
    matrix: &[i16],
    dim: usize,
    rules: &str,
) -> Result<()> {
    // Equal-cost paths use the first matching entry in dictionary order.
    entries.sort_by(|a, b| a.reading.cmp(&b.reading));
    let mut compounds: Vec<SourceEntry> = Vec::new();
    for (i, line) in rules.lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let source = || format!("compounds.tsv:{}", i + 1);
        let fields: Vec<_> = line.split('\t').collect();
        let Some((cost, pairs)) = fields
            .split_last()
            .filter(|(_, pairs)| pairs.len() >= 4 && pairs.len().is_multiple_of(2))
        else {
            bail!(
                "{}: expected reading and surface pairs followed by a cost",
                source()
            );
        };
        let mut paths: Vec<(&SourceEntry, u16, i32)> = Vec::new();
        for pair in pairs.as_chunks::<2>().0 {
            let (reading, surface) = (pair[0], pair[1]);
            let start = entries.partition_point(|e| e.reading.as_str() < reading);
            let next: Vec<_> = entries[start..]
                .iter()
                .take_while(|e| e.reading == reading)
                .chain(compounds.iter().filter(|e| e.reading == reading))
                .filter(|e| e.surface == surface)
                .map(|entry| {
                    let (lid, cost) = paths
                        .iter()
                        .map(|&(previous, lid, cost)| {
                            let at = usize::from(previous.rid) * dim + usize::from(entry.lid);
                            (lid, cost + i32::from(matrix[at]))
                        })
                        .min_by_key(|&(_, cost)| cost)
                        .unwrap_or((entry.lid, 0));
                    (entry, lid, cost + i32::from(entry.cost))
                })
                .collect();
            if next.is_empty() {
                bail!("{}: missing component {reading} {surface}", source());
            }
            paths = next;
        }
        let (last, lid, _) = paths.into_iter().min_by_key(|&(_, _, cost)| cost).unwrap();
        compounds.push(SourceEntry {
            reading: pairs
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| pair[0])
                .collect(),
            surface: pairs
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| pair[1])
                .collect(),
            lid,
            rid: last.rid,
            cost: cost.parse().with_context(source)?,
        });
    }
    entries.extend(compounds);
    Ok(())
}

/// Applies `cost_adjustments.tsv` to the entries.
fn adjust_costs(entries: &mut [SourceEntry]) -> Result<()> {
    for (i, line) in include_str!("cost_adjustments.tsv").lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let [reading, surface, offset] = line.split('\t').collect::<Vec<_>>()[..] else {
            bail!(
                "cost_adjustments.tsv:{}: expected reading, surface and offset",
                i + 1
            );
        };
        let offset: i32 = offset
            .parse()
            .with_context(|| format!("cost_adjustments.tsv:{}: invalid offset", i + 1))?;
        let mut found = false;
        for e in entries
            .iter_mut()
            .filter(|e| e.reading == reading && e.surface == surface)
        {
            e.cost = (e.cost as i32 + offset).clamp(0, i16::MAX as i32) as i16;
            found = true;
        }
        if !found {
            bail!(
                "cost_adjustments.tsv:{}: no entry for {reading} {surface}",
                i + 1
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_compounds_keep_the_first_equally_cheap_component() {
        let mut entries = [
            ("い", "乙", 0, 1),
            ("あ", "甲", 2, 1),
            ("う", "丙", 1, 2),
            ("あ", "甲", 1, 2),
        ]
        .map(|(reading, surface, lid, rid)| SourceEntry {
            reading: reading.into(),
            surface: surface.into(),
            lid,
            rid,
            cost: 0,
        })
        .to_vec();
        let rules = "あ\t甲\tい\t乙\t8\nあい\t甲乙\tう\t丙\t10";
        add_compounds(&mut entries, &[0; 9], 3, rules).unwrap();
        let nested = entries.last().unwrap();
        assert_eq!(
            (nested.reading.as_str(), nested.surface.as_str()),
            ("あいう", "甲乙丙")
        );
        assert_eq!((nested.lid, nested.rid, nested.cost), (2, 2, 10));
    }

    #[test]
    fn normalizes_rendaku_daka_and_dotted_common_katakana() {
        let features = [
            "形容詞,自立,*,*,形容詞・アウオ段,ガル接続,*".to_string(),
            "形容詞,接尾,*,*,形容詞・アウオ段,ガル接続,高い".to_string(),
            "名詞,サ変接続,*,*,*,*,*".to_string(),
            "名詞,固有名詞,人名,一般,*,*,*".to_string(),
        ];
        let mut entries = vec![
            SourceEntry {
                reading: "だか".into(),
                lid: 0,
                rid: 0,
                cost: 1594,
                surface: "高".into(),
            },
            SourceEntry {
                reading: "だか".into(),
                lid: 1,
                rid: 1,
                cost: 21,
                surface: "高".into(),
            },
            SourceEntry {
                reading: "おんらいんしょっぴんぐ".into(),
                lid: 2,
                rid: 2,
                cost: 7882,
                surface: "オンライン・ショッピング".into(),
            },
            SourceEntry {
                reading: "おんらいん・しょっぴんぐ".into(),
                lid: 2,
                rid: 2,
                cost: 7882,
                surface: "オンライン・ショッピング".into(),
            },
            SourceEntry {
                reading: "はりーぽったー".into(),
                lid: 3,
                rid: 3,
                cost: 5000,
                surface: "ハリー・ポッター".into(),
            },
        ];
        normalize_mozc_entries(&mut entries, &features);
        assert_eq!(entries[0].cost, 5594);
        assert_eq!(entries[1].cost, 21);
        assert_eq!(entries[2].cost, 8782);
        assert_eq!(entries[3].cost, 7882);
        assert_eq!(entries[4].cost, 5000);
    }

    #[test]
    fn synthesizes_soeru_and_missing_sahen_nouns() {
        let features = [
            "動詞,自立,*,*,一段,基本形,添える".to_string(),
            "動詞,自立,*,*,一段,未然形,添える".to_string(),
            "名詞,サ変接続,*,*,*,*,*".to_string(),
            "名詞,一般,*,*,*,*,*".to_string(),
        ];
        let mut entries = vec![
            SourceEntry {
                reading: "そえる".into(),
                lid: 0,
                rid: 0,
                cost: 4000,
                surface: "添える".into(),
            },
            SourceEntry {
                reading: "そえ".into(),
                lid: 1,
                rid: 1,
                cost: 4100,
                surface: "添え".into(),
            },
        ];
        add_missing_forms(&mut entries, &features);
        assert!(
            entries
                .iter()
                .any(|e| e.reading == "そえる" && e.surface == "沿える" && e.cost == 4150)
        );
        assert!(
            entries
                .iter()
                .any(|e| e.reading == "そえ" && e.surface == "沿え" && e.cost == 4250)
        );
        assert!(
            entries
                .iter()
                .any(|e| e.reading == "ねおち" && e.surface == "寝落ち" && e.lid == 2)
        );
        assert!(
            entries
                .iter()
                .any(|e| e.reading == "かきとり" && e.surface == "書き取り" && e.lid == 2)
        );
        // Running a second time does not duplicate synthesized entries.
        let count = entries.len();
        add_missing_forms(&mut entries, &features);
        assert_eq!(entries.len(), count);
        assert!(
            entries
                .iter()
                .any(|e| e.reading == "まっふたつ" && e.surface == "真っ二つ")
        );
    }

    #[test]
    fn normalizes_matrix_affixes_and_adds_domain_terms() {
        let features = [
            "接頭詞,名詞接続,*,*,*,*,*".to_string(),
            "名詞,接尾,一般,*,*,*,*".to_string(),
            "名詞,接尾,サ変接続,*,*,*,*".to_string(),
            "動詞,接尾,*,*,五段・サ行,基本形,剳す".to_string(),
            "名詞,一般,*,*,*,*,*".to_string(),
            "名詞,サ変接続,*,*,*,*,*".to_string(),
            "名詞,形容動詞語幹,*,*,*,*,*".to_string(),
            "名詞,固有名詞,一般,*,*,*,*".to_string(),
            "副詞,一般,*,*,*,*,*".to_string(),
            "名詞,接尾,サ変接続,*,*,*,死".to_string(),
            "名詞,副詞可能,*,*,*,*,今".to_string(),
            "名詞,一般,*,*,*,*,駅".to_string(),
            "名詞,接尾,地域,*,*,*,駅".to_string(),
        ];
        let dim = features.len();
        let mut matrix = vec![100i16; dim * dim];
        matrix[4] = 1066;
        matrix[11] = 4783;
        matrix[10 * dim + 4] = 3260;
        matrix[10 * dim + 11] = 12528;
        normalize_connection_matrix(&mut matrix, &features);
        assert_eq!(matrix[1], 5100);
        assert_eq!(matrix[2], 5100);
        assert_eq!(matrix[9], 5100);
        assert_eq!(matrix[12], 5100);
        assert_eq!(matrix[4], 1066);
        assert_eq!(matrix[10 * dim + 1], 4100);
        assert_eq!(matrix[10 * dim + 2], 4100);
        assert_eq!(matrix[10 * dim + 9], 4100);
        assert_eq!(matrix[10 * dim + 12], 4100);
        assert_eq!(matrix[10 * dim + 11], 3260 + (4783 - 1066));

        let mut entries = vec![
            SourceEntry {
                reading: "し".into(),
                lid: 2,
                rid: 2,
                cost: 0,
                surface: "死".into(),
            },
            SourceEntry {
                reading: "し".into(),
                lid: 2,
                rid: 2,
                cost: 9,
                surface: "視".into(),
            },
            SourceEntry {
                reading: "い".into(),
                lid: 1,
                rid: 1,
                cost: 3064,
                surface: "医".into(),
            },
            SourceEntry {
                reading: "さす".into(),
                lid: 3,
                rid: 3,
                cost: 0,
                surface: "剳す".into(),
            },
            SourceEntry {
                reading: "たい".into(),
                lid: 0,
                rid: 0,
                cost: 2228,
                surface: "耐".into(),
            },
            SourceEntry {
                reading: "ぶんせつ".into(),
                lid: 4,
                rid: 4,
                cost: 7000,
                surface: "文節".into(),
            },
            SourceEntry {
                reading: "いま".into(),
                lid: 0,
                rid: 0,
                cost: 3387,
                surface: "今".into(),
            },
            SourceEntry {
                reading: "きょう".into(),
                lid: 0,
                rid: 0,
                cost: 2505,
                surface: "共".into(),
            },
        ];
        normalize_mozc_entries(&mut entries, &features);
        assert_eq!(entries[0].cost, 2600);
        assert_eq!(entries[1].cost, 1809);
        assert_eq!(entries[2].cost, 3764);
        assert_eq!(entries[3].cost, 6000);
        assert_eq!(entries[4].cost, 900);
        assert_eq!(entries[6].cost, 5987);
        assert_eq!(entries[7].cost, 5005);

        add_domain_terms(
            &mut entries,
            &features,
            "# comment\nぶんせつ\t文節\t一般\t4500\nこうしあんごう\t格子暗号\t一般\t3600\n",
        )
        .unwrap();
        assert_eq!(entries[5].cost, 4500);
        assert!(
            entries
                .iter()
                .any(|e| e.reading == "こうしあんごう" && e.surface == "格子暗号" && e.lid == 4)
        );
    }
}
