#!/usr/bin/env python3
"""Checks the parts of contextbench.py that decide its numbers without a network: the Parquet pieces (Snappy, the
RLE / bit-packed hybrid, the Thrift compact footer), the issue-only query and the scores, on literal inputs. Run as
`python3 -I scripts/test_contextbench.py`; `just contextbench` runs it first."""

import importlib.util
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
_spec = importlib.util.spec_from_file_location("contextbench", ROOT / "scripts" / "contextbench.py")
CB = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(CB)


class Parquet(unittest.TestCase):
    def test_snappy_literal_and_overlapping_copy(self):
        # 10 bytes: literal "ab" (tag 0x04 = length 2), then a 1-byte-offset copy of length 8 at offset 2 (tag 0x11).
        data = bytes([10, 0x04]) + b"ab" + bytes([0x11, 2])
        self.assertEqual(CB.snappy(data), b"ababababab")

    def test_snappy_rejects_wrong_length(self):
        with self.assertRaises(ValueError):
            CB.snappy(bytes([3, 0x04]) + b"ab")

    def test_rle_run_and_bit_packed_group(self):
        # A run of 3 values of 5 (header 3 << 1), then one bit-packed group of 8 values, width 3, of 0..7.
        packed = sum(v << (3 * v) for v in range(8)).to_bytes(3, "little")
        data = bytes([3 << 1, 5, (1 << 1) | 1]) + packed
        self.assertEqual(CB.rle_hybrid(CB.Reader(data), 3, 11), [5, 5, 5, 0, 1, 2, 3, 4, 5, 6, 7])

    def test_thrift_struct_with_list_and_binary(self):
        # field 1 i32 = 3 (zigzag 6), field 2 binary "hi", field 4 (delta 2) list of 2 i32: 1, -1; stop.
        data = bytes([0x15, 6, 0x18, 2]) + b"hi" + bytes([0x29, 0x25, 2, 1, 0])
        self.assertEqual(CB.thrift_value(CB.Reader(data), 12), {1: 3, 2: b"hi", 4: [1, -1]})


class Query(unittest.TestCase):
    def test_identifiers_then_title_then_frequency(self):
        statement = "Tooltip flickers on hover\n\nCalling `setOpen` twice. tooltip tooltip render_frame https://x.io/y"
        self.assertEqual(CB.derive_query(statement, 4), ["setOpen", "render_frame", "Tooltip", "flickers"])

    def test_json_string_statement_is_decoded(self):
        self.assertEqual(CB.derive_query('"**Title: Broken `fooBar`**\\n\\nbody"', 2), ["fooBar", "Broken"])


class Scores(unittest.TestCase):
    def test_gold_blocks_merge_and_missing_files_counted(self):
        with tempfile.TemporaryDirectory() as tmp:
            Path(tmp, "a.ts").write_text("x\n")
            gold = [{"file": "/workspace/o__r__0.1/a.ts", "start_line": 5, "end_line": 9},
                    {"file": "a.ts", "start_line": 10, "end_line": 12},
                    {"file": "a.ts", "start_line": 20, "end_line": 21},
                    {"file": "/workspace/reproduce.js", "start_line": 1, "end_line": 3}]
            self.assertEqual(CB.gold_blocks(gold, Path(tmp)), ([("a.ts", 5, 12), ("a.ts", 20, 21)], 1))

    def test_score(self):
        blocks = [("a.ts", 5, 12), ("a.ts", 20, 21), ("b.ts", 1, 2)]
        result = {"spans": [("c.ts", 1, 4), ("a.ts", 11, 14)], "tokens": 7, "ms": 1.0, "partial": False}
        got = CB.score(blocks, result)
        self.assertEqual(got["file_recall"], 0.5)
        self.assertEqual(got["block_recall"], 1 / 3)
        self.assertEqual(got["line_recall"], 2 / 12)
        self.assertEqual(got["line_precision"], 2 / 8)
        self.assertEqual(got["ndcg10"], (1 / CB.math.log2(3)) / (1 + 1 / CB.math.log2(3)))

    def test_rg_arm_ranks_files_by_distinct_words_and_stops_at_budget(self):
        matches = [("a.ts", 1, b"a.ts:1:foo", {"foo"}), ("b.ts", 3, b"b.ts:3:foo bar", {"foo", "bar"}),
                   ("a.ts", 2, b"a.ts:2:foo", {"foo"})]
        self.assertEqual(CB.rg_arm(matches, 0.0, 5)["spans"], [("b.ts", 3, 3)])
        self.assertEqual(CB.rg_arm(matches, 0.0, 100)["spans"], [("b.ts", 3, 3), ("a.ts", 1, 1), ("a.ts", 2, 2)])


if __name__ == "__main__":
    unittest.main()
