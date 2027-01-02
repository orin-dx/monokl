use std::sync::Arc;

use camino::{Utf8Path, Utf8PathBuf};
use rstest::rstest;

use super::*;
use crate::analysis::Degradation;
use crate::analysis::nesting;
use crate::analysis::parse_stack::on_parse_stack;
use crate::analysis::registry::AnalyzerRegistry;
use crate::pipeline::{SearchRequest, SearchResult, search};
use crate::types::{CodeBlock, DiagnosticKind, SymbolKind};

fn analyze_source(text: &str) -> Arc<FileAnalysis> {
    RustAnalyzer::new().analyze(Utf8Path::new("src/lib.rs"), text.to_owned()).unwrap()
}

/// First line, last line, kind, signature and parent kind and name of a block.
type Row<'a> = (usize, usize, SymbolKind, &'a str, Option<(SymbolKind, &'a str)>);

fn rows(blocks: &[CodeBlock]) -> Vec<Row<'_>> {
    blocks
        .iter()
        .map(|b| {
            (
                b.line_start,
                b.line_end,
                b.node_kind,
                b.symbol_signature.as_deref().unwrap(),
                b.parent.as_ref().map(|p| (p.kind, p.name.as_str())),
            )
        })
        .collect()
}

#[rstest]
#[case("a.rs", true)]
#[case("src/deep/dir/lib.rs", true)]
#[case("build.rs", true)]
#[case("a.rs.bak", false)]
#[case("a.ts", false)]
#[case("rs", false)]
#[case("Makefile", false)]
fn supports_follows_the_extension(#[case] path: &str, #[case] expected: bool) {
    let analyzer = RustAnalyzer::new();
    let path = Utf8Path::new(path);
    assert_eq!(analyzer.supports(path), expected);
}

#[test]
fn it_reports_its_language() {
    assert_eq!(RustAnalyzer::new().languages(), [Language::Rust]);
}

const KINDS: &str = "\
use std::fmt;

/// Adds two values.
#[inline]
pub fn add<T: Add>(a: T, b: T) -> T
where
    T: Copy,
{
    a + b
}

pub(crate) struct Point<T> {
    x: T,
}

struct Unit;
pub enum Mode {
    On,
    Off,
}
pub trait Shape {
    fn area(&self) -> f64;
}
pub type Result<T> = std::result::Result<T, Error>;
const LIMIT: usize = 8;
static mut COUNT: u32 = 0;
macro_rules! twice {
    ($e:expr) => {
        $e + $e
    };
}
union Bits {
    a: u32,
}
";

#[test]
fn each_kind_of_item_is_a_block_with_its_header_as_the_signature() {
    let analysis = analyze_source(KINDS);
    assert!(!analysis.had_parse_errors);
    assert_eq!(analysis.degradation, None);
    assert_eq!(
        rows(&analysis.blocks),
        [
            (3, 10, SymbolKind::Function, "pub fn add<T: Add>(a: T, b: T) -> T where T: Copy", None),
            (12, 14, SymbolKind::Struct, "pub(crate) struct Point<T>", None),
            (16, 16, SymbolKind::Struct, "struct Unit", None),
            (17, 20, SymbolKind::Enum, "pub enum Mode", None),
            (21, 23, SymbolKind::Interface, "pub trait Shape", None),
            (24, 24, SymbolKind::TypeAlias, "pub type Result<T>", None),
            (25, 25, SymbolKind::Variable, "const LIMIT: usize", None),
            (26, 26, SymbolKind::Variable, "static mut COUNT: u32", None),
            (27, 31, SymbolKind::Macro, "macro_rules! twice", None),
            (32, 34, SymbolKind::Struct, "union Bits", None),
        ]
    );
    assert!(analysis.test_blocks.is_empty());
}

/// The blocks of a file in the order a `parent_index` counts them: `blocks`, then `test_blocks`.
fn listed(analysis: &FileAnalysis) -> Vec<&CodeBlock> {
    analysis.blocks.iter().chain(&analysis.test_blocks).collect()
}

const TESTED: &str = "\
struct Cart;

impl Cart {
    pub fn new() -> Self {
        Cart
    }

    #[test]
    fn checks() {
        assert!(true);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn adds() {
        assert!(true);
    }

    #[test]
    fn short() {}
}

pub mod outer {
    mod inner {
        pub fn two() -> u8 {
            2
        }
    }
}
";

#[test]
fn a_block_span_slices_the_source_to_its_code() {
    let crab = "// \u{e9}\u{1f980}\nfn crab() {\n    let s = \"\u{e9}\";\n    s\n}\n";
    for source in [KINDS, IMPLS, TESTED, MACRO_ITEMS, crab] {
        let analysis = analyze_source(source);
        let all = listed(&analysis);
        assert!(!all.is_empty());
        for block in all {
            assert_eq!(&source[block.span.clone()], block.code);
            let head = &source[block.signature_span.clone().unwrap()];
            assert!(head.starts_with(block.symbol_signature.as_deref().unwrap().split(' ').next().unwrap()), "{head}");
        }
    }
}

#[test]
fn a_block_span_counts_bytes_not_characters() {
    let source = "const S: &str = \"\u{e9}\u{1f980}\";\nfn crab() {\n    one();\n}\n";
    let analysis = analyze_source(source);
    assert_eq!(analysis.blocks[0].span, 0..25);
    assert_eq!(analysis.blocks[1].span, 26..source.len() - 1);
}

#[test]
fn a_member_points_at_the_block_of_the_item_that_holds_it() {
    let analysis = analyze_source(TESTED);
    assert_eq!(analysis.blocks.len(), 6);
    let parents: Vec<_> = listed(&analysis).iter().map(|b| (b.name.as_deref().unwrap(), b.parent_index)).collect();
    // The test blocks come after the others, so `checks` finds its impl across the two lists.
    assert_eq!(
        parents,
        [
            ("Cart", None),
            ("Cart", None),
            ("new", Some(1)),
            ("outer", None),
            ("inner", Some(3)),
            ("two", Some(4)),
            ("checks", Some(1)),
            ("tests", None),
            ("adds", Some(7)),
            ("short", Some(7)),
        ]
    );
}

#[test]
fn a_parent_index_is_set_exactly_when_the_parent_is_and_points_at_an_enclosing_earlier_block() {
    for source in [TESTED, MACRO_ITEMS, NESTED_TEST_WRAPPER] {
        assert_parents_enclose(&analyze_source(source));
    }
}

fn assert_parents_enclose(analysis: &FileAnalysis) {
    let all = listed(analysis);
    for (index, block) in all.iter().enumerate() {
        assert_eq!(block.parent_index.is_some(), block.parent.is_some());
        let Some(parent_index) = block.parent_index else { continue };
        let parent = all[parent_index];
        assert!(parent_index < index);
        assert!(parent.span.start <= block.span.start && block.span.end <= parent.span.end);
        let context = block.parent.as_ref().unwrap();
        assert_eq!((context.kind, Some(context.name.as_str())), (parent.node_kind, parent.name.as_deref()));
    }
}

fn names(blocks: &[CodeBlock]) -> Vec<Option<&str>> {
    blocks.iter().map(|b| b.name.as_deref()).collect()
}

#[test]
fn each_kind_of_item_names_what_it_declares() {
    let analysis = analyze_source(KINDS);
    assert_eq!(
        names(&analysis.blocks),
        [
            Some("add"),
            Some("Point"),
            Some("Unit"),
            Some("Mode"),
            Some("Shape"),
            Some("Result"),
            Some("LIMIT"),
            Some("COUNT"),
            Some("twice"),
            Some("Bits"),
        ]
    );
}

#[test]
fn impl_and_trait_members_name_themselves_and_an_impl_names_its_target() {
    let analysis = analyze_source(IMPLS);
    assert_eq!(
        names(&analysis.blocks),
        [
            Some("Cart"),
            Some("Cart"),
            Some("new"),
            Some("total"),
            Some("fmt::Display for Wrapper<T>"),
            Some("fmt"),
            Some("Cart"),
        ]
    );
    let analysis =
        analyze_source("pub trait Greet {\n    fn greet(&self) -> String {\n        a();\n        b()\n    }\n}\n");
    assert_eq!(names(&analysis.blocks), [Some("Greet"), Some("greet")]);
}

#[test]
fn modules_and_the_items_in_them_name_themselves() {
    let analysis =
        analyze_source("pub mod outer {\n    pub fn one() {}\n\n    mod inner {\n        pub struct Deep;\n    }\n}\n");
    assert_eq!(names(&analysis.blocks), [Some("outer"), Some("one"), Some("inner"), Some("Deep")]);
}

#[test]
fn a_macro_call_and_an_extern_block_declare_no_name() {
    let analysis =
        analyze_source("lazy_static! {\n    static ref X: u8 = 1;\n}\n\nextern \"C\" {\n    fn ffi(x: u32);\n}\n");
    assert_eq!(names(&analysis.blocks), [None, None]);
}

#[test]
fn test_code_names_what_it_declares_too() {
    let analysis = analyze_source(
        "#[cfg(test)]\nmod tests {\n    #[test]\n    fn adds() {\n        assert!(true);\n    }\n\n    #[test]\n    fn short() {}\n}\n",
    );
    assert_eq!(names(&analysis.test_blocks), [Some("tests"), Some("adds"), Some("short")]);
}

#[test]
fn a_block_keeps_its_attributes_and_doc_comments_but_its_signature_leaves_them_out() {
    let analysis = analyze_source(KINDS);
    assert_eq!(
        analysis.blocks[0].code,
        "/// Adds two values.\n#[inline]\npub fn add<T: Add>(a: T, b: T) -> T\nwhere\n    T: Copy,\n{\n    a + b\n}"
    );
    assert_eq!(analysis.blocks[1].code, "pub(crate) struct Point<T> {\n    x: T,\n}");
    assert_eq!(analysis.blocks[6].code, "const LIMIT: usize = 8;");
    assert!(analysis.blocks.iter().all(|b| b.file == "src/lib.rs"));
}

const IMPLS: &str = "\
struct Cart;

impl Cart {
    pub fn new() -> Self {
        Cart
    }

    fn len(&self) -> usize { 0 }

    pub fn total(&self, tax: f64) -> f64 {
        let base = 1.0;
        base * tax
    }
}

impl<T> fmt::Display for Wrapper<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, \"w\")
    }
}

impl Cart {
    fn two(&self) -> u8 {
        2 }
}
";

#[test]
fn impl_blocks_and_their_long_methods_are_blocks_with_the_impl_as_parent() {
    let analysis = analyze_source(IMPLS);
    let inherent = Some((SymbolKind::Impl, "Cart"));
    let display = Some((SymbolKind::Impl, "fmt::Display for Wrapper<T>"));
    assert_eq!(
        rows(&analysis.blocks),
        [
            (1, 1, SymbolKind::Struct, "struct Cart", None),
            (3, 14, SymbolKind::Impl, "impl Cart", None),
            (4, 6, SymbolKind::Method, "pub fn new() -> Self", inherent),
            (10, 13, SymbolKind::Method, "pub fn total(&self, tax: f64) -> f64", inherent),
            (16, 20, SymbolKind::Impl, "impl<T> fmt::Display for Wrapper<T>", None),
            (17, 19, SymbolKind::Method, "fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result", display),
            (22, 25, SymbolKind::Impl, "impl Cart", None),
        ]
    );
}

#[test]
fn a_trait_method_with_a_body_is_a_method_of_the_trait_and_one_without_is_not() {
    let analysis = analyze_source(
        "pub trait Greet {
    fn name(&self) -> String;

    fn greet(&self) -> String {
        let name = self.name();
        format!(\"hi {name}\")
    }
}
",
    );
    assert_eq!(
        rows(&analysis.blocks),
        [
            (1, 8, SymbolKind::Interface, "pub trait Greet", None),
            (4, 7, SymbolKind::Method, "fn greet(&self) -> String", Some((SymbolKind::Interface, "Greet"))),
        ]
    );
}

#[test]
fn inline_modules_hold_their_items_as_blocks_with_the_module_as_parent() {
    let analysis = analyze_source(
        "pub mod outer {
    pub fn one() {}

    mod inner {
        pub struct Deep;

        pub fn two() -> u8 {
            2
        }
    }
}

mod elsewhere;
",
    );
    let outer = Some((SymbolKind::Module, "outer"));
    let inner = Some((SymbolKind::Module, "inner"));
    assert_eq!(
        rows(&analysis.blocks),
        [
            (1, 11, SymbolKind::Module, "pub mod outer", None),
            (2, 2, SymbolKind::Function, "pub fn one()", outer),
            (4, 10, SymbolKind::Module, "mod inner", outer),
            (5, 5, SymbolKind::Struct, "pub struct Deep", inner),
            (7, 9, SymbolKind::Function, "pub fn two() -> u8", inner),
        ]
    );
}

#[test]
fn a_module_declared_in_another_file_has_no_block() {
    let analysis = analyze_source("mod elsewhere;\npub mod other;\n");
    assert_eq!(rows(&analysis.blocks), []);
}

#[test]
fn use_and_extern_crate_declarations_are_not_blocks() {
    let analysis = analyze_source("use std::fmt;\nextern crate core;\n");
    assert_eq!(rows(&analysis.blocks), []);
}

#[test]
fn item_macro_calls_and_extern_blocks_are_blocks() {
    let analysis = analyze_source(
        "thread_local! {\n    static X: u8 = 1;\n}\n\nlazy_static::lazy_static! {\n    static ref Y: u8 = 2;\n}\n\nextern \"C\" {\n    fn ffi(x: u32) -> u32;\n}\n\n#[cfg(test)]\nfixtures! {\n    a\n}\n",
    );
    assert_eq!(
        rows(&analysis.blocks),
        [
            (2, 2, SymbolKind::Variable, "static X: u8", None),
            (5, 7, SymbolKind::Macro, "lazy_static::lazy_static!", None),
            (9, 11, SymbolKind::Other, "extern \"C\"", None),
        ]
    );
    assert_eq!(rows(&analysis.test_blocks), [(13, 16, SymbolKind::Macro, "fixtures!", None)]);
}

#[test]
fn a_search_finds_a_name_declared_inside_an_item_macro_or_extern_block() {
    let (_dir, root) = tree(&[(
        "m.rs",
        "thread_local! {\n    static TL_FROB: u32 = 1;\n}\n\nextern \"C\" {\n    fn ffi_decl_word(x: u32) -> u32;\n}\n",
    )]);
    assert_eq!(
        found(&find(&root, "TL_FROB", false, None), &root),
        [("m.rs".to_owned(), 2, 2, SymbolKind::Variable, None, vec![2])]
    );
    assert_eq!(
        found(&find(&root, "ffi_decl_word", false, None), &root),
        [("m.rs".to_owned(), 5, 7, SymbolKind::Other, None, vec![6])]
    );
}

const MACRO_ITEMS: &str = include_str!("../../../tests/fixtures/symbols/macro_items.rs");

#[test]
fn the_items_a_macro_call_wraps_are_blocks_as_if_the_call_were_not_there() {
    let analysis = RustAnalyzer::every_declaration().analyze(Utf8Path::new("a.rs"), MACRO_ITEMS.to_owned()).unwrap();
    let listener = Some((SymbolKind::Impl, "Listener"));
    assert_eq!(
        rows(&analysis.blocks),
        [
            (2, 5, SymbolKind::Function, "pub fn spawn() -> u32", None),
            (10, 12, SymbolKind::Struct, "pub struct Listener", None),
            (16, 22, SymbolKind::Impl, "impl Listener", None),
            (18, 20, SymbolKind::Method, "pub fn accept(&self) -> u16", listener),
            (25, 28, SymbolKind::Struct, "pub struct Pinned<F>", None),
            (31, 33, SymbolKind::Macro, "lazy_static!", None),
            (35, 35, SymbolKind::Macro, "const_assert!", None),
            (37, 40, SymbolKind::Function, "fn calls() -> Vec<u32>", None),
        ]
    );
    assert_eq!(analysis.blocks[0].code, "/// Spawns a task.\n    pub fn spawn() -> u32 {\n        1\n    }");
    assert_eq!(analysis.blocks[0].span.start, MACRO_ITEMS.find("/// Spawns").unwrap());
    assert!(!analysis.had_parse_errors);
}

const NESTED_TEST_WRAPPER: &str = "\
#[cfg(test)]
cfg_rt! {
    fn helper() {}

    mod inner {
        cfg_net! {
            pub fn deep() {}
        }
    }
}

impl Cart {
    #[cfg(test)]
    cfg_rt! {
        const SEED: u8 = 1;
    }
}
";

#[test]
fn a_wrapper_marked_as_test_code_makes_what_it_wraps_test_code_at_every_depth() {
    let analysis = analyze_source(NESTED_TEST_WRAPPER);
    assert_eq!(rows(&analysis.blocks), [(12, 17, SymbolKind::Impl, "impl Cart", None)]);
    let inner = Some((SymbolKind::Module, "inner"));
    assert_eq!(
        rows(&analysis.test_blocks),
        [
            (3, 3, SymbolKind::Function, "fn helper()", None),
            (5, 9, SymbolKind::Module, "mod inner", None),
            (7, 7, SymbolKind::Function, "pub fn deep()", inner),
            (15, 15, SymbolKind::Variable, "const SEED: u8", Some((SymbolKind::Impl, "Cart"))),
        ]
    );
}

#[test]
fn a_macro_body_that_is_not_only_items_stays_one_block_of_the_call() {
    for body in ["1, 2", "static ref X: u8 = 1;", "fn ok() {} let x = 1;", "fn broken( {}", ""] {
        let source = format!("wrap! {{\n{body}\n}}\n");
        let analysis = analyze_source(&source);
        assert_eq!(rows(&analysis.blocks), [(1, 3, SymbolKind::Macro, "wrap!", None)], "{body}");
    }
}

#[test]
fn a_wrapper_past_the_reparse_budget_stays_one_block_and_nothing_is_lost() {
    let source = "outer! {\n    inner! {\n        fn f() {}\n    }\n}\n";
    let blocks = |budget: usize| {
        let blocks = parse::extract_reparsing_at_most(source, budget).blocks;
        blocks
            .iter()
            .map(|b| (b.line_start, b.line_end, b.node_kind, b.symbol_signature.clone().unwrap()))
            .collect::<Vec<_>>()
    };
    let inner_len = "\n        fn f() {}\n    ".len();
    let outer_len = source.len() - "outer! {}\n".len();
    assert_eq!(blocks(outer_len + inner_len), [(3, 3, SymbolKind::Function, "fn f()".to_owned())]);
    assert_eq!(blocks(outer_len + inner_len - 1), [(2, 4, SymbolKind::Macro, "inner!".to_owned())]);
    assert_eq!(blocks(outer_len - 1), [(1, 5, SymbolKind::Macro, "outer!".to_owned())]);
}

#[test]
fn a_search_credits_a_match_inside_a_wrapper_to_the_item_that_holds_it() {
    let (_dir, root) = tree(&[("m.rs", MACRO_ITEMS)]);
    let mut port = found(&find(&root, "port", false, None), &root);
    port.sort_by_key(|row| row.1);
    assert_eq!(
        port,
        [
            ("m.rs".to_owned(), 10, 12, SymbolKind::Struct, None, vec![11]),
            ("m.rs".to_owned(), 18, 20, SymbolKind::Method, Some("Listener".to_owned()), vec![19]),
        ]
    );
}

const TESTS: &str = "\
pub fn live() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn works() {
        live();
    }

    fn helper() {}
}

#[test]
fn loose() {}

#[tokio::test]
async fn awaited() {}

#[cfg(all(test, feature = \"x\"))]
fn only_in_tests() {}

#[cfg(not(test))]
fn only_outside_tests() {}

#[cfg(any(test, unix))]
fn maybe_tests() {}

#[cfg(feature = \"test\")]
fn feature_named_test() {}

impl Live {
    #[test]
    fn odd() {
        ()
    }
}
";

#[test]
fn code_under_cfg_test_and_test_attributes_is_test_code() {
    let analysis = analyze_source(TESTS);
    assert_eq!(
        rows(&analysis.blocks),
        [
            (1, 1, SymbolKind::Function, "pub fn live()", None),
            (24, 25, SymbolKind::Function, "fn only_outside_tests()", None),
            (27, 28, SymbolKind::Function, "fn maybe_tests()", None),
            (30, 31, SymbolKind::Function, "fn feature_named_test()", None),
            (33, 38, SymbolKind::Impl, "impl Live", None),
        ]
    );
    let module = Some((SymbolKind::Module, "tests"));
    assert_eq!(
        rows(&analysis.test_blocks),
        [
            (3, 13, SymbolKind::Module, "mod tests", None),
            (7, 10, SymbolKind::Function, "fn works()", module),
            (12, 12, SymbolKind::Function, "fn helper()", module),
            (15, 16, SymbolKind::Function, "fn loose()", None),
            (18, 19, SymbolKind::Function, "async fn awaited()", None),
            (21, 22, SymbolKind::Function, "fn only_in_tests()", None),
            (34, 37, SymbolKind::Method, "fn odd()", Some((SymbolKind::Impl, "Live"))),
        ]
    );
}

#[test]
fn an_inner_cfg_test_attribute_makes_the_whole_file_test_code() {
    let analysis = analyze_source("#![cfg(test)]\n\nfn a() {}\nstruct B;\n");
    assert_eq!(rows(&analysis.blocks), []);
    assert_eq!(
        rows(&analysis.test_blocks),
        [(3, 3, SymbolKind::Function, "fn a()", None), (4, 4, SymbolKind::Struct, "struct B", None),]
    );
}

#[test]
fn a_file_with_a_syntax_error_keeps_the_items_around_it() {
    let analysis = analyze_source("fn good() {}\n\nfn broken() {\n    let x = ;\n}\n\nfn also_good() {\n    1\n}\n");
    assert!(analysis.had_parse_errors);
    assert_eq!(analysis.degradation, None);
    assert_eq!(analysis.blocks.len(), 3);
    let first = &analysis.blocks[0];
    assert_eq!((first.line_start, first.line_end, first.node_kind), (1, 1, SymbolKind::Function));
    assert_eq!(first.code, "fn good() {}");
    assert!(analysis.blocks.iter().any(|b| b.symbol_signature.as_deref() == Some("fn also_good()")));
}

#[test]
fn an_incomplete_item_is_still_a_block() {
    let analysis = analyze_source("fn broken(a: u8");
    assert!(analysis.had_parse_errors);
    assert_eq!(rows(&analysis.blocks), [(1, 1, SymbolKind::Function, "fn broken(a: u8", None)]);
}

#[test]
fn a_source_over_the_cap_is_degraded_without_being_parsed() {
    let text = format!("fn a() {{}}{}", " ".repeat(parse::MAX_PARSED_SOURCE_LEN));
    let analysis = analyze_source(&text);
    assert!(analysis.had_parse_errors);
    assert_eq!(
        analysis.degradation,
        Some(Degradation::TooLarge { bytes: text.len(), cap: parse::MAX_PARSED_SOURCE_LEN })
    );
    assert_eq!(rows(&analysis.blocks), []);
}

#[test]
fn a_source_at_the_cap_is_parsed() {
    let head = "fn a() {}";
    let text = format!("{head}{}", " ".repeat(parse::MAX_PARSED_SOURCE_LEN - head.len()));
    let analysis = analyze_source(&text);
    assert_eq!(analysis.degradation, None);
    assert_eq!(rows(&analysis.blocks), [(1, 1, SymbolKind::Function, "fn a()", None)]);
}

#[test]
fn multibyte_text_does_not_shift_lines_or_slices() {
    let analysis = analyze_source("// ünïcödé 日本語\nfn naïve() -> &'static str {\n    \"日本語\"\n}\n");
    assert_eq!(rows(&analysis.blocks), [(1, 4, SymbolKind::Function, "fn naïve() -> &'static str", None)]);
    assert_eq!(analysis.blocks[0].code, "// ünïcödé 日本語\nfn naïve() -> &'static str {\n    \"日本語\"\n}");
}

#[test]
fn analyzing_is_the_same_on_any_thread() {
    let analyzer = Arc::new(RustAnalyzer::new());
    let expected = format!("{:?}", analyze_source(IMPLS).blocks);
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let analyzer = Arc::clone(&analyzer);
            std::thread::spawn(move || {
                let analysis = analyzer.analyze(Utf8Path::new("src/lib.rs"), IMPLS.to_owned()).unwrap();
                format!("{:?}", analysis.blocks)
            })
        })
        .collect();
    for handle in handles {
        assert_eq!(handle.join().unwrap(), expected);
    }
}

/// The text of a function whose body is `let x = <open>^depth <tail> <close>^depth;`.
fn expr(depth: usize, open: &str, tail: &str, close: &str) -> String {
    format!("pub fn deep() {{ let x = {}{tail}{}; }}\npub fn after() {{}}\n", open.repeat(depth), close.repeat(depth))
}

fn signatures(analysis: &FileAnalysis) -> Vec<&str> {
    analysis.blocks.iter().map(|b| b.symbol_signature.as_deref().unwrap()).collect()
}

/// The ways Rust nests that the parse and the tree drop recurse over, each as a function of its depth.
#[allow(clippy::type_complexity)]
fn shapes() -> Vec<(&'static str, Box<dyn Fn(usize) -> String>)> {
    let shape =
        |name, text: fn(usize) -> String| -> (&'static str, Box<dyn Fn(usize) -> String>) { (name, Box::new(text)) };
    vec![
        shape("parentheses", |d| expr(d, "(", "1", ")")),
        shape("arrays", |d| expr(d, "[", "1", "]")),
        shape("blocks", |d| expr(d, "{", "1", "}")),
        shape("closures", |d| expr(d, "|a| ", "1", "")),
        shape("negations", |d| expr(d, "- ", "1", "")),
        shape("nots", |d| expr(d, "!", "1", "")),
        shape("references", |d| expr(d, "&", "1", "")),
        shape("dereferences", |d| expr(d, "*", "1", "")),
        shape("tuples", |d| expr(d, "(1, ", "1", ")")),
        shape("calls", |d| expr(d, "f(", "1", ")")),
        shape("macros", |d| expr(d, "m!(", "1", ")")),
        shape("conditionals", |d| expr(d, "if a { 1 } else ", "{ 1 }", "")),
        shape("matches", |d| expr(d, "match a { _ => ", "1", "}")),
        shape("loops", |d| expr(d, "loop { ", "1", "}")),
        shape("unsafe blocks", |d| expr(d, "unsafe { ", "1", "}")),
        shape("returns", |d| expr(d, "return ", "1", "")),
        shape("assignments", |d| expr(d, "x = ", "1", "")),
        shape("sums", |d| expr(d, "1+", "1", "")),
        shape("method calls", |d| expr(0, "", "1", "").replace("1;", &format!("a{};", ".b()".repeat(d)))),
        shape("field accesses", |d| expr(0, "", "1", "").replace("1;", &format!("a{};", ".b".repeat(d)))),
        shape("casts", |d| expr(0, "", "1", "").replace("1;", &format!("a{};", " as u8".repeat(d)))),
        shape("generic types", |d| format!("pub type T = {}u8{};\n", "A<".repeat(d), ">".repeat(d))),
        shape("generic arguments with commas", |d| format!("pub type T = {}u8{};\n", "A<u8,".repeat(d), ">".repeat(d))),
        shape("dyn generic arguments", |d| format!("pub type T = {}u8{};\n", "Box<dyn ".repeat(d), ">".repeat(d))),
        shape("closure parameter lists", |d| expr(d, "|a, b| ", "1", "")),
        shape("trait methods", |d| format!("{}{}\n", "trait T { fn b() { ".repeat(d), "} }".repeat(d))),
        shape("reference types", |d| format!("pub type T = {}u8;\n", "&".repeat(d))),
        shape("tuple types", |d| format!("pub type T = {}u8{};\n", "(".repeat(d), ",)".repeat(d))),
        shape("function types", |d| format!("pub type T = {}u8;\n", "fn() -> ".repeat(d))),
        shape("modules", |d| format!("{}pub fn leaf() {{}}\n{}", "mod m { ".repeat(d), "}".repeat(d))),
        shape("functions", |d| format!("{}{}\n", "fn a() { ".repeat(d), "}".repeat(d))),
        shape("impls", |d| format!("{}{}\n", "impl A { fn b() { ".repeat(d), "} }".repeat(d))),
        shape("patterns", |d| format!("fn a() {{ let {}x{} = 1; }}\n", "Some(".repeat(d), ")".repeat(d))),
        shape("attributes", |d| format!("#[a{}{}]\nfn a() {{}}\n", "(b".repeat(d), ")".repeat(d))),
        shape("macro token trees", |d| format!("m!{}{};\n", "(".repeat(d), ")".repeat(d))),
    ]
}

/// The deepest `depth` for which `text(depth)` is nested within the cap.
fn deepest_accepted(text: &dyn Fn(usize) -> String) -> usize {
    let accepted =
        |depth: usize| nesting::check(&text(depth), nesting::Syntax::Rust, parse::MAX_NESTING_LEVELS).is_ok();
    let (mut accepted_depth, mut rejected_depth) = (1, 4 * parse::MAX_NESTING_LEVELS);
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

/// The number of levels of `root`'s tree, the root being the first.
fn tree_depth(root: &ra_ap_syntax::SyntaxNode) -> usize {
    let (mut depth, mut deepest) = (0usize, 0usize);
    for event in root.preorder() {
        match event {
            ra_ap_syntax::WalkEvent::Enter(_) => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            ra_ap_syntax::WalkEvent::Leave(_) => depth = depth.saturating_sub(1),
        }
    }
    deepest
}

/// The deepest tree an accepted file can have, checked below for every shape at the cap. `ra_ap_syntax` drops a finished
/// tree on a shared thread with the default 2 MiB stack, where a tree too deep for that stack aborts the process at some
/// later moment. Optimized, that stack holds 26,240 levels; unoptimized, 4,320.
const MAX_TREE_DEPTH: usize = 2_150;

#[test]
fn a_tree_of_the_deepest_accepted_depth_drops_within_the_default_thread_stack() {
    const DEFAULT_THREAD_STACK: usize = 2 * 1024 * 1024;
    // Dropping on such a stack and joining makes an overflow fail here, on the test's own thread, instead of after the
    // test has returned. The tree is twice as deep as any accepted file's, so this also proves the margin.
    let dropped = std::thread::Builder::new().stack_size(DEFAULT_THREAD_STACK).spawn(|| {
        let kind = ra_ap_syntax::SourceFile::parse("", ra_ap_syntax::Edition::CURRENT).syntax_node().green().kind();
        let mut tree = ra_ap_syntax::GreenNode::new(kind, []);
        for _ in 1..MAX_TREE_DEPTH {
            tree = ra_ap_syntax::GreenNode::new(kind, [ra_ap_syntax::NodeOrToken::Node(tree)]);
        }
        drop(tree);
    });
    assert!(dropped.unwrap().join().is_ok());
}

#[test]
fn every_shape_at_the_cap_parses_and_has_a_tree_the_drop_thread_holds() {
    for (name, text) in shapes() {
        let depth = deepest_accepted(&*text);
        let source = text(depth);
        let analysis = analyze_source(&source);
        assert_eq!(analysis.degradation, None, "{name} at depth {depth}");
        // On the parse thread, whose stack is big enough to parse and to drop what the test measures.
        let levels = on_parse_stack(|| {
            tree_depth(&ra_ap_syntax::SourceFile::parse(&source, ra_ap_syntax::Edition::CURRENT).syntax_node())
        });
        assert!(levels.is_ok_and(|levels| levels <= MAX_TREE_DEPTH), "{name} at depth {depth}: {levels:?} levels deep");
    }
}

#[test]
fn every_shape_one_past_the_cap_is_degraded_without_being_parsed() {
    for (name, text) in shapes() {
        let depth = deepest_accepted(&*text) + 1;
        let analysis = analyze_source(&text(depth));
        assert!(analysis.had_parse_errors, "{name}");
        assert_eq!(
            analysis.degradation,
            Some(Degradation::TooDeep { depth: parse::MAX_NESTING_LEVELS + 1, cap: parse::MAX_NESTING_LEVELS }),
            "{name} at depth {depth}"
        );
        // A parse of these files finds the function and its sibling, so none found means no parse.
        assert_eq!(rows(&analysis.blocks), [], "{name}");
    }
}

#[rstest]
#[case::parentheses("(", ")")]
#[case::arrays("[", "]")]
#[case::blocks("{", "}")]
#[case::closures("|a| ", "")]
#[case::negations("- ", "")]
#[case::references("&", "")]
#[case::tuples("(1, ", ")")]
#[case::calls("f(", ")")]
fn expressions_nested_hundreds_deep_are_parsed(#[case] open: &str, #[case] close: &str) {
    let analysis = analyze_source(&expr(150, open, "1", close));
    assert_eq!(analysis.degradation, None);
    assert_eq!(signatures(&analysis), ["pub fn deep()", "pub fn after()"]);
}

#[test]
fn modules_nested_at_the_cap_keep_every_level() {
    let depth =
        deepest_accepted(&|depth| format!("{}pub fn leaf() {{}}\n{}", "mod m { ".repeat(depth), "}".repeat(depth)));
    let text = format!("{}pub fn leaf() {{}}\n{}", "mod m { ".repeat(depth), "}".repeat(depth));
    let analysis = analyze_source(&text);
    assert_eq!(analysis.degradation, None);
    assert_eq!(analysis.blocks.len(), depth + 1);
    assert_eq!(analysis.blocks[depth].symbol_signature.as_deref(), Some("pub fn leaf()"));
}

#[test]
fn fifty_thousand_nested_parentheses_are_degraded_at_once() {
    let analysis = analyze_source(&expr(50_000, "(", "1", ")"));
    assert_eq!(
        analysis.degradation,
        Some(Degradation::TooDeep { depth: parse::MAX_NESTING_LEVELS + 1, cap: parse::MAX_NESTING_LEVELS })
    );
}

#[test]
fn a_large_realistic_file_is_parsed() {
    let function = "pub fn handler(request: &Request) -> Result<Response, Error> {\n    let body = request.body();\n    Ok(Response::new(body))\n}\n\n";
    let analysis = analyze_source(&function.repeat(600));
    assert_eq!(analysis.degradation, None);
    assert_eq!(analysis.blocks.len(), 600);
}

#[test]
fn a_generated_file_of_300_kilobytes_is_parsed() {
    let method = "    fn method() -> u32 {\n        let a = 1;\n        a\n    }\n";
    let count = 300_000 / method.len();
    let analysis = analyze_source(&format!("struct S;\nimpl S {{\n{}}}\n", method.repeat(count)));
    assert_eq!(analysis.degradation, None);
    assert_eq!(analysis.blocks.len(), count + 2);
}

fn tree(files: &[(&str, &str)]) -> (tempfile::TempDir, Utf8PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in files {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().unwrap()).unwrap();
    (dir, root)
}

fn registry() -> AnalyzerRegistry {
    AnalyzerRegistry::new(vec![Arc::new(RustAnalyzer::new())])
}

fn find(root: &Utf8Path, query: &str, allow_tests: bool, language: Option<Language>) -> SearchResult {
    let request = SearchRequest { root, query, exact: false, allow_tests, respect_ignore_files: true, language };
    search(&registry(), &request).unwrap()
}

/// File, first line, last line, kind, parent name and matched lines of each result, in rank order.
type Found = (String, usize, usize, SymbolKind, Option<String>, Vec<usize>);

fn found(result: &SearchResult, root: &Utf8Path) -> Vec<Found> {
    result
        .ranked
        .iter()
        .map(|r| {
            let b = &r.block;
            (
                b.file.strip_prefix(root).unwrap().to_string(),
                b.line_start,
                b.line_end,
                b.node_kind,
                r.block.parent.as_ref().map(|p| p.name.clone()),
                b.matched_lines.clone(),
            )
        })
        .collect()
}

const CART_RS: &str = "\
pub struct Cart {
    items: Vec<u32>,
}

impl Cart {
    pub fn total_price(&self) -> u32 {
        let sum = self.items.iter().sum();
        sum
    }

    pub fn count(&self) -> usize {
        self.items.len()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn total_price_adds_up() {
        assert_eq!(1, 1);
    }
}
";

#[test]
fn a_search_returns_the_method_that_holds_the_match_and_not_its_impl() {
    let (_dir, root) = tree(&[("src/cart.rs", CART_RS)]);
    let result = find(&root, "total_price", false, None);
    assert_eq!(
        found(&result, &root),
        [("src/cart.rs".to_owned(), 6, 9, SymbolKind::Method, Some("Cart".to_owned()), vec![6])]
    );
    assert_eq!(result.diagnostics.len(), 0);
}

#[test]
fn a_match_outside_every_member_returns_the_holder() {
    let (_dir, root) = tree(&[("src/cart.rs", CART_RS)]);
    let result = find(&root, "Vec", false, None);
    assert_eq!(found(&result, &root), [("src/cart.rs".to_owned(), 1, 3, SymbolKind::Struct, None, vec![2])]);
}

#[test]
fn test_code_is_left_out_unless_asked_for() {
    let (_dir, root) = tree(&[("src/cart.rs", CART_RS)]);
    let without = find(&root, "adds_up", false, None);
    assert_eq!(found(&without, &root), []);
    assert_eq!(without.files_total, 1);

    let with = find(&root, "adds_up", true, None);
    assert_eq!(
        found(&with, &root),
        [("src/cart.rs".to_owned(), 18, 21, SymbolKind::Function, Some("tests".to_owned()), vec![19])]
    );
}

#[test]
fn asking_for_tests_adds_the_test_blocks_and_changes_nothing_else() {
    let (_dir, root) = tree(&[("src/cart.rs", CART_RS)]);
    let without = found(&find(&root, "total_price", false, None), &root);
    let with = found(&find(&root, "total_price", true, None), &root);
    assert_eq!(without.len(), 1);
    assert_eq!(with.len(), 2);
    assert!(with.contains(&without[0]));
    assert!(with.contains(&(
        "src/cart.rs".to_owned(),
        18,
        21,
        SymbolKind::Function,
        Some("tests".to_owned()),
        vec![19]
    )));
}

const TEST_METHODS_RS: &str = "\
struct Foo;

impl Foo {
    fn real(&self) -> u32 {
        let a = 1;
        a
    }

    #[cfg(test)]
    fn fixture_secret(&self) -> u32 {
        let leakword = 1;
        leakword
    }

    #[test]
    fn short_one(&self) { let leakword = 2; }
}

trait Tr {
    fn a(&self);

    #[cfg(test)]
    fn tr_test(&self) {
        let leakword = 3;
        let _ = leakword;
    }
}
";

#[test]
fn test_methods_in_a_regular_impl_or_trait_are_not_credited_to_the_holder() {
    let (_dir, root) = tree(&[("l.rs", TEST_METHODS_RS)]);
    for query in ["leakword", "fixture_secret", "short_one", "tr_test"] {
        assert_eq!(found(&find(&root, query, false, None), &root), [], "{query}");
    }
    let with = found(&find(&root, "leakword", true, None), &root);
    let mut spans: Vec<_> = with.iter().map(|row| (row.1, row.2, row.4.clone().unwrap())).collect();
    spans.sort();
    assert!(with.iter().all(|row| row.3 == SymbolKind::Method));
    assert_eq!(spans, [(9, 13, "Foo".to_owned()), (15, 16, "Foo".to_owned()), (22, 26, "Tr".to_owned())]);
}

const TEST_ITEMS_RS: &str = "\
struct Foo;

impl Foo {
    #[cfg(test)]
    const TEST_ONLY: &str = \"needleword\";

    #[cfg(test)]
    type Probe = needleword;

    #[cfg(test)]
    needleword! {}

    fn real(&self) -> u32 {
        let a = 1;
        a
    }
}

trait Tr {
    fn a(&self);

    #[cfg(test)]
    fn gated(&self) -> needleword;
}
";

#[test]
fn test_only_associated_items_without_a_body_are_not_credited_to_the_holder() {
    let (_dir, root) = tree(&[("l.rs", TEST_ITEMS_RS)]);
    assert_eq!(found(&find(&root, "needleword", false, None), &root), []);
    let with = found(&find(&root, "needleword", true, None), &root);
    let mut spans: Vec<_> = with.iter().map(|row| (row.1, row.2, row.3, row.4.clone().unwrap())).collect();
    spans.sort_by_key(|span| span.0);
    assert_eq!(
        spans,
        [
            (4, 5, SymbolKind::Variable, "Foo".to_owned()),
            (7, 8, SymbolKind::TypeAlias, "Foo".to_owned()),
            (10, 11, SymbolKind::Macro, "Foo".to_owned()),
            (22, 23, SymbolKind::Method, "Tr".to_owned()),
        ]
    );
}

#[test]
fn a_test_function_on_the_line_of_its_module_does_not_leak_to_the_module() {
    let (_dir, root) = tree(&[("l.rs", "mod m { #[cfg(test)] fn hidden() { needleword(); } }\n")]);
    assert_eq!(found(&find(&root, "needleword", false, None), &root), []);
    let with = found(&find(&root, "needleword", true, None), &root);
    assert_eq!(with, [("l.rs".to_owned(), 1, 1, SymbolKind::Function, Some("m".to_owned()), vec![1])]);
}

/// Two methods that share the line `} fn b() {`: `a` ends where `b` starts.
const SHARED_LINE_RS: &str = "impl C {\n    fn a() {\n        one();\n    } fn b() {\n        two();\n    }\n}\n";

#[test]
fn a_match_on_a_line_two_methods_share_goes_to_the_method_that_holds_it() {
    let (_dir, root) = tree(&[("l.rs", SHARED_LINE_RS)]);
    let method = |first, last, matched: Vec<usize>| {
        ("l.rs".to_owned(), first, last, SymbolKind::Method, Some("C".to_owned()), matched)
    };
    assert_eq!(found(&find(&root, "regex:b\\(\\)", false, None), &root), [method(4, 6, vec![4])]);
    assert_eq!(found(&find(&root, "one", false, None), &root), [method(2, 4, vec![3])]);
}

#[test]
fn a_match_before_a_method_on_the_impl_header_line_stays_with_the_impl() {
    let (_dir, root) = tree(&[("l.rs", "impl C { fn a() {\n    one();\n}\n    fn b() {\n        two();\n    }\n}\n")]);
    assert_eq!(
        found(&find(&root, "impl", false, None), &root),
        [("l.rs".to_owned(), 1, 7, SymbolKind::Impl, None, vec![1])]
    );
}

#[test]
fn a_comment_after_the_last_methods_closing_brace_stays_with_the_impl() {
    let source = "impl Svc {\n    fn load() {\n        one();\n    } // zebra note\n}\n";
    let (_dir, root) = tree(&[("l.rs", source)]);
    assert_eq!(
        found(&find(&root, "zebra", false, None), &root),
        [("l.rs".to_owned(), 1, 5, SymbolKind::Impl, None, vec![4])]
    );
}

#[test]
fn a_comment_after_a_methods_closing_brace_belongs_to_the_method_that_follows_it() {
    // The analyzer starts a method at the comments before it, so the match is inside `save`'s span.
    let source =
        "impl Svc {\n    fn load() {\n        one();\n    } // zebra note\n    fn save() {\n        two();\n    }\n}\n";
    let (_dir, root) = tree(&[("l.rs", source)]);
    assert_eq!(
        found(&find(&root, "zebra", false, None), &root),
        [("l.rs".to_owned(), 4, 7, SymbolKind::Method, Some("Svc".to_owned()), vec![4])]
    );
}

#[test]
fn of_items_sharing_a_line_the_one_holding_the_match_is_returned() {
    let (_dir, root) = tree(&[("l.rs", "const A: u32 = 1; const NEEDLE: u32 = 2;\n")]);
    let result = find(&root, "needle", false, None);
    let rows: Vec<_> = result.ranked.iter().map(|r| (r.block.code.as_str(), r.block.matched_lines.clone())).collect();
    assert_eq!(rows, [("const NEEDLE: u32 = 2;", vec![1])]);
}

#[test]
fn a_holder_keeps_a_match_outside_its_method_even_when_the_method_matches_another_term() {
    let source =
        "impl C { const LABEL: &str = \"beta\"; fn m() {\n    one();\n}\n    fn other() {\n        two();\n    }\n}\n";
    let (_dir, root) = tree(&[("l.rs", source)]);
    let rows = |query| {
        let mut rows: Vec<_> = find(&root, query, false, None)
            .ranked
            .iter()
            .map(|r| (r.block.line_start, r.block.line_end, r.block.matched_lines.clone()))
            .collect();
        rows.sort();
        rows
    };
    // `beta` is only in the impl's own part of line 1 and `m` only in the method's.
    assert_eq!(rows("beta m"), [(1, 3, vec![1]), (1, 7, vec![1])]);
    assert_eq!(rows("beta"), [(1, 7, vec![1])]);
}

#[test]
fn a_match_after_invalid_utf8_on_the_same_line_goes_to_the_function_it_is_in() {
    // The invalid byte is one byte in the file and a three-byte U+FFFD in the text the analyzer sees.
    let (_dir, root) = tree(&[]);
    std::fs::write(root.join("l.rs"), b"/* \xff */ fn a() {} fn b_needle() {}\n").unwrap();
    let result = find(&root, "b_needle", false, None);
    let rows: Vec<_> = result.ranked.iter().map(|r| (r.block.code.as_str(), r.block.matched_lines.clone())).collect();
    assert_eq!(rows, [("fn b_needle() {}", vec![1])]);
}

#[test]
fn a_zero_width_match_at_the_end_of_an_item_is_credited_to_it() {
    let (_dir, root) = tree(&[("l.rs", "const NEEDLE: u32 = 1;\n")]);
    for query in ["regex:$", "regex:^", "regex:\\b", "regex:(?:)", "regex:.*"] {
        assert_eq!(
            found(&find(&root, query, false, None), &root),
            [("l.rs".to_owned(), 1, 1, SymbolKind::Variable, None, vec![1])],
            "{query}"
        );
    }
}

#[test]
fn a_term_that_swallows_the_rest_of_a_line_does_not_hide_a_term_after_it() {
    // `impl.*` takes the whole first line, and the method `m` starts on it.
    let source = "impl C {\n    fn m() {\n        1;\n    }\n    fn other() {\n        2;\n    }\n}\n";
    let (_dir, root) = tree(&[("l.rs", source)]);
    let mut rows: Vec<_> = find(&root, "regex:impl.* m", false, None)
        .ranked
        .iter()
        .map(|r| (r.block.line_start, r.block.line_end, r.block.node_kind, r.block.matched_lines.clone()))
        .collect();
    rows.sort();
    assert_eq!(rows, [(1, 8, SymbolKind::Impl, vec![1]), (2, 4, SymbolKind::Method, vec![2])]);
}

#[test]
fn every_line_start_is_credited_to_the_impl_or_the_method_it_falls_in() {
    let source = "impl C {\n    fn m() {\n        1;\n    }\n    fn other() {\n        2;\n    }\n}\n";
    let (_dir, root) = tree(&[("l.rs", source)]);
    let mut rows: Vec<_> = find(&root, "regex:^", false, None)
        .ranked
        .iter()
        .map(|r| (r.block.line_start, r.block.line_end, r.block.node_kind, r.block.matched_lines.clone()))
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        [
            (1, 8, SymbolKind::Impl, vec![1, 2, 5, 8]),
            (2, 4, SymbolKind::Method, vec![3, 4]),
            (5, 7, SymbolKind::Method, vec![6, 7]),
        ]
    );
}

#[test]
fn a_test_module_and_its_test_function_are_each_credited_the_matches_inside_them() {
    let source = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn adds() {\n        assert!(true);\n    }\n}\n";
    let (_dir, root) = tree(&[("l.rs", source)]);
    let mut rows: Vec<_> = find(&root, "regex:^", true, None)
        .ranked
        .iter()
        .map(|r| (r.block.line_start, r.block.line_end, r.block.node_kind, r.block.matched_lines.clone()))
        .collect();
    rows.sort();
    assert_eq!(rows, [(1, 7, SymbolKind::Module, vec![1, 2, 3, 7]), (3, 6, SymbolKind::Function, vec![4, 5, 6]),]);
    assert_eq!(found(&find(&root, "regex:^", false, None), &root), []);
}

#[test]
fn a_syntax_error_reports_a_degraded_file_and_still_returns_blocks() {
    let (_dir, root) = tree(&[("src/bad.rs", "fn fine() {\n    alpha();\n}\n\nstruct Oops {\n    a: ,\n")]);
    let result = find(&root, "alpha", false, None);
    assert_eq!(found(&result, &root), [("src/bad.rs".to_owned(), 1, 3, SymbolKind::Function, None, vec![2])]);
    assert_eq!(result.diagnostics.len(), 1);
    let diagnostic = &result.diagnostics[0];
    assert_eq!(diagnostic.kind, DiagnosticKind::Degraded);
    assert_eq!(diagnostic.path.as_deref(), Some(root.join("src/bad.rs").as_path()));
    assert_eq!(diagnostic.message, "parse errors; blocks may be incomplete");
}

#[cfg(feature = "lang-ts")]
#[test]
fn the_language_filter_isolates_rust_from_typescript() {
    let (_dir, root) = tree(&[("a.rs", "fn alpha() {}\n"), ("b.ts", "export function alpha() {}\n")]);
    let registry =
        AnalyzerRegistry::new(vec![Arc::new(RustAnalyzer::new()), Arc::new(crate::analysis::ts::TsAnalyzer::new())]);
    let run = |language| {
        let request = SearchRequest {
            root: &root,
            query: "alpha",
            exact: false,
            allow_tests: false,
            respect_ignore_files: true,
            language,
        };
        let result = search(&registry, &request).unwrap();
        let mut files: Vec<_> = found(&result, &root).into_iter().map(|row| row.0).collect();
        files.sort();
        files
    };
    assert_eq!(run(None), ["a.rs", "b.ts"]);
    assert_eq!(run(Some(Language::Rust)), ["a.rs"]);
    assert_eq!(run(Some(Language::TypeScript)), ["b.ts"]);
    assert_eq!(run(Some(Language::JavaScript)), Vec::<String>::new());
}

/// The source each block's head covers.
fn heads<'a>(source: &'a str, blocks: &[&'a CodeBlock]) -> Vec<&'a str> {
    blocks.iter().map(|b| &source[b.signature_span.clone().unwrap()]).collect()
}

#[test]
fn a_signature_span_covers_the_head_without_attributes_through_the_opening_brace_of_a_body() {
    let analysis = analyze_source(KINDS);
    assert_eq!(
        heads(KINDS, &listed(&analysis)),
        [
            "pub fn add<T: Add>(a: T, b: T) -> T\nwhere\n    T: Copy,\n{",
            "pub(crate) struct Point<T> {",
            "struct Unit;",
            "pub enum Mode {",
            "pub trait Shape {",
            // An initializer is not part of the head.
            "pub type Result<T> ",
            "const LIMIT: usize ",
            "static mut COUNT: u32 ",
            "macro_rules! twice {",
            "union Bits {",
        ]
    );
}

#[test]
fn a_member_signature_span_covers_its_head_and_a_test_member_has_one_too() {
    let analysis = analyze_source(TESTED);
    assert_eq!(
        heads(TESTED, &listed(&analysis)),
        [
            "struct Cart;",
            "impl Cart {",
            "pub fn new() -> Self {",
            "pub mod outer {",
            "mod inner {",
            "pub fn two() -> u8 {",
            "fn checks() {",
            "mod tests {",
            "fn adds() {",
            // An empty block adds nothing to the head.
            "fn short() {}",
        ]
    );
}

#[test]
fn a_signature_span_lies_within_its_block_and_collapses_to_the_signature() {
    for source in [KINDS, IMPLS, TESTED] {
        let analysis = analyze_source(source);
        for block in listed(&analysis) {
            let head = block.signature_span.clone().unwrap();
            assert!(block.span.start <= head.start && head.end <= block.span.end);
            let collapsed = source[head].split_whitespace().collect::<Vec<_>>().join(" ");
            let signature = block.symbol_signature.as_deref().unwrap();
            assert!(collapsed.contains(signature), "{collapsed:?} lacks {signature:?}");
        }
    }
}

/// What each block's `where_start` points at in `source`: the text from it to the end of the head, or `None`.
fn where_clauses(source: &str) -> Vec<(String, Option<String>)> {
    let analysis = analyze_source(source);
    listed(&analysis)
        .iter()
        .map(|b| {
            let head = b.signature_span.clone().unwrap();
            (b.name.clone().unwrap(), b.where_start.map(|at| source[at..head.end].to_owned()))
        })
        .collect()
}

fn clause(name: &str, text: Option<&str>) -> (String, Option<String>) {
    (name.to_owned(), text.map(str::to_owned))
}

#[test]
fn where_start_is_the_where_keyword_of_a_function_a_struct_an_impl_and_a_trait_method() {
    let source = "\
pub fn add<T: Add>(a: T, b: T) -> T
where
    T: Copy,
    T::Item: Debug,
{
    a
}

pub struct Wrapper<T>
where
    T: Clone,
{
    value: T,
}

pub struct Pair<T>(T, T) where T: Clone;

impl<T> Wrapper<T> where T: Clone {
    fn get(&self) -> u8 {
        let a = 1;
        a
    }
}

pub trait Shape {
    fn area(&self) -> f64
    where
        Self: Sized,
    {
        let a = 0.0;
        a
    }
}
";
    assert_eq!(
        where_clauses(source),
        [
            clause("add", Some("where\n    T: Copy,\n    T::Item: Debug,\n{")),
            clause("Wrapper", Some("where\n    T: Clone,\n{")),
            clause("Pair", Some("where T: Clone;")),
            clause("Wrapper<T>", Some("where T: Clone {")),
            clause("get", None),
            clause("Shape", None),
            clause("area", Some("where\n        Self: Sized,\n    {")),
        ]
    );
}

#[test]
fn where_start_is_none_without_a_where_clause_whatever_the_word_appears_in() {
    let source = "\
pub fn value() /* where values originate */ -> u64 {
    1
}

pub fn text() -> &'static str {
    \"a where b\"
}

pub fn raw() -> &'static str {
    r##\"\"# where \"##
}

// where
pub struct Foo<const N: usize = { r#\"\" } where \"#.len() }>;

pub fn plain(x: u8) -> u8 {
    x
}
";
    assert_eq!(
        where_clauses(source),
        [clause("value", None), clause("text", None), clause("raw", None), clause("Foo", None), clause("plain", None),]
    );
}

#[test]
fn a_where_clause_after_a_comment_in_the_head_is_still_found() {
    let source = "pub fn f<T>(x: T) /* where */ -> T where T: Copy {\n    x\n}\n";
    assert_eq!(where_clauses(source), [clause("f", Some("where T: Copy {"))]);
}
