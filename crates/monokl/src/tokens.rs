//! Identifier tokenizing for BM25: splits camel, Pascal, snake and kebab case into lowercase sub-words.

/// Tokens too common in prose or code to say anything about relevance.
///
/// `use` appears twice; the duplicate is harmless and kept so the list reads as the two groups it came from.
#[rustfmt::skip]
const STOP_WORDS: &[&str] = &[
    "the", "and", "for", "are", "but", "not", "you", "all", "can", "had", "her", "was", "one", "our", "out", "day",
    "get", "has", "him", "his", "how", "its", "may", "new", "now", "old", "see", "two", "use", "way", "who", "did",
    "let", "put", "too", "any",
    // Common code keywords.
    "fn", "var", "const", "mut", "pub", "use", "mod", "impl", "type", "enum", "struct", "trait", "return", "import",
    "export", "from", "default", "class", "extends", "interface",
    // Near-universal Rust tokens.
    "crate", "self", "super", "dyn", "async", "await", "unsafe",
];

/// Splits one identifier into lowercase sub-words, dropping stop words and tokens shorter than 2 characters.
///
/// A new word starts at a lower-to-upper transition, at the last capital of an acronym followed by lowercase
/// (`XMLParser` gives `xml`, `parser`), and at a digit-to-letter transition. A letter-to-digit transition does not
/// split, so `v8` stays whole. Every character other than an ASCII letter or digit is a separator.
///
/// # Examples
///
/// ```
/// use monokl::tokens::tokenize;
///
/// assert_eq!(tokenize("XMLParser"), ["xml", "parser"]);
/// assert_eq!(tokenize("getUserName"), ["user", "name"]);
/// ```
pub fn tokenize(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    tokenize_into(&mut words, input);
    words
}

/// The longest stop word, so a longer word is known not to be one without a lookup.
const LONGEST_STOP_WORD: usize = 9;

/// Appends the words of `input`, as [`tokenize`] gives them, to `words`. Each word kept costs one allocation of its
/// own length and a dropped one costs none.
pub(crate) fn tokenize_into(words: &mut Vec<String>, input: &str) {
    for_each_word(input, &mut |word| {
        words.push(word.iter().map(|&byte| char::from(byte.to_ascii_lowercase())).collect());
    });
}

/// Calls `visit` with each word of `input` that [`tokenize`] keeps, in order and in its original case, in one pass over
/// its bytes and with no allocation. A word is a range of ASCII letters and digits, so every byte of a non-ASCII
/// character is a separator, as the character is.
pub(crate) fn for_each_word(input: &str, visit: &mut impl FnMut(&[u8])) {
    let bytes = input.as_bytes();
    let mut start = None;
    let mut emit = |word: &[u8]| {
        if is_kept(word) {
            visit(word);
        }
    };
    for (idx, &byte) in bytes.iter().enumerate() {
        if !byte.is_ascii_alphanumeric() {
            if let Some(from) = start.take() {
                emit(&bytes[from..idx]);
            }
            continue;
        }
        match start {
            None => start = Some(idx),
            Some(from) => {
                let prev = bytes[idx - 1];
                if starts_word(prev, byte, bytes.get(idx + 1).copied()) {
                    emit(&bytes[from..idx]);
                    start = Some(idx);
                }
            }
        }
    }
    if let Some(from) = start {
        emit(&bytes[from..]);
    }
}

/// Returns whether `byte`, preceded by `prev` and followed by `next`, begins a new sub-word.
fn starts_word(prev: u8, byte: u8, next: Option<u8>) -> bool {
    (prev.is_ascii_lowercase() && byte.is_ascii_uppercase())
        || (prev.is_ascii_uppercase()
            && byte.is_ascii_uppercase()
            && next.is_some_and(|next| next.is_ascii_lowercase()))
        || (prev.is_ascii_digit() && byte.is_ascii_alphabetic())
}

/// Whether `word`, ASCII letters and digits, is a token: at least 2 bytes and not a stop word.
fn is_kept(word: &[u8]) -> bool {
    if word.len() < 2 {
        return false;
    }
    let mut lower = [0; LONGEST_STOP_WORD];
    if let Some(lower) = lower.get_mut(..word.len()) {
        lower.copy_from_slice(word);
        lower.make_ascii_lowercase();
        return !STOP_WORDS.iter().any(|stop| stop.as_bytes() == lower);
    }
    true
}

/// Splits source text on every character other than `[A-Za-z0-9_]` and tokenizes each fragment with [`tokenize`].
///
/// Duplicates are kept in source order, since BM25 needs term frequency.
///
/// # Examples
///
/// ```
/// use monokl::tokens::tokenize_source;
///
/// assert_eq!(tokenize_source("fooBar(fooBar)"), ["foo", "bar", "foo", "bar"]);
/// ```
pub fn tokenize_source(source: &str) -> Vec<String> {
    // `tokenize` ends a word at every character a fragment ends at, and its case transitions look only at letters and
    // digits, which never cross a fragment's edge, so the whole text gives what its fragments give one by one.
    tokenize(source)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("XMLParser", &["xml", "parser"])]
    #[case("getUserName", &["user", "name"])]
    #[case("v8Engine", &["v8", "engine"])]
    #[case("HTTP2Server", &["http2", "server"])]
    #[case("user_id", &["user", "id"])]
    #[case("user-id", &["user", "id"])]
    #[case("THE", &[])]
    #[case("a", &[])]
    #[case("", &[])]
    #[case("parseHTTPResponse", &["parse", "http", "response"])]
    #[case("HTMLElement", &["html", "element"])]
    #[case("ALLCAPS", &["allcaps"])]
    #[case("UserName", &["user", "name"])]
    #[case("base64Encode", &["base64", "encode"])]
    #[case("utf8", &["utf8"])]
    #[case("http2Server", &["http2", "server"])]
    #[case("item42Count", &["item42", "count"])]
    #[case("kebab-case-name", &["kebab", "case", "name"])]
    #[case("SCREAMING_SNAKE", &["screaming", "snake"])]
    #[case("__dunder__", &["dunder"])]
    fn tokenize_splits_on_case_digit_and_separator_transitions(#[case] input: &str, #[case] expected: &[&str]) {
        assert_eq!(tokenize(input), expected);
    }

    #[test]
    fn tokenize_drops_tokens_shorter_than_two_characters() {
        assert_eq!(tokenize("aB"), Vec::<String>::new());
        assert_eq!(tokenize("x_yz"), ["yz"]);
        assert_eq!(tokenize("a1"), ["a1"]);
    }

    #[test]
    fn stop_words_are_the_documented_set() {
        // Written out independently of STOP_WORDS, so changing the list fails here.
        let mut expected = [
            "the",
            "and",
            "for",
            "are",
            "but",
            "not",
            "you",
            "all",
            "can",
            "had",
            "her",
            "was",
            "one",
            "our",
            "out",
            "day",
            "get",
            "has",
            "him",
            "his",
            "how",
            "its",
            "may",
            "new",
            "now",
            "old",
            "see",
            "two",
            "use",
            "way",
            "who",
            "did",
            "let",
            "put",
            "too",
            "any",
            "fn",
            "var",
            "const",
            "mut",
            "pub",
            "mod",
            "impl",
            "type",
            "enum",
            "struct",
            "trait",
            "return",
            "import",
            "export",
            "from",
            "default",
            "class",
            "extends",
            "interface",
            "crate",
            "self",
            "super",
            "dyn",
            "async",
            "await",
            "unsafe",
        ];
        expected.sort_unstable();
        let mut words = STOP_WORDS.to_vec();
        words.sort_unstable();
        words.dedup();
        assert_eq!(words, expected);
    }

    #[test]
    fn tokenize_keeps_a_two_character_non_stop_word() {
        assert_eq!(tokenize("id"), ["id"]);
    }

    #[test]
    fn tokenize_drops_every_stop_word() {
        for word in STOP_WORDS {
            assert_eq!(tokenize(word), Vec::<String>::new(), "kept stop word {word:?}");
        }
    }

    #[rstest]
    #[case("crate")]
    #[case("self")]
    #[case("super")]
    #[case("dyn")]
    #[case("async")]
    #[case("await")]
    #[case("unsafe")]
    fn tokenize_drops_rust_keyword_stop_words(#[case] word: &str) {
        assert_eq!(tokenize(&format!("{word}_value")), ["value"]);
    }

    #[test]
    fn tokenize_matches_stop_words_after_lowercasing() {
        assert_eq!(tokenize("GetTheValue"), ["value"]);
    }

    #[rstest]
    #[case("fooébar", &["foo", "bar"])]
    #[case("naïveCount", &["na", "ve", "count"])]
    #[case("naïveCase", &["na", "ve", "case"])]
    #[case("日本lookup", &["lookup"])]
    #[case("ÀBc", &["bc"])]
    fn tokenize_treats_non_ascii_as_a_separator(#[case] input: &str, #[case] expected: &[&str]) {
        assert_eq!(tokenize(input), expected);
    }

    #[test]
    fn tokenize_source_keeps_duplicates_in_source_order() {
        assert_eq!(tokenize_source("fooBar(fooBar)"), ["foo", "bar", "foo", "bar"]);
    }

    #[rstest]
    #[case("", &[])]
    #[case("   ", &[])]
    #[case("user_id", &["user", "id"])]
    #[case("user_id = user_id", &["user", "id", "user", "id"])]
    #[case("let count = getCount();", &["count", "count"])]
    #[case("a.b.cd", &["cd"])]
    #[case("parse-json", &["parse", "json"])]
    #[case("résuméWriter", &["sum", "writer"])]
    #[case("trailingWord", &["trailing", "word"])]
    fn tokenize_source_splits_on_non_identifier_characters(#[case] input: &str, #[case] expected: &[&str]) {
        assert_eq!(tokenize_source(input), expected);
    }
}

#[cfg(test)]
mod proptests;
