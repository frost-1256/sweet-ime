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
            fields = line.split("\t")
            if len(fields) >= 5 and fields[3].startswith("Conversion"):
                yield fields[4]


def filter_documents(conn, corpus, items, reject):
    with conn:
        for item in items:
            if Path(item["name"]).name != item["name"]:
                raise ValueError("Invalid corpus shard name")
            path = corpus / item["name"]
            with path.open("rb") as source:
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
                print(path, excluded, "excluded of", item["records"], flush=True)
        conn.send_bytes(b"")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("manifest", type=Path)
    parser.add_argument("corpus", type=Path)
    parser.add_argument("counter")
    parser.add_argument("output")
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
    with subprocess.Popen(
        [str(Path(args.counter).resolve()), str(temp)], stdin=subprocess.PIPE
    ) as proc:
        assets = json.loads(args.manifest.read_text(encoding="utf8"))["assets"]
        workers = []
        pipes = []
        for i in range(6):
            rx, tx = multiprocessing.Pipe(False)
            task = multiprocessing.Process(
                target=filter_documents,
                args=(tx, args.corpus, assets[i::6], reject),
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
