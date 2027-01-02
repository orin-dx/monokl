#!/usr/bin/env python3
"""Scores `monokl search` against ContextBench's gold context, with a ripgrep arm under the same token budget.

ContextBench (arXiv 2602.05892, github.com/EuniAI/ContextBench, Apache-2.0) is 1,136 issue-resolution tasks with
human-annotated gold context: the file and line spans an agent needs to read to fix the issue. This script takes the
TypeScript, JavaScript and Rust tasks (119, 153 and 63), so the numbers come from someone else's answers, not ours.

The dataset is the pinned `data/full.parquet` of huggingface.co/datasets/Contextbench/ContextBench (revision and
sha256 below). It is downloaded into target/contextbench on first use, or read from `--dataset PATH`, and the hash is
checked either way. It is never committed. Python has no Parquet reader in its standard library, so the few parts of
the format this file uses (Thrift compact footer, Snappy pages, plain and dictionary-encoded byte arrays) are read
here; `scripts/test_contextbench.py` checks them.

Per task:

- The repository is fetched at the task's base commit into target/contextbench/repos, one shallow clone per
  repository reused across its commits. `--max-cache-gib` (10 by default) stops fetching new repositories past that
  size and counts the tasks left out.
- The query comes from the issue text only (`problem_statement`), never the patch, tests or gold: URLs, HTML comments
  and stop words go, identifier-like words (camelCase, snake_case, `$` or `_` inside, or written in backticks) rank
  first, then words of the first line, then frequency; the first `--words` (8) are joined with spaces into one plain
  query, so a row matches any of them.
- `monokl` runs once per budget in `--budgets` (2000, 8000, 20000 tokens) with `--max-tokens B --min-score 0
  --max-results 125000`, so the budget is the only cut. `monokl-default` runs once with no flags, as an agent would.
- `rg` runs `rg -n -i -w -F -M 500` over the same words and the same files (monokl's languages, tests left out, as
  `monokl language-rules` defines them). Files rank by how many distinct words they match, then by matching lines;
  lines are printed in that order until the next one would pass the budget, with monokl's estimate (one token per
  three bytes, rounded up).

Scores, against the gold spans whose file exists at the base commit (spans of files the annotators' agents created,
such as `/workspace/reproduce.js`, are counted and left out; overlapping spans of one file merge into one gold block):

- file recall: gold files among the returned files.
- block recall: gold blocks overlapped by a returned span.
- line recall and precision: gold lines inside returned spans, over gold lines and over returned lines. A monokl row
  returns its whole block (`lineStart`..`lineEnd`), which is the unit it answers with, though the row prints only a
  snippet; an rg line returns itself.
- nDCG@10 by file: the first 10 distinct returned files, a gold file gains 1.
- tokens: ceil(output bytes / 3) of the whole output.

`ceiling` is the share of gold lines in files either arm can return (a searchable extension, not a test file).
Averages are over tasks (each task weighs the same); wall time is the median. Report only: no gate, exit status 0
unless the run itself fails. The dataset, checkouts and `--json` results stay under target/ and are not committed.
"""

import argparse
import hashlib
import importlib.util
import json
import math
import re
import statistics
import struct
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CACHE = ROOT / "target" / "contextbench"
REVISION = "c2855792b006af41c67202d33883fb9d46362853"
DATASET_URL = f"https://huggingface.co/datasets/Contextbench/ContextBench/resolve/{REVISION}/data/full.parquet"
DATASET_SHA256 = "2f56535bdc73eb8a68bf4ebb49789d8e9cd4f219ea60df6290b85278aee61ca8"
LANGUAGES = ("typescript", "javascript", "rust")
COLUMNS = ("instance_id", "repo", "repo_url", "language", "base_commit", "gold_context", "problem_statement")
PAGE_ROWS = "125000"
TIMEOUT = "60"
NDCG_AT = 10
ROW = re.compile(r"^  ([^,\n]+),(\d+),(\d+),")
WORKSPACE = re.compile(r"^/workspace/[^/]+__[^/]+__[^/]+/")

# rg-compare.py owns monokl's file rules (extensions, test paths) read from `monokl language-rules`; load it by path.
_spec = importlib.util.spec_from_file_location("rg_compare", ROOT / "scripts" / "rg-compare.py")
RC = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(RC)


# --- Parquet, the parts this dataset uses -----------------------------------------------------------------------------


class Reader:
    def __init__(self, data, pos=0):
        self.data = data
        self.pos = pos

    def byte(self):
        self.pos += 1
        return self.data[self.pos - 1]

    def take(self, count):
        self.pos += count
        return self.data[self.pos - count:self.pos]

    def varint(self):
        shift = value = 0
        while True:
            b = self.byte()
            value |= (b & 0x7F) << shift
            shift += 7
            if not b & 0x80:
                return value

    def zigzag(self):
        value = self.varint()
        return (value >> 1) ^ -(value & 1)


def thrift_value(r, kind):
    """One Thrift compact-protocol value; a struct becomes {field id: value}."""
    if kind in (1, 2):
        return kind == 1
    if kind == 3:
        return struct.unpack("b", r.take(1))[0]
    if kind in (4, 5, 6):
        return r.zigzag()
    if kind == 7:
        return struct.unpack("<d", r.take(8))[0]
    if kind == 8:
        return bytes(r.take(r.varint()))
    if kind in (9, 10):
        header = r.byte()
        size, element = header >> 4, header & 0x0F
        if size == 15:
            size = r.varint()
        return [thrift_value(r, element) if element not in (1, 2) else r.byte() == 1 for _ in range(size)]
    if kind == 11:
        size = r.varint()
        if not size:
            return {}
        types = r.byte()
        return {thrift_value(r, types >> 4): thrift_value(r, types & 0x0F) for _ in range(size)}
    if kind == 12:
        fields, last = {}, 0
        while True:
            header = r.byte()
            if header == 0:
                return fields
            delta, field_kind = header >> 4, header & 0x0F
            last = last + delta if delta else r.zigzag()
            fields[last] = thrift_value(r, field_kind)
    raise ValueError(f"unknown Thrift compact type {kind}")


def snappy(data):
    """Raw (unframed) Snappy, as Parquet stores a page."""
    r = Reader(data)
    size = r.varint()
    out = bytearray()
    while r.pos < len(data):
        tag = r.byte()
        kind = tag & 3
        if kind == 0:
            length = tag >> 2
            if length >= 60:
                length = int.from_bytes(r.take(length - 59), "little")
            out += r.take(length + 1)
            continue
        if kind == 1:
            length, offset = ((tag >> 2) & 7) + 4, ((tag >> 5) << 8) | r.byte()
        elif kind == 2:
            length, offset = (tag >> 2) + 1, int.from_bytes(r.take(2), "little")
        else:
            length, offset = (tag >> 2) + 1, int.from_bytes(r.take(4), "little")
        if not 0 < offset <= len(out):
            raise ValueError("snappy copy before the start of the output")
        piece = out[len(out) - offset:]
        out += (piece * (length // offset + 1))[:length]
    if len(out) != size:
        raise ValueError(f"snappy produced {len(out)} bytes, header says {size}")
    return bytes(out)


def rle_hybrid(r, width, count):
    """Parquet's RLE / bit-packed hybrid: `count` unsigned ints of `width` bits."""
    values = []
    byte_width = (width + 7) // 8
    while len(values) < count:
        header = r.varint()
        if header & 1:
            groups = header >> 1
            packed = int.from_bytes(r.take(groups * width), "little")
            mask = (1 << width) - 1
            values += [(packed >> (i * width)) & mask for i in range(groups * 8)]
        else:
            values += [int.from_bytes(r.take(byte_width), "little")] * (header >> 1)
    return values[:count]


def plain_byte_arrays(r, count):
    out = []
    for _ in range(count):
        (length,) = struct.unpack("<I", r.take(4))
        out.append(bytes(r.take(length)))
    return out


def decompress(codec, data):
    if codec == 0:
        return data
    if codec == 1:
        return snappy(data)
    raise ValueError(f"unsupported Parquet codec {codec}")


def read_column(data, meta, optional):
    """Every value of one BYTE_ARRAY column chunk, None for a null."""
    codec, total = meta[4], meta[5]
    r = Reader(data, meta.get(11, meta[9]))
    dictionary, values = [], []
    while len(values) < total:
        header = thrift_value(r, 12)
        body = r.take(header[3])
        if header[1] == 2:
            page = Reader(decompress(codec, body))
            dictionary = plain_byte_arrays(page, header[7][1])
            continue
        if header[1] == 0:
            page_header = header[5]
            count, encoding = page_header[1], page_header[2]
            page = Reader(decompress(codec, body))
            levels = [1] * count
            if optional:
                (length,) = struct.unpack("<I", page.take(4))
                levels = rle_hybrid(Reader(page.take(length)), 1, count)
        elif header[1] == 3:
            page_header = header[8]
            count, encoding = page_header[1], page_header[4]
            body_reader = Reader(body)
            body_reader.take(page_header[6])
            levels_bytes = body_reader.take(page_header[5])
            levels = rle_hybrid(Reader(levels_bytes), 1, count) if optional else [1] * count
            rest = bytes(body_reader.take(len(body) - body_reader.pos))
            page = Reader(decompress(codec, rest) if page_header.get(7, True) else rest)
        else:
            continue  # an index page carries no values
        present = sum(levels)
        if encoding == 0:
            found = plain_byte_arrays(page, present)
        elif encoding in (2, 8):
            width = page.byte()
            found = [dictionary[i] for i in rle_hybrid(page, width, present)] if width else [dictionary[0]] * present
        else:
            raise ValueError(f"unsupported Parquet encoding {encoding}")
        it = iter(found)
        values += [next(it) if level else None for level in levels]
    return values


def read_parquet(data, columns):
    """Rows of the named string columns, as dicts."""
    if data[:4] != b"PAR1" or data[-4:] != b"PAR1":
        raise ValueError("not a Parquet file")
    (length,) = struct.unpack("<I", data[-8:-4])
    footer = thrift_value(Reader(data, len(data) - 8 - length), 12)
    optional = {el[4].decode(): el.get(3) == 1 for el in footer[2][1:]}
    rows = []
    for group in footer[4]:
        table = {}
        for chunk in group[1]:
            meta = chunk[3]
            name = b".".join(meta[3]).decode()
            if name in columns:
                table[name] = [v.decode() if v is not None else None for v in read_column(data, meta, optional[name])]
        rows += [dict(zip(table, values)) for values in zip(*table.values())]
    return rows


def load_tasks(path):
    if path is None:
        path = CACHE / "full.parquet"
        if not path.exists():
            path.parent.mkdir(parents=True, exist_ok=True)
            print(f"downloading {DATASET_URL}", file=sys.stderr)
            with urllib.request.urlopen(DATASET_URL) as response:
                path.write_bytes(response.read())
    data = Path(path).read_bytes()
    digest = hashlib.sha256(data).hexdigest()
    if digest != DATASET_SHA256:
        sys.exit(f"{path}: sha256 {digest}, expected {DATASET_SHA256} (revision {REVISION})")
    return [row for row in read_parquet(data, COLUMNS) if row["language"] in LANGUAGES]


# --- Query ------------------------------------------------------------------------------------------------------------

STOP = set("""
a about above after again against all also am an and any are aren as at be because been before being below between both
but by can cannot could did do does doing don down during each else even ever every few for from further get gets got
had has have having he her here hers him his how however i if in into is isn it its itself just let lets like make
makes may me might more most much must my no nor not now of off on once one only or other our out over own same see
seems she should since so some still such than that the their them then there these they this those though through to
too under until up upon us use used uses using very via was we well were what when where whether which while who why
will with within without would yet you your
actual actually add added already another anything around back bug cause causes change changed changes code correct
correctly current currently describe description doesn error errors example expect expected expecting fail fails
failing feature file files fine fix fixed following happen happens instead issue issues know look maybe need needs new
note problem reproduce reproduction result results run running screenshot screenshots should something step steps
sure test tests thanks thing think try trying version versions want way work working works wrong yes true false null
undefined none http https www com github org html title summary context environment additional information
details related proposed solution motivation
""".split())
URL = re.compile(r"https?://\S+|\]\([^)]*\)")
COMMENT = re.compile(r"<!--.*?-->", re.S)
BACKTICK = re.compile(r"`([^`\n]+)`")
WORD = re.compile(r"[A-Za-z_$][A-Za-z0-9_$]*")


def issue_text(statement):
    """Some sources store the statement as a JSON string literal; decode that, keep anything else as it is."""
    if statement.startswith('"'):
        try:
            decoded = json.loads(statement)
        except ValueError:
            return statement
        if isinstance(decoded, str):
            return decoded
    return statement


def is_identifier(word):
    return "_" in word.strip("_") or "$" in word or bool(re.search(r"[a-z][A-Z]|[A-Z]{2}[a-z]", word))


def derive_query(statement, count):
    """Up to `count` words from the issue text, identifier-like first, then first-line words, then by frequency."""
    text = URL.sub(" ", COMMENT.sub(" ", issue_text(statement)))
    quoted = {w.lower() for span in BACKTICK.findall(text) for w in WORD.findall(span)}
    title = {w.lower() for w in WORD.findall(text.strip().split("\n", 1)[0])}
    seen, order = {}, []
    for word in WORD.findall(text):
        key = word.lower()
        if len(key) < 3 or key in STOP or key.strip("_$").isdigit():
            continue
        if key not in seen:
            seen[key] = [word, 0, False]
            order.append(key)
        seen[key][1] += 1
        seen[key][2] |= is_identifier(word)

    def rank(key):
        word, freq, ident = seen[key]
        return (-(ident or key in quoted), -(key in title), -freq, order.index(key))

    return [seen[key][0] for key in sorted(order, key=rank)[:count]]


# --- Arms -------------------------------------------------------------------------------------------------------------


def tokens(byte_count):
    return math.ceil(byte_count / 3)


def timed(args, cwd):
    start = time.perf_counter()
    out = subprocess.run(args, cwd=cwd, capture_output=True, check=False).stdout
    return out, (time.perf_counter() - start) * 1000


def monokl_arm(binary, words, path, flags):
    out, ms = timed([binary, "search", " ".join(words), ".", "--timeout", TIMEOUT, *flags], path)
    text = out.decode("utf-8", "replace")
    spans = [(m.group(1).removeprefix("./"), int(m.group(2)), int(m.group(3)))
             for line in RC.row_lines(text) if (m := ROW.match(line))]
    return {"spans": spans, "tokens": tokens(len(out)), "ms": ms, "partial": "partial result" in text}


def rg_matches(words, path):
    """(file, line, text, words on the line) of every non-test match in monokl's languages."""
    args = ["rg", "-n", "-i", "-w", "-F", "-M", "500", "--no-heading", "--color", "never"]
    for lang in RC.LANGS.values():
        for glob in lang.globs:
            args += ["--glob", glob]
    for word in words:
        args += ["-e", word]
    out, ms = timed([*args, "."], path)
    lowered = [w.lower() for w in words]
    matches = []
    for raw in out.splitlines():
        line = raw.decode("utf-8", "replace")
        file, _, rest = line.removeprefix("./").partition(":")
        number, _, text = rest.partition(":")
        lang = RC.LANGS["rust"] if file.endswith(".rs") else RC.LANGS["ts"]
        if number.isdigit() and not RC.is_test_path(file, lang):
            low = text.lower()
            matches.append((file, int(number), raw, {w for w in lowered if w in low}))
    return matches, ms


def rg_arm(matches, ms, budget):
    words, lines = {}, {}
    for file, _, _, found in matches:
        words.setdefault(file, set()).update(found)
        lines[file] = lines.get(file, 0) + 1
    order = sorted(words, key=lambda f: (-len(words[f]), -lines[f], f))
    rank = {file: i for i, file in enumerate(order)}
    used, spans = 0, []
    for file, number, raw, _ in sorted(matches, key=lambda m: (rank[m[0]], m[1])):
        if tokens(used + len(raw) + 1) > budget:
            break
        used += len(raw) + 1
        spans.append((file, number, number))
    return {"spans": spans, "tokens": tokens(used), "ms": ms, "partial": False}


# --- Scoring ----------------------------------------------------------------------------------------------------------


def gold_blocks(gold, path):
    """Merged (file, start, end) gold blocks whose file exists at the base commit, and how many spans were left out."""
    by_file, missing = {}, 0
    for span in gold:
        file = WORKSPACE.sub("", span["file"]).removeprefix("./")
        if file.startswith("/") or not (path / file).is_file():
            missing += 1
            continue
        by_file.setdefault(file, []).append((int(span["start_line"]), int(span["end_line"])))
    blocks = []
    for file, ranges in sorted(by_file.items()):
        for start, end in sorted(ranges):
            if blocks and blocks[-1][0] == file and start <= blocks[-1][2] + 1:
                blocks[-1] = (file, blocks[-1][1], max(blocks[-1][2], end))
            else:
                blocks.append((file, start, end))
    return blocks, missing


def line_set(spans):
    return {(file, n) for file, start, end in spans for n in range(start, end + 1)}


def ndcg(files, gold_files, at=NDCG_AT):
    gain = sum(1 / math.log2(i + 2) for i, file in enumerate(files[:at]) if file in gold_files)
    ideal = sum(1 / math.log2(i + 2) for i in range(min(len(gold_files), at)))
    return gain / ideal if ideal else 0.0


def score(blocks, result):
    spans = result["spans"]
    files = list(dict.fromkeys(file for file, _, _ in spans))
    gold_files = {file for file, _, _ in blocks}
    gold_lines, got_lines = line_set(blocks), line_set(spans)
    hit_lines = len(gold_lines & got_lines)
    hit_blocks = sum(any(f == file and s <= end and e >= start for f, s, e in spans) for file, start, end in blocks)
    return {
        "file_recall": len(gold_files & set(files)) / len(gold_files),
        "block_recall": hit_blocks / len(blocks),
        "line_recall": hit_lines / len(gold_lines),
        "line_precision": hit_lines / len(got_lines) if got_lines else 0.0,
        "ndcg10": ndcg(files, gold_files),
        "tokens": result["tokens"],
        "ms": result["ms"],
        "partial": result["partial"],
    }


def searchable(file):
    lang = RC.LANGS["rust"] if file.endswith(".rs") else RC.LANGS["ts"]
    extensions = {ext for rule in lang.rules for ext in rule["extensions"]}
    excluded = [suffix for rule in lang.rules for suffix in rule["excluded_suffixes"]]
    ext = file.rpartition(".")[2]
    return ext in extensions and not any(file.endswith(s) for s in excluded) and not RC.is_test_path(file, lang)


# --- Checkouts --------------------------------------------------------------------------------------------------------


def cache_gib(path):
    if not path.exists():
        return 0.0
    out = subprocess.run(["du", "-sk", str(path)], capture_output=True, text=True, check=False).stdout
    return int(out.split()[0]) / 2**20 if out else 0.0


def checkout(repo, url, sha):
    path = CACHE / "repos" / repo.replace("/", "__")
    if (path / ".git").exists() and RC.run(["git", "rev-parse", "HEAD"], cwd=path, check=False).stdout.strip() == sha:
        return path
    path.mkdir(parents=True, exist_ok=True)
    if not (path / ".git").exists():
        RC.run(["git", "init", "-q"], cwd=path)
    fetched = RC.run(["git", "fetch", "-q", "--depth", "1", url, sha], cwd=path, check=False)
    if fetched.returncode:
        return None
    RC.run(["git", "checkout", "-q", "--force", "FETCH_HEAD"], cwd=path)
    RC.run(["git", "clean", "-q", "-fdx"], cwd=path)
    return path


def select(tasks, per_language, only):
    """All tasks, or the first `per_language` of each language in a fixed pseudo-random order (sha256 of the id)."""
    tasks = [t for t in tasks if not only or t["repo"] in only or t["instance_id"] in only]
    if per_language is None:
        return tasks
    picked = []
    for language in LANGUAGES:
        mine = sorted((t for t in tasks if t["language"] == language),
                      key=lambda t: hashlib.sha256(t["instance_id"].encode()).hexdigest())
        picked += mine[:per_language]
    return picked


# --- Report -----------------------------------------------------------------------------------------------------------

METRICS = ("file_recall", "block_recall", "line_recall", "line_precision", "ndcg10")


def report(results, arms):
    groups = [(language, [r for r in results if r["language"] == language]) for language in LANGUAGES]
    groups.append(("all", results))
    print("| language | tasks | ceiling | arm | file R | block R | line R | line P | nDCG@10 | tokens (median) | "
          "wall ms (median) |")
    print("|---|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|")
    for language, rows in groups:
        if not rows:
            continue
        ceiling = statistics.mean(r["ceiling"] for r in rows)
        for arm in arms:
            scores = [r["arms"][arm] for r in rows]
            cells = [f"{statistics.mean(s[m] for s in scores):.3f}" for m in METRICS]
            print(f"| {language} | {len(rows)} | {ceiling:.3f} | {arm} | {' | '.join(cells)} | "
                  f"{statistics.median(s['tokens'] for s in scores):.0f} | "
                  f"{statistics.median(s['ms'] for s in scores):.0f} |")
    partial = sum(s["partial"] for r in results for s in r["arms"].values())
    if partial:
        print(f"\n{partial} monokl runs returned a partial result ({TIMEOUT} s timeout)")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", default=str(ROOT / "target" / "release" / "monokl"))
    parser.add_argument("--dataset", type=Path, help=f"path to full.parquet of revision {REVISION[:12]}")
    parser.add_argument("--budgets", default="2000,8000,20000", help="comma-separated --max-tokens budgets")
    parser.add_argument("--words", type=int, default=8, help="most query words taken from the issue")
    parser.add_argument("--per-language", type=int, help="a stratified subset: this many tasks of each language")
    parser.add_argument("--only", action="append", help="limit to a repository (owner/name) or an instance id")
    parser.add_argument("--max-cache-gib", type=float, default=10.0,
                        help="stop fetching new repositories once target/contextbench/repos is this large")
    parser.add_argument("--json", help="write every task's query and scores to this path")
    args = parser.parse_args()

    if not Path(args.binary).exists():
        sys.exit(f"{args.binary} not found; run `cargo build --release` or pass --binary")
    RC.configure(args.binary)
    budgets = [int(b) for b in args.budgets.split(",")]
    arms = [f"monokl@{b}" for b in budgets] + ["monokl-default"] + [f"rg@{b}" for b in budgets]

    tasks = select(load_tasks(args.dataset), args.per_language, args.only)
    tasks.sort(key=lambda t: (t["repo"], t["base_commit"], t["instance_id"]))
    results, skipped, missing_spans, current = [], {}, 0, None
    for i, task in enumerate(tasks, 1):
        if task["repo"] != current:
            current = task["repo"]
            repo_dir = CACHE / "repos" / current.replace("/", "__")
            if not repo_dir.exists() and cache_gib(CACHE / "repos") > args.max_cache_gib:
                skipped.setdefault("cache limit", []).append(task["instance_id"])
                current = None
                continue
        path = checkout(task["repo"], task["repo_url"], task["base_commit"])
        if path is None:
            skipped.setdefault("fetch failed", []).append(task["instance_id"])
            continue
        blocks, missing = gold_blocks(json.loads(task["gold_context"]), path)
        missing_spans += missing
        if not blocks:
            skipped.setdefault("no gold span in the checkout", []).append(task["instance_id"])
            continue
        words = derive_query(task["problem_statement"], args.words)
        gold_lines = line_set(blocks)
        row = {"instance_id": task["instance_id"], "language": task["language"], "repo": task["repo"],
               "query": words, "gold_files": sorted({b[0] for b in blocks}), "gold_blocks": len(blocks),
               "ceiling": sum(searchable(f) for f, _ in gold_lines) / len(gold_lines), "arms": {}}
        if not words:
            skipped.setdefault("no query words", []).append(task["instance_id"])
            continue
        for budget in budgets:
            flags = ["--max-tokens", str(budget), "--min-score", "0", "--max-results", PAGE_ROWS]
            row["arms"][f"monokl@{budget}"] = score(blocks, monokl_arm(args.binary, words, path, flags))
        row["arms"]["monokl-default"] = score(blocks, monokl_arm(args.binary, words, path, []))
        matches, rg_ms = rg_matches(words, path)
        for budget in budgets:
            row["arms"][f"rg@{budget}"] = score(blocks, rg_arm(matches, rg_ms, budget))
        results.append(row)
        best = row["arms"][f"monokl@{budgets[-1]}"]
        print(f"[{i}/{len(tasks)}] {task['instance_id']}: file R {best['file_recall']:.2f}, "
              f"block R {best['block_recall']:.2f} ({' '.join(words)})", file=sys.stderr)

    print(f"dataset: Contextbench/ContextBench@{REVISION[:12]}, {len(tasks)} tasks selected, {len(results)} scored; "
          f"query: first {args.words} issue words; budgets: {args.budgets}")
    for reason, ids in sorted(skipped.items()):
        print(f"skipped {len(ids)} ({reason}): {', '.join(ids[:5])}{' …' if len(ids) > 5 else ''}")
    if missing_spans:
        print(f"{missing_spans} gold spans name a file absent at the base commit and are left out")
    print()
    if results:
        report(results, arms)
    if args.json:
        Path(args.json).write_text(json.dumps({"revision": REVISION, "budgets": budgets, "skipped": skipped,
                                               "missing_spans": missing_spans, "tasks": results}, indent=1))


if __name__ == "__main__":
    main()
