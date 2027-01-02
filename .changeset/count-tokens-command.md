---
monokl: minor
---

**New `monokl count-tokens` command estimates what reading files would cost.** It counts one token per three bytes, the same estimate `--max-tokens` uses, so an agent can check a file's size against its budget before reading it.

- Pass files (`monokl count-tokens src/a.ts src/b.rs`) for one row each and a `totalTokens` line, or `--stdin` to count piped text.
- Files are counted by size and never read. A directory or other non-regular file is skipped and reported; a missing file fails with `error: not_found` and exit 1.
