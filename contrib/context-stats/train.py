import argparse
import hashlib
import io
import json
import multiprocessing
import subprocess
import tempfile
import unicodedata
from pathlib import Path

import ahocorasick
import zstandard


def references(path):
    if path.suffix == ".json":
        for item in json.loads(path.read_text(encoding="utf8")):
            yield from item["expected_output"]
            if item.get("original_text"):
                yield item["original_text"]
    elif path.suffix == ".jsonl":
        for line in path.read_text(encoding="utf8").splitlines():
            if line and not line.startswith("#"):
                yield from json.loads(line)["expected"]
    else:
        for line in path.read_text(encoding="utf8").splitlines():
            if not line or line.startswith("#"):
                continue
            fields = line.split("\t")
            if len(fields) >= 5 and fields[3].startswith("Conversion"):
                yield fields[4]
            elif len(fields) == 2 and fields[1]:
                yield fields[1].replace("|", "")


def filter_documents(conn, corpus, items, reject):
    with conn:
        for item in items:
            if Path(item["name"]).name != item["name"]:
                raise ValueError("Invalid corpus shard name")
            path = corpus / item["name"]
            with path.open("rb") as source:
                if item.get("sha256"):
                    if hashlib.file_digest(source, "sha256").hexdigest() != item["sha256"]:
                        raise ValueError(path)
                    source.seek(0)
                excluded = 0
                buf = bytearray()
                with zstandard.ZstdDecompressor().stream_reader(source) as data:
                    for line in io.TextIOWrapper(data, encoding="utf8"):
                        text = json.loads(line)["text"]
                        if next(reject.iter(unicodedata.normalize("NFKC", text)), None):
                            excluded += 1
                            continue
                        buf.extend(text.encode("utf8"))
                        buf.append(10)
                        if len(buf) >= 1048576:
                            conn.send_bytes(buf)
                            buf.clear()
                if buf:
                    conn.send_bytes(buf)
                print(
                    path,
                    excluded,
                    "excluded of",
                    item.get("records", "?"),
                    flush=True,
                )
        conn.send_bytes(b"")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("manifest", type=Path)
    parser.add_argument("corpus", type=Path)
    parser.add_argument("counter")
    parser.add_argument("output")
    parser.add_argument("--dict", dest="dict_path", default=None)
    parser.add_argument("--base-v1", dest="base_v1", default=None)
    parser.add_argument("exclude", nargs="+", type=Path)
    args = parser.parse_args()
    reject = ahocorasick.Automaton()
    for file in args.exclude:
        for ref in references(file):
            ref = unicodedata.normalize("NFKC", ref)
            if len(ref) >= 5:
                for pos in range(max(1, len(ref) - 11)):
                    reject.add_word(ref[pos : pos + 12], True)
    reject.make_automaton()
    if not len(reject):
        raise ValueError("No usable exclusion references")
    output = Path(args.output)
    with tempfile.TemporaryDirectory(dir=output.parent) as work:
        temp = Path(work) / "stats.ctx"
        run(args, reject, temp)
        temp.replace(output)


def run(args, reject, temp):
    cmd = [str(Path(args.counter).resolve())]
    if args.dict_path:
        cmd.extend([str(Path(args.dict_path).resolve()), "build-context-stats"])
    cmd.append(str(temp))
    if args.base_v1:
        cmd.extend(["--base-v1", str(Path(args.base_v1).resolve())])
    with subprocess.Popen(cmd, stdin=subprocess.PIPE) as proc:
        if args.manifest.is_dir():
            assets = [
                {"name": p.name}
                for p in sorted(args.manifest.glob("*.jsonl.zst"))
            ]
        else:
            assets = json.loads(args.manifest.read_text(encoding="utf8"))["assets"]
        n_workers = max(1, min(6, len(assets)))
        workers = []
        pipes = []
        for i in range(n_workers):
            rx, tx = multiprocessing.Pipe(False)
            task = multiprocessing.Process(
                target=filter_documents,
                args=(tx, args.corpus, assets[i::n_workers], reject),
                daemon=True,
            )
            task.start()
            tx.close()
            pipes.append(rx)
            workers.append(task)
        while pipes:
            for rx in list(pipes):
                block = rx.recv_bytes()
                if not block:
                    pipes.remove(rx)
                    rx.close()
                else:
                    proc.stdin.write(block)
        for task in workers:
            task.join()
            if task.exitcode:
                raise RuntimeError("corpus worker failed")
    if proc.returncode:
        raise SystemExit(proc.returncode)


if __name__ == "__main__":
    main()
