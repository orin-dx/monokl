//! The core of `monokl extract`: a file and a block name or line in, the whole source of the blocks they name out.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;

use camino::{Utf8Path, Utf8PathBuf};

use super::{Source, analyze_reporting, canonicalize, lossy_diagnostic, read_source, read_under_cap, skipped};
use crate::analysis::FileAnalysis;
use crate::analysis::registry::AnalyzerRegistry;
use crate::error::{MonoklError, Result};
use crate::text_search::MAX_FILE_BYTES;
use crate::types::{BlockTarget, CodeBlock, Diagnostic, ExtractResult};

/// One block, or the few that share a name or a line, of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractTarget {
    /// The file, as the caller spelled it. It is canonicalized first, so two spellings of one file are read once.
    pub file: Utf8PathBuf,
    /// Which of its blocks.
    pub block: BlockTarget,
}

/// Extracts the blocks `targets` name: for each, the blocks of its file's analysis, test code included, that declare its
/// name or are the innermost to hold its line. Each block is returned whole, with `code` the exact text of its span,
/// once however many targets name it, in file path order and then in the order the blocks start.
///
/// A name several blocks declare, such as a Rust struct and its `impl` or `new` in two impls, returns each of them.
/// A line inside a method returns the method and not its class; a line two one-line declarations share returns both.
///
/// A file no analyzer owns, a directory, a file over [`MAX_FILE_BYTES`] and a file that cannot be read each get a
/// `Skipped` diagnostic, and their targets return nothing. A file with syntax errors is searched with what parsed and
/// gets a `Degraded` diagnostic, and a target that names nothing in it returns nothing, since the parse may have lost
/// the block.
///
/// Bounds: each file is read once, whole, and only when at most [`MAX_FILE_BYTES`], and one file's analysis is held at
/// a time, so memory is one analysis plus the blocks returned. The work is bounded by the files named.
///
/// # Errors
///
/// [`MonoklError::Io`] or [`MonoklError::NonUtf8Path`] if a file cannot be canonicalized, as when it does not exist; no
/// file is read first. [`MonoklError::BlockNotFound`] for the first target, in file path order, that names no block of
/// a file that was read and parsed cleanly; nothing is returned then.
///
/// # Examples
///
/// ```
/// use camino::Utf8PathBuf;
/// use monokl::analysis::registry::AnalyzerRegistry;
/// use monokl::pipeline::{ExtractTarget, extract};
/// use monokl::types::BlockTarget;
///
/// let dir = tempfile::tempdir()?;
/// let file = dir.path().join("a.ts");
/// std::fs::write(&file, "const alpha = 1;\n")?;
/// let file = Utf8PathBuf::from_path_buf(file).map_err(|_| "temp dir is not UTF-8")?;
/// let targets = [ExtractTarget { file, block: BlockTarget::Name("alpha".to_owned()) }];
///
/// // With no analyzer registered, no file is owned, so each is skipped and none is read.
/// let result = extract(&AnalyzerRegistry::new(Vec::new()), &targets)?;
/// assert!(result.blocks.is_empty());
/// assert_eq!(result.diagnostics.len(), 1);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn extract(registry: &AnalyzerRegistry, targets: &[ExtractTarget]) -> Result<ExtractResult> {
    extract_reading(registry, targets, &read_source)
}

fn extract_reading(
    registry: &AnalyzerRegistry,
    targets: &[ExtractTarget],
    read: &dyn Fn(&Utf8Path) -> io::Result<Source>,
) -> Result<ExtractResult> {
    let mut by_file: BTreeMap<Utf8PathBuf, Vec<&ExtractTarget>> = BTreeMap::new();
    for target in targets {
        by_file.entry(canonicalize(&target.file)?).or_default().push(target);
    }
    let mut result = ExtractResult { blocks: Vec::new(), diagnostics: Vec::new() };
    for (path, targets) in &by_file {
        let Some(analysis) = analyze_file(registry, path, read, &mut result.diagnostics) else { continue };
        let blocks: Vec<&CodeBlock> = analysis.blocks.iter().chain(&analysis.test_blocks).collect();
        let mut chosen = BTreeSet::new();
        for target in targets {
            let found = select(&blocks, &target.block);
            // A file that did not parse cleanly may have lost the block; its `Degraded` diagnostic says so instead.
            if found.is_empty() && !analysis.had_parse_errors {
                return Err(MonoklError::BlockNotFound { path: target.file.clone(), target: target.block.clone() });
            }
            chosen.extend(found);
        }
        let mut picked: Vec<CodeBlock> =
            chosen.into_iter().filter_map(|index| blocks.get(index)).map(|block| (*block).clone()).collect();
        // Test blocks follow the others in the analysis, so the two lists are merged by position, a holder first.
        picked.sort_by_key(|block| (block.span.start, Reverse(block.span.end)));
        result.blocks.extend(picked);
    }
    Ok(result)
}

/// The analysis of one file, or `None` with the diagnostic that says why the file was not read or analyzed.
fn analyze_file(
    registry: &AnalyzerRegistry,
    path: &Utf8Path,
    read: &dyn Fn(&Utf8Path) -> io::Result<Source>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<Arc<FileAnalysis>> {
    // A directory is named as one even when its name ends in a source extension.
    if path.is_dir() {
        diagnostics.push(skipped(Some(path), "is a directory; name the files in it"));
        return None;
    }
    let Some(analyzer) = registry.analyzer_for(path) else {
        diagnostics.push(skipped(Some(path), "no analyzer for this file"));
        return None;
    };
    let Source { text, lossy } = read_under_cap(path, MAX_FILE_BYTES, read, diagnostics)?;
    if lossy {
        diagnostics.push(lossy_diagnostic(path));
    }
    analyze_reporting(analyzer, path, text, diagnostics)
}

/// The positions in `blocks` of the blocks `target` names.
fn select(blocks: &[&CodeBlock], target: &BlockTarget) -> Vec<usize> {
    match target {
        BlockTarget::Name(name) => {
            blocks.iter().enumerate().filter(|(_, block)| block.name.as_ref() == Some(name)).map(|(i, _)| i).collect()
        }
        BlockTarget::Line(line) => {
            let line = line.get();
            let holders: Vec<usize> = blocks
                .iter()
                .enumerate()
                .filter(|(_, block)| block.line_start <= line && line <= block.line_end)
                .map(|(i, _)| i)
                .collect();
            let strictly_inside = |inner: &CodeBlock, outer: &CodeBlock| {
                outer.span.start <= inner.span.start && inner.span.end <= outer.span.end && inner.span != outer.span
            };
            holders
                .iter()
                .copied()
                .filter(|&outer| {
                    !holders.iter().any(|&inner| {
                        blocks.get(inner).zip(blocks.get(outer)).is_some_and(|(i, o)| strictly_inside(i, o))
                    })
                })
                .collect()
        }
    }
}

#[cfg(all(test, feature = "lang-ts", feature = "lang-rust"))]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Arc;

    use super::*;
    use crate::analysis::rust::RustAnalyzer;
    use crate::analysis::ts::TsAnalyzer;
    use crate::types::DiagnosticKind;

    fn registry() -> AnalyzerRegistry {
        AnalyzerRegistry::new(vec![Arc::new(TsAnalyzer::new()), Arc::new(RustAnalyzer::new())])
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

    fn named(file: &Utf8Path, name: &str) -> ExtractTarget {
        ExtractTarget { file: file.to_owned(), block: BlockTarget::Name(name.to_owned()) }
    }

    fn at(file: &Utf8Path, line: usize) -> ExtractTarget {
        ExtractTarget { file: file.to_owned(), block: BlockTarget::Line(NonZeroUsize::new(line).unwrap()) }
    }

    fn run(targets: &[ExtractTarget]) -> ExtractResult {
        extract(&registry(), targets).unwrap()
    }

    /// `(file name, first line, last line, code)` of each block.
    fn listing(result: &ExtractResult) -> Vec<(String, usize, usize, String)> {
        result
            .blocks
            .iter()
            .map(|b| (b.file.file_name().unwrap().to_owned(), b.line_start, b.line_end, b.code.to_string()))
            .collect()
    }

    fn diagnostics(result: &ExtractResult) -> Vec<(DiagnosticKind, String, String)> {
        result
            .diagnostics
            .iter()
            .map(|d| (d.kind, d.path.as_ref().unwrap().file_name().unwrap().to_owned(), d.message.clone()))
            .collect()
    }

    const TRUNCATE: &str = "export function truncateString(str: string, maxLength: number): string {\n  \
        if (str.length <= maxLength) return str;\n  return str.slice(0, maxLength - 3) + '...';\n}";

    #[test]
    fn a_name_returns_the_whole_text_of_the_block_that_declares_it() {
        let format = fixture("src/utils/format.ts");
        assert_eq!(
            listing(&run(&[named(&format, "truncateString")])),
            vec![("format.ts".into(), 5, 8, TRUNCATE.into())]
        );
    }

    #[test]
    fn a_line_returns_the_block_holding_it_and_a_block_named_twice_is_returned_once_in_path_then_start_order() {
        let format = fixture("src/utils/format.ts");
        let validation = fixture("src/utils/validation.ts");
        let result = run(&[
            named(&validation, "PriceValidator"),
            at(&format, 7),
            named(&fixture("src/utils/../utils/format.ts"), "truncateString"),
            at(&format, 1),
        ]);
        let heads: Vec<(String, usize, usize)> =
            listing(&result).into_iter().map(|(file, start, end, _)| (file, start, end)).collect();
        let s = |text: &str| text.to_owned();
        assert_eq!(heads, vec![(s("format.ts"), 1, 3), (s("format.ts"), 5, 8), (s("validation.ts"), 14, 14)]);
        assert_eq!(result.diagnostics.len(), 0);
    }

    const CART: &[u8] = b"pub struct Cart;\n\nimpl Cart {\n    pub fn new() -> Self {\n        Cart\n    }\n}\n\n\
        impl Default for Cart {\n    fn default() -> Self {\n        Self::new()\n    }\n}\n\n#[cfg(test)]\nmod tests {\n    \
        #[test]\n    fn new() {}\n}\n";

    #[test]
    fn a_name_several_blocks_declare_returns_each_test_code_included() {
        let (_dir, root) = tree(&[("cart.rs", CART)]);
        let file = root.join("cart.rs");
        let lines = |result: &ExtractResult| -> Vec<(usize, usize)> {
            result.blocks.iter().map(|b| (b.line_start, b.line_end)).collect()
        };
        assert_eq!(lines(&run(&[named(&file, "Cart")])), vec![(1, 1), (3, 7)]);
        assert_eq!(lines(&run(&[named(&file, "new")])), vec![(4, 6), (17, 18)]);
    }

    #[test]
    fn a_name_or_line_inside_a_macro_wrapper_returns_the_item_it_wraps() {
        let file = Utf8PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/symbols/macro_items.rs"));
        let spawn = (
            "macro_items.rs".to_owned(),
            2,
            5,
            "/// Spawns a task.\n    pub fn spawn() -> u32 {\n        1\n    }".to_owned(),
        );
        assert_eq!(listing(&run(&[named(&file, "spawn")])), vec![spawn.clone()]);
        assert_eq!(listing(&run(&[at(&file, 4)])), vec![spawn]);
        let lines: Vec<(usize, usize)> =
            run(&[at(&file, 19)]).blocks.iter().map(|b| (b.line_start, b.line_end)).collect();
        assert_eq!(lines, vec![(18, 20)]);
    }

    #[test]
    fn a_line_inside_a_member_returns_the_member_and_not_its_holder() {
        let (_dir, root) = tree(&[("cart.rs", CART)]);
        let file = root.join("cart.rs");
        let result = run(&[at(&file, 11)]);
        assert_eq!(
            listing(&result),
            vec![("cart.rs".into(), 10, 12, "fn default() -> Self {\n        Self::new()\n    }".into())]
        );
        assert_eq!(result.blocks[0].parent.as_ref().map(|p| p.name.as_str()), Some("Default for Cart"));
        // The `impl` line itself belongs to no member, so the holder is the innermost.
        let holder: Vec<(usize, usize)> =
            run(&[at(&file, 9)]).blocks.iter().map(|b| (b.line_start, b.line_end)).collect();
        assert_eq!(holder, vec![(9, 13)]);
    }

    #[test]
    fn two_declarations_on_one_line_are_both_returned_for_that_line() {
        let (_dir, root) = tree(&[("a.ts", b"export const a = 1; export const b = 2;\n")]);
        let codes: Vec<String> =
            run(&[at(&root.join("a.ts"), 1)]).blocks.into_iter().map(|b| b.code.to_string()).collect();
        assert_eq!(codes, vec!["export const a = 1;", "export const b = 2;"]);
    }

    #[test]
    fn a_name_or_line_that_names_no_block_fails_with_the_target_as_spelled() {
        let format = fixture("src/utils/../utils/format.ts");
        for (target, message) in [
            (named(&format, "formatMoney"), "no block named `formatMoney` in"),
            (at(&format, 4), "no block at line 4 in"),
            (at(&format, 99), "no block at line 99 in"),
        ] {
            let err = extract(&registry(), &[named(&format, "formatCurrency"), target.clone()]).unwrap_err();
            match &err {
                MonoklError::BlockNotFound { path, target: found } => {
                    assert_eq!((path, found), (&format, &target.block));
                }
                other => panic!("expected a block-not-found error, got {other:?}"),
            }
            assert_eq!(err.to_string(), format!("{message} {format}"));
        }
    }

    #[test]
    fn skipped_and_degraded_files_are_reported_and_a_target_they_lost_returns_nothing() {
        let (_dir, root) =
            tree(&[("notes.md", b"# notes\n"), ("a.ts", b"export const a = 1;\n"), ("b.ts", b"function b( {\n")]);
        std::fs::create_dir(root.join("src")).unwrap();
        let result = run(&[
            named(&root.join("notes.md"), "notes"),
            named(&root.join("src"), "x"),
            named(&root.join("a.ts"), "a"),
            at(&root.join("b.ts"), 1),
        ]);
        assert_eq!(listing(&result).into_iter().map(|row| row.0).collect::<Vec<_>>(), vec!["a.ts"]);
        assert_eq!(
            diagnostics(&result),
            vec![
                (DiagnosticKind::Degraded, "b.ts".to_owned(), "parse errors; blocks may be incomplete".to_owned()),
                (DiagnosticKind::Skipped, "notes.md".to_owned(), "no analyzer for this file".to_owned()),
                (DiagnosticKind::Skipped, "src".to_owned(), "is a directory; name the files in it".to_owned()),
            ]
        );
    }

    #[test]
    fn a_file_that_is_not_utf8_is_extracted_and_reported_as_read_lossily() {
        let (_dir, root) = tree(&[("a.ts", b"// \xff\nexport function a() {}\n")]);
        let result = run(&[named(&root.join("a.ts"), "a")]);
        assert_eq!(listing(&result), vec![("a.ts".into(), 2, 2, "export function a() {}".into())]);
        assert_eq!(
            diagnostics(&result),
            vec![(DiagnosticKind::LossyRead, "a.ts".to_owned(), "invalid UTF-8 replaced with U+FFFD".to_owned())]
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_or_is_over_the_cap_is_skipped_without_a_not_found_error() {
        let (_dir, root) = tree(&[("a.ts", b"export const a = 1;\n")]);
        let fail = |_: &Utf8Path| Err(io::Error::other("disk on fire"));
        let result = extract_reading(&registry(), &[named(&root.join("a.ts"), "a")], &fail).unwrap();
        assert_eq!(result.blocks.len(), 0);
        let reported: Vec<_> = result.diagnostics.iter().map(|d| (d.kind, d.message.as_str())).collect();
        assert_eq!(reported, vec![(DiagnosticKind::Skipped, "could not read source: disk on fire")]);

        let big = root.join("big.ts");
        std::fs::File::create(&big).unwrap().set_len(MAX_FILE_BYTES + 1).unwrap();
        let never = |_: &Utf8Path| -> io::Result<Source> { panic!("an oversize file must not be read") };
        let result = extract_reading(&registry(), &[named(&big, "a")], &never).unwrap();
        let reported: Vec<_> = result.diagnostics.iter().map(|d| (d.kind, d.message.as_str())).collect();
        assert_eq!(reported, vec![(DiagnosticKind::Skipped, "over 4 MiB")]);
    }

    #[test]
    fn a_missing_file_fails_the_whole_request_with_a_not_found_error_before_any_file_is_read() {
        let (_dir, root) = tree(&[("a.ts", b"export const a = 1;\n")]);
        let never = |_: &Utf8Path| -> io::Result<Source> { panic!("no file may be read before every path resolves") };
        let targets = [named(&root.join("a.ts"), "a"), named(&root.join("missing.ts"), "a")];
        match extract_reading(&registry(), &targets, &never).unwrap_err() {
            MonoklError::Io(io) => assert_eq!(io.io_kind(), io::ErrorKind::NotFound),
            other => panic!("expected a not-found read error, got {other:?}"),
        }
    }
}
