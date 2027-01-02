//! The core of `monokl refs`: a name and some paths in, the lines that use it as an identifier out, grouped by the
//! block they are in.

use std::cmp::Reverse;
use std::sync::Arc;
use std::time::Duration;

use camino::Utf8Path;

use super::innermost_holders;
use super::named::{NameRequest, analyze_mentions};
use crate::analysis::FileAnalysis;
use crate::analysis::registry::AnalyzerRegistry;
use crate::error::Result;
use crate::types::{BlockCode, CodeBlock, ParentContext, RefPlace, Reference, RefsResult};

/// A reference with the start and end of the named block it is in, which keeps the lines of one block together.
type Keyed = (Reference, (usize, Reverse<usize>));

/// Finds the lines under `request.paths` that use `request.name` as an identifier, as the analyzers in `registry`
/// record them in [`FileAnalysis::occurrences`]: they must be built `with_occurrences_of` the same name, and a file
/// analyzed without it has none. A line that uses the name twice is one reference, with both counted.
///
/// Each reference names the innermost named block holding it, and its [`RefPlace`]: inside a declaration of the name,
/// in some other named block, or outside every one. They are ordered by place, uses in other blocks first, then by file
/// path, block and line. A reference in test code is left out and counted unless `allow_tests` is set.
///
/// The name is matched by spelling, not resolved: a local variable, a parameter, a property or an unrelated declaration
/// with the same name is a reference too, and a use through an alias or a re-export under another name is not. No
/// index is kept; see [`NameRequest`] for how the files are found and the bounds. Memory is also the text of every file
/// with a reference, which the references' line texts share.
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
/// use monokl::pipeline::{NameRequest, refs};
///
/// let dir = tempfile::tempdir()?;
/// std::fs::write(dir.path().join("a.ts"), "const alpha = 1;\n")?;
/// let paths = [Utf8PathBuf::from_path_buf(dir.path().to_owned()).map_err(|_| "temp dir is not UTF-8")?];
/// let request =
///     NameRequest { name: "alpha", paths: &paths, allow_tests: false, respect_ignore_files: true, language: None };
///
/// // With no analyzer registered, no file is owned, so none is read.
/// let result = refs(&AnalyzerRegistry::new(Vec::new()), &request, None)?;
/// assert!(result.refs.is_empty());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn refs(registry: &AnalyzerRegistry, request: &NameRequest<'_>, timeout: Option<Duration>) -> Result<RefsResult> {
    let (name, allow_tests) = (request.name, request.allow_tests);
    let per_file = |path: &Utf8Path, source: &Arc<str>, analysis: &FileAnalysis| {
        file_refs(path, source, analysis, name, allow_tests)
    };
    let found = analyze_mentions(registry, request, timeout, &per_file)?;
    let mut test_refs_left_out = 0;
    let mut keyed: Vec<Keyed> = Vec::new();
    for (_, (refs, left_out)) in found.per_file {
        keyed.extend(refs);
        test_refs_left_out += left_out;
    }
    keyed.sort_by(|(a, a_block), (b, b_block)| {
        (a.place, &a.file, a_block, a.line).cmp(&(b.place, &b.file, b_block, b.line))
    });
    Ok(RefsResult {
        refs: keyed.into_iter().map(|(reference, _)| reference).collect(),
        files_mentioning: found.files,
        test_refs_left_out,
        partial: found.partial,
        diagnostics: found.diagnostics,
    })
}

/// The references of one file, each with the span of its named block, and how many lines in test code were left out.
///
/// Bounds: one sweep over the blocks and the occurrences, and each line holding one is scanned once for its ends, so
/// the work is linear in the file after the blocks are sorted; a long line with many occurrences is one reference.
fn file_refs(
    path: &Utf8Path,
    source: &Arc<str>,
    analysis: &FileAnalysis,
    name: &str,
    allow_tests: bool,
) -> (Vec<Keyed>, usize) {
    let blocks: Vec<&CodeBlock> = analysis.blocks.iter().chain(&analysis.test_blocks).collect();
    let starts: Vec<usize> = analysis.occurrences.iter().map(|span| span.start).collect();
    let holders = innermost_holders(&blocks, &starts);
    let (mut out, mut left_out): (Vec<Keyed>, usize) = (Vec::new(), 0);
    let (mut line, mut counted_to, mut last_line) = (1, 0, None);
    for (&start, holder) in starts.iter().zip(holders) {
        line += source.get(counted_to..start).map_or(0, |text| text.bytes().filter(|&byte| byte == b'\n').count());
        counted_to = start.max(counted_to);
        if last_line == Some(line) {
            // A later occurrence on a line already listed, or already left out.
            if let Some((reference, _)) = out.last_mut().filter(|(reference, _)| reference.line == line) {
                reference.occurrences += 1;
            }
            continue;
        }
        last_line = Some(line);
        // Test blocks follow the regular ones, so a position past them is test code.
        if !allow_tests && holder.is_some_and(|holder| holder >= analysis.blocks.len()) {
            left_out += 1;
            continue;
        }
        let Some(head) = source.get(..start) else { continue };
        let line_start = head.rfind('\n').map_or(0, |newline| newline + 1);
        let rest = source.get(start..).unwrap_or_default();
        let mut line_end = rest.find('\n').map_or(source.len(), |newline| start + newline);
        if source.get(..line_end).is_some_and(|text| text.ends_with('\r')) {
            line_end -= 1;
        }
        let Some(text) = BlockCode::new(Arc::clone(source), line_start..line_end) else { continue };
        let ancestors = std::iter::successors(holder, |&index| blocks.get(index).and_then(|block| block.parent_index));
        let named: Vec<&CodeBlock> =
            ancestors.filter_map(|index| blocks.get(index).copied()).filter(|block| block.name.is_some()).collect();
        let innermost = named.first();
        let place = if named.iter().any(|block| block.name.as_deref() == Some(name)) {
            RefPlace::InDeclaration
        } else if innermost.is_some() {
            RefPlace::InBlock
        } else {
            RefPlace::TopLevel
        };
        let block = innermost.and_then(|block| {
            block.name.as_ref().map(|name| ParentContext { kind: block.node_kind, name: name.clone() })
        });
        let group = innermost.map_or((0, Reverse(0)), |block| (block.span.start, Reverse(block.span.end)));
        let reference =
            Reference { file: path.to_owned(), line, text, column: start - line_start, occurrences: 1, block, place };
        out.push((reference, group));
    }
    (out, left_out)
}

#[cfg(all(test, feature = "lang-ts", feature = "lang-rust"))]
mod tests {
    use camino::Utf8PathBuf;

    use super::*;
    use crate::analysis::rust::RustAnalyzer;
    use crate::analysis::ts::TsAnalyzer;

    fn registry(name: &str) -> AnalyzerRegistry {
        AnalyzerRegistry::new(vec![
            Arc::new(TsAnalyzer::every_declaration().with_occurrences_of(name)),
            Arc::new(RustAnalyzer::every_declaration().with_occurrences_of(name)),
        ])
    }

    fn fixtures(relative: &str) -> Utf8PathBuf {
        Utf8PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/")).join(relative)
    }

    fn tree(files: &[(&str, &str)]) -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().unwrap()).unwrap();
        for (name, content) in files {
            std::fs::write(root.join(name), content).unwrap();
        }
        (dir, root)
    }

    fn run(name: &str, paths: &[Utf8PathBuf], allow_tests: bool) -> RefsResult {
        let request = NameRequest { name, paths, allow_tests, respect_ignore_files: true, language: None };
        refs(&registry(name), &request, None).unwrap()
    }

    /// `(file name, line, block, place, occurrences, text)` of each reference.
    fn listing(result: &RefsResult) -> Vec<(String, usize, Option<String>, RefPlace, usize, String)> {
        result
            .refs
            .iter()
            .map(|r| {
                (
                    r.file.file_name().unwrap().to_owned(),
                    r.line,
                    r.block.as_ref().map(|block| format!("{} {}", block.kind.as_str(), block.name)),
                    r.place,
                    r.occurrences,
                    r.text.to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn uses_in_other_blocks_come_first_then_top_level_lines_then_the_declaration() {
        let s = |text: &str| text.to_owned();
        let result = run("validatePrice", &[fixtures("small-ts")], false);
        assert_eq!(
            listing(&result),
            vec![
                (
                    s("Button.tsx"),
                    12,
                    Some(s("function Button")),
                    RefPlace::InBlock,
                    1,
                    s("  const priceValid = price === undefined || validatePrice(price).valid;")
                ),
                (
                    s("useCart.ts"),
                    15,
                    Some(s("function useCart")),
                    RefPlace::InBlock,
                    1,
                    s("    const result = validatePrice(item.price);")
                ),
                (
                    s("Button.tsx"),
                    2,
                    None,
                    RefPlace::TopLevel,
                    1,
                    s("import { validatePrice } from '../utils/validation';")
                ),
                (
                    s("useCart.ts"),
                    2,
                    None,
                    RefPlace::TopLevel,
                    1,
                    s("import { validatePrice } from '../utils/validation';")
                ),
                (
                    s("index.ts"),
                    4,
                    None,
                    RefPlace::TopLevel,
                    1,
                    s("export { validatePrice } from './utils/validation';")
                ),
                (
                    s("validation.ts"),
                    8,
                    Some(s("function validatePrice")),
                    RefPlace::InDeclaration,
                    1,
                    s("export function validatePrice(price: number): ValidationResult {")
                ),
            ]
        );
        assert_eq!((result.files_mentioning, result.test_refs_left_out, result.partial), (4, 0, false));
        assert_eq!(result.refs[0].column, 44);
    }

    #[test]
    fn a_use_inside_a_macro_wrapper_belongs_to_the_item_the_wrapper_holds() {
        let s = |text: &str| text.to_owned();
        let result = run("spawn", &[fixtures("symbols/macro_items.rs")], false);
        assert_eq!(
            listing(&result),
            vec![
                (
                    s("macro_items.rs"),
                    38,
                    Some(s("function calls")),
                    RefPlace::InBlock,
                    1,
                    s("    println!(\"{}\", spawn());")
                ),
                (
                    s("macro_items.rs"),
                    3,
                    Some(s("function spawn")),
                    RefPlace::InDeclaration,
                    1,
                    s("    pub fn spawn() -> u32 {")
                ),
            ]
        );
    }

    #[test]
    fn a_name_in_comments_and_strings_only_is_no_reference_but_its_file_is_counted() {
        let (_dir, root) = tree(&[("a.ts", "// price\nconst label = 'price';\nconst t = `price ${label}`;\n")]);
        let result = run("price", &[root], false);
        assert_eq!(listing(&result), vec![]);
        assert_eq!(result.files_mentioning, 1);
    }

    #[test]
    fn a_line_that_uses_the_name_twice_is_one_reference_and_a_template_expression_counts() {
        let (_dir, root) = tree(&[("a.ts", "function f(price: number) {\n  return `${price}` + price;\n}\n")]);
        let s = |text: &str| text.to_owned();
        assert_eq!(
            listing(&run("price", &[root], false)),
            vec![
                (s("a.ts"), 1, Some(s("function f")), RefPlace::InBlock, 1, s("function f(price: number) {")),
                (s("a.ts"), 2, Some(s("function f")), RefPlace::InBlock, 2, s("  return `${price}` + price;")),
            ]
        );
    }

    #[test]
    fn a_rust_name_is_found_in_paths_fields_and_macro_arguments_but_not_in_doc_comments_or_strings() {
        let source = "/// Ledger docs\nstruct Ledger;\n\nfn make() -> Ledger {\n    println!(\"Ledger {}\", r#Ledger::id());\n    \
                      Ledger\n}\n";
        let (_dir, root) = tree(&[("lib.rs", source)]);
        let s = |text: &str| text.to_owned();
        assert_eq!(
            listing(&run("Ledger", &[root], false)),
            vec![
                (s("lib.rs"), 4, Some(s("function make")), RefPlace::InBlock, 1, s("fn make() -> Ledger {")),
                (
                    s("lib.rs"),
                    5,
                    Some(s("function make")),
                    RefPlace::InBlock,
                    1,
                    s("    println!(\"Ledger {}\", r#Ledger::id());")
                ),
                (s("lib.rs"), 6, Some(s("function make")), RefPlace::InBlock, 1, s("    Ledger")),
                (s("lib.rs"), 2, Some(s("struct Ledger")), RefPlace::InDeclaration, 1, s("struct Ledger;")),
            ]
        );
    }

    #[test]
    fn a_reference_in_test_code_is_left_out_and_counted_unless_asked_for() {
        let source = "fn total() -> u64 { 0 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn sums() {\n        \
                      assert_eq!(super::total(), 0);\n    }\n}\n";
        let (_dir, root) = tree(&[("lib.rs", source)]);
        let without = run("total", std::slice::from_ref(&root), false);
        assert_eq!(without.refs.iter().map(|r| r.line).collect::<Vec<_>>(), vec![1]);
        assert_eq!(without.test_refs_left_out, 1);
        let with = run("total", &[root], true);
        let lines: Vec<(usize, RefPlace)> = with.refs.iter().map(|r| (r.line, r.place)).collect();
        assert_eq!(lines, vec![(7, RefPlace::InBlock), (1, RefPlace::InDeclaration)]);
        assert_eq!(with.test_refs_left_out, 0);
    }

    #[test]
    fn within_a_place_references_follow_the_blocks_they_are_in() {
        let source = "class Cart {\n  total = 0;\n  add() {\n    this.total += 1;\n  }\n}\nfunction f(c: Cart) {\n  \
                      return c.total;\n}\n";
        let (_dir, root) = tree(&[("a.ts", source)]);
        let got: Vec<(usize, Option<String>)> = run("total", &[root], false)
            .refs
            .iter()
            .map(|r| (r.line, r.block.as_ref().map(|b| format!("{} {}", b.kind.as_str(), b.name))))
            .collect();
        let s = |text: &str| Some(text.to_owned());
        assert_eq!(got, vec![(4, s("method add")), (8, s("function f")), (2, s("property total"))]);
    }

    #[test]
    fn a_crlf_line_is_returned_without_its_carriage_return() {
        let (_dir, root) = tree(&[("a.ts", "const a = 1;\r\nconst b = a;\r\n")]);
        let texts: Vec<String> = run("a", &[root], false).refs.iter().map(|r| r.text.to_string()).collect();
        assert_eq!(texts, vec!["const b = a;", "const a = 1;"]);
    }

    #[test]
    fn an_analyzer_built_without_the_name_records_no_reference() {
        let (_dir, root) = tree(&[("a.ts", "const a = 1;\n")]);
        let paths = [root];
        let request =
            NameRequest { name: "a", paths: &paths, allow_tests: false, respect_ignore_files: true, language: None };
        let plain = AnalyzerRegistry::new(vec![Arc::new(TsAnalyzer::every_declaration())]);
        let result = refs(&plain, &request, None).unwrap();
        assert_eq!((result.refs.len(), result.files_mentioning), (0, 1));
    }
}
