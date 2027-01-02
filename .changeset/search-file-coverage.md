---
monokl: minor
---

**A search ranks matches in files that hold more of the query's words higher.** The file about the whole question now comes before files that share one word with it, so the files an issue needs rank about 8% higher in the first 10 (nDCG@10 with `--max-tokens 20000`, measured on 332 issue-fixing tasks with human-marked answers).

- **How.** A row's score is multiplied by 1 to 2 by how many of the query's words its file's matching lines hold.
- **Scores and order change.** `relevance` values and row order can change for a query of two or more words; a one-word query keeps its order and `relevance`.
- **Same cost.** The words each file matched are recorded while its lines are searched, so a search reads nothing more.

For library users: `rank::rank_blocks_by_file` and `rank::file_coverage_boosts` are new; `rank::rank_blocks` is unchanged.
