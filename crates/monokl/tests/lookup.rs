//! Black-box tests of `monokl definition` and `monokl refs`: run the built binary against the `small-ts` and `symbols` fixtures.
#![cfg(feature = "cli")]
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a failing assertion should panic in a test")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

/// Runs `monokl` in `dir`, so printed paths are relative to it.
fn monokl_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_monokl")).args(args).current_dir(dir).output().unwrap()
}

/// The exit code, standard output and standard error of a run.
fn run(dir: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let output = monokl_in(dir, args);
    (output.status.code(), String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap())
}

#[test]
fn definition_lists_the_one_declaration_of_a_name_and_the_extract_command_for_its_code() {
    assert_eq!(
        run(&fixture("small-ts"), &["definition", "validatePrice"]),
        (
            Some(0),
            "definition[1]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature}:\n  \
             src/utils/validation.ts,8,12,function,null,\"function validatePrice(price: number): ValidationResult\"\n\
             help[1]: \"whole code: monokl extract src/utils/validation.ts:validatePrice\"\n"
                .to_owned(),
            String::new()
        )
    );
}

#[test]
fn definition_lists_a_name_declared_in_two_files_in_path_then_line_order() {
    assert_eq!(
        run(&fixture("symbols"), &["definition", "has"]),
        (
            Some(0),
            "definition[2]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature}:\n  \
             members.rs,22,22,method,interface Store,\"fn has(&self, key: Self::Key) -> bool\"\n  \
             members.ts,7,8,method,class Cart,\"has(item: string): boolean\"\n\
             help[1]: \"whole code: monokl extract members.rs:has members.ts:has\"\n"
                .to_owned(),
            String::new()
        )
    );
}

#[test]
fn definition_pages_by_tokens_and_names_the_next_offset() {
    let (code, out, _) = run(&fixture("symbols"), &["definition", "Ledger", "--max-tokens", "20"]);
    assert_eq!(
        (code, out.as_str()),
        (
            Some(0),
            "definition[1]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature}:\n  \
             members.rs,1,3,struct,null,pub struct Ledger\n\
             totalCount: 2\n\
             help[2]: \"showing 1 of 2; next: --offset 1\",\"whole code: monokl extract members.rs:Ledger\"\n"
        )
    );
}

#[test]
fn definition_of_a_name_that_is_only_imported_or_called_is_not_found_and_points_at_refs() {
    assert_eq!(
        run(&fixture("small-ts"), &["definition", "useState"]),
        (
            Some(1),
            String::new(),
            "error: not_found\nmessage: \"name_not_found: no declaration named `useState` found\"\nexit_code: 1\n\
             help[1]: \"1 file holds `useState` but none declares it: an import, a parameter or a variable inside a \
             function is not listed; monokl refs useState shows where it is used\"\n"
                .to_owned()
        )
    );
}

#[test]
fn definition_of_a_name_in_no_file_is_not_found_and_says_names_are_case_sensitive() {
    assert_eq!(
        run(&fixture("small-ts"), &["definition", "validateprice"]),
        (
            Some(1),
            String::new(),
            "error: not_found\nmessage: \"name_not_found: no declaration named `validateprice` found\"\nexit_code: 1\n\
             help[1]: \"no file holds `validateprice`: names are case-sensitive and test files are read only with \
             --tests; monokl search validateprice finds similar names\"\n"
                .to_owned()
        )
    );
}

#[test]
fn definition_of_a_missing_path_fails_with_a_not_found_io_error() {
    let (code, out, err) = run(&fixture("small-ts"), &["definition", "validatePrice", "src/missing"]);
    assert_eq!((code, out.as_str()), (Some(1), ""));
    assert_eq!(
        err,
        "error: not_found\nmessage: \"io: failed to read src/missing\"\ncauses[1]: No such file or directory (os error \
         2)\nexit_code: 1\n"
    );
}

#[test]
fn definition_reports_a_file_no_analyzer_reads_with_the_not_found_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.md"), "validatePrice\n").unwrap();
    let (code, _, err) = run(dir.path(), &["definition", "validatePrice", "notes.md"]);
    assert_eq!(code, Some(1));
    assert_eq!(
        err,
        "error: not_found\nmessage: \"name_not_found: no declaration named `validatePrice` found\"\nexit_code: 1\n\
         help[2]: \"no file holds `validatePrice`: names are case-sensitive and test files are read only with --tests; \
         monokl search validatePrice finds similar names\",\"1 file skipped: no analyzer for this file: notes.md\"\n"
    );
}

#[test]
fn definition_quotes_an_extract_target_the_shell_would_split() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("cart.rs"), "struct Cart;\n\nimpl Display for Cart {}\n").unwrap();
    let (code, out, _) = run(dir.path(), &["definition", "Display for Cart"]);
    assert_eq!(
        (code, out.as_str()),
        (
            Some(0),
            "definition[1]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature}:\n  \
             cart.rs,3,3,impl,null,impl Display for Cart\n\
             help[1]: \"whole code: monokl extract 'cart.rs:Display for Cart'\"\n"
        )
    );
}

#[test]
fn definition_refuses_an_empty_name_as_a_usage_error() {
    let (code, out, err) = run(&fixture("small-ts"), &["definition", " "]);
    assert_eq!((code, out.as_str()), (Some(2), ""));
    assert!(err.contains("the name is empty"), "got: {err}");
}

const REFS_HINT: &str = "matched by name, not resolved; uses in other blocks first, then top-level lines, then inside";

#[test]
fn refs_lists_each_line_that_uses_a_name_by_its_block_uses_first_and_the_declaration_last() {
    assert_eq!(
        run(&fixture("small-ts"), &["refs", "validatePrice"]),
        (
            Some(0),
            format!(
                "refs[6]{{file,line,block,text}}:\n  \
                 src/components/Button.tsx,12,function Button,const priceValid = price === undefined || \
                 validatePrice(price).valid;\n  \
                 src/hooks/useCart.ts,15,function useCart,const result = validatePrice(item.price);\n  \
                 src/components/Button.tsx,2,null,\"import {{ validatePrice }} from '../utils/validation';\"\n  \
                 src/hooks/useCart.ts,2,null,\"import {{ validatePrice }} from '../utils/validation';\"\n  \
                 src/index.ts,4,null,\"export {{ validatePrice }} from './utils/validation';\"\n  \
                 src/utils/validation.ts,8,function validatePrice,\"export function validatePrice(price: number): \
                 ValidationResult {{\"\n\
                 help[1]: \"{REFS_HINT} `validatePrice` itself\"\n"
            ),
            String::new()
        )
    );
}

#[test]
fn refs_of_a_name_that_is_only_imported_and_called_lists_those_lines() {
    let (code, out, _) = run(&fixture("small-ts"), &["refs", "useState"]);
    assert_eq!(
        (code, out),
        (
            Some(0),
            format!(
                "refs[2]{{file,line,block,text}}:\n  \
                 src/hooks/useCart.ts,12,function useCart,\"const [items, setItems] = useState<CartItem[]>([]);\"\n  \
                 src/hooks/useCart.ts,1,null,\"import {{ useState }} from 'react';\"\n\
                 help[1]: \"{REFS_HINT} `useState` itself\"\n"
            )
        )
    );
}

#[test]
fn refs_of_a_name_declared_in_two_files_lists_both_files() {
    let (code, out, _) = run(&fixture("symbols"), &["refs", "Store"]);
    assert_eq!(
        (code, out),
        (
            Some(0),
            format!(
                "refs[2]{{file,line,block,text}}:\n  \
                 members.rs,19,interface Store,\"pub trait Store {{\"\n  \
                 members.ts,40,variable Store,\"const Store = class {{\"\n\
                 help[1]: \"{REFS_HINT} `Store` itself\"\n"
            )
        )
    );
}

#[test]
fn refs_leaves_out_test_code_with_a_count_unless_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let source = "pub fn total() -> u64 {\n    0\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn sums() {\n        \
                  assert_eq!(super::total(), 0);\n    }\n}\n";
    std::fs::write(dir.path().join("lib.rs"), source).unwrap();
    let (code, out, _) = run(dir.path(), &["refs", "total"]);
    assert_eq!(
        (code, out),
        (
            Some(0),
            format!(
                "refs[1]{{file,line,block,text}}:\n  \
                 lib.rs,1,function total,\"pub fn total() -> u64 {{\"\n\
                 help[2]: \"{REFS_HINT} `total` itself\",\"1 more line in test code: --tests\"\n"
            )
        )
    );
    let (code, out, _) = run(dir.path(), &["refs", "total", "--tests"]);
    assert_eq!(
        (code, out),
        (
            Some(0),
            format!(
                "refs[2]{{file,line,block,text}}:\n  \
                 lib.rs,9,function sums,\"assert_eq!(super::total(), 0);\"\n  \
                 lib.rs,1,function total,\"pub fn total() -> u64 {{\"\n\
                 help[1]: \"{REFS_HINT} `total` itself\"\n"
            )
        )
    );
}

#[test]
fn refs_of_a_name_only_in_comments_and_strings_is_not_found_and_says_where_it_is() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.ts"), "// price\nexport const label = 'price';\n").unwrap();
    assert_eq!(
        run(dir.path(), &["refs", "price"]),
        (
            Some(1),
            String::new(),
            "error: not_found\nmessage: \"name_not_found: no identifier `price` found\"\nexit_code: 1\n\
             help[1]: 1 file holds `price` only in comments or strings; rg -nw price shows the lines\n"
                .to_owned()
        )
    );
}

#[test]
fn refs_of_a_missing_name_is_not_found() {
    let (code, out, err) = run(&fixture("small-ts"), &["refs", "formatMoney"]);
    assert_eq!((code, out.as_str()), (Some(1), ""));
    assert_eq!(
        err,
        "error: not_found\nmessage: \"name_not_found: no identifier `formatMoney` found\"\nexit_code: 1\n\
         help[1]: \"no file holds `formatMoney`: names are case-sensitive and test files are read only with --tests; \
         monokl search formatMoney finds similar names\"\n"
    );
}

#[test]
fn refs_pages_by_tokens_and_names_the_next_offset() {
    let (code, out, _) = run(&fixture("small-ts"), &["refs", "validatePrice", "--max-tokens", "60", "--offset", "1"]);
    assert_eq!(
        (code, out),
        (
            Some(0),
            format!(
                "refs[2]{{file,line,block,text}}:\n  \
                 src/hooks/useCart.ts,15,function useCart,const result = validatePrice(item.price);\n  \
                 src/components/Button.tsx,2,null,\"import {{ validatePrice }} from '../utils/validation';\"\n\
                 totalCount: 6\n\
                 help[2]: \"showing 2 of 6; next: --offset 3\",\"{REFS_HINT} `validatePrice` itself\"\n"
            )
        )
    );
}

#[test]
fn refs_shows_a_window_of_a_long_line_around_the_use() {
    let dir = tempfile::tempdir().unwrap();
    let line = format!("export const a = [{}price, {}];\n", "1, ".repeat(100), "2, ".repeat(100));
    std::fs::write(dir.path().join("a.ts"), format!("const price = 1;\n{line}")).unwrap();
    let (code, out, _) = run(dir.path(), &["refs", "price"]);
    assert_eq!(code, Some(0));
    let row = out.lines().nth(1).unwrap();
    let text = row.trim_start().strip_prefix("a.ts,2,variable a,\"").unwrap().strip_suffix('"').unwrap();
    // 40 characters before the use and 160 in all, so the use is in view.
    assert_eq!(text, format!("…{} price, {}2,…", " 1,".repeat(13), "2, ".repeat(37)));
}

#[test]
fn refs_refuses_a_name_that_is_not_an_identifier_as_a_usage_error() {
    for name in ["a b", "1a", "a.b", ""] {
        let (code, out, err) = run(&fixture("small-ts"), &["refs", name]);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{name}");
        assert!(err.contains("not an identifier") || err.contains("the name is empty"), "{name}: {err}");
    }
}

#[test]
fn help_lists_definition_and_refs() {
    let (code, out, _) = run(&fixture("small-ts"), &["--help"]);
    assert_eq!(code, Some(0));
    assert!(out.contains("definition    Lists the blocks that declare a name"), "got: {out}");
    assert!(out.contains("refs          Lists the lines that use a name as an identifier"), "got: {out}");
    for command in ["definition", "refs"] {
        let (code, out, _) = run(&fixture("small-ts"), &[command, "--help"]);
        assert_eq!(code, Some(0));
        for flag in ["[PATHS]...", "--tests", "--no-ignore", "--language", "--offset <N>", "--max-tokens", "--timeout"]
        {
            assert!(out.contains(flag), "{command} {flag}: {out}");
        }
    }
}
