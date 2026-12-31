---
monokl: patch
---

**`monokl search` is faster on large repositories.** Text search no longer does extra work on every line that does not match, so a search with few matches does about 15% less work on the TypeScript compiler repository (measured on a search with no match). Results are unchanged, including in files with Windows line endings.
