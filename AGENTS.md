# monokl

AST-aware code search for TypeScript, JavaScript and Rust, built for coding agents. Part of [Orin DX](https://orin-dx.com) (github.com/orin-dx). Agent-facing output goes through [michi](https://github.com/orin-dx/michi) (`michi-core` on crates.io); don't hand-roll TOON lists, structured errors or hints that michi provides.

Vendor-neutral guidance. [CLAUDE.md](CLAUDE.md) adds Claude Code specifics.

## Read first

1. [`docs/spec/README.md`](docs/spec/README.md): which spec file covers what. The spec is the reconstruction source for unbuilt modules.
2. [`docs/architecture/README.md`](docs/architecture/README.md): which topic doc to read for the area you're changing.
3. [`docs/adr/README.md`](docs/adr/README.md) and [`docs/spec/05-research-and-decisions.md`](docs/spec/05-research-and-decisions.md): decisions already made. If something looks inconsistent, check here before "fixing" it.
4. [PRINCIPLES.md](PRINCIPLES.md): non-goals. No embedding reranker, no persistent trigram index, no tree-sitter TS/JS parser.

## Commands

```bash
just setup      # proto toolchain + moon git hooks
just ci         # everything CI runs
just test       # nextest + doctests
just lint       # fmt check + clippy, all features and no default features
```

Run one cargo command at a time; parallel cargo processes serialize on the `target/` lock. Never `git checkout Cargo.lock`.

## Current state

One crate, `crates/monokl`, with the error types, core data types, query language, text search, ranking, the TypeScript and Rust analyzers (parse and extract), the search pipeline, and the `search`, `symbols`, `extract` and `count-tokens` commands. Modules are declared in `lib.rs` as they are implemented, not ahead of time, and a dependency is listed only once code uses it. Work is tracked as Entire trails in the orin-dx project (`entire trail list --project gh/orin-dx`).

## Non-negotiables

Each rule ends with what holds it: `[lint]` the workspace lint table or CI, `[type]` the shape of the types, `[convention]` review only. Treat a `[convention]` rule as the most likely to have drifted and check it when you touch the area.

- No `unwrap()`/`expect()`/`panic!()`/`unreachable!()`/`unimplemented!()` outside `#[cfg(test)]`. `[lint]`
- One `thiserror` error enum, `MonoklError`. Compose failure modes with `#[from]`/`#[source]`; no `String`-message variant when a structured one is possible. File I/O failures are `FileIoError` ([ADR 0001](docs/adr/0001-file-io-error-lives-in-monokl.md)), and a value type may own its parse error. `[convention]`
- `LanguageAnalyzer` implementations return fully owned data. No arena-borrowed AST node or parser-allocator lifetime in any field of `FileAnalysis`. `[type]`
- `camino::Utf8Path`/`Utf8PathBuf` wherever a path appears, except where the path may not be UTF-8 (`MonoklError::NonUtf8Path` holds a `PathBuf`). `[convention]`
- `FxHashMap`/`FxHashSet` for internal hot-path maps; `BTreeMap` for anything serialized, because output order must be deterministic. `[convention]`
- Core result types are not `Serialize`; wire shapes live in the output layer. See [`08-library-session-api.md`](docs/spec/08-library-session-api.md#9-plumbing-and-porcelain-two-crates). `[convention]`
- No caps or pre-rendered truncation strings in core. Counts only (`items_returned`/`items_total`); the output layer renders the marker. `[convention]`
- `unsafe_code` is denied workspace-wide. `[lint]`

## Rust style

Skills in [`.agents/skills/`](.agents/skills/) hold the detail: `rust-style` (control flow, matching, naming), `rust-types` (public type checklist, "wire or don't define"), `rustdoc` (doc comment format), `adr`.

- `pub(crate)` for implementation modules; `pub` only for the consumer API. Every module is `pub` today because the library API is not designed yet, so none of it is stable before 1.0. `[convention]`
- No wildcard `_` arm on enums this crate owns; a compile error on a new variant is the point. Clippy cannot scope this lint to owned enums, so it is not enabled. `[convention]`
- Code never cites spec, criterion or plan IDs (`SPEC-001`, `AC-007`, `T-009`). Specs change; the code says what it guarantees in its own words, and tests name the behavior they prove. `[convention]`

## Testing

- `cargo nextest` plus `cargo test --doc`. `insta` for snapshots: accept a snapshot change only after confirming the new output is correct, not just different.
- Assert content, not presence: `assert_eq!` on the exact value over `contains`/`is_some`.
- Sibling-path parity: a function that mirrors an already-tested one gets a test asserting the same contract.
- CI gates line coverage; the threshold is the `coverage` recipe's default in the justfile.

## Plugins

Start work with `/wisp:work`, or a mode directly: `/wisp:explore`, `/wisp:spike`, `/wisp:fix`, `/wisp:build`, `/wisp:check`, `/wisp:ship`. State the tier, the brief and the evidence bar first; end with the evidence and a `Not verified:` list.

Packs: rust-house

Changesets follow the convention in `CONTRIBUTING.md` ("Writing a changeset").

Pull requests are opened by Entire from the branch's trail: push the branch and create or link its trail (`entire trail create`). Do not open the PR with `gh`.

## Fixing bugs

Look for structurally identical siblings and fix them in the same change. If one is deliberately left, say where and why.

A change is done when:

- CI has passed on the PR. Until it has run, say it is pending.
- Docs, comments, tests and dead code that described the old behavior are updated or removed.
- A test guards the change and fails without it.
- Nothing is skipped, dropped or defaulted without a count or a message.
- Claims in the PR, docs and comments hold for the current code. Anything taken from another agent or an earlier run is rechecked or marked unverified.

## Facts a reviewer should know

- Supported platforms are macOS and Linux. There is no Windows target.
- The crate is pre-1.0: a minor bump may break the public API. The changeset's bump says which.
- A release happens when the Callisto release PR merges. `Cargo.toml` can be ahead of what is published, so check crates.io or `just verify-release <version>` before calling something released.
- Designs in `docs/spec/` and `docs/architecture/` are plans unless the code has them. `README.md` describes what works today.

When the spec itself is wrong, fix the claim in the spec file in place; the commit says why. A decision with a credible alternative that is expensive to reverse gets an ADR. Measurements, checks run and harness diffs go in the PR description. [`05-research-and-decisions.md`](docs/spec/05-research-and-decisions.md) is closed history: add no entries to it, because every PR appending to one file conflicts with every other open PR.

## Writing and commits

- Succinct: short sentences, bullets, tables. No backstory, hedging or filler. Banned words are in [`docs/adr/README.md`](docs/adr/README.md).
- Never hard-wrap Markdown, commit messages or PR descriptions.
- Comments explain only the non-obvious why, carry no history (the commit records it), and fill to 120 columns.
- Commits: Conventional Commits, imperative subject, at most one or two sentences of why. Skip the body when the subject says it all.

<!-- entire-agent:begin -->
Read .entire/agent-guide.md for this repository's workflow, source inspection, and verification guidance.
@.entire/agent-guide.md
<!-- entire-agent:end -->
