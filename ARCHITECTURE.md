# Architecture

How `monokl search`, `monokl symbols`, `monokl extract` and `monokl count-tokens` are built today, then what is planned. Parts marked "planned" are not in the code. For the full designs, see [`docs/spec/`](docs/spec/README.md); for one subsystem, see [`docs/architecture/`](docs/architecture/README.md).

## Analyze once

Every file is parsed once, by a `LanguageAnalyzer`:

```
file text → LanguageAnalyzer::analyze() → FileAnalysis (owned: code blocks, test blocks, parse-error flag, degradation)
```

`FileAnalysis` never borrows from the parser's arena. Everything in it is owned data, so it can be shared across threads via `Arc` and outlive the parse call. This is a hard rule, not a style preference. An `AnalyzerRegistry` gives each file to the first analyzer that claims it. TypeScript and JavaScript use OXC, Rust uses `ra_ap_syntax`.

## The search pipeline

`monokl search` runs these stages. Each does less work on fewer candidates than the one before.

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'lineColor': '#64748b', 'edgeLabelBackground': '#f8fafc', 'fontFamily': 'ui-sans-serif, system-ui, sans-serif'}}}%%
flowchart TB
    S1["1 · Parse the query<br/>+required / -excluded / bare-optional / #quot;phrase#quot; / regex:pattern"]
    S2["2 · Canonicalize the search root"]
    S3["3 · Text search<br/>grep-searcher, the crate ripgrep is built on, over the sorted file walk; keeps the text of small matching files, 16 MiB in all, so each file is opened once; stops at the timeout"]
    S4["4 · Boolean evaluation<br/>drop files missing a required term or containing an excluded one"]
    S5["5 · Block retrieval<br/>analyze survivors, keep only blocks overlapping a matched line"]
    S6["6 · BM25 rank — K1=1.5, B=0.5<br/>x node-type boost (functions over modules, an impl below the type it wraps)<br/>x name-match boost (query words in the declared name; a name token stands for a longer query term it starts with)"]
    S7["7 · Dedup<br/>drop blocks sharing &gt;50% of their bytes with a higher-ranked block in the same file"]
    S8["8 · Budget<br/>relevance cut (--min-score), --offset, --max-results and --max-tokens; each row gets a relevance percent of the top row; a help line says how many were cut and which flag brings them back"]

    S1 --> S2 --> S3 --> S4 --> S5 --> S6 --> S7 --> S8

    style S1 fill:#dbeafe,stroke:#2563eb,color:#1e3a8a
    style S2 fill:#dbeafe,stroke:#2563eb,color:#1e3a8a
    style S3 fill:#e0e7ff,stroke:#4338ca,color:#312e81
    style S4 fill:#e0e7ff,stroke:#4338ca,color:#312e81
    style S5 fill:#ede9fe,stroke:#7c3aed,color:#4c1d95
    style S6 fill:#d1fae5,stroke:#059669,color:#064e3b
    style S7 fill:#d1fae5,stroke:#059669,color:#064e3b
    style S8 fill:#fed7aa,stroke:#ea580c,color:#7c2d12
```

`monokl symbols` reuses the first half: it canonicalizes and deduplicates the files it is given, analyzes each one an analyzer owns on the parse threads, and lists every block that declares a name, in path and start order. Its analyzers are built with `every_declaration`, so they also extract the named declarations search leaves inside the block that holds them (short and bodiless members, data properties, associated items, what a namespace declares); search's analyzers are built with `new` and extract what they always did. The agent layer caps the printed rows by `--max-tokens` and pages them with `--offset`.

`monokl extract` does the same for the files its `FILE:NAME` or `FILE:LINE` targets name, one file at a time, and returns the blocks, test code included, that declare the name or are the innermost to hold the line, each with the exact text of its span. A target that names no block of a cleanly parsed file is a `BlockNotFound` error. The agent layer pages whole blocks by `--max-tokens` and never cuts a `code` cell. `monokl count-tokens` is agent layer only: it applies the budget's estimate, one token per three bytes, to each file's size or to standard input.

Stages 1 to 7 are core and cap nothing. Stage 8 and the output format live in the agent layer ([ADR 0003](docs/adr/0003-single-crate-with-core-and-agent-modules.md)), which prints through [michi](https://github.com/orin-dx/michi). Search holds no state between runs ([ADR 0004](docs/adr/0004-search-stays-stateless-and-every-stage-has-a-stated-bound.md)). Each stage has a stated bound: file size, line length, nesting, file count and time. See [Limits](README.md#limits).

## Planned

Nothing below is built. Each is a design in `docs/spec/`.

- **Cache.** An in-memory and disk cache of per-file analyses, keyed by content hash. Search is stateless today, and the design is in [cache-architecture.md](docs/architecture/cache-architecture.md).
- **Workspace index.** A `WorkspaceEnricher` layer would fold per-file analyses into an import graph and a symbol index without re-parsing. It needs the dependency and symbol output that was deleted because no command read it.
- **More commands.** `dependents`, and binding-resolved `refs` and `definition`, which the index would serve. `symbols` and `extract` are built without one: they analyze the files they are given. `refs` and `definition` are built name-matched without one: the text search finds the files that hold the name and only those are analyzed.
- **Library session API.** A `Workspace` opened once, with snapshots and provenance, for embedders. See [`08-library-session-api.md`](docs/spec/08-library-session-api.md).
- **Per-operation precision.** A `CapabilityPrecision` level per analyzer operation, once a command needs to gate on it.
- **More languages.** Python, Go and Java. The registry takes a new analyzer without changing the pipeline.
- **Daemon and session mode.** See [daemon-lifetimes.md](docs/architecture/daemon-lifetimes.md).

## What's explicitly out of scope

Full list and rationale in [PRINCIPLES.md](PRINCIPLES.md#non-goals). Briefly:

- No persistent search index.
- No embedding-based retrieval by default.
- No stemming.
- No in-memory trigram index.
- No tree-sitter for TypeScript or JavaScript.
- No full [Salsa](https://github.com/salsa-rs/salsa) incremental framework. An open investigation, not ruled out.
