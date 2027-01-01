---
monokl: minor
---

**`monokl` now needs Rust 1.98 to build from source.** Building with Rust 1.96 or 1.97 now stops at the first step with a clear version error. Prebuilt binaries and the npm package are not affected.

- **Why.** The next parser upgrades need Rust 1.98, so the build floor moves first.
- **How to adopt it.** Run `rustup update stable`, then `cargo install monokl` again.

**Breaking:** The minimum supported Rust version (`rust-version`) was 1.96 and is now 1.98. Rust 1.96 and 1.97 can no longer build `monokl`.

**Action:** Update the toolchain with `rustup update stable`. For library users: set your own `rust-version` to 1.98 or higher.
