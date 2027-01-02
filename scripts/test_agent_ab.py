#!/usr/bin/env python3
"""Checks the parts of agent-ab.py that decide its numbers or its bill without a network or a model: answer parsing
and grading, the usage accountant's dedup by message id and its prices, the paid-driver guard and spend cap, the task
selection rule, the prompts and the arms' PATH. Run as `python3 -I scripts/test_agent_ab.py`; `just agent-ab` and
`just agent-ab-paid` run it first."""

import importlib.util
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
_spec = importlib.util.spec_from_file_location("agent_ab", ROOT / "scripts" / "agent-ab.py")
AB = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(AB)


def assistant(mid, content, output, model="claude-sonnet-5-5", read=0, write=0, sidechain=False):
    usage = {"input_tokens": 10, "cache_creation_input_tokens": write, "cache_read_input_tokens": read,
             "output_tokens": output, "cache_creation": {"ephemeral_5m_input_tokens": write,
                                                         "ephemeral_1h_input_tokens": 0}}
    return {"type": "assistant", "isSidechain": sidechain,
            "message": {"id": mid, "model": model, "usage": usage, "content": content}}


class Answers(unittest.TestCase):
    def test_last_block_with_ranges_single_lines_and_bare_paths(self):
        text = ("<locations>\nold.rs:1-2\n</locations>\nOn reflection:\n<locations>\n"
                "- `/repo/src/a.ts:30-10`\n./src/b.ts:7\nsrc/c.ts\nnot a location line\n</locations>")
        self.assertEqual(AB.parse_answer(text, "/repo"),
                         [("src/a.ts", 10, 30), ("src/b.ts", 7, 7), ("src/c.ts", None, None)])

    def test_no_block_is_none_and_empty_block_is_empty(self):
        self.assertIsNone(AB.parse_answer("src/a.ts:1-2"))
        self.assertEqual(AB.parse_answer("<locations>\n</locations>"), [])

    def test_grade_file_block_and_line(self):
        gold = [("a.rs", 10, 19), ("a.rs", 40, 49), ("b.rs", 1, 10)]
        spans = [("a.rs", 15, 24), ("c.rs", 1, 5), ("b.rs", None, None)]
        g = AB.grade(gold, spans)
        self.assertEqual(g["n_predicted"], 3)
        self.assertEqual((g["file"]["p"], g["file"]["r"]), (2 / 3, 1.0))
        self.assertEqual((g["block"]["p"], g["block"]["r"]), (1 / 2, 1 / 3))
        # 5 of the 15 predicted lines (a.rs 15..19) are among the 30 gold lines.
        self.assertEqual((g["line"]["p"], g["line"]["r"]), (5 / 15, 5 / 30))
        self.assertAlmostEqual(g["line"]["f1"], 2 * (1 / 3) * (1 / 6) / (1 / 3 + 1 / 6))

    def test_missing_answer_scores_zero_and_says_so(self):
        zero = {"p": 0.0, "r": 0.0, "f1": 0.0}
        expected = {"n_predicted": 0, "file": zero, "block": zero, "line": zero}
        self.assertEqual(AB.grade([("a.rs", 1, 2)], None), {"answer_missing": True, **expected})
        self.assertEqual(AB.grade([("a.rs", 1, 2)], []), {"answer_missing": False, **expected})

    def test_block_and_line_recall_match_contextbench_score(self):
        # Sibling of contextbench.py's score: the same spans must give the same recall there and here.
        gold = [("a.rs", 10, 19), ("a.rs", 40, 49), ("b.rs", 1, 10)]
        spans = [("a.rs", 15, 24), ("b.rs", 3, 3), ("c.rs", 1, 5)]
        mine = AB.grade(gold, spans)
        theirs = AB.CB.score(gold, {"spans": spans, "tokens": 0, "ms": 0, "partial": False})
        self.assertEqual(mine["block"]["r"], theirs["block_recall"])
        self.assertEqual(mine["line"]["r"], theirs["line_recall"])
        self.assertEqual(mine["line"]["p"], theirs["line_precision"])
        self.assertEqual(mine["file"]["r"], theirs["file_recall"])


class Usage(unittest.TestCase):
    def test_one_usage_per_message_id_last_line_wins(self):
        read = {"type": "tool_use", "name": "Read", "input": {"file_path": "/r/a.rs"}}
        events = [
            assistant("m1", [{"type": "text", "text": "looking"}], output=5, read=1000, write=200),
            assistant("m1", [read], output=50, read=1000, write=200),
            {"type": "user", "message": {"content": [{"type": "tool_result", "content": "x"}]}},
            assistant("m2", [read, read], output=20, read=1300),
            assistant("s1", [{"type": "tool_use", "name": "Bash", "input": {"command": "monokl search x ."}}],
                      output=7, sidechain=True),
        ]
        u = AB.account(events)
        self.assertEqual(u["api_calls"], 3)
        self.assertEqual(u["tokens"], {"input": 30, "write_5m": 200, "write_1h": 0, "read": 2300, "output": 77})
        self.assertEqual(u["prompt_tokens"], 2530)
        self.assertEqual(u["tool_calls"], {"Read": 3, "Bash": 1})
        self.assertEqual(u["monokl_calls"], 1)
        self.assertEqual(u["rereads"], {"/r/a.rs": 3})
        # Sonnet 5.5: $2 input, $2.50 5-minute write, $0.10 cache read, $10 output per million tokens.
        self.assertEqual(u["cost_usd"], round((30 * 2 + 200 * 2.5 + 2300 * 0.1 + 77 * 10) / 1e6, 6))

    def test_unpriced_model_has_no_cost(self):
        self.assertIsNone(AB.account([assistant("m1", [], output=1, model="claude-unknown-1")])["cost_usd"])

    def test_haiku_long_prompt_rate(self):
        self.assertEqual(AB.price_for("claude-haiku-5-5", 100_000), AB.PRICES["claude-haiku-5-5"])
        self.assertEqual(AB.price_for("claude-haiku-5-5", 100_001), AB.HAIKU_LONG)

    def test_final_answer_prefers_result_event(self):
        events = [assistant("m1", [{"type": "text", "text": "draft"}], output=1),
                  {"type": "result", "result": "final"}]
        self.assertEqual(AB.final_answer(events), "final")
        self.assertEqual(AB.final_answer(events[:1]), "draft")


class PaidGuard(unittest.TestCase):
    MODELS = ["claude-haiku-5-5", "claude-sonnet-5-5"]

    def test_free_drivers_always_pass(self):
        self.assertIsNone(AB.paid_guard("fixture", False, None, ["claude-unknown-1"]))
        self.assertIsNone(AB.paid_guard("replay", False, None, self.MODELS))

    def test_claude_needs_the_flag_a_positive_cap_and_priced_models(self):
        self.assertIn("--i-understand-this-bills", AB.paid_guard("claude", False, 100.0, self.MODELS))
        self.assertIn("--max-total-usd", AB.paid_guard("claude", True, None, self.MODELS))
        self.assertIn("--max-total-usd", AB.paid_guard("claude", True, 0.0, self.MODELS))
        self.assertIn("claude-unknown-1", AB.paid_guard("claude", True, 100.0, ["claude-unknown-1"]))
        self.assertIsNone(AB.paid_guard("claude", True, 100.0, self.MODELS))

    def test_main_refuses_before_reading_the_dataset(self):
        argv = ["agent-ab.py", "--driver", "claude", "--max-total-usd", "10"]
        with mock.patch("sys.argv", argv), mock.patch.object(AB.CB, "load_tasks") as load, \
                mock.patch.object(AB, "drive_claude") as drive:
            with self.assertRaises(SystemExit) as stop:
                AB.main()
        self.assertIn("--i-understand-this-bills", str(stop.exception.code))
        load.assert_not_called()
        drive.assert_not_called()

    def test_budget_reserves_per_session_and_charges_unknown_cost_in_full(self):
        b = AB.Budget(5.0, 2.0)
        self.assertTrue(b.reserve())
        self.assertTrue(b.reserve())
        self.assertFalse(b.reserve())  # 2 + 2 reserved, a third would reach 6
        b.settle(0.5)
        self.assertTrue(b.reserve())  # 0.5 spent + 2 + 2 reserved
        b.settle(None)
        b.settle(None)
        self.assertEqual((b.spent, b.reserved), (4.5, 0.0))
        self.assertFalse(b.reserve())

    def test_no_cap_never_refuses(self):
        b = AB.Budget(None, 2.0)
        self.assertTrue(all(b.reserve() for _ in range(100)))


class Selection(unittest.TestCase):
    RULE = {"per_language": 2, "per_repo": 1, "max_gold_files": 2, "min_ceiling": 0.5}

    def row(self, iid, repo, ceiling=1.0, files=1, language="rust"):
        return {"instance_id": iid, "language": language, "repo": repo, "ceiling": ceiling,
                "gold_files": [f"f{i}.rs" for i in range(files)]}

    def test_rule_in_hash_order(self):
        rows = [self.row(f"t{i}", f"o/r{i % 3}", ceiling=0.4 if i == 3 else 1.0, files=3 if i == 5 else 1)
                for i in range(8)]
        order = sorted(rows, key=lambda r: AB.hashlib.sha256(r["instance_id"].encode()).hexdigest())
        expected, repos = [], set()
        for r in order:
            if len(expected) < 2 and r["ceiling"] >= 0.5 and len(r["gold_files"]) <= 2 and r["repo"] not in repos:
                expected.append(r["instance_id"])
                repos.add(r["repo"])
        picked, _ = AB.select(rows, self.RULE)
        self.assertEqual(picked, expected)
        self.assertEqual(len(picked), 2)

    def test_manifest_has_ten_tasks_per_language(self):
        suite = json.loads(AB.MANIFEST.read_text())
        self.assertEqual(len(set(suite["tasks"])), 30)
        for language in AB.CB.LANGUAGES:
            self.assertEqual(sum(f"__{language}__" in t for t in suite["tasks"]), 10)


class Arms(unittest.TestCase):
    TASK = {"repo": "o/r", "base_commit": "0123456789abcdef", "problem_statement": '"Fix `parse`\\n"'}

    def test_prompts_differ_only_by_the_monokl_note(self):
        suite = json.loads(AB.MANIFEST.read_text())
        a, b = AB.render(suite["arms"]["A"], self.TASK), AB.render(suite["arms"]["B"], self.TASK)
        self.assertIn("o/r at commit 0123456789ab", a)
        self.assertIn("<issue>\nFix `parse`\n</issue>", a)
        self.assertNotIn("monokl", a)
        self.assertEqual(b, a + "\n" + (AB.SCRIPTS / "agent-ab.monokl.md").read_text())

    def test_monokl_only_on_arm_b_path(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            (tmp / "other").mkdir()
            (tmp / "other" / "monokl").write_text("")
            binary = tmp / "monokl-build"
            binary.write_text("")
            with mock.patch.dict(os.environ, {"PATH": f"{tmp / 'other'}:/usr/bin"}):
                bindir = AB.link_monokl(binary, tmp / "bin")
                a = AB.tool_env({"monokl": False}, bindir)
                b = AB.tool_env({"monokl": True}, bindir)
            self.assertEqual(a["PATH"], "/usr/bin")
            self.assertEqual(b["PATH"], f"{tmp / 'bin'}:/usr/bin")
            self.assertEqual((tmp / "bin" / "monokl").resolve(), binary.resolve())


if __name__ == "__main__":
    unittest.main()
