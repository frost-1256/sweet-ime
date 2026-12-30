"""Summarize probe_early_exit JSONL. Put development rows before validation rows.

Example: python scripts/eval-early-exit.py probe.jsonl 298
The second argument counts input rows before filtering. Thresholds use development
rows only. Saved layers ignore the extra vocabulary projection and routing cost.
"""

import argparse
import json
from collections import defaultdict
from statistics import median


def winner(scores):
    # Rust max_by returns the last equal maximum.
    return max(range(len(scores)), key=lambda i: (scores[i], i))


def gap(row):
    top, second = sorted(row["mixed"], reverse=True)[:2]
    return top - second


def report(cases, label):
    n = len(cases)
    print(f"\n{label}: {n} examples")
    print("depth  neural_agree  mixed_agree  correct  median_ms  high_gap_agree_pct  kept_in_top3")
    print(f"Lattice order retains {sum(winner(c[12]['mixed']) < 3 for c in cases)} "
          f"final winners in its first three")
    for depth in range(1, 13):
        def matches(key):
            return sum(winner(c[depth][key]) == winner(c[12][key]) for c in cases)

        correct = sum(c[depth]["correct"][winner(c[depth]["mixed"])] for c in cases)
        ms = median(c[depth]["ms"] for c in cases)
        top = sorted(cases, key=lambda c: gap(c[depth]), reverse=True)[:max(n // 4, 1)]
        agree = sum(winner(c[depth]["mixed"]) == winner(c[12]["mixed"]) for c in top)
        kept = 0
        for case in cases:
            scores = case[depth]["mixed"]
            order = sorted(range(len(scores)), key=lambda i: (scores[i], i), reverse=True)
            kept += winner(case[12]["mixed"]) in order[:3]
        print(f"{depth:5} {matches('scores'):13} {matches('mixed'):12} "
              f"{correct:8} {ms:10.3f} {100 * agree / len(top):19.1f} {kept:13}")


def evaluate(dev, validation):
    print("\ndepth  threshold  dev_exit  val_exit  changed  lost  gained  saved_layers_pct")
    for depth in range(1, 12):
        def changed(c):
            return winner(c[depth]["mixed"]) != winner(c[12]["mixed"])

        # Strict threshold excludes the highest-margin error, including ties.
        limit = max((gap(c[depth]) for c in dev if changed(c)), default=-1)
        count = sum(gap(c[depth]) > limit for c in dev)
        hits = [c for c in validation if gap(c[depth]) > limit]
        diff = [c for c in hits if changed(c)]
        lost = sum(c[12]["correct"][winner(c[12]["mixed"])]
                   and not c[depth]["correct"][winner(c[depth]["mixed"])] for c in diff)
        gained = sum(not c[12]["correct"][winner(c[12]["mixed"])]
                     and c[depth]["correct"][winner(c[depth]["mixed"])] for c in diff)
        saved = 100 * len(hits) * (12 - depth) / (12 * len(validation))
        print(f"{depth:5} {limit:10.4f} {count:9} {len(hits):9} {len(diff):8} "
              f"{lost:5} {gained:7} {saved:17.2f}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input")
    parser.add_argument("dev_rows", type=int)
    args = parser.parse_args()
    cases = defaultdict(dict)
    with open(args.input, encoding="utf-8") as f:
        for line in f:
            row = json.loads(line)
            case = cases[row["index"]]
            if row["depth"] in case:
                parser.error("duplicate depth")
            case[row["depth"]] = row
    if any(set(c) != set(range(1, 13)) for c in cases.values()):
        parser.error("incomplete probe")
    dev = [c for i, c in cases.items() if i < args.dev_rows]
    validation = [c for i, c in cases.items() if i >= args.dev_rows]
    if not dev or not validation:
        parser.error("both splits need scored cases")
    report(dev, "development")
    report(validation, "validation")
    evaluate(dev, validation)


if __name__ == "__main__":
    main()
