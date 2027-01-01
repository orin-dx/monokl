---
monokl: minor
---

**New `monokl symbols` command lists the declarations in files.** Pass one or more files and get each function, class, method, interface, type, struct, trait and impl they declare, with its line range, kind, holder and signature, in one compact table.

- An agent can see what a file holds without reading it: `monokl symbols src/cart.ts src/lib.rs`.
- It lists what `monokl search` would return for those files, in file and line order. A file named twice is listed once.
- `--tests` adds Rust items under `#[cfg(test)]` or `#[test]`. `--max-tokens` (default 20,000) caps a page and `--offset N` prints the next one.
- A directory, a file of another language or one over 4 MiB is skipped and reported in a `help` line. A file that does not exist fails the command (exit 1).
