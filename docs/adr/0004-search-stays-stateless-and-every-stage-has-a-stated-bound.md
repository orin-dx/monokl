# 4. Search stays stateless and every stage has a stated bound

**Status:** Accepted **Date:** 2026-11-10

## Context

Performance problems kept recurring in different forms:

- The tokenizer vocabulary cost 50 ms on every search with a match. A byte estimate replaced it.
- Dedup was quadratic: 30 ms of 51 ms on broad queries. It is now indexed per file.
- The parallel search kept every file's hits past the file ceiling, so memory was unbounded. It now folds ordered, bounded batches.
- The per-file parse thread sizes its stack by input: 8 MiB + 4 KiB per source byte, capped at 1 GiB for TypeScript and 4 GiB for Rust. Very large generated files return nothing, and a failed reservation degrades output by host.
- `ra_ap_syntax` is quadratic in nesting depth. On a 100 KB file, 20k nested parentheses take 1.06 s and 50k take 4.2 s.
- Nothing has a deadline.
- Memory is bounded by file count, not bytes. 40 files of 5 MB reached 213 MB RSS. One 300 MB line reached 736 MB.
- Text search read every file under the directory, including non-source files, and dropped them afterwards. A path-restricted search over 54,009 files (18,171 of them source) took 2,179 ms against rg's 184 ms. A PR that filters by language before reading fixed it.

Each fix was local. The class of problem was not addressed: a stage whose cost depends on an input property nobody bounded.

## Decision

Search stays stateless: no persistent index, no on-disk cache, no daemon, for now.

Every stage states its bound in its doc comment. Work and memory are bounded by output or by bytes, not by input surprises:

1. No thread stack is sized by input. Parse on a fixed-size stack and reject deep nesting with an O(n) pre-scan.
2. Check file size before reading, and cap hit text length.
3. A global `--timeout` stops analysis early and reports what it skipped in a diagnostic.
4. No step is super-linear in match count. A scaling test in CI counts the work (comparisons, reads, filter calls) at two input sizes and asserts the ratio. No test asserts elapsed time: it passes on an idle machine and fails under load.
5. Results are deterministic regardless of thread timing: fold in walk order.
6. A file no analyzer owns is never opened.
7. A search starts threads only for work it has. The parse threads (256 MiB stack each) are started when there is a file to analyze and number `min(CPUs, files to analyze)`: none for no files. A thread count is not looked up before there is work, because asking rayon for it starts its shared pool.

## Consequences

Rule 1 is done. Every parse runs on one 256 MiB stack, and a file whose nesting could pass it is rejected by a linear scan before it is parsed (`TooDeep`). Depth bounds the stack but not the work: the TypeScript parser reads a `(` that may be arrow parameters twice, so nested defaults (`(a=(a=...`) cost time and memory quadratic in their depth, 750 MiB at 4,000 levels. The same scan sums what such parentheses make the parser read again and rejects a file over 1 MiB of it (`TooCostly`); the most in the harness repositories is 85 KB. Size is capped by measured parse time and memory (4 MiB), not by the stack.

Rules 2 to 4 are done:

- Rule 2: a file over 4 MiB (the analyzers' parse cap) is checked on its open handle and never read, and is reported as one grouped `over 4 MiB` line. A matching line is kept to 4,096 bytes and the cut lines are counted in a warning. 40 files of 5 MB went from 479 MB to 5 MB of RSS, and one 300 MB line from 752 MB to 5 MB.
- Rule 2, the kept text: text search reads a matching file of at most 256 KiB whole and hands analysis those bytes, so the file is opened once. Extra memory is at most 16 MiB of kept text over all files, however many match, plus 256 KiB for each search thread's file in flight. The budget is charged the capacity of each kept buffer, not its length, and a buffer is read to the size the file had when it was opened and cut to what a shrunk file gave, so a file that changes during the search cannot make kept memory pass it. Text past the budget is dropped and its file opened again by analysis, so the budget changes cost, never output. The 16 MiB is under one analysis thread's bound for a single file (about 150 MB), which stays the bound on peak memory.
- Rule 3: `--timeout <SECONDS>` (default 30, `0` for none) is checked between files in text search and between batches in analysis. Each stage finishes its first batch, and an expired search reports `partial result: ... expired after searching|analyzing N of M files`. Work inside a dependency (a parse, an ignore file being compiled, an open that blocks) cannot check the deadline, so the binary also starts a thread that ends the process 5 s after it (`HARD_STOP_GRACE`) with no rows, a `partial result` warning and exit 0. Ending the process is the only way to stop a third-party parser, and a run that answers one query loses nothing by it; the library's `cli::run` has no such thread.
- Rule 4: unit tests next to each stage count work. Dedup (three layouts) and ranking count the pairs compared and assert that 4 times the blocks costs at most 5 (dedup) or 6 (ranking) times as many; a quadratic step costs 16. Text search asserts that the file filter is asked once per file, and a whole search that each matching file is opened once, for text search and analysis together, at two sizes. The failed-lookahead budget of the nesting scan is shown by a scan that only that budget can end.
- Rule 5 is what the ordered batch fold already does.
- Rule 6 holds: text search asks the language filter before it reads a file, once per file.
- Rule 7 holds for the parse threads, which a search starts once and no wider than its files, and for rayon's shared pool, which text search, ranking and the thread count read touch only when there is something to search or rank. Text search and ranking still use all of that pool for one file: it is shared, started once per process with default stacks, and not sized per search.

The trade-off: a stateless search pays the cold cost on every run, and the bounds reject or skip some inputs (deeply nested or oversized files) that analysis would otherwise attempt. Each skip is reported, not silent.

## Alternatives considered

- **Two-phase search.** Score files cheaply from hit counts and path, then analyze only the top 100. Prototyped and rejected. Across 181 queries on three repos, the top-50 rows changed for 20, including rank 1 (`type`, `default`), and 11 changed inside the top 10. On the TypeScript repository, 4 of 30 queries changed at rank 1. Speedups were 1.25x, 0.88x, 0.91x, 1.04x and 1.7x on the 20,000-file set, because text search and the walk dominate (rg alone takes 364 ms there). A safe stopping bound is not cheap to compute: BM25 statistics and the name bonus depend on the whole analyzed set.
- **On-disk analysis cache keyed by content hash.** It helps only warm repeats, and a fresh checkout is cold. It adds writes, invalidation and read-only sandbox problems. Revisit only if warm repeat latency becomes the measured complaint.
- **Long-lived daemon.** A later step, not needed for current numbers. On main, medians on zod and axios are within a few ms of rg, except zod broad queries at 27.7 ms against 18.4 ms, which print 12 KB against rg's 864 KB.
