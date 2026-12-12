# Practical Japanese benchmark

`sweet-cli <dict> eval-practical eval/practical.jsonl` measures first-candidate
conversion on ordinary Japanese sentences. It complements the
[AJIMEE-Bench](https://github.com/azooKey/AJIMEE-Bench) evaluation, whose
readings are deliberately difficult and do not represent everyday typing.

The benchmark is frozen. Do not use it to tune dictionaries, weights, prompts,
or search parameters; use `eval/everyday.tsv`, `eval/newwords.tsv`, AJIMEE, or
a separate development corpus for that. Report this set only when comparing
finished builds.

## Files

- `practical.jsonl` - 400 items, one JSON object per line.
- `practical.jsonl` SHA-256:
  `8106b3bc5a0a0ede68b1ba661e2e3b55251948c5f3da3f525df5737697cac57e`

Each line has:

| Field | Meaning |
| --- | --- |
| `id` | `category-NNN`, unique |
| `category` | One of the eight categories below |
| `reading` | Hiragana/digit input, including punctuation |
| `expected` | Accepted outputs. The first entry is the authored primary text; later entries are standard alternate spellings only |
| `context` | Always empty in version 1 |

## Composition

| Category | Items | Typical content |
| --- | ---: | --- |
| `chat` | 50 | Casual messages, plans, reactions |
| `email` | 50 | Business email, requests, acknowledgements |
| `schedule` | 50 | Dates, times, reservations, travel |
| `life` | 50 | Shopping, food, health, home |
| `work` | 50 | Meetings, reports, proposals, internal mail |
| `tech` | 50 | Phones, PCs, apps, accounts, networks |
| `news` | 50 | Short expository/news-style sentences |
| `study` | 50 | School, lessons, homework, exams |

The mix is fixed at 50 items per category so a change in one register cannot
silently dominate the total. Sentences are 10-26 characters and use common
vocabulary, standard orthography, ordinary keigo, katakana loanwords, and
Arabic dates and counts.

## How the data was made

1. The primary sentences and their categories were written for this repository
   before any conversion result was inspected. Items were not selected by
   difficulty or by whether the engine passes.
2. Readings were generated with fugashi 1.5.2 and unidic-lite 1.0.8, then every
   token was reviewed independently of Sweet IME. Compound splits that produce
   wrong readings were corrected (for example `水曜日` -> `すいようび`,
   `5日` -> `5にち`, `米` -> `こめ`, `今日中` -> `きょうじゅう`).
3. After the first run, 31 accepted variants were added for standard alternate
   spellings such as `おいしい`/`美味しい`, `一年`/`1年`, `ごみ`/`ゴミ`, and
   `締め切り`/`締切`. Different words, wrong kanji, and grammatical errors were
   not accepted. The primary texts and all readings stayed unchanged, so the
   strict score is identical with and without the variants.
4. No item was removed or replaced because the engine failed it.

The readings and primary texts are the source of truth in `practical.jsonl`.
The authoring tool is not part of the build; the checked-in file lets every
platform evaluate the same data without Python or a morphological analyzer.

## Metrics

- **Strict Acc@1** - the first candidate equals `expected[0]`.
- **Accepted Acc@1** - the first candidate equals any accepted entry. The 95%
  interval is a Wilson score interval.
- **MinCER** - minimum character error rate over the accepted entries, using
  Unicode scalar values. Lower is better.
- **Latency** - wall-clock time per sentence, reported as mean and p95.

Report strict and accepted scores together. Strict shows whether the authored
text is reproduced exactly; accepted allows common orthographic variation.

## Baseline

Windows release build on a Ryzen 5 5600X, `data/system.dict`, version 2.1.0
engine at `main` commit `626ee44`. One pass after loading the dictionary;
timings vary with CPU load and are indicative only.

| Engine | Strict Acc@1 | Accepted Acc@1 | Strict MinCER | Accepted MinCER | Mean | p95 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Dictionary only | 85.5% (342/400) | 92.5% (370/400) | 1.59% | 0.76% | 0.11 ms | 0.21 ms |
| + zenz v3.1 xsmall | 89.2% (357/400) | 96.0% (384/400) | 1.17% | 0.36% | 3.63 ms | 5.10 ms |

Accepted 95% intervals are 89.5-94.7% for dictionary only and 93.6-97.5% with
xsmall. The remaining accepted failures are genuine ranking errors, including
`欠航` -> `結構`, `幹事` -> `感じ`, `精算` -> `生産`, and `紙詰まり` ->
`上詰まり`.

## Running

Build or copy a dictionary first (`scripts/build-dictionary.ps1`). From the
repository root:

```sh
cargo run --locked --release -p sweet-cli -- data/system.dict \
  eval-practical eval/practical.jsonl

SWEET_ZENZ=data/zenz-v3.1-xsmall.swz cargo run --locked --release -p sweet-cli -- \
  data/system.dict eval-practical eval/practical.jsonl
```

Useful switches:

- `SWEET_STRICT=1` - score only `expected[0]` and report strict MinCER.
- `SWEET_VERBOSE=1` - print every accepted failure.
- `SWEET_DUMP=path.jsonl` - write per-item results for offline analysis.

On PowerShell, set variables with `$env:SWEET_ZENZ = "..."` before the command.

## Limitations

- The set is authored, not a random sample of real user input. It cannot
  represent every register, dialect, name, or domain term.
- Version 1 has no left context; each sentence is converted in isolation.
- Only the first candidate is scored. Candidate-list recall is not measured.
- Four hundred items give roughly a two-point standard error near 90%; do not
  treat small differences between builds as meaningful without repeated runs.
- Accepted variants cover common orthography, not every valid paraphrase.

## License

The benchmark data in `practical.jsonl` is released under
[CC0 1.0](https://creativecommons.org/publicdomain/zero/1.0/). The rest of the
repository remains under its existing license.
