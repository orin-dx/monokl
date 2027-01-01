use proptest::prelude::*;

use super::*;

/// The tokenizer as first written, char by char with a `String` per word: the plain statement of the rules that
/// [`tokenize`] implements in one pass over bytes.
mod oracle {
    use super::STOP_WORDS;

    pub(super) fn tokenize(input: &str) -> Vec<String> {
        let chars: Vec<char> = input.chars().collect();
        let mut words = Vec::new();
        let mut word = String::new();
        for (idx, &ch) in chars.iter().enumerate() {
            if !ch.is_ascii_alphanumeric() {
                push_word(&mut words, &mut word);
                continue;
            }
            let prev = idx.checked_sub(1).and_then(|prev| chars.get(prev)).copied();
            let next = chars.get(idx + 1).copied();
            if prev.is_some_and(|prev| starts_word(prev, ch, next)) {
                push_word(&mut words, &mut word);
            }
            word.push(ch.to_ascii_lowercase());
        }
        push_word(&mut words, &mut word);
        words.retain(|word| word.len() >= 2 && !STOP_WORDS.contains(&word.as_str()));
        words
    }

    fn starts_word(prev: char, ch: char, next: Option<char>) -> bool {
        (prev.is_ascii_lowercase() && ch.is_ascii_uppercase())
            || (prev.is_ascii_uppercase()
                && ch.is_ascii_uppercase()
                && next.is_some_and(|next| next.is_ascii_lowercase()))
            || (prev.is_ascii_digit() && ch.is_ascii_alphabetic())
    }

    fn push_word(words: &mut Vec<String>, word: &mut String) {
        if !word.is_empty() {
            words.push(std::mem::take(word));
        }
    }

    pub(super) fn tokenize_source(source: &str) -> Vec<String> {
        source
            .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
            .filter(|fragment| !fragment.is_empty())
            .flat_map(tokenize)
            .collect()
    }
}

/// Identifier-like text: case and digit transitions, acronyms, separators, stop words in any case, and non-ASCII
/// letters, marks and symbols next to ASCII ones.
fn identifier_text() -> impl Strategy<Value = String> {
    let pieces = vec![
        "a",
        "b",
        "z",
        "A",
        "B",
        "Z",
        "x",
        "X",
        "0",
        "1",
        "9",
        "_",
        "-",
        ".",
        " ",
        "\n",
        "(",
        "$",
        "get",
        "Get",
        "GET",
        "the",
        "THE",
        "interface",
        "Interface",
        "INTERFACE",
        "return",
        "fn",
        "self",
        "Self",
        "use",
        "id",
        "ID",
        "XML",
        "Parser",
        "http2",
        "HTTP",
        "v8",
        "utf8",
        "\u{e9}",
        "\u{c9}",
        "\u{df}",
        "\u{130}",
        "\u{131}",
        "\u{212a}",
        "\u{301}",
        "\u{65e5}",
        "\u{1f600}",
        "\u{feff}",
        "\u{fffd}",
        "\u{ff21}",
    ];
    prop::collection::vec(prop::sample::select(pieces), 0..40).prop_map(|pieces| pieces.concat())
}

fn assert_well_formed(tokens: &[String]) -> Result<(), TestCaseError> {
    for token in tokens {
        prop_assert!(token.len() >= 2, "short token {token:?}");
        prop_assert!(
            token.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
            "token {token:?} is not lowercase ASCII alphanumeric"
        );
        prop_assert!(!STOP_WORDS.contains(&token.as_str()), "stop word {token:?}");
    }
    let joined = tokens.concat();
    prop_assert!(joined.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit()), "separator in {joined:?}");
    Ok(())
}

proptest! {
    #[test]
    fn tokenize_yields_only_lowercase_alphanumeric_non_stop_words(input in "\\PC{0,40}") {
        assert_well_formed(&tokenize(&input))?;
    }

    #[test]
    fn tokenize_source_yields_only_lowercase_alphanumeric_non_stop_words(input in "[ -~\\n\u{e9}\u{65e5}]{0,60}") {
        assert_well_formed(&tokenize_source(&input))?;
    }

    #[test]
    fn tokenize_gives_what_the_char_by_char_tokenizer_gives(input in identifier_text()) {
        prop_assert_eq!(tokenize(&input), oracle::tokenize(&input));
    }

    #[test]
    fn tokenize_gives_what_the_char_by_char_tokenizer_gives_on_any_text(input in "\\PC{0,60}") {
        prop_assert_eq!(tokenize(&input), oracle::tokenize(&input));
    }

    #[test]
    fn tokenize_source_gives_what_tokenizing_each_fragment_gives(input in identifier_text()) {
        prop_assert_eq!(tokenize_source(&input), oracle::tokenize_source(&input));
    }

    #[test]
    fn tokenize_source_gives_what_tokenizing_each_fragment_gives_on_any_text(input in "\\PC{0,60}") {
        prop_assert_eq!(tokenize_source(&input), oracle::tokenize_source(&input));
    }
}
