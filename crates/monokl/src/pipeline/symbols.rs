//! The core of `monokl symbols`: files in, the blocks that declare a name out.

use std::cmp::Reverse;
use std::collections::BTreeSet;

use camino::{Utf8Path, Utf8PathBuf};
use rayon::prelude::*;

use super::{Source, analyze_reporting, canonicalize, lossy_diagnostic, read_source, read_under_cap, skipped};
use crate::analysis::registry::AnalyzerRegistry;
use crate::analysis::with_parse_threads;
use crate::error::Result;
use crate::text_search::MAX_FILE_BYTES;
use crate::types::{CodeBlock, Diagnostic, SymbolsResult};

/// Which files to list the symbols of.
#[derive(Clone, Copy, Debug)]
pub struct SymbolsRequest<'a> {
    /// The files, each canonicalized first. A file named twice, under any spelling, is listed once.
    pub files: &'a [Utf8PathBuf],
    /// Lists test code inside the files too: Rust items under `#[cfg(test)]` or `#[test]`. A test file named here is
    /// listed either way, because it was asked for.
    pub allow_tests: bool,
}

/// Lists the symbols of `request.files`: each block the file's analyzer finds that declares a name, in file path order
/// and then in the order they start. A block with no name, such as a re-export or an anonymous default export, is not a
/// symbol. The analyzers decide what is listed: `TsAnalyzer::every_declaration` and `RustAnalyzer::every_declaration`
/// list every named declaration, short and bodiless members included, and the analyzers `new` builds only the blocks
/// `search` returns.
///
/// A file no analyzer owns, a directory, a file over [`MAX_FILE_BYTES`] and a file that cannot be read each get a
/// `Skipped` diagnostic and are not read; a file with syntax errors is listed with what parsed and a `Degraded` one.
///
/// Bounds: each file is read once, whole, and only when at most [`MAX_FILE_BYTES`]; the analyses are held together, so
/// memory is at most the analyzers' output for every file named at once. Files are analyzed in parallel on at most
/// `min(CPUs, files)` parse threads and folded in path order, so the output does not depend on timing. There is no
/// deadline: the work is bounded by the files named.
///
/// # Errors
///
/// [`MonoklError::Io`](crate::error::MonoklError::Io) or [`MonoklError::NonUtf8Path`](crate::error::MonoklError::NonUtf8Path)
/// if a file cannot be canonicalized, as when it does not exist; no file is read first.
///
/// # Examples
///
/// ```
/// use camino::Utf8PathBuf;
/// use monokl::analysis::registry::AnalyzerRegistry;
/// use monokl::pipeline::{SymbolsRequest, symbols};
///
/// let dir = tempfile::tempdir()?;
/// let file = dir.path().join("a.ts");
/// std::fs::write(&file, "const alpha = 1;\n")?;
/// let files = [Utf8PathBuf::from_path_buf(file).map_err(|_| "temp dir is not UTF-8")?];
///
/// // With no analyzer registered, no file is owned, so each is skipped and none is read.
/// let result = symbols(&AnalyzerRegistry::new(Vec::new()), &SymbolsRequest { files: &files, allow_tests: false })?;
/// assert!(result.symbols.is_empty());
/// assert_eq!(result.diagnostics.len(), 1);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn symbols(registry: &AnalyzerRegistry, request: &SymbolsRequest<'_>) -> Result<SymbolsResult> {
    let files: BTreeSet<Utf8PathBuf> = request.files.iter().map(|file| canonicalize(file)).collect::<Result<_>>()?;
    let files: Vec<Utf8PathBuf> = files.into_iter().collect();
    // Only files an analyzer owns are parsed, so only they count toward the parse threads started.
    let owned = files.iter().filter(|file| registry.analyzer_for(file).is_some()).count();
    let per_file: Vec<(Vec<CodeBlock>, Vec<Diagnostic>)> = with_parse_threads(owned, || {
        files.par_iter().map(|file| file_symbols(registry, file, request.allow_tests, &read_source)).collect()
    });
    let mut result = SymbolsResult { symbols: Vec::new(), diagnostics: Vec::new() };
    for (blocks, diagnostics) in per_file {
        result.symbols.extend(blocks);
        result.diagnostics.extend(diagnostics);
    }
    Ok(result)
}

/// The named blocks of one file, with what went wrong reading or parsing it.
fn file_symbols(
    registry: &AnalyzerRegistry,
    path: &Utf8Path,
    allow_tests: bool,
    read: &dyn Fn(&Utf8Path) -> std::io::Result<Source>,
) -> (Vec<CodeBlock>, Vec<Diagnostic>) {
    let mut diagnostics = Vec::new();
    // A directory is named as one even when its name ends in a source extension.
    if path.is_dir() {
        return (Vec::new(), vec![skipped(Some(path), "is a directory; name the files in it")]);
    }
    let Some(analyzer) = registry.analyzer_for(path) else {
        return (Vec::new(), vec![skipped(Some(path), "no analyzer for this file")]);
    };
    let Some(Source { text, lossy }) = read_under_cap(path, MAX_FILE_BYTES, read, &mut diagnostics) else {
        return (Vec::new(), diagnostics);
    };
    if lossy {
        diagnostics.push(lossy_diagnostic(path));
    }
    let Some(analysis) = analyze_reporting(analyzer, path, text, &mut diagnostics) else {
        return (Vec::new(), diagnostics);
    };
    let tests = if allow_tests { analysis.test_blocks.as_slice() } else { &[] };
    let mut blocks: Vec<CodeBlock> =
        analysis.blocks.iter().chain(tests).filter(|block| block.name.is_some()).cloned().collect();
    // Test blocks follow the others in the analysis, so the two lists are merged by position; a holder starts where its
    // first member can, so the longer span comes first.
    blocks.sort_by_key(|block| (block.span.start, Reverse(block.span.end)));
    (blocks, diagnostics)
}

#[cfg(all(test, feature = "lang-ts", feature = "lang-rust"))]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::analysis::rust::RustAnalyzer;
    use crate::analysis::ts::TsAnalyzer;
    use crate::error::MonoklError;
    use crate::types::DiagnosticKind;

    fn registry() -> AnalyzerRegistry {
        AnalyzerRegistry::new(vec![
            Arc::new(TsAnalyzer::every_declaration()),
            Arc::new(RustAnalyzer::every_declaration()),
        ])
    }

    fn fixture(relative: &str) -> Utf8PathBuf {
        Utf8PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/small-ts/")).join(relative)
    }

    fn tree(files: &[(&str, &[u8])]) -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().unwrap()).unwrap();
        for (name, content) in files {
            std::fs::write(root.join(name), content).unwrap();
        }
        (dir, root)
    }

    /// `(file name, line, kind, parent, name)` of each symbol, so a test reads the whole listing at once.
    fn listing(result: &SymbolsResult) -> Vec<(String, usize, &'static str, Option<String>, String)> {
        result
            .symbols
            .iter()
            .map(|block| {
                (
                    block.file.file_name().unwrap().to_owned(),
                    block.line_start,
                    block.node_kind.as_str(),
                    block.parent.as_ref().map(|parent| format!("{} {}", parent.kind.as_str(), parent.name)),
                    block.name.clone().unwrap(),
                )
            })
            .collect()
    }

    fn diagnostics(result: &SymbolsResult) -> Vec<(DiagnosticKind, String, String)> {
        result
            .diagnostics
            .iter()
            .map(|d| (d.kind, d.path.as_ref().unwrap().file_name().unwrap().to_owned(), d.message.clone()))
            .collect()
    }

    fn run(files: &[Utf8PathBuf], allow_tests: bool) -> SymbolsResult {
        symbols(&registry(), &SymbolsRequest { files, allow_tests }).unwrap()
    }

    #[test]
    fn the_items_inside_macro_wrappers_are_listed_and_the_wrappers_are_not() {
        let file = [Utf8PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/symbols/macro_items.rs"))];
        let s = |text: &str| text.to_owned();
        let row =
            |line, kind, parent: Option<&str>, name: &str| (s("macro_items.rs"), line, kind, parent.map(s), s(name));
        assert_eq!(
            listing(&run(&file, false)),
            vec![
                row(2, "function", None, "spawn"),
                row(10, "struct", None, "Listener"),
                row(16, "impl", None, "Listener"),
                row(18, "method", Some("impl Listener"), "accept"),
                row(25, "struct", None, "Pinned"),
                row(37, "function", None, "calls"),
            ]
        );
    }

    #[test]
    fn the_named_blocks_of_each_file_are_listed_in_path_order_and_a_file_named_twice_once() {
        let files = [
            fixture("src/utils/validation.ts"),
            fixture("src/utils/format.ts"),
            fixture("src/utils/../utils/format.ts"),
            fixture("src/index.ts"),
        ];
        let result = run(&files, false);
        let s = |text: &str| text.to_owned();
        assert_eq!(
            listing(&result),
            vec![
                (s("format.ts"), 1, "function", None, s("formatCurrency")),
                (s("format.ts"), 5, "function", None, s("truncateString")),
                (s("validation.ts"), 3, "interface", None, s("ValidationResult")),
                (s("validation.ts"), 8, "function", None, s("validatePrice")),
                (s("validation.ts"), 14, "typeAlias", None, s("PriceValidator")),
            ]
        );
        assert_eq!(result.diagnostics.len(), 0);
    }

    const LEDGER: &[u8] =
        b"impl Ledger {\n    fn new() -> Self {\n        Self\n    }\n\n    #[test]\n    fn checks() {\n        \
        assert!(true);\n    }\n}\n";

    #[test]
    fn test_code_inside_a_file_is_listed_only_when_asked_for_and_in_the_order_it_starts() {
        let (_dir, root) = tree(&[("lib.rs", LEDGER)]);
        let files = [root.join("lib.rs")];
        let s = |text: &str| text.to_owned();
        let holder = Some(s("impl Ledger"));
        let without =
            vec![(s("lib.rs"), 1, "impl", None, s("Ledger")), (s("lib.rs"), 2, "method", holder.clone(), s("new"))];
        assert_eq!(listing(&run(&files, false)), without);
        let mut with = without;
        with.push((s("lib.rs"), 6, "method", holder, s("checks")));
        assert_eq!(listing(&run(&files, true)), with);
    }

    #[test]
    fn a_test_item_before_the_regular_items_is_listed_where_it_starts() {
        let (_dir, root) = tree(&[("lib.rs", b"#[test]\nfn early() {\n    assert!(true);\n}\n\nfn later() {}\n")]);
        let s = |text: &str| text.to_owned();
        assert_eq!(
            listing(&run(&[root.join("lib.rs")], true)),
            vec![(s("lib.rs"), 1, "function", None, s("early")), (s("lib.rs"), 6, "function", None, s("later"))]
        );
    }

    #[test]
    fn directories_unowned_files_and_broken_files_are_reported_and_the_rest_listed() {
        let (_dir, root) =
            tree(&[("notes.md", b"# notes\n"), ("a.ts", b"export const a = 1;\n"), ("b.ts", b"function b( {\n")]);
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::create_dir(root.join("dir.ts")).unwrap();
        let files = ["notes.md", "a.ts", "b.ts", "src", "dir.ts"].map(|name| root.join(name));
        let result = run(&files, false);
        assert_eq!(listing(&result), vec![("a.ts".to_owned(), 1, "variable", None, "a".to_owned())]);
        assert_eq!(
            diagnostics(&result),
            vec![
                (DiagnosticKind::Degraded, "b.ts".to_owned(), "parse errors; blocks may be incomplete".to_owned()),
                (DiagnosticKind::Skipped, "dir.ts".to_owned(), "is a directory; name the files in it".to_owned()),
                (DiagnosticKind::Skipped, "notes.md".to_owned(), "no analyzer for this file".to_owned()),
                (DiagnosticKind::Skipped, "src".to_owned(), "is a directory; name the files in it".to_owned()),
            ]
        );
    }

    #[test]
    fn a_file_that_is_not_utf8_is_listed_and_reported_as_read_lossily() {
        let (_dir, root) = tree(&[("a.ts", b"// \xff\nexport function a() {}\n")]);
        let result = run(&[root.join("a.ts")], false);
        assert_eq!(listing(&result), vec![("a.ts".to_owned(), 2, "function", None, "a".to_owned())]);
        assert_eq!(
            diagnostics(&result),
            vec![(DiagnosticKind::LossyRead, "a.ts".to_owned(), "invalid UTF-8 replaced with U+FFFD".to_owned())]
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_is_skipped_with_the_reason() {
        let (_dir, root) = tree(&[("a.ts", b"export const a = 1;\n")]);
        let fail = |_: &Utf8Path| Err(std::io::Error::other("disk on fire"));
        let (blocks, diagnostics) = file_symbols(&registry(), &root.join("a.ts"), false, &fail);
        assert_eq!(blocks.len(), 0);
        let reported: Vec<_> = diagnostics.iter().map(|d| (d.kind, d.message.as_str())).collect();
        assert_eq!(reported, vec![(DiagnosticKind::Skipped, "could not read source: disk on fire")]);
    }

    #[test]
    fn a_file_over_the_size_cap_is_skipped_without_being_read() {
        let (_dir, root) = tree(&[]);
        let path = root.join("big.ts");
        std::fs::File::create(&path).unwrap().set_len(MAX_FILE_BYTES + 1).unwrap();
        let never = |_: &Utf8Path| -> std::io::Result<Source> { panic!("an oversize file must not be read") };
        let (blocks, diagnostics) = file_symbols(&registry(), &path, false, &never);
        assert_eq!(blocks.len(), 0);
        let reported: Vec<_> = diagnostics.iter().map(|d| (d.kind, d.message.as_str())).collect();
        assert_eq!(reported, vec![(DiagnosticKind::Skipped, "over 4 MiB")]);
    }

    #[test]
    fn a_missing_file_fails_the_whole_request_with_a_not_found_error() {
        let (_dir, root) = tree(&[("a.ts", b"export const a = 1;\n")]);
        let files = [root.join("a.ts"), root.join("missing.ts")];
        let err = symbols(&registry(), &SymbolsRequest { files: &files, allow_tests: false }).unwrap_err();
        match err {
            MonoklError::Io(io) => assert_eq!(io.io_kind(), std::io::ErrorKind::NotFound),
            other => panic!("expected a not-found read error, got {other:?}"),
        }
    }
}
