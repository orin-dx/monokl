//! The first stages of `monokl definition` and `monokl refs`: the files under some paths whose text holds a name, each
//! analyzed once. No index is kept: text search finds the files on every run.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use grep_regex::RegexMatcher;
use rayon::prelude::*;

use super::{
    ANALYSIS_FILES_PER_THREAD, MAX_QUERY_BYTES, Source, analyze_reporting, canonicalize, compile,
    incomplete_diagnostic, lossy_diagnostic, matches_text, read_source, read_under_cap, searchable, skipped,
    source_from_bytes, text_search_diagnostics,
};
use crate::analysis::registry::AnalyzerRegistry;
use crate::analysis::{FileAnalysis, Language, with_parse_threads};
use crate::error::{MonoklError, Result};
use crate::text_search::{
    DEFAULT_MAX_FILES, FileAccess, Incomplete, KeptText, MAX_FILE_BYTES, RETAINED_SOURCE_BYTES, Retention,
    TextSearchOptions, open_file, search_in_batches_with,
};
use crate::types::{Diagnostic, DiagnosticKind};

/// A name, and where to look for it.
#[derive(Clone, Copy, Debug)]
pub struct NameRequest<'a> {
    /// The name, case-sensitive and spelled as the code spells it; at most [`MAX_QUERY_BYTES`].
    pub name: &'a str,
    /// Directories to search and files to read, each canonicalized first. A file reached twice is read once.
    pub paths: &'a [Utf8PathBuf],
    /// Searches test files too, and test code inside source files: Rust items under `#[cfg(test)]` or `#[test]`. A
    /// test file named in `paths` is read either way, because it was asked for.
    pub allow_tests: bool,
    /// Skips hidden files and what `.gitignore` and `.ignore` files exclude, as [`SearchRequest`](super::SearchRequest)
    /// does.
    pub respect_ignore_files: bool,
    /// Reads only this language.
    pub language: Option<Language>,
}

/// What [`analyze_mentions`] found: one `T` per file whose text holds the name, in path order.
pub(super) struct Mentions<T> {
    pub(super) per_file: Vec<(Utf8PathBuf, T)>,
    /// Files whose text holds the name, analyzed or not.
    pub(super) files: u64,
    /// Whether the deadline passed before every file was searched and analyzed.
    pub(super) partial: bool,
    pub(super) diagnostics: Vec<Diagnostic>,
}

/// The regex text search looks for: `name` exactly, case-sensitive, and at a word boundary on each side that starts or
/// ends with a word character. A `$` or other punctuation at an edge is not a word character, so no boundary is asked
/// for there. It finds every file where the name can be an identifier, and the analysis decides which it is.
fn name_pattern(name: &str) -> String {
    let word = |ch: Option<char>| ch.is_some_and(|ch| ch.is_alphanumeric() || ch == '_');
    let left = if word(name.chars().next()) { r"\b" } else { "" };
    let right = if word(name.chars().next_back()) { r"\b" } else { "" };
    format!("(?-i){left}{}{right}", regex::escape(name))
}

/// A file to analyze: its text when text search kept it, and whether it was named rather than found, so its text has
/// not been checked for the name yet.
struct Candidate {
    text: Option<Vec<u8>>,
    named: bool,
}

/// Finds the files under `request.paths` whose text holds `request.name` and hands each one's analysis, with its text,
/// to `each`.
///
/// A directory is searched as `search` searches one, with the same ignore rules, test filter and file ceiling; a file
/// is read when an analyzer owns it and its text holds the name. A file no analyzer owns, or of another language than
/// `request.language`, gets a `Skipped` diagnostic when it was named and is never opened when it was found.
///
/// Bounds: those of [`search_with_timeout`](super::search_with_timeout). Text search reads at most [`MAX_FILE_BYTES`]
/// of each file and keeps at most 16 MiB of their text for analysis; at most [`DEFAULT_MAX_FILES`] files are analyzed
/// over all the paths, and the rest are counted in a `Warning`. Files are analyzed in batches on the parse threads and
/// folded in path order; the deadline is checked between files while searching and between batches while analyzing,
/// and a search that stopped early carries one `Warning` saying how far it got. What `each` returns is held for every
/// file until the end.
///
/// # Errors
///
/// [`MonoklError::QueryTooLong`] for a name over [`MAX_QUERY_BYTES`]; [`MonoklError::Io`] or
/// [`MonoklError::NonUtf8Path`] if a path cannot be canonicalized, before any file is read; [`MonoklError::Walk`] if a
/// directory cannot be listed.
pub(super) fn analyze_mentions<T: Send>(
    registry: &AnalyzerRegistry,
    request: &NameRequest<'_>,
    timeout: Option<Duration>,
    each: &(dyn Fn(&Utf8Path, &Arc<str>, &FileAnalysis) -> T + Sync),
) -> Result<Mentions<T>> {
    let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
    let NameRequest { name, paths, allow_tests, respect_ignore_files, language } = *request;
    let mut found = Mentions { per_file: Vec::new(), files: 0, partial: false, diagnostics: Vec::new() };
    if name.len() > MAX_QUERY_BYTES {
        return Err(MonoklError::QueryTooLong { bytes: name.len(), limit: MAX_QUERY_BYTES });
    }
    if name.trim().is_empty() {
        found.diagnostics.push(skipped(None, "the name is empty; give the identifier to look for"));
        return Ok(found);
    }
    if let Some(language) = language
        && !registry.handles(language)
    {
        found.diagnostics.push(skipped(None, format!("language {language:?} has no analyzer in this build")));
        return Ok(found);
    }
    let pattern = name_pattern(name);
    let matcher = compile(&pattern)?;
    let roots: BTreeSet<Utf8PathBuf> = paths.iter().map(|path| canonicalize(path)).collect::<Result<_>>()?;

    let wanted = |path: &Utf8Path| searchable(registry, language, path);
    let retention = Retention::new(RETAINED_SOURCE_BYTES);
    let access = FileAccess { open: &open_file, retention: Some(&retention) };
    let mut candidates: BTreeMap<Utf8PathBuf, Candidate> = BTreeMap::new();
    let mut partial: Option<Diagnostic> = None;
    let mut over_ceiling = false;
    for root in roots {
        if !root.is_dir() {
            if registry.analyzer_for(&root).is_none() {
                found.diagnostics.push(skipped(Some(&root), "no analyzer for this file"));
            } else if !wanted(&root) {
                found.diagnostics.push(skipped(Some(&root), "not of the language asked for"));
            } else {
                candidates.entry(root).or_insert(Candidate { text: None, named: true });
            }
            continue;
        }
        let max_files = DEFAULT_MAX_FILES.saturating_sub(candidates.len());
        let options =
            TextSearchOptions { allow_tests, respect_ignore_files, max_files, deadline, ..Default::default() };
        let batch = || rayon::current_num_threads() * crate::text_search::BATCH_FILES_PER_THREAD;
        let (mut searched, mut retained, _) =
            search_in_batches_with(&root, &[pattern.as_str()], &options, &wanted, batch, &access)?;
        // The analysis finds the name again in the whole text, so a matching line cut short loses nothing here.
        searched.truncated_lines = 0;
        found.diagnostics.extend(text_search_diagnostics(&searched));
        // A file past the ceiling is counted here; a kept one is counted once below, however many paths reach it.
        found.files += searched.files_total.saturating_sub(searched.hits.len() as u64);
        over_ceiling |= searched.ceiling_hit;
        for path in searched.hits.into_keys() {
            let text = retained.remove(&path).map(KeptText::into_bytes);
            candidates.entry(path).or_insert(Candidate { text, named: false });
        }
        if let Some(reached) = searched.incomplete {
            partial = Some(incomplete_diagnostic(timeout, "searching", reached, ""));
            break;
        }
    }
    if over_ceiling {
        found.diagnostics.push(Diagnostic {
            kind: DiagnosticKind::Warning,
            path: None,
            message: format!(
                "{} files hold `{name}` but only the first {DEFAULT_MAX_FILES} were analyzed; narrow the path",
                found.files
            ),
        });
    }

    let mut candidates: Vec<(Utf8PathBuf, Candidate)> = candidates.into_iter().collect();
    // Asking rayon for its width starts its pool, which a lookup with nothing to analyze must not do.
    let batch_size = if candidates.is_empty() { 1 } else { rayon::current_num_threads() * ANALYSIS_FILES_PER_THREAD };
    let ctx = FileContext { registry, matcher: &matcher, each };
    with_parse_threads(candidates.len(), || {
        let mut analyzed = 0_usize;
        for batch in candidates.chunks_mut(batch_size) {
            if analyzed > 0 && deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                let reached = Incomplete { reached: analyzed as u64, total: candidates.len() as u64 };
                partial = partial.take().or_else(|| Some(incomplete_diagnostic(timeout, "analyzing", reached, "")));
                break;
            }
            let per_file: Vec<(Option<T>, bool, Vec<Diagnostic>)> = batch
                .par_iter_mut()
                .map(|(path, candidate)| {
                    let mut diagnostics = Vec::new();
                    let (value, mentions) = ctx.analyze(path, candidate, &mut diagnostics);
                    (value, mentions, diagnostics)
                })
                .collect();
            for ((path, _), (value, mentions, diagnostics)) in batch.iter().zip(per_file) {
                found.files += u64::from(mentions);
                found.per_file.extend(value.map(|value| (path.clone(), value)));
                found.diagnostics.extend(diagnostics);
            }
            analyzed += batch.len();
        }
    });
    found.partial = partial.is_some();
    found.diagnostics.extend(partial);
    Ok(found)
}

/// What analyzing one candidate needs besides the file.
struct FileContext<'a, T> {
    registry: &'a AnalyzerRegistry,
    /// Finds the name in a named file's text, which text search did not check.
    matcher: &'a RegexMatcher,
    each: &'a (dyn Fn(&Utf8Path, &Arc<str>, &FileAnalysis) -> T + Sync),
}

impl<T> FileContext<'_, T> {
    /// What `each` makes of the file's analysis, or `None` when it was not analyzed, with whether the file's text holds
    /// the name: always for a file text search found, and for a named file once its text is checked.
    fn analyze(
        &self,
        path: &Utf8Path,
        candidate: &mut Candidate,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> (Option<T>, bool) {
        let found = !candidate.named;
        let Some(analyzer) = self.registry.analyzer_for(path) else { return (None, found) };
        let Source { text, lossy } = match candidate.text.take() {
            Some(bytes) => source_from_bytes(bytes),
            None => match read_under_cap(path, MAX_FILE_BYTES, &read_source, diagnostics) {
                Some(source) => source,
                None => return (None, found),
            },
        };
        if candidate.named && !matches_text(self.matcher, &text) {
            return (None, false);
        }
        if lossy {
            diagnostics.push(lossy_diagnostic(path));
        }
        // A copy the caller may keep parts of; the analyzer takes the text itself.
        let shared: Arc<str> = Arc::from(text.as_str());
        let value =
            analyze_reporting(analyzer, path, text, diagnostics).map(|analysis| (self.each)(path, &shared, &analysis));
        (value, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pattern_asks_for_a_word_boundary_only_at_an_edge_that_is_a_word_character() {
        assert_eq!(name_pattern("price"), r"(?-i)\bprice\b");
        assert_eq!(name_pattern("$store"), r"(?-i)\$store\b");
        assert_eq!(name_pattern("Display for Cart"), r"(?-i)\bDisplay for Cart\b");
        assert_eq!(name_pattern("a.b"), r"(?-i)\ba\.b\b");
    }

    #[test]
    fn the_pattern_is_case_sensitive_and_bounded() {
        let matcher = compile(&name_pattern("price")).unwrap();
        assert!(matches_text(&matcher, "let price = 1;"));
        assert!(!matches_text(&matcher, "let Price = 1;"));
        assert!(!matches_text(&matcher, "let prices = 1;"));
        let matcher = compile(&name_pattern("$store")).unwrap();
        assert!(matches_text(&matcher, "use($store)"));
        assert!(!matches_text(&matcher, "use($stores)"));
    }
}
