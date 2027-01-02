---
monokl: minor
---

**New `monokl definition` and `monokl refs` commands find a name without a search.** `monokl definition NAME` lists the blocks that declare it and `monokl refs NAME` the lines that use it as an identifier, each with the file, line and the block that holds it.

- An agent that knows the name gets the answer in one small table: `monokl definition useCart src/`, then `monokl extract` on the row it needs.
- Both match by spelling, case included, and say so: they do not resolve imports or aliases, so two unrelated declarations with one name are both listed. `refs` skips comments and strings and lists uses in other blocks before the declaration itself.
- They read only the files whose text holds the name and keep no index. `--tests`, `--no-ignore`, `--language`, `--timeout`, `--max-tokens` and `--offset` work as for `search` and `symbols`.
- A name that is not found fails with `error: not_found` and exit 1, and a `help` line says how many files hold the text and what to try next.

**Breaking:** For library users: `FileAnalysis` has a new public field, `occurrences`, and `RustAnalyzer` is no longer `Copy`.
