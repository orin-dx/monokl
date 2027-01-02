//! The core of `monokl search`, a query in and fully ranked and deduplicated blocks out, and of `monokl symbols`,
//! `monokl definition` and `monokl refs`.
//!
//! Nothing here caps, budgets, serializes or prints. Callers get every surviving block with the counts needed to
//! describe what was left out, and apply their own budget.

use std::fs::File;
use std::io::{self, Read};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use grep_matcher::Matcher;
use grep_regex::RegexMatcher;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::analysis::registry::AnalyzerRegistry;
use crate::analysis::{FileAnalysis, Language, LanguageAnalyzer, with_parse_threads};
use crate::dedup::dedup_blocks;
use crate::error::{MonoklError, Result};
use crate::file_io::FileIoError;
use crate::query::{Modifier, ParsedTerm, QueryPlan, parse};
use crate::rank::{DocStats, block_stats, file_coverage_boosts, file_path_boosts, rank_blocks_by_file};
use crate::text_search::{
    BATCH_FILES_PER_THREAD, DEFAULT_MAX_FILES, FileAccess, Incomplete, KeptText, MAX_FILE_BYTES, MAX_LINE_BYTES,
    MatchedPatterns, RETAINED_SOURCE_BYTES, Retention, TextSearchOptions, TextSearchResult, files_matching,
    matcher_builder, open_file, search_in_batches_with,
};
use crate::tokens::tokenize;
use crate::types::{CodeBlock, Diagnostic, DiagnosticKind, LineHit, RankedBlock};

mod definition;
mod extract;
mod named;
mod refs;
mod symbols;

pub use definition::definition;
pub use extract::{ExtractTarget, extract};
pub use named::NameRequest;
pub use refs::refs;
pub use symbols::{SymbolsRequest, symbols};

/// The longest query a search accepts, in bytes. A term's compiled form costs hundreds of bytes of memory per byte of
/// pattern (a 1 MB word took 794 MiB), and an error that quotes a pattern quotes all of it; real queries are a few
/// words, and 64 terms of 64 bytes still fit.
pub const MAX_QUERY_BYTES: usize = 4096;

/// What to search for and where.
#[derive(Clone, Copy, Debug)]
pub struct SearchRequest<'a> {
    /// The directory to search; it is canonicalized first.
    pub root: &'a Utf8Path,
    /// The query text, in the syntax `parse` reads, or a literal when `exact` is set; at most [`MAX_QUERY_BYTES`].
    pub query: &'a str,
    /// Treats the whole query as one literal term, operators and quotes included.
    pub exact: bool,
    /// Searches test files too, and test code inside source files: Rust items under `#[cfg(test)]` or `#[test]`.
    pub allow_tests: bool,
    /// Skips hidden files and what `.gitignore` and `.ignore` files exclude: inside the root and, within a git
    /// repository, in its parent directories up to the repository root.
    pub respect_ignore_files: bool,
    /// Restricts the search to one language; only TypeScript, JavaScript and Rust are supported.
    pub language: Option<Language>,
}

/// Everything a search found, best first and uncapped.
#[derive(Clone, Debug)]
pub struct SearchResult {
    /// Deduplicated blocks with 1-based, contiguous ranks.
    pub ranked: Vec<RankedBlock>,
    /// Files an analyzer owns with at least one line matching a positive term, kept or not.
    pub files_total: u64,
    /// Whether `files_total` exceeded the file ceiling, so some matching files were never examined.
    pub ceiling_hit: bool,
    /// What was skipped or only partly understood, in a deterministic order.
    pub diagnostics: Vec<Diagnostic>,
}

impl SearchResult {
    fn empty() -> Self {
        Self { ranked: Vec::new(), files_total: 0, ceiling_hit: false, diagnostics: Vec::new() }
    }

    fn skipped(message: impl Into<String>) -> Self {
        Self { diagnostics: vec![skipped(None, message)], ..Self::empty() }
    }
}

/// Runs a search over `request.root` and returns ranked blocks.
///
/// Text search finds the lines matching the query's positive terms; files with a line matching an excluded term, or
/// lacking a match for a required term, drop out. Each remaining file goes to the analyzer that owns it, and only
/// blocks containing a matching line are kept, ranked with BM25 and deduplicated. A matching line belongs to the
/// smallest block containing it, so a class or object literal keeps only the matches outside its members and is
/// dropped when it has none. Files no analyzer supports, or that `language` excludes, are never opened, counted or reported.
///
/// BM25 query terms are the lowercase [`tokenize`] output of each non-excluded literal term. Regex terms select
/// lines but add no BM25 terms. A query with only excluded terms has nothing to
/// search for and returns an empty result with one `Skipped` diagnostic.
///
/// # Errors
///
/// - [`MonoklError::TooManyTerms`] if the query has too many terms.
/// - [`MonoklError::RegexBuild`] if any term is not a valid regex; no file is read first.
/// - [`MonoklError::Io`] or [`MonoklError::NonUtf8Path`] if `request.root` cannot be canonicalized.
/// - [`MonoklError::Walk`] if the root is not a listable directory.
///
/// # Examples
///
/// ```
/// use camino::Utf8Path;
/// use monokl::analysis::registry::AnalyzerRegistry;
/// use monokl::pipeline::{SearchRequest, search};
///
/// let dir = tempfile::tempdir()?;
/// std::fs::write(dir.path().join("a.ts"), "const alpha = 1;\n")?;
/// let root = Utf8Path::from_path(dir.path()).ok_or("temp dir is not UTF-8")?;
/// let request = SearchRequest {
///     root,
///     query: "alpha",
///     exact: false,
///     allow_tests: false,
///     respect_ignore_files: true,
///     language: None,
/// };
///
/// // With no analyzer registered, no file is owned, so none is searched.
/// let result = search(&AnalyzerRegistry::new(Vec::new()), &request)?;
/// assert_eq!(result.files_total, 0);
/// assert!(result.ranked.is_empty());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn search(registry: &AnalyzerRegistry, request: &SearchRequest<'_>) -> Result<SearchResult> {
    search_with_timeout(registry, request, None)
}

/// [`search`] that stops after `timeout` and returns what it has, or runs to completion when `timeout` is `None`.
///
/// The clock starts when the call does. It is checked between files while text search runs and between batches of files
/// while the matching files are analyzed. A `timeout` too long to add to the clock never expires. Both stages always
/// finish their first batch, so even a zero timeout returns the best blocks of the first files reached. A search that
/// stopped early carries one `Warning` diagnostic with no path saying how many of how many files were reached, so a
/// partial result is never mistaken for a complete one. Partial results are the only output that can differ between
/// runs: which files are reached depends on speed. A `-term` exclusion is checked only in the files text search found
/// matching, and one of them not checked before the deadline is dropped.
///
/// Bounds: text search reads at most [`MAX_FILE_BYTES`] per file, and analysis reads no file larger than that either;
/// an oversize file is not read and is reported as one grouped `Skipped` diagnostic. A matching file of at most
/// 256 KiB is read whole once, and analysis uses those bytes instead of opening it again; the kept bytes total at most
/// 16 MiB over all files, and a matching file past that is opened again, so the budget changes cost and never output.
/// The walk that lists the files is not interrupted, and a batch in progress finishes.
///
/// # Errors
///
/// Those of [`search`].
pub fn search_with_timeout(
    registry: &AnalyzerRegistry,
    request: &SearchRequest<'_>,
    timeout: Option<Duration>,
) -> Result<SearchResult> {
    search_with_ceiling(registry, request, DEFAULT_MAX_FILES, timeout)
}

/// A file that survived text search: its matching lines, and its text when text search kept it.
struct Survivor<'a> {
    path: &'a Utf8Path,
    hits: &'a [LineHit],
    text: Option<Vec<u8>>,
}

/// A block annotated with its matches, and its BM25 statistics for the query's terms.
type Candidate = (CodeBlock, DocStats);

/// How many files each thread analyzes per batch. The deadline is checked between batches, and a batch ends in a wait
/// for its slowest file.
const ANALYSIS_FILES_PER_THREAD: usize = 32;

/// [`search_with_timeout`] with the file ceiling as a parameter, so tests can reach it without 100,000 files.
fn search_with_ceiling(
    registry: &AnalyzerRegistry,
    request: &SearchRequest<'_>,
    max_files: usize,
    timeout: Option<Duration>,
) -> Result<SearchResult> {
    search_reading(registry, request, max_files, timeout, &FileSeams::default())
}

/// How a search gets at files, as parameters so tests can count the opens and reads, shrink the budget and size the text
/// search batches.
struct FileSeams<'a> {
    /// Opens a file for text search.
    open: &'a (dyn Fn(&Utf8Path) -> io::Result<File> + Sync),
    /// Reads a surviving file's source that text search did not keep.
    read: &'a (dyn Fn(&Utf8Path) -> io::Result<Source> + Sync),
    /// How many bytes of source text text search may keep for analysis.
    retain_bytes: usize,
    /// How many walked files text search takes per batch; `None` for the rayon width times [`BATCH_FILES_PER_THREAD`].
    search_batch: Option<usize>,
}

impl Default for FileSeams<'_> {
    fn default() -> Self {
        Self { open: &open_file, read: &read_source, retain_bytes: RETAINED_SOURCE_BYTES, search_batch: None }
    }
}

/// [`search_with_ceiling`] with the ways files are opened and read as parameters.
fn search_reading(
    registry: &AnalyzerRegistry,
    request: &SearchRequest<'_>,
    max_files: usize,
    timeout: Option<Duration>,
    seams: &FileSeams<'_>,
) -> Result<SearchResult> {
    // A timeout too long for the clock to represent never expires, so it is no deadline rather than an overflow panic.
    let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
    let SearchRequest { root, query, exact, allow_tests, respect_ignore_files, language } = *request;
    if let Some(language) = language
        && !registry.handles(language)
    {
        return Ok(SearchResult::skipped(format!("language {language:?} has no analyzer in this build")));
    }

    if query.len() > MAX_QUERY_BYTES {
        return Err(MonoklError::QueryTooLong { bytes: query.len(), limit: MAX_QUERY_BYTES });
    }
    let terms = if exact {
        if query.trim().is_empty() {
            Vec::new()
        } else {
            vec![ParsedTerm { modifier: Modifier::Optional, pattern: regex::escape(query), is_regex: false }]
        }
    } else {
        parse(query)?
    };
    let plan = QueryPlan::from_terms(terms);
    let patterns = plan.search_patterns();
    if patterns.is_empty() {
        return Ok(SearchResult::skipped("query has no positive terms; add a term without a leading `-`"));
    }

    // Every term, excluded ones too, compiles before any file is read, so an invalid one fails the whole query.
    let matchers = plan.terms.iter().map(|term| compile(&term.pattern)).collect::<Result<Vec<_>>>()?;
    let root = canonicalize(root)?;

    // A file no analyzer would read, or that `language` excludes, is never opened: it could not yield a block, and
    // counting it would let it use up the file ceiling.
    let wanted = |path: &Utf8Path| searchable(registry, language, path);
    // The text of matching files is kept, up to the budget, so a file is opened once for search and analysis.
    let retention = Retention::new(seams.retain_bytes);
    let access = FileAccess { open: seams.open, retention: Some(&retention) };
    let (found, mut retained, matched_patterns) = search_in_batches_with(
        &root,
        &patterns,
        &TextSearchOptions { allow_tests, respect_ignore_files, max_files, deadline, ..TextSearchOptions::default() },
        &wanted,
        || seams.search_batch.unwrap_or_else(|| rayon::current_num_threads() * BATCH_FILES_PER_THREAD),
        &access,
    )?;
    let mut diagnostics = text_search_diagnostics(&found);
    let mut partial = found.incomplete.map(|reached| incomplete_diagnostic(timeout, "searching", reached, ""));

    // A survivor carries the text its file had when text search read it, when the budget had room for it, so the file is
    // not opened again.
    let mut survivors: Vec<Survivor<'_>> = found
        .hits
        .iter()
        .filter(|(_, hits)| plan.required.iter().all(|&i| hits.iter().any(|hit| matches_text(&matchers[i], &hit.text))))
        .map(|(path, hits)| Survivor { path, hits, text: retained.remove(path).map(KeptText::into_bytes) })
        .collect();
    // Only a file with a positive hit can be excluded, so the excluded terms are matched against the survivors alone,
    // in the text text search kept when it kept it. A file not reached before the deadline cannot be cleared, so it
    // is dropped.
    if !plan.excluded.is_empty() && !survivors.is_empty() {
        let excluded_patterns: Vec<&str> = plan.excluded.iter().map(|&i| plan.terms[i].pattern.as_str()).collect();
        let files: Vec<_> = survivors.iter().map(|survivor| (survivor.path, survivor.text.as_deref())).collect();
        let excluded = files_matching(&files, &excluded_patterns, MAX_FILE_BYTES, deadline, seams.open)?;
        let reached = excluded.iter().filter(|verdict| verdict.is_some()).count();
        if reached < survivors.len() && partial.is_none() {
            let reached = Incomplete { reached: reached as u64, total: survivors.len() as u64 };
            partial = Some(incomplete_diagnostic(timeout, "searching", reached, " for excluded terms"));
        }
        let mut verdicts = excluded.into_iter();
        survivors.retain(|_| verdicts.next() == Some(Some(false)));
    }
    // What the survivors did not take is dropped now, not held through analysis.
    drop(retained);
    // Files are analyzed on separate threads a batch at a time, but each result is kept in path order, so the output
    // never depends on which thread finished first. The deadline is checked between batches, never before the first.
    // The BM25 terms are known before any block is, so each block is counted for them as it is found and no token is
    // kept.
    let bm25_terms = bm25_terms(&plan);
    let bm25_terms: Vec<&str> = bm25_terms.iter().map(String::as_str).collect();
    let ctx = FileContext { registry, language, allow_tests, max_file_bytes: MAX_FILE_BYTES, bm25_terms: &bm25_terms };
    // Asking rayon for its width starts its pool, which a search with nothing to analyze must not do.
    let batch_size = if survivors.is_empty() { 1 } else { rayon::current_num_threads() * ANALYSIS_FILES_PER_THREAD };
    let mut candidates: Vec<Candidate> = Vec::new();
    // The threads that analyze are started once with the stack a parse needs, instead of one thread per file, and
    // only as many as there are files to give them.
    with_parse_threads(survivors.len(), || {
        let mut analyzed = 0_usize;
        for batch in survivors.chunks_mut(batch_size) {
            if analyzed > 0 && deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                let reached = Incomplete { reached: analyzed as u64, total: survivors.len() as u64 };
                partial = partial.take().or_else(|| Some(incomplete_diagnostic(timeout, "analyzing", reached, "")));
                break;
            }
            let per_file: Vec<(Vec<Candidate>, Vec<Diagnostic>)> = batch
                .par_iter_mut()
                .map(|survivor| {
                    let (mut blocks, mut file_diagnostics) = (Vec::new(), Vec::new());
                    let file = Survivor { text: survivor.text.take(), ..*survivor };
                    retrieve_blocks(&ctx, file, seams.read, &mut blocks, &mut file_diagnostics);
                    (blocks, file_diagnostics)
                })
                .collect();
            for (blocks, file_diagnostics) in per_file {
                candidates.extend(blocks);
                diagnostics.extend(file_diagnostics);
            }
            analyzed += batch.len();
        }
    });
    diagnostics.extend(partial);

    let df = document_frequencies(&candidates, &bm25_terms);
    let boosts = file_boosts(&candidates, &root, &patterns, &bm25_terms, &matched_patterns);
    let file_boost = |file: &Utf8Path| boosts.get(file).copied().unwrap_or(1.0);
    let ranked = dedup_blocks(rank_blocks_by_file(candidates, &bm25_terms, &df, &file_boost));

    Ok(SearchResult { ranked, files_total: found.files_total, ceiling_hit: found.ceiling_hit, diagnostics })
}

/// Compiles one term with the builder text search uses, so a term can never match or fail differently here.
fn compile(pattern: &str) -> Result<RegexMatcher> {
    Ok(matcher_builder().build(pattern)?)
}

fn canonicalize(root: &Utf8Path) -> Result<Utf8PathBuf> {
    let path = root.as_std_path().canonicalize().map_err(|source| FileIoError::read(root, source))?;
    Utf8PathBuf::from_path_buf(path).map_err(|path| MonoklError::NonUtf8Path { path })
}

/// A file's text, and whether getting it meant replacing bytes that are not UTF-8.
struct Source {
    text: String,
    lossy: bool,
}

/// Reads `path` if it is a regular file, opened as text search opens one, replacing each invalid UTF-8 sequence with
/// U+FFFD so the file is still searched and extracted.
fn read_source(path: &Utf8Path) -> io::Result<Source> {
    let mut bytes = Vec::new();
    open_file(path)?.read_to_end(&mut bytes)?;
    Ok(source_from_bytes(bytes))
}

/// `bytes` as text, replacing each invalid UTF-8 sequence with U+FFFD. Valid text is not copied.
fn source_from_bytes(bytes: Vec<u8>) -> Source {
    match String::from_utf8(bytes) {
        Ok(text) => Source { text, lossy: false },
        Err(err) => Source { text: String::from_utf8_lossy(err.as_bytes()).into_owned(), lossy: true },
    }
}

/// Whether `matcher` matches `text`. Matching in memory cannot fail, so an error counts as no match.
fn matches_text(matcher: &RegexMatcher, text: &str) -> bool {
    matches!(matcher.is_match(text.as_bytes()), Ok(true))
}

fn skipped(path: Option<&Utf8Path>, message: impl Into<String>) -> Diagnostic {
    Diagnostic { kind: DiagnosticKind::Skipped, path: path.map(Utf8Path::to_owned), message: message.into() }
}

fn unreadable_diagnostic(path: &Utf8Path) -> Diagnostic {
    skipped(Some(path), "file could not be read")
}

/// `4 MiB` for a whole number of mebibytes, bytes otherwise.
fn size_label(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes.is_multiple_of(MIB) { format!("{} MiB", bytes / MIB) } else { format!("{bytes} bytes") }
}

/// One per oversize file; the output layer groups them into one line naming the limit.
fn oversize_diagnostic(path: &Utf8Path, max_file_bytes: u64) -> Diagnostic {
    skipped(Some(path), format!("over {}", size_label(max_file_bytes)))
}

/// The one diagnostic of a search that hit its deadline: `doing` is what the stage was doing to its files, and `what`
/// qualifies it.
fn incomplete_diagnostic(timeout: Option<Duration>, doing: &str, reached: Incomplete, what: &str) -> Diagnostic {
    let limit = timeout.map_or_else(String::new, |timeout| format!("{} s ", timeout.as_secs_f64()));
    Diagnostic {
        kind: DiagnosticKind::Warning,
        path: None,
        message: format!(
            "partial result: {limit}timeout expired after {doing} {} of {} files{what}",
            reached.reached, reached.total
        ),
    }
}

/// Turns what text search could not read into diagnostics: one per unreadable path, then one per non-zero count.
fn text_search_diagnostics(found: &TextSearchResult) -> Vec<Diagnostic> {
    let mut diagnostics: Vec<Diagnostic> = found.unreadable.iter().map(|path| unreadable_diagnostic(path)).collect();
    diagnostics.extend(found.oversize.iter().map(|path| oversize_diagnostic(path, MAX_FILE_BYTES)));
    if found.truncated_lines > 0 {
        let n = found.truncated_lines;
        let (lines, were) = if n == 1 { ("line", "was") } else { ("lines", "were") };
        diagnostics.push(Diagnostic {
            kind: DiagnosticKind::Warning,
            path: None,
            message: format!(
                "{n} matching {lines} {were} cut to {MAX_LINE_BYTES} bytes; a term that matches only past the cut is not seen"
            ),
        });
    }
    if found.non_utf8_paths > 0 {
        diagnostics.push(skipped(None, format!("{} files skipped: path is not valid UTF-8", found.non_utf8_paths)));
    }
    if found.binary_sources > 0 {
        let n = found.binary_sources;
        let files = if n == 1 { "file" } else { "files" };
        diagnostics.push(skipped(None, format!("{n} source {files} skipped: binary (holds a NUL byte)")));
    }
    if found.symlinks > 0 {
        let n = found.symlinks;
        let links = if n == 1 { "symlink" } else { "symlinks" };
        diagnostics.push(skipped(None, format!("{n} {links} skipped: not followed")));
    }
    if found.walk_errors_without_path > 0 {
        diagnostics.push(skipped(
            None,
            format!("{} directory walk errors did not name a UTF-8 path", found.walk_errors_without_path),
        ));
    }
    diagnostics
}

/// What block retrieval needs besides the file itself.
struct FileContext<'a> {
    registry: &'a AnalyzerRegistry,
    language: Option<Language>,
    allow_tests: bool,
    /// The largest source file that is read.
    max_file_bytes: u64,
    /// The query's BM25 terms, which each kept block is counted for.
    bm25_terms: &'a [&'a str],
}

/// Whether a file can yield blocks: an analyzer owns it and, when `language` is set, its extension belongs to it. Text
/// search asks this before opening a file; [`retrieve_blocks`] keeps the same two checks for a file it is handed.
fn searchable(registry: &AnalyzerRegistry, language: Option<Language>, path: &Utf8Path) -> bool {
    registry.analyzer_for(path).is_some() && language.is_none_or(|language| Language::of(path) == Some(language))
}

/// Analyzes one surviving file and pushes the annotated blocks that contain a matching line onto `out`. The file's text
/// is what text search read when it kept it; otherwise the file is checked for size and read here.
fn retrieve_blocks(
    ctx: &FileContext<'_>,
    Survivor { path, hits, text }: Survivor<'_>,
    read: &dyn Fn(&Utf8Path) -> io::Result<Source>,
    out: &mut Vec<Candidate>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Some(analyzer) = ctx.registry.analyzer_for(path) else { return };
    if ctx.language.is_some_and(|language| Language::of(path) != Some(language)) {
        return;
    }
    let Source { text, lossy } = if let Some(bytes) = text {
        // Text search read this file under its size limit, and these are the bytes it matched.
        source_from_bytes(bytes)
    } else {
        // Text search checked the size too, but the file can have grown since, and a caller can hand this any path.
        match read_under_cap(path, ctx.max_file_bytes, read, diagnostics) {
            Some(source) => source,
            None => return,
        }
    };
    if lossy {
        diagnostics.push(lossy_diagnostic(path));
    }
    let line_starts = hit_line_starts(&text, hits);
    // A file that shrank after it was searched has lines the hits name and the text lacks; they cannot be placed.
    let missing = line_starts.iter().filter(|start| start.is_none()).count();
    if missing > 0 {
        diagnostics.push(Diagnostic {
            kind: DiagnosticKind::Warning,
            path: Some(path.to_owned()),
            message: format!(
                "{missing} matching {} past the end of the file, which changed after it was searched",
                if missing == 1 { "line is" } else { "lines are" }
            ),
        });
    }
    let Some(analysis) = analyze_reporting(analyzer, path, text, diagnostics) else { return };
    // Test blocks always take part in deciding which block owns a hit, so a test method inside a regular `impl` or trait
    // does not leak its matches to the holder; they are returned only when asked for. Only references are collected, so
    // no block is copied.
    let blocks: Vec<&CodeBlock> = analysis.blocks.iter().chain(&analysis.test_blocks).collect();
    let returned = if ctx.allow_tests { blocks.len() } else { analysis.blocks.len() };
    for (block, inside) in blocks.iter().zip(owned_hits(&blocks, hits, &line_starts)).take(returned) {
        if inside.is_empty() {
            continue;
        }
        let annotated =
            CodeBlock { matched_lines: inside.iter().map(|hit| hit.line_number).collect(), ..(*block).clone() };
        // With no BM25 term every score is 0 whatever the length, so the block is not tokenized at all.
        let stats =
            if ctx.bm25_terms.is_empty() { DocStats::default() } else { block_stats(&annotated, ctx.bm25_terms) };
        out.push((annotated, stats));
    }
}

/// Reads `path` with `read` unless it is larger than `max_file_bytes`, which is checked first so an oversize file is never
/// read. `None`, with the diagnostic that says why, when the file is too large or the read fails.
fn read_under_cap(
    path: &Utf8Path,
    max_file_bytes: u64,
    read: &dyn Fn(&Utf8Path) -> io::Result<Source>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<Source> {
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > max_file_bytes) {
        diagnostics.push(oversize_diagnostic(path, max_file_bytes));
        return None;
    }
    read(path).map_err(|err| diagnostics.push(skipped(Some(path), format!("could not read source: {err}")))).ok()
}

fn lossy_diagnostic(path: &Utf8Path) -> Diagnostic {
    Diagnostic {
        kind: DiagnosticKind::LossyRead,
        path: Some(path.to_owned()),
        message: "invalid UTF-8 replaced with U+FFFD".to_owned(),
    }
}

/// Analyzes `text` as the source of `path`. A failed analysis is `None` with a `Skipped` diagnostic; an analysis of a
/// file that did not parse cleanly is returned with a `Degraded` diagnostic naming why.
fn analyze_reporting(
    analyzer: &dyn LanguageAnalyzer,
    path: &Utf8Path,
    text: String,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<Arc<FileAnalysis>> {
    let analysis = analyzer
        .analyze(path, text)
        .map_err(|err| diagnostics.push(skipped(Some(path), format!("could not analyze: {err}"))))
        .ok()?;
    if analysis.had_parse_errors {
        let message = analysis
            .degradation
            .map_or_else(|| "parse errors; blocks may be incomplete".to_owned(), |reason| reason.to_string());
        diagnostics.push(Diagnostic { kind: DiagnosticKind::Degraded, path: Some(path.to_owned()), message });
    }
    Some(analysis)
}

/// Returns the byte offset in `text` of the start of each hit's line, or `None` for a line `text` does not have, as when
/// the file changed after it was searched. `hits` must be in line order.
///
/// `text` is the source the analyzer sees, so the offsets agree with the blocks' spans. A hit's own ranges are relative
/// to its line and already count the bytes of that text, so no offset here depends on the file's raw bytes.
fn hit_line_starts(text: &str, hits: &[LineHit]) -> Vec<Option<usize>> {
    let mut starts = Vec::with_capacity(hits.len());
    let (mut line, mut start) = (1, Some(0));
    for hit in hits {
        while let Some(from) = start.filter(|_| line < hit.line_number) {
            start = text.get(from..).and_then(|rest| rest.find('\n')).map(|newline| from + newline + 1);
            line += 1;
        }
        starts.push(start);
    }
    starts
}

/// Splits `hits` among `blocks`. A block with no hit is dropped by the caller, so this decides what is returned.
///
/// The rule, for every hit whose line has a byte in at least one block: the hit goes to at least one block. In order:
///
/// 1. Each match goes to the innermost block whose span holds the match's first byte, so a class or object keeps only
///    the matches outside its members and blocks that only share a line are told apart by where a match starts. Equal
///    spans are told apart by depth in the block tree.
/// 2. A match that no block holds strictly but that sits where a block ends (a zero-width match at the end of a span,
///    such as `$` after a declaration) goes to the innermost block that ends there. The end is inclusive only when no
///    block holds the byte strictly.
/// 3. A hit that no match credited (its matches begin between blocks, or began past the line cut) goes to the innermost
///    blocks at each byte of its line, so a line the search matched is not lost while a block covers part of it.
///
/// A hit goes once to every block it is credited to. A hit whose line no block touches belongs to none: it is a match
/// outside every declaration, which has no block to return.
///
/// A hit lists where its matches start as ranges of consecutive offsets, so a range of several bytes stands for a match
/// at each of them and is credited to the innermost block at each byte. `line_starts` holds, for each hit, the offset
/// at which its line starts in the text the spans index (see [`hit_line_starts`]). `hits` must be in line order and each
/// hit's starts in ascending order, so each block's hits are in line order too. Each block's `parent_index` is lower
/// than its own position.
fn owned_hits<'h>(blocks: &[&CodeBlock], hits: &'h [LineHit], line_starts: &[Option<usize>]) -> Vec<Vec<&'h LineHit>> {
    let by_start = sweep_order(blocks);
    let mut owned: Vec<Vec<usize>> = vec![Vec::new(); blocks.len()];
    let mut credited = vec![false; hits.len()];

    let starts = hits.iter().zip(line_starts).enumerate().filter_map(|(index, (hit, line_start))| {
        let line_start = (*line_start)?;
        Some(hit.match_starts.iter().map(move |run| (index, line_start + run.start..line_start + run.end)))
    });
    Sweep::new(blocks, &by_start).credit(starts.flatten(), true, &mut owned, &mut credited);

    let uncredited = hits.iter().zip(line_starts).enumerate().filter_map(|(index, (hit, line_start))| {
        let line_start = (*line_start)?;
        (!credited[index]).then_some((index, line_start..line_start + hit.text.len()))
    });
    let mut unused = vec![false; hits.len()];
    Sweep::new(blocks, &by_start).credit(uncredited, false, &mut owned, &mut unused);

    owned
        .into_iter()
        .map(|mut indices| {
            indices.sort_unstable();
            indices.dedup();
            indices.into_iter().map(|index| &hits[index]).collect()
        })
        .collect()
}

/// The positions of `blocks` in the order a [`Sweep`] enters them: by start, an outer block before the blocks it holds
/// even when they start at the same byte, so the open blocks of a sweep form a stack whose top is the innermost one.
/// Each block's `parent_index` must be lower than its own position.
fn sweep_order(blocks: &[&CodeBlock]) -> Vec<usize> {
    let mut depth: Vec<usize> = Vec::with_capacity(blocks.len());
    for block in blocks {
        let level = block.parent_index.and_then(|parent| depth.get(parent).copied()).map_or(0, |parent| parent + 1);
        depth.push(level);
    }
    let mut by_start: Vec<usize> = (0..blocks.len()).collect();
    by_start.sort_by_key(|&index| (blocks[index].span.start, depth[index]));
    by_start
}

/// The position in `blocks` of the innermost block whose span holds each of `offsets`, or `None` for an offset no block
/// holds. `offsets` must ascend; the rules for `blocks` are those of [`owned_hits`]. One sweep, so the cost is linear in
/// the blocks and the offsets after the sort.
fn innermost_holders(blocks: &[&CodeBlock], offsets: &[usize]) -> Vec<Option<usize>> {
    let by_start = sweep_order(blocks);
    let mut owned: Vec<Vec<usize>> = vec![Vec::new(); blocks.len()];
    let mut credited = vec![false; offsets.len()];
    let runs = offsets.iter().enumerate().map(|(index, &at)| (index, at..at + 1));
    Sweep::new(blocks, &by_start).credit(runs, false, &mut owned, &mut credited);
    let mut holders = vec![None; offsets.len()];
    for (block, indices) in owned.iter().enumerate() {
        for &index in indices {
            if let Some(holder) = holders.get_mut(index) {
                *holder = Some(block);
            }
        }
    }
    holders
}

/// A left-to-right walk over a file's blocks that finds the innermost block at each offset it is asked about.
struct Sweep<'a> {
    blocks: &'a [&'a CodeBlock],
    entering: std::iter::Peekable<std::slice::Iter<'a, usize>>,
    /// The blocks holding the last offset asked about, outermost first.
    open: Vec<usize>,
    /// The innermost block that ended exactly at the offset last asked about, and that offset.
    ended: Option<(usize, usize)>,
}

impl<'a> Sweep<'a> {
    fn new(blocks: &'a [&'a CodeBlock], by_start: &'a [usize]) -> Self {
        Self { blocks, entering: by_start.iter().peekable(), open: Vec::new(), ended: None }
    }

    /// Credits each `(hit, offsets)` to the innermost block at every offset in the range, and marks the hit in
    /// `credited`. The offsets must ascend over the whole iterator. `at_end` makes an offset that no block holds
    /// belong to the innermost block that ends there.
    fn credit(
        &mut self,
        runs: impl Iterator<Item = (usize, Range<usize>)>,
        at_end: bool,
        owned: &mut [Vec<usize>],
        credited: &mut [bool],
    ) {
        for (hit, run) in runs {
            let mut at = run.start;
            loop {
                if let Some(holder) = self.innermost_at(at, at_end) {
                    credited[hit] = true;
                    if owned[holder].last() != Some(&hit) {
                        owned[holder].push(hit);
                    }
                }
                // Every byte of a run starts a match, so the innermost block is looked up again wherever it can change
                // inside the run.
                let next_start = self.entering.peek().map(|&&index| self.blocks[index].span.start);
                let next_end = self.open.last().map(|&index| self.blocks[index].span.end);
                match next_start.into_iter().chain(next_end).filter(|&boundary| boundary > at).min() {
                    Some(boundary) if boundary < run.end => at = boundary,
                    _ => break,
                }
            }
        }
    }

    /// The innermost block whose span holds `at`, or with `at_end` else the innermost block that ends at `at`.
    fn innermost_at(&mut self, at: usize, at_end: bool) -> Option<usize> {
        while let Some(&index) = self.entering.next_if(|&&index| self.blocks[index].span.start <= at) {
            self.open.push(index);
        }
        while let Some(&index) = self.open.last().filter(|&&index| self.blocks[index].span.end <= at) {
            self.open.pop();
            if self.blocks[index].span.end == at && self.ended.is_none_or(|(position, _)| position != at) {
                self.ended = Some((at, index));
            }
        }
        self.open
            .last()
            .copied()
            .or_else(|| self.ended.filter(|&(position, _)| at_end && position == at).map(|(_, index)| index))
    }
}

/// The boost of each file that has a candidate block: its [`file_coverage_boosts`], from the patterns text search found
/// in it, times its [`file_path_boosts`], from its path below `root` and the BM25 terms. A pattern given twice is one
/// term.
fn file_boosts<'f>(
    candidates: &[Candidate],
    root: &Utf8Path,
    patterns: &[&str],
    bm25_terms: &[&str],
    matched_patterns: &'f MatchedPatterns,
) -> FxHashMap<&'f Utf8Path, f64> {
    let term_of: Vec<usize> =
        patterns.iter().map(|pattern| patterns.iter().position(|other| other == pattern).unwrap_or(0)).collect();
    let mut files: Vec<&Utf8Path> = candidates.iter().map(|(block, _)| block.file.as_path()).collect();
    files.dedup();
    let (files, terms): (Vec<&Utf8Path>, Vec<Vec<usize>>) = files
        .into_iter()
        .filter_map(|file| matched_patterns.get_key_value(file))
        .map(|(file, matched)| {
            let mut terms: Vec<usize> = matched.iter().filter_map(|&pattern| term_of.get(pattern).copied()).collect();
            terms.sort_unstable();
            terms.dedup();
            (file.as_path(), terms)
        })
        .unzip();
    let terms: Vec<&[usize]> = terms.iter().map(Vec::as_slice).collect();
    let relatives: Vec<&Utf8Path> = files.iter().map(|file| file.strip_prefix(root).unwrap_or(file)).collect();
    let coverage = file_coverage_boosts(&terms);
    let path = file_path_boosts(&relatives, bm25_terms);
    files.into_iter().zip(coverage.iter().zip(&path).map(|(coverage, path)| coverage * path)).collect()
}

/// Returns the text the user typed for `term`: a regex as written, a literal with its escaping undone.
fn keyword(term: &ParsedTerm) -> String {
    if term.is_regex {
        return term.pattern.clone();
    }
    // `regex::escape` only ever puts a backslash before the character it escapes.
    let mut text = String::with_capacity(term.pattern.len());
    let mut chars = term.pattern.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            text.extend(chars.next());
        } else {
            text.push(ch);
        }
    }
    text
}

/// Returns the BM25 query terms: the tokens of each non-excluded literal term, each once, in query order.
fn bm25_terms(plan: &QueryPlan) -> Vec<String> {
    let mut seen = FxHashSet::default();
    plan.terms
        .iter()
        .filter(|term| term.modifier != Modifier::Excluded && !term.is_regex)
        .flat_map(|term| tokenize(&keyword(term)))
        .filter(|token| seen.insert(token.clone()))
        .collect()
}

/// Counts, for each query term, the blocks whose tokens contain it at least once. A term in no block is left out.
fn document_frequencies(blocks: &[Candidate], terms: &[&str]) -> FxHashMap<String, usize> {
    let mut df = FxHashMap::default();
    for (index, term) in terms.iter().enumerate() {
        let count = blocks.iter().filter(|(_, stats)| stats.tf.get(index).is_some_and(|&tf| tf > 0)).count();
        if count > 0 {
            df.insert((*term).to_owned(), count);
        }
    }
    df
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rstest::rstest;

    use super::*;
    use crate::analysis::file_analysis::{Degradation, FileAnalysis};
    use crate::analysis::lang::LanguageAnalyzer;
    use crate::rank::round6;
    use crate::text_search::BATCH_FILES_PER_THREAD;
    use crate::types::{ParentContext, SymbolKind};

    type MakeBlocks = dyn Fn(&Utf8Path, &str) -> Result<(Vec<CodeBlock>, bool)> + Send + Sync;

    /// A stand-in analyzer for `.ts` and `.js` files whose blocks come from a closure instead of a parser.
    struct Canned {
        make: Box<MakeBlocks>,
        degradation: Option<Degradation>,
    }

    impl LanguageAnalyzer for Canned {
        fn languages(&self) -> &[Language] {
            &[Language::TypeScript, Language::JavaScript]
        }
        fn supports(&self, path: &Utf8Path) -> bool {
            matches!(path.extension(), Some("ts" | "js"))
        }
        fn analyze(&self, path: &Utf8Path, source: String) -> Result<Arc<FileAnalysis>> {
            let (blocks, had_parse_errors) = (self.make)(path, &source)?;
            Ok(Arc::new(FileAnalysis {
                had_parse_errors,
                degradation: self.degradation,
                blocks,
                test_blocks: Vec::new(),
                occurrences: Vec::new(),
            }))
        }
    }

    fn registry(
        make: impl Fn(&Utf8Path, &str) -> Result<(Vec<CodeBlock>, bool)> + Send + Sync + 'static,
    ) -> AnalyzerRegistry {
        AnalyzerRegistry::new(vec![Arc::new(Canned { make: Box::new(make), degradation: None })])
    }

    /// Lines `start..=end` (1-based) of `source` as a function block.
    fn block(path: &Utf8Path, source: &str, start: usize, end: usize) -> CodeBlock {
        let mut lines = source.split_inclusive('\n');
        let from: usize = lines.by_ref().take(start - 1).map(str::len).sum();
        let body: String = lines.take(end - start + 1).collect();
        let code = body.strip_suffix('\n').unwrap_or(&body).to_owned();
        CodeBlock {
            file: path.to_owned(),
            line_start: start,
            line_end: end,
            node_kind: SymbolKind::Function,
            span: from..from + code.len(),
            parent_index: None,
            code: code.into(),
            symbol_signature: None,
            signature_span: None,
            where_start: None,
            name: None,
            matched_lines: Vec::new(),
            parent: None,
        }
    }

    /// One block per file covering all of it.
    fn whole_file_registry() -> AnalyzerRegistry {
        registry(|path, source| Ok((vec![block(path, source, 1, source.lines().count().max(1))], false)))
    }

    fn tree(files: &[(&str, &str)]) -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().unwrap()).unwrap();
        (dir, root)
    }

    fn request<'a>(root: &'a Utf8Path, query: &'a str) -> SearchRequest<'a> {
        SearchRequest { root, query, exact: false, allow_tests: false, respect_ignore_files: true, language: None }
    }

    /// The ranked files relative to `root`, in rank order.
    fn files(result: &SearchResult, root: &Utf8Path) -> Vec<String> {
        result.ranked.iter().map(|ranked| ranked.block.file.strip_prefix(root).unwrap().to_string()).collect()
    }

    fn summary(diagnostics: &[Diagnostic]) -> Vec<(DiagnosticKind, Option<&str>, &str)> {
        diagnostics.iter().map(|d| (d.kind, d.path.as_ref().map(|p| p.as_str()), d.message.as_str())).collect()
    }

    #[test]
    fn language_with_no_registered_analyzer_is_skipped_with_a_diagnostic() {
        let (_dir, root) = tree(&[("a.ts", "alpha\n"), ("b.rs", "alpha\n")]);
        let request = SearchRequest { language: Some(Language::Rust), ..request(&root, "alpha") };
        let result = search(&whole_file_registry(), &request).unwrap();
        assert!(result.ranked.is_empty());
        assert_eq!(result.files_total, 0);
        assert_eq!(
            summary(&result.diagnostics),
            [(DiagnosticKind::Skipped, None, "language Rust has no analyzer in this build")]
        );
    }

    #[test]
    fn typescript_and_javascript_languages_select_files_by_extension() {
        let (_dir, root) = tree(&[("a.ts", "alpha\n"), ("b.js", "alpha\n")]);
        for (language, expected) in [(Language::TypeScript, ["a.ts"]), (Language::JavaScript, ["b.js"])] {
            let request = SearchRequest { language: Some(language), ..request(&root, "alpha") };
            let result = search(&whole_file_registry(), &request).unwrap();
            assert_eq!(files(&result, &root), expected);
            assert_eq!(result.diagnostics.len(), 0);
        }
    }

    #[test]
    fn language_filter_drops_files_owned_by_another_language() {
        struct Rusty;
        impl LanguageAnalyzer for Rusty {
            fn languages(&self) -> &[Language] {
                &[Language::Rust]
            }
            fn supports(&self, path: &Utf8Path) -> bool {
                path.extension() == Some("rs")
            }
            fn analyze(&self, path: &Utf8Path, source: String) -> Result<Arc<FileAnalysis>> {
                Ok(Arc::new(FileAnalysis {
                    had_parse_errors: false,
                    degradation: None,
                    blocks: vec![block(path, &source, 1, 1)],
                    test_blocks: Vec::new(),
                    occurrences: Vec::new(),
                }))
            }
        }
        let (_dir, root) = tree(&[("a.ts", "alpha\n"), ("b.rs", "alpha\n")]);
        let mixed = AnalyzerRegistry::new(vec![
            Arc::new(Canned {
                make: Box::new(|path, source| Ok((vec![block(path, source, 1, 1)], false))),
                degradation: None,
            }),
            Arc::new(Rusty),
        ]);
        let everything = search(&mixed, &request(&root, "alpha")).unwrap();
        assert_eq!(files(&everything, &root), ["a.ts", "b.rs"]);
        let ts_only = SearchRequest { language: Some(Language::TypeScript), ..request(&root, "alpha") };
        assert_eq!(files(&search(&mixed, &ts_only).unwrap(), &root), ["a.ts"]);
    }

    #[test]
    fn empty_and_operator_only_queries_return_one_skipped_diagnostic() {
        let (_dir, root) = tree(&[("a.ts", "alpha\n")]);
        let expected =
            [(DiagnosticKind::Skipped, None, "query has no positive terms; add a term without a leading `-`")];
        for query in ["", "   ", "+", "-", "regex:"] {
            let result = search(&whole_file_registry(), &request(&root, query)).unwrap();
            assert!(result.ranked.is_empty(), "{query:?}");
            assert_eq!((result.files_total, result.ceiling_hit), (0, false), "{query:?}");
            assert_eq!(summary(&result.diagnostics), expected, "{query:?}");
        }
        let exact = SearchRequest { exact: true, ..request(&root, "  ") };
        let result = search(&whole_file_registry(), &exact).unwrap();
        assert!(result.ranked.is_empty());
        assert_eq!(summary(&result.diagnostics), expected);
    }

    #[test]
    fn query_of_only_excluded_terms_returns_one_skipped_diagnostic() {
        let (_dir, root) = tree(&[("a.ts", "alpha\n")]);
        let result = search(&whole_file_registry(), &request(&root, "-alpha -beta")).unwrap();
        assert!(result.ranked.is_empty());
        assert_eq!(result.files_total, 0);
        assert_eq!(
            summary(&result.diagnostics),
            [(DiagnosticKind::Skipped, None, "query has no positive terms; add a term without a leading `-`")]
        );
    }

    #[test]
    fn optional_terms_need_only_one_match_and_match_case_insensitively() {
        let (_dir, root) = tree(&[("a.ts", "ALPHA\n"), ("b.ts", "Beta\n"), ("c.ts", "gamma\n")]);
        let result = search(&whole_file_registry(), &request(&root, "alpha beta")).unwrap();
        assert_eq!(result.files_total, 2);
        let mut found = files(&result, &root);
        found.sort();
        assert_eq!(found, ["a.ts", "b.ts"]);
    }

    #[test]
    fn required_terms_must_each_match_some_hit_line() {
        let (_dir, root) = tree(&[("both.ts", "alpha\nbeta\n"), ("one.ts", "alpha alpha\n"), ("other.ts", "beta\n")]);
        let result = search(&whole_file_registry(), &request(&root, "+alpha +beta")).unwrap();
        assert_eq!(files(&result, &root), ["both.ts"]);
        assert_eq!(result.files_total, 3);
    }

    #[test]
    fn required_term_with_an_optional_term_keeps_files_matching_only_the_required_one() {
        let (_dir, root) = tree(&[("a.ts", "alpha\n"), ("b.ts", "alpha beta\n"), ("c.ts", "beta\n")]);
        let result = search(&whole_file_registry(), &request(&root, "+alpha beta")).unwrap();
        let mut found = files(&result, &root);
        found.sort();
        assert_eq!(found, ["a.ts", "b.ts"]);
    }

    #[test]
    fn excluded_term_drops_files_that_match_it() {
        let (_dir, root) = tree(&[("a.ts", "alpha\n"), ("b.ts", "alpha\nGAMMA\n"), ("c.ts", "gamma\n")]);
        let result = search(&whole_file_registry(), &request(&root, "alpha -gamma")).unwrap();
        assert_eq!(files(&result, &root), ["a.ts"]);
        assert_eq!(result.files_total, 2);
    }

    #[test]
    fn excluded_files_past_the_ceiling_still_exclude() {
        // Were the excluded terms searched under the ceiling of 2, `a.ts` and `b.ts` would use it up and `c.ts` survive.
        let (_dir, root) =
            tree(&[("a.ts", "gamma\n"), ("b.ts", "gamma\n"), ("c.ts", "alpha gamma\n"), ("d.ts", "alpha\n")]);
        let result = search_with_ceiling(&whole_file_registry(), &request(&root, "alpha -gamma"), 2, None).unwrap();
        assert_eq!(files(&result, &root), ["d.ts"]);
        assert!(!result.ceiling_hit);
    }

    #[test]
    fn file_ceiling_and_total_pass_through_from_text_search() {
        let (_dir, root) = tree(&[("a.ts", "alpha\n"), ("b.ts", "alpha\n"), ("c.ts", "alpha\n")]);
        let result = search_with_ceiling(&whole_file_registry(), &request(&root, "alpha"), 2, None).unwrap();
        assert_eq!(files(&result, &root), ["a.ts", "b.ts"]);
        assert_eq!(result.files_total, 3);
        assert!(result.ceiling_hit);
    }

    #[test]
    fn files_nothing_owns_are_not_counted_and_do_not_use_the_ceiling() {
        let (_dir, root) = tree(&[
            ("a.txt", "alpha\n"),
            ("b.json", "alpha\n"),
            ("c.md", "alpha\n"),
            ("d.ts", "alpha\n"),
            ("e.ts", "alpha\n"),
        ]);
        let result = search_with_ceiling(&whole_file_registry(), &request(&root, "alpha"), 2, None).unwrap();
        assert_eq!(files(&result, &root), ["d.ts", "e.ts"]);
        assert_eq!(result.files_total, 2);
        assert!(!result.ceiling_hit);
        assert_eq!(summary(&result.diagnostics), []);
    }

    #[test]
    fn a_language_filter_leaves_other_owned_files_out_of_the_total() {
        let (_dir, root) = tree(&[("a.ts", "alpha\n"), ("b.js", "alpha\n"), ("c.txt", "alpha\n")]);
        let request = SearchRequest { language: Some(Language::JavaScript), ..request(&root, "alpha") };
        let result = search(&whole_file_registry(), &request).unwrap();
        assert_eq!(files(&result, &root), ["b.js"]);
        assert_eq!(result.files_total, 1);
        // The ceiling counts only the files the filter keeps.
        let result = search_with_ceiling(&whole_file_registry(), &request, 1, None).unwrap();
        assert_eq!((result.files_total, result.ceiling_hit), (1, false));
    }

    #[test]
    fn a_file_that_only_matches_an_excluded_term_and_is_not_owned_changes_nothing() {
        let (_dir, root) = tree(&[("a.ts", "alpha\n"), ("b.ts", "alpha gamma\n"), ("c.txt", "alpha gamma\n")]);
        let result = search(&whole_file_registry(), &request(&root, "alpha -gamma")).unwrap();
        assert_eq!(files(&result, &root), ["a.ts"]);
        assert_eq!(result.files_total, 2);
        assert_eq!(summary(&result.diagnostics), []);
    }

    #[cfg(all(unix, feature = "lang-ts"))]
    #[test]
    fn files_nothing_owns_are_never_opened() {
        use std::os::unix::fs::PermissionsExt;

        let ts = AnalyzerRegistry::new(vec![Arc::new(crate::analysis::ts::TsAnalyzer::new())]);
        let function = "function alpha() {\n  return 1;\n}\n";
        let (_dir, root) = tree(&[
            ("a.ts", function),
            ("notes.txt", "alpha\n"),
            ("types/a.d.ts", "alpha\n"),
            ("types/b.d.mts", "alpha\n"),
            ("types/c.d.cts", "alpha\n"),
            ("b.js", function),
        ]);
        let closed = ["notes.txt", "types/a.d.ts", "types/b.d.mts", "types/c.d.cts"];
        for name in closed {
            std::fs::set_permissions(root.join(name), std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let readable = std::fs::read(root.join("notes.txt")).is_ok();
        let outcome = search(&ts, &request(&root, "alpha -beta"));
        let javascript_only = SearchRequest { language: Some(Language::JavaScript), ..request(&root, "alpha") };
        std::fs::set_permissions(root.join("a.ts"), std::fs::Permissions::from_mode(0o000)).unwrap();
        let narrowed = search(&ts, &javascript_only);
        for name in closed.into_iter().chain(["a.ts"]) {
            std::fs::set_permissions(root.join(name), std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        if readable {
            // Running as root: permissions cannot make the files unreadable.
            return;
        }
        let outcome = outcome.unwrap();
        assert_eq!(files(&outcome, &root), ["a.ts", "b.js"]);
        assert_eq!(outcome.files_total, 2);
        assert_eq!(summary(&outcome.diagnostics), []);
        let narrowed = narrowed.unwrap();
        assert_eq!(files(&narrowed, &root), ["b.js"]);
        assert_eq!(narrowed.files_total, 1);
        assert_eq!(summary(&narrowed.diagnostics), []);
    }

    #[rstest]
    #[case::parsed(false)]
    #[case::exact(true)]
    fn a_query_over_the_length_limit_fails_before_any_file_is_read(#[case] exact: bool) {
        let at_limit = format!("alpha {}", "b".repeat(MAX_QUERY_BYTES - 6));
        let (_dir, root) = tree(&[("a.ts", &format!("{at_limit}\n"))]);
        let long = "a".repeat(MAX_QUERY_BYTES + 1);
        let err = search(&whole_file_registry(), &SearchRequest { exact, ..request(&root, &long) }).unwrap_err();
        assert!(
            matches!(err, MonoklError::QueryTooLong { bytes, limit } if bytes == MAX_QUERY_BYTES + 1 && limit == MAX_QUERY_BYTES),
            "got: {err:?}"
        );
        let result = search(&whole_file_registry(), &SearchRequest { exact, ..request(&root, &at_limit) }).unwrap();
        assert_eq!(files(&result, &root), ["a.ts"]);
    }

    #[test]
    fn exact_treats_the_whole_query_as_one_escaped_literal() {
        let (_dir, root) =
            tree(&[("a.ts", "see a.b -x here\n"), ("b.ts", "see axb -x here\n"), ("c.ts", "see a.b here\n")]);
        let exact = SearchRequest { exact: true, ..request(&root, "a.b -x") };
        let result = search(&whole_file_registry(), &exact).unwrap();
        assert_eq!(files(&result, &root), ["a.ts"]);
    }

    #[test]
    fn regex_term_selects_lines_and_is_reported_as_written() {
        let (_dir, root) = tree(&[("a.ts", "boooo\n"), ("b.ts", "bravo\n")]);
        let result = search(&whole_file_registry(), &request(&root, "regex:BO+")).unwrap();
        assert_eq!(files(&result, &root), ["a.ts"]);
    }

    #[test]
    fn invalid_regex_fails_the_whole_query_before_any_file_is_analyzed() {
        let (_dir, root) = tree(&[("a.ts", "alpha (\n")]);
        let analyzed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&analyzed);
        let registry = registry(move |_, _| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok((Vec::new(), false))
        });
        let err = search(&registry, &request(&root, "alpha regex:(")).unwrap_err();
        assert!(matches!(err, MonoklError::RegexBuild(_)), "{err:?}");
        assert_eq!(analyzed.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn too_many_terms_is_an_error() {
        let (_dir, root) = tree(&[("a.ts", "alpha\n")]);
        let query = (0..65).map(|i| format!("t{i}")).collect::<Vec<_>>().join(" ");
        let err = search(&whole_file_registry(), &request(&root, &query)).unwrap_err();
        assert!(matches!(err, MonoklError::TooManyTerms { count: 65, limit: 64 }), "{err:?}");
    }

    #[test]
    fn missing_root_is_an_io_error() {
        let (_dir, root) = tree(&[]);
        let missing = root.join("nope");
        let err = search(&whole_file_registry(), &request(&missing, "alpha")).unwrap_err();
        assert!(matches!(err, MonoklError::Io(_)), "{err:?}");
    }

    #[test]
    fn only_blocks_containing_a_hit_are_kept_and_annotated() {
        let source = "function one() {\n  alpha\n}\n\nfunction two() {\n  beta alpha\n  beta\n}\n";
        let (_dir, root) = tree(&[("a.ts", source)]);
        let registry = registry(|path, source| {
            Ok((vec![block(path, source, 1, 3), block(path, source, 4, 4), block(path, source, 5, 8)], false))
        });
        let result = search(&registry, &request(&root, "alpha beta")).unwrap();
        let blocks: Vec<_> =
            result.ranked.iter().map(|r| (r.block.line_start, r.block.matched_lines.clone())).collect();
        assert_eq!(blocks, [(5, vec![6, 7]), (1, vec![2])]);
    }

    #[test]
    fn blocks_are_ranked_by_bm25_over_literal_term_tokens() {
        let (_dir, root) = tree(&[
            ("weak.ts", "getUserName(alpha, bravo, charlie)\n"),
            ("strong.ts", "getUserName()\n"),
            ("none.ts", "GETUSERNAME\n"),
        ]);
        let result = search(&whole_file_registry(), &request(&root, "getUserName")).unwrap();
        assert_eq!(files(&result, &root), ["strong.ts", "weak.ts", "none.ts"]);
        let ranks: Vec<usize> = result.ranked.iter().map(|r| r.rank).collect();
        assert_eq!(ranks, [1, 2, 3]);
        assert!(result.ranked[0].final_score > result.ranked[1].final_score);
        assert!(result.ranked[1].final_score > result.ranked[2].final_score);
        assert!(result.ranked[2].final_score.abs() < f64::EPSILON);
    }

    /// One block per file, on the file's first line.
    fn first_line_registry() -> AnalyzerRegistry {
        registry(|path, source| Ok((vec![block(path, source, 1, 1)], false)))
    }

    #[test]
    fn a_block_in_a_file_whose_lines_match_more_query_terms_ranks_above_an_equal_block() {
        // The blocks are the same `alpha()`; only b.ts also matches `beta`, on a line outside its block.
        let (_dir, root) = tree(&[("a.ts", "alpha()\n"), ("b.ts", "alpha()\n// beta\n")]);
        let result = search(&first_line_registry(), &request(&root, "alpha beta")).unwrap();
        assert_eq!(files(&result, &root), ["b.ts", "a.ts"]);
        let scores: Vec<f64> = result.ranked.iter().map(|ranked| ranked.final_score).collect();
        assert_eq!(scores, [0.546_966, 0.410_225]);
    }

    fn scores(result: &SearchResult) -> Vec<f64> {
        result.ranked.iter().map(|ranked| ranked.final_score).collect()
    }

    #[test]
    fn a_block_under_a_docs_directory_scores_half_an_equal_block_in_source() {
        let (_dir, root) = tree(&[("docs/a.ts", "alpha()\n"), ("src/a.ts", "alpha()\n")]);
        let result = search(&first_line_registry(), &request(&root, "alpha")).unwrap();
        assert_eq!(files(&result, &root), ["src/a.ts", "docs/a.ts"]);
        let scores = scores(&result);
        assert_eq!(scores[1], round6(scores[0] / 2.0));
    }

    #[test]
    fn support_directories_above_the_search_root_do_not_demote() {
        let (_dir, root) = tree(&[("docs/a.ts", "alpha()\n"), ("docs/examples/b.ts", "alpha()\n")]);
        let result = search(&first_line_registry(), &request(&root.join("docs"), "alpha")).unwrap();
        assert_eq!(files(&result, &root.join("docs")), ["a.ts", "examples/b.ts"]);
        let scores = scores(&result);
        assert_eq!(scores[1], round6(scores[0] / 2.0));
    }

    #[test]
    fn a_block_in_a_file_whose_path_holds_a_query_term_ranks_above_an_equal_block() {
        // Neither file's text holds `select`, so only the path tells them apart.
        let (_dir, root) = tree(&[("other/a.ts", "alpha()\n"), ("select/a.ts", "alpha()\n")]);
        let result = search(&first_line_registry(), &request(&root, "alpha select")).unwrap();
        assert_eq!(files(&result, &root), ["select/a.ts", "other/a.ts"]);
        let scores = scores(&result);
        assert_eq!(scores, [0.683_708, 0.546_966]);
    }

    #[test]
    fn a_term_given_twice_weighs_as_much_toward_file_coverage_as_a_term_given_once() {
        let (_dir, root) = tree(&[("a.ts", "alpha()\n"), ("b.ts", "bravo()\n")]);
        let result = search(&first_line_registry(), &request(&root, "alpha alpha bravo")).unwrap();
        let scores: Vec<f64> = result.ranked.iter().map(|ranked| ranked.final_score).collect();
        assert_eq!(scores[0], scores[1]);
    }

    #[test]
    fn regex_terms_add_no_bm25_terms() {
        let (_dir, root) = tree(&[("a.ts", "getUserName()\n")]);
        let result = search(&whole_file_registry(), &request(&root, "regex:getUser")).unwrap();
        assert_eq!(result.ranked.len(), 1);
        assert!(result.ranked[0].final_score.abs() < f64::EPSILON);
    }

    #[test]
    fn bm25_terms_are_unique_lowercase_tokens_of_non_excluded_literals() {
        let plan = QueryPlan::from_terms(parse("getUserName +userId -secretKey regex:Foo+ user").unwrap());
        assert_eq!(bm25_terms(&plan), ["user", "name", "id"]);
    }

    #[test]
    fn document_frequency_counts_blocks_not_occurrences() {
        let blocks = ["user user name", "user", "other"].map(|code| {
            let block = CodeBlock {
                file: Utf8PathBuf::from("a.ts"),
                line_start: 1,
                line_end: 1,
                node_kind: SymbolKind::Function,
                span: 0..code.len(),
                parent_index: None,
                code: code.into(),
                symbol_signature: None,
                signature_span: None,
                where_start: None,
                name: None,
                matched_lines: Vec::new(),
                parent: None,
            };
            let terms = ["user", "name", "absent"];
            let stats = block_stats(&block, &terms);
            (block, stats)
        });
        let df = document_frequencies(&blocks, &["user", "name", "absent"]);
        let mut df: Vec<_> = df.into_iter().collect();
        df.sort();
        assert_eq!(df, [("name".to_owned(), 1), ("user".to_owned(), 2)]);
    }

    #[test]
    fn overlapping_blocks_in_one_file_are_deduplicated_keeping_the_better_one() {
        let source = "alpha\nbeta\ngamma\n";
        let (_dir, root) = tree(&[("a.ts", source)]);
        let registry = registry(|path, source| Ok((vec![block(path, source, 1, 3), block(path, source, 1, 2)], false)));
        let result = search(&registry, &request(&root, "alpha")).unwrap();
        assert_eq!(result.ranked.len(), 1);
        assert_eq!(
            (result.ranked[0].block.line_start, result.ranked[0].block.line_end, result.ranked[0].rank),
            (1, 2, 1)
        );
    }

    const CLASS_SOURCE: &str = "\
class Foo {
  label = 'return';
  alpha() {
    return 1;
  }
  beta() {
    return 2;
  }
}
";

    /// The class `Foo` (lines 1-9) with the methods `alpha` (3-5) and `beta` (6-8), as the TypeScript analyzer emits them.
    fn class_registry() -> AnalyzerRegistry {
        registry(|path, source| {
            let parent = ParentContext { kind: SymbolKind::Class, name: "Foo".to_owned() };
            let member = |start, end| CodeBlock {
                node_kind: SymbolKind::Method,
                parent: Some(parent.clone()),
                parent_index: Some(0),
                ..block(path, source, start, end)
            };
            let class = CodeBlock { node_kind: SymbolKind::Class, ..block(path, source, 1, 9) };
            Ok((vec![class, member(3, 5), member(6, 8)], false))
        })
    }

    type NestedRow<'a> = (usize, usize, SymbolKind, Vec<usize>, Option<&'a str>);

    /// Each ranked block as `(line_start, line_end, kind, matched_lines, parent name)`.
    fn nested_rows(result: &SearchResult) -> Vec<NestedRow<'_>> {
        result
            .ranked
            .iter()
            .map(|r| {
                let b = &r.block;
                let parent = b.parent.as_ref().map(|p| p.name.as_str());
                (b.line_start, b.line_end, b.node_kind, b.matched_lines.clone(), parent)
            })
            .collect()
    }

    #[test]
    fn a_hit_inside_a_member_goes_to_the_member_and_not_to_its_class() {
        let (_dir, root) = tree(&[("a.ts", CLASS_SOURCE)]);
        let result = search(&class_registry(), &request(&root, "beta")).unwrap();
        assert_eq!(nested_rows(&result), [(6, 8, SymbolKind::Method, vec![6], Some("Foo"))]);
    }

    #[test]
    fn a_hit_on_the_class_header_keeps_the_class_and_drops_members_without_hits() {
        let (_dir, root) = tree(&[("a.ts", CLASS_SOURCE)]);
        let result = search(&class_registry(), &request(&root, "foo")).unwrap();
        assert_eq!(nested_rows(&result), [(1, 9, SymbolKind::Class, vec![1], None)]);
    }

    /// The span of the first `text` in `source`.
    fn span_of(source: &str, text: &str) -> Range<usize> {
        let start = source.find(text).unwrap();
        start..start + text.len()
    }

    /// A block over `span`, nested in the block at `parent_index`. Ownership reads nothing else.
    fn spanned(span: Range<usize>, parent_index: Option<usize>) -> CodeBlock {
        CodeBlock { span, parent_index, ..block(Utf8Path::new("a.ts"), "", 1, 1) }
    }

    /// One hit for each line of `source` that holds any of `needles`, with the offset where each occurrence starts, and
    /// the byte offset at which each of those lines starts.
    fn hits_of(source: &str, needles: &[&str]) -> (Vec<LineHit>, Vec<Option<usize>>) {
        let (mut hits, mut line_starts, mut offset) = (Vec::new(), Vec::new(), 0);
        for (index, line) in source.split_inclusive('\n').enumerate() {
            let text = line.strip_suffix('\n').unwrap_or(line);
            let mut at: Vec<usize> =
                needles.iter().flat_map(|needle| text.match_indices(needle).map(|(at, _)| at)).collect();
            at.sort_unstable();
            at.dedup();
            let mut match_starts: Vec<Range<usize>> = Vec::new();
            for start in at {
                match match_starts.last_mut() {
                    Some(run) if run.end == start => run.end += 1,
                    _ => match_starts.push(start..start + 1),
                }
            }
            if !match_starts.is_empty() {
                hits.push(LineHit { line_number: index + 1, text: text.to_owned(), match_starts });
                line_starts.push(Some(offset));
            }
            offset += line.len();
        }
        (hits, line_starts)
    }

    /// One hit on the line of `source` that holds `text`, with a match starting at every byte of `text`, as a pattern
    /// matching every character would record it, and the offset at which the line starts.
    fn hit_on_every_byte(source: &str, text: &str) -> (Vec<LineHit>, Vec<Option<usize>>) {
        let at = source.find(text).unwrap();
        let line_start = source[..at].rfind('\n').map_or(0, |newline| newline + 1);
        let line_number = source[..at].matches('\n').count() + 1;
        let (first, last) = (at - line_start, at - line_start + text.len());
        let hit = LineHit { line_number, text: String::new(), match_starts: std::iter::once(first..last).collect() };
        (vec![hit], vec![Some(line_start)])
    }

    /// The line numbers of the hits each block owns for `needles` in `source`.
    fn owned(source: &str, needles: &[&str], blocks: &[CodeBlock]) -> Vec<Vec<usize>> {
        let refs: Vec<&CodeBlock> = blocks.iter().collect();
        let (hits, starts) = hits_of(source, needles);
        owned_hits(&refs, &hits, &starts)
            .iter()
            .map(|owned| owned.iter().map(|hit| hit.line_number).collect())
            .collect()
    }

    /// The line numbers of the hits each block owns for the regexes `patterns` in `source`, found by the text search.
    fn owned_by_search(source: &str, patterns: &[&str], blocks: &[CodeBlock]) -> Vec<Vec<usize>> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.ts"), source).unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().unwrap()).unwrap();
        let found = crate::text_search::search_files(&root, patterns, &TextSearchOptions::default()).unwrap();
        let hits = found.hits.get(&root.join("a.ts")).cloned().unwrap_or_default();
        let refs: Vec<&CodeBlock> = blocks.iter().collect();
        owned_hits(&refs, &hits, &hit_line_starts(source, &hits))
            .iter()
            .map(|owned| owned.iter().map(|hit| hit.line_number).collect())
            .collect()
    }

    /// Two methods that share the line `} b() {`: `a` ends where `b` starts.
    const SHARED_LINE: &str = "class C { a() {\n  one();\n} b() {\n  two();\n} }\n";

    fn shared_line_blocks() -> [CodeBlock; 3] {
        [
            spanned(span_of(SHARED_LINE, "class C { a() {\n  one();\n} b() {\n  two();\n} }"), None),
            spanned(span_of(SHARED_LINE, "a() {\n  one();\n}"), Some(0)),
            spanned(span_of(SHARED_LINE, "b() {\n  two();\n}"), Some(0)),
        ]
    }

    #[rstest]
    #[case::the_member_that_starts_on_the_line("b()", [vec![], vec![], vec![3]])]
    #[case::the_blocks_that_end_on_the_lines_it_is_on("}", [vec![5], vec![3], vec![5]])]
    #[case::a_match_that_spans_both_goes_to_the_one_it_starts_in("} b", [vec![], vec![3], vec![]])]
    #[case::the_class_header("class", [vec![1], vec![], vec![]])]
    #[case::a_line_inside_one_member("one", [vec![], vec![2], vec![]])]
    fn a_match_on_a_line_two_members_share_goes_to_the_block_containing_its_start(
        #[case] needle: &str,
        #[case] expected: [Vec<usize>; 3],
    ) {
        assert_eq!(owned(SHARED_LINE, &[needle], &shared_line_blocks()), expected);
    }

    /// An object whose first member is followed by a comment after its closing brace.
    const NOTE: &str = "const svc = {\n  load() {\n    one();\n  }, // zebra note\n  save() {\n    two();\n  },\n};\n";

    fn note_blocks() -> [CodeBlock; 3] {
        [
            spanned(
                span_of(
                    NOTE,
                    "const svc = {\n  load() {\n    one();\n  }, // zebra note\n  save() {\n    two();\n  },\n};",
                ),
                None,
            ),
            spanned(span_of(NOTE, "load() {\n    one();\n  }"), Some(0)),
            spanned(span_of(NOTE, "save() {\n    two();\n  }"), Some(0)),
        ]
    }

    #[rstest]
    #[case::the_comment_after_a_members_brace("zebra", [vec![4], vec![], vec![]])]
    #[case::the_brace_the_comment_follows("}, //", [vec![], vec![4], vec![]])]
    #[case::the_object_header("svc", [vec![1], vec![], vec![]])]
    #[case::the_closing_of_the_object("};", [vec![8], vec![], vec![]])]
    fn a_match_after_a_members_closing_brace_goes_to_the_block_containing_its_start(
        #[case] needle: &str,
        #[case] expected: [Vec<usize>; 3],
    ) {
        assert_eq!(owned(NOTE, &[needle], &note_blocks()), expected);
    }

    #[test]
    fn of_two_blocks_that_share_a_line_the_one_holding_the_match_gets_it() {
        let source = "const a = 1; const needle = 2;\n";
        let blocks =
            [spanned(span_of(source, "const a = 1;"), None), spanned(span_of(source, "const needle = 2;"), None)];
        assert_eq!(owned(source, &["needle"], &blocks), [vec![], vec![1]]);
        assert_eq!(owned(source, &["const"], &blocks), [vec![1], vec![1]]);
    }

    #[test]
    fn a_holder_keeps_a_match_outside_its_member_even_when_the_member_matches_another_term() {
        let source = "class C { label = 'beta'; m() { return alpha; } }\n";
        let blocks = [
            spanned(span_of(source, "class C { label = 'beta'; m() { return alpha; } }"), None),
            spanned(span_of(source, "m() { return alpha; }"), Some(0)),
        ];
        assert_eq!(owned(source, &["beta", "alpha"], &blocks), [vec![1], vec![1]]);
        assert_eq!(owned(source, &["beta"], &blocks), [vec![1], vec![]]);
        assert_eq!(owned(source, &["alpha"], &blocks), [vec![], vec![1]]);
    }

    #[test]
    fn a_block_with_the_same_span_as_its_parent_takes_the_match_by_depth() {
        let source = "mod m { #[cfg(test)] fn hidden() { needle(); } }\n";
        let module = span_of(source, "mod m { #[cfg(test)] fn hidden() { needle(); } }");
        let blocks = [spanned(module.clone(), None), spanned(module.clone(), Some(0)), spanned(module, Some(1))];
        assert_eq!(owned(source, &["needle"], &blocks), [vec![], vec![], vec![1]]);
    }

    #[test]
    fn a_test_function_inside_its_module_on_one_line_takes_the_match_and_the_module_keeps_the_rest() {
        let source = "mod m { #[cfg(test)] fn hidden() { needle(); } }\n";
        let blocks = [
            spanned(span_of(source, "mod m { #[cfg(test)] fn hidden() { needle(); } }"), None),
            spanned(span_of(source, "#[cfg(test)] fn hidden() { needle(); }"), Some(0)),
        ];
        assert_eq!(owned(source, &["needle"], &blocks), [vec![], vec![1]]);
        assert_eq!(owned(source, &["mod"], &blocks), [vec![1], vec![]]);
    }

    #[test]
    fn a_match_goes_to_the_innermost_of_nested_blocks() {
        let source = "a {\n  b {\n    c {\n      deep\n    }\n    middle\n  }\n  top\n}\n";
        let blocks = [
            spanned(span_of(source, "a {\n  b {\n    c {\n      deep\n    }\n    middle\n  }\n  top\n}"), None),
            spanned(span_of(source, "b {\n    c {\n      deep\n    }\n    middle\n  }"), Some(0)),
            spanned(span_of(source, "c {\n      deep\n    }"), Some(1)),
        ];
        assert_eq!(owned(source, &["deep"], &blocks), [vec![], vec![], vec![4]]);
        assert_eq!(owned(source, &["middle"], &blocks), [vec![], vec![6], vec![]]);
        assert_eq!(owned(source, &["top"], &blocks), [vec![8], vec![], vec![]]);
    }

    #[test]
    fn a_hit_with_matches_in_two_blocks_goes_to_both_once_each() {
        let source = "a { b { needle needle } needle }\n";
        let blocks = [
            spanned(span_of(source, "a { b { needle needle } needle }"), None),
            spanned(span_of(source, "b { needle needle }"), Some(0)),
        ];
        assert_eq!(owned(source, &["needle"], &blocks), [vec![1], vec![1]]);
        let only_inner = "a { b { needle needle } }\n";
        let blocks = [
            spanned(span_of(only_inner, "a { b { needle needle } }"), None),
            spanned(span_of(only_inner, "b { needle needle }"), Some(0)),
        ];
        assert_eq!(owned(only_inner, &["needle"], &blocks), [vec![], vec![1]]);
    }

    /// `hits` with each run of starts split into one range per offset.
    fn per_offset(hits: &[LineHit]) -> Vec<LineHit> {
        let split = |hit: &LineHit| LineHit {
            match_starts: hit.match_starts.iter().flat_map(|run| run.clone().map(|byte| byte..byte + 1)).collect(),
            ..hit.clone()
        };
        hits.iter().map(split).collect()
    }

    #[test]
    fn a_run_of_starts_goes_to_the_same_blocks_as_a_range_for_each_offset() {
        let nested = "a {\n  b {\n    c {\n      deep\n    }\n    middle\n  }\n  top\n}\n";
        let cases: [(&str, Vec<CodeBlock>); 3] = [
            (SHARED_LINE, shared_line_blocks().to_vec()),
            (NOTE, note_blocks().to_vec()),
            (
                nested,
                vec![
                    spanned(span_of(nested, "a {\n  b {\n    c {\n      deep\n    }\n    middle\n  }\n  top\n}"), None),
                    spanned(span_of(nested, "b {\n    c {\n      deep\n    }\n    middle\n  }"), Some(0)),
                    spanned(span_of(nested, "c {\n      deep\n    }"), Some(1)),
                ],
            ),
        ];
        for (source, blocks) in &cases {
            let refs: Vec<&CodeBlock> = blocks.iter().collect();
            for line in source.lines() {
                let (hits, line_starts) = hit_on_every_byte(source, line);
                let lines = |hits: &[LineHit]| -> Vec<Vec<usize>> {
                    owned_hits(&refs, hits, &line_starts)
                        .iter()
                        .map(|owned| owned.iter().map(|hit| hit.line_number).collect())
                        .collect()
                };
                assert_eq!(lines(&hits), lines(&per_offset(&hits)), "{line:?}");
            }
        }
    }

    #[test]
    fn a_match_at_every_byte_of_a_line_is_credited_to_every_block_with_a_byte_on_it() {
        let lines = |source: &str, text: &str, blocks: &[CodeBlock]| -> Vec<Vec<usize>> {
            let refs: Vec<&CodeBlock> = blocks.iter().collect();
            let (hits, line_starts) = hit_on_every_byte(source, text);
            owned_hits(&refs, &hits, &line_starts)
                .iter()
                .map(|owned| owned.iter().map(|hit| hit.line_number).collect())
                .collect()
        };
        // `class` holds the byte between the two methods; `a` ends and `b` starts on the line.
        assert_eq!(lines(SHARED_LINE, "} b() {", &shared_line_blocks()), [vec![3], vec![3], vec![3]]);
        let nested = "a { b { x } y }\n";
        let blocks = [spanned(span_of(nested, "a { b { x } y }"), None), spanned(span_of(nested, "b { x }"), Some(0))];
        assert_eq!(lines(nested, "a { b { x } y }", &blocks), [vec![1], vec![1]]);
        assert_eq!(lines(nested, "b { x }", &blocks), [vec![], vec![1]]);
        assert_eq!(lines(nested, "b { x } y", &blocks), [vec![1], vec![1]]);
    }

    #[test]
    fn one_run_over_a_full_line_of_sibling_blocks_credits_each_block_as_a_start_at_every_byte_does() {
        // 409 blocks of ten bytes fill a 4090-byte line; a pattern matching every byte records one run for it.
        let source = format!("{}\n", "fn a() {} ".repeat(409));
        let blocks: Vec<CodeBlock> = (0..409).map(|index| spanned(index * 10..index * 10 + 9, None)).collect();
        let refs: Vec<&CodeBlock> = blocks.iter().collect();
        let run = LineHit { line_number: 1, text: source.clone(), match_starts: std::iter::once(0..4090).collect() };
        let credited =
            |hits: &[LineHit]| -> Vec<usize> { owned_hits(&refs, hits, &[Some(0)]).iter().map(Vec::len).collect() };
        assert_eq!(run.match_starts.len(), 1);
        assert_eq!(per_offset(std::slice::from_ref(&run))[0].match_starts.len(), 4090);
        assert_eq!(credited(std::slice::from_ref(&run)), vec![1; 409]);
        assert_eq!(credited(&per_offset(std::slice::from_ref(&run))), vec![1; 409]);
    }

    #[test]
    fn a_hit_on_a_line_no_block_touches_belongs_to_no_block() {
        let source = "needle\nfn f() {}\n";
        let blocks = [spanned(span_of(source, "fn f() {}"), None)];
        assert_eq!(owned(source, &["needle"], &blocks), [Vec::<usize>::new()]);
    }

    #[test]
    fn a_hit_cut_before_any_match_goes_to_the_innermost_blocks_on_its_line() {
        // The line was cut to `fn f`, so no start was recorded, but the line is matched and `f` covers part of it.
        let source = "needle\nfn f() {}\n";
        let blocks = [spanned(span_of(source, "fn f() {}"), None)];
        let refs: Vec<&CodeBlock> = blocks.iter().collect();
        let cut_short = [LineHit { line_number: 2, text: "fn f".to_owned(), match_starts: Vec::new() }];
        let owned = owned_hits(&refs, &cut_short, &[Some(7)]);
        assert_eq!(owned.iter().map(Vec::len).collect::<Vec<_>>(), [1]);
        let outside = [LineHit { line_number: 1, text: "needle".to_owned(), match_starts: Vec::new() }];
        assert_eq!(owned_hits(&refs, &outside, &[Some(0)]), [Vec::<&LineHit>::new()]);
    }

    #[test]
    fn a_zero_width_match_at_the_end_of_a_span_goes_to_the_block_that_ends_there() {
        // `$` matches at byte 17, the exclusive end of the declaration, which no block holds strictly.
        let source = "const needle = 1;\n";
        let blocks = [spanned(span_of(source, "const needle = 1;"), None)];
        assert_eq!(owned_by_search(source, &["$"], &blocks), [vec![1]]);
        assert_eq!(owned_by_search(source, &["^"], &blocks), [vec![1]]);
        assert_eq!(owned_by_search(source, &[r"\b"], &blocks), [vec![1]]);
        assert_eq!(owned_by_search(source, &["needle"], &blocks), [vec![1]]);
    }

    #[test]
    fn the_end_of_a_span_is_inclusive_only_when_no_block_holds_the_offset_strictly() {
        // `m` ends at 14 and `C` goes on to 18: the offset belongs to `C`. At 18 only `C` ends, so it belongs to `C` too.
        let source = "class C { m() {} }\n";
        let blocks =
            [spanned(span_of(source, "class C { m() {} }"), None), spanned(span_of(source, "m() {}"), Some(0))];
        let at = |offset: usize| {
            let refs: Vec<&CodeBlock> = blocks.iter().collect();
            let hit = LineHit {
                line_number: 1,
                text: source.trim_end().to_owned(),
                match_starts: std::iter::once(offset..offset + 1).collect(),
            };
            owned_hits(&refs, std::slice::from_ref(&hit), &[Some(0)]).iter().map(Vec::len).collect::<Vec<_>>()
        };
        assert_eq!(at(16), [1, 0]);
        assert_eq!(at(18), [1, 0]);
        assert_eq!(at(11), [0, 1]);
    }

    #[test]
    fn a_match_between_blocks_on_a_line_that_a_block_covers_part_of_is_not_lost() {
        // `x = 1;` is no block, so `; fun` begins outside every block, but the line has a byte in `f`.
        let source = "x = 1; function f() {}\n";
        let blocks = [spanned(span_of(source, "function f() {}"), None)];
        assert_eq!(owned(source, &["; fun"], &blocks), [vec![1]]);
        assert_eq!(owned(source, &["x = 1"], &blocks), [vec![1]]);
    }

    #[test]
    fn matches_of_one_term_do_not_hide_matches_of_another() {
        // The first block starts after `class.*` has taken the rest of the line, as one alternation would.
        let source = "export class C { m() {\n  return 1;\n}\n}\n";
        let class = spanned(span_of(source, "export class C { m() {\n  return 1;\n}\n}"), None);
        let method = spanned(span_of(source, "m() {\n  return 1;\n}"), Some(0));
        let blocks = [class, method];
        assert_eq!(owned_by_search(source, &["class.*", "m"], &blocks), [vec![1], vec![1]]);
    }

    #[test]
    fn a_hit_whose_line_is_missing_from_the_source_belongs_to_no_block() {
        let blocks = [spanned(0..9, None)];
        let refs: Vec<&CodeBlock> = blocks.iter().collect();
        let hits =
            [LineHit { line_number: 9, text: "fn f() {}".to_owned(), match_starts: std::iter::once(0..1).collect() }];
        assert_eq!(owned_hits(&refs, &hits, &[None]), [Vec::<&LineHit>::new()]);
    }

    #[test]
    fn hit_lines_start_at_their_byte_offset_in_the_source() {
        let text = "ab\ncd\r\n\u{FFFD}f\nlast";
        let on = |lines: &[usize]| -> Vec<LineHit> {
            lines
                .iter()
                .map(|&line_number| LineHit { line_number, text: String::new(), match_starts: Vec::new() })
                .collect()
        };
        assert_eq!(hit_line_starts(text, &on(&[1, 2, 3, 4])), [Some(0), Some(3), Some(7), Some(12)]);
        assert_eq!(hit_line_starts(text, &on(&[2, 4])), [Some(3), Some(12)]);
        assert_eq!(hit_line_starts(text, &on(&[4, 5])), [Some(12), None]);
        assert_eq!(hit_line_starts(text, &[]), []);
    }

    #[test]
    fn a_match_after_invalid_utf8_goes_to_the_block_it_is_in_not_to_the_one_the_raw_bytes_would_give() {
        // The invalid byte becomes a three-byte U+FFFD, so everything after it sits two bytes later in the text the
        // analyzer sees than in the file, and `b_needle` is at 11 in the text and 9 in the file, inside `a() {}`.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.ts"), b"\xff a() {} b_needle() {}\n").unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().unwrap()).unwrap();
        let registry = registry(|path, source| {
            let at =
                |text: &str| CodeBlock { span: span_of(source, text), code: text.into(), ..block(path, source, 1, 1) };
            Ok((vec![at("a() {}"), at("b_needle() {}")], false))
        });
        let result = search(&registry, &request(&root, "b_needle")).unwrap();
        let rows: Vec<_> =
            result.ranked.iter().map(|r| (r.block.code.as_str(), r.block.matched_lines.clone())).collect();
        assert_eq!(rows, [("b_needle() {}", vec![1])]);
    }

    #[test]
    fn a_match_on_a_later_line_after_invalid_utf8_goes_to_the_block_it_is_in() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.ts"), b"// \xff\nfoo()\nneedle()\n").unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().unwrap()).unwrap();
        let registry = registry(|path, source| Ok((vec![block(path, source, 2, 2), block(path, source, 3, 3)], false)));
        let result = search(&registry, &request(&root, "needle")).unwrap();
        let rows: Vec<_> =
            result.ranked.iter().map(|r| (r.block.code.as_str(), r.block.matched_lines.clone())).collect();
        assert_eq!(rows, [("needle()", vec![3])]);
    }

    #[test]
    fn hits_split_between_a_class_and_its_members_without_sharing_a_line() {
        let (_dir, root) = tree(&[("a.ts", CLASS_SOURCE)]);
        let result = search(&class_registry(), &request(&root, "return")).unwrap();
        let mut rows = nested_rows(&result);
        rows.sort_by_key(|row| row.0);
        assert_eq!(
            rows,
            [
                (1, 9, SymbolKind::Class, vec![2], None),
                (3, 5, SymbolKind::Method, vec![4], Some("Foo")),
                (6, 8, SymbolKind::Method, vec![7], Some("Foo")),
            ]
        );
        let ranks: Vec<usize> = result.ranked.iter().map(|r| r.rank).collect();
        assert_eq!(ranks, [1, 2, 3]);
    }

    #[test]
    fn a_member_ranked_above_its_class_and_one_ranked_below_both_survive_dedup() {
        let (_dir, root) = tree(&[("a.ts", CLASS_SOURCE)]);
        for query in ["return", "beta return", "alpha return"] {
            let result = search(&class_registry(), &request(&root, query)).unwrap();
            let mut starts: Vec<usize> = result.ranked.iter().map(|r| r.block.line_start).collect();
            starts.sort_unstable();
            assert_eq!(starts, [1, 3, 6], "{query}");
        }
    }

    #[test]
    fn member_rows_carry_their_parent_into_the_ranked_block() {
        let (_dir, root) = tree(&[("a.ts", CLASS_SOURCE)]);
        let result = search(&class_registry(), &request(&root, "alpha")).unwrap();
        let parent = result.ranked[0].block.parent.as_ref().map(|p| (p.kind, p.name.as_str()));
        assert_eq!(parent, Some((SymbolKind::Class, "Foo")));
    }

    #[test]
    fn unsupported_files_yield_nothing_and_no_diagnostic() {
        let (_dir, root) = tree(&[("notes.md", "alpha\n")]);
        let result = search(&whole_file_registry(), &request(&root, "alpha")).unwrap();
        assert!(result.ranked.is_empty());
        assert_eq!(result.files_total, 0);
        assert!(result.diagnostics.is_empty());
    }

    #[test]
    fn analyzer_error_skips_the_file_with_a_diagnostic() {
        let (_dir, root) = tree(&[("bad.ts", "alpha\n"), ("good.ts", "alpha\n")]);
        let registry = registry(|path, source| {
            if path.file_name() == Some("bad.ts") {
                return Err(MonoklError::TooManyTerms { count: 9, limit: 8 });
            }
            Ok((vec![block(path, source, 1, 1)], false))
        });
        let result = search(&registry, &request(&root, "alpha")).unwrap();
        assert_eq!(files(&result, &root), ["good.ts"]);
        assert_eq!(
            summary(&result.diagnostics),
            [(
                DiagnosticKind::Skipped,
                Some(root.join("bad.ts").as_str()),
                "could not analyze: query has too many terms: 9 > 8"
            )]
        );
    }

    #[test]
    fn parse_errors_add_a_degraded_diagnostic_and_keep_the_blocks() {
        let (_dir, root) = tree(&[("a.ts", "alpha\n")]);
        let registry = registry(|path, source| Ok((vec![block(path, source, 1, 1)], true)));
        let result = search(&registry, &request(&root, "alpha")).unwrap();
        assert_eq!(files(&result, &root), ["a.ts"]);
        assert_eq!(
            summary(&result.diagnostics),
            [(DiagnosticKind::Degraded, Some(root.join("a.ts").as_str()), "parse errors; blocks may be incomplete")]
        );
    }

    #[rstest]
    #[case(
        Degradation::TooLarge { bytes: 300_000, cap: 260_096 },
        "file too large to parse (300000 bytes, over the cap of 260096)"
    )]
    #[case(Degradation::Panicked, "parser panicked")]
    #[case(Degradation::ThreadUnavailable, "could not start a parse thread")]
    #[case(Degradation::TooDeep { depth: 9_000, cap: 8_000 }, "file nests too deeply to analyze (depth 9000, over the cap of 8000)")]
    #[case(
        Degradation::TooCostly { work: 9_000, cap: 8_000 },
        "file too costly to parse: nested arrow function defaults (9000 bytes to read again, over the cap of 8000)"
    )]
    fn a_degraded_file_names_its_reason_in_the_diagnostic(#[case] degradation: Degradation, #[case] message: &str) {
        let (_dir, root) = tree(&[("a.ts", "alpha\n")]);
        let registry = AnalyzerRegistry::new(vec![Arc::new(Canned {
            make: Box::new(|path, source| Ok((vec![block(path, source, 1, 1)], true))),
            degradation: Some(degradation),
        })]);
        let result = search(&registry, &request(&root, "alpha")).unwrap();
        assert_eq!(
            summary(&result.diagnostics),
            [(DiagnosticKind::Degraded, Some(root.join("a.ts").as_str()), message)]
        );
    }

    #[test]
    fn a_source_that_became_a_fifo_is_refused_without_blocking() {
        let (_dir, root) = tree(&[]);
        let err = crate::file_io::tests::open_within_seconds(read_source, &crate::file_io::tests::fifo(&root)).err();
        assert_eq!(err.map(|err| err.to_string()).as_deref(), Some("not a regular file"));
    }

    #[test]
    fn a_file_replaced_by_a_fifo_after_the_walk_is_reported_unreadable_and_the_search_finishes() {
        let (dir, root) = tree(&[("a.ts", "alpha\n"), ("b.ts", "alpha\n")]);
        let (sent, received) = std::sync::mpsc::channel();
        let searched = root.clone();
        std::thread::spawn(move || {
            // The walk saw a regular file; by the time it is opened a FIFO with no writer stands in its place.
            let open = |path: &Utf8Path| {
                if path.file_name() == Some("a.ts") {
                    std::fs::remove_file(path)?;
                    let made = std::process::Command::new("mkfifo").arg(path).status()?;
                    assert!(made.success());
                }
                open_file(path)
            };
            let seams =
                FileSeams { open: &open, read: &read_source, retain_bytes: RETAINED_SOURCE_BYTES, search_batch: None };
            let request = request(&searched, "alpha");
            sent.send(search_reading(&whole_file_registry(), &request, DEFAULT_MAX_FILES, None, &seams)).unwrap();
        });
        let result = received.recv_timeout(Duration::from_secs(5)).expect("the search blocked").unwrap();
        assert_eq!(files(&result, &root), ["b.ts"]);
        assert_eq!(
            summary(&result.diagnostics),
            [(DiagnosticKind::Skipped, Some(root.join("a.ts").as_str()), "file could not be read")]
        );
        drop(dir);
    }

    /// A block is counted for the BM25 terms as it is found, and not tokenized at all when there are none.
    #[rstest]
    #[case::terms(&["alpha", "beta", "absent"], DocStats { doc_len: 3, tf: vec![2, 1, 0] })]
    #[case::no_terms(&[], DocStats::default())]
    fn a_kept_block_carries_its_counts_for_the_bm25_terms(#[case] terms: &[&str], #[case] expected: DocStats) {
        let registry = whole_file_registry();
        let ctx = FileContext {
            registry: &registry,
            language: None,
            allow_tests: false,
            max_file_bytes: MAX_FILE_BYTES,
            bm25_terms: terms,
        };
        let hits =
            [LineHit { line_number: 1, text: "alpha".to_owned(), match_starts: std::iter::once(0..1).collect() }];
        let (mut out, mut diagnostics) = (Vec::new(), Vec::new());
        let text = Some(b"alpha beta alpha\n".to_vec());
        let file = Survivor { path: Utf8Path::new("/r/a.ts"), hits: &hits, text };
        retrieve_blocks(&ctx, file, &read_source, &mut out, &mut diagnostics);
        let stats: Vec<&DocStats> = out.iter().map(|(_, stats)| stats).collect();
        assert_eq!(stats, [&expected]);
        assert_eq!(summary(&diagnostics), []);
    }

    #[test]
    fn source_read_failure_skips_the_file_with_a_diagnostic() {
        let registry = whole_file_registry();
        let ctx = FileContext {
            registry: &registry,
            language: None,
            allow_tests: false,
            max_file_bytes: MAX_FILE_BYTES,
            bm25_terms: &[],
        };
        let hits =
            [LineHit { line_number: 1, text: "alpha".to_owned(), match_starts: std::iter::once(0..1).collect() }];
        let (mut out, mut diagnostics) = (Vec::new(), Vec::new());
        let failing = |_: &Utf8Path| -> io::Result<Source> { Err(io::Error::from(io::ErrorKind::PermissionDenied)) };
        let file = Survivor { path: Utf8Path::new("/r/a.ts"), hits: &hits, text: None };
        retrieve_blocks(&ctx, file, &failing, &mut out, &mut diagnostics);
        assert!(out.is_empty());
        assert_eq!(
            summary(&diagnostics),
            [(DiagnosticKind::Skipped, Some("/r/a.ts"), "could not read source: permission denied")]
        );
    }

    #[test]
    fn hits_on_lines_the_file_no_longer_has_are_counted_in_a_warning() {
        let registry = whole_file_registry();
        let ctx = FileContext {
            registry: &registry,
            language: None,
            allow_tests: false,
            max_file_bytes: MAX_FILE_BYTES,
            bm25_terms: &[],
        };
        let hit = |line_number| LineHit {
            line_number,
            text: "alpha".to_owned(),
            match_starts: std::iter::once(0..1).collect(),
        };
        let hits = [hit(1), hit(7), hit(9)];
        let (mut out, mut diagnostics) = (Vec::new(), Vec::new());
        let shrunk = |_: &Utf8Path| -> io::Result<Source> { Ok(Source { text: "alpha\n".to_owned(), lossy: false }) };
        let file = Survivor { path: Utf8Path::new("/r/a.ts"), hits: &hits, text: None };
        retrieve_blocks(&ctx, file, &shrunk, &mut out, &mut diagnostics);
        assert_eq!(out.iter().map(|(block, _)| block.matched_lines.clone()).collect::<Vec<_>>(), [vec![1]]);
        assert_eq!(
            summary(&diagnostics),
            [(
                DiagnosticKind::Warning,
                Some("/r/a.ts"),
                "2 matching lines are past the end of the file, which changed after it was searched"
            )]
        );
    }

    #[test]
    fn unreadable_paths_and_counts_become_diagnostics_in_order() {
        let found = TextSearchResult {
            unreadable: vec![Utf8PathBuf::from("/r/a.ts"), Utf8PathBuf::from("/r/b.ts")],
            non_utf8_paths: 2,
            walk_errors_without_path: 3,
            binary_sources: 4,
            symlinks: 5,
            ..TextSearchResult::default()
        };
        let unreadable = "file could not be read";
        assert_eq!(
            summary(&text_search_diagnostics(&found)),
            [
                (DiagnosticKind::Skipped, Some("/r/a.ts"), unreadable),
                (DiagnosticKind::Skipped, Some("/r/b.ts"), unreadable),
                (DiagnosticKind::Skipped, None, "2 files skipped: path is not valid UTF-8"),
                (DiagnosticKind::Skipped, None, "4 source files skipped: binary (holds a NUL byte)"),
                (DiagnosticKind::Skipped, None, "5 symlinks skipped: not followed"),
                (DiagnosticKind::Skipped, None, "3 directory walk errors did not name a UTF-8 path"),
            ]
        );
        let one_each = TextSearchResult { binary_sources: 1, symlinks: 1, ..TextSearchResult::default() };
        assert_eq!(
            summary(&text_search_diagnostics(&one_each)),
            [
                (DiagnosticKind::Skipped, None, "1 source file skipped: binary (holds a NUL byte)"),
                (DiagnosticKind::Skipped, None, "1 symlink skipped: not followed"),
            ]
        );
        assert!(text_search_diagnostics(&TextSearchResult::default()).is_empty());
    }

    const LOSSY: &str = "invalid UTF-8 replaced with U+FFFD";

    #[test]
    fn file_with_a_non_utf8_matching_line_is_searched_and_reported_read_lossily() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.ts"), b"alpha \xff\n").unwrap();
        std::fs::write(dir.path().join("b.ts"), b"alpha\n").unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().unwrap()).unwrap();
        let result = search(&whole_file_registry(), &request(&root, "alpha")).unwrap();
        assert_eq!(files(&result, &root), ["a.ts", "b.ts"]);
        let codes: Vec<&str> = result.ranked.iter().map(|ranked| ranked.block.code.as_str()).collect();
        assert_eq!(codes, ["alpha \u{FFFD}", "alpha"]);
        assert_eq!(result.files_total, 2);
        assert_eq!(
            summary(&result.diagnostics),
            [(DiagnosticKind::LossyRead, Some(root.join("a.ts").as_str()), LOSSY)]
        );
    }

    #[test]
    fn file_with_invalid_utf8_outside_the_matching_line_is_searched_and_reported_read_lossily() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.ts"), b"// zed\xe9\nalpha\n").unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().unwrap()).unwrap();
        let result = search(&whole_file_registry(), &request(&root, "alpha")).unwrap();
        assert_eq!(files(&result, &root), ["a.ts"]);
        assert_eq!(result.ranked[0].block.code, "// zed\u{FFFD}\nalpha");
        assert_eq!(
            summary(&result.diagnostics),
            [(DiagnosticKind::LossyRead, Some(root.join("a.ts").as_str()), LOSSY)]
        );
    }

    #[test]
    fn a_valid_utf8_file_is_not_reported_read_lossily() {
        let (_dir, root) = tree(&[("a.ts", "zed\u{e9} alpha\n")]);
        let result = search(&whole_file_registry(), &request(&root, "alpha")).unwrap();
        assert_eq!(files(&result, &root), ["a.ts"]);
        assert_eq!(result.ranked[0].block.code, "zed\u{e9} alpha");
        assert_eq!(summary(&result.diagnostics), []);
    }

    #[test]
    fn an_excluded_pass_is_not_run_when_nothing_matches_a_positive_term() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.ts"), b"gamma \xff\n").unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().unwrap()).unwrap();
        let result = search(&whole_file_registry(), &request(&root, "alpha -gamma")).unwrap();
        assert_eq!(files(&result, &root), Vec::<String>::new());
        assert_eq!(result.files_total, 0);
        assert_eq!(summary(&result.diagnostics), []);
    }

    #[test]
    fn a_file_with_a_non_utf8_line_matching_only_the_excluded_term_is_excluded_without_a_diagnostic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.ts"), b"alpha\n").unwrap();
        std::fs::write(dir.path().join("b.ts"), b"gamma \xff\n").unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().unwrap()).unwrap();
        let result = search(&whole_file_registry(), &request(&root, "alpha -gamma")).unwrap();
        assert_eq!(files(&result, &root), ["a.ts"]);
        assert_eq!(summary(&result.diagnostics), []);
    }

    #[test]
    fn a_file_with_a_non_utf8_line_matching_the_main_and_the_excluded_terms_is_excluded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.ts"), b"alpha\n").unwrap();
        std::fs::write(dir.path().join("b.ts"), b"alpha gamma \xff\n").unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().unwrap()).unwrap();
        let result = search(&whole_file_registry(), &request(&root, "alpha -gamma")).unwrap();
        assert_eq!(files(&result, &root), ["a.ts"]);
        assert_eq!(summary(&result.diagnostics), []);
    }

    #[test]
    fn an_excluded_term_drops_its_files_when_the_ceiling_is_below_the_file_count() {
        let (_dir, root) = tree(&[("a.ts", "alpha\n"), ("b.ts", "alpha gamma\n"), ("c.ts", "alpha\n")]);
        let result = search_with_ceiling(&whole_file_registry(), &request(&root, "alpha -gamma"), 1, None).unwrap();
        assert_eq!(files(&result, &root), ["a.ts"]);
        assert_eq!(result.files_total, 3);
        assert!(result.ceiling_hit);
    }

    #[test]
    fn keyword_undoes_literal_escaping_only() {
        let literal =
            ParsedTerm { modifier: Modifier::Optional, pattern: regex::escape("a.b (c)+\\d"), is_regex: false };
        assert_eq!(keyword(&literal), "a.b (c)+\\d");
        let regex = ParsedTerm { modifier: Modifier::Optional, pattern: r"a\.b".to_owned(), is_regex: true };
        assert_eq!(keyword(&regex), r"a\.b");
    }

    #[test]
    fn identical_runs_give_identical_results() {
        let (_dir, root) = tree(&[
            ("a.ts", "alpha beta\n"),
            ("sub/b.ts", "alpha\nbeta\n"),
            ("sub/deep/c.ts", "alpha alpha\n"),
            ("d.ts", "beta alpha gamma\n"),
        ]);
        let run = || {
            let result = search(&whole_file_registry(), &request(&root, "alpha beta -zzz")).unwrap();
            let rows: Vec<_> = result
                .ranked
                .iter()
                .map(|r| (r.rank, r.block.file.clone(), r.final_score.to_bits(), r.block.matched_lines.clone()))
                .collect();
            (rows, result.files_total, result.ceiling_hit)
        };
        let first = run();
        assert_eq!(first.0.len(), 4);
        assert_eq!(first, run());
    }

    #[test]
    fn results_are_uncapped() {
        let owned: Vec<(String, &str)> = (0..120).map(|i| (format!("f{i:03}.ts"), "alpha\n")).collect();
        let borrowed: Vec<(&str, &str)> = owned.iter().map(|(name, text)| (name.as_str(), *text)).collect();
        let (_dir, root) = tree(&borrowed);
        let result = search(&whole_file_registry(), &request(&root, "alpha")).unwrap();
        assert_eq!(result.ranked.len(), 120);
        assert_eq!(result.files_total, 120);
    }

    #[test]
    fn end_to_end_over_a_temp_tree() {
        let (_dir, root) = tree(&[
            (".gitignore", "ignored.ts\n"),
            ("src/auth.ts", "export function login(user) {\n  return checkPassword(user);\n}\n"),
            ("src/session.ts", "export const session = login;\n"),
            ("src/unrelated.ts", "export const x = 1;\n"),
            ("src/legacy.ts", "login(); // deprecated\n"),
            ("src/notes.md", "login docs\n"),
            ("ignored.ts", "login\n"),
            ("tests/auth.test.ts", "login\n"),
        ]);
        let query = "login -deprecated";
        // Only auth.ts declares `login`; session.ts merely mentions it, so the name boost ranks auth.ts first.
        let declaring_login = registry(|path, source| {
            let name = (path.file_name() == Some("auth.ts")).then(|| "login".to_owned());
            Ok((vec![CodeBlock { name, ..block(path, source, 1, source.lines().count().max(1)) }], false))
        });
        let result = search(&declaring_login, &request(&root, query)).unwrap();
        assert_eq!(files(&result, &root), ["src/auth.ts", "src/session.ts"]);
        // `src/notes.md` has the word but no analyzer owns it, so it is not counted.
        assert_eq!(result.files_total, 3);
        assert!(!result.ceiling_hit);
        assert!(result.diagnostics.is_empty());
        let ranks: Vec<usize> = result.ranked.iter().map(|r| r.rank).collect();
        assert_eq!(ranks, [1, 2]);
        assert_eq!(result.ranked[1].block.matched_lines, [1]);

        let everything = SearchRequest { allow_tests: true, respect_ignore_files: false, ..request(&root, query) };
        let result = search(&whole_file_registry(), &everything).unwrap();
        let mut found = files(&result, &root);
        found.sort();
        assert_eq!(found, ["ignored.ts", "src/auth.ts", "src/session.ts", "tests/auth.test.ts"]);
    }

    /// Runs `f` on a pool of two threads, so a text search batch is 32 files and an analysis batch is 16.
    fn on_two_threads<T: Send>(f: impl FnOnce() -> T + Send) -> T {
        rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap().install(f)
    }

    fn numbered_files(count: usize) -> Vec<(String, &'static str)> {
        (0..count).map(|i| (format!("f{i:03}.ts"), "alpha\n")).collect()
    }

    fn tree_of(files: &[(String, &'static str)]) -> (tempfile::TempDir, Utf8PathBuf) {
        let borrowed: Vec<(&str, &str)> = files.iter().map(|(name, text)| (name.as_str(), *text)).collect();
        tree(&borrowed)
    }

    /// Counts how many times a search opens a file for text search and reads one for analysis.
    struct Opens {
        opened: std::sync::atomic::AtomicU64,
        read: std::sync::atomic::AtomicU64,
    }

    impl Opens {
        fn new() -> Self {
            Self { opened: 0.into(), read: 0.into() }
        }

        /// Runs a search for `alpha` whose text search may keep `retain_bytes` of source text, and returns the result with
        /// how many files were opened by text search and how many were opened again by analysis.
        fn search(&self, root: &Utf8Path, retain_bytes: usize) -> (SearchResult, u64, u64) {
            self.search_for(root, "alpha", retain_bytes)
        }

        /// [`Opens::search`] for `query`.
        fn search_for(&self, root: &Utf8Path, query: &str, retain_bytes: usize) -> (SearchResult, u64, u64) {
            use std::sync::atomic::Ordering::Relaxed;

            let open = |path: &Utf8Path| {
                self.opened.fetch_add(1, Relaxed);
                File::open(path)
            };
            let read = |path: &Utf8Path| {
                self.read.fetch_add(1, Relaxed);
                read_source(path)
            };
            let seams = FileSeams { open: &open, read: &read, retain_bytes, search_batch: None };
            let result =
                search_reading(&whole_file_registry(), &request(root, query), DEFAULT_MAX_FILES, None, &seams).unwrap();
            (result, self.opened.load(Relaxed), self.read.load(Relaxed))
        }
    }

    /// Thirty files match only `alpha`, ten match `alpha` and the excluded `gamma`, and twenty match only `gamma`.
    fn excluded_tree() -> (tempfile::TempDir, Utf8PathBuf) {
        let mut files = numbered_files(30);
        files.extend((0..10).map(|i| (format!("g{i:03}.ts"), "alpha gamma\n")));
        files.extend((0..20).map(|i| (format!("h{i:03}.ts"), "gamma\n")));
        tree_of(&files)
    }

    /// The excluded terms are matched in the text text search kept for the files with a positive hit, so a query with
    /// an exclusion opens each file once, as one without does.
    #[test]
    fn an_excluded_term_opens_no_file_again() {
        let (_dir, root) = excluded_tree();
        let (result, opened, read_again) = Opens::new().search_for(&root, "alpha -gamma", RETAINED_SOURCE_BYTES);
        assert_eq!(result.ranked.len(), 30);
        assert_eq!(result.files_total, 40);
        assert_eq!((opened, read_again), (60, 0));
    }

    /// With no text kept, the excluded terms open only the forty files with a positive hit again, and analysis reads
    /// only the thirty that survive them.
    #[test]
    fn with_no_text_kept_an_excluded_term_opens_only_the_files_with_a_positive_hit_again() {
        let (_dir, root) = excluded_tree();
        let (kept, ..) = Opens::new().search_for(&root, "alpha -gamma", RETAINED_SOURCE_BYTES);
        let (result, opened, read_again) = Opens::new().search_for(&root, "alpha -gamma", 0);
        assert_eq!((opened, read_again), (60 + 40, 30));
        assert_eq!(files(&result, &root), files(&kept, &root));
        assert_eq!(summary(&result.diagnostics), []);
    }

    /// A file with no positive hit is never opened a second time: made unreadable once text search has opened it, it
    /// is not reported.
    #[cfg(unix)]
    #[test]
    fn a_file_with_no_positive_hit_is_not_searched_for_excluded_terms() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, root) = tree(&[("a.ts", "alpha\n"), ("b.ts", "alpha gamma\n"), ("c.ts", "beta\n")]);
        let closed = root.join("c.ts");
        let open = |path: &Utf8Path| {
            let file = open_file(path);
            if path == closed {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000))?;
            }
            file
        };
        let seams =
            FileSeams { open: &open, read: &read_source, retain_bytes: RETAINED_SOURCE_BYTES, search_batch: None };
        let result =
            search_reading(&whole_file_registry(), &request(&root, "alpha -gamma"), DEFAULT_MAX_FILES, None, &seams);
        let unreadable = std::fs::read(&closed).is_err();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o644)).unwrap();
        let result = result.unwrap();
        assert_eq!(files(&result, &root), ["a.ts"]);
        // Running as root, permissions cannot make the file unreadable, so a second open would go unseen.
        if unreadable {
            assert_eq!(summary(&result.diagnostics), []);
        }
    }

    /// A search opens each matching file once, for search and analysis together, whatever the number of files, so the
    /// opens and reads grow linearly with them. Counting them gives the same answer on every machine and load.
    #[rstest]
    #[case::few(250)]
    #[case::four_times_as_many(1000)]
    fn a_search_opens_each_matching_file_exactly_once(#[case] count: usize) {
        let (_dir, root) = tree_of(&numbered_files(count));
        let (result, opened, read_again) = Opens::new().search(&root, RETAINED_SOURCE_BYTES);
        assert_eq!(result.files_total, count as u64);
        assert_eq!(result.ranked.len(), count);
        assert_eq!((opened, read_again), (count as u64, 0));
    }

    /// With no room to keep text, analysis opens the file again, and the output is the same.
    #[test]
    fn a_file_whose_text_was_not_kept_is_opened_again_and_the_output_is_the_same() {
        let (_dir, root) = tree_of(&numbered_files(40));
        let (kept, ..) = Opens::new().search(&root, RETAINED_SOURCE_BYTES);
        let (dropped, opened, read_again) = Opens::new().search(&root, 0);
        assert_eq!((opened, read_again), (40, 40));
        assert_eq!(files(&dropped, &root), files(&kept, &root));
        assert_eq!(dropped.files_total, kept.files_total);
        assert_eq!(summary(&dropped.diagnostics), summary(&kept.diagnostics));
    }

    /// Room for some files: exactly those that fit are not opened again.
    #[test]
    fn only_the_files_that_fit_the_budget_are_opened_again() {
        let (_dir, root) = tree_of(&numbered_files(40));
        // Each file is six bytes, so 100 bytes hold sixteen of them.
        let (result, opened, read_again) = Opens::new().search(&root, 100);
        assert_eq!(result.ranked.len(), 40);
        assert_eq!((opened, read_again), (40, 40 - 16));
    }

    #[test]
    fn a_kept_file_that_is_not_utf8_is_reported_as_lossy_like_a_read_one() {
        let (_dir, root) = tree(&[]);
        std::fs::write(root.join("a.ts"), b"alpha \xFF\n").unwrap();
        let (kept, ..) = Opens::new().search(&root, RETAINED_SOURCE_BYTES);
        let (read, ..) = Opens::new().search(&root, 0);
        assert_eq!(
            summary(&kept.diagnostics),
            [(DiagnosticKind::LossyRead, Some(root.join("a.ts").as_str()), "invalid UTF-8 replaced with U+FFFD")]
        );
        assert_eq!(summary(&kept.diagnostics), summary(&read.diagnostics));
        assert_eq!(files(&kept, &root), files(&read, &root));
    }

    #[test]
    fn a_file_over_the_size_limit_is_skipped_with_one_grouped_line_and_everything_else_is_found() {
        let (_dir, root) = tree(&[("small.ts", "alpha\n")]);
        let mut big = b"alpha\n".to_vec();
        big.resize(usize::try_from(MAX_FILE_BYTES).unwrap() + 1, b'x');
        std::fs::write(root.join("big.ts"), &big).unwrap();
        let result = search(&whole_file_registry(), &request(&root, "alpha")).unwrap();
        assert_eq!(files(&result, &root), ["small.ts"]);
        assert_eq!(result.files_total, 1);
        assert_eq!(
            summary(&result.diagnostics),
            [(DiagnosticKind::Skipped, Some(root.join("big.ts").as_str()), "over 4 MiB")]
        );
    }

    #[test]
    fn a_file_over_the_limit_is_not_read_by_block_retrieval_and_one_at_the_limit_is() {
        let (_dir, root) = tree(&[("a.ts", "alpha\n")]);
        let path = root.join("a.ts");
        let registry = whole_file_registry();
        let ctx = |max_file_bytes| FileContext {
            registry: &registry,
            language: None,
            allow_tests: false,
            max_file_bytes,
            bm25_terms: &[],
        };
        let hits =
            [LineHit { line_number: 1, text: "alpha".to_owned(), match_starts: std::iter::once(0..1).collect() }];
        let never_read = |_: &Utf8Path| -> io::Result<Source> { panic!("an oversize file must not be read") };

        let (mut out, mut diagnostics) = (Vec::new(), Vec::new());
        retrieve_blocks(
            &ctx(5),
            Survivor { path: &path, hits: &hits, text: None },
            &never_read,
            &mut out,
            &mut diagnostics,
        );
        assert!(out.is_empty());
        assert_eq!(summary(&diagnostics), [(DiagnosticKind::Skipped, Some(path.as_str()), "over 5 bytes")]);

        let (mut out, mut diagnostics) = (Vec::new(), Vec::new());
        retrieve_blocks(
            &ctx(6),
            Survivor { path: &path, hits: &hits, text: None },
            &read_source,
            &mut out,
            &mut diagnostics,
        );
        assert_eq!(out.len(), 1);
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn cut_hit_lines_are_counted_in_one_warning_and_normal_lines_report_nothing() {
        let long = format!("alpha {}\n", "x".repeat(5000));
        let (_dir, root) = tree(&[("long.ts", &long), ("normal.ts", "alpha\n")]);
        let result = search(&whole_file_registry(), &request(&root, "alpha")).unwrap();
        assert_eq!(files(&result, &root).len(), 2);
        assert_eq!(
            summary(&result.diagnostics),
            [(
                DiagnosticKind::Warning,
                None,
                "1 matching line was cut to 4096 bytes; a term that matches only past the cut is not seen"
            )]
        );
    }

    #[test]
    fn size_labels_use_whole_mebibytes_or_bytes() {
        assert_eq!(
            (size_label(4 * 1024 * 1024), size_label(1024 * 1024 + 1), size_label(5)),
            ("4 MiB".to_owned(), "1048577 bytes".to_owned(), "5 bytes".to_owned())
        );
    }

    #[test]
    fn an_expired_timeout_stops_text_search_after_its_first_batch_and_says_so() {
        let (searched, analyzed) = (2 * BATCH_FILES_PER_THREAD, 2 * ANALYSIS_FILES_PER_THREAD);
        let total = searched + 20;
        let (_dir, root) = tree_of(&numbered_files(total));
        let result = on_two_threads(|| {
            search_with_ceiling(
                &whole_file_registry(),
                &request(&root, "alpha"),
                DEFAULT_MAX_FILES,
                Some(Duration::ZERO),
            )
        })
        .unwrap();
        // The first text search batch was searched, and the first analysis batch of it was analyzed.
        assert_eq!(result.files_total, searched as u64);
        assert_eq!(result.ranked.len(), analyzed);
        let message = format!("partial result: 0 s timeout expired after searching {searched} of {total} files");
        assert_eq!(summary(&result.diagnostics), [(DiagnosticKind::Warning, None, message.as_str())]);
    }

    #[test]
    fn an_expired_timeout_stops_analysis_between_batches_and_says_so() {
        let analyzed = 2 * ANALYSIS_FILES_PER_THREAD;
        let total = analyzed + 4;
        let (_dir, root) = tree_of(&numbered_files(total));
        let result = on_two_threads(|| {
            search_with_ceiling(
                &whole_file_registry(),
                &request(&root, "alpha"),
                DEFAULT_MAX_FILES,
                Some(Duration::ZERO),
            )
        })
        .unwrap();
        assert_eq!(result.files_total, total as u64);
        assert_eq!(result.ranked.len(), analyzed);
        let message = format!("partial result: 0 s timeout expired after analyzing {analyzed} of {total} files");
        assert_eq!(summary(&result.diagnostics), [(DiagnosticKind::Warning, None, message.as_str())]);
    }

    /// Text search runs as one batch, so it finishes despite the expired timeout; the excluded terms are then checked
    /// in the first batch of matching files only. The files after it are dropped, though none holds `gamma`, and the
    /// warning counts them.
    #[test]
    fn an_expired_timeout_drops_the_files_not_checked_for_excluded_terms_and_says_so() {
        let checked = 2 * BATCH_FILES_PER_THREAD;
        let mut tree: Vec<(String, &str)> = (0..3).map(|i| (format!("f{i:03}.ts"), "alpha\n")).collect();
        tree.extend((0..checked - 3).map(|i| (format!("g{i:03}.ts"), "alpha gamma\n")));
        tree.extend((0..4).map(|i| (format!("h{i:03}.ts"), "alpha\n")));
        let total = checked + 4;
        let (_dir, root) = tree_of(&tree);
        let seams = FileSeams { search_batch: Some(usize::MAX), ..FileSeams::default() };
        let (timed, untimed) = on_two_threads(|| {
            let search = |timeout| {
                let request = request(&root, "alpha -gamma");
                search_reading(&whole_file_registry(), &request, DEFAULT_MAX_FILES, timeout, &seams).unwrap()
            };
            (search(Some(Duration::ZERO)), search(None))
        });
        assert_eq!(files(&timed, &root), ["f000.ts", "f001.ts", "f002.ts"]);
        assert_eq!(timed.files_total, total as u64);
        let message = format!(
            "partial result: 0 s timeout expired after searching {checked} of {total} files for excluded terms"
        );
        assert_eq!(summary(&timed.diagnostics), [(DiagnosticKind::Warning, None, message.as_str())]);
        assert_eq!(
            files(&untimed, &root),
            ["f000.ts", "f001.ts", "f002.ts", "h000.ts", "h001.ts", "h002.ts", "h003.ts"]
        );
        assert_eq!(summary(&untimed.diagnostics), []);
    }

    #[test]
    fn a_timeout_that_is_not_reached_changes_nothing() {
        let (_dir, root) = tree_of(&numbered_files(100));
        let (timed, untimed) = on_two_threads(|| {
            let timed =
                search_with_timeout(&whole_file_registry(), &request(&root, "alpha"), Some(Duration::from_secs(3600)));
            (timed.unwrap(), search(&whole_file_registry(), &request(&root, "alpha")).unwrap())
        });
        assert_eq!(files(&timed, &root), files(&untimed, &root));
        assert_eq!(files(&timed, &root).len(), 100);
        assert!(timed.diagnostics.is_empty());
    }

    #[test]
    fn a_timeout_too_long_to_add_to_the_clock_is_no_deadline() {
        let (_dir, root) = tree_of(&numbered_files(3));
        for timeout in [Duration::MAX, Duration::from_secs(u64::MAX / 2), Duration::from_secs(i64::MAX as u64)] {
            let result = search_with_timeout(&whole_file_registry(), &request(&root, "alpha"), Some(timeout)).unwrap();
            assert_eq!(files(&result, &root).len(), 3);
            assert!(result.diagnostics.is_empty());
        }
    }

    #[test]
    fn a_fractional_timeout_is_named_as_given() {
        let reached = Incomplete { reached: 1, total: 2 };
        assert_eq!(
            incomplete_diagnostic(Some(Duration::from_millis(1500)), "searching", reached, "").message,
            "partial result: 1.5 s timeout expired after searching 1 of 2 files"
        );
    }
}

#[cfg(test)]
mod proptests;
