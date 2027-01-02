use super::bm25::as_f64;
use super::round6;

/// Returns a boost for each file from how much of the query its matching lines hold, in the order of `matched`.
///
/// `matched` lists, for each file, the distinct query terms that match at least one of its lines. A file's coverage is
/// how many terms it holds, and its boost is `round6(1 + coverage / best)`, where `best` is the highest coverage of any
/// file: 2.0 for the files that hold the most terms, down to 1.0 for a file that holds none. Every boost is 1.0 when no
/// file holds a term.
///
/// # Examples
///
/// ```
/// use monokl::rank::file_coverage_boosts;
///
/// // The first file holds one query term, the second two.
/// assert_eq!(file_coverage_boosts(&[&[0], &[0, 1]]), [1.5, 2.0]);
/// ```
#[must_use]
pub fn file_coverage_boosts(matched: &[&[usize]]) -> Vec<f64> {
    let best = matched.iter().map(|terms| terms.len()).max().unwrap_or(0);
    if best == 0 {
        return vec![1.0; matched.len()];
    }
    matched.iter().map(|terms| round6(1.0 + as_f64(terms.len()) / as_f64(best))).collect()
}

#[cfg(test)]
// `allow`, not `expect`: clippy 1.99 stopped flagging float `assert_eq!`, so an expectation is unfulfilled there.
#[allow(clippy::float_cmp, reason = "boosts are rounded to 6 places, so exact equality is the contract under test")]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::no_files(vec![], &[])]
    #[case::no_terms_held(vec![vec![], vec![]], &[1.0, 1.0])]
    #[case::every_file_holds_as_many(vec![vec![0, 1], vec![1, 2]], &[2.0, 2.0])]
    #[case::one_file_holds_nothing(vec![vec![0], vec![]], &[2.0, 1.0])]
    #[case::thirds(vec![vec![0], vec![0, 1], vec![0, 1, 2]], &[1.333_333, 1.666_667, 2.0])]
    fn boosts_run_from_one_for_no_term_to_two_for_the_files_holding_the_most(
        #[case] matched: Vec<Vec<usize>>,
        #[case] expected: &[f64],
    ) {
        let matched: Vec<&[usize]> = matched.iter().map(Vec::as_slice).collect();
        assert_eq!(file_coverage_boosts(&matched), expected);
    }
}
