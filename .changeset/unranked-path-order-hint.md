---
"monokl": patch
---

**A search whose rows could not be ranked now says so.** When no row holds a word the ranking scores, a `help` line says the rows are in path order and suggests querying identifier names.

- This happens for a query of only stop words, such as `return`, or of only `regex:` terms. Every row still shows `relevance` 100, because every row ties with the top.
- Ranked searches print no new line.
