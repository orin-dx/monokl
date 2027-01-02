# List available commands
default:
    @just --list

# Install the cargo tools the recipes below use
install-tools:
    cargo install cargo-nextest cargo-llvm-cov cargo-machete cargo-mutants cargo-deny typos-cli zizmor --locked
    rustup component add llvm-tools-preview

# Install the pinned toolchain and the moon-managed git hooks
setup:
    proto install
    moon sync vcs-hooks

# Build the workspace. One `cargo --workspace` invocation, not `moon run :build`: per-crate cargo processes all
# contend for the same target/ lock and serialize.
build:
    cargo build --workspace --locked

build-release:
    cargo build --workspace --release --locked

# Run tests with nextest, plus doctests, which nextest does not run. The default-features pass catches code that only
# builds because --all-features turned something on.
test:
    cargo nextest run --workspace --all-features --locked
    cargo nextest run --workspace --locked
    cargo test --doc --workspace --all-features --locked

# Line coverage; fails below the threshold, which this default owns
coverage threshold="90":
    #!/usr/bin/env bash
    set -euo pipefail
    cargo llvm-cov nextest --workspace --all-features --locked --lcov --output-path lcov.info
    cargo llvm-cov report --summary-only --fail-under-lines "{{ threshold }}"

# Coverage report, opened in the browser
coverage-html:
    cargo llvm-cov nextest --workspace --all-features --locked --html --open

# Format check, clippy with and without default features, and typos, the same as CI's lint job
lint: typos
    cargo fmt --all --check
    cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
    cargo clippy --workspace --all-targets --no-default-features --locked -- -D warnings

# Clippy on the crates moon reports as affected, in one cargo invocation
lint-affected:
    #!/usr/bin/env bash
    set -euo pipefail
    projects=$(moon query projects --affected | jq -r '.projects[].id')
    if [ -z "$projects" ]; then exit 0; fi
    args=()
    for p in $projects; do args+=(-p "$p"); done
    cargo clippy "${args[@]}" --all-targets --all-features --locked -- -D warnings

fmt:
    cargo fmt --all

# Documentation build, with warnings (including broken intra-doc links) as errors
doc-check:
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace --all-features --locked
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace --locked

# Licenses, advisories, bans and sources
deny:
    cargo deny check

# Unused dependencies
machete:
    cargo machete

typos:
    typos

# Callisto config, package discovery and pending changesets, plus the wording rules of CONTRIBUTING.md's "Writing a changeset"; the same gate as CI's Changesets job
changesets:
    callisto status --check --strict
    callisto release --dry-run --format text
    python3 -I scripts/test_check_changesets.py
    python3 -I scripts/check-changesets.py

# Record a pending change for the next release, e.g. `just changeset minor "Add the search command"`
changeset bump summary:
    callisto add --package cargo/monokl:{{ bump }} --summary "{{ summary }}"

# Workflow audit for permission, credential and supply-chain issues
zizmor:
    zizmor --offline --strict-collection .

# Fails when a duplicated fact disagrees with its owner, e.g. the Callisto pin in the workflows against .prototools
check-drift:
    scripts/check-drift.sh
    python3 -I scripts/test_github_repo.py

# Checks a published release is complete and usable, e.g. `just verify-release 0.4.0`. Needs network and gh.
verify-release version:
    scripts/verify-release.sh {{ version }}

# Score search targeting and output size against ripgrep on pinned public repos. Needs network and `rg`; on demand, not part of `just ci`.
rg-compare *args:
    cargo build --release -q
    python3 -I scripts/rg-compare.py {{ args }}

# Bytes, estimated tokens and turns of one `monokl search` against a fixed rg-only agent policy on the rg-compare questions; deterministic, no model. Report only. Needs network and `rg`; on demand.
agent-cost *args:
    cargo build --release -q
    python3 -I scripts/test_agent_cost.py
    python3 -I scripts/agent-cost.py {{ args }}

# File, block and line recall of `monokl search` against ContextBench's gold context on its TypeScript, JavaScript and Rust tasks, with an rg arm under the same token budgets. Report only. Needs network and `rg`; on demand.
contextbench *args:
    cargo build --release -q
    python3 -I scripts/test_contextbench.py
    python3 -I scripts/contextbench.py {{ args }}

# Headless-agent A/B on 30 pinned ContextBench localization tasks: arm A has Read/Grep/Glob, arm B adds Bash limited to `monokl`; file, block and line F1, tokens by cache tier, cost, turns and tool calls. Defaults to the $0 fixture driver (a scripted agent, synthetic tokens). Needs network on first use and `rg`; on demand.
agent-ab *args:
    cargo build --release -q
    python3 -I scripts/test_agent_ab.py
    python3 -I scripts/agent-ab.py --driver fixture {{ args }}

# The same A/B with real `claude -p --bare` sessions. BILLS the Console org of ANTHROPIC_API_KEY, up to max_usd in total, e.g. `just agent-ab-paid 150 --tasks ru-sharkdp__fd-3d14ae47 --runs 1`. On demand, never in CI.
agent-ab-paid max_usd *args:
    cargo build --release -q
    python3 -I scripts/test_agent_ab.py
    python3 -I scripts/agent-ab.py --driver claude --i-understand-this-bills --max-total-usd {{ max_usd }} {{ args }}

# Time and peak memory of `monokl search` against ripgrep on pinned repos and a stress set. Warm cache; needs network and `rg`; on demand.
bench *args:
    cargo build --release -q
    python3 -I scripts/bench.py {{ args }}

# Block span and parent invariants over the harness repositories in target/rg-compare (`just rg-compare` fills it) or the directories in MONOKL_SPAN_CORPUS; skips with a message when neither exists. On demand.
span-invariants:
    cargo test -p monokl --test span_invariants --release -- --ignored --nocapture

# Mutation testing. Slow, so on demand only, not part of `just ci`.
mutants:
    cargo mutants --workspace

# Public API SemVer check against the last published version. Not in `just ci` until a first release exists.
check-api:
    cargo semver-checks check-release

clean:
    moon clean 2>/dev/null || true
    cargo clean

# Run by the moon-managed pre-commit hook
pre-commit:
    cargo fmt --all --check
    typos

# Run by the moon-managed pre-push hook
pre-push: pre-commit lint-affected

# Everything the CI jobs run
ci: lint test doc-check deny machete typos zizmor check-drift changesets coverage
