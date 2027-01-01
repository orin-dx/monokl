---
monokl: minor
---

**New `monokl extract` command prints the whole source of one block.** Name a function, class, method or type by `FILE:NAME`, or point at a line with `FILE:LINE`, and read just that block instead of the whole file.

- An agent reads the function a search row pointed at: `monokl extract src/cart.ts:totalPrice src/lib.rs:42`.
- A name several blocks declare, such as a Rust struct and its `impl`, prints each; a line prints the innermost block that holds it. Test code is included.
- `--max-tokens` (default 20,000) caps a page and `--offset N` prints the next one. A block is never cut.
- A name or line that matches no block, or a missing file, fails the command with `error: not_found` and exit 1. A directory, a file of another language or one over 4 MiB is skipped and reported in a `help` line.
