---
monokl: minor
---

**`monokl search` holds less in memory while it ranks.** Each matching block now keeps only the counts ranking reads, not a copy of its words, and a regex-only query skips splitting blocks into words at all. Results are unchanged.

**Breaking:** For library users: `rank::rank_blocks` and `rank::score` take a `rank::DocStats` (token count and per-term counts) in place of a token list, and `rank::tokenize_block` is replaced by `rank::block_stats(block, query_terms)`.
