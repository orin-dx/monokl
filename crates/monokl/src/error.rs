//! The crate-wide [`MonoklError`] type and its [`Result`] alias.
//!
//! Every fallible `pub` and `pub(crate)` function returns [`Result`], except the output layer
//! (`output::agent::render_search`), which returns michi's `DomainError`.
use camino::Utf8PathBuf;

use crate::file_io::FileIoError;
use crate::types::{BlockTarget, NameLookup};

/// Errors produced by monokl.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MonoklError {
    /// A file read failed.
    #[error(transparent)]
    Io(#[from] FileIoError),

    /// A directory walk failed.
    ///
    /// `path` is the root of the walk in progress, not the entry that failed.
    #[error("walker error at {path}")]
    Walk {
        path: Utf8PathBuf,
        #[source]
        source: ignore::Error,
    },

    /// A search pattern failed to compile.
    #[error("regex compilation failed")]
    RegexBuild(#[from] grep_regex::Error),

    /// A path was not valid UTF-8.
    ///
    /// `path` is a [`std::path::PathBuf`] rather than a [`Utf8PathBuf`] because it cannot be represented as UTF-8.
    #[error("non-UTF-8 path encountered: {path:?}")]
    NonUtf8Path { path: std::path::PathBuf },

    /// A query had more terms than the limit allows.
    #[error("query has too many terms: {count} > {limit}")]
    TooManyTerms { count: usize, limit: usize },

    /// A query was longer than the limit allows, in bytes.
    #[error("query is too long: {bytes} bytes > {limit}")]
    QueryTooLong { bytes: usize, limit: usize },

    /// An extract target named no block of a file that was read and analyzed.
    ///
    /// `path` is the file as the target spelled it, not its canonical path.
    #[error("no block {target} in {path}")]
    BlockNotFound { path: Utf8PathBuf, target: BlockTarget },

    /// `definition` or `refs` found nothing for a name in a lookup that read every file it meant to.
    ///
    /// `files_mentioning` counts the files whose text holds the name anyway: in a comment, a string, an import, or a
    /// declaration the analyzers do not list.
    #[error("no {lookup} `{name}` found")]
    NameNotFound { name: String, lookup: NameLookup, files_mentioning: u64 },
}

/// The crate-wide result type.
///
/// Errors propagate to the caller.
pub type Result<T> = std::result::Result<T, MonoklError>;

#[cfg(test)]
mod tests {
    use super::*;

    fn real_ignore_error() -> ignore::Error {
        ignore::overrides::OverrideBuilder::new(".").add("[").unwrap_err()
    }

    fn real_grep_regex_error() -> grep_regex::Error {
        grep_regex::RegexMatcherBuilder::new().build("(").unwrap_err()
    }

    #[test]
    fn io_display_is_transparent() {
        let err: MonoklError = FileIoError::read("/x", std::io::Error::other("boom")).into();
        assert_eq!(err.to_string(), "failed to read /x");
    }

    #[test]
    fn walk_display() {
        let err = MonoklError::Walk { path: Utf8PathBuf::from("/x"), source: real_ignore_error() };
        assert_eq!(err.to_string(), "walker error at /x");
    }

    #[test]
    fn regex_build_display() {
        let err: MonoklError = real_grep_regex_error().into();
        assert_eq!(err.to_string(), "regex compilation failed");
    }

    #[test]
    fn non_utf8_path_display() {
        let err = MonoklError::NonUtf8Path { path: std::path::PathBuf::from("/bad") };
        assert_eq!(err.to_string(), "non-UTF-8 path encountered: \"/bad\"");
    }

    #[test]
    fn query_too_long_display() {
        let err = MonoklError::QueryTooLong { bytes: 5000, limit: 4096 };
        assert_eq!(err.to_string(), "query is too long: 5000 bytes > 4096");
    }

    #[test]
    fn too_many_terms_display() {
        let err = MonoklError::TooManyTerms { count: 12, limit: 8 };
        assert_eq!(err.to_string(), "query has too many terms: 12 > 8");
    }

    #[test]
    fn block_not_found_display_names_the_target_and_the_file() {
        let named = MonoklError::BlockNotFound { path: "src/a.ts".into(), target: BlockTarget::Name("price".into()) };
        assert_eq!(named.to_string(), "no block named `price` in src/a.ts");
        let line = std::num::NonZeroUsize::MIN.saturating_add(6);
        let numbered = MonoklError::BlockNotFound { path: "src/a.ts".into(), target: BlockTarget::Line(line) };
        assert_eq!(numbered.to_string(), "no block at line 7 in src/a.ts");
    }

    #[test]
    fn name_not_found_display_names_what_was_looked_for() {
        let declaration =
            MonoklError::NameNotFound { name: "price".into(), lookup: NameLookup::Declaration, files_mentioning: 2 };
        assert_eq!(declaration.to_string(), "no declaration named `price` found");
        let identifier =
            MonoklError::NameNotFound { name: "price".into(), lookup: NameLookup::Identifier, files_mentioning: 0 };
        assert_eq!(identifier.to_string(), "no identifier `price` found");
    }
}
