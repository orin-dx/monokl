# Core Types — Semantic Model

Source: `docs/spec/01-core-architecture.md` §4 ("types.rs — all public types verbatim"). `crates/monokl/src/types.rs`
implements the part of it that search reads. This file states what `types.rs` contains.

None of these types derives `Serialize` or `Deserialize`: wire shapes belong to the output layer. A type with no
caller is not defined (see the decision-log entry "Removed public types nothing builds or consumes" in
`05-research-and-decisions.md`), so the spec's `SearchOptions`, `SearchLimits`, `DependentsResult`,
`TsconfigMode`, `WorkspaceOptions` and `ExtractRequest` are not in `types.rs` until a command uses them.

## CodeBlock / RankedBlock / ParentContext

```rust
pub struct CodeBlock {
    pub file: Utf8PathBuf,
    pub line_start: usize,
    pub line_end: usize,
    pub node_kind: SymbolKind,
    pub span: Range<usize>,
    pub parent_index: Option<usize>,
    pub name: Option<String>,
    pub code: BlockCode,
    pub symbol_signature: Option<String>,
    pub signature_span: Option<Range<usize>>,
    pub where_start: Option<usize>,
    pub matched_lines: Vec<usize>,
    pub parent: Option<ParentContext>,
}

pub struct RankedBlock {
    pub block: CodeBlock,
    pub final_score: f64,
    pub rank: usize,
}

pub struct ParentContext { pub kind: SymbolKind, pub name: String }
```

`RankedBlock` nests its `CodeBlock`; the output layer picks the columns it prints.
`CodeBlock.name` is the identifier the block declares, read from the syntax tree by the analyzer (`Trait for Target` for a trait `impl`); it is `None` for a re-export, an anonymous default export, a destructuring declaration, a macro call and an `extern` block. Ranking reads it for the name boost, and nothing prints it.
`CodeBlock.span` is the byte range of the analyzed source the block covers, so `source[span] == code`. The analyzer receives the file's lossy UTF-8 decoding, so offsets match the file's own bytes only until the first invalid sequence. `CodeBlock.parent_index` is the position of the enclosing block in `FileAnalysis::blocks` followed by `FileAnalysis::test_blocks`; it is `Some` exactly when `parent` is, and the parent is earlier in that order and its span contains the block's. A Rust test member of a non-test `impl` therefore points from `test_blocks` into `blocks`. Hit ownership reads both (`pipeline`, [ADR 0005](../adr/0005-hits-and-blocks-are-identified-by-byte-spans-and-blocks-form-a-tree.md) step 2) and dedup reads `span` (step 3).
`CodeBlock.code` is a `BlockCode`: `source[span]` as a range of one `Arc<str>` of the analyzed source that every block of the file shares, read as a `&str` through `Deref`. A block holds the text of every block nested in it, so a copy per block would cost the file's length once per level of nesting (an inline `mod` holding another, to the nesting cap); shared, a file's blocks hold its text once, and a search result or symbol keeps that text alive while it lives.
`CodeBlock.signature_span` is the byte range of the declaration's head, of which `symbol_signature` is the one-line form: it starts at the first byte after any decorators, attributes and doc comments (so `export` and `pub` are inside it) and ends after the `{` that opens a block body, after the `}` of a body with nothing in it, at the start of an expression body or an initializer, or at the end of a declaration with no body. It is `Some` exactly when `symbol_signature` is and lies inside `span`. The snippet leaves out a matched line whose text lies inside it, apart from the lines of a Rust where clause (see `query-and-ranking.md`). `CodeBlock.where_start` is the offset of the `where` keyword of a Rust declaration's where clause, read from the syntax tree's `WHERE_CLAUSE` node; it lies inside `signature_span`, and it is `None` without a where clause and for TypeScript and JavaScript.
`CodeBlock.parent` is the enclosing class or object literal of a member block and `None` for a top-level block; the analyzer sets it, and the agent output prints it as the `parent` column (`<kind> <name>`).
`final_score` is the only score `RankedBlock` carries, and `SearchResponse::top_score` is the best of them over the whole ranking, which the output layer divides by to print `relevance`; see `query-and-ranking.md` for the ranking algorithm itself, not covered here.

## `Language`

One enum names the languages monokl searches, and `analysis/lang.rs` holds every file fact about them:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[non_exhaustive]
pub enum Language { TypeScript, JavaScript, Rust }
```

- `Language::of(path)` is the language of a file, `None` for an unsearched extension and for `.d.ts`, `.d.mts` and `.d.cts`.
- `Language::rules()` has the extensions, the excluded suffixes and the test-file names; `is_test_path` adds the test directories.
- The CLI's `--language` flag, the `--language` filter in the pipeline, `LanguageAnalyzer::supports` and `languages`, text search's test-file skip and the rg-compare and bench scripts (through the hidden `monokl language-rules`) all read these rules. Add an extension in `lang.rs` only.
- `LanguageAnalyzer::languages` is a slice because one analyzer can own several languages: `TsAnalyzer` owns `TypeScript` and `JavaScript`.
- A variant exists when a language has an analyzer. `Python` was removed because nothing handled it: `--language python` is a usage error (exit 2) that lists the valid values.

## Diagnostic / DiagnosticKind

```rust
pub struct Diagnostic { pub kind: DiagnosticKind, pub path: Option<Utf8PathBuf>, pub message: String }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticKind { Degraded, Skipped, Warning, LossyRead }
```

Every result type (`SearchResponse`, `SymbolsResult`) carries a `diagnostics: Vec<Diagnostic>` field. Per the
edge-case audit, **population of that field is inconsistently specified** — do not assume every
degradation path pushes a `Diagnostic`. Confirmed gaps: `dependents` drops unanalyzable files
with only a `tracing::warn!`, never a `Diagnostic` (07-edge-cases..., Part 1 finding #1); most
Part 2 commands declare the field but never describe it being populated (Part 2 finding #3).
When implementing a command that can degrade, check that command's own spec text for whether
`diagnostics` is actually supposed to be pushed to — don't infer it from the field's existence.

## Minor types (one line each)

- `SymbolKind` — universal (`Function, Method, Constructor, Class, Struct, Enum, Interface, TypeAlias, Property, Field, Variable, Module`) + Rust-only (`Impl, Macro`) + `Other` catch-all. `Copy`.
- `SearchResponse { results: Vec<RankedBlock>, top_score, total_blocks_before_truncation, blocks_cut_by_relevance, offset, truncated, diagnostics }` — top-level `search` command output. Counts and the top score only: the output layer words the truncation hint and prints `relevance` from `top_score`. `blocks_cut_by_relevance` is how many of the blocks left out the relevance cut dropped; the row and token caps dropped the rest, so the hint names the flag that lifts each.
- `SymbolsResult { symbols: Vec<CodeBlock>, diagnostics }` — the `symbols` command's result: every block of the files asked for whose `name` is `Some`, as analyzers built with `every_declaration` extract them, in path order and then by `span.start`, a holder before its members. It reuses `CodeBlock` instead of the spec's `SymbolEntry`, which stays deleted; uncapped, and the output layer pages it.
- `ExtractResult { blocks: Vec<CodeBlock>, diagnostics }` — the `extract` command's result: each block a target names, once, in path order and then by `span.start`; uncapped, and the output layer pages whole blocks. `BlockTarget` is `Name(String)` or `Line(NonZeroUsize)`, so line 0 cannot be asked for.
- `LineHit { line_number, text, match_starts }` — internal grep-hit representation only. `match_starts` holds the offsets in `text` (the lossy-decoded line) at which a match starts, as ranges of consecutive offsets; `owned_hits` adds the line's start to get offsets in the analyzed source.

## Types removed until a command reads them

`SymbolEntry`, `Visibility`, `DependencyRecord`, `DependencyBinding`, `DependencyTarget`, `BindingKind`, `ExportRecord`,
`JsxAttribute`, `JsxElementEntry`, `TsData` and `LangData` were built for every file and read by no command, so they
are deleted, along with `FileAnalysis`'s `symbols`, `dependencies`, `exports`, `lang`, `digest`, `profile` and
`source_path` fields, `ParentContext.line`, `CodeBlock.matched_keywords` and `RankedBlock.parent_context` (a copy of
`block.parent`). Search reads `FileAnalysis`'s `blocks`, `test_blocks`, `had_parse_errors` and `degradation` only. A
command that needs one of them restores it with its analyzer output and a reader. When it does, the spec's names
stand: `owner` (not `impl_owner`) on a symbol, and `pub(super)` maps to `Visibility::Module`, with no `Super` variant.
