#!/usr/bin/env python3
"""Agent A/B: does a coding agent localize an issue fix better or cheaper with `monokl` than with Read/Grep/Glob alone?

Tasks are 30 ContextBench issue tasks (10 TypeScript, 10 JavaScript, 10 Rust), listed by instance id in
scripts/agent-ab.json. Their issue text, checkout coordinates and gold spans come from the pinned dataset that
`scripts/contextbench.py` reads and hash-checks; nothing from the dataset is committed. The list was picked by the rule
in the manifest's `selection`, which `--select RESULTS` reapplies to a `just contextbench --json` results file: per
language, tasks in sha256(instance_id) order, kept when at least `min_ceiling` of the gold lines are in searchable
files and the task has 1..`max_gold_files` gold files, at most `per_repo` tasks per repository, the first
`per_language` kept.

The agent must list the files and line ranges that have to change (a `<locations>` block), with no edits and no tests.
Arms differ only in tools: A has Read, Grep and Glob; B has the same plus Bash restricted to `monokl ...`, monokl on
PATH, and the usage note of scripts/agent-ab.monokl.md after the shared prompt (scripts/agent-ab.prompt.md). Arm A's
PATH drops every directory that holds a `monokl`.

Drivers:

- fixture ($0, offline apart from checkouts): a scripted agent runs the arm's real tools (A: rg and reads; B: one
  `monokl search` and reads) and writes a transcript in the shape `claude -p --output-format stream-json --verbose`
  writes. Its tokens are synthetic (bytes / 3). It proves checkouts, tool isolation, transcript parsing, grading and
  the table; it says nothing about model quality.
- replay ($0): copies recorded transcripts from `--cassettes DIR/<model>__<arm>__<task>__r<k>.jsonl`.
- claude (PAID): `claude -p --bare`, so usage is billed per token to the Console organization of ANTHROPIC_API_KEY,
  which the operator sets and this script never reads. It refuses to start without `--i-understand-this-bills` and a
  `--max-total-usd` cap, and only for models with a price below. Before each session it reserves the per-session
  budget (`max_budget_usd_per_session`, which `claude --max-budget-usd` enforces) and starts no session whose
  reservation would pass the cap; a session with no reported cost is charged its whole reservation.

Grading, per session: the last `<locations>` block of the final text, one `path:START-END`, `path:LINE` or bare `path`
per line, against the gold blocks whose file exists at the base commit (contextbench.py's `gold_blocks`). File P/R/F1
over files; block P/R/F1, where a ranged span is right when it overlaps a gold block and recall counts gold blocks
overlapped; line P/R/F1 over lines. A missing block scores 0 and sets `answer_missing`. Success is file F1 >= 0.5.

Usage: tokens by cache tier and cost from the transcript, one count per API message id (Claude Code writes one line per
content block of a message with the usage repeated, so counting lines over-counts), subagent (`isSidechain`) lines
included; Claude Code's own `total_cost_usd` is preferred for cost when the result event carries it. Also turns, tool
calls, monokl calls, wall time and sessions that Read one file 3 or more times. With LUMEN_BIN set, lumen's audit and
trace numbers are recorded beside ours.

Output: target/agent-ab/runs/<driver>/<model>/<arm>/<task>/r<k>/ (prompt, transcript, answer, grade, metrics). A
session with metrics is not run again, so a stopped run resumes; delete the directory to rerun. The table (per model
and arm, then B - A per model paired by task with a 95% bootstrap interval over tasks) goes to stdout. Checkouts go to
target/agent-ab/work, seeded from the clones of target/contextbench/repos when present (`--object-cache`).
"""

import argparse
import concurrent.futures as cf
import hashlib
import importlib.util
import json
import math
import os
import random
import re
import shutil
import statistics
import subprocess
import sys
import threading
import time
import uuid
from collections import Counter, defaultdict
from datetime import datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"
OUT = ROOT / "target" / "agent-ab"
MANIFEST = SCRIPTS / "agent-ab.json"

# contextbench.py owns the dataset (download, hash, Parquet), the issue text, the query words and the gold blocks.
_spec = importlib.util.spec_from_file_location("contextbench", SCRIPTS / "contextbench.py")
CB = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(CB)

# USD per million tokens: input, 5-minute cache write, 1-hour cache write, cache read, output. Anthropic list prices
# (cached 2026-11-03); recheck before a paid run. Haiku 5.5 is priced higher above 100K prompt tokens.
PRICES = {
    "claude-haiku-5-5": (0.10, 0.125, 0.20, 0.01, 0.50),
    "claude-sonnet-5-5": (2.00, 2.50, 4.00, 0.10, 10.00),
    "claude-opus-5-5": (4.00, 5.00, 8.00, 0.20, 20.00),
}
HAIKU_LONG = (0.50, 0.625, 1.00, 0.05, 2.50)
SUCCESS_F1 = 0.5


# --- Selection --------------------------------------------------------------------------------------------------------


def select(results, rule):
    """Instance ids the manifest's rule picks from contextbench.py `--json` task rows, and counts of skip reasons."""
    picked, per_repo, skipped = [], Counter(), Counter()
    for language in CB.LANGUAGES:
        rows = sorted((r for r in results if r["language"] == language),
                      key=lambda r: hashlib.sha256(r["instance_id"].encode()).hexdigest())
        kept = 0
        for r in rows:
            if kept == rule["per_language"]:
                break
            if r["ceiling"] < rule["min_ceiling"]:
                skipped[f"ceiling < {rule['min_ceiling']}"] += 1
            elif not 1 <= len(r["gold_files"]) <= rule["max_gold_files"]:
                skipped[f"gold files not in 1..{rule['max_gold_files']}"] += 1
            elif per_repo[r["repo"]] >= rule["per_repo"]:
                skipped[f"repository already has {rule['per_repo']}"] += 1
            else:
                per_repo[r["repo"]] += 1
                picked.append(r["instance_id"])
                kept += 1
    return picked, skipped


def task_id(task):
    """A readable directory name: language prefix, repository, the instance id's hash suffix."""
    return f"{task['language'][:2]}-{task['repo'].replace('/', '__')}-{task['instance_id'].rsplit('__', 1)[-1]}"


# --- Grading ----------------------------------------------------------------------------------------------------------

LOC_BLOCK = re.compile(r"<locations>(.*?)</locations>", re.S)
LOC_LINE = re.compile(r"^\s*[-*]?\s*`?([^\s:`]+?)(?::(\d+)(?:\s*-\s*(\d+))?)?`?\s*$")


def parse_answer(text, checkout=None):
    """(path, start, end) spans of the last <locations> block, or None when there is none. A bare path has no lines."""
    blocks = LOC_BLOCK.findall(text or "")
    if not blocks:
        return None
    prefix = checkout.rstrip("/") + "/" if checkout else None
    spans = []
    for raw in blocks[-1].splitlines():
        m = LOC_LINE.match(raw)
        if not m:
            continue
        path = m.group(1)
        if prefix and path.startswith(prefix):
            path = path[len(prefix):]
        path = path.removeprefix("./")
        start = int(m.group(2)) if m.group(2) else None
        end = int(m.group(3)) if m.group(3) else start
        if start is not None and end < start:
            start, end = end, start
        spans.append((path, start, end))
    return spans


def f1(p, r):
    return 2 * p * r / (p + r) if p + r else 0.0


def prf(p, r):
    return {"p": p, "r": r, "f1": f1(p, r)}


def grade(blocks, spans):
    """File, block and line P/R/F1 of answer spans against merged gold (file, start, end) blocks."""
    if not spans:
        zero = prf(0.0, 0.0)
        return {"answer_missing": spans is None, "n_predicted": 0, "file": zero, "block": zero, "line": zero}
    gold_files = {b[0] for b in blocks}
    files = {s[0] for s in spans}
    ranged = [s for s in spans if s[1] is not None]

    def overlaps(s, b):
        return s[0] == b[0] and s[1] <= b[2] and s[2] >= b[1]

    block_p = sum(any(overlaps(s, b) for b in blocks) for s in ranged) / len(ranged) if ranged else 0.0
    block_r = sum(any(overlaps(s, b) for s in ranged) for b in blocks) / len(blocks)
    gold_lines, got_lines = CB.line_set(blocks), CB.line_set(ranged)
    hit = len(gold_lines & got_lines)
    return {
        "answer_missing": False,
        "n_predicted": len(spans),
        "file": prf(len(files & gold_files) / len(files), len(files & gold_files) / len(gold_files)),
        "block": prf(block_p, block_r),
        "line": prf(hit / len(got_lines) if got_lines else 0.0, hit / len(gold_lines)),
    }


# --- Usage ------------------------------------------------------------------------------------------------------------


def price_for(model, prompt_tokens):
    if model.startswith("claude-haiku-5-5") and prompt_tokens > 100_000:
        return HAIKU_LONG
    return next((PRICES[k] for k in sorted(PRICES, key=len, reverse=True) if model.startswith(k)), None)


def account(events):
    """Tokens, cost and tool use of one transcript's events, one usage per API message id (the last line seen)."""
    usage, tools, reads, bash = {}, Counter(), Counter(), Counter()
    first = last = None
    for e in events:
        if e.get("timestamp"):
            first, last = first or e["timestamp"], e["timestamp"]
        if e.get("type") != "assistant":
            continue
        msg = e.get("message") or {}
        if msg.get("usage"):
            usage[msg.get("id") or e.get("uuid")] = (msg.get("model", "?"), msg["usage"])
        for b in msg.get("content") or []:
            if not isinstance(b, dict) or b.get("type") != "tool_use":
                continue
            name, inp = b.get("name", "?"), b.get("input") or {}
            tools[name] += 1
            if name == "Read" and inp.get("file_path"):
                reads[inp["file_path"]] += 1
            if name == "Bash":
                bash[(str(inp.get("command") or "").split() or ["?"])[0]] += 1
    totals, cost, priced = Counter(), 0.0, True
    for model, u in usage.values():
        cache = u.get("cache_creation") or {}
        w1h = cache.get("ephemeral_1h_input_tokens", 0) or 0
        w5m = cache.get("ephemeral_5m_input_tokens", (u.get("cache_creation_input_tokens") or 0) - w1h) or 0
        row = {"input": u.get("input_tokens", 0) or 0, "write_5m": w5m, "write_1h": w1h,
               "read": u.get("cache_read_input_tokens", 0) or 0, "output": u.get("output_tokens", 0) or 0}
        totals.update(row)
        p = price_for(model, row["input"] + w5m + w1h + row["read"])
        if p is None:
            priced = False
            continue
        cost += (row["input"] * p[0] + w5m * p[1] + w1h * p[2] + row["read"] * p[3] + row["output"] * p[4]) / 1e6
    prompt = totals["input"] + totals["write_5m"] + totals["write_1h"] + totals["read"]
    wall = None
    if first and last:
        wall = (datetime.fromisoformat(last.replace("Z", "+00:00"))
                - datetime.fromisoformat(first.replace("Z", "+00:00"))).total_seconds()
    return {
        "api_calls": len(usage),
        "tokens": {k: totals[k] for k in ("input", "write_5m", "write_1h", "read", "output")},
        "prompt_tokens": prompt,
        "cache_hit_ratio": totals["read"] / prompt if prompt else 0.0,
        "cost_usd": round(cost, 6) if priced else None,
        "tool_calls": dict(tools),
        "tool_calls_total": sum(tools.values()),
        "monokl_calls": bash["monokl"],
        "rereads": {k: v for k, v in reads.items() if v >= 3},
        "wall_s": wall,
    }


def read_events(path):
    events = []
    for line in Path(path).read_text(errors="replace").splitlines():
        try:
            events.append(json.loads(line))
        except ValueError:
            continue
    return events


def final_answer(events):
    for e in reversed(events):
        if e.get("type") == "result" and e.get("result"):
            return e["result"]
    for e in reversed(events):
        if e.get("type") == "assistant":
            for b in reversed((e.get("message") or {}).get("content") or []):
                if isinstance(b, dict) and b.get("type") == "text" and b.get("text"):
                    return b["text"]
    return ""


# --- Paid-run guard ---------------------------------------------------------------------------------------------------


def paid_guard(driver, bills, max_total_usd, models):
    """Why the claude driver must not start, or None. The fixture and replay drivers bill nothing and always pass."""
    if driver != "claude":
        return None
    if not bills:
        return "the claude driver starts paid sessions; pass --i-understand-this-bills to run it"
    if max_total_usd is None or max_total_usd <= 0:
        return "the claude driver needs a positive --max-total-usd cap"
    unpriced = [m for m in models if price_for(m, 0) is None]
    if unpriced:
        return f"no price for {', '.join(unpriced)}, so the cap could not be enforced; add it to PRICES"
    return None


class Budget:
    """Spend cap across concurrent sessions: each session reserves its own cap before it starts and settles after."""

    def __init__(self, cap, per_session):
        self.cap, self.per_session = cap, per_session
        self.spent = self.reserved = 0.0
        self.lock = threading.Lock()

    def reserve(self):
        with self.lock:
            if self.cap is not None and self.spent + self.reserved + self.per_session > self.cap + 1e-9:
                return False
            self.reserved += self.per_session
            return True

    def settle(self, cost):
        with self.lock:
            self.reserved -= self.per_session
            self.spent += self.per_session if cost is None else cost


# --- Checkouts and prompts --------------------------------------------------------------------------------------------


def git(args, cwd, check=True):
    return subprocess.run(["git", *args], cwd=cwd, capture_output=True, text=True, check=check)


def checkout(task, work, object_cache):
    """A clean checkout of repo@base_commit, one per (repository, commit), sharing objects with a cached clone."""
    path = work / f"{task['repo'].replace('/', '__')}@{task['base_commit'][:12]}"
    if (path / ".git").exists() and git(["rev-parse", "HEAD"], path, False).stdout.strip() == task["base_commit"]:
        return path
    path.mkdir(parents=True, exist_ok=True)
    if not (path / ".git").exists():
        git(["init", "-q"], path)
        cached = object_cache / task["repo"].replace("/", "__") / ".git" / "objects" if object_cache else None
        if cached and cached.is_dir():
            (path / ".git" / "objects" / "info" / "alternates").write_text(f"{cached}\n")
    if git(["cat-file", "-e", task["base_commit"] + "^{commit}"], path, False).returncode:
        fetched = git(["fetch", "-q", "--depth", "1", task["repo_url"], task["base_commit"]], path, False)
        if fetched.returncode:
            raise RuntimeError(f"fetch {task['repo_url']}@{task['base_commit']}: {fetched.stderr.strip()}")
    git(["checkout", "-q", "--force", "--detach", task["base_commit"]], path)
    git(["clean", "-q", "-fdx"], path)
    return path


def render(arm, task):
    text = (SCRIPTS / "agent-ab.prompt.md").read_text()
    if arm["monokl"]:
        text += "\n" + (SCRIPTS / "agent-ab.monokl.md").read_text()
    return (text.replace("{repo}", task["repo"]).replace("{base_commit_short}", task["base_commit"][:12])
            .replace("{issue}", CB.issue_text(task["problem_statement"]).strip()))


def link_monokl(monokl, bindir):
    """A directory holding only a `monokl` link to the binary under test, made once before sessions start."""
    bindir.mkdir(parents=True, exist_ok=True)
    link = bindir / "monokl"
    if link.is_symlink() or link.exists():
        link.unlink()
    link.symlink_to(Path(monokl).resolve())
    return bindir


def tool_env(arm, bindir):
    """The environment with monokl on PATH only in an arm that has it; other directories with a monokl are dropped."""
    env = dict(os.environ)
    parts = [p for p in env.get("PATH", "").split(os.pathsep) if p and not (Path(p) / "monokl").exists()]
    if arm["monokl"]:
        parts.insert(0, str(bindir))
    env["PATH"] = os.pathsep.join(parts)
    return env


# --- Drivers ----------------------------------------------------------------------------------------------------------


def drive_claude(prompt, arm, model, cwd, env, out, suite):
    cmd = ["claude", "-p", prompt, "--bare", "--model", model, "--tools", arm["tools"],
           "--allowedTools", *arm["allowed"], "--permission-mode", "default", "--strict-mcp-config",
           "--disable-slash-commands", "--output-format", "stream-json", "--verbose",
           "--max-turns", str(suite["max_turns"]), "--max-budget-usd", str(suite["max_budget_usd_per_session"]),
           "--session-id", str(uuid.uuid4())]
    start = time.time()
    with open(out / "stream.jsonl", "w") as fh:
        try:
            p = subprocess.run(cmd, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=fh, stderr=subprocess.PIPE,
                               text=True, timeout=suite["timeout_seconds"], check=False)
            code, err = p.returncode, p.stderr or ""
        except subprocess.TimeoutExpired as e:
            code, err = -1, f"timed out after {suite['timeout_seconds']} s\n{e.stderr or ''}"
    (out / "stderr.txt").write_text(err if isinstance(err, str) else err.decode("utf-8", "replace"))
    return {"exit": code, "wall_s": time.time() - start}


class FixtureAgent:
    """Deterministic stand-in for a model that emits the stream-json event shapes of `claude -p`."""

    def __init__(self, model, arm_name, prompt, cwd, env, run_index):
        self.model, self.arm, self.cwd, self.env, self.run_index = model, arm_name, cwd, env, run_index
        self.events, self.context, self.n = [], math.ceil(len(prompt.encode()) / 3) + 20000, 0
        self.sid = str(uuid.UUID(hashlib.sha256(f"{model}|{arm_name}|{cwd}|{run_index}".encode()).hexdigest()[:32]))

    def message(self, content, output_tokens, new_tokens):
        self.n += 1
        usage = {"input_tokens": 3, "cache_creation_input_tokens": new_tokens,
                 "cache_read_input_tokens": self.context, "output_tokens": output_tokens,
                 "cache_creation": {"ephemeral_5m_input_tokens": new_tokens, "ephemeral_1h_input_tokens": 0}}
        self.events.append({"type": "assistant", "session_id": self.sid, "message": {
            "id": f"msg_fixture_{self.n:03d}", "type": "message", "role": "assistant", "model": self.model,
            "usage": usage, "content": content}})
        self.context += new_tokens

    def call(self, name, inp, result):
        tid = f"toolu_fixture_{self.n + 1:03d}"
        out_tokens = 40 + CB.tokens(len(json.dumps(inp).encode()))
        self.message([{"type": "tool_use", "id": tid, "name": name, "input": inp}], out_tokens,
                     CB.tokens(len(result.encode())) + out_tokens)
        self.events.append({"type": "user", "session_id": self.sid, "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": tid, "content": result[:20000]}]}})

    def sh(self, args):
        return subprocess.run(args, cwd=self.cwd, env=self.env, capture_output=True, text=True,
                              stdin=subprocess.DEVNULL, check=False).stdout

    def run(self, statement):
        start = time.time()
        words = CB.derive_query(statement, 8)
        self.events.append({"type": "system", "subtype": "init", "session_id": self.sid, "model": self.model,
                            "tools": ["Read", "Grep", "Glob"] + (["Bash"] if self.arm == "B" else []),
                            "cwd": str(self.cwd)})
        spans = []
        if self.arm == "B":
            query = " ".join(words)
            out = self.sh(["monokl", "search", query, "."])
            self.call("Bash", {"command": f'monokl search "{query}" .'}, out)
            spans = [(m.group(1).removeprefix("./"), int(m.group(2)), int(m.group(3)))
                     for line in CB.RC.row_lines(out) if (m := CB.ROW.match(line))]
        else:
            pattern = "|".join(re.escape(w) for w in words)
            out = self.sh(["rg", "-c", "-i", "-w", "-e", pattern, "-g", "!*test*",
                           "-g", "*.{ts,tsx,js,jsx,mjs,cjs,rs}", "."])
            self.call("Grep", {"pattern": pattern, "output_mode": "count", "-i": True}, out)
            counts = sorted(((int(c), f) for f, _, c in (line.rpartition(":") for line in out.splitlines())
                             if c.isdigit()), key=lambda x: (-x[0], x[1]))
            for _, f in counts[:5]:
                hits = self.sh(["rg", "-n", "-i", "-w", "-e", pattern, f])
                lines = [int(n) for n, _, _ in (h.partition(":") for h in hits.splitlines()) if n.isdigit()]
                if lines:
                    spans.append((f.removeprefix("./"), max(1, min(lines) - 5), max(lines) + 5))
        for f, a, b in spans[:3 + self.run_index % 2]:
            try:
                text = (Path(self.cwd) / f).read_text(errors="replace").splitlines()[a - 1:b]
            except OSError:
                text = []
            self.call("Read", {"file_path": str(Path(self.cwd) / f), "offset": a, "limit": b - a + 1},
                      "\n".join(f"{a + i}\t{t}" for i, t in enumerate(text)))
        answer = "<locations>\n" + "\n".join(f"{f}:{a}-{b}" for f, a, b in spans[:5]) + "\n</locations>"
        self.message([{"type": "text", "text": answer}], CB.tokens(len(answer)) + 200, 0)
        wall = time.time() - start
        self.events.append({"type": "result", "subtype": "success", "session_id": self.sid, "is_error": False,
                            "num_turns": self.n, "duration_ms": int(wall * 1000), "total_cost_usd": None,
                            "result": answer, "synthetic": True})
        return self.events, wall


# --- Measure ----------------------------------------------------------------------------------------------------------


def lumen(binary, sub, path):
    if not binary:
        return None
    p = subprocess.run([binary, sub, "--json", str(path)], capture_output=True, text=True, check=False)
    if p.returncode:
        return {"error": p.stderr.strip()[:500]}
    try:
        return json.loads(p.stdout)
    except ValueError:
        return {"error": "non-JSON output"}


def session_file(events, out, cwd):
    """The transcript as a Claude Code session file (sessionId + parentUuid chain), which is what lumen reads."""
    parent, lines = None, []
    for i, e in enumerate(x for x in events if x.get("type") in ("user", "assistant")):
        u = str(uuid.UUID(hashlib.sha256(f"{out}|{i}".encode()).hexdigest()[:32]))
        rec = {"parentUuid": parent, "isSidechain": False, "type": e["type"], "message": e["message"], "uuid": u,
               "timestamp": f"2027-01-01T00:{i // 60:02d}:{i % 60:02d}Z", "sessionId": e.get("session_id", "?"),
               "cwd": str(cwd), "version": "stream-json-converted"}
        if e["type"] == "assistant":
            rec["requestId"] = "req_" + str(e["message"].get("id", u))
        lines.append(json.dumps(rec))
        parent = u
    path = out / "session.jsonl"
    path.write_text("\n".join(lines) + "\n")
    return path


def measure(out, blocks, cwd, lumen_bin, meta):
    events = read_events(out / "stream.jsonl")
    answer = final_answer(events)
    (out / "answer.txt").write_text(answer)
    g = grade(blocks, parse_answer(answer, str(cwd)))
    (out / "grade.json").write_text(json.dumps(g, indent=1))
    u = account(events)
    result = next((e for e in reversed(events) if e.get("type") == "result"), {})
    lum = None
    if lumen_bin:
        session = session_file(events, out, cwd)
        audit, trace = lumen(lumen_bin, "audit", session), lumen(lumen_bin, "trace", session)
        lum = {"cost_usd": audit.get("total_cost_usd"), "error": audit.get("error"),
               "prompt_tokens": sum(audit.get(k, 0) or 0
                                    for k in ("input_tokens", "cache_creation_tokens", "cache_read_tokens")),
               "turns": len(trace.get("turns", [])) if "error" not in trace else None,
               "anomalies": len(trace.get("detected_anomalies", [])) if "error" not in trace else None}
    m = {
        "success": g["file"]["f1"] >= SUCCESS_F1,
        "grade": g,
        **{k: u[k] for k in ("api_calls", "tokens", "prompt_tokens", "cache_hit_ratio", "tool_calls",
                             "tool_calls_total", "monokl_calls")},
        "cost_usd_ours": u["cost_usd"],
        "cost_usd_claude": result.get("total_cost_usd"),
        "turns": result.get("num_turns", u["api_calls"]),
        "rereads_ge3": len(u["rereads"]),
        "wall_s": (result.get("duration_ms") or 0) / 1000 or meta.get("wall_s"),
        "is_error": bool(result.get("is_error")) or meta.get("exit", 0) != 0 or not result,
        "synthetic_tokens": bool(result.get("synthetic")),
        "lumen": lum,
    }
    (out / "metrics.json").write_text(json.dumps(m, indent=1))
    return m


def session_cost(m):
    return m["cost_usd_claude"] if m.get("cost_usd_claude") is not None else m.get("cost_usd_ours")


# --- Report -----------------------------------------------------------------------------------------------------------


def med(xs):
    xs = [x for x in xs if x is not None]
    return statistics.median(xs) if xs else None


def mean(xs):
    xs = [x for x in xs if x is not None]
    return statistics.mean(xs) if xs else None


def fmt(x, digits=3):
    if x is None:
        return "n/a"
    return f"{x:.{digits}f}" if isinstance(x, float) else str(x)


def boot(diffs, n=2000, seed=7):
    """95% bootstrap interval of the mean."""
    if len(diffs) < 2:
        return None, None
    rng = random.Random(seed)
    means = sorted(statistics.mean(rng.choice(diffs) for _ in diffs) for _ in range(n))
    return means[int(0.025 * n)], means[int(0.975 * n)]


def report(rows):
    groups = defaultdict(list)
    for r in rows:
        groups[(r["model"], r["arm"])].append(r)
    if any(r.get("synthetic_tokens") for r in rows):
        print("Fixture driver: nothing was billed. Tokens are synthetic (bytes / 3) and cost prices them at list "
              "rates; quality comes from a scripted agent, not a model.\n")
    lumen_on = any(r.get("lumen") for r in rows)
    head = ["model", "arm", "sessions", "errors", "success", "file F1", "block F1", "line F1", "prompt tok (med)",
            "output tok (med)", "cache hit", "cost/session", "cost total", "turns (med)", "tool calls (med)",
            "monokl calls (med)", "wall s (med)", "reread≥3"] + (["lumen cost/session", "lumen anomalies"]
                                                                if lumen_on else [])
    print("| " + " | ".join(head) + " |")
    print("|---|---|" + "---:|" * (len(head) - 2))
    summary = {}
    for (model, arm), rs in sorted(groups.items()):
        cost = [session_cost(r) for r in rs]
        lum = [r.get("lumen") or {} for r in rs]
        s = {"sessions": len(rs), "errors": sum(r["is_error"] for r in rs),
             "success": mean([float(r["success"]) for r in rs]),
             "file_f1": mean([r["grade"]["file"]["f1"] for r in rs]),
             "block_f1": mean([r["grade"]["block"]["f1"] for r in rs]),
             "line_f1": mean([r["grade"]["line"]["f1"] for r in rs]),
             "prompt_tokens_med": med([r["prompt_tokens"] for r in rs]),
             "output_tokens_med": med([r["tokens"]["output"] for r in rs]),
             "cache_hit": mean([r["cache_hit_ratio"] for r in rs]),
             "cost_mean": mean(cost), "cost_total": sum(c or 0 for c in cost),
             "turns_med": med([r["turns"] for r in rs]), "tool_calls_med": med([r["tool_calls_total"] for r in rs]),
             "monokl_calls_med": med([r["monokl_calls"] for r in rs]), "wall_med": med([r["wall_s"] for r in rs]),
             "reread_sessions": sum(r["rereads_ge3"] > 0 for r in rs),
             "lumen_cost_mean": mean([x.get("cost_usd") for x in lum]),
             "lumen_anomalies": sum(x.get("anomalies") or 0 for x in lum)}
        summary[f"{model}/{arm}"] = s
        cells = [model, arm, s["sessions"], s["errors"], fmt(s["success"]), fmt(s["file_f1"]), fmt(s["block_f1"]),
                 fmt(s["line_f1"]), fmt(s["prompt_tokens_med"], 0), fmt(s["output_tokens_med"], 0),
                 fmt(s["cache_hit"]), fmt(s["cost_mean"], 4), fmt(s["cost_total"], 2), fmt(s["turns_med"], 1),
                 fmt(s["tool_calls_med"], 1), fmt(s["monokl_calls_med"], 1), fmt(s["wall_med"], 1),
                 s["reread_sessions"]] + ([fmt(s["lumen_cost_mean"], 4), s["lumen_anomalies"]] if lumen_on else [])
        print("| " + " | ".join(map(str, cells)) + " |")

    print("\nB - A per model, paired by task (each task's runs averaged first), 95% bootstrap interval over tasks:\n")
    print("| model | tasks | Δ file F1 | Δ block F1 | Δ success | Δ prompt tokens | Δ cost/session | "
          "Δ tool calls |")
    print("|---|---:|---|---|---|---|---|---|")
    deltas = {}
    metrics = {"file_f1": (lambda r: r["grade"]["file"]["f1"], 3), "block_f1": (lambda r: r["grade"]["block"]["f1"], 3),
               "success": (lambda r: float(r["success"]), 3), "prompt_tokens": (lambda r: r["prompt_tokens"], 0),
               "cost": (lambda r: session_cost(r) or 0.0, 4), "tool_calls": (lambda r: r["tool_calls_total"], 1)}
    for model in sorted({r["model"] for r in rows}):
        per = defaultdict(lambda: defaultdict(list))
        for r in rows:
            if r["model"] == model:
                per[r["task"]][r["arm"]].append(r)
        paired = sorted(t for t in per if per[t].get("A") and per[t].get("B"))
        cols, cells = {}, []
        for name, (f, digits) in metrics.items():
            xs = [mean([f(r) for r in per[t]["B"]]) - mean([f(r) for r in per[t]["A"]]) for t in paired]
            lo, hi = boot(xs)
            cols[name] = {"mean": mean(xs), "lo": lo, "hi": hi}
            cells.append(f"{fmt(mean(xs) if xs else None, digits)} [{fmt(lo, digits)}, {fmt(hi, digits)}]")
        deltas[model] = cols
        print(f"| {model} | {len(paired)} | " + " | ".join(cells) + " |")
    return {"groups": summary, "deltas": deltas}


# --- Main -------------------------------------------------------------------------------------------------------------


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--driver", choices=["fixture", "replay", "claude"], default="fixture")
    parser.add_argument("--i-understand-this-bills", dest="bills", action="store_true",
                        help="required by the claude driver, which starts paid sessions")
    parser.add_argument("--max-total-usd", type=float,
                        help="claude driver: start no session whose reserved budget would pass this total")
    parser.add_argument("--monokl", default=os.environ.get("MONOKL_BIN", str(ROOT / "target" / "release" / "monokl")))
    parser.add_argument("--lumen", default=os.environ.get("LUMEN_BIN"), help="optional second meter (lumen binary)")
    parser.add_argument("--dataset", type=Path, help=f"path to ContextBench full.parquet of {CB.REVISION[:12]}")
    parser.add_argument("--object-cache", type=Path, default=CB.CACHE / "repos",
                        help="directory of clones (owner__name/.git) whose objects seed the checkouts")
    parser.add_argument("--work", type=Path, default=OUT / "work", help="where the checkouts go")
    parser.add_argument("--out", type=Path, help="session directory (default target/agent-ab/runs/<driver>)")
    parser.add_argument("--cassettes", type=Path, help="replay driver: directory of recorded transcripts")
    parser.add_argument("--tasks", help="comma-separated instance ids or task ids (default: the manifest's 30)")
    parser.add_argument("--models", help="comma-separated models (default: the manifest's)")
    parser.add_argument("--arms", default="A,B")
    parser.add_argument("--runs", type=int, help="runs per task, arm and model (default: the manifest's)")
    parser.add_argument("--jobs", type=int, default=1)
    parser.add_argument("--json", type=Path, help="write the summary to this path")
    parser.add_argument("--select", type=Path, metavar="RESULTS",
                        help="print the task ids the manifest's rule picks from a `just contextbench --json` file")
    args = parser.parse_args()

    suite = json.loads(MANIFEST.read_text())
    if args.select:
        picked, skipped = select(json.loads(args.select.read_text())["tasks"], suite["selection"])
        print(json.dumps(picked, indent=1))
        print(f"{len(picked)} picked; skipped: {dict(skipped)}", file=sys.stderr)
        return
    models = args.models.split(",") if args.models else suite["models"]
    refusal = paid_guard(args.driver, args.bills, args.max_total_usd, models)
    if refusal:
        sys.exit(refusal)
    if args.driver == "replay" and not args.cassettes:
        sys.exit("the replay driver needs --cassettes DIR")
    if not Path(args.monokl).exists():
        sys.exit(f"{args.monokl} not found; run `cargo build --release` or set MONOKL_BIN")

    by_instance = {t["instance_id"]: t for t in CB.load_tasks(args.dataset)}
    missing = [i for i in suite["tasks"] if i not in by_instance]
    if missing:
        sys.exit(f"{len(missing)} manifest tasks are not in the dataset: {', '.join(missing[:3])}")
    tasks = {task_id(by_instance[i]): by_instance[i] for i in suite["tasks"]}
    if args.tasks:
        wanted = args.tasks.split(",")
        tasks = {tid: t for tid, t in tasks.items() if tid in wanted or t["instance_id"] in wanted}
        if len(tasks) != len(wanted):
            sys.exit(f"--tasks names {len(wanted)} tasks, {len(tasks)} are in the manifest")
    runs = args.runs or suite["runs_per_arm"]
    arms = args.arms.split(",")

    cwds, golds = {}, {}
    for tid, t in tasks.items():
        cwds[tid] = checkout(t, args.work, args.object_cache)
        blocks, left_out = CB.gold_blocks(json.loads(t["gold_context"]), cwds[tid])
        if not blocks:
            sys.exit(f"{tid}: no gold span names a file present at {t['base_commit'][:12]}")
        golds[tid] = blocks
        print(f"checkout {tid}: {len(blocks)} gold blocks, {left_out} spans left out", file=sys.stderr)

    root = args.out or OUT / "runs" / args.driver
    bindir = link_monokl(args.monokl, OUT / "bin")
    budget = Budget(args.max_total_usd if args.driver == "claude" else None, suite["max_budget_usd_per_session"])
    cells = [(m, a, t, k) for m in models for t in tasks for k in range(1, runs + 1) for a in arms]

    def one(cell):
        model, arm_name, tid, k = cell
        out = root / model / arm_name / tid / f"r{k}"
        if (out / "metrics.json").exists():
            return cell, json.loads((out / "metrics.json").read_text())
        if not budget.reserve():
            return cell, None
        cost = None
        try:
            out.mkdir(parents=True, exist_ok=True)
            arm = suite["arms"][arm_name]
            prompt = render(arm, tasks[tid])
            (out / "prompt.md").write_text(prompt)
            env = tool_env(arm, bindir)
            if args.driver == "claude":
                meta = drive_claude(prompt, arm, model, cwds[tid], env, out, suite)
            elif args.driver == "replay":
                src = args.cassettes / f"{model}__{arm_name}__{tid}__r{k}.jsonl"
                shutil.copy(src, out / "stream.jsonl")
                meta = {"exit": 0, "wall_s": 0.0}
            else:
                events, wall = FixtureAgent(model, arm_name, prompt, cwds[tid], env, k).run(
                    tasks[tid]["problem_statement"])
                (out / "stream.jsonl").write_text("".join(json.dumps(e) + "\n" for e in events))
                meta = {"exit": 0, "wall_s": wall}
            m = measure(out, golds[tid], cwds[tid], args.lumen, meta)
            cost = session_cost(m)
            return cell, m
        finally:
            budget.settle(cost)

    rows, not_started = [], 0
    with cf.ThreadPoolExecutor(max_workers=args.jobs) as pool:
        for i, (cell, m) in enumerate(pool.map(one, cells), 1):
            name = "/".join(map(str, cell))
            if m is None:
                not_started += 1
                print(f"[{i}/{len(cells)}] {name}: not started, --max-total-usd reached", file=sys.stderr)
                continue
            model, arm, task, k = cell
            rows.append({"model": model, "arm": arm, "task": task, "run": k, **m})
            print(f"[{i}/{len(cells)}] {name}: file F1 {m['grade']['file']['f1']:.2f}, "
                  f"block F1 {m['grade']['block']['f1']:.2f}, {m['tool_calls_total']} tool calls", file=sys.stderr)

    print(f"agent A/B, {args.driver} driver: {len(tasks)} tasks, {len(models)} models, arms {args.arms}, {runs} runs; "
          f"{len(rows)} sessions under {root.relative_to(ROOT) if root.is_relative_to(ROOT) else root}"
          + (f", {not_started} not started (cap)" if not_started else "")
          + f"; dataset Contextbench/ContextBench@{CB.REVISION[:12]}\n")
    if rows:
        summary = report(rows)
        if args.json:
            args.json.write_text(json.dumps(summary, indent=1))


if __name__ == "__main__":
    main()
