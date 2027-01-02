//! The TypeScript and JavaScript analyzer.

mod parse;

use std::sync::Arc;

use camino::Utf8Path;

use super::file_analysis::FileAnalysis;
use super::lang::{Language, LanguageAnalyzer};
use crate::error::Result;

const LANGUAGES: [Language; 2] = [Language::TypeScript, Language::JavaScript];

/// Analyzes TypeScript and JavaScript files with OXC.
///
/// It is stateless: every call parses its own source and returns owned data.
///
/// # Examples
///
/// ```
/// use camino::Utf8Path;
/// use monokl::analysis::LanguageAnalyzer;
/// use monokl::analysis::ts::TsAnalyzer;
///
/// let analyzer = TsAnalyzer::new();
/// assert!(analyzer.supports(Utf8Path::new("src/app.tsx")));
/// assert!(!analyzer.supports(Utf8Path::new("types/global.d.ts")));
/// ```
#[derive(Clone, Debug, Default)]
pub struct TsAnalyzer {
    every_declaration: bool,
    occurrences_of: Option<Arc<str>>,
}

impl TsAnalyzer {
    /// Creates an analyzer that extracts the blocks a search returns: top-level declarations, and the members of a
    /// top-level class or object literal that span three lines or more.
    ///
    /// # Examples
    ///
    /// ```
    /// use monokl::analysis::ts::TsAnalyzer;
    ///
    /// let _analyzer = TsAnalyzer::new();
    /// ```
    #[must_use]
    pub const fn new() -> Self {
        Self { every_declaration: false, occurrences_of: None }
    }

    /// Creates an analyzer that also extracts a block for each named declaration those blocks hold, for a listing of
    /// what a file declares: every named class member (a method or property of any length, a method without a body, an
    /// auto-accessor), every function-valued member of an object literal, the members of a class expression bound to a
    /// name, and what a top-level namespace or module declares, with the members of its classes. A namespace inside
    /// another gets a block and what it declares does not. A declaration inside a function body is not listed.
    ///
    /// # Examples
    ///
    /// ```
    /// use camino::Utf8Path;
    /// use monokl::analysis::LanguageAnalyzer;
    /// use monokl::analysis::ts::TsAnalyzer;
    ///
    /// let source = "class Cart {\n  get size() { return 0; }\n}\n".to_owned();
    /// let names = |analyzer: TsAnalyzer| -> monokl::error::Result<Vec<Option<String>>> {
    ///     let analysis = analyzer.analyze(Utf8Path::new("cart.ts"), source.clone())?;
    ///     Ok(analysis.blocks.iter().map(|block| block.name.clone()).collect())
    /// };
    /// assert_eq!(names(TsAnalyzer::new())?, [Some("Cart".to_owned())]);
    /// assert_eq!(names(TsAnalyzer::every_declaration())?, [Some("Cart".to_owned()), Some("size".to_owned())]);
    /// # Ok::<(), monokl::error::MonoklError>(())
    /// ```
    #[must_use]
    pub const fn every_declaration() -> Self {
        Self { every_declaration: true, occurrences_of: None }
    }

    /// This analyzer, also recording in [`FileAnalysis::occurrences`] where `name` is used as an identifier: a
    /// reference, a binding, a property or member name, a label, a JSX tag or attribute name; never a comment, a string,
    /// template text or JSX text. It is matched by spelling, not resolved, so a local that shadows a declaration counts
    /// too.
    ///
    /// # Examples
    ///
    /// ```
    /// use camino::Utf8Path;
    /// use monokl::analysis::LanguageAnalyzer;
    /// use monokl::analysis::ts::TsAnalyzer;
    ///
    /// let source = "// total\nconst total = 'total';\n".to_owned();
    /// let analysis = TsAnalyzer::new().with_occurrences_of("total").analyze(Utf8Path::new("a.ts"), source)?;
    /// assert_eq!(analysis.occurrences, [15..20]);
    /// # Ok::<(), monokl::error::MonoklError>(())
    /// ```
    #[must_use]
    pub fn with_occurrences_of(self, name: &str) -> Self {
        Self { occurrences_of: Some(Arc::from(name)), ..self }
    }
}

impl LanguageAnalyzer for TsAnalyzer {
    fn languages(&self) -> &[Language] {
        &LANGUAGES
    }

    fn supports(&self, path: &Utf8Path) -> bool {
        Language::of(path).is_some_and(|language| LANGUAGES.contains(&language))
    }

    fn analyze(&self, path: &Utf8Path, source: String) -> Result<Arc<FileAnalysis>> {
        let parse::Extraction { blocks, had_parse_errors, degradation, occurrences } =
            parse::extract(path, &source, self.every_declaration, self.occurrences_of.as_deref());
        Ok(Arc::new(FileAnalysis { had_parse_errors, degradation, blocks, test_blocks: Vec::new(), occurrences }))
    }
}

/// Parses and extracts `source` on the calling thread, skipping the cap, for a soundness test that sets its own stack.
#[cfg(all(test, feature = "lang-rust"))]
pub(crate) fn parse_on_stack(path: &Utf8Path, source: &str) {
    parse::parse_here(path, source);
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::analysis::{Degradation, nesting};
    use crate::types::SymbolKind;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/small-ts");

    fn analyze_source(path: &str, text: &str) -> Arc<FileAnalysis> {
        TsAnalyzer::new().analyze(Utf8Path::new(path), text.to_owned()).unwrap()
    }

    fn fixture(relative: &str) -> String {
        std::fs::read_to_string(format!("{FIXTURES}/{relative}")).unwrap()
    }

    fn analyze_fixture(relative: &str) -> Arc<FileAnalysis> {
        analyze_source(&format!("src/{relative}"), &fixture(&format!("src/{relative}")))
    }

    fn blocks(analysis: &FileAnalysis) -> Vec<(usize, usize, SymbolKind, Option<&str>)> {
        analysis.blocks.iter().map(|b| (b.line_start, b.line_end, b.node_kind, b.symbol_signature.as_deref())).collect()
    }

    /// Every block as `(line_start, kind, signature)`.
    fn outline(analysis: &FileAnalysis) -> Vec<(usize, SymbolKind, Option<&str>)> {
        analysis.blocks.iter().map(|b| (b.line_start, b.node_kind, b.symbol_signature.as_deref())).collect()
    }

    #[rstest]
    #[case("a.ts", true)]
    #[case("a.tsx", true)]
    #[case("a.js", true)]
    #[case("a.jsx", true)]
    #[case("a.mts", true)]
    #[case("a.cts", true)]
    #[case("a.mjs", true)]
    #[case("a.cjs", true)]
    #[case("src/deep/dir/a.ts", true)]
    #[case("types.d.ts", false)]
    #[case("types.d.mts", false)]
    #[case("types.d.cts", false)]
    #[case("src/types/global.d.ts", false)]
    #[case("a.rs", false)]
    #[case("a.json", false)]
    #[case("Makefile", false)]
    fn supports_follows_the_extension_rules(#[case] path: &str, #[case] expected: bool) {
        let analyzer = TsAnalyzer::new();
        let path = Utf8Path::new(path);
        assert_eq!(analyzer.supports(path), expected);
    }

    #[test]
    fn it_reports_its_language() {
        assert_eq!(TsAnalyzer::new().languages(), [Language::TypeScript, Language::JavaScript]);
    }

    #[test]
    fn the_index_fixture_yields_one_block_per_re_export() {
        let analysis = analyze_fixture("index.ts");
        assert!(!analysis.had_parse_errors);
        assert!(analysis.blocks.iter().all(|b| b.file == "src/index.ts"));
        assert_eq!(blocks(&analysis), (1..=5).map(|n| (n, n, SymbolKind::Other, None)).collect::<Vec<_>>());
        assert_eq!(analysis.blocks[0].code, "export { Button } from './components/Button';");
    }

    #[test]
    fn the_button_fixture_has_a_component_and_a_default_export() {
        let analysis = analyze_fixture("components/Button.tsx");
        assert!(!analysis.had_parse_errors);
        let signature = "function Button({ label, price, onClick, disabled }: ButtonProps)";
        assert_eq!(
            blocks(&analysis),
            [
                (4, 9, SymbolKind::Interface, None),
                (11, 18, SymbolKind::Function, Some(signature)),
                (20, 20, SymbolKind::Other, None),
            ]
        );
        assert_eq!(analysis.blocks[2].code, "export default Button;");
    }

    #[test]
    fn the_use_cart_fixture_has_an_interface_and_a_function() {
        let analysis = analyze_fixture("hooks/useCart.ts");
        assert!(!analysis.had_parse_errors);
        assert_eq!(
            blocks(&analysis),
            [(5, 9, SymbolKind::Interface, None), (11, 25, SymbolKind::Function, Some("function useCart()"))]
        );
    }

    #[test]
    fn the_format_fixture_has_two_functions() {
        let analysis = analyze_fixture("utils/format.ts");
        let currency = "function formatCurrency(amount: number, currency: string = 'USD'): string";
        let truncate = "function truncateString(str: string, maxLength: number): string";
        assert_eq!(
            blocks(&analysis),
            [(1, 3, SymbolKind::Function, Some(currency)), (5, 8, SymbolKind::Function, Some(truncate))]
        );
    }

    #[test]
    fn the_validation_fixture_has_an_interface_a_function_and_a_type_alias() {
        let analysis = analyze_fixture("utils/validation.ts");
        let signature = "function validatePrice(price: number): ValidationResult";
        assert_eq!(
            blocks(&analysis),
            [
                (3, 6, SymbolKind::Interface, None),
                (8, 12, SymbolKind::Function, Some(signature)),
                (14, 14, SymbolKind::TypeAlias, None),
            ]
        );
        assert_eq!(analysis.blocks[2].code, "export type PriceValidator = (price: number) => ValidationResult;");
    }

    #[test]
    fn declarations_other_than_functions_get_their_kind() {
        let text = "\
const a = 1, b = () => 2;
class Plain {}
export class Shown {}
enum Mode { On }
export enum Open { Yes }
export const [first] = [1];
export default class Named {}
";
        let analysis = analyze_source("kinds.ts", text);
        assert!(!analysis.had_parse_errors);
        assert_eq!(
            outline(&analysis),
            [
                (1, SymbolKind::Variable, None),
                (2, SymbolKind::Class, None),
                (3, SymbolKind::Class, None),
                (4, SymbolKind::Enum, None),
                (5, SymbolKind::Enum, None),
                (6, SymbolKind::Variable, None),
                (7, SymbolKind::Class, None),
            ]
        );
    }

    #[test]
    fn every_top_level_declaration_kind_yields_a_block() {
        let text = "\
function f(a: number): string {
  return String(a);
}
class C {
  m() {}
}
interface I {
  x: number;
}
type T = string;
enum E {
  A,
}
const v = 1;
export function g() {}
export default function h() {}
export { v };
export const y = 1;
";
        let analysis = analyze_source("kinds.ts", text);
        assert!(!analysis.had_parse_errors);
        assert_eq!(
            blocks(&analysis),
            [
                (1, 3, SymbolKind::Function, Some("function f(a: number): string")),
                (4, 6, SymbolKind::Class, None),
                (7, 9, SymbolKind::Interface, None),
                (10, 10, SymbolKind::TypeAlias, None),
                (11, 13, SymbolKind::Enum, None),
                (14, 14, SymbolKind::Variable, None),
                (15, 15, SymbolKind::Function, Some("function g()")),
                (16, 16, SymbolKind::Function, None),
                (17, 17, SymbolKind::Other, None),
                (18, 18, SymbolKind::Variable, None),
            ]
        );
    }

    #[rstest]
    #[case::function("export default function X() {}\n", SymbolKind::Function)]
    #[case::async_function("export default async function X() {}\n", SymbolKind::Function)]
    #[case::anonymous_function("export default function () {}\n", SymbolKind::Function)]
    #[case::class("export default class X {}\n", SymbolKind::Class)]
    #[case::anonymous_class("export default class {}\n", SymbolKind::Class)]
    #[case::interface("export default interface X {}\n", SymbolKind::Interface)]
    #[case::arrow("export default () => {};\n", SymbolKind::Other)]
    #[case::identifier("export default X;\n", SymbolKind::Other)]
    #[case::renamed_specifier("const x = 1;\nexport { x as default };\n", SymbolKind::Other)]
    #[case::plain_function("export function X() {}\n", SymbolKind::Function)]
    fn a_default_export_block_has_the_kind_of_what_it_declares(#[case] source: &str, #[case] kind: SymbolKind) {
        let analysis = analyze_source("kind.ts", source);
        assert_eq!(analysis.blocks.last().map(|b| b.node_kind), Some(kind));
    }

    #[test]
    fn an_anonymous_default_function_has_a_block_without_a_signature() {
        let analysis = analyze_source("anon.ts", "export default function () {}\n");
        assert_eq!(blocks(&analysis), [(1, 1, SymbolKind::Function, None)]);
    }

    type MemberBlock<'a> = (usize, usize, SymbolKind, Option<&'a str>, Option<(SymbolKind, &'a str)>);

    /// Every block as `(line_start, line_end, kind, signature, parent)`.
    fn blocks_with_parents(analysis: &FileAnalysis) -> Vec<MemberBlock<'_>> {
        analysis
            .blocks
            .iter()
            .map(|b| {
                let parent = b.parent.as_ref().map(|p| (p.kind, p.name.as_str()));
                (b.line_start, b.line_end, b.node_kind, b.symbol_signature.as_deref(), parent)
            })
            .collect()
    }

    const CLASS_WITH_MEMBERS: &str = "\
export class Foo {
  readonly id = 1;
  constructor(private readonly deps: Deps) {
    this.deps = deps;
  }
  async fetch(id: string): Promise<User> {
    return this.deps.get(id);
  }
  short() { return 1; }
  static create(): Foo {
    return new Foo(deps);
  }
  handle = async (req: Req) => {
    return req;
  };
  plain = function () {
    return 1;
  };
  get name(): string {
    return 'x';
  }
  two() {
  }
  counter = 0;
  alias = (a: number) => a + 1;
}
";

    #[test]
    fn a_class_yields_a_block_for_each_long_method_constructor_and_function_valued_property() {
        let analysis = analyze_source("members.ts", CLASS_WITH_MEMBERS);
        assert!(!analysis.had_parse_errors);
        let foo = Some((SymbolKind::Class, "Foo"));
        assert_eq!(
            blocks_with_parents(&analysis),
            [
                (1, 26, SymbolKind::Class, None, None),
                (3, 5, SymbolKind::Constructor, Some("constructor(private readonly deps: Deps)"), foo),
                (6, 8, SymbolKind::Method, Some("async fetch(id: string): Promise<User>"), foo),
                (10, 12, SymbolKind::Method, Some("static create(): Foo"), foo),
                (13, 15, SymbolKind::Property, Some("handle = async (req: Req) =>"), foo),
                (16, 18, SymbolKind::Property, Some("plain = function ()"), foo),
                (19, 21, SymbolKind::Method, Some("get name(): string"), foo),
            ]
        );
    }

    #[test]
    fn a_member_block_holds_exactly_the_member_text() {
        let analysis = analyze_source("members.ts", CLASS_WITH_MEMBERS);
        let codes: Vec<&str> = analysis.blocks.iter().skip(1).take(2).map(|b| b.code.as_str()).collect();
        assert_eq!(
            codes,
            [
                "constructor(private readonly deps: Deps) {\n    this.deps = deps;\n  }",
                "async fetch(id: string): Promise<User> {\n    return this.deps.get(id);\n  }"
            ]
        );
    }

    const OBJECTS: &str = "\
// \u{e9}\u{1f980}
export function first() {
  return 1;
}
const api = {
  async load(id) {
    return id;
  },
  save: (a) => {
    return a;
  },
  data: 1,
};
export default {
  run() {
    return 1;
  },
};
";

    #[test]
    fn a_block_span_slices_the_source_to_its_code() {
        for (name, source) in [("class.ts", CLASS_WITH_MEMBERS), ("objects.ts", OBJECTS)] {
            let analysis = analyze_source(name, source);
            assert!(analysis.blocks.len() > 1);
            for block in &analysis.blocks {
                assert_eq!(&source[block.span.clone()], block.code);
            }
        }
    }

    #[test]
    fn a_block_span_counts_bytes_not_characters() {
        let analysis = analyze_source("objects.ts", OBJECTS);
        assert_eq!(analysis.blocks[0].span.start, 10);
        assert_eq!(&OBJECTS[10..16], "export");
    }

    const HEADS: &str = "\
export async function load(
  a: A,
): Promise<B> {
  return a;
}

export function stub(): void;

declare function native(): void;

function noop() {}

function idle() {
}

function note() { /* later */ }

class Foo {
  @Dec() static async run(a: A) {
    return a;
  }

  @Dec2()
  handle = async (req: Req) => {
    return req;
  };

  load = () => needle(
    1,
  );

  get name(): string {
    return 'x';
  }
}

export const api = {
  save: function (a: A) {
    return a;
  },
  find(b: B) {
    return b;
  },
};
";

    /// The source each block's head covers, with the block's name.
    fn heads<'a>(source: &'a str, analysis: &'a FileAnalysis) -> Vec<(Option<&'a str>, Option<&'a str>)> {
        analysis
            .blocks
            .iter()
            .map(|b| (b.name.as_deref(), b.signature_span.clone().map(|head| &source[head])))
            .collect()
    }

    #[test]
    fn a_signature_span_covers_the_head_through_the_opening_brace_of_a_block_body() {
        let analysis = analyze_source("heads.ts", HEADS);
        assert_eq!(
            heads(HEADS, &analysis),
            [
                (Some("load"), Some("export async function load(\n  a: A,\n): Promise<B> {")),
                (Some("stub"), Some("export function stub(): void;")),
                (Some("native"), Some("declare function native(): void;")),
                // An empty block adds nothing to the head, and one with a comment in it does.
                (Some("noop"), Some("function noop() {}")),
                (Some("idle"), Some("function idle() {\n}")),
                (Some("note"), Some("function note() {")),
                (Some("Foo"), None),
                // The decorator is not part of the head, and the space after it is.
                (Some("run"), Some(" static async run(a: A) {")),
                // The head stops at an expression body, which is not a declaration's head.
                (Some("handle"), Some("\n  handle = async (req: Req) => {")),
                (Some("load"), Some("load = () => ")),
                (Some("name"), Some("get name(): string {")),
                (Some("api"), None),
                (Some("save"), Some("save: function (a: A) {")),
                (Some("find"), Some("find(b: B) {")),
            ]
        );
    }

    #[test]
    fn a_signature_span_is_some_exactly_when_the_signature_is_and_lies_within_the_block() {
        for (name, source) in [("heads.ts", HEADS), ("class.ts", CLASS_WITH_MEMBERS), ("objects.ts", OBJECTS)] {
            let analysis = analyze_source(name, source);
            assert!(!analysis.blocks.is_empty());
            for block in &analysis.blocks {
                assert_eq!(block.signature_span.is_some(), block.symbol_signature.is_some(), "{name} {:?}", block.name);
                let Some(head) = &block.signature_span else { continue };
                assert!(block.span.start <= head.start && head.end <= block.span.end, "{name} {:?}", block.name);
                // The signature is the head's text on one line, leaving out what the head holds before its keyword.
                let collapsed = source[head.clone()].split_whitespace().collect::<Vec<_>>().join(" ");
                let signature = block.symbol_signature.as_deref().unwrap();
                assert!(collapsed.contains(signature), "{name}: {collapsed:?} lacks {signature:?}");
            }
        }
    }

    /// Each block's name with the position of its parent.
    fn parent_indices(analysis: &FileAnalysis) -> Vec<(Option<&str>, Option<usize>)> {
        analysis.blocks.iter().map(|b| (b.name.as_deref(), b.parent_index)).collect()
    }

    #[test]
    fn a_member_points_at_the_block_of_its_class_or_object() {
        let analysis = analyze_source("members.ts", CLASS_WITH_MEMBERS);
        let mut expected = vec![(Some("Foo"), None)];
        expected.extend(["constructor", "fetch", "create", "handle", "plain", "name"].map(|m| (Some(m), Some(0))));
        assert_eq!(parent_indices(&analysis), expected);

        let analysis = analyze_source("objects.ts", OBJECTS);
        assert_eq!(
            parent_indices(&analysis),
            [
                (Some("first"), None),
                (Some("api"), None),
                (Some("load"), Some(1)),
                (Some("save"), Some(1)),
                (None, None),
                (Some("run"), Some(4)),
            ]
        );
    }

    #[test]
    fn a_parent_index_is_set_exactly_when_the_parent_is_and_points_at_an_enclosing_earlier_block() {
        for (name, source) in [("class.ts", CLASS_WITH_MEMBERS), ("objects.ts", OBJECTS)] {
            let analysis = analyze_source(name, source);
            for (index, block) in analysis.blocks.iter().enumerate() {
                assert_eq!(block.parent_index.is_some(), block.parent.is_some());
                let Some(parent_index) = block.parent_index else { continue };
                let parent = &analysis.blocks[parent_index];
                assert!(parent_index < index);
                assert!(parent.span.start <= block.span.start && block.span.end <= parent.span.end);
                let context = block.parent.as_ref().unwrap();
                assert_eq!(context.name, parent.name.clone().unwrap_or_else(|| "default".to_owned()));
            }
        }
    }

    #[rstest]
    #[case("export class Foo {\n  m() {\n  }\n}\n", 0)]
    #[case("export class Foo {\n  m() {\n    return 1;\n  }\n}\n", 1)]
    #[case("export class Foo {\n  m = () => {\n  };\n}\n", 0)]
    #[case("export class Foo {\n  m = () => {\n    return 1;\n  };\n}\n", 1)]
    fn a_member_shorter_than_three_lines_has_no_block(#[case] source: &str, #[case] members: usize) {
        let analysis = analyze_source("short.ts", source);
        assert_eq!(analysis.blocks.len(), 1 + members);
    }

    #[rstest]
    #[case::declared("class Foo {\n  m() {\n    return 1;\n  }\n}\n")]
    #[case::exported("export class Foo {\n  m() {\n    return 1;\n  }\n}\n")]
    #[case::default_exported("export default class Foo {\n  m() {\n    return 1;\n  }\n}\n")]
    fn members_of_a_declared_or_exported_class_name_their_class(#[case] source: &str) {
        let analysis = analyze_source("named.ts", source);
        let parents: Vec<_> =
            analysis.blocks.iter().map(|b| b.parent.as_ref().map(|p| (p.kind, p.name.as_str()))).collect();
        assert_eq!(parents, [None, Some((SymbolKind::Class, "Foo"))]);
    }

    #[rstest]
    #[case::anonymous_default("export default class {\n  m() {\n    return 1;\n  }\n}\n")]
    #[case::nested_in_a_function("function f() {\n  class Foo {\n    m() {\n      return 1;\n    }\n  }\n}\n")]
    #[case::class_expression("const Foo = class {\n  m() {\n    return 1;\n  }\n};\n")]
    fn a_class_without_a_name_or_outside_the_top_level_gets_no_member_blocks(#[case] source: &str) {
        let analysis = analyze_source("other.ts", source);
        assert_eq!(analysis.blocks.len(), 1);
    }

    #[test]
    fn methods_without_a_body_and_other_class_elements_get_no_block() {
        let source = "\
export abstract class Base {
  abstract run(
    input: string,
  ): void;
  overload(a: string): void;
  overload(a: number): void;
  overload(a: unknown): void {
    return;
  }
  static {
    init();
    init();
  }
  [key: string]: unknown;
}
";
        let analysis = analyze_source("abstract.ts", source);
        assert_eq!(
            blocks_with_parents(&analysis),
            [
                (1, 15, SymbolKind::Class, None, None),
                (7, 9, SymbolKind::Method, Some("overload(a: unknown): void"), Some((SymbolKind::Class, "Base"))),
            ]
        );
    }

    #[test]
    fn decorators_are_left_out_of_a_member_signature_but_stay_in_its_block() {
        let source = "\
export class Ctl {
  @Get(':id')
  find(@Param('id') id: string) {
    return id;
  }
}
";
        let analysis = analyze_source("decorated.ts", source);
        let member = &analysis.blocks[1];
        assert_eq!(
            (member.line_start, member.line_end, member.symbol_signature.as_deref()),
            (2, 5, Some("find(@Param('id') id: string)"))
        );
        assert_eq!(member.code, "@Get(':id')\n  find(@Param('id') id: string) {\n    return id;\n  }");
    }

    #[test]
    fn member_blocks_are_deterministic() {
        let first = analyze_source("members.ts", CLASS_WITH_MEMBERS);
        let second = analyze_source("members.ts", CLASS_WITH_MEMBERS);
        assert_eq!(format!("{first:?}"), format!("{second:?}"));
    }

    const OBJECT_WITH_MEMBERS: &str = "\
export const api = {
  version: 1,
  async load(id: string): Promise<User> {
    return get(id);
  },
  save: (user: User) => {
    put(user);
  },
  fetch: async function (url: string) {
    return url;
  },
  get name(): string {
    return 'x';
  },
  set name(value: string) {
    store(value);
  },
  short() { return 1; },
  alias: (a: number) => a + 1,
  two: () => {
  },
  data: {
    nested() {
      return 1;
    },
  },
  ...rest,
};
";

    #[test]
    fn an_object_literal_yields_a_block_for_each_long_function_valued_property_and_method() {
        let analysis = analyze_source("api.ts", OBJECT_WITH_MEMBERS);
        assert!(!analysis.had_parse_errors);
        let api = Some((SymbolKind::Variable, "api"));
        assert_eq!(
            blocks_with_parents(&analysis),
            [
                (1, 28, SymbolKind::Variable, None, None),
                (3, 5, SymbolKind::Method, Some("async load(id: string): Promise<User>"), api),
                (6, 8, SymbolKind::Property, Some("save: (user: User) =>"), api),
                (9, 11, SymbolKind::Property, Some("fetch: async function (url: string)"), api),
                (12, 14, SymbolKind::Method, Some("get name(): string"), api),
                (15, 17, SymbolKind::Method, Some("set name(value: string)"), api),
            ]
        );
    }

    #[test]
    fn an_object_member_block_holds_exactly_the_member_text() {
        let analysis = analyze_source("api.ts", OBJECT_WITH_MEMBERS);
        let codes: Vec<&str> = analysis.blocks.iter().skip(1).take(2).map(|b| b.code.as_str()).collect();
        assert_eq!(
            codes,
            [
                "async load(id: string): Promise<User> {\n    return get(id);\n  }",
                "save: (user: User) => {\n    put(user);\n  }"
            ]
        );
    }

    #[rstest]
    #[case::declared("const api = OBJ;\n", (SymbolKind::Variable, "api"))]
    #[case::exported("export const api = OBJ;\n", (SymbolKind::Variable, "api"))]
    #[case::let_binding("let api = OBJ;\n", (SymbolKind::Variable, "api"))]
    #[case::as_const("export const api = OBJ as const;\n", (SymbolKind::Variable, "api"))]
    #[case::satisfies("export const api = OBJ satisfies Api;\n", (SymbolKind::Variable, "api"))]
    #[case::parenthesized("export const api = (OBJ);\n", (SymbolKind::Variable, "api"))]
    #[case::typed("export const api: Api = OBJ;\n", (SymbolKind::Variable, "api"))]
    #[case::default_export("export default OBJ;\n", (SymbolKind::Other, "default"))]
    #[case::default_export_as("export default OBJ as Api;\n", (SymbolKind::Other, "default"))]
    fn members_of_a_declared_or_exported_object_literal_name_it(
        #[case] source: &str,
        #[case] parent: (SymbolKind, &str),
    ) {
        let source = source.replace("OBJ", "{\n  m() {\n    return 1;\n  },\n}");
        let analysis = analyze_source("named.ts", &source);
        let parents: Vec<_> =
            analysis.blocks.iter().map(|b| b.parent.as_ref().map(|p| (p.kind, p.name.as_str()))).collect();
        assert_eq!(parents, [None, Some(parent)]);
    }

    #[test]
    fn each_declarator_of_a_statement_owns_its_own_members() {
        let source = "const a = {\n  m() {\n    return 1;\n  },\n}, b = {\n  n() {\n    return 2;\n  },\n};\n";
        let analysis = analyze_source("two.ts", source);
        assert_eq!(
            blocks_with_parents(&analysis),
            [
                (1, 9, SymbolKind::Variable, None, None),
                (2, 4, SymbolKind::Method, Some("m()"), Some((SymbolKind::Variable, "a"))),
                (6, 8, SymbolKind::Method, Some("n()"), Some((SymbolKind::Variable, "b"))),
            ]
        );
    }

    /// Pins the extraction boundary: these shapes are documented gaps or too small to split, and must stay inside
    /// their holder's block.
    #[rstest]
    #[case::too_short_method("const o = {\n  m() {\n  },\n};\n")]
    #[case::too_short_arrow("const o = {\n  m: () => {\n  },\n};\n")]
    #[case::data_property("const o = {\n  m: {\n    a: 1,\n    b: 2,\n  },\n};\n")]
    #[case::call_value("const o = {\n  m: wrap(() => {\n    return 1;\n  }),\n};\n")]
    #[case::spread("const o = {\n  ...other,\n  ...more,\n  ...rest,\n};\n")]
    #[case::computed_data("const o = {\n  [key]: 1,\n  [other]: 2,\n  x: 3,\n};\n")]
    #[case::inside_a_function("function f() {\n  const o = {\n    m() {\n      return 1;\n    },\n  };\n}\n")]
    #[case::inside_a_block("{\n  const o = {\n    m() {\n      return 1;\n    },\n  };\n}\n")]
    #[case::conditional("const o = c ? {\n  m() {\n    return 1;\n  },\n} : null;\n")]
    #[case::call_argument("const o = make({\n  m() {\n    return 1;\n  },\n});\n")]
    #[case::destructured("const { a } = {\n  m() {\n    return 1;\n  },\n};\n")]
    #[case::assigned("module.exports = {\n  m() {\n    return 1;\n  },\n};\n")]
    #[case::class_property_object("export class C {\n  o = {\n    m() {\n      return 1;\n    },\n  };\n}\n")]
    fn only_a_top_level_or_exported_object_literal_with_long_functions_gets_member_blocks(#[case] source: &str) {
        let analysis = analyze_source("none.ts", source);
        let members: Vec<_> = analysis.blocks.iter().filter(|b| b.parent.is_some()).map(|b| b.line_start).collect();
        assert_eq!(members, Vec::<usize>::new());
    }

    /// Only the direct properties of the literal are split; whatever a member holds stays inside its block.
    #[rstest]
    #[case::arrow_in_arrow("export const o = {\n  a: () => {\n    const inner = () => {\n      return 1;\n    };\n  },\n};\n", &[(2, 6)])]
    #[case::object_in_method("export const o = {\n  a() {\n    return {\n      b() {\n        return 1;\n      },\n    };\n  },\n};\n", &[(2, 8)])]
    #[case::object_in_property("export const o = {\n  a: {\n    b() {\n      return 1;\n    },\n  },\n  c() {\n    return 2;\n  },\n};\n", &[(7, 9)])]
    #[case::class_in_method("export const o = {\n  a() {\n    class K {\n      m() {\n        return 1;\n      }\n    }\n  },\n};\n", &[(2, 8)])]
    #[case::sibling_after_nested("export const o = {\n  a() {\n    return () => {\n      return 1;\n    };\n  },\n  b() {\n    return 2;\n  },\n};\n", &[(2, 6), (7, 9)])]
    fn nested_functions_stay_inside_the_member_that_holds_them(
        #[case] source: &str,
        #[case] members: &[(usize, usize)],
    ) {
        let analysis = analyze_source("nested.ts", source);
        let found: Vec<_> =
            analysis.blocks.iter().filter(|b| b.parent.is_some()).map(|b| (b.line_start, b.line_end)).collect();
        assert_eq!(found, members);
    }

    #[test]
    fn a_class_and_an_object_in_one_file_each_name_their_own_members() {
        let source =
            "export class C {\n  m() {\n    return 1;\n  }\n}\nexport const o = {\n  n() {\n    return 2;\n  },\n};\n";
        let analysis = analyze_source("both.ts", source);
        assert_eq!(
            blocks_with_parents(&analysis),
            [
                (1, 5, SymbolKind::Class, None, None),
                (2, 4, SymbolKind::Method, Some("m()"), Some((SymbolKind::Class, "C"))),
                (6, 10, SymbolKind::Variable, None, None),
                (7, 9, SymbolKind::Method, Some("n()"), Some((SymbolKind::Variable, "o"))),
            ]
        );
    }

    fn names(analysis: &FileAnalysis) -> Vec<Option<&str>> {
        analysis.blocks.iter().map(|b| b.name.as_deref()).collect()
    }

    #[test]
    fn every_top_level_declaration_names_what_it_declares() {
        let text = "\
function f(a: number): string {
  return String(a);
}
class C {}
interface I {}
type T = string;
enum E {}
const v = 1;
export function g() {}
export default function h() {}
export { v };
export const y = 1;
export default class {}
export default () => {};
export * from './x';
const { a } = obj;
const a1 = 1, b1 = () => 2;
export namespace N {}
";
        let analysis = analyze_source("names.ts", text);
        assert!(!analysis.had_parse_errors);
        assert_eq!(
            names(&analysis),
            [
                Some("f"),
                Some("C"),
                Some("I"),
                Some("T"),
                Some("E"),
                Some("v"),
                Some("g"),
                Some("h"),
                None,
                Some("y"),
                None,
                None,
                None,
                None,
                Some("a1"),
                Some("N"),
            ]
        );
    }

    #[test]
    fn class_members_name_themselves() {
        let analysis = analyze_source("members.ts", CLASS_WITH_MEMBERS);
        assert_eq!(
            names(&analysis),
            [
                Some("Foo"),
                Some("constructor"),
                Some("fetch"),
                Some("create"),
                Some("handle"),
                Some("plain"),
                Some("name")
            ]
        );
    }

    #[test]
    fn object_literal_members_name_themselves() {
        let analysis = analyze_source("api.ts", OBJECT_WITH_MEMBERS);
        assert_eq!(
            names(&analysis),
            [Some("api"), Some("load"), Some("save"), Some("fetch"), Some("name"), Some("name")]
        );
    }

    #[rstest]
    #[case::string_key("export const o = {\n  'quoted-key': () => {\n    return 1;\n  },\n};\n", Some("quoted-key"))]
    #[case::computed_key("export const o = {\n  [key]: () => {\n    return 1;\n  },\n};\n", None)]
    #[case::private_member("export class C {\n  #hidden() {\n    return 1;\n  }\n}\n", Some("hidden"))]
    fn a_member_key_that_is_not_an_identifier_is_named_by_its_static_text_or_not_at_all(
        #[case] source: &str,
        #[case] name: Option<&str>,
    ) {
        let analysis = analyze_source("keys.ts", source);
        assert_eq!(names(&analysis)[1], name);
    }

    #[test]
    fn javascript_files_may_contain_jsx() {
        let analysis = analyze_source("view.js", "export const v = <div />;\n");
        assert!(!analysis.had_parse_errors);
        assert_eq!(blocks(&analysis), [(1, 1, SymbolKind::Variable, None)]);
    }

    #[test]
    fn a_syntax_error_is_flagged_and_what_parsed_is_kept() {
        let text = "import { a } from './a';\nexport function good(x: number) { return x; }\nconst x;\nexport function after() {}\n";
        let analysis = analyze_source("broken.ts", text);
        assert!(analysis.had_parse_errors);
        assert_eq!(
            outline(&analysis),
            [
                (2, SymbolKind::Function, Some("function good(x: number)")),
                (3, SymbolKind::Variable, None),
                (4, SymbolKind::Function, Some("function after()")),
            ]
        );
    }

    #[test]
    fn an_unrecoverable_syntax_error_leaves_nothing_but_the_flag() {
        let analysis = analyze_source("fatal.ts", "export function good() {}\nconst x = ;\n");
        assert_degraded(&analysis);
        assert_eq!(analysis.degradation, None);
    }

    #[test]
    fn a_clean_file_has_no_parse_errors() {
        assert!(!analyze_source("ok.ts", "export const x = 1;\n").had_parse_errors);
    }

    fn assert_degraded(analysis: &FileAnalysis) {
        assert!(analysis.had_parse_errors);
        assert_eq!(blocks(analysis), []);
    }

    #[rstest]
    #[case::brackets("[", "]")]
    #[case::calls("f(", ")")]
    #[case::object_literals("{a:", "}")]
    fn brackets_nested_two_thousand_deep_are_parsed(#[case] open: &str, #[case] close: &str) {
        let text = nested("import a from './a';\nexport const x = ", open, "1", close, 2000);
        let analysis = analyze_source("deep.ts", &text);
        assert!(!analysis.had_parse_errors);
        assert_eq!(outline(&analysis), [(2, SymbolKind::Variable, None)]);
    }

    #[test]
    fn a_string_continued_across_crlf_line_breaks_may_hold_many_parentheses() {
        let text = format!("export const s = \"{}\";\r\nexport function after() {{}}\r\n", "(\\\r\n".repeat(300));
        let analysis = analyze_source("continued.ts", &text);
        assert!(!analysis.had_parse_errors);
        let after = Some("function after()");
        assert_eq!(outline(&analysis), [(1, SymbolKind::Variable, None), (302, SymbolKind::Function, after)]);
    }

    #[test]
    fn a_postfix_increment_before_a_division_is_not_a_regex() {
        let text = format!(
            "export function f(values: number[], count: number, total: number) {{\n{}}}\nexport const y = 1;\n",
            "  values.push(count++ / total);\n".repeat(300)
        );
        let analysis = analyze_source("division.ts", &text);
        assert!(!analysis.had_parse_errors);
        assert_eq!(
            outline(&analysis),
            [
                (1, SymbolKind::Function, Some("function f(values: number[], count: number, total: number)")),
                (303, SymbolKind::Variable, None)
            ]
        );
    }

    #[test]
    fn a_file_longer_than_the_parse_limit_is_degraded_for_its_size() {
        let head = "export const x = 1;\n";
        let text = format!("{head}{}", " ".repeat(parse::MAX_PARSED_SOURCE_LEN + 1 - head.len()));
        let analysis = analyze_source("long.ts", &text);
        assert_degraded(&analysis);
        assert_eq!(
            analysis.degradation,
            Some(Degradation::TooLarge { bytes: parse::MAX_PARSED_SOURCE_LEN + 1, cap: parse::MAX_PARSED_SOURCE_LEN })
        );
    }

    #[test]
    fn a_file_as_long_as_the_parse_limit_is_still_parsed() {
        let head = "export const x = 1;\n";
        let text = format!("{head}{}", " ".repeat(parse::MAX_PARSED_SOURCE_LEN - head.len()));
        let analysis = analyze_source("long.ts", &text);
        assert!(!analysis.had_parse_errors);
        assert_eq!(analysis.degradation, None);
        assert_eq!(outline(&analysis), [(1, SymbolKind::Variable, None)]);
    }

    #[test]
    fn a_quoted_regex_before_deeply_nested_type_brackets_still_parses() {
        // Brackets in a type cost the most stack per byte.
        let text = format!(
            "export function f() {{ return /'/; }} export type T = {}number{};\n",
            "[".repeat(3_000),
            "]".repeat(3_000)
        );
        let analysis = analyze_source("regex.ts", &text);
        assert!(!analysis.had_parse_errors);
        assert_eq!(
            outline(&analysis),
            [(1, SymbolKind::Function, Some("function f()")), (1, SymbolKind::TypeAlias, None)]
        );
    }

    /// `head`, then `open` `depth` times, `middle`, and `close` `depth` times.
    fn nested(head: &str, open: &str, middle: &str, close: &str, depth: usize) -> String {
        format!("{head}{}{middle}{};\n", open.repeat(depth), close.repeat(depth))
    }

    #[rstest]
    #[case::generic_types("deep.ts", nested("export type T = ", "Array<", "number", ">", 4_000), SymbolKind::TypeAlias)]
    #[case::arrow_functions("deep.ts", nested("export const f = ", "() => ", "1", "", 5_000), SymbolKind::Variable)]
    #[case::conditionals("deep.ts", nested("export const t = ", "a ? b : ", "c", "", 3_500), SymbolKind::Variable)]
    #[case::jsx_elements("deep.tsx", nested("export const j = ", "<div>", "", "</div>", 1_500), SymbolKind::Variable)]
    fn deep_nesting_without_brackets_still_parses(#[case] path: &str, #[case] text: String, #[case] kind: SymbolKind) {
        let analysis = analyze_source(path, &text);
        assert!(!analysis.had_parse_errors);
        assert_eq!(blocks(&analysis), [(1, 1, kind, None)]);
    }

    /// `export const x = <open>^depth <tail> <close>^depth;`
    fn expr(depth: usize, open: &str, tail: &str, close: &str) -> String {
        format!("export const x = {}{tail}{};\n", open.repeat(depth), close.repeat(depth))
    }

    type Shape = (&'static str, &'static str, Box<dyn Fn(usize) -> String>);

    /// The ways TypeScript nests that the parser and the extractor recurse over, each as a path and a function of its
    /// depth. Every one of these was measured to cost at most 1.7 KB of stack per unit of the nesting estimate in a build
    /// without optimizations, which is what the fixed stack is sized from.
    fn shapes() -> Vec<Shape> {
        let shape = |name, path, text: fn(usize) -> String| -> Shape { (name, path, Box::new(text)) };
        vec![
            shape("arrays", "a.ts", |d| expr(d, "[", "1", "]")),
            shape("parentheses", "a.ts", |d| expr(d, "(", "1", ")")),
            shape("objects", "a.ts", |d| expr(d, "{a:", "1", "}")),
            shape("calls", "a.ts", |d| expr(d, "f(", "1", ")")),
            shape("arrows", "a.ts", |d| expr(d, "() => ", "1", "")),
            shape("conditionals", "a.ts", |d| expr(d, "a ? b : ", "c", "")),
            shape("negations", "a.ts", |d| expr(d, "!", "a", "")),
            shape("assignments", "a.ts", |d| expr(d, "a = ", "1", "")),
            shape("member chains", "a.ts", |d| format!("export const x = a{};\n", ".b".repeat(d))),
            shape("sums", "a.ts", |d| format!("export const x = 1{};\n", "+1".repeat(d))),
            shape("call chains", "a.ts", |d| format!("export const x = a{};\n", "()".repeat(d))),
            shape("casts", "a.ts", |d| format!("export const x = a{};\n", " as T".repeat(d))),
            shape("array types", "a.ts", |d| format!("export type T = {}number{};\n", "[".repeat(d), "]".repeat(d))),
            shape("generic types", "a.ts", |d| format!("export type T = {}number{};\n", "A<".repeat(d), ">".repeat(d))),
            shape("conditional types", "a.ts", |d| format!("export type T = {}A;\n", "A extends B ? C : ".repeat(d))),
            shape("generic arguments with commas", "a.ts", |d| {
                format!("export type T = {}A{};\n", "A<x,".repeat(d), ">".repeat(d))
            }),
            shape("function types", "a.ts", |d| format!("export type T = {}A;\n", "() => ".repeat(d))),
            shape("parenthesized types", "a.ts", |d| format!("export type T = {}A{};\n", "(".repeat(d), ")".repeat(d))),
            shape("object types", "a.ts", |d| format!("export type T = {}A{};\n", "{a:".repeat(d), "}".repeat(d))),
            shape("keyof chains", "a.ts", |d| format!("export type T = {}A;\n", "keyof ".repeat(d))),
            shape("jsx elements", "a.tsx", |d| expr(d, "<div>", "", "</div>")),
            shape("jsx containers", "a.tsx", |d| expr(d, "<div>{", "1", "}</div>")),
            shape("jsx attributes", "a.tsx", |d| expr(d, "<div a={", "1", "}/>")),
            shape("blocks", "a.ts", |d| format!("{}{}\n", "{".repeat(d), "}".repeat(d))),
            shape("if statements", "a.ts", |d| format!("{}x;\n", "if(1) ".repeat(d))),
            shape("else if chains", "a.ts", |d| format!("if(1){{}}{}\n", " else if(1){}".repeat(d))),
            shape("templates", "a.ts", |d| expr(d, "`${", "1", "}`")),
            shape("class expressions", "a.ts", |d| expr(d, "class{x=", "1", "}")),
            shape("class heritage", "a.ts", |d| {
                format!("export const x = {}A{};\n", "class extends ".repeat(d), " {}".repeat(d))
            }),
            shape("function expressions", "a.ts", |d| expr(d, "function(){return ", "1", "}")),
            shape("awaits", "a.ts", |d| expr(d, "await ", "a", "")),
            shape("news", "a.ts", |d| expr(d, "new ", "a", "")),
            shape("spreads", "a.ts", |d| expr(d, "[...", "a", "]")),
            shape("arrow bodies", "a.ts", |d| expr(d, "(a) => (", "1", ")")),
            shape("namespaces", "a.ts", |d| format!("{}{}\n", "namespace A { ".repeat(d), "}".repeat(d))),
            shape("labels", "a.ts", |d| format!("{}x;\n", "a: ".repeat(d))),
            shape("imports", "a.ts", |d| expr(d, "import(", "'a'", ")")),
            shape("do loops", "a.ts", |d| format!("{}x;{}\n", "do ".repeat(d), " while(1)".repeat(d))),
        ]
    }

    /// The deepest `depth` for which `text(depth)` is nested within the cap.
    fn deepest_accepted(path: &str, text: &dyn Fn(usize) -> String) -> usize {
        let syntax = nesting::Syntax::TypeScript { jsx: path.ends_with('x') };
        let accepted = |depth: usize| nesting::check(&text(depth), syntax, parse::MAX_NESTING_LEVELS).is_ok();
        let (mut accepted_depth, mut rejected_depth) = (1, 16 * parse::MAX_NESTING_LEVELS);
        assert!(accepted(accepted_depth) && !accepted(rejected_depth));
        while rejected_depth - accepted_depth > 1 {
            let middle = usize::midpoint(accepted_depth, rejected_depth);
            if accepted(middle) {
                accepted_depth = middle;
            } else {
                rejected_depth = middle;
            }
        }
        accepted_depth
    }

    /// Every shape at the deepest depth the estimate accepts runs through the real parser and extractor on the fixed
    /// stack. A stack that is too small aborts the test process, so this passing is the safety factor holding in an
    /// unoptimized build, which uses the most stack per level.
    #[test]
    fn every_shape_at_the_cap_is_parsed_on_the_fixed_stack() {
        for (name, path, text) in shapes() {
            let depth = deepest_accepted(path, &*text);
            let analysis = analyze_source(path, &text(depth));
            assert_eq!(analysis.degradation, None, "{name} at depth {depth}");
            assert!(!analysis.had_parse_errors, "{name} at depth {depth}");
        }
    }

    #[test]
    fn every_shape_one_past_the_cap_is_degraded_without_being_parsed() {
        for (name, path, text) in shapes() {
            let depth = deepest_accepted(path, &*text) + 1;
            let analysis = analyze_source(path, &text(depth));
            assert_degraded(&analysis);
            assert_eq!(
                analysis.degradation,
                Some(Degradation::TooDeep { depth: parse::MAX_NESTING_LEVELS + 1, cap: parse::MAX_NESTING_LEVELS }),
                "{name} at depth {depth}"
            );
        }
    }

    #[test]
    fn a_file_at_the_cap_keeps_its_rows_and_one_above_it_has_none() {
        let build =
            |depth: usize| format!("export const before = 1;\n{}export const after = 2;\n", expr(depth, "[", "1", "]"));
        let depth = deepest_accepted("a.ts", &build);
        let at = analyze_source("a.ts", &build(depth));
        assert_eq!(
            outline(&at),
            [(1, SymbolKind::Variable, None), (2, SymbolKind::Variable, None), (3, SymbolKind::Variable, None)]
        );
        let above = analyze_source("a.ts", &build(depth + 1));
        assert_degraded(&above);
        assert_eq!(
            above.degradation,
            Some(Degradation::TooDeep { depth: parse::MAX_NESTING_LEVELS + 1, cap: parse::MAX_NESTING_LEVELS })
        );
    }

    #[rstest]
    #[case::arrays("a.ts", "[", "]")]
    #[case::object_types("a.ts", "{a:", "}")]
    #[case::jsx_containers("a.tsx", "<a>{", "}</a>")]
    fn a_hundred_thousand_levels_are_degraded_at_once(#[case] path: &str, #[case] open: &str, #[case] close: &str) {
        let text = expr(100_000, open, "1", close);
        let analysis = analyze_source(path, &text);
        assert_degraded(&analysis);
        // The scan stops one level over the cap, which is what "at once" means: it never reads on to the 100,000th.
        assert_eq!(
            analysis.degradation,
            Some(Degradation::TooDeep { depth: parse::MAX_NESTING_LEVELS + 1, cap: parse::MAX_NESTING_LEVELS })
        );
    }

    #[rstest]
    #[case::defaults("a.ts", "(a=", ")")]
    #[case::a_default_after_another_parameter("a.ts", "(a,b=", ")")]
    #[case::object_pattern_defaults("a.ts", "({a=", "})")]
    #[case::array_pattern_defaults("a.ts", "([a=", "])")]
    #[case::object_defaults("a.ts", "(a={b:", "})")]
    #[case::array_defaults("a.ts", "(a=[", "])")]
    #[case::async_parameters("a.ts", "async(a=", ")")]
    #[case::generic_parameters("a.ts", "<T>(a=", ")")]
    #[case::inside_a_call("a.ts", "f((a=", "))")]
    #[case::javascript("a.js", "(a=", ")")]
    #[case::tsx("a.tsx", "(a=", ")")]
    #[case::unclosed("a.ts", "(a=", "")]
    #[case::object_type_annotations("a.ts", "(a:{x:number;}=", ")")]
    #[case::getters_in_object_defaults("a.ts", "(a={get\nx(){return ", "}})")]
    fn nested_arrow_function_defaults_are_degraded_without_being_parsed(
        #[case] path: &str,
        #[case] open: &str,
        #[case] close: &str,
    ) {
        // Parsed, 4,000 levels of the first case take seconds and 750 MiB; the scan refuses each depth at once.
        for depth in [1_000, 4_000, 8_000, 16_000] {
            let analysis = analyze_source(path, &expr(depth, open, "1", close));
            assert_degraded(&analysis);
            let refused = matches!(analysis.degradation,
                Some(Degradation::TooCostly { work, cap }) if work > cap && cap == parse::MAX_SPECULATIVE_WORK)
                || matches!(analysis.degradation,
                    Some(Degradation::TooDeep { depth, cap }) if depth > cap && cap == parse::MAX_NESTING_LEVELS);
            assert!(refused, "{open} at depth {depth}: {:?}", analysis.degradation);
        }
    }

    #[test]
    fn a_shallow_nest_of_arrow_function_defaults_is_parsed() {
        let analysis = analyze_source("a.ts", &expr(100, "(a=", "1", ")"));
        assert_eq!(analysis.degradation, None);
        assert_eq!(outline(&analysis), [(1, SymbolKind::Variable, None)]);
    }

    #[rstest]
    #[case::a_string_in_jsx_text("a.tsx", "export const x = <p>'{", "}'</p>;")]
    #[case::a_comment_in_jsx_text("a.jsx", "export const x = <p>//{", "}\n</p>;")]
    #[case::a_regex_in_jsx_text("a.js", "export const x = <p>/{", "}/</p>;")]
    #[case::a_double_quote_in_jsx_text("a.tsx", "export const x = <p>\"{", "}\"</p>;")]
    fn nesting_hidden_in_jsx_text_that_looks_like_a_string_or_comment_is_still_counted(
        #[case] path: &str,
        #[case] open: &str,
        #[case] close: &str,
    ) {
        let text = format!("{open}{}1{}{close}\n", "(".repeat(20_000), ")".repeat(20_000));
        let braces = format!("{open}{}1{}{close}\n", "{a:".repeat(20_000), "}".repeat(20_000));
        for text in [text, braces] {
            let analysis = analyze_source(path, &text);
            assert!(
                matches!(analysis.degradation, Some(Degradation::TooDeep { .. })),
                "{path}: {:?}",
                analysis.degradation
            );
        }
    }

    #[rstest]
    #[case::operators("!")]
    #[case::awaits("await ")]
    #[case::casts("as T ")]
    fn nesting_hidden_behind_a_brace_in_a_string_is_counted_in_a_jsx_file(#[case] chain: &str) {
        let text = format!("export const x = <p>'{{{}a}}'</p>;\n", chain.repeat(100_000));
        let analysis = analyze_source("a.tsx", &text);
        assert!(matches!(analysis.degradation, Some(Degradation::TooDeep { .. })), "{:?}", analysis.degradation);
    }

    #[test]
    fn a_closing_bracket_in_a_string_does_not_end_the_nesting_before_it() {
        let text = format!(
            "export const x = {}1{};\nexport const y = ')))))))))))))';\n",
            "[".repeat(3_000),
            "]".repeat(3_000)
        );
        let analysis = analyze_source("a.tsx", &text);
        assert_eq!(analysis.degradation, None);
        assert_eq!(outline(&analysis), [(1, SymbolKind::Variable, None), (2, SymbolKind::Variable, None)]);
    }

    #[test]
    fn a_generated_file_of_three_and_a_half_megabytes_yields_its_rows() {
        let entry =
            "export const entry000000 = { id: 0, name: 'entry', tags: ['a', 'b'], nested: { x: 1, y: [1, 2, 3] } };\n";
        let count = 3_400_000 / entry.len();
        let text: String = (0..count).map(|index| entry.replace("000000", &format!("{index:06}"))).collect();
        assert!(text.len() > 3_300_000 && text.len() < parse::MAX_PARSED_SOURCE_LEN);
        let analysis = analyze_source("generated.ts", &text);
        assert_eq!(analysis.degradation, None);
        assert_eq!(analysis.blocks.len(), count);
        assert!(analysis.blocks[count - 1].code.starts_with(&format!("export const entry{:06} ", count - 1)));
    }

    fn list_of(count: usize, item: impl Fn(usize) -> String) -> String {
        let items: String = (0..count).map(item).collect();
        format!("export function List() {{\n  return (\n    <ul>\n{items}    </ul>\n  );\n}}\n")
    }

    fn keyed_item(index: usize) -> String {
        format!("      <li key={{{index}}}>item {index} needle</li>\n")
    }

    #[test]
    fn three_thousand_sibling_elements_are_not_nested_and_are_parsed() {
        let analysis = analyze_source("List.tsx", &list_of(3_000, keyed_item));
        assert_eq!(analysis.degradation, None);
        assert!(!analysis.had_parse_errors);
        assert_eq!(outline(&analysis), [(1, SymbolKind::Function, Some("function List()"))]);
    }

    #[test]
    fn twelve_thousand_self_closing_siblings_are_parsed() {
        let analysis = analyze_source("List.tsx", &list_of(12_000, |_| "      <li/>\n".to_owned()));
        assert_eq!(analysis.degradation, None);
        assert_eq!(outline(&analysis), [(1, SymbolKind::Function, Some("function List()"))]);
    }

    #[test]
    fn siblings_past_the_cap_are_degraded_without_being_parsed() {
        // 5,000 keyed items cost 75,000 units against the cap of 65,536.
        let analysis = analyze_source("List.tsx", &list_of(5_000, keyed_item));
        assert_degraded(&analysis);
        assert_eq!(
            analysis.degradation,
            Some(Degradation::TooDeep { depth: parse::MAX_NESTING_LEVELS + 1, cap: parse::MAX_NESTING_LEVELS })
        );
    }

    #[test]
    fn a_long_chain_of_additions_is_parsed_up_to_the_cap() {
        let text = format!("export const x = 1{};\n", "+1".repeat(4_000));
        let analysis = analyze_source("sum.ts", &text);
        assert_eq!(analysis.degradation, None);
        assert_eq!(outline(&analysis), [(1, SymbolKind::Variable, None)]);
    }

    #[test]
    fn code_without_semicolons_is_not_charged_for_the_lines_before() {
        let text = "const a = f(1)\n".repeat(20_000);
        let analysis = analyze_source("nosemi.ts", &text);
        assert_eq!(analysis.degradation, None);
        assert_eq!(analysis.blocks.len(), 20_000);
    }

    #[test]
    fn a_long_string_a_long_comment_and_a_long_template_cost_nothing() {
        let text = format!(
            "export const a = '{}';\n/* {} */\nexport const b = `{}`;\n// {}\nexport const c = /{}/;\n",
            "(".repeat(100_000),
            "[".repeat(100_000),
            "{".repeat(100_000),
            "(".repeat(100_000),
            "(".repeat(100_000),
        );
        let analysis = analyze_source("long.ts", &text);
        assert_eq!(analysis.degradation, None);
        assert_eq!(
            outline(&analysis),
            [(1, SymbolKind::Variable, None), (3, SymbolKind::Variable, None), (5, SymbolKind::Variable, None)]
        );
    }

    #[test]
    fn analyzing_twice_gives_identical_results() {
        let files = ["index.ts", "components/Button.tsx", "hooks/useCart.ts", "utils/format.ts", "utils/validation.ts"];
        for relative in files {
            let first = analyze_fixture(relative);
            let second = analyze_fixture(relative);
            assert_eq!(format!("{first:?}"), format!("{second:?}"));
        }
    }
}
