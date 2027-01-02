---
monokl: minor
---

**A search ranks source files above docs, examples and benchmarks, and files whose path names the query higher.** The files an issue needs rank about 12% higher in the first 10 (nDCG@10 with `--max-tokens 20000`, measured on 332 issue-fixing tasks with human-marked answers).

- **Support directories.** A row in a file under a directory named `docs`, `examples`, `demos`, `benches`, `fixtures`, `scripts`, `sites` or a similar name scores half, while some other file matched. A search whose every match is in such directories keeps its order, and directories above the search root do not count, so `monokl search <query> docs/` is unchanged.
- **Path words.** A row's score is multiplied by 1 to 1.5 by the share of the query's words that its file's path holds, matched the way declared names are (`ext` stands for `extension`).
- **Scores and order change.** `relevance` values and row order can change for any query.

For library users: `rank::file_path_boosts`, `rank::is_support_path` and `rank::SUPPORT_DIRS` are new.
