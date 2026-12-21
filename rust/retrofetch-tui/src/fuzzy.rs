//! Thin, fast fuzzy-matching wrapper around `frizbee`.

use frizbee::{Config, Matcher};

/// Summary match result returned by [`fuzzy_match_list`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FuzzyMatchResult {
    /// Original index into the input haystack slice.
    pub index: usize,
    /// Smith-Waterman alignment score (higher is better).
    pub score: u16,
    /// Whether the query matched the haystack exactly.
    pub exact: bool,
}

/// Detailed match result including ascending matched character indices for highlighting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatchWithPositions {
    /// Original index into the input haystack slice.
    pub index: usize,
    /// Smith-Waterman alignment score (higher is better).
    pub score: u16,
    /// Whether the query matched the haystack exactly.
    pub exact: bool,
    /// Sorted ascending character positions in the haystack that matched the query.
    pub positions: Vec<usize>,
}

/// Filter `haystacks` by `query`, returning matched haystack indices sorted by score descending.
///
/// An empty or whitespace-only query returns `0..haystacks.len()` directly in $O(n)$
/// without invoking `frizbee`.
#[must_use]
pub fn fuzzy_filter_indices<S: AsRef<str>>(query: &str, haystacks: &[S]) -> Vec<usize> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (0..haystacks.len()).collect();
    }
    let mut matcher = Matcher::from_query(trimmed, &Config::default());
    matcher
        .match_list(haystacks)
        .into_iter()
        .map(|m| m.index as usize)
        .collect()
}

/// Match `haystacks` against `query`, returning [`FuzzyMatchResult`] sorted by score descending.
///
/// An empty or whitespace-only query returns all items in original order with score `0`.
#[must_use]
pub fn fuzzy_match_list<S: AsRef<str>>(query: &str, haystacks: &[S]) -> Vec<FuzzyMatchResult> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (0..haystacks.len())
            .map(|index| FuzzyMatchResult {
                index,
                score: 0,
                exact: false,
            })
            .collect();
    }
    let mut matcher = Matcher::from_query(trimmed, &Config::default());
    matcher
        .match_list(haystacks)
        .into_iter()
        .map(|m| FuzzyMatchResult {
            index: m.index as usize,
            score: m.score,
            exact: m.exact,
        })
        .collect()
}

/// Match `haystacks` against `query`, returning score and ascending matched character positions
/// for UI highlight rendering.
#[must_use]
pub fn fuzzy_match_list_indices<S: AsRef<str>>(
    query: &str,
    haystacks: &[S],
) -> Vec<FuzzyMatchWithPositions> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (0..haystacks.len())
            .map(|index| FuzzyMatchWithPositions {
                index,
                score: 0,
                exact: false,
                positions: Vec::new(),
            })
            .collect();
    }
    let mut matcher = Matcher::from_query(trimmed, &Config::default());
    matcher
        .match_list_indices(haystacks)
        .into_iter()
        .map(|m| {
            // frizbee returns matched indices in reverse order; reverse to ascending.
            let mut positions: Vec<usize> = m.indices.into_iter().map(|i| i as usize).collect();
            positions.reverse();
            FuzzyMatchWithPositions {
                index: m.index as usize,
                score: m.score,
                exact: m.exact,
                positions,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_returns_all_indices_in_order() {
        let items = ["Super Mario World", "Chrono Trigger", "EarthBound"];
        assert_eq!(fuzzy_filter_indices("", &items), vec![0, 1, 2]);
        assert_eq!(fuzzy_filter_indices("   ", &items), vec![0, 1, 2]);
    }

    #[test]
    fn fuzzy_ranks_exact_and_close_matches_first() {
        let items = [
            "Castlevania - Symphony of the Night (USA)",
            "Super Mario World (USA)",
            "Mario Kart 64 (USA)",
            "Super Metroid (Japan, USA)",
        ];
        let results = fuzzy_match_list("smw", &items);
        assert!(!results.is_empty());
        assert_eq!(results[0].index, 1);

        // Multi-token query narrows to items matching both atoms.
        let multi = fuzzy_filter_indices("super metroid", &items);
        assert_eq!(multi, vec![3]);
    }

    #[test]
    fn match_list_indices_returns_ascending_positions() {
        let items = ["Super Mario World"];
        let results = fuzzy_match_list_indices("smw", &items);
        assert_eq!(results.len(), 1);
        let pos = &results[0].positions;
        assert!(!pos.is_empty());
        assert!(pos.windows(2).all(|w| w[0] < w[1]));
    }
}
