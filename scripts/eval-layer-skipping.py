"""Compare fixed-pool layer ablations against the full small model.

Run the ignored probe_early_exit test with SWEET_PROBE_SKIP=0,1,2,3,4,5,6,7,8,9,10,11,12.
Then use python scripts/eval-layer-skipping.py output.jsonl 298 (number of
development rows in the input before filtering). Use --dev-only for selection.
"""

import argparse
import json
from collections import defaultdict
from statistics import median


def winner(scores):
    return max(range(len(scores)), key=lambda i: (scores[i], i))


def summarize(baseline, variant, indices):
    correct = changed = lost = gained = 0
    times = []
    for i in indices:
        ref, row = baseline[i], variant[i]
        if ref["correct"] != row["correct"] or len(row["mixed"]) != len(ref["mixed"]):
            raise ValueError(f"candidate mismatch on row {i}")
        a, b = winner(ref["mixed"]), winner(row["mixed"])
        before, after = ref["correct"][a], row["correct"][b]
        correct += after
        changed += a != b
        lost += before and not after
        gained += after and not before
        times.append(row["ms"])
    return correct, changed, lost, gained, median(times)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input")
    parser.add_argument("dev_rows", type=int)
    parser.add_argument("--dev-only", action="store_true")
    args = parser.parse_args()
    variants = defaultdict(dict)
    with open(args.input, encoding="utf-8") as f:
        for line in f:
            row = json.loads(line)
            mask, i = tuple(row["skipped"]), row["index"]
            if i in variants[mask]:
                parser.error(f"duplicate result for {mask}, row {i}")
            variants[mask][i] = row
    baseline = variants.get(())
    if not baseline or any(v.keys() != baseline.keys() for v in variants.values()):
        parser.error("need a full model and identical rows for every variant")
    for dev in (True, False):
        if not dev and args.dev_only:
            break
        indices = [i for i in baseline if (i < args.dev_rows) == dev]
        if not indices:
            parser.error("empty split")
        print("development" if dev else "validation", len(indices))
        print("skip   correct changed lost gained median_ms")
        for mask, rows in variants.items():
            label = "+".join(map(str, mask)) or "full"
            hits, changed, lost, gained, ms = summarize(baseline, rows, indices)
            print(f"{label:6} {hits:7} {changed:7} {lost:4} {gained:6} {ms:9.3f}")


if __name__ == "__main__":
    main()
