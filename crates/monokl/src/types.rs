//! Monokl's core data types: code blocks, ranked results and diagnostics.
use std::fmt;
use std::num::NonZeroUsize;
use std::ops::{Deref, Range};
use std::sync::Arc;

use camino::Utf8PathBuf;

/// The classification of a symbol.
///
/// Ordering is declaration order: ranking breaks ties by it, so reordering the variants reorders equal-score results.
///
/// Most variants apply to every language analyzer; `Impl` and `Macro` are Rust-specific, and `Other` is the catch-all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum SymbolKind {
    Function,
    Method,
    Constructor,
    Class,
    Struct,
    Enum,
    Interface,
    TypeAlias,
    Property,
    Field,
    Variable,
    Module,
    Impl,
    Macro,
    Other,
}

impl SymbolKind {
    /// The `camelCase` name agent output prints for this kind.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Method => "method",
            Self::Constructor => "constructor",
            Self::Class => "class",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Interface => "interface",
            Self::TypeAlias => "typeAlias",
            Self::Property => "property",
            Self::Field => "field",
            Self::Variable => "variable",
            Self::Module => "module",
            Self::Impl => "impl",
            Self::Macro => "macro",
            Self::Other => "other",
        }
    }
}

/// A block of code matched by the search pipeline.
#[derive(Debug, Clone)]
pub struct CodeBlock {
    pub file: Utf8PathBuf,
    pub line_start: usize,
    pub line_end: usize,
    pub node_kind: SymbolKind,
    /// The bytes of the analyzed source this block covers, so `source[span] == code`. Offsets count bytes of the text the
    /// analyzer received, which is the file's lossy UTF-8 decoding and differs from the file's own bytes after any
    /// invalid sequence.
    pub span: Range<usize>,
    /// The position of the enclosing block in the file's block list, which is
    /// [`FileAnalysis::blocks`](crate::analysis::FileAnalysis::blocks) followed by
    /// [`FileAnalysis::test_blocks`](crate::analysis::FileAnalysis::test_blocks). `Some` exactly when `parent` is, the
    /// enclosing block's span contains this one's, and its position is lower, so the blocks of a file form a forest.
    pub parent_index: Option<usize>,
    /// The identifier the block declares, as the analyzer read it from the syntax tree: `mergeConfig` for
    /// `function mergeConfig(a, b)`, `Display for Foo` for `impl Display for Foo`. `None` for a block that declares no
    /// name, such as a re-export, an anonymous default export or a destructuring declaration.
    pub name: Option<String>,
    /// The text of `span`, shared with the other blocks of the file.
    pub code: BlockCode,
    pub symbol_signature: Option<String>,
    /// The bytes of the declaration's head, which `symbol_signature` is the one-line form of: from the first byte after
    /// any decorators, attributes and doc comments (so a modifier such as `export` or `pub` is inside) through the
    /// opening `{` of a block body, or, for a declaration with no body, through its last byte. A body that is an
    /// expression, or an initializer after `=`, is not part of it. `Some` exactly when `symbol_signature` is, and
    /// within `span`. The snippet leaves out a matched line whose text lies inside it, because the signature already
    /// shows that line.
    pub signature_span: Option<Range<usize>>,
    /// The offset of the `where` keyword of the declaration's where clause, as the Rust analyzer read it from the syntax
    /// tree; `None` when there is no where clause, and always for TypeScript and JavaScript. When `Some`, it lies inside
    /// `signature_span`, and the clause runs to the end of the head. The signature column shows the signature up to this
    /// offset, so the snippet may show a matched line of the clause.
    pub where_start: Option<usize>,
    pub matched_lines: Vec<usize>,
    /// The block this one is a member of, such as the class of a method; `None` for a top-level block.
    pub parent: Option<ParentContext>,
}

/// The text of a [`CodeBlock`]: a range of its file's analyzed source, which the blocks of one file share. A block holds
/// the text of every block nested in it, so owning a copy each would cost the file's length once per level of nesting.
///
/// It reads as a `&str` through [`Deref`], and compares equal to any string with the same text.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use monokl::types::BlockCode;
///
/// let source: Arc<str> = Arc::from("mod a { fn b() {} }");
/// let outer = BlockCode::new(Arc::clone(&source), 0..19).ok_or("not a range of the source")?;
/// let inner = BlockCode::new(source, 8..17).ok_or("not a range of the source")?;
/// assert_eq!(inner, "fn b() {}");
/// assert!(outer.contains(&*inner));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Default)]
pub struct BlockCode {
    source: Arc<str>,
    range: Range<usize>,
}

impl BlockCode {
    /// The text of `source[range]`, sharing `source`. `None` when `range` is out of bounds or splits a character.
    #[must_use]
    pub fn new(source: Arc<str>, range: Range<usize>) -> Option<Self> {
        source.get(range.clone())?;
        Some(Self { source, range })
    }

    /// The text, borrowed from the shared source.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.source.get(self.range.clone()).unwrap_or_default()
    }
}

impl Deref for BlockCode {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for BlockCode {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl From<&str> for BlockCode {
    fn from(text: &str) -> Self {
        Self { range: 0..text.len(), source: Arc::from(text) }
    }
}

impl From<String> for BlockCode {
    fn from(text: String) -> Self {
        Self { range: 0..text.len(), source: Arc::from(text) }
    }
}

impl fmt::Debug for BlockCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for BlockCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq for BlockCode {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for BlockCode {}

impl PartialEq<str> for BlockCode {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for BlockCode {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for BlockCode {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<BlockCode> for str {
    fn eq(&self, other: &BlockCode) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<BlockCode> for &str {
    fn eq(&self, other: &BlockCode) -> bool {
        *self == other.as_str()
    }
}

/// The symbol enclosing a [`CodeBlock`], such as the class or object literal a method block belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentContext {
    pub kind: SymbolKind,
    pub name: String,
}

/// A [`CodeBlock`] with its ranking scores.
#[derive(Debug, Clone)]
pub struct RankedBlock {
    pub block: CodeBlock,
    pub final_score: f64,
    pub rank: usize,
}

/// The kind of a [`Diagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DiagnosticKind {
    Degraded,
    Skipped,
    Warning,
    /// The file held bytes that are not UTF-8, so it was searched and extracted with each invalid sequence replaced by
    /// U+FFFD.
    LossyRead,
}

impl DiagnosticKind {
    /// What happened to a file this kind of diagnostic names, as a verb phrase for output.
    #[must_use]
    pub fn verb(self) -> &'static str {
        match self {
            Self::Degraded => "degraded",
            Self::Skipped => "skipped",
            Self::Warning => "warned",
            Self::LossyRead => "read lossily",
        }
    }
}

/// A non-fatal problem reported alongside a command's results.
#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub kind: DiagnosticKind,
    pub path: Option<Utf8PathBuf>,
    pub message: String,
}

/// A single line matched by the text searcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineHit {
    pub line_number: usize,
    pub text: String,
    /// The byte offsets in `text` at which a match starts, in ascending order, as ranges of consecutive offsets: a match
    /// at offset 4 is `4..5` and one at each of 4, 5 and 6 is `4..7`. Where a match ends is not recorded. A line cut to
    /// the searcher's length limit records only the matches that start before the cut, so a hit whose matches all lie
    /// past it has none.
    pub match_starts: Vec<Range<usize>>,
}

/// The search command's response.
#[derive(Debug, Clone)]
pub struct SearchResponse {
    pub results: Vec<RankedBlock>,
    /// The score of the best row of the whole ranking, before any cut or offset, so the first row of a later page can
    /// still be shown as a share of it; 0 when nothing ranked.
    pub top_score: f64,
    pub total_blocks_before_truncation: usize,
    /// How many of the blocks left out of `results` the relevance cut dropped; the row and token caps dropped the rest.
    pub blocks_cut_by_relevance: usize,
    /// How many rows that passed the relevance cut were skipped before `results` starts: the page offset asked for.
    pub offset: usize,
    pub truncated: bool,
    pub diagnostics: Vec<Diagnostic>,
}

/// The symbols command's result: the named blocks of the files asked for, uncapped.
#[derive(Debug, Clone)]
pub struct SymbolsResult {
    /// Every block that declares a name, ordered by file path and then by where the block starts, a block before the
    /// blocks inside it.
    pub symbols: Vec<CodeBlock>,
    /// What was skipped or only partly understood, in file path order.
    pub diagnostics: Vec<Diagnostic>,
}

/// Which blocks of a file an extract target names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockTarget {
    /// Every block that declares this name, as [`CodeBlock::name`] holds it.
    Name(String),
    /// The innermost blocks holding this line, counted from 1: those with no other holder of the line inside them.
    Line(NonZeroUsize),
}

impl std::fmt::Display for BlockTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Name(name) => write!(f, "named `{name}`"),
            Self::Line(line) => write!(f, "at line {line}"),
        }
    }
}

/// The extract command's result: the blocks the targets name, whole and uncapped.
#[derive(Debug, Clone)]
pub struct ExtractResult {
    /// Each block a target names, once however many name it, ordered by file path and then by where the block starts,
    /// a block before the blocks inside it.
    pub blocks: Vec<CodeBlock>,
    /// What was skipped or only partly understood, in file path order.
    pub diagnostics: Vec<Diagnostic>,
}

/// What `definition` or `refs` looked for under a name, for the error that says none was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameLookup {
    /// A block that declares the name.
    Declaration,
    /// An occurrence of the name as an identifier, outside comments and strings.
    Identifier,
}

impl std::fmt::Display for NameLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Declaration => f.write_str("declaration named"),
            Self::Identifier => f.write_str("identifier"),
        }
    }
}

/// The definition command's result: the blocks that declare a name, uncapped.
#[derive(Debug, Clone)]
pub struct DefinitionResult {
    /// Each block whose name is the name asked for, ordered by file path and then by where the block starts, a block
    /// before the blocks inside it.
    pub definitions: Vec<CodeBlock>,
    /// How many files hold the name in their text, declared there or not.
    pub files_mentioning: u64,
    /// Whether the deadline passed before every file was searched and analyzed, so a declaration may be missing.
    pub partial: bool,
    /// What was skipped or only partly understood, in a deterministic order.
    pub diagnostics: Vec<Diagnostic>,
}

/// Where a reference sits relative to the declarations of its name, which is also the order `refs` returns them in:
/// uses elsewhere first, then lines outside every block, then the declarations' own lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RefPlace {
    /// Inside a named block that is not a declaration of the name: a call, a type annotation, a field access.
    InBlock,
    /// Outside every named block: an import, a re-export, a top-level statement.
    TopLevel,
    /// Inside a block that declares the name, or one it holds: the declaration itself and what it says about itself.
    InDeclaration,
}

/// One line on which a name is used as an identifier.
#[derive(Debug, Clone)]
pub struct Reference {
    pub file: Utf8PathBuf,
    /// The line, counted from 1.
    pub line: usize,
    /// The line's text without its line break, shared with the file's analyzed source.
    pub text: BlockCode,
    /// The byte offset in `text` of the line's first occurrence of the name.
    pub column: usize,
    /// How many times the name occurs on the line.
    pub occurrences: usize,
    /// The innermost named block holding the line's first occurrence, as a block's `parent` names its holder; `None`
    /// outside every named block.
    pub block: Option<ParentContext>,
    pub place: RefPlace,
}

/// The refs command's result: the lines that use a name, uncapped.
#[derive(Debug, Clone)]
pub struct RefsResult {
    /// Ordered by [`RefPlace`], then by file path, then by the block they are in, then by line, so the lines of one
    /// block are together.
    pub refs: Vec<Reference>,
    /// How many files hold the name in their text, used as an identifier there or not.
    pub files_mentioning: u64,
    /// How many lines inside test code were left out because test code was not asked for.
    pub test_refs_left_out: usize,
    /// Whether the deadline passed before every file was searched and analyzed, so a reference may be missing.
    pub partial: bool,
    /// What was skipped or only partly understood, in a deterministic order.
    pub diagnostics: Vec<Diagnostic>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_code_is_none_for_a_range_outside_the_source_or_inside_a_character() {
        let source: Arc<str> = Arc::from("é!");
        assert_eq!(BlockCode::new(Arc::clone(&source), 0..4).map(|code| code.to_string()), None);
        assert_eq!(BlockCode::new(Arc::clone(&source), 1..3).map(|code| code.to_string()), None);
        assert_eq!(BlockCode::new(source, 2..3).map(|code| code.to_string()), Some("!".to_owned()));
    }

    #[test]
    fn block_code_compares_by_text_not_by_source() {
        let shared = BlockCode::new(Arc::from("fn a() {} fn b() {}"), 10..19).map(|code| code.to_string());
        assert_eq!(shared.as_deref(), Some("fn b() {}"));
        assert_eq!(BlockCode::from("fn b() {}"), BlockCode::new(Arc::from("x fn b() {}"), 2..11).unwrap_or_default());
        assert_ne!(BlockCode::from("fn b() {}"), BlockCode::default());
    }
}
