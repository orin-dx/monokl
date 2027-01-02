---
monokl: minor
---

**Deeply nested Rust modules no longer multiply memory.** `monokl search` and `monokl symbols` on a Rust file of inline modules nested inside each other now use about as much memory as on a flat file of the same size.

- A block kept its own copy of its text, and a module holds the text of every module inside it, so a 4 MiB file nested 168 deep peaked at 1.4 GiB. It now peaks near 215 MB, like a flat file.
- Output is unchanged.

**Breaking:** For library users: `CodeBlock::code` is now a `BlockCode`, which shares the file's text across its blocks, instead of a `String`. It reads as a `&str` through `Deref` and compares equal to strings; build one with `BlockCode::from` a string or `BlockCode::new` over a shared source.
