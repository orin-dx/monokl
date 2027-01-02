//! The Rust analyzer.

mod parse;

use std::sync::Arc;

use camino::Utf8Path;

use super::file_analysis::FileAnalysis;
use super::lang::{Language, LanguageAnalyzer};
use crate::error::Result;

const LANGUAGES: [Language; 1] = [Language::Rust];

/// Analyzes Rust files with rust-analyzer's error-tolerant syntax crate.
///
/// It is stateless: every call parses its own source and returns owned data. Items under `#[cfg(test)]` or `#[test]`
/// are test code; their blocks are in [`FileAnalysis::test_blocks`], not [`FileAnalysis::blocks`].
///
/// # Examples
///
/// ```
/// use camino::Utf8Path;
/// use monokl::analysis::LanguageAnalyzer;
/// use monokl::analysis::rust::RustAnalyzer;
///
/// let analyzer = RustAnalyzer::new();
/// assert!(analyzer.supports(Utf8Path::new("src/lib.rs")));
/// assert!(!analyzer.supports(Utf8Path::new("src/app.ts")));
/// ```
#[derive(Clone, Debug, Default)]
pub struct RustAnalyzer {
    every_declaration: bool,
    occurrences_of: Option<Arc<str>>,
}

impl RustAnalyzer {
    /// Creates an analyzer that extracts the blocks a search returns: items, in inline modules too, and the methods of
    /// an `impl` or trait that have a body and span three lines or more.
    ///
    /// # Examples
    ///
    /// ```
    /// use monokl::analysis::rust::RustAnalyzer;
    ///
    /// let _analyzer = RustAnalyzer::new();
    /// ```
    #[must_use]
    pub const fn new() -> Self {
        Self { every_declaration: false, occurrences_of: None }
    }

    /// Creates an analyzer that also extracts a block for every named member of an `impl` or trait, for a listing of
    /// what a file declares: a method of any length, a method without a body, an associated constant or type. Items
    /// inside a function body are not listed.
    ///
    /// # Examples
    ///
    /// ```
    /// use camino::Utf8Path;
    /// use monokl::analysis::LanguageAnalyzer;
    /// use monokl::analysis::rust::RustAnalyzer;
    ///
    /// let source = "impl Cart {\n    fn size(&self) -> usize { 0 }\n}\n".to_owned();
    /// let names = |analyzer: RustAnalyzer| -> monokl::error::Result<Vec<Option<String>>> {
    ///     let analysis = analyzer.analyze(Utf8Path::new("cart.rs"), source.clone())?;
    ///     Ok(analysis.blocks.iter().map(|block| block.name.clone()).collect())
    /// };
    /// assert_eq!(names(RustAnalyzer::new())?, [Some("Cart".to_owned())]);
    /// assert_eq!(names(RustAnalyzer::every_declaration())?, [Some("Cart".to_owned()), Some("size".to_owned())]);
    /// # Ok::<(), monokl::error::MonoklError>(())
    /// ```
    #[must_use]
    pub const fn every_declaration() -> Self {
        Self { every_declaration: true, occurrences_of: None }
    }

    /// This analyzer, also recording in [`FileAnalysis::occurrences`] where `name` is used as an identifier: each
    /// identifier token spelled `name` (or `r#name`), in code, paths, patterns and macro arguments, never in a comment
    /// or a string. It is matched by spelling, not resolved, so a local variable that shadows an item counts too.
    ///
    /// # Examples
    ///
    /// ```
    /// use camino::Utf8Path;
    /// use monokl::analysis::LanguageAnalyzer;
    /// use monokl::analysis::rust::RustAnalyzer;
    ///
    /// let source = "// total\nfn total() -> u64 { total() }\n".to_owned();
    /// let analysis = RustAnalyzer::new().with_occurrences_of("total").analyze(Utf8Path::new("a.rs"), source)?;
    /// assert_eq!(analysis.occurrences, [12..17, 29..34]);
    /// # Ok::<(), monokl::error::MonoklError>(())
    /// ```
    #[must_use]
    pub fn with_occurrences_of(self, name: &str) -> Self {
        Self { occurrences_of: Some(Arc::from(name)), ..self }
    }
}

impl LanguageAnalyzer for RustAnalyzer {
    fn languages(&self) -> &[Language] {
        &LANGUAGES
    }

    fn supports(&self, path: &Utf8Path) -> bool {
        Language::of(path).is_some_and(|language| LANGUAGES.contains(&language))
    }

    fn analyze(&self, path: &Utf8Path, source: String) -> Result<Arc<FileAnalysis>> {
        let parse::Extraction { blocks, test_blocks, had_parse_errors, degradation, occurrences } =
            parse::extract(path, &source, self.every_declaration, self.occurrences_of.as_deref());
        Ok(Arc::new(FileAnalysis { had_parse_errors, degradation, blocks, test_blocks, occurrences }))
    }
}

#[cfg(all(test, feature = "lang-ts"))]
pub(crate) use parse::MAX_NESTING_LEVELS;

/// Parses and extracts `source` on the calling thread, skipping the cap, for a soundness test that sets its own stack.
#[cfg(all(test, feature = "lang-ts"))]
pub(crate) fn parse_on_stack(source: &str) {
    parse::parse_here(source);
}

#[cfg(test)]
mod tests;
