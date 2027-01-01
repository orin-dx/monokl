use super::DocStats;
use crate::tokens::for_each_word;
use crate::types::CodeBlock;

/// Counts a block's BM25 document tokens for `query_terms`: its code's tokens and its signature's, if it has one, as
/// [`tokenize`](crate::tokens::tokenize) gives them. One pass over the text, and no token is stored.
///
/// # Examples
///
/// ```
/// use camino::Utf8PathBuf;
/// use monokl::rank::{DocStats, block_stats};
/// use monokl::types::{CodeBlock, SymbolKind};
///
/// let block = CodeBlock {
///     file: Utf8PathBuf::from("src/a.ts"),
///     line_start: 1,
///     line_end: 1,
///     node_kind: SymbolKind::Function,
///     span: 0..16,
///     parent_index: None,
///     code: "return userName;".to_string(),
///     symbol_signature: Some("fn userName()".to_string()),
///     signature_span: None,
///     where_start: None,
///     name: None,
///     matched_lines: Vec::new(),
///     parent: None,
/// };
/// // The tokens are `user name user name`.
/// assert_eq!(block_stats(&block, &["name", "id"]), DocStats { doc_len: 4, tf: vec![2, 0] });
/// ```
pub fn block_stats(block: &CodeBlock, query_terms: &[&str]) -> DocStats {
    let mut stats = DocStats { doc_len: 0, tf: vec![0; query_terms.len()] };
    let mut count = |word: &[u8]| {
        stats.doc_len += 1;
        // A token is its word lowercased, so it equals a term when the word lowercases to the term byte for byte.
        for (tf, term) in stats.tf.iter_mut().zip(query_terms) {
            if word.len() == term.len() && word.iter().zip(term.bytes()).all(|(w, t)| w.to_ascii_lowercase() == t) {
                *tf += 1;
            }
        }
    };
    for_each_word(&block.code, &mut count);
    if let Some(signature) = &block.symbol_signature {
        for_each_word(signature, &mut count);
    }
    stats
}

#[cfg(test)]
mod tests {
    use camino::Utf8PathBuf;

    use super::*;
    use crate::types::SymbolKind;

    fn block(code: &str, symbol_signature: Option<&str>) -> CodeBlock {
        CodeBlock {
            file: Utf8PathBuf::from("src/a.ts"),
            line_start: 1,
            line_end: 3,
            node_kind: SymbolKind::Function,
            span: 0..code.len(),
            parent_index: None,
            code: code.to_string(),
            symbol_signature: symbol_signature.map(ToString::to_string),
            signature_span: None,
            where_start: None,
            name: None,
            matched_lines: Vec::new(),
            parent: None,
        }
    }

    /// What the stats must equal: the tokens of the code and then the signature, counted for `terms`.
    fn counted(block: &CodeBlock, terms: &[&str]) -> DocStats {
        let mut tokens = crate::tokens::tokenize(&block.code);
        tokens.extend(block.symbol_signature.as_deref().map_or_default(crate::tokens::tokenize));
        let tf = terms.iter().map(|term| tokens.iter().filter(|token| token == term).count()).collect();
        DocStats { doc_len: tokens.len(), tf }
    }

    #[test]
    fn block_stats_count_the_code_and_the_signature_tokens() {
        let block = block("const total = sumItems(cart);", Some("function sumItems(cart: Cart): number"));
        // total sum items cart function sum items cart cart number
        assert_eq!(block_stats(&block, &["cart", "sum", "absent"]), DocStats { doc_len: 10, tf: vec![3, 2, 0] });
    }

    #[test]
    fn block_stats_without_signature_count_only_the_code() {
        assert_eq!(block_stats(&block("parseJson(raw)", None), &["json"]), DocStats { doc_len: 3, tf: vec![1] });
    }

    #[test]
    fn block_stats_of_empty_code_and_no_signature_are_zero() {
        assert_eq!(block_stats(&block("", None), &["json"]), DocStats { doc_len: 0, tf: vec![0] });
    }

    #[test]
    fn a_term_matches_only_a_token_equal_to_it_so_a_term_with_capitals_never_matches() {
        let block = block("UserName userName user_name", None);
        assert_eq!(block_stats(&block, &["user", "User", "username"]), DocStats { doc_len: 6, tf: vec![3, 0, 0] });
    }

    proptest::proptest! {
        #[test]
        fn block_stats_equal_the_counts_over_the_tokens(
            code in "[a-zA-Z0-9_ ().:-]{0,40}",
            signature in proptest::option::of("[a-zA-Z0-9_ ().:-]{0,20}"),
            terms in proptest::collection::vec("[a-z0-9]{1,6}|user|name|items", 0..4),
        ) {
            let block = block(&code, signature.as_deref());
            let terms: Vec<&str> = terms.iter().map(String::as_str).collect();
            proptest::prop_assert_eq!(block_stats(&block, &terms), counted(&block, &terms));
        }
    }
}
