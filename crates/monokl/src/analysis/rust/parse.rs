//! Pure extraction for one Rust file.
//!
//! The parse owns its syntax tree. Everything leaving this module is owned data, so no tree node escapes.

use std::ops::Range;
use std::sync::Arc;

use camino::Utf8Path;
use ra_ap_syntax::ast::{self, AstNode, HasAttrs, HasModuleItem, HasName};
use ra_ap_syntax::{Edition, NodeOrToken, SourceFile, SyntaxKind, SyntaxNode, TextRange, TextSize};

use crate::analysis::nesting::{self, Syntax};
use crate::analysis::parse_stack::on_parse_stack;
use crate::analysis::{Degradation, block_head_len};
use crate::types::{BlockCode, CodeBlock, ParentContext, SymbolKind};

/// The fewest lines an `impl` or trait method needs to get a block of its own, unless it is test code or every
/// declaration is extracted. A shorter one is a stub or accessor
/// that the block holding it already shows whole.
const MIN_MEMBER_LINES: usize = 3;

/// The longest source that is parsed. Parse time and memory grow with the length, not with the stack, so this is chosen
/// from measurements of a whole `monokl search` over one generated file: at 4 MB it takes 181 ms and peaks at 151 MB of
/// resident memory, about 37 bytes per source byte.
pub(super) const MAX_PARSED_SOURCE_LEN: usize = 4 << 20;

/// The deepest nesting parsed, in levels of brackets or the equivalent in other nesting (see [`nesting::peak_cost`]).
///
/// `ra_ap_syntax` hands a finished tree to a shared background thread to drop, one with the default 2 MiB stack, and a
/// drop recurses once per level of the tree. That overflows at 4,320 levels in a build without optimizations (485 bytes
/// a level) and 26,240 optimized, and overflowing aborts the process. A level of the tree costs at least one unit, and
/// a unit is a quarter of a level here, so the 1,024 units of the cap bound the tree. Generic arguments are the deepest
/// per unit, at 1.3 tree levels; the tests build 32 nestings at the cap and a fuzzer builds thousands more, and none is
/// over 2,150 levels, half of what the unoptimized drop holds. The parser's time is quadratic in
/// the depth, so the cap also bounds a worst-case parse to milliseconds.
pub(crate) const MAX_NESTING_LEVELS: usize = 256;

/// The most bytes of macro token trees parsed again as items, over one file and every depth of wrappers in it. A
/// wrapper's body is at most the file, so this bounds the parse work of a file to twice what [`MAX_PARSED_SOURCE_LEN`]
/// was measured at. A wrapper past it stays one block of the call, whose text a search still reads.
const MAX_REPARSED_LEN: usize = MAX_PARSED_SOURCE_LEN;

/// Everything extracted from one file, before it is wrapped in a `FileAnalysis`.
#[derive(Debug, Default)]
pub(super) struct Extraction {
    pub(super) blocks: Vec<CodeBlock>,
    pub(super) test_blocks: Vec<CodeBlock>,
    pub(super) had_parse_errors: bool,
    pub(super) degradation: Option<Degradation>,
    /// The spans of the identifiers spelled like the name asked for; see [`occurrences`].
    pub(super) occurrences: Vec<Range<usize>>,
}

impl Extraction {
    /// The result for a file that could not be analyzed: no data, flagged as having errors and the reason.
    fn degraded(degradation: Degradation) -> Self {
        Self { had_parse_errors: true, degradation: Some(degradation), ..Self::default() }
    }
}

/// Extracts the blocks of `source`: the blocks a search returns, or with `every_declaration` also a block for each
/// named `impl` or trait member those leave inside the block that holds it (see
/// [`RustAnalyzer::every_declaration`](super::RustAnalyzer)).
///
/// A file too long or nested too
/// deeply for the parse stack and the tree drop is [`Extraction::degraded`] without being parsed, and so is one whose
/// parse or extraction panics. With `occurrences_of`, the extraction also holds the spans of the identifiers spelled like
/// it (see [`occurrences`]).
pub(super) fn extract(
    path: &Utf8Path,
    source: &str,
    every_declaration: bool,
    occurrences_of: Option<&str>,
) -> Extraction {
    if source.len() > MAX_PARSED_SOURCE_LEN {
        return Extraction::degraded(Degradation::TooLarge { bytes: source.len(), cap: MAX_PARSED_SOURCE_LEN });
    }
    if let Err(degradation) = nesting::check(source, Syntax::Rust, MAX_NESTING_LEVELS) {
        return Extraction::degraded(degradation);
    }
    on_parse_stack(|| parse_and_extract(path, source, every_declaration, occurrences_of))
        .unwrap_or_else(Extraction::degraded)
}

fn parse_and_extract(
    path: &Utf8Path,
    source: &str,
    every_declaration: bool,
    occurrences_of: Option<&str>,
) -> Extraction {
    parse_and_extract_within(path, source, every_declaration, occurrences_of, MAX_REPARSED_LEN)
}

fn parse_and_extract_within(
    path: &Utf8Path,
    source: &str,
    every_declaration: bool,
    occurrences_of: Option<&str>,
    reparse_budget: usize,
) -> Extraction {
    let parse = SourceFile::parse(source, Edition::CURRENT);
    let had_parse_errors = !parse.errors().is_empty();
    // The root of a parse is always a source file, so the cast cannot fail; the let-else keeps that out of a panic.
    let Some(file) = SourceFile::cast(parse.syntax_node()) else {
        return Extraction::degraded(Degradation::Panicked);
    };
    let mut walker = Walker {
        path,
        source,
        shared: Arc::from(source),
        lines: LineIndex::new(source),
        every_declaration,
        recorded: Vec::new(),
        offset: TextSize::new(0),
        reparse_budget,
    };
    let file_is_test = file.attrs().any(|attr| attr.excl_token().is_some() && is_test_attr(&attr));
    walker.items(file.items(), None, file_is_test);
    let occurrences = occurrences_of.map_or_else(Vec::new, |name| occurrences(file.syntax(), name));
    Extraction { occurrences, ..walker.finish(had_parse_errors) }
}

/// The spans of the identifier tokens in `root` spelled `name`, in source order: wherever the name is used as a word of
/// code, in a path, a pattern, a field access, a declaration or a macro's arguments, and never in a comment, a string
/// or a doc comment. A raw identifier `r#name` counts as `name`. The tree is read token by token without recursion.
fn occurrences(root: &SyntaxNode, name: &str) -> Vec<Range<usize>> {
    root.descendants_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .filter(|token| token.kind() == SyntaxKind::IDENT)
        .filter(|token| token.text().strip_prefix("r#").unwrap_or(token.text()) == name)
        .map(|token| usize::from(token.text_range().start())..usize::from(token.text_range().end()))
        .collect()
}

/// [`extract`] with at most `budget` bytes of token trees parsed again as items, for a test of the budget.
#[cfg(test)]
pub(super) fn extract_reparsing_at_most(source: &str, budget: usize) -> Extraction {
    on_parse_stack(|| parse_and_extract_within(Utf8Path::new("a.rs"), source, false, None, budget))
        .unwrap_or_else(Extraction::degraded)
}

/// Parses and extracts every declaration on the calling thread, for a test that supplies its own stack.
#[cfg(all(test, feature = "lang-ts"))]
pub(super) fn parse_here(source: &str) {
    drop(parse_and_extract(Utf8Path::new("a.rs"), source, true, Some("a")));
}

/// Maps byte offsets to 1-based line numbers.
struct LineIndex {
    newlines: Vec<u32>,
}

impl LineIndex {
    fn new(source: &str) -> Self {
        Self {
            newlines: source
                .bytes()
                .enumerate()
                .filter(|&(_, byte)| byte == b'\n')
                .filter_map(|(offset, _)| u32::try_from(offset).ok())
                .collect(),
        }
    }

    fn line(&self, offset: u32) -> usize {
        self.newlines.partition_point(|&newline| newline < offset) + 1
    }
}

/// The block an item's members belong to: where it was recorded, and the context their `parent` field carries.
struct Holder {
    context: ParentContext,
    block: usize,
}

struct Walker<'s> {
    path: &'s Utf8Path,
    source: &'s str,
    /// The source again, which every block's code is a range of.
    shared: Arc<str>,
    lines: LineIndex,
    /// Record a block for every named `impl` or trait member, not only the ones a search returns.
    every_declaration: bool,
    /// Every block in the order it was found, with whether it is test code. A block's `parent_index` is its parent's
    /// position here until [`Walker::finish`] splits the list.
    recorded: Vec<(CodeBlock, bool)>,
    /// Where the tree being walked starts in `source`: zero for the file, the start of a macro's body for the items
    /// parsed from it (see [`Walker::wrapped`]).
    offset: TextSize,
    /// The bytes of token trees still allowed to be parsed again, from [`MAX_REPARSED_LEN`].
    reparse_budget: usize,
}

impl Walker<'_> {
    fn text(&self, range: TextRange) -> &str {
        self.source.get(usize::from(range.start())..usize::from(range.end())).unwrap_or_default()
    }

    fn line_of(&self, offset: ra_ap_syntax::TextSize) -> usize {
        self.lines.line(u32::from(offset))
    }

    /// `range` of the tree being walked, as a range of `source`.
    fn at(&self, range: TextRange) -> TextRange {
        range + self.offset
    }

    /// The items of a macro call's token tree, when its body parses as nothing but items: `cfg_rt! { pub fn spawn() {} }`
    /// or `pin_project! { struct S { .. } }`. Returns the parsed body and where it starts in `source`. A body that does
    /// not parse cleanly (`vec![1, 2]`, `lazy_static!`'s `static ref`), holds no item, nests too deeply or would
    /// overrun the reparse budget returns `None`, and the call stays one block.
    fn wrapped(&mut self, call: &ast::MacroCall) -> Option<(SourceFile, TextSize)> {
        let tree = self.at(call.token_tree()?.syntax().text_range());
        let source = self.source;
        let text = source.get(usize::from(tree.start())..usize::from(tree.end()))?;
        let closer = match text.as_bytes().first()? {
            b'{' => b'}',
            b'(' => b')',
            b'[' => b']',
            _ => return None,
        };
        if text.len() < 2 || text.as_bytes().last() != Some(&closer) {
            return None;
        }
        let body = text.get(1..text.len() - 1)?;
        self.reparse_budget = self.reparse_budget.checked_sub(body.len())?;
        nesting::check(body, Syntax::Rust, MAX_NESTING_LEVELS).ok()?;
        let parse = SourceFile::parse(body, Edition::CURRENT);
        if !parse.errors().is_empty() {
            return None;
        }
        let file = parse.tree();
        file.items().next()?;
        Some((file, tree.start() + TextSize::new(1)))
    }

    /// Walks `body`, parsed from the token tree at `offset`, with offsets shifted back to `source`, then restores the
    /// offset of the tree that holds it.
    fn within<T>(&mut self, offset: TextSize, walk: impl FnOnce(&mut Self) -> T) -> T {
        let outer = std::mem::replace(&mut self.offset, offset);
        let out = walk(self);
        self.offset = outer;
        out
    }

    /// Walks the items of a file or an inline module. Each becomes a block, then its own members do. `in_test` marks
    /// the items as test code when an enclosing item or file is.
    fn items(&mut self, items: impl Iterator<Item = ast::Item>, holder: Option<&Holder>, in_test: bool) {
        for item in items {
            self.item(&item, holder, in_test);
        }
    }

    fn item(&mut self, item: &ast::Item, holder: Option<&Holder>, in_test: bool) {
        let in_test = in_test || item.attrs().any(|attr| is_test_attr(&attr));
        // A wrapper such as `cfg_rt! { .. }` is walked as if its items stood in its place, with the same holder.
        if let ast::Item::MacroCall(call) = item
            && let Some((body, offset)) = self.wrapped(call)
        {
            self.within(offset, |walker| walker.items(body.items(), holder, in_test));
            return;
        }
        let Some((kind, name)) = describe(item) else { return };
        let block = self.record(item.syntax(), kind, name.clone(), holder, in_test);

        let Some(name) = name else { return };
        let holder = Holder { context: ParentContext { kind, name }, block };
        match item {
            ast::Item::Module(module) => {
                let Some(list) = module.item_list() else { return };
                self.items(list.items(), Some(&holder), in_test);
            }
            ast::Item::Impl(imp) => self.methods(imp.assoc_item_list(), &holder, in_test),
            ast::Item::Trait(item_trait) => self.methods(item_trait.assoc_item_list(), &holder, in_test),
            ast::Item::AsmExpr(_)
            | ast::Item::Const(_)
            | ast::Item::Enum(_)
            | ast::Item::ExternBlock(_)
            | ast::Item::ExternCrate(_)
            | ast::Item::Fn(_)
            | ast::Item::MacroCall(_)
            | ast::Item::MacroDef(_)
            | ast::Item::MacroRules(_)
            | ast::Item::Static(_)
            | ast::Item::Struct(_)
            | ast::Item::TypeAlias(_)
            | ast::Item::Union(_)
            | ast::Item::Use(_) => {}
        }
    }

    /// A block for each method with a body in an `impl` or trait, at least [`MIN_MEMBER_LINES`] long unless it is test
    /// code. Any other member (a bodiless method, a constant, a type, a macro call) gets one only when it is itself
    /// marked as test code, so its matches do not go to the holder. With every declaration, every member with a name
    /// gets one. A macro call whose body parses as members is walked as if they stood in its place.
    fn methods(&mut self, list: Option<ast::AssocItemList>, holder: &Holder, in_test: bool) {
        let Some(list) = list else { return };
        for member in list.assoc_items() {
            self.member(&member, holder, in_test, false);
        }
    }

    /// One member of an `impl` or trait; `wrapper_marked` when a macro call around it is marked as test code.
    fn member(&mut self, member: &ast::AssocItem, holder: &Holder, in_test: bool, wrapper_marked: bool) {
        let marked = wrapper_marked || member.attrs().any(|attr| is_test_attr(&attr));
        let (kind, name, node) = match member {
            ast::AssocItem::Fn(function) if function.body().is_some() => {
                if function.name().is_none() {
                    return;
                }
                let in_test = in_test || marked;
                let range = self.at(function.syntax().text_range());
                // A short test method still gets a block, so a search can tell its matches from the holder's.
                let short = self.line_of(range.end()) - self.line_of(range.start()) + 1 < MIN_MEMBER_LINES;
                if short && !in_test && !self.every_declaration {
                    return;
                }
                self.record(function.syntax(), SymbolKind::Method, declared(function.name()), Some(holder), in_test);
                return;
            }
            ast::AssocItem::Fn(function) => (SymbolKind::Method, declared(function.name()), function.syntax()),
            ast::AssocItem::Const(item) => (SymbolKind::Variable, declared(item.name()), item.syntax()),
            ast::AssocItem::TypeAlias(item) => (SymbolKind::TypeAlias, declared(item.name()), item.syntax()),
            ast::AssocItem::MacroCall(call) => {
                if let Some((body, offset)) = self.wrapped(call) {
                    self.within(offset, |walker| {
                        // An item that cannot be a member (a `struct` in an `impl`) is not one here either.
                        for item in body.items().filter_map(|item| ast::AssocItem::cast(item.syntax().clone())) {
                            walker.member(&item, holder, in_test, marked);
                        }
                    });
                    return;
                }
                (SymbolKind::Macro, None, call.syntax())
            }
        };
        if marked || (self.every_declaration && name.is_some()) {
            self.record(node, kind, name, Some(holder), in_test || marked);
        }
    }

    /// Records one item's block, with attributes and doc comments, and returns where it was recorded.
    fn record(
        &mut self,
        node: &SyntaxNode,
        kind: SymbolKind,
        name: Option<String>,
        holder: Option<&Holder>,
        in_test: bool,
    ) -> usize {
        let (signature, head, where_start) = self.signature(node);
        let range = self.at(node.text_range());
        let block = CodeBlock {
            file: self.path.to_owned(),
            line_start: self.line_of(range.start()),
            line_end: self.line_of(range.end()),
            node_kind: kind,
            span: usize::from(range.start())..usize::from(range.end()),
            parent_index: holder.map(|holder| holder.block),
            name,
            code: BlockCode::new(Arc::clone(&self.shared), usize::from(range.start())..usize::from(range.end()))
                .unwrap_or_default(),
            symbol_signature: Some(signature),
            signature_span: Some(head),
            where_start,
            matched_lines: Vec::new(),
            parent: holder.map(|holder| holder.context.clone()),
        };
        self.recorded.push((block, in_test));
        self.recorded.len() - 1
    }

    /// Splits the recorded blocks into `blocks` and `test_blocks`, pointing each `parent_index` at its parent's place
    /// in the two lists end to end.
    fn finish(self, had_parse_errors: bool) -> Extraction {
        let normal = self.recorded.iter().filter(|(_, in_test)| !in_test).count();
        let (mut normal_seen, mut test_seen) = (0, normal);
        let places: Vec<usize> = self
            .recorded
            .iter()
            .map(|&(_, in_test)| {
                let seen = if in_test { &mut test_seen } else { &mut normal_seen };
                *seen += 1;
                *seen - 1
            })
            .collect();
        let mut out = Extraction { had_parse_errors, ..Extraction::default() };
        for (mut block, in_test) in self.recorded {
            block.parent_index = block.parent_index.map(|parent| places[parent]);
            if in_test {
                out.test_blocks.push(block);
            } else {
                out.blocks.push(block);
            }
        }
        out
    }

    /// The item's header on one line, the bytes of its head and where its where clause starts. The header is everything from its visibility or first
    /// keyword up to its body or initializer, without attributes and doc comments: `pub fn f<T>(a: &str) -> T where T:
    /// Clone`. The head's bytes run on through the `{` that opens a block body, or to the end of an item with no body. The
    /// where clause is the tree's own `WHERE_CLAUSE` node, so a `where` in a comment or a literal is not one.
    fn signature(&self, node: &SyntaxNode) -> (String, Range<usize>, Option<usize>) {
        let mut start = None;
        let mut where_start = None;
        let mut end = self.at(node.text_range()).end();
        let mut head_end = end;
        for element in node.children_with_tokens() {
            let kind = element.kind();
            if start.is_none() {
                if matches!(
                    kind,
                    SyntaxKind::ATTR | SyntaxKind::DOC_COMMENT | SyntaxKind::COMMENT | SyntaxKind::WHITESPACE
                ) {
                    continue;
                }
                start = Some(self.at(element.text_range()).start());
            }
            if kind == SyntaxKind::WHERE_CLAUSE {
                where_start = Some(usize::from(self.at(element.text_range()).start()));
            }
            let is_body = match &element {
                NodeOrToken::Node(_) => matches!(
                    kind,
                    SyntaxKind::BLOCK_EXPR
                        | SyntaxKind::RECORD_FIELD_LIST
                        | SyntaxKind::VARIANT_LIST
                        | SyntaxKind::ASSOC_ITEM_LIST
                        | SyntaxKind::ITEM_LIST
                        | SyntaxKind::EXTERN_ITEM_LIST
                        | SyntaxKind::TOKEN_TREE
                ),
                NodeOrToken::Token(_) => kind == SyntaxKind::EQ,
            };
            if is_body {
                let body_range = self.at(element.text_range());
                end = body_range.start();
                let body = self.text(body_range);
                let head_len = if body.starts_with('{') { block_head_len(body) } else { 0 };
                head_end = end + TextSize::try_from(head_len).unwrap_or_default();
                break;
            }
        }
        let Some(start) = start else { return (String::new(), usize::from(end)..usize::from(end), None) };
        let text = collapse(self.text(TextRange::new(start, end.max(start))))
            .trim_end_matches([';', ','])
            .trim_end()
            .to_owned();
        (text, usize::from(start)..usize::from(head_end.max(start)), where_start)
    }
}

/// The kind and the name of an item that gets a block, `None` for one that does not (a `use`, an `extern crate`, an
/// out-of-line module). The name is `None` for an item that has none (a macro call, an `extern` block) or that the parse
/// recovered without one.
fn describe(item: &ast::Item) -> Option<(SymbolKind, Option<String>)> {
    Some(match item {
        ast::Item::Fn(it) => (SymbolKind::Function, declared(it.name())),
        ast::Item::Struct(it) => (SymbolKind::Struct, declared(it.name())),
        ast::Item::Union(it) => (SymbolKind::Struct, declared(it.name())),
        ast::Item::Enum(it) => (SymbolKind::Enum, declared(it.name())),
        ast::Item::Trait(it) => (SymbolKind::Interface, declared(it.name())),
        ast::Item::TypeAlias(it) => (SymbolKind::TypeAlias, declared(it.name())),
        ast::Item::Const(it) => (SymbolKind::Variable, declared(it.name())),
        ast::Item::Static(it) => (SymbolKind::Variable, declared(it.name())),
        ast::Item::MacroRules(it) => (SymbolKind::Macro, declared(it.name())),
        ast::Item::MacroDef(it) => (SymbolKind::Macro, declared(it.name())),
        // A module declared in another file has no body to split.
        ast::Item::Module(it) => (it.item_list().is_some()).then(|| (SymbolKind::Module, declared(it.name())))?,
        ast::Item::Impl(it) => {
            let target = it.self_ty().map(|ty| collapse(&ty.syntax().text().to_string()));
            let name = match (it.trait_(), target) {
                (Some(implemented), Some(target)) => {
                    Some(format!("{} for {target}", collapse(&implemented.syntax().text().to_string())))
                }
                (None, target) => target,
                (Some(_), None) => None,
            };
            (SymbolKind::Impl, name)
        }
        // These declare no name of their own, but what they hold (`lazy_static!`'s statics, which do not parse as
        // items, an `extern` block's functions) is searchable only through a block.
        ast::Item::MacroCall(_) => (SymbolKind::Macro, None),
        ast::Item::ExternBlock(_) => (SymbolKind::Other, None),
        ast::Item::AsmExpr(_) | ast::Item::ExternCrate(_) | ast::Item::Use(_) => return None,
    })
}

/// The text of a declared name, `None` when the parse recovered the item without one.
fn declared(name: Option<ast::Name>) -> Option<String> {
    name.map(|name| name.text().to_owned())
}

/// `text` on one line: every run of whitespace becomes one space.
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether an attribute marks the item it decorates as test-only: `#[test]`, `#[tokio::test]`, or a `#[cfg(...)]`
/// that holds only when `test` does.
fn is_test_attr(attr: &ast::Attr) -> bool {
    match attr.meta() {
        Some(ast::Meta::CfgMeta(cfg)) => cfg.cfg_predicate().is_some_and(|predicate| implies_test(&predicate)),
        Some(ast::Meta::PathMeta(meta)) => meta.path().is_some_and(|path| last_segment_is_test(&path)),
        Some(ast::Meta::TokenTreeMeta(meta)) => meta.path().is_some_and(|path| last_segment_is_test(&path)),
        Some(ast::Meta::CfgAttrMeta(_) | ast::Meta::KeyValueMeta(_) | ast::Meta::UnsafeMeta(_)) | None => false,
    }
}

fn last_segment_is_test(path: &ast::Path) -> bool {
    path.segment().and_then(|segment| segment.name_ref()).is_some_and(|name| name.text() == "test")
}

/// Whether a `cfg` predicate can only hold in a test build: `test`, an `all` with such a part, or an `any` of only such
/// parts. A `not` never does.
fn implies_test(predicate: &ast::CfgPredicate) -> bool {
    match predicate {
        ast::CfgPredicate::CfgAtom(atom) => {
            atom.eq_token().is_none() && atom.ident_token().is_some_and(|ident| ident.text() == "test")
        }
        ast::CfgPredicate::CfgComposite(composite) => {
            let keyword = composite.keyword();
            let mut parts = composite.cfg_predicates();
            match keyword.as_ref().map(ra_ap_syntax::SyntaxToken::text) {
                Some("all") => parts.any(|part| implies_test(&part)),
                Some("any") => {
                    let parts: Vec<_> = parts.collect();
                    !parts.is_empty() && parts.iter().all(implies_test)
                }
                _ => false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_numbers_are_one_based_and_count_preceding_newlines() {
        let index = LineIndex::new("a\nbb\n\nc");
        assert_eq!([0, 1, 2, 4, 5, 6].map(|offset| index.line(offset)), [1, 1, 2, 2, 3, 4]);
    }
}
