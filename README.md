<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/hero-dark.png">
    <img src="assets/brand/hero-light.png" alt="monokl, an Orin DX tool" width="360">
  </picture>
</p>

<p align="center">
  <b>AST-aware code search for TypeScript, JavaScript and Rust.</b><br />
  <i>Built for AI coding agents, not humans reading a terminal.</i>
</p>

> **Status: early.** `monokl search`, `monokl symbols`, `monokl extract`, `monokl definition`, `monokl refs` and `monokl count-tokens` work today for TypeScript, JavaScript and Rust. `definition` and `refs` match by name; resolving a name to one symbol, and dependents, are designed (see [`docs/spec/`](docs/spec/README.md)) but not built yet.

---

## What you get

Grep finds text. Embeddings find _vibes_. monokl parses your code with a compiler-grade parser ([OXC](https://oxc.rs) for TypeScript and JavaScript, [rust-analyzer's syntax crate](https://crates.io/crates/ra_ap_syntax) for Rust), so a search returns the **function, class, struct, trait or type** that matches, not a line number to open and read.

- **Whole code units, best first.** Results are ranked, with functions, classes and methods ahead of imports and re-exports. A search for `format price` puts `formatCurrency` and `validatePrice` first, because names are split on `camelCase`, `snake_case` and acronyms before matching. A block whose own name holds query words ranks above one that only uses them in its body. A match in a file whose matching lines hold more of the query's words ranks above the same match in a file that holds fewer. A match in a file whose path holds query words ranks higher, and a match under `docs/`, `examples/`, `benches/` and similar directories ranks lower while a source file also matches.
- **A small query language.** Plain words, `"quoted phrases"`, `+required` and `-excluded` terms, and `regex:` patterns. See [Writing a query](#writing-a-query).
- **Your project's rules apply.** Files that `.gitignore` or `.ignore` exclude, hidden files, test files, Rust items under `#[cfg(test)]` or `#[test]` and binary files are skipped by default, and each has a flag to include it. A source file skipped as binary is counted in the output. Symlinks below the search path are not followed, and the output counts them. A directory whose `.gitignore` or `.ignore` is over 64 KiB or is not a regular file is not searched, and the file is reported.
- **Output sized for an agent's context.** Results are a compact table with paths relative to where you ran it, capped by default at the limits in [Options](#options). When something is cut, the output says how many more matched and suggests raising the cap or narrowing the query.
- **Predictable.** The same search on the same files gives the same output, in the same order, every time. A bad pattern fails the whole search with a clear error instead of being quietly dropped.
- **Hard to break.** A file with syntax errors is searched for whatever parsed. A pathologically deep file is reported as degraded instead of crashing the search. An unreadable directory doesn't stop the rest of the search.

## Install

**Prebuilt binary**, attached to each [GitHub release](https://github.com/orin-dx/monokl/releases) (tag `monokl@<version>`):

```
curl -sL "https://github.com/orin-dx/monokl/releases/download/monokl@<version>/monokl-<target>.tar.gz" | tar -xz
```

Targets: `aarch64-apple-darwin`, `x86_64-apple-darwin`, `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-gnu`.

**cargo**, built from source:

```
cargo install monokl
```

## Try it

Search a directory (the default is the current one):

```
$ monokl search "format price" src/
search[3]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature,snippet,relevance}:
  src/utils/format.ts,1,3,function,null,"function formatCurrency(amount: number, currency: string = 'USD'): string","2: return new Intl.NumberFormat('en-US', { style: 'currency', currency }).format(amount);",100
  src/utils/validation.ts,8,12,function,null,"function validatePrice(price: number): ValidationResult","9: if (price < 0) return { valid: false, message: 'Price cannot be negative' };\n+1 more",94
  src/index.ts,3,3,other,null,null,"3: export { formatCurrency, truncateString } from './utils/format';",30
totalCount: 10
help[1]: "showing 3 of 10; --min-score 0 for the 7 rows below relevance 30, or refine with +term/-term"
```

Each row is one match: where it is (`file`, `lineStart`, `lineEnd`), what it is (`nodeKind`: function, class, method, interface, type alias and so on), what holds it (`parent`), its signature, the lines in it that matched (`snippet`), and its `relevance`: the row's score as a whole percent of the top row's score, so the top row is 100 and a row at 50 scores half as well. Rows are in rank order, best first. When no row holds a ranked word, as for a query of only stop words such as `return` or only `regex:` terms, every row shows 100, rows are in path order and a `help` line says so. `relevance` compares the rows of one query; it is not a number to compare across queries. Output uses [TOON](https://github.com/toon-format/spec), a table format that costs fewer tokens than JSON.

**How many rows.** The default output is lean. A row is kept when it scores at least 0.3 times the top row (`--min-score`), which is a `relevance` of 30, however few rows that leaves (the top row is always kept), and at most 20 are printed (`--max-results`). When rows were cut, `totalCount` holds how many matched and the `help` line names the flag that brings them back: `showing 3 of 10; --min-score 0 for the 7 rows below relevance 30, or refine with +term/-term`. To page through rows the cap or the budget left out, add `--offset N`: it skips the first N rows of the same ranking and prints the next page under the same cut and caps, and a help line such as `showing 8 of 31; next: --offset 8, or refine with +term/-term` names the next value. To get the output of earlier versions, which printed up to 50 rows with up to three snippet lines each, run `--min-score 0 --max-results 50 --snippet-lines 3`.

A method, a constructor, or a class property holding an arrow function or a function expression gets a row of its own when it spans three lines or more and its class is declared at the top level of the file or exported. So does a method, getter, setter, or a property holding an arrow function or a function expression, of an object literal that is assigned to a top-level `const`, `let` or `var`, or is the `export default` value, also through `as`, `satisfies` or parentheses. Its `parent` is `class Foo` for a class member and `variable api` for the members of `const api = { ... }` (`other default` for `export default { ... }`), and `nodeKind` is `method`, `constructor` or `property`; `parent` is `null` on every other row. A line that matched inside a member is shown on the member's row only, and the class's or object's row appears when it has a match outside its members, such as its name. Shorter members, members of an anonymous class, of an interface, of an object literal anywhere else (inside a function, a call or `module.exports = { ... }`) and functions nested inside a member are still reached through the row that holds them.

The `snippet` is the lines of the block that matched, each with its line number and cut at 160 characters. It shows the first matching line by default, then counts the rest (`+1 more`); `--snippet-lines N` shows up to three. A line is left out when the signature column already shows all of it, wherever it is in the block (the lines of a signature that spans several, or the signature line below a Rust item's attributes or doc comments), so the snippet is `null` when the signature is the only match. A line that says more than the signature stays in, such as a decorator, the start of an arrow function's body or a body on the same line. A code line is shown before a comment or attribute line (a Rust doc comment, a `#[...]` attribute), which is shown only when no code line matched or the line limit leaves room. A Rust signature ends before its `where` clause and says `where …` in its place; a line of the clause that matched is a snippet line, after the code lines. To read the whole block, open the file at `lineStart`–`lineEnd`. Under the table, `help` lines report files that were skipped, degraded (syntax errors, too deep to parse) or read lossily (invalid UTF-8), a partial result, hit lines that were cut, and a query with no positive terms.

A cell over 200 characters, in practice a long signature, keeps 199 of them and ends in `…`, and a `truncated[N]{row,field,removed}:` block after the rows lists each cut: the 0-based row of the page, the column and how many characters were removed.

A Rust example, with `src/ledger.rs` holding `quote` (a `where` clause, a doc comment and an attribute) and `total`, and `src/long.rs` holding `settle_ledger`, a function with fourteen `u64` arguments:

```
$ monokl search "quote ledger" .
search[3]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature,snippet,relevance}:
  src/ledger.rs,1,8,function,null,"pub fn quote<T>(ledger: T) -> u64 where …","7: ledger.total()\n+2 more",100
  src/long.rs,1,3,function,null,"pub fn settle_ledger(argument_0: u64, argument_1: u64, argument_2: u64, argument_3: u64, argument_4: u64, argument_5: u64, argument_6: u64, argument_7: u64, argument_8: u64, argument_9: u64, argument…",null,7
  src/ledger.rs,10,13,function,null,"pub fn total(ledger: &Ledger) -> u64","12: ledger.sum()\n+1 more",7
truncated[1]{row,field,removed}:
  1,symbolSignature,70
```

`quote` starts at its attribute and doc comment (line 1), its signature stops before `where`, and the snippet shows the matching body line, not the doc comment.

## For agents

1. Call `monokl search` once with 3 to 5 guesses of what the code is called, mostly identifiers and likely function or type names, all in one query: `monokl search "parseConfig ConfigError loadConfig config" <dir>`. Words are ORed, so a row matches any guess, and a block whose declared name holds a guess ranks higher. Put every guess in the one call, not one call per guess. Each row is a whole function, class or type with its file and line range, so the table usually answers without opening files.
2. Read `relevance`: the top row is 100 and a row at 20 scores a fifth as well. Rows far below the top are usually noise.
3. When `help` says `next: --offset N`, run the same query with `--offset N` for the next page. Pages of one query do not overlap.
4. When `help` says `--min-score 0 for the N rows below relevance P`, add `--min-score 0` to see those rows too. The order and the offsets stay the same.
5. Narrow with `+term`, `-term` or `--language`. Add `--tests` to search test files.
6. Read only the row you need: `monokl extract FILE:LINE` with the row's `file` and `lineStart` prints that whole block (see [Reading one block](#reading-one-block)). `search: []` followed by `totalCount: 0` with exit 0 means nothing matched.
7. When you know the name, skip the search: `monokl definition NAME` says where it is declared and `monokl refs NAME` where it is used (see [Finding a name](#finding-a-name)).

## Listing a file's symbols

`monokl symbols <FILE>...` lists what the files declare, so an agent can see what a file holds without reading it:

```
$ monokl symbols src/utils/validation.ts src/hooks/useCart.ts
symbols[5]{file,lineStart,lineEnd,nodeKind,parent,name,symbolSignature}:
  src/hooks/useCart.ts,5,9,interface,null,CartItem,null
  src/hooks/useCart.ts,11,25,function,null,useCart,function useCart()
  src/utils/validation.ts,3,6,interface,null,ValidationResult,null
  src/utils/validation.ts,8,12,function,null,validatePrice,"function validatePrice(price: number): ValidationResult"
  src/utils/validation.ts,14,14,typeAlias,null,PriceValidator,null
```

- **What is listed.** Every named declaration the file makes at its top level, in a namespace or in a module: functions, classes, interfaces, type aliases, enums, variables, namespaces, Rust structs, traits, impls, macros and modules. Also every named member of a class, `impl` or trait, of any length and with or without a body (methods, constructors, properties, associated constants and types), the function-valued members of an object literal, and the members of a class expression bound to a name, with `parent` naming their holder. This is more than `monokl search` splits into rows: a short member, for one, is a row here but is found through its holder there. A namespace inside a namespace is listed, but not what it declares. A declaration inside a function body is not listed, nor is a re-export, an anonymous default export or a destructuring declaration, which declare no name; `monokl search` still finds them.
- **Order.** By file path, then by the line a symbol starts on, a holder before its members. A file named twice, under any spelling, is listed once. Paths print relative to where you ran it.
- **Tests.** Rust items under `#[cfg(test)]` or `#[test]` are listed with `--tests`. A test file you name is listed either way.
- **Size.** `--max-tokens N` (default 20,000) caps the printed rows. When rows are left out, `totalCount` says how many there are and a `help` line names the next `--offset N`; the last page says `last page`.
- **Skipped files.** A directory, a file of another language and a file over 4 MiB are not read, and a `help` line names each one. A file with syntax errors is listed with what parsed and reported as degraded.
- **Errors.** A file that does not exist fails the whole command with `error: not_found` and exit 1, before any file is read. No file at all is a usage error (exit 2).

## Reading one block

`monokl extract <FILE:NAME|FILE:LINE>...` prints the whole source of the blocks you name, so an agent can read one function without the rest of its file:

```
$ monokl extract src/utils/format.ts:truncateString src/utils/validation.ts:9
extract[2]{file,lineStart,lineEnd,nodeKind,parent,name,code}:
  src/utils/format.ts,5,8,function,null,truncateString,"export function truncateString(str: string, maxLength: number): string {\n  if (str.length <= maxLength) return str;\n  return str.slice(0, maxLength - 3) + '...';\n}"
  src/utils/validation.ts,8,12,function,null,validatePrice,"export function validatePrice(price: number): ValidationResult {\n  if (price < 0) return { valid: false, message: 'Price cannot be negative' };\n  if (price > 1_000_000) return { valid: false, message: formatCurrency(1_000_000) + ' is the maximum' };\n  return { valid: true };\n}"
```

- **By name.** `FILE:NAME` prints every block in the file that declares `NAME`, as `monokl symbols` lists it: a Rust struct and its `impl`, or `new` in two impls, are both printed, and `parent` tells them apart.
- **By line.** `FILE:LINE` prints the innermost block that holds the line, counted from 1: a line inside a method prints the method, not its class. Take the line from a `monokl search` row.
- **What prints.** `code` is the block's exact text from the file, with line breaks shown as `\n`. A block named by two targets prints once. Rows are in file path order, then by the line a block starts on. Test code is included.
- **Size.** `--max-tokens N` (default 20,000) caps the printed rows. A block is never cut: when the next one does not fit, a `help` line names the next `--offset N`, or `--max-tokens N` when a single block is larger than the budget.
- **Skipped files.** A directory, a file of another language, a file over 4 MiB and a file with syntax errors are reported in a `help` line, as for `monokl symbols`.
- **Errors.** A name or line that matches no block fails the command with `error: not_found` and exit 1, and a `help` line suggests `monokl symbols FILE --tests` to see what the file declares. A file that does not exist fails the same way. A target with no `:NAME` or `:LINE`, or line 0, is a usage error (exit 2). The target splits at its first `:`.

## Finding a name

`monokl definition NAME [PATH]...` lists the blocks that declare a name, and `monokl refs NAME [PATH]...` the lines that use it. Both search the current directory by default, read only the files whose text holds the name, and keep no index between runs.

```
$ monokl definition validatePrice
definition[1]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature}:
  src/utils/validation.ts,8,12,function,null,"function validatePrice(price: number): ValidationResult"
help[1]: "whole code: monokl extract src/utils/validation.ts:validatePrice"

$ monokl refs validatePrice
refs[6]{file,line,block,text}:
  src/components/Button.tsx,12,function Button,const priceValid = price === undefined || validatePrice(price).valid;
  src/hooks/useCart.ts,15,function useCart,const result = validatePrice(item.price);
  src/components/Button.tsx,2,null,"import { validatePrice } from '../utils/validation';"
  src/hooks/useCart.ts,2,null,"import { validatePrice } from '../utils/validation';"
  src/index.ts,4,null,"export { validatePrice } from './utils/validation';"
  src/utils/validation.ts,8,function validatePrice,"export function validatePrice(price: number): ValidationResult {"
help[1]: "matched by name, not resolved; uses in other blocks first, then top-level lines, then inside `validatePrice` itself"
```

- **Matched by name, not resolved.** Both compare spelling, case included. Two unrelated declarations with one name are both listed, a local variable or a property with the name is a reference, and a use through an alias or a re-export under another name is not. The `help` line of `refs` says so on every run.
- **What `definition` lists.** The blocks `monokl symbols` lists whose name is `NAME`: a Rust struct and its `impl` are both listed, `new` in ten impls is listed ten times, and `parent` tells them apart. A Rust impl's name is its type's (`Cart`), or `Display for Cart` for a trait impl. An import, a parameter, a variable inside a function and an item inside a macro call such as `cfg_rt! { ... }` are not declarations here. Rows show the signature, not the code, and a `help` line gives the `monokl extract` command that prints the listed blocks whole.
- **What `refs` lists.** One row per line where `NAME` is an identifier: a call, a type, an import, a property or field, a JSX tag, a Rust path or a macro argument. A comment, a doc comment, a string and template text are not. `block` is the innermost named block holding the line, and the `text` is the line without its indentation, or 160 characters around the use on a longer line. Rows come in three groups, each by file path, then block, then line: uses inside other blocks first, then lines outside every block (imports, re-exports), then the lines inside the declarations of `NAME` itself.
- **Tests.** Test files and Rust test code are read only with `--tests`. `refs` counts the lines it left out in test code in a `help` line.
- **Size and limits.** `--max-tokens N` (default 20,000) caps a page and `--offset N` prints the next one, as for `monokl symbols`. `--no-ignore`, `--language` and `--timeout` work as they do for `monokl search`, and so do the limits on file size, file count, nesting and time, the 5 s hard stop after a timeout included.
- **Errors.** A name that nothing declares, or that no line uses outside comments and strings, fails with `error: not_found` and exit 1. Its `help` line says how many files hold the text and what to try: `monokl refs NAME` for a name that is only imported or used, `monokl search NAME` for a name no file holds. A partial result after a timeout prints its rows, or none, with the warning instead. A path that does not exist fails the same way. An empty name, or for `refs` a name that is not one identifier (letters, digits, `_` and `$`), is a usage error (exit 2).

## Counting tokens

`monokl count-tokens <FILE>...` estimates what reading files would cost, the same way `--max-tokens` counts: one token per three bytes, rounded up. `--stdin` counts standard input instead.

```
$ monokl count-tokens src/utils/format.ts src/utils/validation.ts
tokens[2]{file,tokens}:
  src/utils/format.ts,113
  src/utils/validation.ts,156
totalTokens: 269
```

Files are counted by size and never read, in the order you name them. A directory, or anything else that is not a regular file (a FIFO, `/dev/stdin`, `<(cmd)`), is reported in a `help` line; pipe it to `--stdin` instead. A file that does not exist fails with `error: not_found` and exit 1. Naming files together with `--stdin`, or neither, is a usage error (exit 2).

## Writing a query

| You write | It means |
| --- | --- |
| `format price` | Code that mentions either word, ranked by how well it matches |
| `"format price"` | The exact phrase |
| `+cart` | Files must mention `cart` |
| `-Button` | Skip files that mention `Button` |
| `regex:use[A-Z]\w+` | Lines matching a regular expression |
| `regex:"a pattern with spaces"` | A regular expression with whitespace, quoted. `+` and `-` work in front of `regex:` too |
| `--exact` | Treat the whole query as one literal, operators and quotes included |

Words are ORed: there is no `OR` to write, and several guesses go in one query (`"parseConfig loadConfig ConfigError"`). Matching ignores case. A `-term` removes whole files, not single results. If one query mixes terms, `+cart -Button` finds code in files that mention `cart` but never `Button`:

```
$ monokl search "+cart -Button" .
search[2]{file,lineStart,lineEnd,nodeKind,parent,symbolSignature,snippet,relevance}:
  src/hooks/useCart.ts,11,25,function,null,function useCart(),"12: const [items, setItems] = useState<CartItem[]>([]);\n+1 more",100
  src/hooks/useCart.ts,5,9,interface,null,null,"5: export interface CartItem {",25
```

## Options

| Flag | Default | What it does |
| --- | --- | --- |
| `--min-score FRACTION` | 0.3 | Drop the rows scoring below this fraction of the top row's score, which are the rows whose `relevance` is below 100 times it (a row within half a point of the line rounds up onto it), but never the top row. `0` turns the cut off; `1` keeps only the rows that tie with the top. Outside 0 to 1 is a usage error (exit 2) |
| `--max-results N` | 20 | Most results to print. It applies after `--min-score`. A page holds at most 125000 rows; past that the help line names the `--offset` of the next page |
| `--offset N` | 0 | Skip the first N rows that pass the cut and print the next page, still bounded by `--max-results` and `--max-tokens`. The cut is measured against the top row of the whole result, so pages of one query do not overlap or skip rows. An offset past the last row prints no rows and a `totalCount`, and exits 0; a non-number is a usage error (exit 2) |
| `--max-tokens N` | 20,000 | Most estimated tokens (one per three bytes) across the printed rows. The cut is a prefix in rank order and the output says how many rows were cut |
| `--snippet-lines N` | 1 | Most matching lines each row's `snippet` shows, 0 to 3; the rest are counted. `0` prints no snippet, so a variable or type row, which has no signature, shows no declaration text. Above 3 is a usage error (exit 2) |
| `--exact` | off | Treat the whole query as one literal term, operators and quotes included |
| `--tests` | off | Also search test files: anything under `test/`, `tests/`, `__tests__/` or `spec/`, and `*.test.*` and `*.spec.*` in any searchable extension (`ts`, `tsx`, `js`, `jsx`, `mjs`, `cjs`, `mts`, `cts`). Also searches Rust files named `tests.rs`, `test.rs`, `*_tests.rs` or `*_test.rs` (the usual out-of-line `mod tests;`) and Rust items under `#[cfg(test)]` or `#[test]` |
| `--no-ignore` | off | Also search hidden files and files that `.gitignore` or `.ignore` exclude, in the search path or its parent directories |
| `--language L` | all | Search one language only: `typescript`, `javascript` or `rust`, chosen by file extension: `.ts .tsx .mts .cts`, `.js .jsx .mjs .cjs` or `.rs`. Any other value is a usage error (exit 2) that lists these three |
| `--timeout SECONDS` | 30 | Stop after this many seconds and print what was found so far. `0` means no limit. Fractions are accepted (`0.5`) |

## Limits

- **Time.** When `--timeout` expires the output says `partial result: 30 s timeout expired after analyzing 120 of 900 files` (or `searching`, when the text search itself ran out of time). The exit code is still 0. A partial result is the only output that can differ between runs, because which files are reached depends on how fast the machine is. At least one batch of files is always processed, so a very small timeout still returns something. A `-term` exclusion applies only to the files that were reached. The timeout is checked between files, so a file that takes long to read or parse, or the directory walk that lists the files, can hold a search past it. 5 s after the timeout such a search is stopped, as is a `monokl definition` or `monokl refs` (which then says `lookup`): the output has no rows and a `partial result: ... so it was stopped and none of what it found is shown` line, and the exit code is 0.
- **File size.** A file over 4 MiB is not read. The output says `2 files skipped: over 4 MiB: a.ts, b.ts`. Source that large is generated or bundled; reading it costs about 2.5 times its size in memory.
- **Nesting.** A file nested deeper than 16,384 levels (TypeScript, JavaScript) or 256 (Rust) is not parsed. The output reports it as degraded.
- **Files.** At most 100,000 matching files are examined. The output says how many matched and suggests narrowing the query or path.
- **Line length.** Only the first 4,096 bytes of a matching line are kept for matching terms against the line. A longer line still matches as a whole, and the output counts the lines it cut. A required term (`+term`) that appears only past that point in a line is not seen.

## Errors and exit codes

- **0:** the command ran, even if nothing matched (you get `search: []` and `totalCount: 0`). The exceptions are `monokl extract`, where a name or line that matches no block exits 1, and `monokl definition` and `monokl refs`, where a name that is not found exits 1.
- **1:** the command failed, for example an invalid regular expression, a directory or file that doesn't exist, an `extract` target that names no block, or a `definition` or `refs` name that is not found. The error is printed on stderr in the same compact format, with the cause.
- **2:** the command line itself was wrong.

## Language support

| Language | Status |
| --- | --- |
| TypeScript, JavaScript (`.ts`, `.tsx`, `.js`, `.jsx`, `.mjs`, `.cjs`, `.mts`, `.cts`; not `.d.ts`) | Search works today |
| Rust (`.rs`) | Search works today. Functions, structs, unions, enums, traits, type aliases, consts and statics, `macro_rules!` macros and inline modules are blocks, as are `impl` blocks and the methods in them and in traits (when 3 lines or more), item-position macro calls (`thread_local! { ... }`, `lazy_static! { ... }`) and `extern` blocks; modules declared in another file, `use` declarations and `extern crate` are not |
| Python, Go, Java | Designed, not built |

## Why

Existing code-search-for-agents tools are either fast but fuzzy (grep, embeddings) or precise but heavy (a full language server, a persistent daemon). monokl aims at the middle: real AST parsing without a language server, and no persistent index to keep warm. See [ARCHITECTURE.md](ARCHITECTURE.md) for how, and [PRINCIPLES.md](PRINCIPLES.md) for why.

## Docs

| File | Covers |
| --- | --- |
| [ARCHITECTURE.md](ARCHITECTURE.md) | How it's built, in prose |
| [PRINCIPLES.md](PRINCIPLES.md) | Design tenets and non-goals |
| [CONTRIBUTING.md](CONTRIBUTING.md) | How to work on this repo |
| [`docs/architecture/`](docs/architecture/README.md) | One topic doc per subsystem |
| [`docs/adr/`](docs/adr/README.md) | Architecture decision records |
| [`docs/spec/`](docs/spec/README.md) | The full specification, including what's still to build |
| [AGENTS.md](AGENTS.md) | Guidance for AI coding agents working in this repo |

## Name

Monokl (MON-oh-kl) — from _monocle_, a single precision lens for close examination. The binary is `monokl`.

## License

FSL-1.1-MIT — Functional Source License, converting to MIT two years after each release. See [`LICENSE`](LICENSE).
