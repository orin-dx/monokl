# Query & Ranking — Semantic Model

Source: `docs/spec/01-core-architecture.md` §5 (`query/` — lexer, parser, plan), §8 (`rank/` — bm25, boost, tokenize_doc) and the `search` pipeline stages (§20). `query/`, `rank/`, `dedup.rs` and `text_search.rs` are implemented. Where this doc and the code disagree, the code and its tests win.

Edge-case findings #7, #8, #9, #10, #11 and #21 are resolved (05 §18, §21, §24). Open: #16 (no cap on one term's length).

## Lexer (`query/lexer.rs`)

```rust
pub enum Token { Plus, Minus, RegexPrefix, QuotedString(String), Word(String), Eof }
```

- `+`/`-` become `Plus`/`Minus` only when they begin a token — `read_word` otherwise consumes
  greedily to whitespace, so `foo+bar` is one `Word`, not three tokens.
- `regex:` (case-sensitive) emits `RegexPrefix`; the *next* token is the pattern.
- `"..."` → `QuotedString`; `\"` is the only recognized escape.

## Parser (`query/parser.rs`)

```rust
pub enum Modifier { Required, Excluded, Optional }
pub struct ParsedTerm { pub modifier: Modifier, pub pattern: String, pub is_regex: bool }
pub fn parse(input: &str) -> Result<Vec<ParsedTerm>>
```

- `const LIMIT: usize = 64` — caps **term count**, checked post-loop via
  `MonoklError::TooManyTerms { count, limit }`. Whitespace-only input short-circuits to `Ok(vec![])`
  before the check runs.
- Bare `Word`/`QuotedString` → `Optional`, `pattern = regex::escape(...)`, `is_regex: false`.
- `regex:<word|quoted>` (unprefixed) → `Optional`, `is_regex: true`, pattern used **raw**.
- `+<word|quoted>` / `-<word|quoted>` → `Required`/`Excluded`, `is_regex: false`, escaped.
- `+regex:foo` / `-regex:foo` → `Required`/`Excluded`, `is_regex: true`, pattern used raw (finding #8, closed by 05 §24).

## `QueryPlan` (`query/plan.rs`)

```rust
pub struct QueryPlan { pub terms: Vec<ParsedTerm>, pub required: Vec<usize>,
                        pub excluded: Vec<usize>, pub scored: Vec<usize> /* == Optional */ }
impl QueryPlan {
    pub fn from_terms(terms: Vec<ParsedTerm>) -> Self;
    pub fn search_patterns(&self) -> Vec<&str>;    // required ++ scored, in that order
}
```

`search_patterns()` deliberately omits `excluded` — exclusion terms never drive text search; they
apply as a post-match filter in the pipeline's boolean evaluation stage.

**Exclusion-only queries (finding #21, resolved by 05 §21).** A query with no positive term (`-foo -bar`, or an empty
query) returns no results and one `Skipped` diagnostic saying the query has no positive terms, so it is not mistaken for "matched nothing."

## Ranking (`rank/`)

```rust
pub fn rank_blocks(blocks: Vec<(CodeBlock, DocStats)>, query_terms: &[&str], df: &HashMap<...>)
    -> Vec<RankedBlock>
```

Per block: `bm25 = bm25::score(...)`,
`ntype = boost::node_type_boost(block.node_kind)`, `name = boost::name_match_boost(&block, query_terms)`
(1.0 to 7.0, below), `file = ` the file coverage boost of the block's file (1.0 to 2.0, below) times its path boost (0.5 to 1.5, below),
**`final_score = round6(bm25 * name * ntype * file)`**. `rank_blocks` is `rank_blocks_by_file` with `file = 1.0`.
Sorted by `final_score` descending, then file, `line_start`, `line_end`, `node_kind` and `code`; 1-based `rank` is
assigned after the sort.

`name_match_boost` (`rank/boost.rs`) compares the query terms `Q` (repeats counted) with `N`, the distinct tokens of the
block's declared name (`CodeBlock.name`, tokenized like a document, so stop words such as the `use` of `useWatch` and the
`from` of `FromRequestParts` are not tokens): `R` is the share of `Q` matched by a token of `N`, `P` the share of `N`
that matches a term of `Q`. A token matches a term when they are equal, or when the token has at least 3 characters and
the term starts with it (`ext` matches `extension`, `req` matches `request`). It never matches by being longer than the
term (`parser` does not match `parse`), and a token of 1 or 2 characters has to equal the term. A prefix match counts at
full weight in `R`, in `P` and in `exact`.
`name = round6(1 + 2 * (R + P / 2) / 1.5 + 4 * exact)`, where `exact` is 1 when `R == 1` and `P == 1`. So a name that
holds none of the terms gets 1.0, a name that holds all of them and nothing else gets 7.0, and the name that says more than
the query (`validatePrice` for `price`) or less (`parse` for `parse other`) lands between. 1.0 for an empty query and for a
block with no name or a name of only stop words. 05 §42 records why this shape and the variants it beat, and §50 the
prefix rule and the variants it beat.

File coverage (`rank/coverage.rs`, `file_coverage_boosts`) lifts the blocks of a file whose matching lines hold more of
the query. Its terms are the query's distinct positive patterns (required and optional, regex ones too; a pattern given
twice is one term). Text search records, while it matches each line, which patterns matched some line of each kept
file (`MatchedPatterns`), so this costs no second pass over the hits and no extra read; a match past the line cut
counts. Over the files that have a candidate block, a file's coverage is how many terms it holds and its boost is
`round6(1 + coverage / best)`, `best` being the highest coverage of any of them, so the files holding the most get 2.0.
It ranks a function that matches one word in a file about the whole query above the same match in a file about one
word. Weighting each term by its inverse file frequency scored the same on ContextBench nDCG@10 (0.332 against 0.330
at 20k tokens) and lower at the default cut (file recall 0.356 against 0.366), so terms count equally.

File path (`rank/path.rs`, `file_path_boosts`) reads each candidate file's path relative to the search root, so no directory above the root counts. Two factors multiply. Path terms: `1 + 0.5 * share`, `share` being the part of the BM25 terms that a token of the path matches by the name rule above (equal, or a token of at least 3 characters the term starts with), so a path holding every term gets 1.5. Support directories: 0.5 for a file with a directory in `SUPPORT_DIRS` (`docs`, `doc`, `examples`, `example`, `demo`, `demos`, `bench`, `benches`, `benchmark`, `benchmarks`, `fixtures`, `__fixtures__`, `__mocks__`, `e2e`, `playground`, `samples`, `sandbox`, `scripts`, `site`, `sites`, `website`), applied only while some candidate file has none, so a search whose every match is in docs keeps its order. The file's own name never makes it a support path (`src/docs.ts` is source). On ContextBench the docs demos of `mui`, the `sites/` of `svelte` and the `examples/` and `benches/` of `clap` were the most common files above the first gold file; halving them raised nDCG@10 at 20k tokens from 0.330 to 0.362, and path terms at weight 0.5 to 0.369. Weight 1.0 scored 0.373 but lost a Rust identifier row of rg-compare, below its gate.

BM25 (`rank/bm25.rs`): `K1 = 1.5`, `B = 0.5`, standard Okapi formula, `round6` to 6dp for
cross-platform f64 stability (`DP = 1_000_000.0`) — keep this rounding.

`node_type_boost` (`rank/boost.rs`): Function 1.5; Class/Method/Constructor 1.4; Interface/Struct
1.3; TypeAlias/Enum 1.2; Variable 1.1; Property/Field/Macro 1.0; Module/Impl 0.9; Other 0.7 (§50 moved Impl from 1.1).

## Dedup and snippets

Both read the byte spans the analyzers fill ([ADR 0005](../adr/0005-hits-and-blocks-are-identified-by-byte-spans-and-blocks-form-a-tree.md)); neither reads line numbers or compares text.

`dedup_blocks` (`dedup.rs`) walks the ranked blocks best first and drops a block that shares more than half of the smaller span's bytes with a block already kept in the same file, then renumbers `rank`. The spans of one analyzed file nest or are disjoint, so this drops a block inside a kept block, equal to it, or holding it, and keeps two blocks that share a line but no byte (`const a = 1; const b = 2;`). A member (a block with a `parent`) never duplicates the top-level block that strictly encloses it, in either rank order. A block with an empty span overlaps nothing. A segment tree over the kept spans' ends keeps the walk near-linear (the scaling tests in `dedup.rs`).

The snippet (`output/agent.rs`) shows the matched lines of a block, at most `--snippet-lines` (default 1, up to 3), each cut to 160 characters, with the rest counted (`+2 more`). A matched line is left out when its text lies wholly inside the block's `signature_span`, because the signature column already shows it, except that the signature column of a Rust item ends before its `where` clause (`pub fn f<T>(x: T) -> T where …`, cut by `output/agent.rs` at `CodeBlock.where_start`, which the Rust analyzer takes from the syntax tree; ranking still reads the whole signature), so the lines of the clause after the declaration line are candidates. The shown lines are chosen code lines first: a line that starts with `//`, `/*`, `*/`, `* `, `#[` or `#![` (a doc comment, a block comment, an attribute) or a line inside a where clause comes after every other matched line, so such a line is shown only when too few code lines matched or it is the only match. The chosen lines keep their order in the block, and the ones not chosen are counted. With `--snippet-lines 0` the column is `null`, so a variable or type alias row, which has no signature, shows no declaration text.

## Which rows are printed

`budget.rs` cuts the ranked, deduplicated list in four steps, in this order. Core holds none of them; it returns every ranked block.

1. **Relevance cut** (`--min-score`, default 0.3). Keep the leading rows whose `final_score` is at least `min_score * top`, where `top` is the first row's score. The scores fall down the list, so the kept rows are a prefix. A score equal to the threshold is kept, so rows that tie with the top survive `--min-score 1`. A top score of 0 keeps every row (the threshold is 0). `--min-score 0` turns the cut off. The top row is always kept, and no other row is kept to fill the page: the rows below the cut were a fifth of the default output's bytes on the rg-compare harness and held no answer the cut had dropped.
2. **Offset** (`--offset`, default 0). Skips that many of the rows the cut kept. The cut is measured against the top row of the whole result, so it is the same whatever the offset, and a page is a slice of one deterministic ranking: pages laid end to end equal one large run. Search stays stateless (ADR 0004): every call re-runs the search, and the offset is the only cursor.
3. **Row cap** (`--max-results`, default 20). Applies to the page: `--max-results 1` prints one row.
4. **Token cap** (`--max-tokens`, default 20,000). The longest prefix of the page whose printed rows fit; a row larger than the whole cap leaves no rows. It counts the printed rows, so it sees the snippet length, and it does not count the skipped rows.

An empty result prints `search: []` and `totalCount: 0`, then any help lines; michi renders the one empty state. When any rule dropped rows, or the page starts after the first row, the response is truncated: `totalCount` is the number of ranked blocks and the help line is michi's `showing {returned} of {total}; {guidance}`. The guidance names `next: --offset N` while kept rows remain after the page (`N` is the offset plus the rows returned), `--min-score 0 for the N rows below relevance P` when the cut dropped rows (`P` is 100 times `--min-score`; the same offsets still apply with the cut off). `totalCount` and the `of T` in the line count every match, including the N rows below relevance `P`, so the rows reachable by `--offset` alone are `T - N`; `next:` appears only while some of them remain, so following it never reaches an empty page, and `refine with +term/-term`. An empty page that the caps caused names `--max-results N` or `--max-tokens N` instead, because an offset cannot move past a row that does not fit. An offset at or past the last kept row prints no rows, keeps `totalCount`, exits 0 and says `offset 40 is past the last of 31 rows`. The wording is the output layer's (`truncation_guidance`); core carries `total_blocks_before_truncation`, `blocks_cut_by_relevance`, `offset` and `top_score` only.

## The `relevance` column

A search row ends in `relevance`, an integer from 0 to 100: the row's `final_score` as a percent of `top_score`, the
score of the best row of the whole ranking (so the top row is 100), rounded to the nearest whole number and clamped
to 0..=100. Core holds the float and never renders it: `SearchResponse::top_score` carries the top score, and the
output layer (`output/agent.rs`) computes the percent from that float and the row's own `final_score`, the same
floats the sort and the relevance cut use, never from printed text. `top_score` is of the whole ranking, so a page
after `--offset` measures against the first row of the result and its first row is not 100. A top score that is not
positive has nothing to divide by; every row then ties with the top under the cut, so each shows 100. No row then
held a ranked word (the query had only stop words or regex terms, or no row's tokens held its words), so the rows are in
path order, and a `help` line says so and suggests querying identifier names.

It lines up with the cut. A row is kept when `final_score >= min_score * top`, so a kept row shows at least
`100 * min_score` (one within half a point below the line rounds onto it), and the rows the cut dropped show less,
which is why the hint says `below relevance P`. `relevance` compares the rows of one query; the top score
is not comparable across queries (BM25 depends on the corpus), so it is not printed. The columns are
`file,lineStart,lineEnd,nodeKind,parent,symbolSignature,snippet,relevance`; the old `rank` was the row index and is
gone. Why: [05 §52](../spec/05-research-and-decisions.md).

Why these defaults: [05 §46](../spec/05-research-and-decisions.md). To get the output of versions before the change, run `--min-score 0 --max-results 50 --snippet-lines 3`.

## Determinism and bounds

Resolved findings, kept so they are not reopened:

1. **#7 — a bad `regex:` term fails the whole search.** Every term, excluded ones too, compiles before any file is
   read (05 §18).
2. **#9 — total-order tie-break.** The six sort keys above leave no ties, so the order never depends on input order.
3. **#10 — the file walk is sorted by file name**, so the set of files reached under the file ceiling is reproducible.
4. **#11 — resource bounds.** The text search examines at most 100,000 files and keeps counting past it, reads at most
   4 MiB per file and keeps 4096 bytes per line; `--min-score`, `--max-results` and `--max-tokens` cut the output; `--timeout` stops
   the work. See [ADR 0004](../adr/0004-search-stays-stateless-and-every-stage-has-a-stated-bound.md).
5. **#16 — the query is at most 4096 bytes** (`MAX_QUERY_BYTES`), checked in the pipeline before parsing, so `--exact`
   queries are bounded too. A longer one fails with `MonoklError::QueryTooLong { bytes, limit }`, a sibling of
   `TooManyTerms`. A 1 MB word cost 794 MiB to compile, and a regex error quoted the whole pattern; the output layer also
   cuts each line of a regex error's causes to 256 chars and says how much it cut in a hint. Regex program size is still
   bounded only by the regex crate's 100 MiB limit (`a{1000}{1000}` is 13 bytes).
