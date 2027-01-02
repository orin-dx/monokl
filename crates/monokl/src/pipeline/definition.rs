//! The core of `monokl definition`: a name and some paths in, the blocks that declare the name out.

use std::cmp::Reverse;
use std::time::Duration;

use super::named::{NameRequest, analyze_mentions};
use crate::analysis::registry::AnalyzerRegistry;
use crate::error::Result;
use crate::types::{CodeBlock, DefinitionResult};

/// Finds the blocks that declare `request.name` in the files under `request.paths`: each block of a file's analysis
/// whose [`name`](CodeBlock::name) is the name exactly, test code included only with `allow_tests`. Which blocks a file
/// has is the analyzers' choice, as for [`symbols`](super::symbols); with `every_declaration` analyzers that is every
/// named declaration outside a function body, a Rust `impl` included, since its name is its type's. The blocks are in
/// file path order and then in the order they start.
///
/// The name is matched, not resolved: two unrelated declarations that share it are both returned, and an import or a
/// re-export declares nothing. No index is kept; see [`NameRequest`] for how the files are found and the bounds.
///
/// # Errors
///
/// Those of the file lookup: a name over [`MAX_QUERY_BYTES`](super::MAX_QUERY_BYTES), a path that cannot be
/// canonicalized, a directory that cannot be listed.
///
/// # Examples
///
/// ```
/// use camino::Utf8PathBuf;
/// use monokl::analysis::registry::AnalyzerRegistry;
/// use monokl::pipeline::{NameRequest, definition};
///
/// let dir = tempfile::tempdir()?;
/// std::fs::write(dir.path().join("a.ts"), "const alpha = 1;\n")?;
/// let paths = [Utf8PathBuf::from_path_buf(dir.path().to_owned()).map_err(|_| "temp dir is not UTF-8")?];
/// let request =
///     NameRequest { name: "alpha", paths: &paths, allow_tests: false, respect_ignore_files: true, language: None };
///
/// // With no analyzer registered, no file is owned, so none is read.
/// let result = definition(&AnalyzerRegistry::new(Vec::new()), &request, None)?;
/// assert!(result.definitions.is_empty());
/// assert_eq!(result.files_mentioning, 0);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn definition(
    registry: &AnalyzerRegistry,
    request: &NameRequest<'_>,
    timeout: Option<Duration>,
) -> Result<DefinitionResult> {
    let name = request.name;
    let allow_tests = request.allow_tests;
    let declared = |_: &camino::Utf8Path, _: &std::sync::Arc<str>, analysis: &crate::analysis::FileAnalysis| {
        let tests = if allow_tests { analysis.test_blocks.as_slice() } else { &[] };
        let mut blocks: Vec<CodeBlock> =
            analysis.blocks.iter().chain(tests).filter(|block| block.name.as_deref() == Some(name)).cloned().collect();
        // Test blocks follow the others in the analysis, so the two lists are merged by position, a holder first.
        blocks.sort_by_key(|block| (block.span.start, Reverse(block.span.end)));
        blocks
    };
    let found = analyze_mentions(registry, request, timeout, &declared)?;
    Ok(DefinitionResult {
        definitions: found.per_file.into_iter().flat_map(|(_, blocks)| blocks).collect(),
        files_mentioning: found.files,
        partial: found.partial,
        diagnostics: found.diagnostics,
    })
}

#[cfg(all(test, feature = "lang-ts", feature = "lang-rust"))]
mod tests {
    use std::sync::Arc;

    use camino::Utf8PathBuf;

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

    fn fixtures(relative: &str) -> Utf8PathBuf {
        Utf8PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/")).join(relative)
    }

    fn tree(files: &[(&str, &[u8])]) -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().unwrap()).unwrap();
        for (name, content) in files {
            if let Some(parent) = root.join(name).parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(root.join(name), content).unwrap();
        }
        (dir, root)
    }

    fn request<'a>(name: &'a str, paths: &'a [Utf8PathBuf], allow_tests: bool) -> NameRequest<'a> {
        NameRequest { name, paths, allow_tests, respect_ignore_files: true, language: None }
    }

    fn run(name: &str, paths: &[Utf8PathBuf], allow_tests: bool) -> DefinitionResult {
        definition(&registry(), &request(name, paths, allow_tests), None).unwrap()
    }

    /// `(file name, first line, last line, kind, parent)` of each definition.
    fn listing(result: &DefinitionResult) -> Vec<(String, usize, usize, &'static str, Option<String>)> {
        result
            .definitions
            .iter()
            .map(|block| {
                (
                    block.file.file_name().unwrap().to_owned(),
                    block.line_start,
                    block.line_end,
                    block.node_kind.as_str(),
                    block.parent.as_ref().map(|parent| format!("{} {}", parent.kind.as_str(), parent.name)),
                )
            })
            .collect()
    }

    fn diagnostics(result: &DefinitionResult) -> Vec<(DiagnosticKind, Option<String>, String)> {
        result
            .diagnostics
            .iter()
            .map(|d| (d.kind, d.path.as_ref().map(|path| path.file_name().unwrap().to_owned()), d.message.clone()))
            .collect()
    }

    #[test]
    fn a_name_declared_in_one_file_is_found_there_and_not_where_it_is_only_imported_or_called() {
        let result = run("validatePrice", &[fixtures("small-ts")], false);
        assert_eq!(listing(&result), vec![("validation.ts".to_owned(), 8, 12, "function", None)]);
        assert_eq!(
            result.definitions[0].symbol_signature.as_deref(),
            Some("function validatePrice(price: number): ValidationResult")
        );
        // index.ts re-exports it and Button.tsx and useCart.ts import and call it.
        assert_eq!(result.files_mentioning, 4);
        assert_eq!((result.partial, result.diagnostics.len()), (false, 0));
    }

    #[test]
    fn a_name_declared_in_two_files_returns_each_declaration_in_path_then_line_order() {
        let s = |text: &str| Some(text.to_owned());
        let result = run("has", &[fixtures("symbols")], false);
        assert_eq!(
            listing(&result),
            vec![
                ("members.rs".to_owned(), 22, 22, "method", s("interface Store")),
                ("members.ts".to_owned(), 7, 8, "method", s("class Cart")),
            ]
        );
        let result = run("Store", &[fixtures("symbols")], false);
        assert_eq!(
            listing(&result),
            vec![
                ("members.rs".to_owned(), 19, 23, "interface", None),
                ("members.ts".to_owned(), 40, 42, "variable", None)
            ]
        );
    }

    #[test]
    fn a_name_only_referenced_is_declared_nowhere_but_its_files_are_counted() {
        let result = run("useState", &[fixtures("small-ts")], false);
        assert_eq!(listing(&result), vec![]);
        assert_eq!((result.files_mentioning, result.partial), (1, false));
    }

    #[test]
    fn a_missing_name_is_in_no_file() {
        let result = run("formatMoney", &[fixtures("small-ts")], false);
        assert_eq!((result.definitions.len(), result.files_mentioning), (0, 0));
    }

    #[test]
    fn the_name_is_case_sensitive_and_a_longer_identifier_holding_it_is_not_it() {
        let (_dir, root) = tree(&[("a.ts", b"export function Price() {}\nexport function prices() {}\n")]);
        let result = run("price", &[root], false);
        assert_eq!((result.definitions.len(), result.files_mentioning), (0, 0));
    }

    #[test]
    fn a_struct_and_its_impl_both_declare_its_name() {
        let s = |text: &str| text.to_owned();
        assert_eq!(
            listing(&run("Ledger", &[fixtures("symbols/members.rs")], false)),
            vec![(s("members.rs"), 1, 3, "struct", None), (s("members.rs"), 5, 17, "impl", None)]
        );
    }

    #[test]
    fn a_name_declared_inside_a_macro_wrapper_is_found_with_its_exact_lines() {
        let s = |text: &str| text.to_owned();
        let file = [fixtures("symbols/macro_items.rs")];
        assert_eq!(listing(&run("spawn", &file, false)), vec![(s("macro_items.rs"), 2, 5, "function", None)]);
        assert_eq!(
            listing(&run("accept", &file, false)),
            vec![(s("macro_items.rs"), 18, 20, "method", Some(s("impl Listener")))]
        );
        assert_eq!(
            listing(&run("Listener", &file, false)),
            vec![(s("macro_items.rs"), 10, 12, "struct", None), (s("macro_items.rs"), 16, 22, "impl", None)]
        );
        assert_eq!(listing(&run("NOT_ITEMS", &file, false)), vec![]);
    }

    #[test]
    fn test_code_declares_a_name_only_when_asked_for() {
        let (_dir, root) =
            tree(&[("lib.rs", b"impl Ledger {\n    #[test]\n    fn checks() {}\n}\n\nfn checks() {}\n")]);
        let s = |text: &str| text.to_owned();
        let plain = (s("lib.rs"), 6, 6, "function", None);
        assert_eq!(listing(&run("checks", std::slice::from_ref(&root), false)), vec![plain.clone()]);
        let test = (s("lib.rs"), 2, 3, "method", Some(s("impl Ledger")));
        assert_eq!(listing(&run("checks", &[root], true)), vec![test, plain]);
    }

    #[test]
    fn paths_may_be_files_and_directories_and_a_file_reached_twice_is_read_once() {
        let paths = [fixtures("small-ts/src/utils"), fixtures("small-ts/src/utils/format.ts"), fixtures("small-ts")];
        let result = run("formatCurrency", &paths, false);
        assert_eq!(listing(&result), vec![("format.ts".to_owned(), 1, 3, "function", None)]);
        assert_eq!(result.files_mentioning, 3);
    }

    #[test]
    fn test_files_are_searched_only_when_asked_for_unless_named() {
        let (_dir, root) =
            tree(&[("src/a.ts", b"export const a = 1;\n"), ("src/a.test.ts", b"export function a() {}\n")]);
        assert_eq!(
            listing(&run("a", std::slice::from_ref(&root), false)),
            vec![("a.ts".to_owned(), 1, 1, "variable", None)]
        );
        let both = vec![("a.test.ts".to_owned(), 1, 1, "function", None), ("a.ts".to_owned(), 1, 1, "variable", None)];
        assert_eq!(listing(&run("a", std::slice::from_ref(&root), true)), both);
        assert_eq!(
            listing(&run("a", &[root.join("src/a.test.ts")], false)),
            vec![("a.test.ts".to_owned(), 1, 1, "function", None)]
        );
    }

    #[test]
    fn a_named_file_without_the_name_or_an_analyzer_is_not_analyzed_and_an_unowned_one_is_reported() {
        let (_dir, root) = tree(&[("a.ts", b"export const b = 1;\n"), ("notes.md", b"a\n")]);
        let result = run("a", &[root.join("a.ts"), root.join("notes.md")], false);
        assert_eq!((result.definitions.len(), result.files_mentioning), (0, 0));
        assert_eq!(
            diagnostics(&result),
            vec![(DiagnosticKind::Skipped, Some("notes.md".to_owned()), "no analyzer for this file".to_owned())]
        );
    }

    #[test]
    fn a_broken_file_is_searched_with_what_parsed_and_reported() {
        let (_dir, root) = tree(&[("a.rs", b"fn a() {}\nfn b( {\n")]);
        let result = run("a", &[root], false);
        assert_eq!(listing(&result), vec![("a.rs".to_owned(), 1, 1, "function", None)]);
        assert_eq!(
            diagnostics(&result),
            vec![(
                DiagnosticKind::Degraded,
                Some("a.rs".to_owned()),
                "parse errors; blocks may be incomplete".to_owned()
            )]
        );
    }

    #[test]
    fn an_empty_name_finds_nothing_and_says_why_and_a_long_one_is_refused() {
        let result = run("  ", &[fixtures("small-ts")], false);
        assert_eq!(result.definitions.len(), 0);
        assert_eq!(
            diagnostics(&result),
            vec![(DiagnosticKind::Skipped, None, "the name is empty; give the identifier to look for".to_owned())]
        );
        let long = "a".repeat(crate::pipeline::MAX_QUERY_BYTES + 1);
        let err = definition(&registry(), &request(&long, &[fixtures("small-ts")], false), None).unwrap_err();
        assert!(matches!(err, MonoklError::QueryTooLong { bytes: 4097, limit: 4096 }), "{err:?}");
    }

    #[test]
    fn a_missing_path_fails_the_whole_request_with_a_not_found_error() {
        let paths = [fixtures("small-ts"), fixtures("missing")];
        match definition(&registry(), &request("a", &paths, false), None).unwrap_err() {
            MonoklError::Io(io) => assert_eq!(io.io_kind(), std::io::ErrorKind::NotFound),
            other => panic!("expected a not-found read error, got {other:?}"),
        }
    }

    #[test]
    fn a_zero_timeout_still_analyzes_the_first_batch() {
        let result =
            definition(&registry(), &request("validatePrice", &[fixtures("small-ts")], false), Some(Duration::ZERO))
                .unwrap();
        assert_eq!(listing(&result), vec![("validation.ts".to_owned(), 8, 12, "function", None)]);
    }
}
