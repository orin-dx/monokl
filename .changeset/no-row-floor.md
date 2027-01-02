---
monokl: minor
---

**A search prints only the rows that reach the relevance cut.** A default `monokl search` answer is about 19% smaller in total (measured on 222 sample questions), with the same answers in it.

- **What changed.** Rows below `relevance` 30 are no longer printed to fill the first eight places. The top row is always printed, so a search that matches shows at least one row.
- **Getting them back.** The `help` line still counts the rows below the cut, and `--min-score 0` prints them.

**Breaking:** A search whose later rows scored below 30% of the top row printed up to eight rows and now prints only those at or above the cut. For library users: `budget::MIN_ROWS` is now 1.
