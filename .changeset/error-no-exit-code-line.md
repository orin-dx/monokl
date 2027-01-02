---
monokl: minor
---

**An error on stderr no longer ends with an `exit_code: 1` line.** The line was always 1 and said nothing the `error:` line and the process exit status did not, so every error block is one line shorter.

- **What you see.** `error`, `message`, then `causes` and `help` when there are any. The process still exits 1 on an error and 2 on a bad command line.

**Breaking:** An error block ended with `exit_code: 1` and now has no such line.

**Action:** Read the exit status from the process, not from the text, and update anything that matches the exact error text.
