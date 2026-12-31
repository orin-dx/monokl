---
monokl: patch
---

**`monokl search` is faster on large repositories.** A search that skips tests no longer lists the contents of `test/`, `tests/`, `__tests__/` and `spec/` directories, so it does about 70% less work on the TypeScript compiler repository (measured on a name search). Results are unchanged.

- A directory inside a skipped test directory that cannot be read is no longer listed as unreadable, the same as a test file. `--tests` reports it as before.
