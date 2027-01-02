//! Pure extraction for one TypeScript or JavaScript file.
//!
//! The parse owns its arena. Everything leaving this module is owned data, so no arena-borrowed node escapes.

use std::borrow::Cow;
use std::sync::Arc;

use camino::Utf8Path;
use oxc_allocator::Allocator;
use oxc_ast::StaticPropertyName;
use oxc_ast::ast::{
    AccessorProperty, ArrowFunctionBody, BindingIdentifier, BindingPattern, Class, ClassElement, Declaration,
    ExportDefaultDeclarationKind, Expression, Function, IdentifierName, IdentifierReference, JSXIdentifier,
    LabelIdentifier, MethodDefinition, MethodDefinitionKind, ObjectExpression, ObjectMethodProperty, ObjectProperty,
    ObjectPropertyKind, PropertyDefinition, PropertyKey, Statement, TSNamespaceDeclarationBody, VariableDeclaration,
};
use oxc_ast_visit::Visit;
use oxc_parser::{ParseOptions, Parser};
use oxc_span::{GetSpan, SourceType, Span};

use crate::analysis::nesting::{self, Syntax};
use crate::analysis::parse_stack::on_parse_stack;
use crate::analysis::{Degradation, block_head_len};
use crate::types::{BlockCode, CodeBlock, ParentContext, SymbolKind};

/// The fewest lines a class or object member needs to get a block of its own, unless every declaration is extracted. A
/// shorter one is a stub or accessor that the block holding it already shows whole.
const MIN_MEMBER_LINES: usize = 3;

/// The longest source that is parsed. Parse time and memory grow with the length, not with the stack, so this is chosen
/// from measurements of a whole `monokl search` over one generated file: at 3.4 MB it takes 40 ms and peaks at 94 MB of
/// resident memory, about 28 bytes per source byte. A file twice that long is generated data, not code a search is for,
/// and what it would cost is no longer small.
pub(super) const MAX_PARSED_SOURCE_LEN: usize = 4 << 20;

/// The deepest nesting parsed, in levels of brackets or the equivalent in other nesting (see [`nesting::peak_cost`]).
///
/// 65,536 units (four per level) is what the fixed parse stack holds with a factor of two and a half to spare in the
/// worst case measured; see [`PARSE_STACK_BYTES`](crate::analysis::parse_stack::PARSE_STACK_BYTES). Ordinary code nests
/// a few dozen levels. A file over this is reported as too deep instead of parsed.
pub(super) const MAX_NESTING_LEVELS: usize = 16_384;

/// The most bytes a file may make the parser read again by trying a `(` as an arrow function's parameters (see
/// [`nesting::check_bounded`]). Each costs about 32 bytes of memory that stays until the parse ends and 30 ns, so this
/// is 32 MiB and 30 ms. The most measured over the 4,747 TypeScript and JavaScript files of the harness repositories is
/// 85,198; a `(a=(a=...` nest 1,000 levels deep is 2 million.
pub(super) const MAX_SPECULATIVE_WORK: usize = 1 << 20;

/// Everything extracted from one file, before it is wrapped in a `FileAnalysis`.
#[derive(Debug, Default)]
pub(super) struct Extraction {
    pub(super) blocks: Vec<CodeBlock>,
    pub(super) had_parse_errors: bool,
    pub(super) degradation: Option<Degradation>,
    /// The spans of the identifiers spelled like the name asked for; see [`Occurrences`].
    pub(super) occurrences: Vec<std::ops::Range<usize>>,
}

impl Extraction {
    /// The result for a file that could not be analyzed: no data, flagged as having errors and the reason.
    fn degraded(degradation: Degradation) -> Self {
        Self { had_parse_errors: true, degradation: Some(degradation), ..Self::default() }
    }
}

/// Extracts the blocks of `source`: the blocks a search returns, or with `every_declaration` also a block for each
/// named declaration those leave inside another block (see [`TsAnalyzer::every_declaration`](super::TsAnalyzer)).
///
/// A file too long, nested too deeply for the parse stack or too costly to parse is [`Extraction::degraded`] without
/// being parsed, and so is one whose parse or extraction panics. The scan that rejects the nesting and the cost is
/// linear in the length, and the parse runs on a stack of one fixed size, so what a file can cost is bounded by these
/// limits and not by its contents. With `occurrences_of`, the extraction also holds the spans of the identifiers spelled
/// like it (see [`Occurrences`]).
pub(super) fn extract(
    path: &Utf8Path,
    source: &str,
    every_declaration: bool,
    occurrences_of: Option<&str>,
) -> Extraction {
    if source.len() > MAX_PARSED_SOURCE_LEN {
        return Extraction::degraded(Degradation::TooLarge { bytes: source.len(), cap: MAX_PARSED_SOURCE_LEN });
    }
    let syntax = Syntax::TypeScript { jsx: source_type_for(path).is_jsx() };
    if let Err(degradation) = nesting::check_bounded(source, syntax, MAX_NESTING_LEVELS, MAX_SPECULATIVE_WORK) {
        return Extraction::degraded(degradation);
    }
    on_parse_stack(|| parse_and_extract(path, source, every_declaration, occurrences_of))
        .unwrap_or_else(Extraction::degraded)
}

/// Parses and extracts every declaration on the calling thread, for a test that supplies its own stack.
#[cfg(all(test, feature = "lang-rust"))]
pub(super) fn parse_here(path: &Utf8Path, source: &str) {
    drop(parse_and_extract(path, source, true, Some("a")));
}

/// JavaScript files may hold JSX whatever their extension; TypeScript files only in `.tsx`, since `<T>x` is a cast
/// elsewhere.
fn source_type_for(path: &Utf8Path) -> SourceType {
    let source_type = SourceType::from_path(path.as_std_path()).unwrap_or_else(|_| SourceType::ts());
    if source_type.is_javascript() { source_type.with_jsx(true) } else { source_type }
}

fn parse_and_extract(
    path: &Utf8Path,
    source: &str,
    every_declaration: bool,
    occurrences_of: Option<&str>,
) -> Extraction {
    let allocator = Allocator::default();
    // Parentheses carry no meaning here and a `ParenthesizedExpression` node would only add a level to every walk.
    let options = ParseOptions { preserve_parens: false, ..ParseOptions::default() };
    let parsed = Parser::new(&allocator, source, source_type_for(path)).with_options(options).parse();
    // The recovered program is still used below, so record the diagnostics rather than discarding the parse.
    let had_parse_errors = parsed.fatal_error || !parsed.diagnostics.is_empty();

    let mut extractor = Extractor {
        path,
        source,
        shared: Arc::from(source),
        lines: LineIndex::new(source),
        every_declaration,
        out: Extraction::default(),
    };
    for statement in &parsed.program.body {
        extractor.statement(statement, None);
    }
    let occurrences = occurrences_of.map_or_else(Vec::new, |name| {
        let mut found = Occurrences { name, spans: Vec::new() };
        found.visit_program(&parsed.program);
        found.spans.sort_unstable_by_key(|span| (span.start, span.end));
        // `{ a }` in an import or export is both the exported name and the local binding, at one span.
        found.spans.dedup();
        found.spans
    });
    Extraction { had_parse_errors, occurrences, ..extractor.out }
}

/// Collects where an identifier spelled `name` appears in a program: a reference, a binding, a property or member name,
/// a label or a JSX tag or attribute name. Comments, strings, template text and JSX text are not identifiers, so they
/// never count; a `#name` private field is a different name. It is matched by spelling, not resolved, so a local that
/// shadows a declaration counts too.
///
/// The walk recurses once per level of the tree, which the nesting check bounds, on the parse stack the parser used.
struct Occurrences<'n> {
    name: &'n str,
    spans: Vec<std::ops::Range<usize>>,
}

impl Occurrences<'_> {
    fn note(&mut self, span: Span, name: &str) {
        if name == self.name {
            self.spans.push(span.start as usize..span.end as usize);
        }
    }
}

impl<'a> Visit<'a> for Occurrences<'_> {
    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        self.note(it.span, &it.name);
    }

    fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
        self.note(it.span, &it.name);
    }

    fn visit_identifier_name(&mut self, it: &IdentifierName<'a>) {
        self.note(it.span, &it.name);
    }

    fn visit_label_identifier(&mut self, it: &LabelIdentifier<'a>) {
        self.note(it.span, &it.name);
    }

    fn visit_jsx_identifier(&mut self, it: &JSXIdentifier<'a>) {
        self.note(it.span, &it.name);
    }
}

/// Maps byte offsets to 1-based line numbers.
struct LineIndex {
    newlines: Vec<usize>,
}

impl LineIndex {
    fn new(source: &str) -> Self {
        Self { newlines: source.bytes().enumerate().filter(|&(_, byte)| byte == b'\n').map(|(i, _)| i).collect() }
    }

    fn line(&self, offset: u32) -> usize {
        self.newlines.partition_point(|&newline| newline < offset as usize) + 1
    }
}

/// A function's body, and whether it is a block: an arrow function's body can be an expression.
#[derive(Clone, Copy)]
struct Body {
    span: Span,
    is_block: bool,
}

/// A declaration's `symbol_signature` and `signature_span`.
struct Signature {
    text: String,
    head: std::ops::Range<usize>,
}

/// The block a member block belongs to: where it is in the block list, and the context its `parent` field carries.
struct Holder {
    context: ParentContext,
    block: usize,
}

struct Extractor<'s> {
    path: &'s Utf8Path,
    source: &'s str,
    /// The source again, which every block's code is a range of.
    shared: Arc<str>,
    lines: LineIndex,
    /// Extract a block for every named declaration, not only the ones a search returns.
    every_declaration: bool,
    out: Extraction,
}

impl Extractor<'_> {
    fn text(&self, span: Span) -> &str {
        self.source.get(span.start as usize..span.end as usize).unwrap_or_default()
    }

    /// Pushes the blocks of a statement at the top level of the file, or with `holder` at the top level of the namespace
    /// or module it names.
    fn statement(&mut self, statement: &Statement<'_>, holder: Option<&Holder>) {
        let Some(block) = self.block(statement, holder) else { return };
        self.member_blocks(statement, block);
        if self.every_declaration && holder.is_none() {
            self.namespace_blocks(statement, block);
        }
    }

    /// Pushes the blocks of what a top-level namespace or module declares, after its own block at `block`. A namespace
    /// inside it gets a block, and what that one declares is reached through it: each byte of the file is then copied
    /// into a few blocks at most, however deep the namespaces nest.
    fn namespace_blocks(&mut self, statement: &Statement<'_>, block: usize) {
        let Some(body) = namespace_body(statement) else { return };
        let Some(CodeBlock { node_kind, name: Some(name), .. }) = self.out.blocks.get(block) else { return };
        let holder = Holder { context: ParentContext { kind: *node_kind, name: name.clone() }, block };
        for statement in body {
            self.statement(statement, Some(&holder));
        }
    }

    /// The signature of a top-level function: its text up to its body on one line (`function f(a: A): B`), and a head
    /// that starts where the `statement` holding it does, so `export` is inside it.
    fn function_signature(&self, statement: Span, function: &Function<'_>) -> Signature {
        let Some(body) = &function.body else {
            return self.signature(Span::new(function.span.start, function.span.end), statement.start, statement.end);
        };
        let head_end = self.head_end(Body { span: body.span, is_block: true });
        self.signature(Span::new(function.span.start, body.span.start), statement.start, head_end)
    }

    /// Where the head that runs up to `body` ends: at the start of an expression body, past the opening `{` of a block,
    /// or past the closing `}` of a block with nothing in it.
    fn head_end(&self, body: Body) -> u32 {
        if !body.is_block {
            return body.span.start;
        }
        let head_len = block_head_len(self.text(body.span));
        body.span.start + u32::try_from(head_len).unwrap_or(1)
    }

    /// The signature of a member whose head runs from `head_start` to `body`, which is where the head's text ends.
    fn member_signature(&self, head_start: u32, body: Body) -> Signature {
        self.signature(Span::new(head_start, body.span.start), head_start, self.head_end(body))
    }

    /// A signature whose text is that of `text` on one line without a trailing `;`, and whose head is the bytes
    /// `head_start..head_end`.
    fn signature(&self, text: Span, head_start: u32, head_end: u32) -> Signature {
        let text = self
            .text(text)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .trim_end_matches(';')
            .trim_end()
            .to_owned();
        Signature { text, head: head_start as usize..head_end as usize }
    }

    /// Pushes the block of a top-level statement, or of one inside the namespace `holder`, and returns its position in
    /// the block list, or `None` when the statement makes none.
    fn block(&mut self, statement: &Statement<'_>, holder: Option<&Holder>) -> Option<usize> {
        let namespace = || (self.every_declaration && is_namespace(statement)).then_some(SymbolKind::Other);
        let node_kind = statement_kind(statement).or_else(namespace)?;
        if matches!(statement, Statement::ImportDeclaration(_)) {
            return None;
        }
        let signature = match (node_kind, statement_function(statement)) {
            (SymbolKind::Function, Some(function)) => Some(self.function_signature(statement.span(), function)),
            _ => None,
        };
        self.push_block(statement.span(), node_kind, statement_name(statement), signature, holder)
    }

    /// Pushes a block over `span` and returns its position in the block list, unless it holds nothing but whitespace.
    fn push_block(
        &mut self,
        span: Span,
        node_kind: SymbolKind,
        name: Option<String>,
        signature: Option<Signature>,
        parent: Option<&Holder>,
    ) -> Option<usize> {
        let code = self.text(span);
        if code.trim().is_empty() {
            return None;
        }
        let block = CodeBlock {
            file: self.path.to_owned(),
            line_start: self.lines.line(span.start),
            line_end: self.lines.line(span.end),
            node_kind,
            span: span.start as usize..span.end as usize,
            parent_index: parent.map(|holder| holder.block),
            name,
            code: BlockCode::new(Arc::clone(&self.shared), span.start as usize..span.end as usize).unwrap_or_default(),
            symbol_signature: signature.as_ref().map(|signature| signature.text.clone()),
            signature_span: signature.map(|signature| signature.head),
            where_start: None,
            matched_lines: Vec::new(),
            parent: parent.map(|holder| holder.context.clone()),
        };
        self.out.blocks.push(block);
        Some(self.out.blocks.len() - 1)
    }

    /// Pushes a block for each long member of the named class or object literal that a top-level or exported statement
    /// holds, after the statement's own block, which is at `block` in the block list. An anonymous class has no name to
    /// give its members as a parent, so it gets none. With every declaration, a class expression bound to a name
    /// (`const Store = class { ... }`) gives its members that name as a parent, as an object literal does.
    fn member_blocks(&mut self, statement: &Statement<'_>, block: usize) {
        if let Some(class) = statement_class(statement)
            && let Some(id) = &class.id
        {
            let context = ParentContext { kind: SymbolKind::Class, name: id.name.as_str().to_owned() };
            self.class_member_blocks(class, &Holder { context, block });
        }
        for (context, value) in Self::statement_values(statement) {
            let parent = Holder { context, block };
            if let Some(object) = object_literal(value) {
                self.object_member_blocks(object, &parent);
            } else if let Expression::ClassExpression(class) = value
                && self.every_declaration
            {
                self.class_member_blocks(class, &parent);
            }
        }
    }

    fn object_member_blocks(&mut self, object: &ObjectExpression<'_>, parent: &Holder) {
        for property in &object.properties {
            match property {
                ObjectPropertyKind::ObjectProperty(property) => self.object_property_block(property, parent),
                ObjectPropertyKind::MethodProperty(method) => self.object_method_block(method, parent),
                ObjectPropertyKind::SpreadProperty(_) => {}
            }
        }
    }

    /// The values a top-level or exported statement binds to a name, each with the parent its members get: the
    /// declarator's name for `const api = { ... }`, `default` for `export default { ... }`.
    fn statement_values<'a, 'b>(statement: &'b Statement<'a>) -> Vec<(ParentContext, &'b Expression<'a>)> {
        let declaration = match statement {
            Statement::VariableDeclaration(declaration) => Some(&**declaration),
            Statement::ExportDeclaration(export) => match &export.declaration {
                Declaration::VariableDeclaration(declaration) => Some(&**declaration),
                _ => None,
            },
            _ => None,
        };
        if let Some(declaration) = declaration {
            return declaration
                .declarations
                .iter()
                .filter_map(|declarator| {
                    let BindingPattern::BindingIdentifier(id) = &declarator.id else { return None };
                    let parent = ParentContext { kind: SymbolKind::Variable, name: id.name.as_str().to_owned() };
                    Some((parent, declarator.init.as_ref()?))
                })
                .collect();
        }
        let Statement::ExportDefaultDeclaration(export) = statement else { return Vec::new() };
        let Some(value) = export.declaration.as_expression() else { return Vec::new() };
        let parent = ParentContext { kind: SymbolKind::Other, name: "default".to_owned() };
        vec![(parent, value)]
    }

    /// A method, constructor or function-valued property of a class, and with every declaration any other named member
    /// but a static block or an index signature.
    fn class_member_blocks(&mut self, class: &Class<'_>, parent: &Holder) {
        for element in &class.body.body {
            match element {
                ClassElement::MethodDefinition(method) => self.method_block(method, parent),
                ClassElement::PropertyDefinition(property) => self.property_block(property, parent),
                ClassElement::AccessorProperty(property) => self.accessor_block(property, parent),
                ClassElement::StaticBlock(_) | ClassElement::TSIndexSignature(_) => {}
            }
        }
    }

    /// A method with a body: `async f(a: A): B { ... }`. Getters and setters are methods; a signature without a body
    /// (an overload or an abstract method) is one only with every declaration.
    fn method_block(&mut self, method: &MethodDefinition<'_>, parent: &Holder) {
        let node_kind = match method.kind {
            MethodDefinitionKind::Constructor => SymbolKind::Constructor,
            MethodDefinitionKind::Method | MethodDefinitionKind::Get | MethodDefinitionKind::Set => SymbolKind::Method,
        };
        let head_start = method.decorators.last().map_or(method.span.start, |d| d.span.end);
        let signature = match &method.value.body {
            Some(body) => self.member_signature(head_start, Body { span: body.span, is_block: true }),
            None if self.every_declaration => {
                self.signature(Span::new(head_start, method.span.end), head_start, method.span.end)
            }
            None => return,
        };
        self.member_block(method.span, node_kind, key_name(&method.key), signature, parent);
    }

    /// A property holding an arrow or function expression: `handle = async (req) => { ... }`. Any other value is data,
    /// which the class block shows well enough, so it gets a block only with every declaration.
    fn property_block(&mut self, property: &PropertyDefinition<'_>, parent: &Holder) {
        let head_start = property.decorators.last().map_or(property.span.start, |d| d.span.end);
        let signature = match property.value.as_ref().and_then(function_body) {
            Some(body) => self.member_signature(head_start, body),
            None if self.every_declaration => self.data_signature(head_start, property.value.as_ref(), property.span),
            None => return,
        };
        self.member_block(property.span, SymbolKind::Property, key_name(&property.key), signature, parent);
    }

    /// An auto-accessor (`accessor count = 0`), which gets a block only with every declaration.
    fn accessor_block(&mut self, property: &AccessorProperty<'_>, parent: &Holder) {
        if !self.every_declaration {
            return;
        }
        let head_start = property.decorators.last().map_or(property.span.start, |d| d.span.end);
        let signature = self.data_signature(head_start, property.value.as_ref(), property.span);
        self.member_block(property.span, SymbolKind::Property, key_name(&property.key), signature, parent);
    }

    /// The signature of a member holding data: its text up to the value (`private total: number`), or all of it
    /// without a value.
    fn data_signature(&self, head_start: u32, value: Option<&Expression<'_>>, span: Span) -> Signature {
        let end = value.map_or(span.end, |value| value.span().start);
        let Signature { text, head } = self.signature(Span::new(head_start, end), head_start, end);
        Signature { text: text.trim_end_matches('=').trim_end().to_owned(), head }
    }

    /// An object property that holds an arrow or function expression (`f: () => { ... }`). Any other value is data,
    /// which the object's block shows well enough.
    fn object_property_block(&mut self, property: &ObjectProperty<'_>, parent: &Holder) {
        let Some(body) = function_body(&property.value) else { return };
        let signature = self.member_signature(property.span.start, body);
        self.member_block(property.span, SymbolKind::Property, key_name(&property.key), signature, parent);
    }

    /// An object method with a body (`async f() { ... }`), getter or setter.
    fn object_method_block(&mut self, method: &ObjectMethodProperty<'_>, parent: &Holder) {
        let Some(body) = &method.value.body else { return };
        let signature = self.member_signature(method.span.start, Body { span: body.span, is_block: true });
        self.member_block(method.span, SymbolKind::Method, key_name(&method.key), signature, parent);
    }

    fn member_block(
        &mut self,
        span: Span,
        node_kind: SymbolKind,
        name: Option<Cow<'_, str>>,
        signature: Signature,
        parent: &Holder,
    ) {
        let lines = self.lines.line(span.end) - self.lines.line(span.start) + 1;
        if self.every_declaration || lines >= MIN_MEMBER_LINES {
            self.push_block(span, node_kind, name.map(Cow::into_owned), Some(signature), Some(parent));
        }
    }
}

/// The kind of block a top-level statement makes, or `None` when it is not one.
fn statement_kind(statement: &Statement<'_>) -> Option<SymbolKind> {
    match statement {
        Statement::FunctionDeclaration(_) => Some(SymbolKind::Function),
        Statement::ClassDeclaration(_) => Some(SymbolKind::Class),
        Statement::TSInterfaceDeclaration(_) => Some(SymbolKind::Interface),
        Statement::TSTypeAliasDeclaration(_) => Some(SymbolKind::TypeAlias),
        Statement::TSEnumDeclaration(_) => Some(SymbolKind::Enum),
        Statement::VariableDeclaration(_) => Some(SymbolKind::Variable),
        Statement::ExportDeclaration(export) => {
            Some(declaration_kind(&export.declaration).unwrap_or(SymbolKind::Other))
        }
        Statement::ExportDefaultDeclaration(export) => Some(match &export.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(_) => SymbolKind::Function,
            ExportDefaultDeclarationKind::ClassDeclaration(_) => SymbolKind::Class,
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => SymbolKind::Interface,
            _ => SymbolKind::Other,
        }),
        Statement::ImportDeclaration(_)
        | Statement::ExportNamedDeclaration(_)
        | Statement::ExportFromDeclaration(_)
        | Statement::ExportAllDeclaration(_) => Some(SymbolKind::Other),
        _ => None,
    }
}

/// The identifier a top-level statement declares: a function's, class's, interface's, type alias's, enum's, namespace's
/// or variable's, through `export` or `export default`. `None` when it declares none, as for a re-export, an anonymous
/// default export or a destructuring declaration. A declaration of several variables is named for the first one that
/// binds a plain identifier.
fn statement_name(statement: &Statement<'_>) -> Option<String> {
    match statement {
        Statement::FunctionDeclaration(function) => binding_name(function.id.as_ref()),
        Statement::ClassDeclaration(class) => binding_name(class.id.as_ref()),
        Statement::TSInterfaceDeclaration(declaration) => binding_name(Some(&declaration.id)),
        Statement::TSTypeAliasDeclaration(declaration) => binding_name(Some(&declaration.id)),
        Statement::TSEnumDeclaration(declaration) => binding_name(Some(&declaration.id)),
        Statement::TSNamespaceDeclaration(declaration) => binding_name(Some(&declaration.id)),
        Statement::TSExternalModuleDeclaration(declaration) => declaration.id.value.as_str().map(str::to_owned),
        Statement::VariableDeclaration(declaration) => variable_name(declaration),
        Statement::ExportDeclaration(export) => declaration_name(&export.declaration),
        Statement::ExportDefaultDeclaration(export) => match &export.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(function) => binding_name(function.id.as_ref()),
            ExportDefaultDeclarationKind::ClassDeclaration(class) => binding_name(class.id.as_ref()),
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(declaration) => binding_name(Some(&declaration.id)),
            _ => None,
        },
        _ => None,
    }
}

fn declaration_name(declaration: &Declaration<'_>) -> Option<String> {
    match declaration {
        Declaration::FunctionDeclaration(function) => binding_name(function.id.as_ref()),
        Declaration::ClassDeclaration(class) => binding_name(class.id.as_ref()),
        Declaration::TSInterfaceDeclaration(declaration) => binding_name(Some(&declaration.id)),
        Declaration::TSTypeAliasDeclaration(declaration) => binding_name(Some(&declaration.id)),
        Declaration::TSEnumDeclaration(declaration) => binding_name(Some(&declaration.id)),
        Declaration::VariableDeclaration(declaration) => variable_name(declaration),
        Declaration::TSNamespaceDeclaration(declaration) => binding_name(Some(&declaration.id)),
        Declaration::TSImportEqualsDeclaration(declaration) => binding_name(Some(&declaration.id)),
        Declaration::TSExternalModuleDeclaration(declaration) => declaration.id.value.as_str().map(str::to_owned),
        Declaration::TSGlobalDeclaration(_) => None,
    }
}

/// The name a property key gives its member: an identifier, a private name without its `#`, or a literal. A computed
/// key, and a literal name that is not valid UTF-8 (a lone surrogate), give none.
fn key_name<'a>(key: &PropertyKey<'a>) -> Option<Cow<'a, str>> {
    key.name().and_then(StaticPropertyName::into_cow_str)
}

fn binding_name(id: Option<&BindingIdentifier<'_>>) -> Option<String> {
    id.map(|id| id.name.as_str().to_owned())
}

fn variable_name(declaration: &VariableDeclaration<'_>) -> Option<String> {
    declaration
        .declarations
        .iter()
        .find_map(|declarator| declarator.id.get_identifier_name())
        .map(|name| name.as_str().to_owned())
}

fn declaration_kind(decl: &Declaration<'_>) -> Option<SymbolKind> {
    match decl {
        Declaration::FunctionDeclaration(_) => Some(SymbolKind::Function),
        Declaration::ClassDeclaration(_) => Some(SymbolKind::Class),
        Declaration::TSInterfaceDeclaration(_) => Some(SymbolKind::Interface),
        Declaration::TSTypeAliasDeclaration(_) => Some(SymbolKind::TypeAlias),
        Declaration::TSEnumDeclaration(_) => Some(SymbolKind::Enum),
        Declaration::VariableDeclaration(_) => Some(SymbolKind::Variable),
        Declaration::TSExternalModuleDeclaration(_)
        | Declaration::TSNamespaceDeclaration(_)
        | Declaration::TSGlobalDeclaration(_)
        | Declaration::TSImportEqualsDeclaration(_) => None,
    }
}

/// The body of an arrow function or function expression; `None` for any other expression and for a function without a
/// body.
fn function_body(expression: &Expression<'_>) -> Option<Body> {
    match expression {
        Expression::ArrowFunctionExpression(arrow) => {
            Some(Body { span: arrow.body.span(), is_block: matches!(arrow.body, ArrowFunctionBody::FunctionBody(_)) })
        }
        Expression::FunctionExpression(function) => {
            function.body.as_ref().map(|body| Body { span: body.span, is_block: true })
        }
        _ => None,
    }
}

/// The object literal an expression is, looking through parentheses, `as`, `satisfies` and `!`.
fn object_literal<'a, 'b>(expression: &'b Expression<'a>) -> Option<&'b ObjectExpression<'a>> {
    match expression {
        Expression::ObjectExpression(object) => Some(object),
        Expression::ParenthesizedExpression(inner) => object_literal(&inner.expression),
        Expression::TSAsExpression(inner) => object_literal(&inner.expression),
        Expression::TSSatisfiesExpression(inner) => object_literal(&inner.expression),
        Expression::TSNonNullExpression(inner) => object_literal(&inner.expression),
        _ => None,
    }
}

/// Whether a statement declares a namespace or a module with a name, which makes a block only with every declaration
/// unless it is exported.
fn is_namespace(statement: &Statement<'_>) -> bool {
    matches!(statement, Statement::TSNamespaceDeclaration(_) | Statement::TSExternalModuleDeclaration(_))
}

/// The statements of the namespace or module a statement declares, directly or through `export`, with a dotted name's
/// inner namespaces looked through (`namespace a.b { ... }`). `None` for one without a body.
fn namespace_body<'a, 'b>(statement: &'b Statement<'a>) -> Option<&'b [Statement<'a>]> {
    let mut namespace = match statement {
        Statement::TSNamespaceDeclaration(namespace) => namespace,
        Statement::TSExternalModuleDeclaration(module) => return module.body.as_ref().map(|body| body.body.as_slice()),
        Statement::ExportDeclaration(export) => match &export.declaration {
            Declaration::TSNamespaceDeclaration(namespace) => namespace,
            Declaration::TSExternalModuleDeclaration(module) => {
                return module.body.as_ref().map(|body| body.body.as_slice());
            }
            _ => return None,
        },
        _ => return None,
    };
    loop {
        match &namespace.body {
            TSNamespaceDeclarationBody::TSNamespaceDeclaration(inner) => namespace = inner,
            TSNamespaceDeclarationBody::TSModuleBlock(block) => return Some(block.body.as_slice()),
        }
    }
}

/// The class a statement declares, directly or through `export` or `export default`.
fn statement_class<'a, 'b>(statement: &'b Statement<'a>) -> Option<&'b Class<'a>> {
    match statement {
        Statement::ClassDeclaration(class) => Some(class),
        Statement::ExportDeclaration(export) => match &export.declaration {
            Declaration::ClassDeclaration(class) => Some(class),
            _ => None,
        },
        Statement::ExportDefaultDeclaration(export) => match &export.declaration {
            ExportDefaultDeclarationKind::ClassDeclaration(class) => Some(class),
            _ => None,
        },
        _ => None,
    }
}

/// The function a statement declares, directly or through `export`.
fn statement_function<'a, 'b>(statement: &'b Statement<'a>) -> Option<&'b Function<'a>> {
    match statement {
        Statement::FunctionDeclaration(function) => Some(function),
        Statement::ExportDeclaration(export) => match &export.declaration {
            Declaration::FunctionDeclaration(function) => Some(function),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[test]
    fn a_parenthesized_default_export_has_no_function_block() {
        let extraction = extract(Utf8Path::new("a.ts"), "export default (function g() {});\n", false, None);
        assert!(!extraction.had_parse_errors);
        let blocks: Vec<_> = extraction.blocks.iter().map(|b| (b.line_start, b.line_end, b.node_kind)).collect();
        assert_eq!(blocks, [(1, 1, SymbolKind::Other)]);
    }

    #[test]
    fn line_numbers_are_one_based_and_count_preceding_newlines() {
        let index = LineIndex::new("a\nbb\n\nc");
        assert_eq!([0, 1, 2, 4, 5, 6].map(|offset| index.line(offset)), [1, 1, 2, 2, 3, 4]);
    }

    #[rstest]
    #[case("a.ts", true, false)]
    #[case("a.tsx", true, true)]
    #[case("a.mts", true, false)]
    #[case("a.js", false, true)]
    #[case("a.cjs", false, true)]
    #[case("a.unknown", true, false)]
    fn source_types_follow_the_extension(#[case] path: &str, #[case] typescript: bool, #[case] jsx: bool) {
        let source_type = source_type_for(Utf8Path::new(path));
        assert_eq!((source_type.is_typescript(), source_type.is_jsx()), (typescript, jsx));
    }
}
