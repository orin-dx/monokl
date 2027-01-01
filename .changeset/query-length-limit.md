---
monokl: patch
---

**A query longer than 4096 bytes now fails at once with a clear error instead of using hundreds of megabytes.** `monokl search` exits 1 with `query_too_long` and a hint naming the length and the limit.

- **Why it matters.** A 1 MB query, such as text pasted from a file, took 794 MiB and over a second before searching anything.
- **Shorter error text.** A regex error no longer repeats a long pattern in full: each line of its cause is cut to 256 characters, and a hint says how much was cut. The line naming the fault is kept.
- **Limits.** Ordinary queries are far below it: 64 terms of 63 characters each still fit.
- For library users: `MonoklError` has a new `QueryTooLong { bytes, limit }` variant, and `pipeline::MAX_QUERY_BYTES` is public.
