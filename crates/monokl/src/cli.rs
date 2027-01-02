//! The `monokl` command line: parses arguments, runs a command and prints agent-facing output.
//!
//! This is the agent layer. It budgets a core result and renders it with michi; core never prints.

use std::ffi::OsString;
use std::io::Write;
use std::num::NonZeroUsize;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use camino::Utf8PathBuf;
use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::analysis::lang::{Language, TEST_DIRS};
use crate::analysis::registry::AnalyzerRegistry;
use crate::budget::{Budget, apply_budget, page_len, tokens_in_bytes};
use crate::error::MonoklError;
use crate::file_io::FileIoError;
use crate::output::agent::{
    DEFAULT_SNIPPET_LINES, MAX_DEFINITION_ROWS, MAX_EXTRACT_ROWS, MAX_REF_ROWS, MAX_ROWS, MAX_SNIPPET_LINES,
    MAX_SYMBOL_ROWS, RefsPage, SearchView, SymbolsPage, ToDomainError, definition_row_texts, extract_row_texts,
    ref_row_texts, render_definition, render_error_with_diagnostics, render_extract, render_refs, render_search,
    render_symbols, render_token_counts, search_row_texts, symbol_row_texts,
};
use crate::pipeline::{
    ExtractTarget, NameRequest, SearchRequest, SymbolsRequest, definition, extract, refs, search_with_timeout, symbols,
};
use crate::text_search::DEFAULT_MAX_FILES;
use crate::types::{BlockTarget, CodeBlock, Diagnostic, DiagnosticKind, NameLookup};

/// AST-aware code search for coding agents.
#[derive(Debug, Parser)]
#[command(name = "monokl", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Searches a directory and prints the matching code blocks, best first.
    Search(SearchArgs),
    /// Lists the functions, classes, types and other named declarations of files, in file and line order.
    Symbols(SymbolsArgs),
    /// Prints the whole source of blocks named by `FILE:NAME` or `FILE:LINE`, without the rest of the file.
    Extract(ExtractArgs),
    /// Estimates the tokens of files or standard input, one per three bytes, as `--max-tokens` counts.
    CountTokens(CountTokensArgs),
    /// Prints the file rules of every language as JSON, for the scripts that compare monokl with ripgrep.
    #[command(hide = true)]
    LanguageRules,
    /// Lists the blocks that declare a name under the paths, matched by name: where, what kind and the signature.
    Definition(DefinitionArgs),
    /// Lists the lines that use a name as an identifier under the paths, by the block they are in; matched by name.
    Refs(RefsArgs),
}

#[derive(Debug, Args)]
struct SearchArgs {
    /// The query: words, "quoted phrases", `+required`, `-excluded` and `regex:pattern` terms.
    query: String,
    /// The directory to search.
    #[arg(default_value = ".")]
    path: Utf8PathBuf,
    /// Treats the whole query as one literal term.
    #[arg(long)]
    exact: bool,
    /// Searches test files too.
    #[arg(long)]
    tests: bool,
    /// Searches hidden files and files that .gitignore or .ignore (in the search path or its parents) would exclude.
    #[arg(long)]
    no_ignore: bool,
    /// Searches only this language: typescript, javascript or rust.
    #[arg(long, value_enum)]
    language: Option<Language>,
    /// The most results to print. It also caps the rows `--min-score` keeps.
    /// A page holds at most 125000 rows, the most one response can print; `--offset` reaches the rest.
    #[arg(long, default_value_t = Budget::default().max_results)]
    max_results: usize,
    /// Skips this many ranked rows and prints the next page under the same cut and caps. The relevance cut still
    /// measures against the top row of the whole result; an offset past the last row prints no rows and exits 0.
    #[arg(long, value_name = "N", default_value_t = Budget::default().offset)]
    offset: usize,
    /// The most estimated tokens (one per three bytes) across the printed rows.
    #[arg(long, default_value_t = Budget::default().max_tokens)]
    max_tokens: usize,
    /// Drops the rows scoring below this fraction of the top row's score, but never the top row. A row's
    /// `relevance` column is its percent of the top row's score, so the rows dropped are those with a `relevance` below
    /// 100 times this. 0 keeps every row up to `--max-results`; 1 keeps only the rows that tie with the top.
    #[arg(long, value_name = "FRACTION", default_value_t = Budget::default().min_score, value_parser = parse_min_score)]
    min_score: f64,
    /// The most matching lines each row's snippet shows, 0 to 3; the rest are counted. 0 prints no snippet, so a
    /// variable or type row, which has no signature, shows no declaration text.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_SNIPPET_LINES, value_parser = parse_snippet_lines)]
    snippet_lines: usize,
    /// Stops after this many seconds and prints what was found so far, marked as a partial result. 0 means no limit.
    #[arg(long, value_name = "SECONDS", default_value = "30", value_parser = parse_timeout)]
    timeout: f64,
}

#[derive(Debug, Args)]
struct SymbolsArgs {
    /// The files to list. A directory, or a file of a language monokl does not read, is reported and skipped.
    #[arg(required = true)]
    files: Vec<Utf8PathBuf>,
    /// Also lists test code inside the files: Rust items under `#[cfg(test)]` or `#[test]`.
    #[arg(long)]
    tests: bool,
    /// Skips this many symbols and prints the next page.
    #[arg(long, value_name = "N", default_value_t = 0)]
    offset: usize,
    /// The most estimated tokens (one per three bytes) across the printed rows.
    #[arg(long, default_value_t = Budget::default().max_tokens)]
    max_tokens: usize,
}

#[derive(Debug, Args)]
struct ExtractArgs {
    /// `FILE:NAME` for every block that declares NAME, such as a struct and its impl, or `FILE:LINE` for the innermost
    /// block holding that line, counted from 1. Test code is included. The target splits at its first `:`.
    #[arg(required = true, value_name = "FILE:NAME|FILE:LINE", value_parser = parse_target)]
    targets: Vec<ExtractTarget>,
    /// Skips this many blocks and prints the next page.
    #[arg(long, value_name = "N", default_value_t = 0)]
    offset: usize,
    /// The most estimated tokens (one per three bytes) across the printed rows. A block is never split: one larger
    /// than this is printed only when this is raised.
    #[arg(long, default_value_t = Budget::default().max_tokens)]
    max_tokens: usize,
}

#[derive(Debug, Args)]
struct CountTokensArgs {
    /// The files to count, each as named. A directory or another file that is not regular is reported and skipped.
    #[arg(required_unless_present = "stdin", conflicts_with = "stdin")]
    files: Vec<Utf8PathBuf>,
    /// Counts standard input instead of files.
    #[arg(long)]
    stdin: bool,
}

#[derive(Debug, Args)]
struct DefinitionArgs {
    /// The name as declared, case-sensitive: `mergeConfig`, `Cart`, or a Rust impl's name such as `Display for Cart`.
    #[arg(value_parser = parse_name)]
    name: String,
    #[command(flatten)]
    lookup: LookupArgs,
}

#[derive(Debug, Args)]
struct RefsArgs {
    /// The identifier, case-sensitive: `mergeConfig`, `Cart`, `$store`.
    #[arg(value_parser = parse_identifier)]
    name: String,
    #[command(flatten)]
    lookup: LookupArgs,
}

/// Where `definition` and `refs` look, and how much they print.
#[derive(Debug, Args)]
struct LookupArgs {
    /// Directories to search and files to read.
    #[arg(default_value = ".")]
    paths: Vec<Utf8PathBuf>,
    /// Reads test files too, and test code inside files: Rust items under `#[cfg(test)]` or `#[test]`.
    #[arg(long)]
    tests: bool,
    /// Reads hidden files and files that .gitignore or .ignore (in the path or its parents) would exclude.
    #[arg(long)]
    no_ignore: bool,
    /// Reads only this language: typescript, javascript or rust.
    #[arg(long, value_enum)]
    language: Option<Language>,
    /// Skips this many rows and prints the next page.
    #[arg(long, value_name = "N", default_value_t = 0)]
    offset: usize,
    /// The most estimated tokens (one per three bytes) across the printed rows.
    #[arg(long, default_value_t = Budget::default().max_tokens)]
    max_tokens: usize,
    /// Stops after this many seconds and prints what was found so far, marked as a partial result. 0 means no limit.
    #[arg(long, value_name = "SECONDS", default_value = "30", value_parser = parse_timeout)]
    timeout: f64,
}

impl LookupArgs {
    fn request<'a>(&'a self, name: &'a str) -> NameRequest<'a> {
        NameRequest {
            name,
            paths: &self.paths,
            allow_tests: self.tests,
            respect_ignore_files: !self.no_ignore,
            language: self.language,
        }
    }

    /// The deadline `--timeout` asks for; `0` asks for none.
    fn timeout(&self) -> Option<Duration> {
        Duration::try_from_secs_f64(self.timeout).ok().filter(|_| self.timeout > 0.0)
    }
}

/// Reads an identifier to look up: letters, digits, `_` and `$`, not starting with a digit.
fn parse_identifier(text: &str) -> Result<String, String> {
    let word = |ch: char| ch.is_alphanumeric() || ch == '_' || ch == '$';
    match text.chars().next() {
        None => Err("the name is empty".to_owned()),
        Some(first) if first.is_numeric() || !text.chars().all(word) => {
            Err(format!("`{text}` is not an identifier: use letters, digits, `_` and `$`, not starting with a digit"))
        }
        Some(_) => Ok(text.to_owned()),
    }
}

/// Reads a name to look up: anything but empty or blank.
fn parse_name(text: &str) -> Result<String, String> {
    if text.trim().is_empty() { Err("the name is empty".to_owned()) } else { Ok(text.to_owned()) }
}

/// Reads an extract target: `FILE:NAME`, or `FILE:LINE` when everything after the first `:` is digits.
fn parse_target(text: &str) -> Result<ExtractTarget, String> {
    let shape = || format!("`{text}` is not FILE:NAME or FILE:LINE");
    let (file, block) =
        text.split_once(':').filter(|(file, block)| !file.is_empty() && !block.is_empty()).ok_or_else(shape)?;
    let block = if block.bytes().all(|byte| byte.is_ascii_digit()) {
        let line: usize = block.parse().map_err(|e| format!("`{block}` is not a line number: {e}"))?;
        BlockTarget::Line(
            NonZeroUsize::new(line).ok_or_else(|| format!("`{block}` is not a line: lines count from 1"))?,
        )
    } else {
        BlockTarget::Name(block.to_owned())
    };
    Ok(ExtractTarget { file: Utf8PathBuf::from(file), block })
}

/// Reads `--timeout`: a non-negative number of seconds, fractions allowed.
fn parse_timeout(text: &str) -> Result<f64, String> {
    let seconds: f64 = text.parse().map_err(|e| format!("`{text}` is not a number of seconds: {e}"))?;
    Duration::try_from_secs_f64(seconds)
        .map(|_| seconds)
        .map_err(|e| format!("`{text}` is not a usable number of seconds: {e}"))
}

/// Reads `--min-score`: a share of the top score, from 0 to 1.
fn parse_min_score(text: &str) -> Result<f64, String> {
    let fraction: f64 = text.parse().map_err(|e| format!("`{text}` is not a fraction: {e}"))?;
    if (0.0..=1.0).contains(&fraction) { Ok(fraction) } else { Err(format!("`{text}` is not between 0 and 1")) }
}

/// Reads `--snippet-lines`: a count from 0 to [`MAX_SNIPPET_LINES`].
fn parse_snippet_lines(text: &str) -> Result<usize, String> {
    let lines: usize = text.parse().map_err(|e| format!("`{text}` is not a number of lines: {e}"))?;
    if lines <= MAX_SNIPPET_LINES {
        Ok(lines)
    } else {
        Err(format!("`{text}` is more than the {MAX_SNIPPET_LINES} lines a snippet can show"))
    }
}

/// How long past its `--timeout` a search, `definition` or `refs` may run before [`run_process`] ends it. Each checks its
/// deadline only between files and between batches, so a parse, an ignore file being compiled or an open that does not
/// return can hold it past the deadline, and only ending the process stops work inside a dependency.
pub const HARD_STOP_GRACE: Duration = Duration::from_secs(5);

/// Runs the command line with `args`, writing results to `out` and errors to `err`.
///
/// Returns success when the command ran, even if it found nothing; failure for any error.
#[must_use = "the exit code reports whether the command succeeded"]
pub fn run<I, T>(args: I, out: &mut impl Write, err: &mut impl Write) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    run_with(args, out, err, false)
}

/// [`run`] for the `monokl` process: the arguments it was started with, on stdout and stderr.
///
/// A search, `definition` or `refs` still running [`HARD_STOP_GRACE`] after its `--timeout` ends the process: it prints
/// its output with no rows and one `partial result` warning that says so, and exits 0 as an expired one does. Nothing is printed twice: whichever
/// of the search and the stop comes first prints, and the other does not. If the thread that would stop it cannot start,
/// the search runs without it.
#[must_use = "the exit code reports whether the command succeeded"]
pub fn run_process() -> ExitCode {
    run_with(std::env::args_os(), &mut std::io::stdout(), &mut std::io::stderr(), true)
}

fn run_with<I, T>(args: I, out: &mut impl Write, err: &mut impl Write, hard_stop: bool) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(e) => {
            // clap renders help and version on stdout and usage errors on stderr, with its own exit codes.
            let code = e.exit_code();
            let target: &mut dyn Write = if e.use_stderr() { err } else { out };
            let _written = write!(target, "{e}");
            return ExitCode::from(u8::try_from(code).unwrap_or(2));
        }
    };
    match cli.command {
        Command::Search(args) => {
            let stop =
                || arm_hard_stop(timeout(&args), "search", |diagnostics| render_diagnostics_only(&args, diagnostics));
            print_result(hard_stop.then(stop).flatten(), run_search(&args), out, err)
        }
        Command::Symbols(args) => match run_symbols(&args) {
            Ok(text) => exit_code(writeln!(out, "{text}"), ExitCode::SUCCESS),
            Err(text) => exit_code(writeln!(err, "{text}"), ExitCode::FAILURE),
        },
        Command::Extract(args) => match run_extract(&args) {
            Ok(text) => exit_code(writeln!(out, "{text}"), ExitCode::SUCCESS),
            Err(text) => exit_code(writeln!(err, "{text}"), ExitCode::FAILURE),
        },
        Command::CountTokens(args) => match run_count_tokens(&args) {
            Ok(text) => exit_code(writeln!(out, "{text}"), ExitCode::SUCCESS),
            Err(text) => exit_code(writeln!(err, "{text}"), ExitCode::FAILURE),
        },
        Command::LanguageRules => exit_code(writeln!(out, "{}", language_rules_json()), ExitCode::SUCCESS),
        Command::Definition(args) => {
            let stop = || {
                arm_hard_stop(args.lookup.timeout(), "lookup", |diagnostics| definition_stopped(&args, &diagnostics))
            };
            print_result(hard_stop.then(stop).flatten(), run_definition(&args), out, err)
        }
        Command::Refs(args) => {
            let stop =
                || arm_hard_stop(args.lookup.timeout(), "lookup", |diagnostics| refs_stopped(&args, &diagnostics));
            print_result(hard_stop.then(stop).flatten(), run_refs(&args), out, err)
        }
    }
}

/// Prints a command's `result`, unless its `watchdog` already stopped it: then this thread waits for the watchdog,
/// which is printing and ends the process.
fn print_result(
    watchdog: Option<Watchdog>,
    result: Result<String, String>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    if watchdog.is_some_and(|watchdog| !watchdog.claim()) {
        loop {
            std::thread::park();
        }
    }
    match result {
        Ok(text) => exit_code(writeln!(out, "{text}"), ExitCode::SUCCESS),
        Err(text) => exit_code(writeln!(err, "{text}"), ExitCode::FAILURE),
    }
}

/// `["a","b"]`. Every string in the rules is plain ASCII with nothing to escape.
fn json_strings(items: &[&str]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| format!("\"{item}\"")).collect();
    format!("[{}]", quoted.join(","))
}

/// The rules in [`crate::analysis::lang`] as one line of JSON, so a script reads them instead of copying them.
fn language_rules_json() -> String {
    let languages: Vec<String> = Language::ALL
        .into_iter()
        .filter_map(|language| {
            let name = language.to_possible_value()?.get_name().to_owned();
            let rules = language.rules();
            Some(format!(
                "{{\"name\":\"{name}\",\"extensions\":{},\"excluded_suffixes\":{},\"test_stem_suffixes\":{},\"test_stems\":{}}}",
                json_strings(rules.extensions),
                json_strings(rules.excluded_suffixes),
                json_strings(rules.test_stem_suffixes),
                json_strings(rules.test_stems),
            ))
        })
        .collect();
    format!("{{\"test_dirs\":{},\"languages\":[{}]}}", json_strings(TEST_DIRS), languages.join(","))
}

/// `ok` unless the write failed. A closed reader (`| head`) is not a failure.
fn exit_code(written: std::io::Result<()>, ok: ExitCode) -> ExitCode {
    match written {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => ExitCode::FAILURE,
        Ok(()) | Err(_) => ok,
    }
}

fn registry() -> AnalyzerRegistry {
    let analyzers: Vec<Arc<dyn crate::analysis::LanguageAnalyzer>> = vec![
        #[cfg(feature = "lang-ts")]
        Arc::new(crate::analysis::ts::TsAnalyzer::new()),
        #[cfg(feature = "lang-rust")]
        Arc::new(crate::analysis::rust::RustAnalyzer::new()),
    ];
    AnalyzerRegistry::new(analyzers)
}

/// The analyzers `symbols` and `extract` use: they extract every named declaration, not only the blocks a search returns.
fn symbols_registry() -> AnalyzerRegistry {
    let analyzers: Vec<Arc<dyn crate::analysis::LanguageAnalyzer>> = vec![
        #[cfg(feature = "lang-ts")]
        Arc::new(crate::analysis::ts::TsAnalyzer::every_declaration()),
        #[cfg(feature = "lang-rust")]
        Arc::new(crate::analysis::rust::RustAnalyzer::every_declaration()),
    ];
    AnalyzerRegistry::new(analyzers)
}

/// The analyzers `refs` uses: those of `symbols`, also recording where `name` is used as an identifier.
fn refs_registry(name: &str) -> AnalyzerRegistry {
    let analyzers: Vec<Arc<dyn crate::analysis::LanguageAnalyzer>> = vec![
        #[cfg(feature = "lang-ts")]
        Arc::new(crate::analysis::ts::TsAnalyzer::every_declaration().with_occurrences_of(name)),
        #[cfg(feature = "lang-rust")]
        Arc::new(crate::analysis::rust::RustAnalyzer::every_declaration().with_occurrences_of(name)),
    ];
    AnalyzerRegistry::new(analyzers)
}

fn run_search(args: &SearchArgs) -> Result<String, String> {
    let request = SearchRequest {
        root: &args.path,
        query: &args.query,
        exact: args.exact,
        allow_tests: args.tests,
        respect_ignore_files: !args.no_ignore,
        language: args.language,
    };
    let result = search_with_timeout(&registry(), &request, timeout(args)).map_err(|e| error_text(&e))?;

    let mut ranked = result.ranked;
    let mut diagnostics = result.diagnostics;
    relativize_all(ranked.iter_mut().map(|block| &mut block.block), &mut diagnostics);
    if result.ceiling_hit {
        diagnostics.push(Diagnostic {
            kind: DiagnosticKind::Warning,
            path: None,
            message: format!(
                "{} files matched but hits were kept for only the first {DEFAULT_MAX_FILES}; narrow the query or path",
                result.files_total
            ),
        });
    }
    let (budget, view) = budget_and_view(args);
    let total_before = ranked.len();
    let row_texts = search_row_texts(&ranked, view.snippet_lines);
    let response = apply_budget(ranked, total_before, &budget, &row_texts, diagnostics);
    Ok(render_search(&response, &view))
}

fn run_symbols(args: &SymbolsArgs) -> Result<String, String> {
    let request = SymbolsRequest { files: &args.files, allow_tests: args.tests };
    let result = symbols(&symbols_registry(), &request).map_err(|e| error_text(&e))?;
    let mut blocks = result.symbols;
    let mut diagnostics = result.diagnostics;
    relativize_all(blocks.iter_mut(), &mut diagnostics);
    let texts = symbol_row_texts(&blocks);
    let start = args.offset.min(blocks.len());
    let page = texts.get(start..).unwrap_or_default();
    let shown = page_len(page, MAX_SYMBOL_ROWS, args.max_tokens);
    let rows = blocks.get(start..start + shown).unwrap_or_default();
    Ok(render_symbols(&SymbolsPage { rows, total: blocks.len(), offset: args.offset, diagnostics: &diagnostics }))
}

fn run_extract(args: &ExtractArgs) -> Result<String, String> {
    let result = extract(&symbols_registry(), &args.targets).map_err(|e| error_text(&e))?;
    let mut blocks = result.blocks;
    let mut diagnostics = result.diagnostics;
    relativize_all(blocks.iter_mut(), &mut diagnostics);
    let texts = extract_row_texts(&blocks);
    let start = args.offset.min(blocks.len());
    let page = texts.get(start..).unwrap_or_default();
    let shown = page_len(page, MAX_EXTRACT_ROWS, args.max_tokens);
    let rows = blocks.get(start..start + shown).unwrap_or_default();
    Ok(render_extract(&SymbolsPage { rows, total: blocks.len(), offset: args.offset, diagnostics: &diagnostics }))
}

/// Prints the blocks that declare the name, or a `not_found` error when a lookup that read every file it meant to found
/// none; a partial lookup prints its empty page with the warning instead, since the declaration may be in what it missed.
fn run_definition(args: &DefinitionArgs) -> Result<String, String> {
    let request = args.lookup.request(&args.name);
    let result = definition(&symbols_registry(), &request, args.lookup.timeout()).map_err(|e| error_text(&e))?;
    let mut blocks = result.definitions;
    let mut diagnostics = result.diagnostics;
    relativize_all(blocks.iter_mut(), &mut diagnostics);
    if blocks.is_empty() && !result.partial {
        let error = MonoklError::NameNotFound {
            name: args.name.clone(),
            lookup: NameLookup::Declaration,
            files_mentioning: result.files_mentioning,
        };
        return Err(render_error_with_diagnostics(&error, &diagnostics));
    }
    let texts = definition_row_texts(&blocks);
    let start = args.lookup.offset.min(blocks.len());
    let page = texts.get(start..).unwrap_or_default();
    let shown = page_len(page, MAX_DEFINITION_ROWS, args.lookup.max_tokens);
    let rows = blocks.get(start..start + shown).unwrap_or_default();
    let page = SymbolsPage { rows, total: blocks.len(), offset: args.lookup.offset, diagnostics: &diagnostics };
    Ok(render_definition(&page, &args.name))
}

/// Prints the lines that use the name, or a `not_found` error when a lookup that read every file it meant to found
/// none, in test code either; a partial lookup prints its empty page with the warning instead.
fn run_refs(args: &RefsArgs) -> Result<String, String> {
    let request = args.lookup.request(&args.name);
    let registry = refs_registry(&args.name);
    let result = refs(&registry, &request, args.lookup.timeout()).map_err(|e| error_text(&e))?;
    let mut references = result.refs;
    let mut diagnostics = result.diagnostics;
    relativize_all(std::iter::empty(), &mut diagnostics);
    if let Some(cwd) = std::env::current_dir().ok().and_then(|dir| Utf8PathBuf::from_path_buf(dir).ok()) {
        for reference in &mut references {
            relativize(&mut reference.file, &cwd);
        }
    }
    if references.is_empty() && !result.partial && result.test_refs_left_out == 0 {
        let error = MonoklError::NameNotFound {
            name: args.name.clone(),
            lookup: NameLookup::Identifier,
            files_mentioning: result.files_mentioning,
        };
        return Err(render_error_with_diagnostics(&error, &diagnostics));
    }
    let texts = ref_row_texts(&references);
    let start = args.lookup.offset.min(references.len());
    let page = texts.get(start..).unwrap_or_default();
    let shown = page_len(page, MAX_REF_ROWS, args.lookup.max_tokens);
    let rows = references.get(start..start + shown).unwrap_or_default();
    Ok(render_refs(&RefsPage {
        name: &args.name,
        rows,
        total: references.len(),
        offset: args.lookup.offset,
        test_refs_left_out: result.test_refs_left_out,
        diagnostics: &diagnostics,
    }))
}

/// Counts each file by its size, so none is read, or standard input as it streams past. A file that does not exist
/// fails the command before anything prints.
fn run_count_tokens(args: &CountTokensArgs) -> Result<String, String> {
    let io_error = |path: &str, source: std::io::Error| error_text(&MonoklError::Io(FileIoError::read(path, source)));
    if args.stdin {
        let bytes = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink())
            .map_err(|source| io_error("standard input", source))?;
        return Ok(render_token_counts(&[(None, tokens_in_bytes(usize::try_from(bytes).unwrap_or(usize::MAX)))], &[]));
    }
    let mut counts = Vec::with_capacity(args.files.len());
    let mut diagnostics = Vec::new();
    for file in &args.files {
        let metadata = std::fs::metadata(file).map_err(|source| io_error(file.as_str(), source))?;
        // The size of anything but a regular file says nothing about what reading it yields.
        let skip = |message: &str| Diagnostic {
            kind: DiagnosticKind::Skipped,
            path: Some(file.clone()),
            message: message.to_owned(),
        };
        if metadata.is_dir() {
            diagnostics.push(skip("is a directory; name the files in it"));
        } else if !metadata.is_file() {
            diagnostics.push(skip("not a regular file; pipe it to --stdin"));
        } else {
            counts.push((Some(file.as_path()), tokens_in_bytes(usize::try_from(metadata.len()).unwrap_or(usize::MAX))));
        }
    }
    Ok(render_token_counts(&counts, &diagnostics))
}

/// Prints paths relative to the working directory when they are under it, so every row spends fewer tokens.
fn relativize_all<'a>(blocks: impl Iterator<Item = &'a mut CodeBlock>, diagnostics: &mut [Diagnostic]) {
    let Some(cwd) = std::env::current_dir().ok().and_then(|dir| Utf8PathBuf::from_path_buf(dir).ok()) else { return };
    for block in blocks {
        relativize(&mut block.file, &cwd);
    }
    for path in diagnostics.iter_mut().filter_map(|diagnostic| diagnostic.path.as_mut()) {
        relativize(path, &cwd);
    }
}

/// Starts the watchdog that ends a command [`HARD_STOP_GRACE`] after its timeout, printing what `render` makes of the
/// stop's warning, or none when it has no timeout. `what` names the command in the warning.
fn arm_hard_stop(
    timeout: Option<Duration>,
    what: &str,
    render: impl FnOnce(Vec<Diagnostic>) -> String,
) -> Option<Watchdog> {
    let timeout = timeout?;
    let after = timeout.checked_add(HARD_STOP_GRACE)?;
    let text = render(hard_stop_diagnostics(timeout, what));
    Watchdog::arm(after, text, std::io::stdout(), || std::process::exit(0))
}

/// The one warning of a command that [`arm_hard_stop`]'s watchdog stopped.
fn hard_stop_diagnostics(timeout: Duration, what: &str) -> Vec<Diagnostic> {
    let message = format!(
        "partial result: {} s timeout expired and the {what} was still running {} s later, so it was stopped and none \
         of what it found is shown; a file it was reading or parsing did not return",
        timeout.as_secs_f64(),
        HARD_STOP_GRACE.as_secs()
    );
    vec![Diagnostic { kind: DiagnosticKind::Warning, path: None, message }]
}

/// A `definition` page with no rows, only `diagnostics`.
fn definition_stopped(args: &DefinitionArgs, diagnostics: &[Diagnostic]) -> String {
    render_definition(&SymbolsPage { rows: &[], total: 0, offset: args.lookup.offset, diagnostics }, &args.name)
}

/// A `refs` page with no rows, only `diagnostics`.
fn refs_stopped(args: &RefsArgs, diagnostics: &[Diagnostic]) -> String {
    render_refs(&RefsPage {
        name: &args.name,
        rows: &[],
        total: 0,
        offset: args.lookup.offset,
        test_refs_left_out: 0,
        diagnostics,
    })
}

/// A search's output with no rows, only `diagnostics`.
fn render_diagnostics_only(args: &SearchArgs, diagnostics: Vec<Diagnostic>) -> String {
    let (budget, view) = budget_and_view(args);
    render_search(&apply_budget(Vec::new(), 0, &budget, &[], diagnostics), &view)
}

/// Decides who prints a search's output: the search when it finishes, or a thread that prints something else and ends
/// the process when it does not finish in time.
struct Watchdog {
    claimed: Arc<AtomicBool>,
}

impl Watchdog {
    /// Starts a thread that, `after` this long, writes `text` to `out` and calls `exit`, unless [`Watchdog::claim`] came
    /// first. `None` when the thread cannot start.
    fn arm(
        after: Duration,
        text: String,
        mut out: impl Write + Send + 'static,
        exit: impl FnOnce() + Send + 'static,
    ) -> Option<Self> {
        let claimed = Arc::new(AtomicBool::new(false));
        let theirs = Arc::clone(&claimed);
        let fire = move || {
            std::thread::sleep(after);
            if !theirs.swap(true, Ordering::AcqRel) {
                let _written = writeln!(out, "{text}").and_then(|()| out.flush());
                exit();
            }
        };
        std::thread::Builder::new().name("monokl-hard-stop".to_owned()).spawn(fire).ok()?;
        Some(Self { claimed })
    }

    /// Takes the output for the search: `false` when the watchdog already has it.
    fn claim(&self) -> bool {
        !self.claimed.swap(true, Ordering::AcqRel)
    }
}

/// The deadline `--timeout` asks for; `0` asks for none.
fn timeout(args: &SearchArgs) -> Option<Duration> {
    Duration::try_from_secs_f64(args.timeout).ok().filter(|_| args.timeout > 0.0)
}

fn budget_and_view(args: &SearchArgs) -> (Budget, SearchView) {
    // michi cannot print a table of more than MAX_ROWS rows; past it the page ends there and the paging hint names the
    // next offset.
    let max_results = args.max_results.min(MAX_ROWS);
    let budget = Budget { max_results, max_tokens: args.max_tokens, min_score: args.min_score, offset: args.offset };
    let view = SearchView { snippet_lines: args.snippet_lines, max_results, min_score: args.min_score };
    (budget, view)
}

fn relativize(path: &mut Utf8PathBuf, base: &Utf8PathBuf) {
    if let Ok(relative) = path.strip_prefix(base) {
        *path = relative.to_owned();
    }
}

fn error_text(error: &MonoklError) -> String {
    error.to_domain_error().render(michi::OutputFormat::Text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_args(args: &[&str]) -> (ExitCode, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(std::iter::once("monokl").chain(args.iter().copied()), &mut out, &mut err);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    /// A writer the test can read after the watchdog thread wrote to it.
    #[derive(Clone, Default)]
    struct Shared(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    fn armed(after: Duration) -> (Watchdog, Shared, std::sync::mpsc::Receiver<()>) {
        let (out, (exited, exits)) = (Shared::default(), std::sync::mpsc::channel());
        let watchdog = Watchdog::arm(after, "stopped".to_owned(), out.clone(), move || exited.send(()).unwrap());
        (watchdog.unwrap(), out, exits)
    }

    #[test]
    fn a_search_that_does_not_claim_its_output_in_time_is_stopped_with_the_watchdog_text() {
        let (watchdog, out, exits) = armed(Duration::from_millis(10));
        assert_eq!(exits.recv_timeout(Duration::from_secs(10)), Ok(()));
        assert_eq!(out.text(), "stopped\n");
        assert!(!watchdog.claim(), "the search must not print after the watchdog did");
    }

    #[test]
    fn a_search_that_claims_its_output_first_is_never_stopped() {
        let (watchdog, out, exits) = armed(Duration::from_millis(50));
        assert!(watchdog.claim());
        // The thread drops `exit` without calling it once it finds the output claimed.
        assert_eq!(exits.recv_timeout(Duration::from_secs(10)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
        assert_eq!(out.text(), "");
    }

    #[test]
    fn the_hard_stop_prints_an_empty_search_marked_as_a_partial_result() {
        let search = Cli::try_parse_from(["monokl", "search", "alpha", "--timeout", "0.5"]).unwrap().command;
        let args = match search {
            Command::Search(args) => Some(args),
            Command::Symbols(_)
            | Command::Extract(_)
            | Command::CountTokens(_)
            | Command::LanguageRules
            | Command::Definition(_)
            | Command::Refs(_) => None,
        }
        .unwrap();
        let text = render_diagnostics_only(&args, hard_stop_diagnostics(Duration::from_millis(500), "search"));
        assert_eq!(
            text,
            "search: []\ntotalCount: 0\nhelp[2]: \"partial result: 0.5 s timeout expired and the search was still running 5 s later, so it \
             was stopped and none of what it found is shown; a file it was reading or parsing did not return\",\"only \
             declarations and the members of their classes, objects, impls and traits are searched; for text in tests, \
             calls or config try rg\""
        );
    }

    #[test]
    fn the_hard_stop_prints_an_empty_definition_and_refs_page_marked_as_a_partial_result() {
        let diagnostics = hard_stop_diagnostics(Duration::from_millis(500), "lookup");
        let stopped = |argv: &[&str]| match Cli::try_parse_from(argv).unwrap().command {
            Command::Definition(args) => definition_stopped(&args, &diagnostics),
            Command::Refs(args) => refs_stopped(&args, &diagnostics),
            Command::Search(_)
            | Command::Symbols(_)
            | Command::Extract(_)
            | Command::CountTokens(_)
            | Command::LanguageRules => String::new(),
        };
        let warning = "partial result: 0.5 s timeout expired and the lookup was still running 5 s later, so it was \
                       stopped and none of what it found is shown; a file it was reading or parsing did not return";
        assert_eq!(
            stopped(&["monokl", "definition", "alpha", "--timeout", "0.5"]),
            format!("definition: []\ntotalCount: 0\nhelp[1]: \"{warning}\"")
        );
        assert_eq!(
            stopped(&["monokl", "refs", "alpha", "--timeout", "0.5"]),
            format!(
                "refs: []\ntotalCount: 0\nhelp[2]: \"matched by name, not resolved; uses in other blocks first, then \
                 top-level lines, then inside `alpha` itself\",\"{warning}\""
            )
        );
    }

    #[test]
    fn help_goes_to_stdout_and_succeeds() {
        let (code, out, err) = run_args(&["--help"]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(out.contains("Searches a directory"), "got: {out}");
        assert_eq!(err, "");
    }

    #[test]
    fn help_lists_the_symbols_command_and_its_flags() {
        let (_, out, _) = run_args(&["--help"]);
        assert!(out.contains("symbols       Lists the functions, classes, types"), "got: {out}");
        let (code, out, _) = run_args(&["symbols", "--help"]);
        assert_eq!(code, ExitCode::SUCCESS);
        for flag in ["--tests", "--offset <N>", "--max-tokens <MAX_TOKENS>", "[default: 20000]"] {
            assert!(out.contains(flag), "{flag}: {out}");
        }
    }

    #[test]
    fn help_lists_the_extract_and_count_tokens_commands_and_their_flags() {
        let (_, out, _) = run_args(&["--help"]);
        assert!(
            out.contains("extract       Prints the whole source of blocks named by `FILE:NAME` or `FILE:LINE`"),
            "got: {out}"
        );
        assert!(out.contains("count-tokens  Estimates the tokens of files"), "got: {out}");
        let (code, out, _) = run_args(&["extract", "--help"]);
        assert_eq!(code, ExitCode::SUCCESS);
        for flag in ["<FILE:NAME|FILE:LINE>...", "--offset <N>", "--max-tokens <MAX_TOKENS>", "[default: 20000]"] {
            assert!(out.contains(flag), "{flag}: {out}");
        }
        let (code, out, _) = run_args(&["count-tokens", "--help"]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(out.contains("--stdin"), "got: {out}");
    }

    #[test]
    fn a_target_is_a_name_or_a_line_after_the_first_colon() {
        let target = |file: &str, block| Ok(ExtractTarget { file: Utf8PathBuf::from(file), block });
        let name = |name: &str| BlockTarget::Name(name.to_owned());
        let line = |line| BlockTarget::Line(NonZeroUsize::new(line).unwrap());
        assert_eq!(parse_target("src/a.ts:price"), target("src/a.ts", name("price")));
        assert_eq!(parse_target("src/a.ts:12"), target("src/a.ts", line(12)));
        assert_eq!(parse_target("src/a.rs:fmt::Display for Cart"), target("src/a.rs", name("fmt::Display for Cart")));
        assert_eq!(parse_target("src/a.ts:x1"), target("src/a.ts", name("x1")));
    }

    #[test]
    fn a_target_without_a_file_a_block_or_a_line_from_one_is_refused_with_why() {
        for (text, reason) in [
            ("src/a.ts", "`src/a.ts` is not FILE:NAME or FILE:LINE"),
            (":price", "`:price` is not FILE:NAME or FILE:LINE"),
            ("src/a.ts:", "`src/a.ts:` is not FILE:NAME or FILE:LINE"),
            ("src/a.ts:0", "`0` is not a line: lines count from 1"),
            (
                "src/a.ts:99999999999999999999",
                "`99999999999999999999` is not a line number: number too large to fit in target type",
            ),
        ] {
            assert_eq!(parse_target(text), Err(reason.to_owned()), "{text}");
            let (code, out, err) = run_args(&["extract", text]);
            assert_eq!((code, out.as_str()), (ExitCode::from(2), ""), "{text}");
            assert!(err.contains(reason), "{text}: {err}");
        }
    }

    #[test]
    fn count_tokens_needs_files_or_stdin_but_not_both() {
        let (code, out, err) = run_args(&["count-tokens"]);
        assert_eq!((code, out.as_str()), (ExitCode::from(2), ""));
        assert!(err.contains("<FILES>..."), "got: {err}");
        let (code, out, err) = run_args(&["count-tokens", "a.ts", "--stdin"]);
        assert_eq!((code, out.as_str()), (ExitCode::from(2), ""));
        assert!(err.contains("cannot be used with '--stdin'"), "got: {err}");
    }

    #[test]
    fn language_rules_are_one_line_of_json_for_every_language() {
        let (code, out, err) = run_args(&["language-rules"]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(err, "");
        assert_eq!(
            out,
            concat!(
                r#"{"test_dirs":["__tests__","test","tests","spec"],"languages":["#,
                r#"{"name":"typescript","extensions":["ts","tsx","mts","cts"],"#,
                r#""excluded_suffixes":[".d.ts",".d.mts",".d.cts"],"test_stem_suffixes":[".test",".spec"],"test_stems":[]},"#,
                r#"{"name":"javascript","extensions":["js","jsx","mjs","cjs"],"#,
                r#""excluded_suffixes":[],"test_stem_suffixes":[".test",".spec"],"test_stems":[]},"#,
                r#"{"name":"rust","extensions":["rs"],"#,
                r#""excluded_suffixes":[],"test_stem_suffixes":["_test","_tests"],"test_stems":["test","tests"]}"#,
                "]}\n"
            )
        );
    }

    #[test]
    fn language_rules_are_not_listed_in_help() {
        let (_, out, _) = run_args(&["--help"]);
        assert!(!out.contains("language-rules"), "got: {out}");
    }

    struct FailingWriter(std::io::ErrorKind);

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(self.0.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(self.0.into())
        }
    }

    #[test]
    fn a_failed_stdout_write_fails_the_command_but_a_closed_pipe_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let args = ["monokl", "search", "zzzqqqxx", dir.path().to_str().unwrap()];
        let failed = run(args, &mut FailingWriter(std::io::ErrorKind::StorageFull), &mut Vec::new());
        assert_eq!(failed, ExitCode::FAILURE);
        let closed = run(args, &mut FailingWriter(std::io::ErrorKind::BrokenPipe), &mut Vec::new());
        assert_eq!(closed, ExitCode::SUCCESS);
    }

    #[test]
    fn a_missing_query_is_a_usage_error_on_stderr() {
        let (code, out, err) = run_args(&["search"]);
        assert_eq!(code, ExitCode::from(2));
        assert_eq!(out, "");
        assert!(err.contains("<QUERY>"), "got: {err}");
    }

    #[test]
    fn a_usage_error_names_the_flag_and_the_value_and_exits_with_2() {
        for (flag, value, reason) in [
            ("--min-score", "1.5", "`1.5` is not between 0 and 1"),
            ("--min-score", "-0.1", "`-0.1` is not between 0 and 1"),
            ("--min-score", "NaN", "`NaN` is not between 0 and 1"),
            ("--min-score", "inf", "`inf` is not between 0 and 1"),
            ("--min-score", "most", "`most` is not a fraction: invalid float literal"),
            ("--snippet-lines", "4", "`4` is more than the 3 lines a snippet can show"),
            ("--snippet-lines", "-1", "`-1` is not a number of lines: invalid digit found in string"),
            ("--snippet-lines", "1.5", "`1.5` is not a number of lines: invalid digit found in string"),
            ("--offset", "many", "invalid digit found in string"),
            ("--offset", "-1", "invalid digit found in string"),
            ("--offset", "1.5", "invalid digit found in string"),
        ] {
            let arg = format!("{flag}={value}");
            let (code, out, err) = run_args(&["search", "alpha", &arg]);
            assert_eq!(code, ExitCode::from(2), "{arg}");
            assert_eq!(out, "", "{arg}");
            assert!(err.contains(&format!("invalid value '{value}' for '{flag} <")), "{arg}: {err}");
            assert!(err.contains(reason), "{arg}: {err}");
        }
    }

    #[test]
    fn the_ends_of_the_accepted_ranges_are_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        for args in [
            ["--min-score=0", "--snippet-lines=0"],
            ["--min-score=1", "--snippet-lines=3"],
            ["--min-score=0.3", "--snippet-lines=1"],
        ] {
            let (code, _, err) = run_args(&["search", "zzzqqqxx", root, args[0], args[1]]);
            assert_eq!((code, err.as_str()), (ExitCode::SUCCESS, ""), "{args:?}");
        }
    }

    #[test]
    fn help_describes_the_relevance_cut_and_the_snippet_length_with_their_defaults() {
        let (_, out, _) = run_args(&["search", "--help"]);
        assert!(out.contains("--min-score <FRACTION>"), "got: {out}");
        assert!(out.contains("[default: 0.3]"), "got: {out}");
        assert!(out.contains("--snippet-lines <N>"), "got: {out}");
        assert!(out.contains("[default: 1]"), "got: {out}");
        assert!(out.contains("[default: 20]"), "got: {out}");
        assert!(out.contains("--offset <N>"), "got: {out}");
    }

    #[test]
    fn a_missing_directory_is_a_structured_error_on_stderr() {
        let (code, out, err) = run_args(&["search", "alpha", "/definitely/not/a/directory"]);
        assert_eq!(code, ExitCode::FAILURE);
        assert_eq!(out, "");
        assert!(err.starts_with("error: not_found"), "got: {err}");
    }
}
