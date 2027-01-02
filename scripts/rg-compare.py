#!/usr/bin/env python3
"""Compares `monokl search` with ripgrep on pinned public repositories.

monokl is meant to return the few right answers, not everything that matches. So ripgrep supplies the ground truth for
what is right, and the score rewards targeting:

- definitions: files that declare the identifier. The gate is whether one of them is among monokl's first `--top` files
  (hit@top), because an agent that asks for a symbol must be shown where it is declared, early.
- declaration_in_output: whether the declaration's own line appears in monokl's output, so the agent needs no second
  read of the file. Reported, not gated.
- cost: files and output size monokl returns with its default caps, against one `rg -n` call. rg wins on a bare
  identifier, so this is the floor to beat; monokl's case is the question that takes rg several calls.
- test files are left out of the lists, as monokl leaves them out by default. `--tests` also runs monokl with its test
  flag and reports how many test files with the word it returned, ungated.

Questions (scripts/rg-compare.questions) score the case monokl exists for: two to four words that take several rg calls,
with a known answer file and symbol. Each reports the answer file's rank, whether the declaration line is in the output,
the rg route's narrowing cost (files with any word, files with all words, bytes of one `rg -n` call for any word) and
monokl's output bytes. The gate is the answer file in monokl's first `--top` files for at least `--min-question-recall`
of the questions.

Member questions use the same file format with the symbol cell written `member:name`: the answer is a method,
constructor, accessor or arrow-function property declared on an indented line inside a class. The script re-checks that
line with rg and scores them on their own line, apart from the top-level questions. A member question is a hit when the
answer file is in monokl's first `--top` files and the member's declaration line is in the output; the gate is
`--min-member-recall`.

Each repository has a language (the optional fourth column of rg-compare.repos, default `ts`). A `rust` repository is
searched with `*.rs`, its declarations are `fn|struct|enum|trait|type|const|static|mod|macro_rules!` at the start of a
line (optional `pub`, `pub(crate)`), and its members are `fn` and `const` on an indented line inside an `impl` or
`trait` block. `tests/` directories are test files; `#[cfg(test)]` modules are test code for the analyzer, but this
script works on whole files and cannot split them, so a `mod tests` is skipped when sampling and test code inside
source files still counts as source here. monokl runs without `--language`, which searches every registered language,
so no flag is passed. Rust rows (identifiers, questions and members together) are scored apart from the TypeScript
gates and gated by `--min-rust-recall`, which defaults to 0.9 now that the analyzer ships. A Rust repository that monokl
cannot search yet scores 0 hits, which the report states.

Held-out rows guard against tuning to the pinned set. A repository whose options include `held-out` in rg-compare.repos is
never sampled for identifiers, and its questions carry a fifth cell `held_out` in rg-compare.questions. They are scored
like the tuned questions and members but on their own `held-out questions` and `held-out members` lines, gated by
`--min-heldout-recall` and `--min-heldout-member-recall`, both 0.9, set from the first measured scores (23/24 and 12/12). Ranking changes may be tuned
on the other rows and must be reported on these.

A repository whose options also include `report-only` is scored and printed per repository but never gates; the marker
comes off once the repository passes 0.9. Gated held-out Rust rows are pooled on a `held-out rust` line, gated by
`--min-heldout-rust-recall`.

A tuned top-level question may carry `known_miss` as a further cell: a ranking change that misses it was accepted as a
trade for gains measured elsewhere, which the comment above the row records. The row is still run and printed, as
`MISS (known)`, or `ok (known miss now hits; drop the flag)` when it hits again, and is left out of the question gate's
count. A held-out or member row cannot carry it.

Wall time is reported. Repositories are cloned on demand into target/rg-compare.
"""

import argparse
import json
import re
import statistics
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MANIFEST = ROOT / "scripts" / "rg-compare.repos"
QUESTIONS = ROOT / "scripts" / "rg-compare.questions"
CACHE = ROOT / "target" / "rg-compare"
UNCAPPED ="1000000"
HELD_OUT = "held-out"
KNOWN_MISS = "known_miss"
REPORT_ONLY = "report-only"

class Lang:
    """What this script owns about a language: the declaration shapes and which monokl languages it covers. Which files
    belong to a language and which are tests is monokl's rule, read from the binary by `configure`."""

    def __init__(self, languages, top_level, member_modifiers, skip_terms=()):
        self.languages = languages
        self.globs = []
        self.rules = []
        self.top_level = top_level
        self.declaration = top_level + r"([A-Za-z_][A-Za-z0-9_]{3,})"
        self.member_modifiers = member_modifiers
        self.skip_terms = skip_terms


LANGS = {
    "ts": Lang(
        languages=["typescript", "javascript"],
        # A top-level declaration starts its line. Indented ones are locals and loop variables, which monokl does not
        # index.
        top_level=r"^(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(?:async\s+)?(?:function\*?|class|interface|type|enum|const|let|var)\s+",
        # An indented class member: optional modifiers, then the name followed by a call signature or an arrow value.
        member_modifiers=r"^\s+(?:(?:static|async|public|private|protected|readonly|override|get|set)\s+)*\*?",
    ),
    "rust": Lang(
        languages=["rust"],
        # Top-level items start their line; `pub`, `pub(crate)` and the fn qualifiers are optional.
        top_level=r"^(?:pub(?:\([a-z:]+\))?\s+)?(?:(?:const|async|unsafe|extern(?:\s+\"[A-Za-z]+\")?)\s+)*(?:fn|struct|enum|trait|type|const|static|mod|macro_rules!)\s+",
        # An indented `fn` or `const` inside an impl or trait block.
        member_modifiers=r"^\s+(?:pub(?:\([a-z:]+\))?\s+)?(?:(?:const|async|unsafe)\s+)*(?:fn|const)\s+",
        skip_terms=("tests",),
    ),
}
TEST_DIRS = ()


def configure(binary):
    """Reads which files each language owns, and which are tests, from `monokl language-rules`."""
    global TEST_DIRS
    rules = json.loads(run([binary, "language-rules"]).stdout)
    TEST_DIRS = tuple(rules["test_dirs"])
    by_name = {entry["name"]: entry for entry in rules["languages"]}
    for lang in LANGS.values():
        lang.rules = [by_name[name] for name in lang.languages]
        lang.globs = [f"*.{ext}" for rule in lang.rules for ext in rule["extensions"]]
        lang.globs += [f"!*{suffix}" for rule in lang.rules for suffix in rule["excluded_suffixes"]]


def is_test_path(relative, lang):
    """Whether monokl treats `relative` as a test file: under a test directory, or named like one of its language."""
    *directories, name = relative.split("/")
    if any(directory in TEST_DIRS for directory in directories):
        return True
    stem, _, extension = name.rpartition(".")
    for rule in lang.rules:
        if extension not in rule["extensions"] or any(name.endswith(s) for s in rule["excluded_suffixes"]):
            continue
        if stem in rule["test_stems"] or stem.endswith(tuple(rule["test_stem_suffixes"])):
            return True
    return False


def run(args, cwd=None, check=True):
    return subprocess.run(args, cwd=cwd, capture_output=True, text=True, check=check)


def repositories(only):
    for line in MANIFEST.read_text().splitlines():
        if line.strip() and not line.startswith("#"):
            name, url, sha, *options = line.split()
            if not only or name in only:
                language = options[0] if options and options[0] not in (HELD_OUT, REPORT_ONLY) else "ts"
                yield name, url, sha, LANGS[language], HELD_OUT in options


def report_only_repositories():
    """Names of repositories whose options include `report-only`: scored and printed, never gated."""
    names = set()
    for line in MANIFEST.read_text().splitlines():
        if line.strip() and not line.startswith("#"):
            name, _url, _sha, *options = line.split()
            if REPORT_ONLY in options:
                names.add(name)
    return names


def checkout(name, url, sha):
    path = CACHE / name
    if (path / ".git").exists() and run(["git", "rev-parse", "HEAD"], cwd=path).stdout.strip() == sha:
        return path
    path.mkdir(parents=True, exist_ok=True)
    run(["git", "init", "-q"], cwd=path)
    run(["git", "fetch", "-q", "--depth", "1", url, sha], cwd=path)
    run(["git", "checkout", "-q", "FETCH_HEAD"], cwd=path)
    return path


def rg_files(pattern, path, lang, extra=()):
    args = ["rg", "--files-with-matches", *extra]
    for glob in lang.globs:
        args += ["--glob", glob]
    out = run([*args, "-e", pattern, "."], cwd=path, check=False).stdout
    return {line.removeprefix("./") for line in out.splitlines() if line}


def mentions(term, path, lang):
    return rg_files(re.escape(term), path, lang, ["--ignore-case", "--word-regexp"])


def declaration_pattern(term, lang, member=False):
    name = re.escape(term)
    if member and lang is LANGS["rust"]:
        return rf"{lang.member_modifiers}{name}\b"
    if member:
        call = rf"{lang.member_modifiers}{name}\s*(?:<[^>]*>)?\("
        arrow = rf"{lang.member_modifiers}{name}\s*(?::[^=]+)?=\s*(?:async\s*)?(?:\(|\w+\s*=>)"
        return f"{call}|{arrow}"
    return rf"{lang.top_level}{name}\b"


def definitions(term, path, lang, member=False):
    return rg_files(declaration_pattern(term, lang, member), path, lang)


def row_lines(out):
    """The result rows of a `monokl search` output: the indented lines under the `search[N]{...}:` header. Other blocks
    after the rows (`truncated[N]{row,field,removed}:`, `totalCount`) also indent their lines, and none of them is a
    row."""
    rows = False
    for line in out.splitlines():
        if not line.startswith(" "):
            rows = line.startswith("search[")
        elif rows:
            yield line


def monokl_files(binary, term, path, tests):
    """Runs monokl with its default caps, as an agent would, and returns the files in rank order and the output size."""
    args = [binary, "search", term, "."]
    if tests:
        args.append("--tests")
    out = run(args, cwd=path, check=False).stdout
    files = []
    for line in row_lines(out):
        if "," in line:
            file = line.strip().split(",", 1)[0].removeprefix("./")
            if file not in files:
                files.append(file)
    return files, out


def declaration_line(term, files, path, lang, member=False):
    """The text of the first top-level (or, for a member, indented) declaration of `term` in `files`, as ripgrep finds it."""
    for file in sorted(files):
        out = run(["rg", "--no-filename", "--max-count", "1", "-e", declaration_pattern(term, lang, member), file], cwd=path,
                  check=False).stdout
        if out.strip():
            return out.strip()
    return None


def rg_output_bytes(term, path, lang):
    """Size of the lines an agent reads from one `rg -n` call, the cheapest rg route to the same files."""
    args = ["rg", "-n", "--word-regexp", "--ignore-case"]
    for glob in lang.globs:
        args += ["--glob", glob]
    return len(run([*args, "-e", re.escape(term), "."], cwd=path, check=False).stdout.encode())


def sample_terms(path, count, lang):
    args = ["rg", "--no-filename", "--only-matching", "--no-line-number", "--replace", "$1"]
    for glob in lang.globs:
        args += ["--glob", glob]
    out = run([*args, "-e", lang.declaration, "."], cwd=path, check=False).stdout
    names = sorted(set(out.split()) - set(lang.skip_terms))
    if len(names) <= count:
        return names
    step = len(names) / count
    return [names[int(i * step)] for i in range(count)]


def timed(fn, *args):
    start = time.perf_counter()
    result = fn(*args)
    return result, (time.perf_counter() - start) * 1000


def split(files, lang):
    tests = {f for f in files if is_test_path(f, lang)}
    return set(files) - tests, tests


def first_rank(ordered, wanted):
    """1-based position of the first file in `ordered` that is in `wanted`, or None."""
    return next((i for i, f in enumerate(ordered, 1) if f in wanted), None)


def question_rows(only):
    for line in QUESTIONS.read_text().splitlines():
        if line.strip() and not line.startswith("#"):
            repo, words, file, symbol, *flags = (cell.strip() for cell in line.split("|"))
            member = symbol.startswith("member:")
            if not only or repo in only:
                yield repo, words, file, symbol.removeprefix("member:"), member, "held_out" in flags


def known_misses():
    """(repo, words) of the question rows that carry `known_miss`."""
    rows = set()
    for line in QUESTIONS.read_text().splitlines():
        if line.strip() and not line.startswith("#"):
            repo, words, _file, _symbol, *flags = (cell.strip() for cell in line.split("|"))
            if KNOWN_MISS in flags:
                rows.add((repo, words))
    return rows


def score_questions(binary, only):
    """Runs every question and returns one row each. Fails if the answer's declaration is not in the pinned checkout."""
    report_only = report_only_repositories()
    known = known_misses()
    checkouts = {name: (checkout(name, url, sha), lang, held) for name, url, sha, lang, held in repositories(only)}
    rows = []
    for repo, words, file, symbol, member, held_out in question_rows(only):
        path, lang, held_repo = checkouts[repo]
        if held_out != held_repo:
            sys.exit(f"{repo}: held_out flags and the held-out repository marker must agree; fix rg-compare.questions")
        if (repo, words) in known and (held_out or member):
            sys.exit(f"{repo}: {words!r} is held out or a member and cannot be a known_miss; fix rg-compare.questions")
        if file not in definitions(symbol, path, lang, member):
            kind = "a class member" if member else "declared"
            sys.exit(f"{repo}: `{symbol}` is not {kind} in {file} at the pinned sha; fix rg-compare.questions")
        terms = words.split()
        per_word = [split(mentions(t, path, lang), lang)[0] for t in terms]
        rg_args = ["rg", "-n", "--ignore-case", "--word-regexp"]
        for glob in lang.globs:
            rg_args += ["--glob", glob]
        for term in terms:
            rg_args += ["-e", re.escape(term)]
        rg_out = run([*rg_args, "."], cwd=path, check=False).stdout
        rg_lines = [l for l in rg_out.splitlines() if not is_test_path(l.removeprefix("./").split(":", 1)[0], lang)]
        ordered, output = monokl_files(binary, words, path, False)
        non_test = [f for f in ordered if not is_test_path(f, lang)]
        declaration = declaration_line(symbol, {file}, path, lang, member)
        bare = str.maketrans("", "", '"\\')
        bare_declaration = re.sub(r"^(?:export\s+|default\s+|declare\s+)+", "", declaration).rstrip(" {;")
        rows.append(
            {
                "repo": repo,
                "language": "rust" if lang is LANGS["rust"] else "ts",
                "words": words,
                "file": file,
                "symbol": symbol,
                "member": member,
                "held_out": held_out,
                "report_only": repo in report_only,
                "known_miss": (repo, words) in known,
                "rank": non_test.index(file) + 1 if file in non_test else None,
                "declaration_in_output": bare_declaration[:40].translate(bare) in output.translate(bare),
                "rg_any_files": len(set.union(*per_word)),
                "rg_all_files": len(set.intersection(*per_word)),
                "rg_n_bytes": len("\n".join(rg_lines).encode()),
                "monokl_bytes": len(output.encode()),
            }
        )
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", default=str(ROOT / "target" / "release" / "monokl"))
    parser.add_argument("--repo", action="append", help="limit to a repository name from rg-compare.repos")
    parser.add_argument("--terms", type=int, default=25, help="identifiers sampled per repository")
    parser.add_argument("--top", type=int, default=3, help="a declaration must appear within this many files")
    parser.add_argument("--min-recall", type=float, default=0.95, help="fail when the share of hits is lower")
    parser.add_argument("--min-question-recall", type=float, default=0.9,
                        help="fail when the share of questions with the answer file in the top files is lower")
    parser.add_argument("--min-member-recall", type=float, default=0.9,
                        help="fail when the share of member questions with the answer file in the top files and the "
                             "member's declaration in the output is lower")
    parser.add_argument("--min-rust-recall", type=float, default=0.9,
                        help="fail when the share of Rust hits (identifiers, questions and members pooled) is lower; "
                             "0.9 by default")
    parser.add_argument("--min-heldout-recall", type=float, default=0.9,
                        help="fail when the share of held-out questions with the answer file in the top files is lower; "
                             "0.9 by default")
    parser.add_argument("--min-heldout-member-recall", type=float, default=0.9,
                        help="fail when the share of held-out member questions is lower; 0.9 by default")
    parser.add_argument("--min-heldout-rust-recall", type=float, default=0.9,
                        help="fail when the share of gated held-out Rust rows is lower; 0.9 by default")
    parser.add_argument("--no-questions", action="store_true", help="skip the question set")
    parser.add_argument("--tests", action="store_true", help="also score test files, ungated")
    parser.add_argument("--json", help="write the full result to this path")
    args = parser.parse_args()

    if not Path(args.binary).exists():
        sys.exit(f"{args.binary} not found; run `cargo build --release` or pass --binary")
    configure(args.binary)

    report = []
    for name, url, sha, lang, held_out in repositories(args.repo):
        if held_out:
            continue  # held-out repositories only score their questions
        path = checkout(name, url, sha)
        rows = []
        for term in sample_terms(path, args.terms, lang):
            defs, def_tests = split(definitions(term, path, lang), lang)
            seen, seen_tests = split(mentions(term, path, lang), lang)
            (ordered, output), monokl_ms = timed(monokl_files, args.binary, term, path, args.tests)
            monokl_bytes = len(output.encode())
            declaration = declaration_line(term, defs, path, lang)
            # The first 40 characters of the declaration's line, because a signature or snippet may cut a long one.
            # TOON quotes and escapes cells, so compare with quotes and backslashes removed on both sides.
            bare = str.maketrans("", "", '"\\')
            # A signature drops the opening brace, so compare without trailing braces and semicolons.
            # and its export, default and declare keywords.
            wanted = None
            if declaration:
                bare_declaration = re.sub(r"^(?:export\s+|default\s+|declare\s+)+", "", declaration).rstrip(" {;")
                wanted = bare_declaration[:40].translate(bare)
            answered = wanted is not None and wanted in output.translate(bare)
            non_test = [f for f in ordered if not is_test_path(f, lang)]
            found, found_tests = split(ordered, lang)
            _, rg_ms = timed(mentions, term, path, lang)
            rank = first_rank(non_test, defs)
            rows.append(
                {
                    "term": term,
                    "defs": len(defs),
                    "def_rank": rank,
                    "answered": answered,
                    "returned": len(non_test),
                    "rg_files": len(seen | defs),
                    "monokl_bytes": monokl_bytes,
                    "rg_bytes": rg_output_bytes(term, path, lang),
                    "tests": len(seen_tests | def_tests),
                    "tests_hit": len((seen_tests | def_tests) & found_tests),
                    "rg_ms": rg_ms,
                    "monokl_ms": monokl_ms,
                    "top": non_test[:3],
                }
            )
        report.append({"repo": name, "sha": sha, "language": "rust" if lang is LANGS["rust"] else "ts", "rows": rows})

    scored = hits = 0
    rust_scored = rust_hits = 0
    for repo in report:
        rows = [r for r in repo["rows"] if r["defs"]]
        repo_hits = sum(1 for r in rows if r["def_rank"] is not None and r["def_rank"] <= args.top)
        if repo["language"] == "rust":
            rust_scored += len(rows)
            rust_hits += repo_hits
        else:
            scored += len(rows)
            hits += repo_hits
        ranks = [r["def_rank"] for r in rows if r["def_rank"] is not None]
        returned = sum(r["returned"] for r in repo["rows"])
        rg_files = sum(r["rg_files"] for r in repo["rows"])
        line = (
            f"{repo['repo']:<10} defined_terms={len(rows):<3} hit@{args.top}={repo_hits}/{len(rows)} "
            f"median_rank={statistics.median(ranks) if ranks else '-'} "
            f"declaration_in_output={sum(1 for r in rows if r['answered'])}/{len(rows)} "
            f"files={returned} vs rg={rg_files} "
            f"output_kb monokl={sum(r['monokl_bytes'] for r in repo['rows']) / 1024:.0f} "
            f"rg_n={sum(r['rg_bytes'] for r in repo['rows']) / 1024:.0f} "
            f"median_ms rg={statistics.median(r['rg_ms'] for r in repo['rows']):.0f} "
            f"monokl={statistics.median(r['monokl_ms'] for r in repo['rows']):.0f}"
        )
        if args.tests:
            line += f" tests={sum(r['tests_hit'] for r in repo['rows'])}/{sum(r['tests'] for r in repo['rows'])}"
        print(line)
        for row in rows:
            if row["def_rank"] is None or row["def_rank"] > args.top:
                rank = row["def_rank"] or "absent"
                print(f"    declaration at rank {rank}: {row['term']} (top: {', '.join(row['top']) or 'nothing'})")

    # A gate with nothing to score is skipped and says so, instead of failing on a rate of 0/0.
    identifiers_pass = True
    if scored:
        rate = hits / scored
        identifiers_pass = rate >= args.min_recall
        print(f"declaration in top {args.top}: {hits}/{scored} = {rate:.2%} (gate {args.min_recall:.2%})")
    else:
        print("declaration in top: no declarations to score, gate skipped")

    scored_questions = [] if args.no_questions else score_questions(args.binary, args.repo)
    held_questions = [q for q in scored_questions if q["held_out"]]
    report_only_questions = [q for q in held_questions if q["report_only"]]
    held_questions = [q for q in held_questions if not q["report_only"]]
    scored_questions = [q for q in scored_questions if not q["held_out"]]
    ts_questions = [q for q in scored_questions if q["language"] == "ts"]
    rust_questions = [q for q in scored_questions if q["language"] == "rust"]
    questions = [q for q in ts_questions if not q["member"]]
    members = [q for q in ts_questions if q["member"]]
    question_hits = 0
    for q in questions:
        in_top = q["rank"] is not None and q["rank"] <= args.top
        question_hits += in_top and not q["known_miss"]
        status = "ok  " if in_top else "MISS"
        if q["known_miss"]:
            status = "ok (known miss now hits; drop the flag)" if in_top else "MISS (known)"
        print(
            f"  {status} {q['repo']}: {q['words']!r} -> {q['symbol']} "
            f"file_rank={q['rank'] or 'absent'} declaration_in_output={'yes' if q['declaration_in_output'] else 'no'} "
            f"rg_files any={q['rg_any_files']} all={q['rg_all_files']} rg_n_bytes={q['rg_n_bytes']} "
            f"monokl_bytes={q['monokl_bytes']}"
        )
    questions_pass = True
    gated = [q for q in questions if not q["known_miss"]]
    if gated:
        question_rate = question_hits / len(gated)
        questions_pass = question_rate >= args.min_question_recall
        known = len(questions) - len(gated)
        print(f"question answer file in top {args.top}: {question_hits}/{len(gated)} = {question_rate:.2%} "
              f"(gate {args.min_question_recall:.2%}){f', {known} known miss left out' if known else ''}")
    else:
        print("question answer file in top: no questions to score, gate skipped")
    member_hits = 0
    for q in members:
        hit = q["rank"] is not None and q["rank"] <= args.top and q["declaration_in_output"]
        member_hits += hit
        print(
            f"  {'ok  ' if hit else 'MISS'} {q['repo']}: {q['words']!r} -> member {q['symbol']} "
            f"file_rank={q['rank'] or 'absent'} declaration_in_output={'yes' if q['declaration_in_output'] else 'no'} "
            f"monokl_bytes={q['monokl_bytes']}"
        )
    members_pass = True
    if members:
        member_rate = member_hits / len(members)
        members_pass = member_rate >= args.min_member_recall
        print(f"member questions: {member_hits}/{len(members)} = {member_rate:.2%} (gate {args.min_member_recall:.2%})")
    else:
        print("member questions: no member questions to score, gate skipped")

    # Rust rows are pooled into one rate: a question is a hit like its TypeScript counterpart (members also need the
    # declaration line in the output), and an identifier is a hit when its declaration is in the top files.
    rust_hits_total = rust_hits
    for q in rust_questions:
        hit = q["rank"] is not None and q["rank"] <= args.top and (q["declaration_in_output"] or not q["member"])
        rust_hits_total += hit
        print(
            f"  {'ok  ' if hit else 'MISS'} {q['repo']}: {q['words']!r} -> {'member ' if q['member'] else ''}"
            f"{q['symbol']} file_rank={q['rank'] or 'absent'} "
            f"declaration_in_output={'yes' if q['declaration_in_output'] else 'no'} "
            f"rg_n_bytes={q['rg_n_bytes']} monokl_bytes={q['monokl_bytes']}"
        )
    rust_total = rust_scored + len(rust_questions)
    rust_pass = True
    if rust_total:
        rust_rate = rust_hits_total / rust_total
        rust_pass = rust_rate >= args.min_rust_recall
        print(f"rust hits (identifiers {rust_hits}/{rust_scored}, questions and members "
              f"{rust_hits_total - rust_hits}/{len(rust_questions)}): {rust_hits_total}/{rust_total} = {rust_rate:.2%} "
              f"(gate {args.min_rust_recall:.2%})")
    else:
        print("rust hits: no Rust rows to score, gate skipped")

    # Held-out rows are scored like their tuned counterparts but on their own lines and gates.
    held_pass = True
    ts_held = [q for q in held_questions if q["language"] == "ts"]
    rust_held = [q for q in held_questions if q["language"] == "rust"]
    for label, rows, gate in (
        ("held-out questions", [q for q in ts_held if not q["member"]], args.min_heldout_recall),
        ("held-out members", [q for q in ts_held if q["member"]], args.min_heldout_member_recall),
        ("held-out rust", rust_held, args.min_heldout_rust_recall),
    ):
        hit_count = 0
        for q in rows:
            hit = q["rank"] is not None and q["rank"] <= args.top and (q["declaration_in_output"] or not q["member"])
            hit_count += hit
            print(
                f"  {'ok  ' if hit else 'MISS'} {q['repo']}: {q['words']!r} -> {'member ' if q['member'] else ''}"
                f"{q['symbol']} file_rank={q['rank'] or 'absent'} "
                f"declaration_in_output={'yes' if q['declaration_in_output'] else 'no'} "
                f"rg_files any={q['rg_any_files']} all={q['rg_all_files']} rg_n_bytes={q['rg_n_bytes']} "
                f"monokl_bytes={q['monokl_bytes']}"
            )
        if rows:
            rate = hit_count / len(rows)
            held_pass = held_pass and rate >= gate
            print(f"{label}: {hit_count}/{len(rows)} = {rate:.2%} (gate {gate:.2%})")
        else:
            print(f"{label}: none to score, gate skipped")
    # Report-only repositories are the widened corpus: every row is printed and scored per repository, none gates.
    for repo in sorted({q["repo"] for q in report_only_questions}):
        rows = [q for q in report_only_questions if q["repo"] == repo]
        hit_count = 0
        for q in rows:
            hit = q["rank"] is not None and q["rank"] <= args.top and (q["declaration_in_output"] or not q["member"])
            hit_count += hit
            print(
                f"  {'ok  ' if hit else 'MISS'} {q['repo']}: {q['words']!r} -> {'member ' if q['member'] else ''}"
                f"{q['symbol']} file_rank={q['rank'] or 'absent'} "
                f"declaration_in_output={'yes' if q['declaration_in_output'] else 'no'} "
                f"rg_files any={q['rg_any_files']} all={q['rg_all_files']} rg_n_bytes={q['rg_n_bytes']} "
                f"monokl_bytes={q['monokl_bytes']}"
            )
        print(f"report-only {repo}: {hit_count}/{len(rows)} = {hit_count / len(rows):.2%} (not gated)")
    if args.json:
        Path(args.json).write_text(json.dumps(
            {"identifiers": report, "questions": questions, "members": members, "rust_questions": rust_questions,
             "held_out": held_questions, "report_only": report_only_questions},
            indent=2))
    sys.exit(0 if identifiers_pass and questions_pass and members_pass and rust_pass and held_pass else 1)


if __name__ == "__main__":
    main()
