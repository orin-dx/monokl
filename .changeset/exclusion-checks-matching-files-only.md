---
monokl: patch
---

**A query with a `-term` no longer searches the whole tree a second time.** The excluded terms are checked only in the files that match the rest of the query, so the result is the same and the extra work is a small fraction of what it was.

- A file that matches only an excluded term is no longer opened twice, and is not reported again if it became unreadable in between.
- When a `--timeout` stops the search during the check, a matching file not yet checked is left out instead of kept.
