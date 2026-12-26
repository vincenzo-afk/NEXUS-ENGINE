#!/usr/bin/env python3
"""Reproducible NEXUS benchmark, with SQLite FTS5 as an external reference.

Generates a deterministic Zipf-distributed corpus, indexes it with one or more
NEXUS binaries (each with fully isolated state) and with SQLite FTS5, then
times the same queries on every engine. Standard library only.

    python scripts/bench_compare.py --bin new=target/release/nexus \
        --bin old=/path/to/older/nexus --docs 4000

What the numbers mean:
  * index      wall time for `nexus index`, process start to saved index. The
               FTS5 figure covers reading the same files, inserting, committing.
               Every file is read once beforehand, so no engine gets a
               head start from an earlier one having warmed the cache.
  * reindex    the same command again with nothing changed on disk.
  * query ms   mean in-process time, top 10 ranked results, index already
               loaded. NEXUS also counts every match; FTS5 is only asked for
               the top 10, which favours FTS5.
  * cli        one complete `nexus search` process, including index load.
"""
import argparse
import bisect
import json
import random
import re
import sqlite3
import subprocess
import tempfile
import time
from pathlib import Path

SYLLABLES = "ka ro mi ten sol var dex lun pra qui zor bel nim tas fer gol hyx jen wub cet".split()


def vocabulary(size):
    words, n = [], 0
    while len(words) < size:
        n += 1
        x, word = n * 7919 + 400, ""
        while x:
            word += SYLLABLES[x % len(SYLLABLES)]
            x //= len(SYLLABLES)
        words.append(word)
    return words


def build_corpus(root, docs, mean_words):
    rng = random.Random(42)
    vocab = vocabulary(20000)
    cumulative, total = [], 0.0
    for rank in range(1, len(vocab) + 1):
        total += 1.0 / rank
        cumulative.append(total)
    root.mkdir(parents=True, exist_ok=True)
    for i in range(docs):
        n = max(20, int(rng.gauss(mean_words, mean_words / 3)))
        words = [vocab[bisect.bisect_left(cumulative, rng.random() * total)] for _ in range(n)]
        lines = [" ".join(words[k:k + 12]) for k in range(0, n, 12)]
        (root / f"doc{i:06}.txt").write_text("\n".join(lines), encoding="utf-8")
    return vocab


def query_sets(vocab):
    """Category -> [(nexus syntax, FTS5 syntax)]; None where FTS5 has no equivalent."""
    pairs = [(2, 5), (4, 30), (10, 60), (25, 90)]
    return {
        "common term": [(vocab[i], f'"{vocab[i]}"') for i in (0, 1, 2, 3)],
        "rare term": [(vocab[i], f'"{vocab[i]}"') for i in (3000, 5000, 7000, 9000)],
        "two-term AND": [(f"{vocab[a]} {vocab[b]}", f'"{vocab[a]}" AND "{vocab[b]}"') for a, b in pairs],
        "two-term OR": [(f"{vocab[a]} OR {vocab[b]}", f'"{vocab[a]}" OR "{vocab[b]}"') for a, b in pairs],
        "phrase": [(f'"{vocab[a]} {vocab[b]}"', f'"{vocab[a]} {vocab[b]}"') for a, b in ((0, 1), (1, 2), (0, 3), (2, 4))],
        "prefix": [(f"{vocab[i][:5]}*", f'"{vocab[i][:5]}"*') for i in (10, 200, 900, 4000)],
        "fuzzy": [(f"{vocab[i]}~1", None) for i in (10, 200, 900, 4000)],
    }


def run(command):
    result = subprocess.run([str(c) for c in command], capture_output=True, text=True, encoding="utf-8", errors="replace")
    if result.returncode != 0:
        raise SystemExit(f"command failed: {command}\n{result.stdout}\n{result.stderr}")
    return result.stdout


def timed(command):
    started = time.perf_counter()
    out = run(command)
    return time.perf_counter() - started, out


def isolated_config(binary, state):
    """Lets the binary write its default config, then points all state at `state`."""
    state.mkdir(parents=True, exist_ok=True)
    config = state / "nexus.toml"
    run([binary, "--config", config, "config"])
    text = config.read_text(encoding="utf-8")
    for key in re.findall(r"^(\w+_(?:path|dir)) = ", text, flags=re.M):
        text = re.sub(rf"^{key} = .*$", lambda _: f"{key} = '{(state / key).as_posix()}'", text, flags=re.M)
    config.write_text(text, encoding="utf-8")
    return config


def bench_nexus(binary, corpus, state, queries, iterations):
    config = isolated_config(binary, state)
    base = [binary, "--config", config]
    result = {"index_s": timed(base + ["index", corpus])[0]}
    result["reindex_s"] = timed(base + ["index"])[0]
    result["index_mb"] = (state / "index_path").stat().st_size / 1e6
    result["query_ms"] = {}
    for name, items in queries.items():
        path = state / "queries.txt"
        path.write_text("\n".join(q for q, _ in items), encoding="utf-8")
        out = run(base + ["benchmark", "--iterations", iterations, "--queries", path])
        result["query_ms"][name] = float(re.search(r"Average:\s+([\d.]+)ms", out).group(1))
    search = base + ["search", queries["two-term AND"][0][0], "--mode", "local"]
    result["cli_ms"] = min(timed(search)[0] for _ in range(5)) * 1000
    return result


def bench_fts5(corpus, state, queries, iterations):
    state.mkdir(parents=True, exist_ok=True)
    path = state / "fts5.db"
    started = time.perf_counter()
    db = sqlite3.connect(path)
    db.execute("CREATE VIRTUAL TABLE docs USING fts5(path UNINDEXED, body)")
    db.executemany(
        "INSERT INTO docs VALUES (?, ?)",
        ((str(p), p.read_text(encoding="utf-8")) for p in sorted(corpus.iterdir())),
    )
    db.commit()
    result = {"index_s": time.perf_counter() - started, "reindex_s": None, "cli_ms": None,
              "index_mb": path.stat().st_size / 1e6, "query_ms": {}}
    sql = "SELECT path, rank FROM docs WHERE docs MATCH ? ORDER BY rank LIMIT 10"
    for name, items in queries.items():
        if items[0][1] is None:
            result["query_ms"][name] = None
            continue
        started = time.perf_counter()
        for i in range(iterations):
            db.execute(sql, (items[i % len(items)][1],)).fetchall()
        result["query_ms"][name] = (time.perf_counter() - started) * 1000 / iterations
    db.close()
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bin", action="append", required=True, help="label=path, repeatable")
    parser.add_argument("--docs", type=int, default=4000)
    parser.add_argument("--words", type=int, default=300)
    parser.add_argument("--iterations", type=int, default=100)
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()

    with tempfile.TemporaryDirectory(prefix="nexus-bench-") as tmp:
        tmp = Path(tmp).resolve()
        queries = query_sets(build_corpus(tmp / "corpus", args.docs, args.words))
        # Opening a new file for the first time is slow (cold disk cache, virus
        # scanners). Without this, whichever engine runs first pays for all.
        for path in (tmp / "corpus").iterdir():
            path.read_bytes()
        results = {}
        for spec in args.bin:
            label, _, binary = spec.partition("=")
            results[label] = bench_nexus(Path(binary).resolve(), tmp / "corpus", tmp / label, queries, args.iterations)
        results["fts5"] = bench_fts5(tmp / "corpus", tmp / "fts5", queries, args.iterations)

    cell = lambda v, unit: "-" if v is None else f"{v:.3f} {unit}"
    rows = [(k, key, unit) for k, key, unit in (
        ("index", "index_s", "s"), ("reindex unchanged", "reindex_s", "s"),
        ("index size", "index_mb", "MB"), ("cli search", "cli_ms", "ms"))]
    print(f"{args.docs} documents, ~{args.words} words each, {args.iterations} iterations per query type\n")
    print("| | " + " | ".join(results) + " |")
    print("|---|" + "---:|" * len(results))
    for title, key, unit in rows:
        print(f"| {title} | " + " | ".join(cell(r[key], unit) for r in results.values()) + " |")
    for name in queries:
        print(f"| {name} | " + " | ".join(cell(r["query_ms"][name], "ms") for r in results.values()) + " |")
    if args.json:
        args.json.write_text(json.dumps(results, indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
