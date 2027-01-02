//! The code of nested blocks shares its file's text, so the memory a file's blocks hold grows with the file's length
//! and not with how deeply its blocks nest. An inline `mod` holds the text of every module inside it, so a copy per
//! block would cost the file's length once per level: n nested modules would hold bytes quadratic in n.
//!
//! What a set of blocks holds is measured as the bytes of the union of the address ranges of their `code`, so text two
//! blocks share counts once.
#![cfg(all(feature = "lang-ts", feature = "lang-rust"))]
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a failing assertion should panic in a test")]

use std::fmt::Write as _;
use std::fs;
use std::sync::Arc;

use camino::{Utf8Path, Utf8PathBuf};
use monokl::analysis::LanguageAnalyzer;
use monokl::analysis::registry::AnalyzerRegistry;
use monokl::analysis::rust::RustAnalyzer;
use monokl::analysis::ts::TsAnalyzer;
use monokl::pipeline::{SearchRequest, SymbolsRequest, search, symbols};
use monokl::types::CodeBlock;

/// Four times the nesting may cost at most this many times the memory. Linear growth costs 4 and quadratic 16.
const MAX_RATIO: f64 = 6.0;

/// `depth` inline modules, each inside the last and each holding one function that mentions `needle`.
fn nested_mods(depth: usize) -> String {
    let mut source = String::new();
    for level in 0..depth {
        write!(source, "mod m{level} {{\n    fn f{level}() {{\n        let needle = {level};\n    }}\n").unwrap();
    }
    source.push_str(&"}\n".repeat(depth));
    source
}

/// `depth` classes, each inside a method of the last, each method mentioning `needle`.
fn nested_classes(depth: usize) -> String {
    let mut source = String::new();
    for level in 0..depth {
        write!(source, "class C{level} {{\n  m{level}() {{\n    const needle = {level};\n").unwrap();
    }
    source.push_str(&"}\n}\n".repeat(depth));
    source
}

/// The bytes of memory the code of `blocks` occupies, counting text blocks share once.
fn held_bytes<'a>(blocks: impl IntoIterator<Item = &'a CodeBlock>) -> usize {
    let mut ranges: Vec<(usize, usize)> = blocks
        .into_iter()
        .map(|block| (block.code.as_ptr().addr(), block.code.as_ptr().addr() + block.code.len()))
        .collect();
    ranges.sort_unstable();
    let (mut held, mut covered_to) = (0, 0);
    for (start, end) in ranges {
        let start = start.max(covered_to);
        if end > start {
            held += end - start;
            covered_to = end;
        }
    }
    held
}

fn analyzed_bytes(analyzer: &dyn LanguageAnalyzer, path: &str, source: &str) -> usize {
    let analysis = analyzer.analyze(Utf8Path::new(path), source.to_owned()).unwrap();
    assert_eq!(analysis.degradation, None);
    held_bytes(analysis.blocks.iter().chain(&analysis.test_blocks))
}

/// Asserts that the memory `held` measures for a file of nesting `depth` stays within the file's length, and grows
/// at most [`MAX_RATIO`] times for four times the depth.
fn assert_linear(generate: fn(usize) -> String, held: impl Fn(&str) -> usize) {
    let (small, large) = (generate(40), generate(160));
    let (small_held, large_held) = (held(&small), held(&large));
    assert!(small_held <= small.len(), "{small_held} bytes held for a source of {}", small.len());
    assert!(large_held <= large.len(), "{large_held} bytes held for a source of {}", large.len());
    #[allow(clippy::cast_precision_loss, reason = "the byte counts are far below 2^52")]
    let ratio = large_held as f64 / small_held as f64;
    assert!(
        ratio <= MAX_RATIO,
        "four times the nesting held {ratio:.1} times the bytes ({small_held} -> {large_held})"
    );
}

#[test]
fn nested_rust_modules_share_their_text() {
    assert_linear(nested_mods, |source| analyzed_bytes(&RustAnalyzer::new(), "a.rs", source));
}

#[test]
fn nested_typescript_classes_share_their_text() {
    assert_linear(nested_classes, |source| analyzed_bytes(&TsAnalyzer::new(), "a.ts", source));
}

fn registry() -> AnalyzerRegistry {
    AnalyzerRegistry::new(vec![Arc::new(RustAnalyzer::new()), Arc::new(TsAnalyzer::new())])
}

/// Writes `source` to `a.rs` in a new directory and returns the directory with the file's path.
fn project(source: &str) -> (tempfile::TempDir, Utf8PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
    let file = root.join("a.rs");
    fs::write(&file, source).unwrap();
    (dir, file)
}

#[test]
fn symbols_of_nested_rust_modules_share_their_text() {
    assert_linear(nested_mods, |source| {
        let (_dir, file) = project(source);
        let result = symbols(&registry(), &SymbolsRequest { files: &[file], allow_tests: false }).unwrap();
        held_bytes(&result.symbols)
    });
}

#[test]
fn search_results_of_nested_rust_modules_share_their_text() {
    // Every module's header matches, so every module is a result and holds the text of those inside it.
    assert_linear(nested_mods, |source| {
        let (_dir, file) = project(source);
        let root = file.parent().unwrap();
        let request = SearchRequest {
            root,
            query: "mod",
            exact: false,
            allow_tests: false,
            respect_ignore_files: false,
            language: None,
        };
        let result = search(&registry(), &request).unwrap();
        held_bytes(result.ranked.iter().map(|ranked| &ranked.block))
    });
}
