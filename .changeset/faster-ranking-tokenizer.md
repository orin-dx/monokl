---
monokl: patch
---

**`monokl search` is faster on large repositories.** Ranking splits code into words with less work, so a search with many matching blocks does about 20% less work (measured on a `return` search in the TypeScript compiler and zod repositories). Results are unchanged.
