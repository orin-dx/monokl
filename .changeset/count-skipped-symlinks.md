---
monokl: patch
---

**Symlinks a search skips are now counted in the output.** Symlinks are still not followed, but they no longer vanish without a word.

- **What you see.** One `help` line, such as `2 symlinks skipped: not followed`, for links to files, to directories and to nothing alike.
- **Limits.** Only links the search reaches count: one inside a directory the search skips, such as an ignored or hidden one, is not. A search path that is itself a symlink is still followed.

For library users: `TextSearchResult` has a new field, `symlinks`.
