---
monokl: patch
---

**A search that matches more than 125,000 declarations prints its rows again.** Such a search printed `search: []` with the right `totalCount`, and the help line wrongly suggested `--max-tokens`; it now prints its first page like any other.

- **Why it matters.** Any query matching that many blocks came back empty, whether from one large file or several files in any mix of languages, so a repository could hide every result for a term behind one generated file.
- **Limits.** One page holds at most 125,000 rows, so a larger `--max-results` prints 125,000 and the help line names the `--offset` of the next page, where it used to print an error in place of the table.
