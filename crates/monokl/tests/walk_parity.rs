//! A search that skips tests walks the same files as one that lists every file and drops the test paths afterwards.
//!
//! The walk does not enter a test directory when tests are skipped; this file is the check that doing so loses no file
//! that `is_test_path` would keep. The oracle is the walk with tests allowed, which enters every directory, filtered
//! file by file. The pattern `.` matches every file that has a non-empty line, so the hit files are the walked files.
//!
//! The harness test is `#[ignore]`d and never clones. It reads `target/rg-compare`, which `scripts/rg-compare.py` fills,
//! `target/bench`, which `scripts/bench.py` fills, or the directories in `MONOKL_SPAN_CORPUS` (separated like `PATH`),
//! and says so and passes when none exists. Run it with
//! `cargo test -p monokl --test walk_parity --release -- --ignored --nocapture`.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a failing assertion should panic in a test")]
#![allow(clippy::print_stderr, reason = "an ignored test says why it did nothing")]

use std::fs;

use camino::{Utf8Path, Utf8PathBuf};
use monokl::analysis::lang::is_test_path;
use monokl::text_search::{TextSearchOptions, search_files};

/// The files found when tests are skipped, and the files found when they are allowed and the test paths dropped.
fn walked(root: &Utf8Path, respect_ignore_files: bool) -> (Vec<Utf8PathBuf>, Vec<Utf8PathBuf>) {
    let base = TextSearchOptions { respect_ignore_files, max_files: usize::MAX, ..TextSearchOptions::default() };
    let skipped = search_files(root, &["."], &base).unwrap();
    let everything = search_files(root, &["."], &TextSearchOptions { allow_tests: true, ..base }).unwrap();
    let kept = everything.hits.into_keys().filter(|path| !is_test_path(path.strip_prefix(root).unwrap())).collect();
    (skipped.hits.into_keys().collect(), kept)
}

fn assert_same_walk(root: &Utf8Path) -> usize {
    let mut files = 0;
    for respect_ignore_files in [true, false] {
        let (skipped, kept) = walked(root, respect_ignore_files);
        assert_eq!(skipped, kept, "{root}, respect_ignore_files: {respect_ignore_files}");
        files = files.max(skipped.len());
    }
    files
}

fn manifest_dir() -> &'static Utf8Path {
    Utf8Path::new(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn the_checked_in_fixtures_and_this_crates_source_are_walked_alike() {
    assert!(assert_same_walk(&manifest_dir().join("tests/fixtures")) >= 5);
    assert!(assert_same_walk(&manifest_dir().join("src")) >= 30);
}

/// The directories of the harness repositories and the benchmark corpora on this machine.
fn corpus_roots() -> Vec<Utf8PathBuf> {
    if let Some(paths) = std::env::var_os("MONOKL_SPAN_CORPUS") {
        return std::env::split_paths(&paths).filter_map(|path| Utf8PathBuf::from_path_buf(path).ok()).collect();
    }
    let target = manifest_dir().ancestors().nth(2).unwrap().join("target");
    let mut roots: Vec<Utf8PathBuf> = ["rg-compare", "bench"]
        .into_iter()
        .filter_map(|cache| fs::read_dir(target.join(cache)).ok())
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| Utf8PathBuf::from_path_buf(entry.path()).ok())
        .filter(|path| path.is_dir())
        .collect();
    roots.sort();
    roots
}

#[test]
#[ignore = "walks the repositories under target/rg-compare, target/bench or MONOKL_SPAN_CORPUS"]
fn the_harness_repositories_are_walked_alike() {
    let roots = corpus_roots();
    if roots.is_empty() {
        eprintln!(
            "skipped: no harness repositories. Run `python3 -I scripts/rg-compare.py` to fill target/rg-compare, or \
             set MONOKL_SPAN_CORPUS to directories of source."
        );
        return;
    }
    for root in &roots {
        let files = assert_same_walk(root);
        eprintln!("{root}: {files} files, same walk");
    }
}
