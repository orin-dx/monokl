---
monokl: patch
---

**A search that cannot stop at its `--timeout` is now ended 5 s later.** Before, a file that took minutes to parse, or a file that blocked when opened, kept `monokl search` running past any timeout.

- **What you see.** The output has no rows and one hint, `partial result: 30 s timeout expired and the search was still running 5 s later, so it was stopped ...`, and the exit code is 0, as for any expired search.
- **When it happens.** Only when the search is still busy 5 s after its timeout. A search that stops in time prints its partial result as before, and `--timeout 0` still means no limit.
- For library users: `cli::run_process` runs the binary with this stop; `cli::run` does not stop the process.
