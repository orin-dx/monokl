---
monokl: patch
---

**A source file replaced by a FIFO or a symlink while a search runs no longer hangs it or is read through.** Search now opens a file only if it is still a regular file, without waiting on it and without following a symlink put in its place.

- **Why it matters.** A build or hook rewriting files during a search could swap in a FIFO, which left `monokl search` waiting forever, or a symlink to a file outside the directory.
- **What you see.** Such a file is listed as skipped (`file could not be read`), and the rest of the search finishes as usual.
