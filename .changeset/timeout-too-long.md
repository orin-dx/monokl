---
monokl: patch
---

**`monokl search --timeout 1e19` no longer crashes.** A `--timeout` too long to count down now means no limit, the same as `0`, instead of exiting with a panic and code 101.

- **A crash became a normal search.** The search runs to completion and exits 0.
- **Nothing to change.** Every other `--timeout` value, and every usage error for a value that is not a number of seconds, behaves as before.
