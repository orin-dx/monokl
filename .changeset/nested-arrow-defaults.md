---
monokl: patch
---

**A small file of nested arrow function defaults no longer stalls a search.** A file such as `(a=(a=(a=...` thousands of levels deep, which took seconds and gigabytes of memory to parse, is now reported as degraded and skipped before it is parsed, like a file that nests too deeply.

- **Why it matters.** A 32 KB file in a hostile repository could take 50 s and 3 GiB of one search, and `--timeout` could not stop it.
- **What you see.** The file is listed in a `degraded` hint: `file too costly to parse: nested arrow function defaults (N bytes to read again, over the cap of 1048576)`. Its declarations are not searched.
- **Limits.** Ordinary code is far below the cap. No TypeScript or JavaScript file in the sample repositories we test against comes within a tenth of it.
- For library users: `Degradation` has a new `TooCostly { work, cap }` variant.
