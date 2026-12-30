---
"monokl": minor
---

**A search with no results now prints `totalCount: 0`.** You see an explicit zero instead of an empty list that might have been dropped.

- The line comes right after `search: []` and before any `help` line.
- The exit code is still 0, and output with rows is unchanged.

**Breaking:** An empty result printed `search: []` followed by the `help` lines. It now prints `search: []`, then `totalCount: 0`, then the `help` lines.

**Action:** If you parse the output of an empty search, accept the extra `totalCount: 0` line, or read it as the result count.
