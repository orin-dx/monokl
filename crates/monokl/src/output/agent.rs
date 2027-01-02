//! Agent-facing output: TOON projections of command results and conversion of [`MonoklError`] into michi errors.
use std::collections::BTreeMap;

use camino::Utf8Path;
use michi::response::DEFAULT_TRUNCATE_CELLS;
use michi::toon::Value;

use super::sanitize;
use crate::error::MonoklError;
use crate::types::{CodeBlock, Diagnostic, RankedBlock, Reference, SearchResponse};

/// A text cell, with each character a reader cannot see or a terminal acts on shown as an escape and added to
/// `escaped` (see [`sanitize::escape`]). Every text cell of a row goes through here, so none can skip the escape.
fn text_cell(text: &str, escaped: &mut usize) -> Value {
    Value::from(sanitize::escape(text, escaped).as_ref())
}

/// [`text_cell`] that maps `None` to [`Value::Null`], so a reader can tell an absent field from an empty string.
fn opt_cell(text: Option<&str>, escaped: &mut usize) -> Value {
    text.map_or(Value::Null, |text| text_cell(text, escaped))
}

/// The most snippet lines a row can show, and the largest value `--snippet-lines` takes.
pub const MAX_SNIPPET_LINES: usize = 3;
/// The snippet lines a row shows unless `--snippet-lines` says otherwise.
pub const DEFAULT_SNIPPET_LINES: usize = 1;
/// The most characters of one matching line a snippet shows.
const SNIPPET_LINE_CHARS: usize = 160;

/// How a search response is shown: how long each row's snippet is, and the row cap and relevance cut the truncation
/// hint names.
///
/// # Examples
///
/// ```
/// use monokl::output::agent::SearchView;
///
/// let view = SearchView::default();
/// assert_eq!((view.snippet_lines, view.max_results, view.min_score), (1, 20, 0.3));
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchView {
    /// The most matching lines a row's snippet shows, from 0 to [`MAX_SNIPPET_LINES`]. With 0 the column is `null` and a
    /// variable or type alias row, which has no signature, shows no declaration text.
    pub snippet_lines: usize,
    /// The row cap the response was budgeted with, which tells the hint whether the rows or the tokens ran out.
    pub max_results: usize,
    /// The relevance cut the response was budgeted with, which the hint names as a `relevance` value. The rows it
    /// dropped are those with a `relevance` below `100 * min_score`.
    pub min_score: f64,
}

impl Default for SearchView {
    fn default() -> Self {
        let budget = crate::budget::Budget::default();
        Self { snippet_lines: DEFAULT_SNIPPET_LINES, max_results: budget.max_results, min_score: budget.min_score }
    }
}

/// The lines of `block` that matched the query, numbered, so a reader often needs no second read of the file.
///
/// A line the signature column already shows is left out: one whose text lies inside the block's
/// [`signature_span`](crate::types::CodeBlock::signature_span), except that a Rust `where` clause is not shown in the
/// column (see [`signature_cell`]), so the lines of the clause after the declaration line stay. A variable or type
/// alias has no signature, so its first line is the best thing to show; so is a first line that says more than the
/// signature, such as a decorator or the start of an arrow function's body. A comment or attribute line (a Rust doc
/// comment above the declaration, a `#[...]` attribute, a comment in a body) and a where-clause line say less about the
/// code than a body line does, so a code line that matched is shown first and those fill the snippet only when there
/// are not enough code lines, or are the only match. At most `max_lines` lines appear, in the order they have in the block, each cut to [`SNIPPET_LINE_CHARS`]
/// characters, and the lines beyond that are counted, not dropped silently. With `max_lines` 0 there is no snippet.
fn snippet(block: &crate::types::CodeBlock, max_lines: usize) -> Option<String> {
    let mut lines = Vec::new();
    let mut start = block.span.start;
    for text in block.code.split('\n') {
        lines.push((start, text));
        start += text.len() + 1;
    }
    let where_at = block.where_start;
    let mut shown: Vec<usize> = block
        .matched_lines
        .iter()
        .copied()
        .filter(|&line| line >= block.line_start && line - block.line_start < lines.len())
        .filter(|&line| {
            let (start, text) = lines[line - block.line_start];
            !block.signature_span.as_ref().is_some_and(|head| inside(head, start, text))
                || where_at.is_some_and(|at| start + (text.len() - text.trim_start().len()) >= at)
        })
        .collect();
    shown.sort_unstable();
    shown.dedup();
    let hidden = shown.len().saturating_sub(max_lines);
    // Stable, so each kind of line stays in block order; the chosen lines are put back in block order.
    shown.sort_by_key(|&line| {
        let (start, text) = lines[line - block.line_start];
        let content_start = start + (text.len() - text.trim_start().len());
        let in_where_clause = where_at.is_some_and(|at| content_start >= at)
            && block.signature_span.as_ref().is_some_and(|head| content_start < head.end);
        is_comment_or_attribute(text) || in_where_clause
    });
    shown.truncate(max_lines);
    shown.sort_unstable();
    let mut out: Vec<String> = shown
        .iter()
        .map(|&line| {
            let text = lines[line - block.line_start].1.trim();
            let mut chars = text.chars();
            let head: String = chars.by_ref().take(SNIPPET_LINE_CHARS).collect();
            let ellipsis = if chars.next().is_some() { "…" } else { "" };
            format!("{line}: {head}{ellipsis}")
        })
        .collect();
    if out.is_empty() {
        return None;
    }
    if hidden > 0 {
        out.push(format!("+{hidden} more"));
    }
    Some(out.join("\n"))
}

/// The `symbolSignature` cell. A Rust signature ends where its where clause starts, with ` where …` to say there is one:
/// the clause is a list of bounds that is often longer than the rest of the signature, and the row's snippet shows a
/// line of it when that line matched. The clause is where the analyzer recorded it in
/// [`where_start`](crate::types::CodeBlock::where_start), so a `where` inside a comment or a literal is not mistaken for
/// it; the ranking still reads the whole signature.
fn signature_cell(block: &crate::types::CodeBlock) -> Option<String> {
    let signature = block.symbol_signature.as_deref()?;
    let before_clause = block.signature_span.as_ref().zip(block.where_start).and_then(|(head, at)| {
        let offset = |position: usize| position.checked_sub(block.span.start);
        block.code.get(offset(head.start)?..offset(at)?)
    });
    Some(match before_clause {
        Some(text) => format!("{} where …", text.split_whitespace().collect::<Vec<_>>().join(" ")),
        None => signature.to_owned(),
    })
}

/// Whether a line looks like only a comment or an attribute: it starts with `//`, `/*`, `*/`, `* ` (the body of a block
/// comment), `#[` or `#![`. A line that starts with `*` and no space is code (a dereference), as is any other.
///
/// This reads the line's text, not the syntax tree, because it only orders the lines of a snippet: a line wrongly taken
/// for a comment (one that begins `//` inside a multi-line string) is shown after the other matched lines instead of
/// before them, and is never left out, so a wrong answer costs a less useful snippet line and no information.
fn is_comment_or_attribute(text: &str) -> bool {
    let text = text.trim_start();
    ["//", "/*", "*/", "#[", "#!["].iter().any(|prefix| text.starts_with(prefix))
        || text == "*"
        || text.starts_with("* ")
}

/// Whether the text of a line, which starts at byte `start`, holds something and lies wholly inside `head`.
fn inside(head: &std::ops::Range<usize>, start: usize, text: &str) -> bool {
    let content = text.trim();
    let content_start = start + (text.len() - text.trim_start().len());
    !content.is_empty() && head.start <= content_start && content_start + content.len() <= head.end
}

/// The `parent` cell: the kind and name of the block's parent, such as `class Foo` for a method; `null` for a
/// top-level block.
fn parent_cell(parent: Option<&crate::types::ParentContext>, escaped: &mut usize) -> Value {
    opt_cell(parent.map(|p| format!("{} {}", p.kind.as_str(), p.name)).as_deref(), escaped)
}

/// The `relevance` cell: `score` as a whole percent of `top`, the best score of the whole ranking, so the top row is 100.
///
/// It is computed from the same float the ranking sorts by and the relevance cut compares, never from a printed score.
/// A row the cut keeps scores at least `min_score` times the top, so it shows at least `100 * min_score` (a row within
/// half a point below that line rounds up onto it). A `top` that is not positive leaves nothing to divide by; every row
/// then ties with the top under the cut, so each shows 100, and the rows are in path order, which a hint says.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is rounded and clamped to 0..=100"
)]
fn relevance_percent(score: f64, top: f64) -> usize {
    if is_ranked(top) { (score / top * 100.0).round().clamp(0.0, 100.0) as usize } else { 100 }
}

/// Whether a ranking whose best score is `top` ordered its rows by score. A `top` that is not positive means no row held
/// a word the ranking scores, so the rows fell back to path order.
fn is_ranked(top: f64) -> bool {
    top > 0.0
}

/// The hint under rows that were not ranked.
const UNRANKED_HINT: &str = "rows are in path order: no row matched a ranked word (stop words such as return, and regex terms, are not ranked); query identifier names to rank them";

/// The cells of one row; `escaped` counts the characters shown as escapes.
fn search_row(
    block: &crate::types::RankedBlock,
    top_score: f64,
    snippet_lines: usize,
    escaped: &mut usize,
) -> [Value; 8] {
    [
        text_cell(block.block.file.as_str(), escaped),
        Value::from(block.block.line_start),
        Value::from(block.block.line_end),
        text_cell(block.block.node_kind.as_str(), escaped),
        parent_cell(block.block.parent.as_ref(), escaped),
        opt_cell(signature_cell(&block.block).as_deref(), escaped),
        opt_cell(snippet(&block.block, snippet_lines).as_deref(), escaped),
        Value::from(relevance_percent(block.final_score, top_score)),
    ]
}

const SEARCH_FIELDS: [&str; 8] =
    ["file", "lineStart", "lineEnd", "nodeKind", "parent", "symbolSignature", "snippet", "relevance"];

/// The most rows one search table can print: michi refuses a table of more than [`michi::toon::MAX_CELLS`] cells and
/// renders a validation error in its place.
pub const MAX_ROWS: usize = michi::toon::MAX_CELLS / SEARCH_FIELDS.len();

/// The line `monokl search` prints for each of `blocks`, indentation included and the newline left out.
///
/// `blocks` is the whole ranking, best first, so its first row is the top that each `relevance` cell is measured
/// against. The search budget measures these lines, so a cap counts what the reader receives. Rendering them in one
/// table keeps michi's cell quoting and truncation as the only definition of a row. The ranking can hold more rows than
/// one table may ([`MAX_ROWS`]), so they are rendered [`MAX_ROWS`] at a time; a row's text depends only on its block and
/// the top score, so the split does not change it.
pub fn search_row_texts(blocks: &[RankedBlock], snippet_lines: usize) -> Vec<String> {
    let top_score = blocks.first().map_or(0.0, |top| top.final_score);
    let mut escaped = 0;
    let mut texts = Vec::with_capacity(blocks.len());
    for chunk in blocks.chunks(MAX_ROWS) {
        let rows =
            chunk.iter().map(|block| search_row(block, top_score, snippet_lines, &mut escaped).to_vec()).collect();
        texts.extend(row_lines("search", &SEARCH_FIELDS, rows, DEFAULT_TRUNCATE_CELLS));
    }
    texts
}

/// The lines michi prints for `rows` in one table of `fields`, with string cells cut at `cell_limit` chars, indentation
/// included and newlines left out.
fn row_lines(command: &str, fields: &[&str], rows: Vec<Vec<Value>>, cell_limit: usize) -> Vec<String> {
    let rendered = michi::AgentResponse::new(command)
        .items(rows, fields)
        .truncate_cells_at(cell_limit)
        .render(michi::OutputFormat::Text);
    // Rows are the indented lines under the header. michi prints blocks that are not rows (`truncated[N]{..}:` for a cut
    // cell, `totalCount`) at column 0 after them, and those must not count as rows.
    rendered.lines().skip(1).take_while(|line| line.starts_with(' ')).map(str::to_owned).collect()
}

/// Renders a search response as a TOON table of its rows, followed by the truncation count and hints. Each row's
/// `relevance` is a percent of [`SearchResponse::top_score`], so a later page still measures against the first row.
/// michi prints a validation error instead of a table of more than [`MAX_ROWS`] rows, so the CLI clamps
/// `--max-results` to it.
///
/// A character a reader cannot see or a terminal acts on prints as a `\u{XXXX}` escape, and the last hint counts them.
pub fn render_search(response: &SearchResponse, view: &SearchView) -> String {
    let mut escaped = 0;
    let rows: Vec<Vec<Value>> = response
        .results
        .iter()
        .map(|block| search_row(block, response.top_score, view.snippet_lines, &mut escaped).to_vec())
        .collect();
    let fields = SEARCH_FIELDS.iter().map(|field| (*field).to_owned()).collect();
    // michi prints `totalCount` only when it exceeds the rows shown, or is 0 for an empty list.
    let section =
        michi::Section::toon("search", fields, rows).total_count(Some(response.total_blocks_before_truncation));
    michi::AgentResponse::new("search")
        .section(section)
        .hints(search_hints(response, view, &mut escaped))
        .render(michi::OutputFormat::Text)
}

/// What the truncation hint tells a reader to do to see more.
///
/// Rows the caps left out are reached with `--offset`, which names the exact next value so the reader does not pay for
/// the rows already seen; rows the relevance cut dropped, those with a `relevance` below `100 * min_score`, are reached
/// with `--min-score 0`, which keeps the same order, so the same offsets still apply. An offset past the last kept row
/// says so and how many rows there are. The caps are named only when a page came back empty, because an offset would
/// not move past a row that does not fit.
fn truncation_guidance(response: &SearchResponse, view: &SearchView) -> String {
    let returned = response.results.len();
    let cut = response.blocks_cut_by_relevance;
    let relevant = response.total_blocks_before_truncation.saturating_sub(cut);
    let left = relevant.saturating_sub(response.offset + returned);
    let below_cut = (cut > 0).then(|| {
        format!(
            "--min-score 0 for the {cut} {} below relevance {:.0}",
            if cut == 1 { "row" } else { "rows" },
            view.min_score * 100.0
        )
    });
    let mut parts = Vec::new();
    if returned == 0 && response.offset >= relevant {
        parts.push(format!("offset {} is past the last of {relevant} rows", response.offset));
        parts.extend(below_cut);
        return parts.join("; ");
    }
    if left > 0 && returned > 0 {
        parts.push(format!("next: --offset {}", response.offset + returned));
    } else if left > 0 {
        parts.push(format!(
            "{} for more",
            if returned >= view.max_results { "--max-results N" } else { "--max-tokens N" }
        ));
    }
    parts.extend(below_cut);
    parts.push("refine with +term/-term".to_owned());
    let (last, rest) = parts.split_last().map_or(("", &[][..]), |(last, rest)| (last.as_str(), rest));
    if rest.is_empty() { last.to_owned() } else { format!("{}, or {last}", rest.join(", ")) }
}

/// The hints under the rows. `escaped` arrives holding the escapes shown in the rows, gains those in the diagnostic
/// lines, and is named in a last hint when there are any.
fn search_hints(response: &SearchResponse, view: &SearchView, escaped: &mut usize) -> Vec<michi::Hint> {
    let shown =
        michi::TruncationOutcome::new(response.results.iter().collect(), response.total_blocks_before_truncation);
    let mut hints: Vec<michi::Hint> = shown.hint(truncation_guidance(response, view)).into_iter().collect();
    if !response.results.is_empty() && !is_ranked(response.top_score) {
        hints.push(michi::Hint::new(UNRANKED_HINT));
    }
    hints.extend(
        diagnostic_lines(&response.diagnostics)
            .into_iter()
            .map(|line| michi::Hint::new(sanitize::escape(&line, escaped).into_owned())),
    );
    let past_the_end = response.offset > 0 && response.total_blocks_before_truncation > 0;
    if response.results.is_empty() && !past_the_end {
        hints.push(michi::Hint::new(
            "only declarations and the members of their classes, objects, impls and traits are searched; for text in tests, calls or config try rg",
        ));
    }
    if *escaped > 0 {
        hints.push(michi::Hint::new(sanitize::note(*escaped)));
    }
    hints
}

/// One line per distinct diagnostic message; a message tied to files is counted, says what happened to them and names
/// the first few.
fn diagnostic_lines(diagnostics: &[Diagnostic]) -> Vec<String> {
    const LISTED_FILES: usize = 3;
    let mut groups: BTreeMap<(&str, Option<&'static str>), Vec<&str>> = BTreeMap::new();
    for d in diagnostics {
        let verb = d.path.as_ref().map(|_| d.kind.verb());
        let paths = groups.entry((d.message.as_str(), verb)).or_default();
        paths.extend(d.path.as_deref().map(Utf8Path::as_str));
    }
    groups
        .into_iter()
        .map(|((message, verb), mut paths)| match verb {
            Some(verb) => {
                paths.sort_unstable();
                let n = paths.len();
                let listed = paths[..n.min(LISTED_FILES)].join(", ");
                let more = if n > LISTED_FILES { format!(", ...and {} more", n - LISTED_FILES) } else { String::new() };
                format!("{n} {} {verb}: {message}: {listed}{more}", if n == 1 { "file" } else { "files" })
            }
            None => message.to_owned(),
        })
        .collect()
}

const SYMBOLS_FIELDS: [&str; 7] = ["file", "lineStart", "lineEnd", "nodeKind", "parent", "name", "symbolSignature"];

/// The most rows one symbols table can print, for the reason [`MAX_ROWS`] gives.
pub const MAX_SYMBOL_ROWS: usize = michi::toon::MAX_CELLS / SYMBOLS_FIELDS.len();

/// The cells of one symbols row; `escaped` counts the characters shown as escapes.
fn symbol_row(block: &CodeBlock, escaped: &mut usize) -> [Value; 7] {
    [
        text_cell(block.file.as_str(), escaped),
        Value::from(block.line_start),
        Value::from(block.line_end),
        text_cell(block.node_kind.as_str(), escaped),
        parent_cell(block.parent.as_ref(), escaped),
        opt_cell(block.name.as_deref(), escaped),
        opt_cell(signature_cell(block).as_deref(), escaped),
    ]
}

/// The line `monokl symbols` prints for each of `blocks`, as [`search_row_texts`] does for search, so the token cap
/// counts what the reader receives.
pub fn symbol_row_texts(blocks: &[CodeBlock]) -> Vec<String> {
    let mut escaped = 0;
    let mut texts = Vec::with_capacity(blocks.len());
    for chunk in blocks.chunks(MAX_SYMBOL_ROWS) {
        let rows = chunk.iter().map(|block| symbol_row(block, &mut escaped).to_vec()).collect();
        texts.extend(row_lines("symbols", &SYMBOLS_FIELDS, rows, DEFAULT_TRUNCATE_CELLS));
    }
    texts
}

/// One page of a symbols or extract listing, as the CLI cut it.
#[derive(Debug, Clone, Copy)]
pub struct SymbolsPage<'a> {
    /// The rows of the page.
    pub rows: &'a [CodeBlock],
    /// How many blocks the listing has, over every page.
    pub total: usize,
    /// How many blocks come before the page.
    pub offset: usize,
    /// What was skipped or only partly understood.
    pub diagnostics: &'a [Diagnostic],
}

/// Renders a page of symbols as a TOON table, followed by the count and a hint naming the next `--offset` when rows were
/// left out, then one line per diagnostic. Escapes are as in [`render_search`].
pub fn render_symbols(page: &SymbolsPage<'_>) -> String {
    let mut escaped = 0;
    let rows: Vec<Vec<Value>> = page.rows.iter().map(|block| symbol_row(block, &mut escaped).to_vec()).collect();
    let table = BlockTable { command: "symbols", fields: &SYMBOLS_FIELDS, rows, cell_limit: DEFAULT_TRUNCATE_CELLS };
    render_block_page(table, page, escaped, Vec::new())
}

/// The table a block listing prints: its rows, under `command`, in `fields`, with string cells cut at `cell_limit`
/// chars.
struct BlockTable<'a> {
    command: &'a str,
    fields: &'a [&'a str],
    rows: Vec<Vec<Value>>,
    cell_limit: usize,
}

/// A page of block rows as a TOON table, followed by the count, the paging hint, the `notes` and the diagnostics.
/// `escaped` arrives holding the escapes in the rows and the notes.
fn render_block_page(table: BlockTable<'_>, page: &SymbolsPage<'_>, escaped: usize, notes: Vec<String>) -> String {
    let listing = Listing { shown: page.rows.len(), total: page.total, offset: page.offset };
    render_listing(table, listing, page.diagnostics, escaped, notes)
}

/// Where a page sits in a listing: how many rows it shows, how many the listing has and how many come before it.
#[derive(Clone, Copy)]
struct Listing {
    shown: usize,
    total: usize,
    offset: usize,
}

/// [`render_block_page`] for rows of any kind, placed by `listing`.
fn render_listing(
    table: BlockTable<'_>,
    listing: Listing,
    diagnostics: &[Diagnostic],
    mut escaped: usize,
    notes: Vec<String>,
) -> String {
    let BlockTable { command, fields, rows, cell_limit } = table;
    let fields = fields.iter().map(|field| (*field).to_owned()).collect();
    let section = michi::Section::toon(command, fields, rows).total_count(Some(listing.total));
    let shown = michi::TruncationOutcome::new(vec![(); listing.shown], listing.total);
    let mut hints: Vec<michi::Hint> = shown.hint(symbols_guidance(listing)).into_iter().collect();
    hints.extend(notes.into_iter().map(michi::Hint::new));
    hints.extend(
        diagnostic_lines(diagnostics)
            .into_iter()
            .map(|line| michi::Hint::new(sanitize::escape(&line, &mut escaped).into_owned())),
    );
    if escaped > 0 {
        hints.push(michi::Hint::new(sanitize::note(escaped)));
    }
    michi::AgentResponse::new(command)
        .section(section)
        .hints(hints)
        .truncate_cells_at(cell_limit)
        .render(michi::OutputFormat::Text)
}

/// What the hint under a cut symbols page tells a reader to do to see more: the next `--offset`, or `--max-tokens` when
/// the next row alone is larger than the budget. A page that reaches the last row says so, since only earlier rows
/// were left out.
fn symbols_guidance(page: Listing) -> String {
    let shown = page.shown;
    let end = page.offset.saturating_add(shown);
    if shown == 0 && page.offset >= page.total {
        format!("offset {} is past the last of {} rows", page.offset, page.total)
    } else if end >= page.total {
        "last page".to_owned()
    } else if shown == 0 {
        "--max-tokens N for more".to_owned()
    } else {
        format!("next: --offset {end}")
    }
}

const EXTRACT_FIELDS: [&str; 7] = ["file", "lineStart", "lineEnd", "nodeKind", "parent", "name", "code"];

/// The most rows one extract table can print, for the reason [`MAX_ROWS`] gives.
pub const MAX_EXTRACT_ROWS: usize = michi::toon::MAX_CELLS / EXTRACT_FIELDS.len();

/// The cells of one extract row: the block's place and its whole code. `escaped` counts the characters shown as escapes.
fn extract_row(block: &CodeBlock, escaped: &mut usize) -> [Value; 7] {
    [
        text_cell(block.file.as_str(), escaped),
        Value::from(block.line_start),
        Value::from(block.line_end),
        text_cell(block.node_kind.as_str(), escaped),
        parent_cell(block.parent.as_ref(), escaped),
        opt_cell(block.name.as_deref(), escaped),
        text_cell(&block.code, escaped),
    ]
}

/// The line `monokl extract` prints for each of `blocks`, as [`symbol_row_texts`] does for symbols. No cell is cut, so
/// each line holds the whole block.
pub fn extract_row_texts(blocks: &[CodeBlock]) -> Vec<String> {
    let mut escaped = 0;
    let mut texts = Vec::with_capacity(blocks.len());
    for chunk in blocks.chunks(MAX_EXTRACT_ROWS) {
        let rows = chunk.iter().map(|block| extract_row(block, &mut escaped).to_vec()).collect();
        texts.extend(row_lines("extract", &EXTRACT_FIELDS, rows, usize::MAX));
    }
    texts
}

const DEFINITION_FIELDS: [&str; 6] = ["file", "lineStart", "lineEnd", "nodeKind", "parent", "symbolSignature"];

/// The most rows one definition table can print, for the reason [`MAX_ROWS`] gives.
pub const MAX_DEFINITION_ROWS: usize = michi::toon::MAX_CELLS / DEFINITION_FIELDS.len();

/// The cells of one definition row: a symbols row without the name, which every row shares. `escaped` counts the
/// characters shown as escapes.
fn definition_row(block: &CodeBlock, escaped: &mut usize) -> [Value; 6] {
    [
        text_cell(block.file.as_str(), escaped),
        Value::from(block.line_start),
        Value::from(block.line_end),
        text_cell(block.node_kind.as_str(), escaped),
        parent_cell(block.parent.as_ref(), escaped),
        opt_cell(signature_cell(block).as_deref(), escaped),
    ]
}

/// The line `monokl definition` prints for each of `blocks`, as [`symbol_row_texts`] does for symbols.
pub fn definition_row_texts(blocks: &[CodeBlock]) -> Vec<String> {
    let mut escaped = 0;
    let mut texts = Vec::with_capacity(blocks.len());
    for chunk in blocks.chunks(MAX_DEFINITION_ROWS) {
        let rows = chunk.iter().map(|block| definition_row(block, &mut escaped).to_vec()).collect();
        texts.extend(row_lines("definition", &DEFINITION_FIELDS, rows, DEFAULT_TRUNCATE_CELLS));
    }
    texts
}

/// The most distinct `FILE:NAME` targets the extract hint spells out; past it the hint shows the shape instead, so the
/// hint never costs more than the rows it follows.
const EXTRACT_HINT_TARGETS: usize = 3;

/// `text` as one shell word: as it is when it holds only characters no shell reads specially, else in single quotes.
fn shell_word(text: &str) -> String {
    let plain = |ch: char| ch.is_ascii_alphanumeric() || "_-./:@%+,".contains(ch);
    if !text.is_empty() && text.chars().all(plain) {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// Renders a page of the blocks that declare `name` as a TOON table of where each starts and ends, its kind, holder and
/// signature, followed by the count, the paging hint, the `monokl extract` command that prints the page's blocks whole,
/// and the diagnostics. Escapes are as in [`render_search`].
pub fn render_definition(page: &SymbolsPage<'_>, name: &str) -> String {
    let mut escaped = 0;
    let rows: Vec<Vec<Value>> = page.rows.iter().map(|block| definition_row(block, &mut escaped).to_vec()).collect();
    let mut targets: Vec<String> = Vec::new();
    for block in page.rows {
        let target = shell_word(&format!("{}:{name}", block.file));
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    let extract = if targets.is_empty() {
        None
    } else if targets.len() <= EXTRACT_HINT_TARGETS {
        Some(format!("whole code: monokl extract {}", targets.join(" ")))
    } else {
        Some(format!("whole code: monokl extract {}", shell_word(&format!("FILE:{name}"))))
    };
    let notes = extract.map(|note| sanitize::escape(&note, &mut escaped).into_owned()).into_iter().collect();
    let table =
        BlockTable { command: "definition", fields: &DEFINITION_FIELDS, rows, cell_limit: DEFAULT_TRUNCATE_CELLS };
    render_block_page(table, page, escaped, notes)
}

const REF_FIELDS: [&str; 4] = ["file", "line", "block", "text"];

/// The most rows one refs table can print, for the reason [`MAX_ROWS`] gives.
pub const MAX_REF_ROWS: usize = michi::toon::MAX_CELLS / REF_FIELDS.len();

/// How many characters of a line a refs row shows before the first use of the name, when the line is longer than a
/// snippet line, so the use is in view on a minified line too.
const REF_LEAD_CHARS: usize = 40;

/// The `text` cell of a reference: its line without the indentation, or for a line longer than [`SNIPPET_LINE_CHARS`]
/// that many characters around the first use, with `…` where the line goes on.
fn ref_text(reference: &Reference) -> String {
    let line: &str = &reference.text;
    let indent = line.len() - line.trim_start().len();
    let text = line.trim();
    let before = text.get(..reference.column.saturating_sub(indent)).map_or(0, |head| head.chars().count());
    let total = text.chars().count();
    if total <= SNIPPET_LINE_CHARS {
        return text.to_owned();
    }
    let start = before.saturating_sub(REF_LEAD_CHARS).min(total - SNIPPET_LINE_CHARS);
    let shown: String = text.chars().skip(start).take(SNIPPET_LINE_CHARS).collect();
    let (lead, tail) = (if start > 0 { "…" } else { "" }, if start + SNIPPET_LINE_CHARS < total { "…" } else { "" });
    format!("{lead}{shown}{tail}")
}

/// The cells of one refs row; `escaped` counts the characters shown as escapes.
fn ref_row(reference: &Reference, escaped: &mut usize) -> [Value; 4] {
    [
        text_cell(reference.file.as_str(), escaped),
        Value::from(reference.line),
        parent_cell(reference.block.as_ref(), escaped),
        text_cell(&ref_text(reference), escaped),
    ]
}

/// The line `monokl refs` prints for each of `references`, as [`symbol_row_texts`] does for symbols.
pub fn ref_row_texts(references: &[Reference]) -> Vec<String> {
    let mut escaped = 0;
    let mut texts = Vec::with_capacity(references.len());
    for chunk in references.chunks(MAX_REF_ROWS) {
        let rows = chunk.iter().map(|reference| ref_row(reference, &mut escaped).to_vec()).collect();
        texts.extend(row_lines("refs", &REF_FIELDS, rows, DEFAULT_TRUNCATE_CELLS));
    }
    texts
}

/// One page of a refs listing, as the CLI cut it.
#[derive(Debug, Clone, Copy)]
pub struct RefsPage<'a> {
    /// The name the references use.
    pub name: &'a str,
    /// The rows of the page.
    pub rows: &'a [Reference],
    /// How many references the listing has, over every page.
    pub total: usize,
    /// How many references come before the page.
    pub offset: usize,
    /// How many lines in test code were left out.
    pub test_refs_left_out: usize,
    /// What was skipped or only partly understood.
    pub diagnostics: &'a [Diagnostic],
}

/// Renders a page of references as a TOON table of each line's file, number, block and text, followed by the count,
/// the paging hint, how they were matched and ordered, the lines left out in test code and the diagnostics. Escapes
/// are as in [`render_search`].
pub fn render_refs(page: &RefsPage<'_>) -> String {
    let mut escaped = 0;
    let rows: Vec<Vec<Value>> = page.rows.iter().map(|reference| ref_row(reference, &mut escaped).to_vec()).collect();
    let mut notes = vec![format!(
        "matched by name, not resolved; uses in other blocks first, then top-level lines, then inside `{}` itself",
        page.name
    )];
    if page.test_refs_left_out > 0 {
        let n = page.test_refs_left_out;
        notes.push(format!("{n} more {} in test code: --tests", if n == 1 { "line" } else { "lines" }));
    }
    let notes = notes.into_iter().map(|note| sanitize::escape(&note, &mut escaped).into_owned()).collect();
    let listing = Listing { shown: page.rows.len(), total: page.total, offset: page.offset };
    let table = BlockTable { command: "refs", fields: &REF_FIELDS, rows, cell_limit: DEFAULT_TRUNCATE_CELLS };
    render_listing(table, listing, page.diagnostics, escaped, notes)
}

/// Renders `monokl count-tokens`: a TOON table of each file, `null` for standard input, and its estimated tokens, the
/// total over them, then one line per diagnostic. Escapes are as in [`render_search`].
pub fn render_token_counts(counts: &[(Option<&Utf8Path>, usize)], diagnostics: &[Diagnostic]) -> String {
    let mut escaped = 0;
    let rows: Vec<Vec<Value>> = counts
        .iter()
        .map(|(file, tokens)| vec![opt_cell(file.map(Utf8Path::as_str), &mut escaped), Value::from(*tokens)])
        .collect();
    let total = counts.iter().fold(0usize, |total, (_, tokens)| total.saturating_add(*tokens));
    let mut hints: Vec<michi::Hint> = diagnostic_lines(diagnostics)
        .into_iter()
        .map(|line| michi::Hint::new(sanitize::escape(&line, &mut escaped).into_owned()))
        .collect();
    if escaped > 0 {
        hints.push(michi::Hint::new(sanitize::note(escaped)));
    }
    let total = i64::try_from(total).unwrap_or(i64::MAX);
    michi::AgentResponse::new("tokens")
        .section(michi::Section::toon("tokens", vec!["file".to_owned(), "tokens".to_owned()], rows))
        .section(michi::Section::kv("total", vec![michi::KvItem::new("totalTokens", michi::KvValue::Int(total))]))
        .hints(hints)
        .render(michi::OutputFormat::Text)
}

/// Renders a page of extracted blocks as [`render_symbols`] renders symbols, with each block's whole code in its `code`
/// cell: michi cuts no cell, because the token budget already chose which whole blocks fit.
pub fn render_extract(page: &SymbolsPage<'_>) -> String {
    let mut escaped = 0;
    let rows: Vec<Vec<Value>> = page.rows.iter().map(|block| extract_row(block, &mut escaped).to_vec()).collect();
    let table = BlockTable { command: "extract", fields: &EXTRACT_FIELDS, rows, cell_limit: usize::MAX };
    render_block_page(table, page, escaped, Vec::new())
}

#[cfg(test)]
mod snippet_tests {
    use super::*;
    use crate::types::{CodeBlock, SymbolKind};
    use camino::Utf8PathBuf;

    /// Where the test blocks start in their file, so a span offset is not mistaken for an offset in the code.
    const START: usize = 100;

    /// The snippet at the longest length, which is what every row showed before `--snippet-lines` existed; the tests
    /// below that call this pin that contract unchanged.
    fn snippet(block: &CodeBlock) -> Option<String> {
        super::snippet(block, MAX_SNIPPET_LINES)
    }

    /// The snippet at an explicit length.
    fn snippet_of(block: &CodeBlock, lines: usize) -> Option<String> {
        super::snippet(block, lines)
    }

    /// A block whose head is its first line, as for a function whose body opens at the end of that line.
    fn block(line_start: usize, code: &str, matched_lines: &[usize]) -> CodeBlock {
        let first_line = code.split('\n').next().unwrap_or("");
        CodeBlock {
            file: Utf8PathBuf::from("src/a.ts"),
            line_start,
            line_end: line_start + code.split('\n').count() - 1,
            node_kind: SymbolKind::Function,
            span: START..START + code.len(),
            parent_index: None,
            code: code.into(),
            symbol_signature: Some(first_line.trim_end_matches(['{', ' ']).to_owned()),
            signature_span: Some(START..START + first_line.len()),
            where_start: None,
            name: None,
            matched_lines: matched_lines.to_vec(),
            parent: None,
        }
    }

    /// `block` with the head set to the text `head`, which `code` must hold.
    fn headed(line_start: usize, code: &str, head: &str, matched_lines: &[usize]) -> CodeBlock {
        let at = START + code.find(head).expect("the code holds the head");
        CodeBlock { signature_span: Some(at..at + head.len()), ..block(line_start, code, matched_lines) }
    }

    /// `block` with no signature, as for a variable or a type alias.
    fn unsigned(line_start: usize, code: &str, matched_lines: &[usize]) -> CodeBlock {
        CodeBlock { symbol_signature: None, signature_span: None, ..block(line_start, code, matched_lines) }
    }

    #[test]
    fn a_snippet_shows_matching_lines_with_their_numbers_but_not_the_signature_line() {
        let b = block(10, "function f() {\n  const price = 1;\n  return price;\n}", &[10, 11, 12]);
        assert_eq!(snippet(&b), Some("11: const price = 1;\n12: return price;".to_owned()));
    }

    #[test]
    fn a_block_matching_only_on_its_first_line_has_no_snippet() {
        let b = block(10, "function price() {\n  return 1;\n}", &[10]);
        assert_eq!(snippet(&b), None);
    }

    #[test]
    fn a_block_without_a_signature_shows_its_first_line_when_it_matched() {
        let b = unsigned(3, "export const price = 1;", &[3]);
        assert_eq!(snippet(&b), Some("3: export const price = 1;".to_owned()));
    }

    #[test]
    fn a_decorator_line_the_head_leaves_out_is_shown_when_it_matched() {
        let b = headed(2, "@Dec('needle')\nmulti(a: number): void {\n}", "\nmulti(a: number): void {", &[2]);
        assert_eq!(snippet(&b), Some("2: @Dec('needle')".to_owned()));
    }

    #[test]
    fn a_decorator_sharing_its_line_with_the_member_is_shown_when_it_matched() {
        let b = headed(9, "@Dec2() prop2 = () => {\n  return 1;\n}", " prop2 = () => {", &[9]);
        assert_eq!(snippet(&b), Some("9: @Dec2() prop2 = () => {".to_owned()));
    }

    #[test]
    fn a_first_line_that_says_more_than_the_head_is_shown() {
        let b = headed(2, "load = () => needle(\n  1,\n);", "load = () => ", &[2]);
        assert_eq!(snippet(&b), Some("2: load = () => needle(".to_owned()));
    }

    #[test]
    fn a_one_line_body_after_the_head_is_shown() {
        let b = headed(4, "function f() { return needle; }", "function f() {", &[4]);
        assert_eq!(snippet(&b), Some("4: function f() { return needle; }".to_owned()));
    }

    #[test]
    fn an_export_keyword_inside_the_head_does_not_make_a_covered_first_line_look_new() {
        let b = block(1, "export async function f(x) {\n  return x;\n}", &[1]);
        assert_eq!(snippet(&b), None);
    }

    #[test]
    fn every_line_of_a_head_that_spans_lines_is_covered_and_a_body_line_is_not() {
        let b = headed(
            1,
            "multi(\n  a: number,\n): void {\n  return;\n}",
            "multi(\n  a: number,\n): void {",
            &[1, 2, 3, 4],
        );
        assert_eq!(snippet(&b), Some("4: return;".to_owned()));
    }

    #[test]
    fn a_head_below_attributes_and_doc_comments_is_covered_and_they_are_not() {
        let code = "/// needle docs\n#[inline]\npub fn needle() {\n    needle();\n}";
        let b = headed(7, code, "pub fn needle() {", &[7, 8, 9, 10]);
        assert_eq!(snippet(&b), Some("7: /// needle docs\n8: #[inline]\n10: needle();".to_owned()));
    }

    #[test]
    fn a_blank_matched_line_is_shown_as_the_empty_line_it_is() {
        let b = block(1, "head\n\nbody", &[2]);
        assert_eq!(snippet(&b), Some("2: ".to_owned()));
    }

    #[test]
    fn a_block_with_no_matched_lines_has_no_snippet() {
        assert_eq!(snippet(&block(1, "a\nb", &[])), None);
    }

    #[test]
    fn a_code_line_is_shown_before_a_doc_comment_that_matched() {
        let code = "/// needle docs\npub fn f() {\n    needle();\n}";
        let b = headed(7, code, "pub fn f() {", &[7, 9]);
        assert_eq!(snippet_of(&b, 1), Some("9: needle();\n+1 more".to_owned()));
    }

    #[test]
    fn a_doc_comment_is_shown_when_it_is_the_only_line_that_matched() {
        let code = "/// needle docs\npub fn f() {\n    other();\n}";
        let b = headed(7, code, "pub fn f() {", &[7]);
        assert_eq!(snippet_of(&b, 1), Some("7: /// needle docs".to_owned()));
    }

    #[test]
    fn an_attribute_line_is_shown_after_the_code_lines_that_matched() {
        let code = "#[needle]\npub fn f() {\n    needle();\n}";
        let b = headed(3, code, "pub fn f() {", &[3, 5]);
        assert_eq!(snippet_of(&b, 1), Some("5: needle();\n+1 more".to_owned()));
        let only = headed(3, code, "pub fn f() {", &[3]);
        assert_eq!(snippet_of(&only, 1), Some("3: #[needle]".to_owned()));
    }

    #[test]
    fn every_comment_form_gives_way_to_a_code_line() {
        for comment in
            ["// needle", "//! needle", "/// needle", "/* needle */", "/** needle */", "* needle", "*/", "#![needle]"]
        {
            let code = format!("function f() {{\n  {comment}\n  needle();\n}}");
            let b = block(1, &code, &[2, 3]);
            assert_eq!(snippet_of(&b, 1), Some("3: needle();\n+1 more".to_owned()), "{comment}");
        }
    }

    #[test]
    fn a_dereference_or_a_multiplication_is_code_not_a_comment() {
        for line in ["*ptr = needle;", "**ptr = needle;", "#needle = 1;", "@Dec(needle)"] {
            let code = format!("function f() {{\n  {line}\n}}");
            let b = block(1, &code, &[2]);
            assert_eq!(snippet_of(&b, 1), Some(format!("2: {line}")), "{line}");
        }
        let b = block(1, "function f() {\n  // needle\n  *p = needle;\n}", &[2, 3]);
        assert_eq!(snippet_of(&b, 1), Some("3: *p = needle;\n+1 more".to_owned()));
    }

    #[test]
    fn the_lines_a_snippet_shows_keep_their_order_in_the_block_with_code_lines_chosen_first() {
        let b = block(1, "head\n// c1\nx1\n// c2\nx2\nx3", &[2, 3, 4, 5, 6]);
        assert_eq!(snippet_of(&b, 3), Some("3: x1\n5: x2\n6: x3\n+2 more".to_owned()));
        assert_eq!(snippet_of(&b, 2), Some("3: x1\n5: x2\n+3 more".to_owned()));
    }

    #[test]
    fn comment_lines_fill_the_snippet_after_the_code_lines_run_out() {
        let b = block(1, "head\n// c1\nx1\n// c2", &[2, 3, 4]);
        assert_eq!(snippet_of(&b, 3), Some("2: // c1\n3: x1\n4: // c2".to_owned()));
        assert_eq!(snippet_of(&b, 2), Some("2: // c1\n3: x1\n+1 more".to_owned()));
    }

    /// `block` with the head set to the text `head` of `code` and the where clause starting at the last `where` in the
    /// head, as the Rust analyzer records it.
    fn rust_headed(line_start: usize, code: &str, head: &str, matched_lines: &[usize]) -> CodeBlock {
        let at = code.find(head).expect("the code holds the head") + head.rfind("where").expect("the head has a where");
        CodeBlock { where_start: Some(START + at), ..headed(line_start, code, head, matched_lines) }
    }

    const WHERE_FN: &str = "pub fn f<T>(x: T) -> T\nwhere\n    T: needle,\n{\n    x\n}";
    const WHERE_HEAD: &str = "pub fn f<T>(x: T) -> T\nwhere\n    T: needle,\n{";

    #[test]
    fn a_matched_bound_in_a_rust_where_clause_is_shown_because_the_signature_column_leaves_the_clause_out() {
        let b = rust_headed(1, WHERE_FN, WHERE_HEAD, &[1, 3]);
        assert_eq!(snippet(&b), Some("3: T: needle,".to_owned()));
    }

    #[test]
    fn a_where_clause_line_gives_way_to_a_body_line_that_matched() {
        let code = "pub fn f<T>(x: T) -> T\nwhere\n    T: needle,\n{\n    needle(x)\n}";
        let b = rust_headed(1, code, WHERE_HEAD, &[3, 5]);
        assert_eq!(snippet_of(&b, 1), Some("5: needle(x)\n+1 more".to_owned()));
        assert_eq!(snippet_of(&b, 2), Some("3: T: needle,\n5: needle(x)".to_owned()));
    }

    #[test]
    fn the_where_keyword_line_is_shown_when_it_matched_and_the_line_before_it_is_not() {
        let b = rust_headed(1, WHERE_FN, WHERE_HEAD, &[1, 2]);
        assert_eq!(snippet(&b), Some("2: where".to_owned()));
    }

    #[test]
    fn a_where_clause_on_the_declaration_line_does_not_make_that_line_a_snippet() {
        let code = "pub fn f<T>(x: T) -> T where T: needle {\n    x\n}";
        let b = rust_headed(1, code, "pub fn f<T>(x: T) -> T where T: needle {", &[1]);
        assert_eq!(snippet(&b), None);
    }

    #[test]
    fn a_head_with_no_recorded_where_clause_stays_whole_in_the_head() {
        // The same text as a block the analyzer found no where clause in, as for TypeScript.
        let b = headed(1, WHERE_FN, WHERE_HEAD, &[1, 3]);
        assert_eq!(snippet(&b), None);
    }

    #[test]
    fn a_rust_signature_ends_before_the_recorded_where_clause_and_says_so() {
        let cell = |code: &str, head: &str| {
            let b =
                CodeBlock { symbol_signature: Some("whole signature".to_owned()), ..rust_headed(1, code, head, &[]) };
            signature_cell(&b)
        };
        assert_eq!(cell(WHERE_FN, WHERE_HEAD), Some("pub fn f<T>(x: T) -> T where …".to_owned()));
        let one_line = "pub fn f<T>(x: T) -> T where T: Copy {";
        assert_eq!(cell(one_line, one_line), Some("pub fn f<T>(x: T) -> T where …".to_owned()));
        let imp = "impl<L> X<L>\nwhere\n    L: Listener,\n    L::Addr: Debug,\n{";
        assert_eq!(cell(imp, imp), Some("impl<L> X<L> where …".to_owned()));
        // A `where` before the clause, in a comment, stays in the signature.
        let commented = "pub fn f() /* where */ -> T where T: A {";
        assert_eq!(cell(commented, commented), Some("pub fn f() /* where */ -> T where …".to_owned()));
    }

    #[test]
    fn a_signature_with_no_recorded_where_clause_is_shown_whole_whatever_it_spells() {
        for text in [
            "pub fn value() /* where values originate */ -> u64",
            "pub fn value<const S: &'static str = \"a where b\">() -> u64",
            "pub struct Foo<const N: usize = { r#\"\" } where \"#.len() }>;",
            "function f() where T: A",
        ] {
            assert_eq!(signature_cell(&block(1, text, &[])), Some(text.to_owned()), "{text}");
        }
        assert_eq!(signature_cell(&unsigned(1, "x", &[])), None);
    }

    #[test]
    fn a_snippet_shows_three_lines_and_counts_the_rest() {
        let b = block(1, "head\nx1\nx2\nx3\nx4\nx5", &[2, 3, 4, 5, 6]);
        assert_eq!(snippet(&b), Some("2: x1\n3: x2\n4: x3\n+2 more".to_owned()));
    }

    #[test]
    fn a_snippet_counts_one_more_line_in_the_singular() {
        let b = block(1, "head\nx1\nx2\nx3\nx4", &[2, 3, 4, 5]);
        assert_eq!(snippet(&b), Some("2: x1\n3: x2\n4: x3\n+1 more".to_owned()));
    }

    #[test]
    fn a_snippet_of_one_line_shows_the_first_matching_line_and_counts_the_rest() {
        let b = block(1, "head\nx1\nx2\nx3", &[2, 3, 4]);
        assert_eq!(snippet_of(&b, 1), Some("2: x1\n+2 more".to_owned()));
    }

    #[test]
    fn a_snippet_of_one_line_has_no_marker_when_one_line_matched() {
        let b = block(1, "head\nx1\nx2", &[2]);
        assert_eq!(snippet_of(&b, 1), Some("2: x1".to_owned()));
        assert_eq!(snippet_of(&b, 3), Some("2: x1".to_owned()));
    }

    #[test]
    fn a_snippet_of_one_line_counts_one_more_line_in_the_singular() {
        let b = block(1, "head\nx1\nx2", &[2, 3]);
        assert_eq!(snippet_of(&b, 1), Some("2: x1\n+1 more".to_owned()));
        assert_eq!(snippet_of(&b, 2), Some("2: x1\n3: x2".to_owned()));
    }

    #[test]
    fn a_snippet_of_one_line_still_shows_the_declaration_of_a_variable_or_type() {
        let b = unsigned(3, "export const price = 1;", &[3]);
        assert_eq!(snippet_of(&b, 1), Some("3: export const price = 1;".to_owned()));
    }

    #[test]
    fn a_snippet_of_no_lines_is_none_even_where_a_line_matched() {
        let b = unsigned(3, "export const price = 1;", &[3]);
        assert_eq!(snippet_of(&b, 0), None);
        assert_eq!(snippet_of(&block(1, "head\nx1\nx2", &[2, 3]), 0), None);
    }

    #[test]
    fn the_default_and_the_longest_snippet_are_one_and_three_lines() {
        assert_eq!((DEFAULT_SNIPPET_LINES, MAX_SNIPPET_LINES), (1, 3));
    }

    #[test]
    fn a_long_line_is_cut_on_a_character_boundary() {
        let long = "é".repeat(200);
        let b = block(1, &format!("head\n  {long}"), &[2]);
        assert_eq!(snippet(&b), Some(format!("2: {}…", "é".repeat(SNIPPET_LINE_CHARS))));
    }

    #[test]
    fn a_line_at_the_limit_is_not_cut() {
        let exact = "x".repeat(SNIPPET_LINE_CHARS);
        let b = block(1, &format!("head\n{exact}"), &[2]);
        assert_eq!(snippet(&b), Some(format!("2: {exact}")));
    }

    #[test]
    fn carriage_returns_and_indentation_are_trimmed() {
        let b = block(1, "head\r\n    return 1;\r\n", &[2]);
        assert_eq!(snippet(&b), Some("2: return 1;".to_owned()));
    }

    #[test]
    fn matched_lines_outside_the_block_are_ignored() {
        let b = block(5, "head\nbody", &[1, 6, 99]);
        assert_eq!(snippet(&b), Some("6: body".to_owned()));
    }

    #[test]
    fn a_line_matched_twice_is_shown_once() {
        let b = block(1, "head\nbody", &[2, 2]);
        assert_eq!(snippet(&b), Some("2: body".to_owned()));
    }

    #[test]
    fn a_head_is_read_in_the_offsets_of_the_file_not_of_the_code() {
        // The same head at offsets that do not hold this line leaves the line in the snippet.
        let mut b = block(1, "head\nbody", &[1]);
        b.signature_span = Some(0..4);
        assert_eq!(snippet(&b), Some("1: head".to_owned()));
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    use crate::types::DiagnosticKind;

    #[test]
    fn a_search_row_shows_a_bounded_snippet_not_the_block() {
        use crate::types::{CodeBlock, RankedBlock, SearchResponse, SymbolKind};
        use camino::Utf8PathBuf;

        let response = SearchResponse {
            results: vec![RankedBlock {
                block: CodeBlock {
                    file: Utf8PathBuf::from("src/lib.rs"),
                    // Line numbers and relevance are all distinct so a swapped column is detectable.
                    line_start: 5,
                    line_end: 9,
                    node_kind: SymbolKind::Function,
                    span: 0..56,
                    parent_index: None,
                    code: "fn foo(x) {\n    let y = foo(x);\n    unrelated();\n    y\n}".into(),
                    symbol_signature: Some("fn foo(x)\nsecond line".to_string()),
                    signature_span: Some(0..11),
                    where_start: None,
                    name: None,
                    matched_lines: vec![5, 6],
                    parent: None,
                },
                final_score: 0.92,
                rank: 2,
            }],
            top_score: 1.0,
            total_blocks_before_truncation: 1,
            blocks_cut_by_relevance: 0,
            offset: 0,
            truncated: false,
            diagnostics: Vec::new(),
        };

        let rendered = render_search(&response, &SearchView::default());
        assert_eq!(
            rendered,
            "search[1]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature,snippet,relevance}:\n  \
             src/lib.rs,5,9,function,null,\"fn foo(x)\\nsecond line\",\"6: let y = foo(x);\",92"
        );
    }

    #[test]
    fn a_member_row_names_its_parent_and_a_top_level_row_has_none() {
        use crate::types::{CodeBlock, ParentContext, RankedBlock, SearchResponse, SymbolKind};
        use camino::Utf8PathBuf;

        let ranked = |line_start, node_kind, parent, final_score, rank| RankedBlock {
            block: CodeBlock {
                file: Utf8PathBuf::from("src/a.ts"),
                line_start,
                line_end: line_start + 2,
                node_kind,
                span: 0..0,
                parent_index: None,
                code: "".into(),
                symbol_signature: None,
                signature_span: None,
                where_start: None,
                name: None,
                matched_lines: Vec::new(),
                parent,
            },
            final_score,
            rank,
        };
        let class = |name: &str| ParentContext { kind: SymbolKind::Class, name: name.to_owned() };
        let response = SearchResponse {
            results: vec![
                ranked(3, SymbolKind::Method, Some(class("Foo")), 1.0, 1),
                ranked(7, SymbolKind::Constructor, Some(class("Bar Baz")), 0.5, 2),
                ranked(1, SymbolKind::Class, None, 0.25, 3),
            ],
            top_score: 1.0,
            total_blocks_before_truncation: 3,
            blocks_cut_by_relevance: 0,
            offset: 0,
            truncated: false,
            diagnostics: Vec::new(),
        };
        assert_eq!(
            render_search(&response, &SearchView::default()),
            "search[3]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature,snippet,relevance}:\n  \
             src/a.ts,3,5,method,class Foo,null,null,100\n  \
             src/a.ts,7,9,constructor,class Bar Baz,null,null,50\n  \
             src/a.ts,1,3,class,null,null,null,25"
        );
    }

    #[test]
    fn an_empty_search_says_what_went_wrong() {
        use crate::types::SearchResponse;
        use camino::Utf8PathBuf;

        let diagnostic = |kind, path: Option<&str>, message: &str| Diagnostic {
            kind,
            path: path.map(Utf8PathBuf::from),
            message: message.to_owned(),
        };
        let response = SearchResponse {
            results: Vec::new(),
            top_score: 0.0,
            total_blocks_before_truncation: 0,
            blocks_cut_by_relevance: 0,
            offset: 0,
            truncated: false,
            diagnostics: vec![
                diagnostic(DiagnosticKind::Skipped, Some("a.ts"), "unreadable"),
                diagnostic(DiagnosticKind::Skipped, Some("b.ts"), "unreadable"),
                diagnostic(DiagnosticKind::Degraded, Some("c.ts"), "parse errors"),
                diagnostic(DiagnosticKind::Skipped, None, "query has no positive terms"),
            ],
        };

        assert_eq!(
            render_search(&response, &SearchView::default()),
            "search: []\ntotalCount: 0\n\
             help[4]: \"1 file degraded: parse errors: c.ts\",query has no positive terms,\
             \"2 files skipped: unreadable: a.ts, b.ts\",\
             \"only declarations and the members of their classes, objects, impls and traits are searched; for text in tests, calls or config try rg\""
        );
    }

    #[test]
    fn diagnostic_lines_name_one_file() {
        let diagnostics = [Diagnostic {
            kind: DiagnosticKind::Degraded,
            path: Some("src/big.ts".into()),
            message: "file too large to parse (300000 bytes, over the cap of 260096)".to_owned(),
        }];
        assert_eq!(
            diagnostic_lines(&diagnostics),
            ["1 file degraded: file too large to parse (300000 bytes, over the cap of 260096): src/big.ts"]
        );
    }

    #[test]
    fn diagnostic_lines_name_three_files_and_count_the_rest() {
        let diagnostics: Vec<Diagnostic> = ["e.ts", "b.ts", "d.ts", "a.ts", "c.ts"]
            .into_iter()
            .map(|path| Diagnostic {
                kind: DiagnosticKind::Skipped,
                path: Some(path.into()),
                message: "unreadable".to_owned(),
            })
            .collect();
        assert_eq!(diagnostic_lines(&diagnostics), ["5 files skipped: unreadable: a.ts, b.ts, c.ts, ...and 2 more"]);
    }

    #[test]
    fn diagnostic_lines_count_files_read_lossily_and_name_the_first_three() {
        let diagnostics: Vec<Diagnostic> = ["d.ts", "b.ts", "a.ts", "c.ts"]
            .into_iter()
            .map(|path| Diagnostic {
                kind: DiagnosticKind::LossyRead,
                path: Some(path.into()),
                message: "invalid UTF-8 replaced with U+FFFD".to_owned(),
            })
            .collect();
        assert_eq!(
            diagnostic_lines(&diagnostics),
            ["4 files read lossily: invalid UTF-8 replaced with U+FFFD: a.ts, b.ts, c.ts, ...and 1 more"]
        );
        assert_eq!(
            diagnostic_lines(&diagnostics[..1]),
            ["1 file read lossily: invalid UTF-8 replaced with U+FFFD: d.ts"]
        );
    }

    /// `scores.len()` ranked blocks in `src/f<rank>.rs`, scored as given, without a snippet.
    fn scored_blocks(scores: &[f64]) -> Vec<crate::types::RankedBlock> {
        use crate::types::{CodeBlock, RankedBlock, SymbolKind};
        use camino::Utf8PathBuf;

        scores
            .iter()
            .zip(1..)
            .map(|(&final_score, rank)| RankedBlock {
                block: CodeBlock {
                    file: Utf8PathBuf::from(format!("src/f{rank}.rs")),
                    line_start: rank,
                    line_end: rank + 1,
                    node_kind: SymbolKind::Function,
                    span: 0..9,
                    parent_index: None,
                    code: "fn a() {}".into(),
                    symbol_signature: None,
                    signature_span: None,
                    where_start: None,
                    name: None,
                    matched_lines: Vec::new(),
                    parent: None,
                },
                final_score,
                rank,
            })
            .collect()
    }

    /// `scores.len()` blocks as `scored_blocks` builds them, with the signature of each block in `long` replaced by one
    /// of `len` characters, which michi cuts at its 200-character cell cap.
    fn blocks_with_long_signatures(scores: &[f64], long: &[usize], len: usize) -> Vec<crate::types::RankedBlock> {
        let mut ranked = scored_blocks(scores);
        for &index in long {
            ranked[index].block.symbol_signature = Some("x".repeat(len));
        }
        ranked
    }

    #[test]
    fn row_texts_hold_one_line_per_block_past_the_cells_one_michi_table_holds() {
        let mut scores = vec![0.5; MAX_ROWS + 1];
        scores[0] = 1.0;
        let ranked = scored_blocks(&scores);
        let texts = search_row_texts(&ranked, DEFAULT_SNIPPET_LINES);
        assert_eq!(texts.len(), MAX_ROWS + 1);
        assert_eq!(texts[0], "  src/f1.rs,1,2,function,null,null,null,100");
        assert_eq!(
            texts[MAX_ROWS],
            format!("  src/f{}.rs,{},{},function,null,null,null,50", MAX_ROWS + 1, MAX_ROWS + 1, MAX_ROWS + 2)
        );
    }

    #[test]
    fn max_rows_is_the_most_rows_one_michi_table_of_search_columns_holds() {
        assert_eq!(MAX_ROWS, 125_000);
        assert_eq!(MAX_ROWS * SEARCH_FIELDS.len(), michi::toon::MAX_CELLS);
    }

    #[test]
    fn row_texts_hold_one_line_per_block_when_a_cell_is_cut() {
        let ranked = blocks_with_long_signatures(&[1.0, 0.9, 0.8], &[1], 250);
        let texts = search_row_texts(&ranked, DEFAULT_SNIPPET_LINES);
        assert_eq!(
            texts,
            [
                "  src/f1.rs,1,2,function,null,null,null,100".to_owned(),
                format!("  src/f2.rs,2,3,function,null,{}…,null,90", "x".repeat(199)),
                "  src/f3.rs,3,4,function,null,null,null,80".to_owned(),
            ]
        );
    }

    #[test]
    fn row_texts_hold_one_line_per_block_when_several_cells_are_cut() {
        let ranked = blocks_with_long_signatures(&[1.0, 0.9, 0.8], &[0, 2], 300);
        let texts = search_row_texts(&ranked, DEFAULT_SNIPPET_LINES);
        assert_eq!(texts.len(), ranked.len());
        assert!(texts.iter().all(|text| text.starts_with("  src/f")), "{texts:?}");
    }

    #[test]
    fn the_truncated_block_is_listed_after_the_rows_and_is_not_a_row() {
        let ranked = blocks_with_long_signatures(&[1.0, 0.9], &[1], 250);
        let total = ranked.len();
        let view = SearchView::default();
        let texts = search_row_texts(&ranked, view.snippet_lines);
        assert_eq!(texts.len(), total);
        let response =
            crate::budget::apply_budget(ranked, total, &crate::budget::Budget::default(), &texts, Vec::new());
        assert_eq!((response.results.len(), response.truncated), (2, false));
        let rendered = render_search(&response, &view);
        let tail: Vec<&str> = rendered.lines().skip(1 + total).collect();
        assert_eq!(tail[0], "truncated[1]{row,field,removed}:");
        assert_eq!(tail[1], "  1,symbolSignature,51");
        assert!(texts.iter().all(|text| !tail.contains(&text.as_str())));
    }

    #[test]
    fn relevance_counts_the_rows_only_when_a_cell_is_cut_on_an_offset_page() {
        let ranked = blocks_with_long_signatures(&[1.0, 0.8, 0.6, 0.4], &[2], 250);
        let view = SearchView { min_score: 0.0, ..SearchView::default() };
        let texts = search_row_texts(&ranked, view.snippet_lines);
        assert_eq!(texts.len(), 4);
        let budget = crate::budget::Budget { offset: 2, min_score: 0.0, ..crate::budget::Budget::default() };
        let response = crate::budget::apply_budget(ranked, 4, &budget, &texts, Vec::new());
        let rendered = render_search(&response, &view);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines[0], "search[2]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature,snippet,relevance}:");
        assert_eq!(lines[1], format!("  src/f3.rs,3,4,function,null,{}…,null,60", "x".repeat(199)));
        assert_eq!(lines[2], "  src/f4.rs,4,5,function,null,null,null,40");
        assert_eq!(lines[3], "truncated[1]{row,field,removed}:");
        assert_eq!(lines[4], "  0,symbolSignature,51");
        assert_eq!(lines[5..], ["totalCount: 4", "help[1]: showing 2 of 4; refine with +term/-term"]);
    }

    /// The help line `scores` produce under `budget`, or `None` when the whole result is shown.
    fn help_line(scores: &[f64], budget: &crate::budget::Budget) -> Option<String> {
        let ranked = scored_blocks(scores);
        let total = ranked.len();
        let view = SearchView { max_results: budget.max_results, min_score: budget.min_score, ..SearchView::default() };
        let texts = search_row_texts(&ranked, view.snippet_lines);
        let rendered = render_search(&crate::budget::apply_budget(ranked, total, budget, &texts, Vec::new()), &view);
        rendered.lines().find_map(|line| {
            let text = line.strip_prefix("help[1]: ")?;
            Some(text.strip_prefix('"').and_then(|quoted| quoted.strip_suffix('"')).unwrap_or(text).to_owned())
        })
    }

    #[test]
    fn the_help_line_names_the_min_score_flag_when_the_relevance_cut_dropped_rows() {
        let scores = [vec![1.0; 9], vec![0.1, 0.05]].concat();
        assert_eq!(
            help_line(&scores, &crate::budget::Budget::default()).as_deref(),
            Some("showing 9 of 11; --min-score 0 for the 2 rows below relevance 30, or refine with +term/-term")
        );
    }

    #[test]
    fn the_help_line_names_the_next_offset_when_the_row_cap_dropped_rows() {
        let budget = crate::budget::Budget { max_results: 2, ..crate::budget::Budget::default() };
        assert_eq!(
            help_line(&[1.0, 0.9, 0.8], &budget).as_deref(),
            Some("showing 2 of 3; next: --offset 2, or refine with +term/-term")
        );
    }

    #[test]
    fn the_help_line_names_the_offset_and_the_min_score_flag_when_both_rules_dropped_rows() {
        let budget = crate::budget::Budget { max_results: 5, ..crate::budget::Budget::default() };
        let scores = [vec![1.0; 9], vec![0.1]].concat();
        assert_eq!(
            help_line(&scores, &budget).as_deref(),
            Some(
                "showing 5 of 10; next: --offset 5, --min-score 0 for the 1 row below relevance 30, or refine with +term/-term"
            )
        );
    }

    #[test]
    fn the_help_line_names_the_next_offset_when_the_tokens_ran_out_before_the_rows() {
        let budget = crate::budget::Budget { max_tokens: 20, ..crate::budget::Budget::default() };
        assert_eq!(
            help_line(&[1.0, 0.9, 0.8], &budget).as_deref(),
            Some("showing 1 of 3; next: --offset 1, or refine with +term/-term")
        );
    }

    #[test]
    fn the_help_line_names_the_max_tokens_flag_when_one_row_is_larger_than_the_whole_budget() {
        let budget = crate::budget::Budget { max_tokens: 1, ..crate::budget::Budget::default() };
        let ranked = scored_blocks(&[1.0, 0.9, 0.8]);
        let view = SearchView::default();
        let texts = search_row_texts(&ranked, view.snippet_lines);
        let rendered = render_search(&crate::budget::apply_budget(ranked, 3, &budget, &texts, Vec::new()), &view);
        assert!(
            rendered.contains("\"showing 0 of 3; --max-tokens N for more, or refine with +term/-term\""),
            "got: {rendered}"
        );
    }

    #[test]
    fn the_first_page_of_thirty_one_names_offset_eight() {
        let budget = crate::budget::Budget { max_results: 8, ..crate::budget::Budget::default() };
        assert_eq!(
            help_line(&[1.0; 31], &budget).as_deref(),
            Some("showing 8 of 31; next: --offset 8, or refine with +term/-term")
        );
    }

    #[test]
    fn a_middle_page_names_the_offset_after_its_last_row() {
        let budget = crate::budget::Budget { max_results: 8, offset: 8, ..crate::budget::Budget::default() };
        assert_eq!(
            help_line(&[1.0; 31], &budget).as_deref(),
            Some("showing 8 of 31; next: --offset 16, or refine with +term/-term")
        );
    }

    #[test]
    fn the_last_page_names_no_next_offset() {
        let budget = crate::budget::Budget { max_results: 8, offset: 24, ..crate::budget::Budget::default() };
        assert_eq!(help_line(&[1.0; 31], &budget).as_deref(), Some("showing 7 of 31; refine with +term/-term"));
    }

    #[test]
    fn the_last_page_of_the_kept_rows_still_names_the_min_score_flag() {
        let budget = crate::budget::Budget { max_results: 8, offset: 8, ..crate::budget::Budget::default() };
        let scores = [vec![1.0; 12], vec![0.1; 3]].concat();
        assert_eq!(
            help_line(&scores, &budget).as_deref(),
            Some("showing 4 of 15; --min-score 0 for the 3 rows below relevance 30, or refine with +term/-term")
        );
    }

    #[test]
    fn an_offset_past_the_last_row_says_so_with_the_count_and_prints_no_rows() {
        let budget = crate::budget::Budget { offset: 40, ..crate::budget::Budget::default() };
        let ranked = scored_blocks(&[1.0; 31]);
        let view = SearchView::default();
        let texts = search_row_texts(&ranked, view.snippet_lines);
        let rendered = render_search(&crate::budget::apply_budget(ranked, 31, &budget, &texts, Vec::new()), &view);
        assert_eq!(
            rendered,
            "search: []\n\
             totalCount: 31\n\
             help[1]: showing 0 of 31; offset 40 is past the last of 31 rows"
        );
    }

    #[test]
    fn an_offset_past_the_kept_rows_names_the_rows_below_the_cut() {
        let budget = crate::budget::Budget { offset: 9, ..crate::budget::Budget::default() };
        let scores = [vec![1.0; 9], vec![0.1; 2]].concat();
        assert_eq!(
            help_line(&scores, &budget).as_deref(),
            Some(
                "showing 0 of 11; offset 9 is past the last of 9 rows; --min-score 0 for the 2 rows below relevance 30"
            )
        );
    }

    #[test]
    fn the_hint_names_the_relevance_the_cut_was_set_at() {
        let scores = [vec![1.0; 9], vec![0.2]].concat();
        for (min_score, named) in [(0.5, "50"), (0.35, "35"), (1.0, "100")] {
            let budget = crate::budget::Budget { min_score, ..crate::budget::Budget::default() };
            assert_eq!(
                help_line(&scores, &budget),
                Some(format!(
                    "showing 9 of 10; --min-score 0 for the 1 row below relevance {named}, or refine with +term/-term"
                )),
                "min_score {min_score}"
            );
        }
    }

    #[test]
    fn the_help_line_does_not_name_min_score_once_the_relevance_cut_is_off() {
        let budget = crate::budget::Budget { max_results: 2, min_score: 0.0, ..crate::budget::Budget::default() };
        assert_eq!(
            help_line(&[1.0, 0.9, 0.1], &budget).as_deref(),
            Some("showing 2 of 3; next: --offset 2, or refine with +term/-term")
        );
    }

    #[test]
    fn a_result_nothing_was_cut_from_has_no_help_line() {
        assert_eq!(help_line(&[1.0, 0.9, 0.8], &crate::budget::Budget::default()), None);
    }

    #[test]
    fn a_budgeted_search_reports_the_cut() {
        use crate::budget::{Budget, apply_budget};
        use crate::types::{CodeBlock, RankedBlock, SymbolKind};
        use camino::Utf8PathBuf;

        let ranked: Vec<RankedBlock> = (1..=3)
            .map(|rank| RankedBlock {
                block: CodeBlock {
                    file: Utf8PathBuf::from(format!("src/f{rank}.rs")),
                    line_start: rank,
                    line_end: rank + 1,
                    node_kind: SymbolKind::Function,
                    span: 0..9,
                    parent_index: None,
                    code: "fn a() {}".into(),
                    symbol_signature: None,
                    signature_span: None,
                    where_start: None,
                    name: None,
                    matched_lines: Vec::new(),
                    parent: None,
                },
                final_score: 0.5,
                rank,
            })
            .collect();
        let budget = Budget { max_results: 2, ..Budget::default() };
        let view = SearchView { max_results: 2, ..SearchView::default() };
        let texts = search_row_texts(&ranked, view.snippet_lines);

        let rendered = render_search(&apply_budget(ranked, 3, &budget, &texts, Vec::new()), &view);
        assert_eq!(
            rendered,
            "search[2]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature,snippet,relevance}:\n  \
             src/f1.rs,1,2,function,null,null,null,100\n  \
             src/f2.rs,2,3,function,null,null,null,100\n\
             totalCount: 3\n\
             help[1]: \"showing 2 of 3; next: --offset 2, or refine with +term/-term\""
        );
    }

    // The other projection tests render one row each, which would not catch a projection that drops later rows.
    #[test]
    fn multi_row_flattening_search() {
        use crate::types::{CodeBlock, SearchResponse, SymbolKind};
        use camino::Utf8PathBuf;
        fn block(file: &str, line_start: usize, line_end: usize, rank: usize, final_score: f64) -> RankedBlock {
            RankedBlock {
                block: CodeBlock {
                    file: Utf8PathBuf::from(file),
                    line_start,
                    line_end,
                    node_kind: SymbolKind::Function,
                    span: 0..0,
                    parent_index: None,
                    code: "".into(),
                    symbol_signature: None,
                    signature_span: None,
                    where_start: None,
                    name: None,
                    matched_lines: Vec::new(),
                    parent: None,
                },
                final_score,
                rank,
            }
        }

        let search = SearchResponse {
            results: vec![
                block("src/one.rs", 1, 2, 1, 0.10),
                block("src/two.rs", 3, 4, 2, 0.20),
                block("src/three.rs", 5, 6, 3, 0.30),
            ],
            top_score: 0.30,
            total_blocks_before_truncation: 3,
            blocks_cut_by_relevance: 0,
            offset: 0,
            truncated: false,
            diagnostics: Vec::new(),
        };

        // The rows keep `results`' own order, though their scores rise.
        assert_eq!(
            render_search(&search, &SearchView::default()),
            "search[3]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature,snippet,relevance}:\n  \
             src/one.rs,1,2,function,null,null,null,33\n  \
             src/two.rs,3,4,function,null,null,null,67\n  \
             src/three.rs,5,6,function,null,null,null,100"
        );
    }

    #[test]
    fn relevance_is_a_percent_of_the_top_score_rounded_to_the_nearest_whole_number() {
        for (score, top, percent) in [
            (4.0, 4.0, 100),
            (2.0, 4.0, 50),
            (1.0, 3.0, 33),
            (2.0, 3.0, 67),
            (0.125, 1.0, 13),
            (0.124, 1.0, 12),
            (0.004, 1.0, 0),
            (0.3, 1.0, 30),
        ] {
            assert_eq!(relevance_percent(score, top), percent, "{score} of {top}");
        }
    }

    #[test]
    fn relevance_stays_within_zero_and_one_hundred() {
        assert_eq!(relevance_percent(5.0, 4.0), 100);
        assert_eq!(relevance_percent(-1.0, 4.0), 0);
    }

    #[test]
    fn relevance_is_one_hundred_for_every_row_when_the_top_score_is_not_positive() {
        for top in [0.0, -1.0, f64::NAN] {
            assert_eq!(relevance_percent(0.0, top), 100, "top {top}");
        }
        let response = SearchResponse {
            results: scored_blocks(&[0.0, 0.0]),
            top_score: 0.0,
            total_blocks_before_truncation: 2,
            blocks_cut_by_relevance: 0,
            offset: 0,
            truncated: false,
            diagnostics: Vec::new(),
        };
        assert_eq!(
            render_search(&response, &SearchView::default()),
            "search[2]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature,snippet,relevance}:\n  \
             src/f1.rs,1,2,function,null,null,null,100\n  \
             src/f2.rs,2,3,function,null,null,null,100\n\
             help[1]: \"rows are in path order: no row matched a ranked word (stop words such as return, and regex terms, \
             are not ranked); query identifier names to rank them\""
        );
    }

    #[test]
    fn ranked_rows_get_no_path_order_hint() {
        let response = SearchResponse {
            results: scored_blocks(&[1.0, 0.5]),
            top_score: 1.0,
            total_blocks_before_truncation: 2,
            blocks_cut_by_relevance: 0,
            offset: 0,
            truncated: false,
            diagnostics: Vec::new(),
        };
        assert_eq!(
            render_search(&response, &SearchView::default()),
            "search[2]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature,snippet,relevance}:\n  \
             src/f1.rs,1,2,function,null,null,null,100\n  \
             src/f2.rs,2,3,function,null,null,null,50"
        );
    }

    #[test]
    fn a_later_page_measures_relevance_against_the_top_of_the_whole_result() {
        let ranked = scored_blocks(&[1.0, 0.8, 0.6, 0.4]);
        let view = SearchView::default();
        let texts = search_row_texts(&ranked, view.snippet_lines);
        let budget = crate::budget::Budget { offset: 2, min_score: 0.0, ..crate::budget::Budget::default() };
        let page = crate::budget::apply_budget(ranked, 4, &budget, &texts, Vec::new());
        assert_eq!(
            render_search(&page, &view).lines().skip(1).take(2).collect::<Vec<_>>(),
            ["  src/f3.rs,3,4,function,null,null,null,60", "  src/f4.rs,4,5,function,null,null,null,40"]
        );
    }

    #[test]
    fn the_budgeted_row_texts_are_the_rows_that_print() {
        let ranked = scored_blocks(&[0.9, 0.45, 0.3]);
        let view = SearchView::default();
        let texts = search_row_texts(&ranked, view.snippet_lines);
        assert_eq!(
            texts,
            [
                "  src/f1.rs,1,2,function,null,null,null,100",
                "  src/f2.rs,2,3,function,null,null,null,50",
                "  src/f3.rs,3,4,function,null,null,null,33",
            ]
        );
        let budget = crate::budget::Budget::default();
        let response = crate::budget::apply_budget(ranked, 3, &budget, &texts, Vec::new());
        let printed: Vec<String> = render_search(&response, &view).lines().skip(1).map(str::to_owned).collect();
        assert_eq!(printed, texts);
    }

    #[test]
    fn the_rows_the_cut_drops_show_a_relevance_below_the_cut() {
        let scores = [vec![1.0; 8], vec![0.31, 0.29, 0.1]].concat();
        let ranked = scored_blocks(&scores);
        let view = SearchView::default();
        let texts = search_row_texts(&ranked, view.snippet_lines);
        let response =
            crate::budget::apply_budget(ranked, scores.len(), &crate::budget::Budget::default(), &texts, Vec::new());
        let shown: Vec<&str> = texts.iter().map(|text| text.rsplit(',').next().unwrap_or("")).collect();
        assert_eq!(shown[8..], ["31", "29", "10"]);
        assert_eq!(response.results.len(), 9);
        assert_eq!(response.blocks_cut_by_relevance, 2);
    }
}
fn io_error_code(kind: std::io::ErrorKind) -> michi::ErrorCode {
    use michi::ErrorCode;
    match kind {
        std::io::ErrorKind::NotFound => ErrorCode::NotFound,
        std::io::ErrorKind::PermissionDenied => ErrorCode::Forbidden,
        std::io::ErrorKind::NotADirectory => ErrorCode::InvalidInput,
        _ => ErrorCode::ExternalFailure,
    }
}

/// Classifies a walk error: an I/O failure by its kind, a bad glob as invalid input, anything else as external.
fn walk_error_code(source: &ignore::Error) -> michi::ErrorCode {
    match source.io_error() {
        Some(io_err) => io_error_code(io_err.kind()),
        None if matches!(source, ignore::Error::Glob { .. }) => michi::ErrorCode::InvalidInput,
        None => michi::ErrorCode::ExternalFailure,
    }
}

#[cfg(test)]
mod walk_tests {
    use super::*;

    fn io(kind: std::io::ErrorKind) -> ignore::Error {
        ignore::Error::Io(std::io::Error::new(kind, "x"))
    }

    #[test]
    fn a_glob_is_invalid_input_and_a_loop_is_an_external_failure() {
        let glob_err = ignore::overrides::OverrideBuilder::new(".").add("[").unwrap_err();
        assert_eq!(walk_error_code(&glob_err), michi::ErrorCode::InvalidInput);
        let loop_err =
            ignore::Error::Loop { ancestor: std::path::PathBuf::from("/a"), child: std::path::PathBuf::from("/a/b") };
        assert_eq!(walk_error_code(&loop_err), michi::ErrorCode::ExternalFailure);
    }

    #[test]
    fn an_io_error_maps_by_its_kind() {
        assert_eq!(walk_error_code(&io(std::io::ErrorKind::NotFound)), michi::ErrorCode::NotFound);
        assert_eq!(walk_error_code(&io(std::io::ErrorKind::PermissionDenied)), michi::ErrorCode::Forbidden);
        assert_eq!(walk_error_code(&io(std::io::ErrorKind::NotADirectory)), michi::ErrorCode::InvalidInput);
        assert_eq!(walk_error_code(&io(std::io::ErrorKind::AlreadyExists)), michi::ErrorCode::ExternalFailure);
    }

    #[test]
    fn a_wrapped_io_error_maps_by_its_kind() {
        let wrapped = ignore::Error::WithPath {
            path: std::path::PathBuf::from("x"),
            err: Box::new(io(std::io::ErrorKind::NotFound)),
        };
        assert_eq!(walk_error_code(&wrapped), michi::ErrorCode::NotFound);
    }
}

/// The most chars of one line of an error's cause that are shown. A regex error quotes its whole pattern, twice with
/// the line that points at the fault, so a long pattern would fill the output with itself.
const MAX_CAUSE_LINE_CHARS: usize = 256;

/// Cuts each line of each cause to [`MAX_CAUSE_LINE_CHARS`], and says in one hint how much was cut. The line that
/// names the fault is short, so it survives. michi lets causes only be appended, so the error is built again from
/// `full`'s code, message and retryability with the cut causes; `full` must not carry hints yet.
fn cut_long_cause_lines(full: &michi::DomainError) -> michi::DomainError {
    let (mut removed, mut original) = (0, 0);
    let mut cut_err = michi::DomainError::new(full.code(), full.message()).retryable(full.is_retryable());
    for cause in full.causes() {
        let lines: Vec<String> = cause
            .split('\n')
            .map(|line| {
                let cut = michi::truncate(line, MAX_CAUSE_LINE_CHARS);
                if cut.was_truncated() {
                    removed += cut.removed;
                    original += cut.original_chars;
                }
                cut.content
            })
            .collect();
        cut_err = cut_err.cause(lines.join("\n"));
    }
    if removed > 0 {
        cut_err = cut_err.hint(format!(
            "cut {removed} of {original} chars from cause lines longer than {MAX_CAUSE_LINE_CHARS}; shorten the query to \
             see the rest"
        ));
    }
    cut_err
}

/// What to try after a lookup found no declaration or identifier `name`, by what the files that hold its text can still
/// tell.
fn name_not_found_hint(name: &str, lookup: crate::types::NameLookup, files_mentioning: u64) -> String {
    use crate::types::NameLookup;
    let files = if files_mentioning == 1 { "file holds" } else { "files hold" };
    match (lookup, files_mentioning) {
        (NameLookup::Declaration | NameLookup::Identifier, 0) => format!(
            "no file holds `{name}`: names are case-sensitive and test files are read only with --tests; monokl \
             search {name} finds similar names"
        ),
        (NameLookup::Declaration, n) => format!(
            "{n} {files} `{name}` but none declares it: an import, a parameter or a variable inside a function is not \
             listed; monokl refs {name} shows where it is used"
        ),
        (NameLookup::Identifier, n) => {
            format!("{n} {files} `{name}` only in comments or strings; rg -nw {name} shows the lines")
        }
    }
}

/// An error with `diagnostics` as hints after its own, for a lookup that found nothing and also skipped or only partly
/// read some files, since those may be why.
pub fn render_error_with_diagnostics(error: &MonoklError, diagnostics: &[Diagnostic]) -> String {
    let mut domain_err = error.to_domain_error();
    let mut escaped = 0;
    for line in diagnostic_lines(diagnostics) {
        domain_err = domain_err.hint(sanitize::escape(&line, &mut escaped).into_owned());
    }
    if escaped > 0 {
        domain_err = domain_err.hint(sanitize::note(escaped));
    }
    domain_err.render(michi::OutputFormat::Text)
}

/// Converts an error into a [`michi::DomainError`] for agent output.
pub trait ToDomainError {
    /// Returns a short `snake_case` code that is distinct for each error kind.
    fn monokl_code(&self) -> &'static str;
    /// Converts the error, prefixing the message with [`monokl_code`](Self::monokl_code) and carrying its source chain
    /// as causes.
    fn to_domain_error(&self) -> michi::DomainError;
}

impl ToDomainError for MonoklError {
    fn monokl_code(&self) -> &'static str {
        match self {
            MonoklError::Io(_) => "io",
            MonoklError::Walk { .. } => "walk",
            MonoklError::RegexBuild(_) => "regex_build",
            MonoklError::NonUtf8Path { .. } => "non_utf8_path",
            MonoklError::TooManyTerms { .. } => "too_many_terms",
            MonoklError::QueryTooLong { .. } => "query_too_long",
            MonoklError::BlockNotFound { .. } => "block_not_found",
            MonoklError::NameNotFound { .. } => "name_not_found",
        }
    }

    fn to_domain_error(&self) -> michi::DomainError {
        use michi::ErrorCode;

        let code = match self {
            MonoklError::RegexBuild(_)
            | MonoklError::NonUtf8Path { .. }
            | MonoklError::TooManyTerms { .. }
            | MonoklError::QueryTooLong { .. } => ErrorCode::InvalidInput,
            MonoklError::Io(err) => io_error_code(err.io_kind()),
            MonoklError::Walk { source, .. } => walk_error_code(source),
            MonoklError::BlockNotFound { .. } | MonoklError::NameNotFound { .. } => ErrorCode::NotFound,
        };

        // The message and causes are escaped after from_error_with_causes, which redacts them and skips a cause the
        // message already holds, so only text that prints is counted. michi keeps them private, so the error is rebuilt
        // from the escaped text; nothing else is set on it yet.
        let raw = michi::DomainError::from_error_with_causes(code, self);
        let mut escaped = 0;
        let mut domain_err = michi::DomainError::new(code, sanitize::escape(raw.message(), &mut escaped).into_owned());
        for cause in raw.causes() {
            domain_err = domain_err.cause(sanitize::escape(cause, &mut escaped).into_owned());
        }
        // Prefixed last, so the comparison above ran against the unprefixed message.
        domain_err = domain_err.retryable(false).context(self.monokl_code());
        // Only a regex error quotes the query in its causes; any other cause is cut by nothing the query controls.
        domain_err = match self {
            MonoklError::RegexBuild(_) => cut_long_cause_lines(&domain_err),
            MonoklError::Io(_)
            | MonoklError::Walk { .. }
            | MonoklError::NonUtf8Path { .. }
            | MonoklError::TooManyTerms { .. }
            | MonoklError::QueryTooLong { .. }
            | MonoklError::BlockNotFound { .. }
            | MonoklError::NameNotFound { .. } => domain_err,
        };

        domain_err = match self {
            MonoklError::TooManyTerms { count, limit } => {
                domain_err.hint(format!("you supplied {count} terms; the limit is {limit}"))
            }
            MonoklError::QueryTooLong { bytes, limit } => {
                domain_err.hint(format!("your query is {bytes} bytes; the limit is {limit}"))
            }
            MonoklError::BlockNotFound { path, .. } => {
                // The message was redacted and escaped above; the hint repeats the path, so it gets both too.
                let path = michi::redact::redact_common_shapes(path.as_str());
                let path = sanitize::escape(&path, &mut escaped).into_owned();
                domain_err
                    .hint(format!("list the names it declares and their lines with: monokl symbols {path} --tests"))
            }
            MonoklError::NameNotFound { name, lookup, files_mentioning } => {
                let name = sanitize::escape(&michi::redact::redact_common_shapes(name), &mut escaped).into_owned();
                domain_err.hint(name_not_found_hint(&name, *lookup, *files_mentioning))
            }
            MonoklError::Io(_)
            | MonoklError::Walk { .. }
            | MonoklError::RegexBuild(_)
            | MonoklError::NonUtf8Path { .. } => domain_err,
        };
        if escaped > 0 {
            domain_err = domain_err.hint(sanitize::note(escaped));
        }

        domain_err
    }
}

#[cfg(test)]
mod error_tests {
    use super::*;
    use crate::types::BlockTarget;
    use camino::Utf8PathBuf;

    #[test]
    fn monokl_code_is_distinct_and_nonempty_per_variant() {
        let errs: Vec<MonoklError> = vec![
            MonoklError::Walk { path: Utf8PathBuf::from("/x"), source: ignore::Error::InvalidDefinition },
            grep_regex::RegexMatcherBuilder::new().build("(").unwrap_err().into(),
            MonoklError::NonUtf8Path { path: std::path::PathBuf::from("/bad") },
            MonoklError::TooManyTerms { count: 1, limit: 1 },
            MonoklError::QueryTooLong { bytes: 2, limit: 1 },
            MonoklError::BlockNotFound { path: Utf8PathBuf::from("a.ts"), target: BlockTarget::Name("a".to_owned()) },
        ];
        assert_eq!(errs.len(), 6);
        let codes: Vec<&str> = errs.iter().map(ToDomainError::monokl_code).collect();
        assert_eq!(
            codes,
            vec!["walk", "regex_build", "non_utf8_path", "too_many_terms", "query_too_long", "block_not_found"]
        );
        let mut dedup = codes.clone();
        dedup.sort_unstable();
        dedup.dedup();
        assert_eq!(dedup.len(), 6, "all monokl_code() values must be distinct");
        for c in &codes {
            assert!(!c.is_empty() && !c.contains(' '), "code must be non-empty with no whitespace: {c:?}");
        }
    }

    #[test]
    fn error_code_mapping() {
        assert_eq!(
            MonoklError::NonUtf8Path { path: std::path::PathBuf::from("/x") }.to_domain_error().code(),
            michi::ErrorCode::InvalidInput
        );

        // `Walk` is covered by the walk-specific tests.
        let regex_err: MonoklError = grep_regex::RegexMatcherBuilder::new().build("(").unwrap_err().into();
        assert_eq!(regex_err.to_domain_error().code(), michi::ErrorCode::InvalidInput);
        assert_eq!(
            MonoklError::TooManyTerms { count: 1, limit: 1 }.to_domain_error().code(),
            michi::ErrorCode::InvalidInput
        );
    }

    #[test]
    fn retryable_always_false_even_for_external_failure_codes() {
        let loop_err =
            ignore::Error::Loop { ancestor: std::path::PathBuf::from("/a"), child: std::path::PathBuf::from("/a/b") };
        let err = MonoklError::Walk { path: Utf8PathBuf::from("/x"), source: loop_err };
        let domain_err = err.to_domain_error();
        assert_eq!(domain_err.code(), michi::ErrorCode::ExternalFailure);
        assert!(!domain_err.is_retryable(), "monokl errors must never be retryable");
        assert_eq!(domain_err.class(), michi::ErrorClass::Internal, "must not classify as Transient");
    }

    #[test]
    fn head_is_the_variants_own_display_not_its_sources() {
        // `path` appears only in `Walk`'s own display text, never in the wrapped error's.
        let err = MonoklError::Walk { path: Utf8PathBuf::from("/some/root"), source: ignore::Error::InvalidDefinition };
        let domain_err = err.to_domain_error();
        assert!(domain_err.message().contains("/some/root"), "got: {}", domain_err.message());
        assert!(domain_err.message().starts_with("walk: walker error at /some/root"), "got: {}", domain_err.message());
    }

    // michi escapes line breaks when it renders, so a multi-line message stays whole and adds no rendered lines.
    #[test]
    fn multiline_message_is_kept_whole_and_renders_on_one_line() {
        let err = MonoklError::Walk {
            path: Utf8PathBuf::from("line one\nline two"),
            source: ignore::Error::InvalidDefinition,
        };
        let domain_err = err.to_domain_error();

        assert_eq!(domain_err.message(), "walk: walker error at line one\nline two");
        assert_eq!(domain_err.causes(), vec!["invalid definition (format is type:glob, e.g., html:*.html)"]);
        assert!(domain_err.hints().is_empty(), "got: {:?}", domain_err.hints());
        assert_eq!(
            domain_err.render(michi::OutputFormat::Text).lines().count(),
            4,
            "got: {}",
            domain_err.render(michi::OutputFormat::Text)
        );
    }

    // `ignore::Error` has no `source()`, so the chain is the one wrapped walker error.
    #[test]
    fn source_chain_becomes_causes_not_hints() {
        let source = ignore::Error::Io(std::io::Error::other("io line one\nio line two"));
        let err = MonoklError::Walk { path: Utf8PathBuf::from("/x"), source };
        let domain_err = err.to_domain_error();

        assert_eq!(domain_err.message(), "walk: walker error at /x");
        assert_eq!(domain_err.causes(), vec!["io line one\nio line two"]);
        assert!(domain_err.hints().is_empty(), "got: {:?}", domain_err.hints());
    }

    // `Io` is transparent, so its message already is `FileIoError`'s; the cause is the `io::Error` beneath it, once.
    #[test]
    fn io_cause_is_the_wrapped_io_error_once() {
        let err: MonoklError = crate::file_io::FileIoError::read("/x", std::io::Error::other("boom")).into();
        let domain_err = err.to_domain_error();

        assert_eq!(domain_err.message(), "io: failed to read /x");
        assert_eq!(domain_err.causes(), vec!["boom"]);
    }

    // The path comes from the command line, so a credential-shaped value in it is removed from the error text.
    #[test]
    fn a_credential_in_a_path_is_redacted_in_the_message_and_the_cause() {
        let err: MonoklError =
            crate::file_io::FileIoError::read("./token=abc", std::io::Error::other("bad Authorization: Bearer xyz"))
                .into();
        let domain_err = err.to_domain_error();

        assert_eq!(domain_err.message(), "io: failed to read ./token=[REDACTED]");
        assert_eq!(domain_err.causes(), vec!["bad Authorization: Bearer [REDACTED]"]);
    }

    #[test]
    fn too_many_terms_enrichment() {
        let err = MonoklError::TooManyTerms { count: 12, limit: 8 };
        let domain_err = err.to_domain_error();
        assert!(
            domain_err.hints().iter().any(|h| h.as_str() == "you supplied 12 terms; the limit is 8"),
            "got: {:?}",
            domain_err.hints()
        );
        assert!(domain_err.get_recovery().is_none(), "search has no maxTerms flag to recover with");
    }

    #[test]
    fn query_too_long_enrichment() {
        let domain_err = MonoklError::QueryTooLong { bytes: 5000, limit: 4096 }.to_domain_error();
        assert_eq!(domain_err.code(), michi::ErrorCode::InvalidInput);
        assert_eq!(domain_err.message(), "query_too_long: query is too long: 5000 bytes > 4096");
        let hints: Vec<&str> = domain_err.hints().iter().map(michi::Hint::as_str).collect();
        assert_eq!(hints, ["your query is 5000 bytes; the limit is 4096"]);
    }

    #[test]
    fn a_missing_block_is_not_found_and_names_the_command_that_lists_the_file() {
        let line = std::num::NonZeroUsize::MIN.saturating_add(3);
        let err = MonoklError::BlockNotFound { path: Utf8PathBuf::from("src/a.rs"), target: BlockTarget::Line(line) };
        assert_eq!(
            err.to_domain_error().render(michi::OutputFormat::Text),
            "error: not_found\nmessage: \"block_not_found: no block at line 4 in src/a.rs\"\nexit_code: 1\n\
             help[1]: \"list the names it declares and their lines with: monokl symbols src/a.rs --tests\""
        );
    }

    #[test]
    fn the_hint_of_a_missing_block_redacts_and_escapes_the_path_as_the_message_does() {
        let path = Utf8PathBuf::from("a\u{202e}/token=abc");
        let err = MonoklError::BlockNotFound { path, target: BlockTarget::Name("a".to_owned()) };
        let domain_err = err.to_domain_error();
        assert_eq!(domain_err.message(), "block_not_found: no block named `a` in a\\u{202e}/token=[REDACTED]");
        let hints: Vec<&str> = domain_err.hints().iter().map(michi::Hint::as_str).collect();
        assert_eq!(
            hints,
            [
                "list the names it declares and their lines with: monokl symbols a\\u{202e}/token=[REDACTED] --tests",
                "2 invisible or control characters are shown as \\u{XXXX} escapes"
            ]
        );
    }

    #[test]
    fn a_long_pattern_in_a_regex_error_is_cut_and_the_fault_is_kept() {
        let pattern = "(".repeat(1000);
        let err: MonoklError = grep_regex::RegexMatcherBuilder::new().build(&pattern).unwrap_err().into();
        let domain_err = err.to_domain_error();
        let cause = domain_err.causes().first().unwrap();
        assert!(cause.lines().all(|line| line.chars().count() <= MAX_CAUSE_LINE_CHARS), "got: {cause}");
        assert_eq!(cause.lines().last(), Some("error: unclosed group"));
        let hints: Vec<&str> = domain_err.hints().iter().map(michi::Hint::as_str).collect();
        assert_eq!(
            hints,
            ["cut 1504 of 2014 chars from cause lines longer than 256; shorten the query to see the rest"]
        );
    }

    #[test]
    fn a_long_path_in_a_walk_error_is_not_cut() {
        let long = format!("/{}", "d".repeat(1000));
        let source = ignore::Error::WithPath {
            path: std::path::PathBuf::from(&long),
            err: Box::new(ignore::Error::Io(std::io::Error::from(std::io::ErrorKind::PermissionDenied))),
        };
        let domain_err = MonoklError::Walk { path: Utf8PathBuf::from("/x"), source }.to_domain_error();
        assert_eq!(domain_err.causes().len(), 1);
        assert!(domain_err.causes()[0].starts_with(&long), "got: {:?}", domain_err.causes());
        assert!(
            domain_err.hints().iter().all(|hint| !hint.as_str().contains("shorten the query")),
            "got: {:?}",
            domain_err.hints()
        );
    }

    #[test]
    fn a_short_regex_error_is_shown_whole() {
        let err: MonoklError = grep_regex::RegexMatcherBuilder::new().build("(").unwrap_err().into();
        let domain_err = err.to_domain_error();
        assert_eq!(domain_err.causes(), ["regex parse error:\n    (?:()\n    ^\nerror: unclosed group"]);
        assert!(domain_err.hints().is_empty(), "got: {:?}", domain_err.hints());
    }

    #[test]
    fn a_file_as_the_search_root_is_invalid_input() {
        let io_err = ignore::Error::Io(std::io::Error::from(std::io::ErrorKind::NotADirectory));
        let err = MonoklError::Walk { path: Utf8PathBuf::from("/x/a.ts"), source: io_err };
        let domain_err = err.to_domain_error();
        assert_eq!(domain_err.code(), michi::ErrorCode::InvalidInput);
        assert!(domain_err.message().contains("/x/a.ts"), "got: {}", domain_err.message());
    }

    #[test]
    fn remaining_variants_get_no_enrichment_beyond_head() {
        let err = MonoklError::NonUtf8Path { path: std::path::PathBuf::from("/bad") };
        let domain_err = err.to_domain_error();
        assert!(domain_err.hints().is_empty(), "got: {:?}", domain_err.hints());
        assert!(domain_err.causes().is_empty(), "got: {:?}", domain_err.causes());
        assert!(domain_err.get_recovery().is_none());
    }

    #[test]
    fn walk_glob_maps_to_invalid_input() {
        let glob_err = ignore::overrides::OverrideBuilder::new(".").add("[").unwrap_err();
        assert!(matches!(glob_err, ignore::Error::Glob { .. }), "expected a bare Glob error, got: {glob_err:?}");
        let err = MonoklError::Walk { path: Utf8PathBuf::from("/x"), source: glob_err };
        assert_eq!(err.to_domain_error().code(), michi::ErrorCode::InvalidInput);
    }

    #[test]
    fn walk_io_not_found_maps_to_not_found() {
        let io_err = ignore::Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, "gone"));
        let err = MonoklError::Walk { path: Utf8PathBuf::from("/x"), source: io_err };
        assert_eq!(err.to_domain_error().code(), michi::ErrorCode::NotFound);
    }

    #[test]
    fn walk_loop_maps_to_external_failure() {
        let loop_err =
            ignore::Error::Loop { ancestor: std::path::PathBuf::from("/a"), child: std::path::PathBuf::from("/a/b") };
        let err = MonoklError::Walk { path: Utf8PathBuf::from("/x"), source: loop_err };
        assert_eq!(err.to_domain_error().code(), michi::ErrorCode::ExternalFailure);
    }
}

#[cfg(test)]
mod escape_tests {
    use super::*;
    use crate::types::{CodeBlock, DiagnosticKind, SymbolKind};
    use camino::Utf8PathBuf;
    use proptest::prelude::*;

    fn row(file: &str, code: &str) -> RankedBlock {
        RankedBlock {
            block: CodeBlock {
                file: Utf8PathBuf::from(file),
                line_start: 1,
                line_end: 2,
                node_kind: SymbolKind::Function,
                span: 0..code.len(),
                parent_index: None,
                code: code.into(),
                symbol_signature: Some("function needle()".to_owned()),
                signature_span: Some(0..17),
                where_start: None,
                name: None,
                matched_lines: vec![2],
                parent: None,
            },
            final_score: 1.0,
            rank: 1,
        }
    }

    fn response(results: Vec<RankedBlock>, diagnostics: Vec<Diagnostic>) -> SearchResponse {
        SearchResponse {
            total_blocks_before_truncation: results.len(),
            results,
            top_score: 1.0,
            blocks_cut_by_relevance: 0,
            offset: 0,
            truncated: false,
            diagnostics,
        }
    }

    #[test]
    fn hidden_characters_in_a_file_name_and_a_snippet_print_as_escapes_and_are_counted() {
        let rendered = render_search(
            &response(
                vec![row("bidi\u{202e}st.ts", "function needle() {\n  return \"a\u{e0041}\u{200b}b\";")],
                Vec::new(),
            ),
            &SearchView::default(),
        );
        assert_eq!(
            rendered,
            r#"search[1]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature,snippet,relevance}:
  "bidi\\u{202e}st.ts",1,2,function,null,function needle(),"2: return \"a\\u{e0041}\\u{200b}b\";",100
help[1]: "3 invisible or control characters are shown as \\u{XXXX} escapes""#
        );
    }

    #[test]
    fn a_hidden_character_in_a_diagnostic_file_name_prints_as_an_escape_and_is_counted() {
        let diagnostics = vec![Diagnostic {
            kind: DiagnosticKind::Skipped,
            path: Some("a\u{9b}31m.ts".into()),
            message: "unreadable".to_owned(),
        }];
        let rendered = render_search(
            &response(vec![row("a.ts", "function needle() {\n  x();")], diagnostics),
            &SearchView::default(),
        );
        assert_eq!(
            rendered,
            r#"search[1]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature,snippet,relevance}:
  a.ts,1,2,function,null,function needle(),"2: x();",100
help[2]: "1 file skipped: unreadable: a\\u{009b}31m.ts","1 invisible or control character is shown as a \\u{XXXX} escape""#
        );
    }

    #[test]
    fn output_with_nothing_hidden_has_no_escape_note() {
        let rendered = render_search(
            &response(vec![row("日本.ts", "function needle() {\n  return \"👨\u{200d}👩 café\";")], Vec::new()),
            &SearchView::default(),
        );
        assert_eq!(
            rendered,
            "search[1]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature,snippet,relevance}:\n  \
             日本.ts,1,2,function,null,function needle(),\"2: return \\\"👨\u{200d}👩 café\\\";\",100"
        );
    }

    #[test]
    fn the_row_texts_the_budget_measures_hold_the_escapes_that_print() {
        let blocks = vec![row("a\u{e0041}.ts", "function needle() {\n  x();")];
        assert_eq!(
            search_row_texts(&blocks, DEFAULT_SNIPPET_LINES),
            [r#"  "a\\u{e0041}.ts",1,2,function,null,function needle(),"2: x();",100"#]
        );
    }

    #[test]
    fn a_hidden_character_in_an_error_prints_as_an_escape_and_is_counted() {
        let error: MonoklError =
            crate::file_io::FileIoError::read("dir\u{2066}x/a.ts", std::io::Error::other("boom")).into();
        assert_eq!(
            error.to_domain_error().render(michi::OutputFormat::Text),
            r#"error: external_failure
message: "io: failed to read dir\\u{2066}x/a.ts"
causes[1]: boom
exit_code: 1
help[1]: "1 invisible or control character is shown as a \\u{XXXX} escape""#
        );
    }

    fn any_text() -> impl Strategy<Value = String> {
        proptest::collection::vec(
            prop_oneof![
                any::<char>(),
                (0x80u32..=0x9f).prop_map(|c| char::from_u32(c).unwrap_or('x')),
                (0x2000u32..=0x206f).prop_map(|c| char::from_u32(c).unwrap_or('x')),
                (0xe0000u32..=0xe01ef).prop_map(|c| char::from_u32(c).unwrap_or('x')),
                Just('\u{feff}'),
                Just('👨'),
            ],
            0..40,
        )
        .prop_map(|chars| chars.into_iter().collect())
    }

    /// The characters no output may hold, listed apart from the escape's own rule so the property checks it.
    fn forbidden(c: char) -> bool {
        matches!(
            u32::from(c),
            0x80..=0x9f | 0x200b..=0x200f | 0x2028..=0x202e | 0x2060 | 0x2066..=0x2069 | 0xfeff | 0xe0000..=0xe007f
        )
    }

    proptest! {
        #[test]
        fn no_rendered_search_holds_a_hidden_character(file in any_text(), line in any_text(), message in any_text()) {
            let diagnostics = vec![Diagnostic { kind: DiagnosticKind::Skipped, path: Some(file.clone().into()), message }];
            let rendered = render_search(
                &response(vec![row(&format!("{file}.ts"), &format!("function needle() {{\n  {line}"))], diagnostics),
                &SearchView::default(),
            );
            let chars: Vec<char> = rendered.chars().collect();
            for (i, &c) in chars.iter().enumerate() {
                // The one documented exception: a zero-width joiner may stay between two emoji. Which symbols count as
                // emoji is the escape's own table, so the property only asks that both neighbours be visible non-ASCII
                // characters; a joiner at an edge, beside ASCII or beside another hidden character is never kept. The
                // sanitizer's unit tests pin that one between letters of any script is escaped.
                let visible_symbol = |n: Option<&char>| n.is_some_and(|&n| !n.is_ascii() && !forbidden(n));
                let joins_symbols = c == '\u{200d}' && i > 0 && visible_symbol(chars.get(i - 1)) && visible_symbol(chars.get(i + 1));
                prop_assert!(!forbidden(c) || joins_symbols, "{:?} at {i} in {rendered:?}", c);
            }
        }
    }
}

#[cfg(test)]
mod symbols_tests {
    use camino::Utf8PathBuf;

    use super::*;
    use crate::types::{DiagnosticKind, ParentContext, SymbolKind};

    fn symbol(name: &str, line: usize, parent: Option<&str>) -> CodeBlock {
        let code = format!("function {name}() {{}}");
        CodeBlock {
            file: Utf8PathBuf::from("src/a.ts"),
            line_start: line,
            line_end: line + 2,
            node_kind: if parent.is_some() { SymbolKind::Method } else { SymbolKind::Function },
            span: 0..code.len(),
            parent_index: parent.map(|_| 0),
            name: Some(name.to_owned()),
            symbol_signature: Some(format!("function {name}()")),
            signature_span: Some(0..code.len()),
            where_start: None,
            code: code.into(),
            matched_lines: Vec::new(),
            parent: parent.map(|name| ParentContext { kind: SymbolKind::Class, name: name.to_owned() }),
        }
    }

    fn page<'a>(rows: &'a [CodeBlock], total: usize, offset: usize, diagnostics: &'a [Diagnostic]) -> String {
        render_symbols(&SymbolsPage { rows, total, offset, diagnostics })
    }

    #[test]
    fn a_whole_listing_is_a_table_with_no_count_or_hint() {
        let rows = [symbol("alpha", 1, None), symbol("beta", 4, Some("Holder"))];
        assert_eq!(
            page(&rows, 2, 0, &[]),
            "symbols[2]{file,lineStart,lineEnd,nodeKind,parent,name,symbolSignature}:\n  \
             src/a.ts,1,3,function,null,alpha,function alpha()\n  \
             src/a.ts,4,6,method,class Holder,beta,function beta()"
        );
    }

    #[test]
    fn a_cut_listing_counts_the_symbols_and_names_the_next_offset() {
        let rows = [symbol("beta", 4, None)];
        assert_eq!(
            page(&rows, 5, 2, &[]),
            "symbols[1]{file,lineStart,lineEnd,nodeKind,parent,name,symbolSignature}:\n  \
             src/a.ts,4,6,function,null,beta,function beta()\ntotalCount: 5\nhelp[1]: \"showing 1 of 5; next: --offset 3\""
        );
    }

    #[test]
    fn the_last_page_says_it_is_the_last() {
        let rows = [symbol("beta", 4, None)];
        assert_eq!(
            page(&rows, 3, 2, &[]),
            "symbols[1]{file,lineStart,lineEnd,nodeKind,parent,name,symbolSignature}:\n  \
             src/a.ts,4,6,function,null,beta,function beta()\ntotalCount: 3\nhelp[1]: showing 1 of 3; last page"
        );
    }

    #[test]
    fn an_offset_past_the_end_says_how_many_rows_there_are() {
        assert_eq!(
            page(&[], 2, 5, &[]),
            "symbols: []\ntotalCount: 2\nhelp[1]: showing 0 of 2; offset 5 is past the last of 2 rows"
        );
    }

    #[test]
    fn a_first_row_larger_than_the_token_budget_names_the_max_tokens_flag() {
        assert_eq!(
            page(&[], 2, 0, &[]),
            "symbols: []\ntotalCount: 2\nhelp[1]: showing 0 of 2; --max-tokens N for more"
        );
    }

    #[test]
    fn diagnostics_follow_the_rows_and_an_escaped_character_is_counted() {
        let rows = [symbol("al\u{202e}pha", 1, None)];
        let diagnostics = [Diagnostic {
            kind: DiagnosticKind::Skipped,
            path: Some(Utf8PathBuf::from("notes.md")),
            message: "no analyzer for this file".to_owned(),
        }];
        let text = page(&rows, 1, 0, &diagnostics);
        let help = text.lines().last().unwrap();
        assert_eq!(
            help,
            "help[2]: \"1 file skipped: no analyzer for this file: notes.md\",\"2 invisible or control characters are shown as \\\\u{XXXX} escapes\""
        );
    }

    #[test]
    fn row_texts_are_the_rows_the_table_prints() {
        let rows = [symbol("alpha", 1, None), symbol("beta", 4, Some("Holder"))];
        let table = page(&rows, 2, 0, &[]);
        let printed: Vec<&str> = table.lines().skip(1).collect();
        assert_eq!(symbol_row_texts(&rows), printed);
    }

    #[test]
    fn max_symbol_rows_is_the_most_rows_one_michi_table_of_symbol_columns_holds() {
        assert!(MAX_SYMBOL_ROWS * SYMBOLS_FIELDS.len() <= michi::toon::MAX_CELLS);
        assert!((MAX_SYMBOL_ROWS + 1) * SYMBOLS_FIELDS.len() > michi::toon::MAX_CELLS);
    }
}

#[cfg(test)]
mod extract_tests {
    use camino::Utf8PathBuf;

    use super::*;
    use crate::types::{DiagnosticKind, ParentContext, SymbolKind};

    fn block(name: &str, line: usize, code: &str) -> CodeBlock {
        CodeBlock {
            file: Utf8PathBuf::from("src/a.rs"),
            line_start: line,
            line_end: line + code.lines().count() - 1,
            node_kind: SymbolKind::Method,
            span: 0..code.len(),
            parent_index: Some(0),
            name: Some(name.to_owned()),
            symbol_signature: None,
            signature_span: None,
            where_start: None,
            code: code.into(),
            matched_lines: Vec::new(),
            parent: Some(ParentContext { kind: SymbolKind::Impl, name: "Cart".to_owned() }),
        }
    }

    fn page<'a>(rows: &'a [CodeBlock], total: usize, offset: usize, diagnostics: &'a [Diagnostic]) -> String {
        render_extract(&SymbolsPage { rows, total, offset, diagnostics })
    }

    #[test]
    fn a_block_prints_its_whole_code_in_one_cell_with_its_place() {
        let rows = [block("new", 4, "pub fn new() -> Self {\n        Cart { \"a\": 1 }\n    }")];
        assert_eq!(
            page(&rows, 1, 0, &[]),
            "extract[1]{file,lineStart,lineEnd,nodeKind,parent,name,code}:\n  \
             src/a.rs,4,6,method,impl Cart,new,\"pub fn new() -> Self {\\n        Cart { \\\"a\\\": 1 }\\n    }\""
        );
    }

    #[test]
    fn no_code_cell_is_cut_however_long_and_the_row_text_the_budget_measures_is_the_printed_row() {
        let code = format!("fn long() {{\n{}\n}}", "    x();\n".repeat(400));
        let rows = [block("long", 1, &code)];
        let printed = page(&rows, 1, 0, &[]);
        assert!(!printed.contains("truncated"), "got: {printed}");
        assert_eq!(printed.lines().nth(1).map(str::len), Some(extract_row_texts(&rows)[0].len()));
        assert_eq!(extract_row_texts(&rows), printed.lines().skip(1).collect::<Vec<_>>());
    }

    #[test]
    fn a_cut_page_names_the_next_offset_and_diagnostics_follow() {
        let rows = [block("new", 4, "fn new() {}")];
        let diagnostics = [Diagnostic {
            kind: DiagnosticKind::Skipped,
            path: Some(Utf8PathBuf::from("notes.md")),
            message: "no analyzer for this file".to_owned(),
        }];
        assert_eq!(
            page(&rows, 3, 0, &diagnostics),
            "extract[1]{file,lineStart,lineEnd,nodeKind,parent,name,code}:\n  \
             src/a.rs,4,4,method,impl Cart,new,\"fn new() {}\"\ntotalCount: 3\n\
             help[2]: \"showing 1 of 3; next: --offset 1\",\"1 file skipped: no analyzer for this file: notes.md\""
        );
    }

    #[test]
    fn a_hidden_character_in_code_prints_as_an_escape_and_is_counted() {
        let rows = [block("a", 1, "fn a() { \"\u{202e}\" }")];
        assert_eq!(
            page(&rows, 1, 0, &[]),
            "extract[1]{file,lineStart,lineEnd,nodeKind,parent,name,code}:\n  \
             src/a.rs,1,1,method,impl Cart,a,\"fn a() { \\\"\\\\u{202e}\\\" }\"\n\
             help[1]: \"1 invisible or control character is shown as a \\\\u{XXXX} escape\""
        );
    }

    #[test]
    fn max_extract_rows_is_the_most_rows_one_michi_table_of_extract_columns_holds() {
        assert!(MAX_EXTRACT_ROWS * EXTRACT_FIELDS.len() <= michi::toon::MAX_CELLS);
        assert!((MAX_EXTRACT_ROWS + 1) * EXTRACT_FIELDS.len() > michi::toon::MAX_CELLS);
    }

    #[test]
    fn token_counts_print_one_row_per_file_and_the_total() {
        let (a, b) = (Utf8PathBuf::from("a.ts"), Utf8PathBuf::from("b.ts"));
        let diagnostics = [Diagnostic {
            kind: DiagnosticKind::Skipped,
            path: Some(Utf8PathBuf::from("src")),
            message: "is a directory; name the files in it".to_owned(),
        }];
        assert_eq!(
            render_token_counts(&[(Some(&a), 3), (Some(&b), 40)], &diagnostics),
            "tokens[2]{file,tokens}:\n  a.ts,3\n  b.ts,40\ntotalTokens: 43\n\
             help[1]: \"1 file skipped: is a directory; name the files in it: src\""
        );
    }

    #[test]
    fn standard_input_is_a_row_with_no_file() {
        assert_eq!(render_token_counts(&[(None, 4)], &[]), "tokens[1]{file,tokens}:\n  null,4\ntotalTokens: 4");
    }
}
