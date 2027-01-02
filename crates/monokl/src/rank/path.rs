use camino::Utf8Path;

use super::bm25::as_f64;
use super::boost::token_matches;
use super::round6;
use crate::tokens::tokenize_source;

/// Directory names whose files show, document or measure the code rather than being it: docs sites, examples, demos,
/// benchmarks, fixtures and scripts.
pub const SUPPORT_DIRS: &[&str] = &[
    "__fixtures__",
    "__mocks__",
    "bench",
    "benches",
    "benchmark",
    "benchmarks",
    "demo",
    "demos",
    "doc",
    "docs",
    "e2e",
    "example",
    "examples",
    "fixtures",
    "playground",
    "samples",
    "sandbox",
    "scripts",
    "site",
    "sites",
    "website",
];

/// What a file under a [`SUPPORT_DIRS`] directory is multiplied by while some other file has a candidate block.
const SUPPORT_FACTOR: f64 = 0.5;

/// How much the share of query terms a file's path holds adds to its boost.
const PATH_TERM_WEIGHT: f64 = 0.5;

/// Returns whether a path relative to the search root lies under a [`SUPPORT_DIRS`] directory. The file's own name
/// does not count, and neither does any directory above the root.
///
/// # Examples
///
/// ```
/// use camino::Utf8Path;
/// use monokl::rank::is_support_path;
///
/// assert!(is_support_path(Utf8Path::new("docs/data/Select/Demo.tsx")));
/// assert!(!is_support_path(Utf8Path::new("src/docs.ts")));
/// ```
#[must_use]
pub fn is_support_path(relative: &Utf8Path) -> bool {
    relative.parent().is_some_and(|dir| dir.components().any(|component| SUPPORT_DIRS.contains(&component.as_str())))
}

/// Returns a boost for each file from its path relative to the search root, in the order of `relatives`.
///
/// Two factors multiply:
///
/// - Path terms: `1 + 0.5 * share`, where `share` is the part of `query_terms` that a token of the path matches, by the
///   rule the declared-name boost uses (equal, or a token of at least 3 characters the term starts with). A file whose
///   directories or name hold every query term gets 1.5.
/// - Support directories: 0.5 for a file under one of [`SUPPORT_DIRS`] (see [`is_support_path`]), but only while some
///   file in `relatives` is not, so a search whose every match is in docs or examples keeps its order.
///
/// Every boost is 1.0 when `query_terms` is empty and no file is a support path.
///
/// # Examples
///
/// ```
/// use camino::Utf8Path;
/// use monokl::rank::file_path_boosts;
///
/// let files = [Utf8Path::new("src/select/index.ts"), Utf8Path::new("docs/select/Demo.tsx"), Utf8Path::new("src/a.ts")];
/// assert_eq!(file_path_boosts(&files, &["select", "value"]), [1.25, 0.625, 1.0]);
/// ```
#[must_use]
pub fn file_path_boosts(relatives: &[&Utf8Path], query_terms: &[&str]) -> Vec<f64> {
    let demote = relatives.iter().any(|relative| !is_support_path(relative));
    relatives
        .iter()
        .map(|relative| {
            let support = if demote && is_support_path(relative) { SUPPORT_FACTOR } else { 1.0 };
            round6(path_term_boost(relative, query_terms) * support)
        })
        .collect()
}

/// `1 + PATH_TERM_WEIGHT * share` of `query_terms` matched by a token of `relative`; 1.0 for no terms.
fn path_term_boost(relative: &Utf8Path, query_terms: &[&str]) -> f64 {
    if query_terms.is_empty() {
        return 1.0;
    }
    let tokens = tokenize_source(relative.as_str());
    let held = query_terms.iter().filter(|term| tokens.iter().any(|token| token_matches(token, term))).count();
    1.0 + PATH_TERM_WEIGHT * as_f64(held) / as_f64(query_terms.len())
}

#[cfg(test)]
// `allow`, not `expect`: clippy 1.99 stopped flagging float `assert_eq!`, so an expectation is unfulfilled there.
#[allow(clippy::float_cmp, reason = "boosts are rounded to 6 places, so exact equality is the contract under test")]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::docs_dir("docs/data/material/Select.tsx", true)]
    #[case::nested_examples_dir("packages/router/examples/basic/main.ts", true)]
    #[case::sites_dir("sites/svelte.dev/src/lib/theme.js", true)]
    #[case::benches_dir("benches/06_rustup.rs", true)]
    #[case::source_file("packages/mui-material/src/Select/SelectInput.js", false)]
    #[case::file_named_like_a_support_dir("src/docs.ts", false)]
    #[case::dir_name_containing_a_support_word("src/docsearch/index.ts", false)]
    #[case::top_level_file("index.ts", false)]
    fn a_path_is_a_support_path_only_when_one_of_its_directories_is_a_support_dir(
        #[case] relative: &str,
        #[case] expected: bool,
    ) {
        assert_eq!(is_support_path(Utf8Path::new(relative)), expected);
    }

    #[rstest]
    #[case::every_term_in_the_path("src/Select/SelectInput.js", &["select", "input"], 1.5)]
    #[case::half_the_terms("src/Select/SelectInput.js", &["select", "value"], 1.25)]
    #[case::no_term("src/Menu/Menu.js", &["select", "value"], 1.0)]
    #[case::path_token_abbreviates_the_term("src/ext/mod.rs", &["extension"], 1.5)]
    #[case::path_token_longer_than_the_term("src/parser.rs", &["parse"], 1.0)]
    #[case::no_query_terms("src/Select/SelectInput.js", &[], 1.0)]
    fn path_terms_add_half_the_share_of_query_terms_the_path_holds(
        #[case] relative: &str,
        #[case] terms: &[&str],
        #[case] expected: f64,
    ) {
        assert_eq!(file_path_boosts(&[Utf8Path::new(relative)], terms), [expected]);
    }

    #[test]
    fn support_paths_are_halved_while_another_file_is_not_a_support_path() {
        let files = [Utf8Path::new("docs/Demo.tsx"), Utf8Path::new("src/a.ts")];
        assert_eq!(file_path_boosts(&files, &["demo"]), [0.75, 1.0]);
    }

    #[test]
    fn support_paths_keep_their_boost_when_every_file_is_one() {
        let files = [Utf8Path::new("docs/Demo.tsx"), Utf8Path::new("examples/b.ts")];
        assert_eq!(file_path_boosts(&files, &["demo"]), [1.5, 1.0]);
    }

    #[test]
    fn no_files_give_no_boosts() {
        assert_eq!(file_path_boosts(&[], &["demo"]), Vec::<f64>::new());
    }
}
