---
monokl: minor
---

**New `monokl symbols` command lists the declarations in files.** Pass one or more files and get each function, class, method, interface, type, struct, trait and impl they declare, with its line range, kind, holder and signature, in one compact table.

- An agent can see what a file holds without reading it: `monokl symbols src/cart.ts src/lib.rs`.
- It lists every named member too, short methods, fields and associated constants included, and what a namespace or nested module declares, in file and line order. A file named twice is listed once.
- `--tests` adds Rust items under `#[cfg(test)]` or `#[test]`. `--max-tokens` (default 20,000) caps a page and `--offset N` prints the next one.
- A directory, a file of another language or one over 4 MiB is skipped and reported in a `help` line. A file that does not exist fails the command (exit 1).

**Breaking:** For library users: `TsAnalyzer` and `RustAnalyzer` are no longer unit structs, so build them with `new()`, or with `every_declaration()` for the analyzers `monokl symbols` lists with.
