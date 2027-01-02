---
monokl: patch
---

**Rust items wrapped in a macro call are found.** `monokl definition spawn` in tokio now lists the `spawn` declared inside `cfg_rt! { ... }`, and `search`, `symbols`, `extract` and `refs` see such items too.

- **What counts.** An item-position macro call whose body parses as items on its own, such as `cfg_rt! { pub fn spawn() {} }`, `pin_project! { struct ... }` or `thread_local! { static ... }`, inside an `impl` too. Its items are listed as if the call were not there, with exact lines.
- **Limits.** A body that is not plain Rust items (`lazy_static!`'s `static ref`, `bitflags!`) stays one block for the whole call, as before, and `macro_rules!` bodies are not read.
