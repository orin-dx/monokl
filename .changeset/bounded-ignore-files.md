---
monokl: patch
---

**A hostile `.gitignore` or `.ignore` no longer hangs a search, and a source file skipped as binary is now counted.** A directory whose ignore file is not a regular file or is over 64 KiB is skipped and reported, and the search finishes.

- **Why it matters.** A FIFO named `.gitignore` left `monokl search` waiting forever, and a 2 MB `.gitignore` took over 30 seconds and 1.6 GiB of memory. A `.ts` or `.rs` file with one NUL byte used to vanish from the results without a word.
- **What you see.** The ignore file is listed as skipped (`file could not be read`). When it sits in the search directory or above it, nothing is searched. Source files skipped as binary get one line, such as `2 source files skipped: binary (holds a NUL byte)`. Other binary files, such as images, are still skipped quietly.
- **Limits.** Real ignore files are a few KiB, so 64 KiB leaves wide room. A symlinked ignore file is skipped the same way.

For library users: `TextSearchResult` has a new field, `binary_sources`.
