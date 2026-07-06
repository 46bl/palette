//! Hand-rolled fuzzy matcher for ranking short haystacks (application names,
//! window titles, host aliases) against interactively typed queries.
//!
//! Matching is subsequence-based: every query char must appear, in order, in
//! the haystack, compared case-insensitively on Unicode lowercase (always on
//! `char`s, never bytes). Among all valid alignments the matcher picks the
//! highest-scoring one with a small Needleman-Wunsch-style dynamic program —
//! O(query × haystack) time via a running gap maximum — so `"ff"` pairs
//! `F…f` in `"Firefox"` even where a greedy left-to-right scan would pick a
//! worse alignment. Haystacks here are short, so the quadratic table is cheap.
//!
//! The score is a sum of per-match rewards and per-gap penalties (constants
//! below). Scores are only meaningful relative to one another: providers feed
//! them into [`crate::ResultItem::score`] and the aggregator normalizes per
//! provider. Same inputs always produce the same score (ties in the DP break
//! deterministically toward contiguous matches and earlier positions).

/// Reward for every matched query char.
const SCORE_MATCH: f32 = 1.0;

/// Extra reward when a match immediately follows the previously matched
/// haystack char. Keeps contiguous runs ("term" in "Terminal") ahead of
/// scattered ones.
const BONUS_CONTIGUOUS: f32 = 3.0;

/// Extra reward when a match lands on a word start: the haystack start, the
/// char right after one of [`WORD_SEPARATORS`], or the uppercase side of a
/// lowercase→uppercase camelCase transition. Makes acronym queries
/// ("gs" → "Git Status", "ff" → "Firefox") rank strongly.
const BONUS_WORD_BOUNDARY: f32 = 10.0;

/// Extra reward when the *first* matched char is haystack char 0, on top of
/// the word-boundary bonus that also fires there. Prefix typing is the most
/// common palette interaction, so it must dominate infix matches.
const BONUS_PREFIX: f32 = 15.0;

/// Penalty per skipped haystack char *inside* the matched span. Unmatched
/// chars before the first match and after the last match are free.
const PENALTY_GAP: f32 = 0.5;

/// Separators whose following char counts as a word start.
const WORD_SEPARATORS: &[char] = &[' ', '-', '_', '.', '('];

/// Scores `haystack` against `query`.
///
/// Returns `None` when `query` is not an in-order (case-insensitive)
/// subsequence of `haystack`. An empty query matches everything neutrally
/// with `Some(0.0)`.
pub fn fuzzy_score(query: &str, haystack: &str) -> Option<f32> {
    fuzzy_indices(query, haystack).map(|(score, _)| score)
}

/// Like [`fuzzy_score`], but also returns the matched haystack positions as
/// *char* indices (not byte indices), in ascending order, one per query char
/// — intended for match highlighting in the UI.
///
/// An empty query returns `Some((0.0, vec![]))`.
pub fn fuzzy_indices(query: &str, haystack: &str) -> Option<(f32, Vec<usize>)> {
    let q: Vec<char> = query.chars().collect();
    if q.is_empty() {
        return Some((0.0, Vec::new()));
    }
    let h: Vec<char> = haystack.chars().collect();
    if h.len() < q.len() {
        return None;
    }

    let bonus = boundary_bonuses(&h);

    // dp[j] (for the current row i) = best score of an alignment matching
    // q[..=i] whose last match is at haystack position j; -inf when q[i]
    // cannot be matched at j. `parents[i][j]` records where q[i-1] matched in
    // that best alignment, for traceback.
    let mut prev_row = vec![f32::NEG_INFINITY; h.len()];
    let mut row = vec![f32::NEG_INFINITY; h.len()];
    let mut parents = vec![vec![usize::MAX; h.len()]; q.len()];

    // Row 0: no predecessor, no gap penalty before the first match.
    for (j, &hc) in h.iter().enumerate() {
        if chars_eq_ci(q[0], hc) {
            let mut score = SCORE_MATCH + bonus[j];
            if j == 0 {
                score += BONUS_PREFIX;
            }
            prev_row[j] = score;
        }
    }

    for i in 1..q.len() {
        row.fill(f32::NEG_INFINITY);
        // Running maximum of prev_row[k] - PENALTY_GAP * (j - k - 1) over all
        // k < j, updated in O(1) per step: age the old best by one gap and
        // fold in k = j - 1 with zero skipped chars.
        let mut best_gap = f32::NEG_INFINITY;
        let mut best_gap_idx = usize::MAX;
        for (j, &hc) in h.iter().enumerate() {
            if j > 0 {
                let aged = best_gap - PENALTY_GAP;
                if prev_row[j - 1] >= aged {
                    best_gap = prev_row[j - 1];
                    best_gap_idx = j - 1;
                } else {
                    best_gap = aged;
                }
            }
            if !chars_eq_ci(q[i], hc) {
                continue;
            }
            // Contiguous predecessor beats the gap candidate on ties.
            let mut base = f32::NEG_INFINITY;
            let mut parent = usize::MAX;
            if j > 0 && prev_row[j - 1] > f32::NEG_INFINITY {
                base = prev_row[j - 1] + BONUS_CONTIGUOUS;
                parent = j - 1;
            }
            if best_gap > base {
                base = best_gap;
                parent = best_gap_idx;
            }
            if base > f32::NEG_INFINITY {
                row[j] = base + SCORE_MATCH + bonus[j];
                parents[i][j] = parent;
            }
        }
        std::mem::swap(&mut prev_row, &mut row);
    }

    // No penalty after the last match: take the best cell of the final row.
    // Ties go to the earliest position, so results are deterministic.
    let mut best = f32::NEG_INFINITY;
    let mut best_j = usize::MAX;
    for (j, &score) in prev_row.iter().enumerate() {
        if score > best {
            best = score;
            best_j = j;
        }
    }
    if best_j == usize::MAX {
        return None;
    }

    let mut indices = vec![0; q.len()];
    let mut j = best_j;
    for i in (0..q.len()).rev() {
        indices[i] = j;
        if i > 0 {
            j = parents[i][j];
        }
    }
    Some((best, indices))
}

/// Word-boundary bonus for each haystack position (0.0 where not a boundary).
fn boundary_bonuses(h: &[char]) -> Vec<f32> {
    let mut bonuses = Vec::with_capacity(h.len());
    let mut prev: Option<char> = None;
    for &c in h {
        let boundary = match prev {
            None => true,
            Some(p) => WORD_SEPARATORS.contains(&p) || (p.is_lowercase() && c.is_uppercase()),
        };
        bonuses.push(if boundary { BONUS_WORD_BOUNDARY } else { 0.0 });
        prev = Some(c);
    }
    bonuses
}

/// Case-insensitive char equality on full Unicode lowercase. The ASCII fast
/// path only fires when *both* chars are ASCII, so e.g. the Kelvin sign
/// (U+212A) still folds to `'k'` through the slow path.
fn chars_eq_ci(a: char, b: char) -> bool {
    if a == b {
        return true;
    }
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(&b);
    }
    a.to_lowercase().eq(b.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Score that treats "no match" as strictly worse than any match.
    fn score(query: &str, haystack: &str) -> f32 {
        fuzzy_score(query, haystack).unwrap_or(f32::NEG_INFINITY)
    }

    #[test]
    fn prefix_outranks_infix() {
        assert!(score("fire", "Firefox") > score("fire", "Aggressive Firewall"));
    }

    #[test]
    fn prefix_outranks_scattered() {
        // "fire" is not even a full subsequence of "Profile Manager"
        // (no 'e' after the last 'r'), so the scattered candidate loses
        // outright; a genuinely scattered match loses too.
        assert!(score("fire", "Firefox") > score("fire", "Profile Manager"));
        assert!(score("fire", "Firefox") > score("fire", "File Browser"));
    }

    #[test]
    fn acronyms_match_on_word_boundaries() {
        assert!(fuzzy_score("ff", "Firefox").is_some());
        assert!(score("gs", "Git Status") > score("gs", "augustus"));
        // camelCase transitions count as word starts too.
        assert!(score("fb", "FileBrowser") > score("fb", "fabric"));
    }

    #[test]
    fn contiguous_outranks_scattered() {
        assert!(score("term", "Terminal") > score("term", "The Reformer"));
    }

    #[test]
    fn case_insensitive() {
        assert_eq!(
            fuzzy_score("FIRE", "firefox"),
            fuzzy_score("fire", "FIREFOX")
        );
        assert!(fuzzy_score("FIRE", "firefox").is_some());
    }

    #[test]
    fn no_match_is_none() {
        assert_eq!(fuzzy_score("xyz", "Firefox"), None);
        // Query longer than the available in-order chars.
        assert_eq!(fuzzy_score("firefoxx", "Firefox"), None);
    }

    #[test]
    fn empty_query_and_empty_haystack() {
        assert_eq!(fuzzy_score("", "Firefox"), Some(0.0));
        assert_eq!(fuzzy_indices("", "Firefox"), Some((0.0, Vec::new())));
        assert_eq!(fuzzy_score("", ""), Some(0.0));
        assert_eq!(fuzzy_score("fire", ""), None);
    }

    #[test]
    fn unicode_haystacks() {
        // Case folding is Unicode-aware, not ASCII-only.
        assert!(fuzzy_score("é", "Émile").is_some());
        // Multibyte haystacks must not panic, matching or not.
        assert_eq!(fuzzy_score("本", "日本語").map(|s| s > 0.0), Some(true));
        assert_eq!(fuzzy_score("x", "日本語"), None);
        let (_, indices) = fuzzy_indices("語", "日本語").unwrap();
        assert_eq!(indices, vec![2]); // char index, not byte index
    }

    #[test]
    fn extending_a_matching_query_never_lowers_the_score() {
        assert!(score("fir", "Firefox") >= score("fi", "Firefox"));
        assert!(score("fire", "Firefox") >= score("fir", "Firefox"));
    }

    #[test]
    fn indices_spell_the_query() {
        for (query, haystack) in [
            ("fox", "Firefox"),
            ("gs", "Git Status"),
            ("FIRE", "firefox"),
            ("term", "The Reformer"),
        ] {
            let (matched_score, indices) = fuzzy_indices(query, haystack).unwrap();
            assert_eq!(fuzzy_score(query, haystack), Some(matched_score));
            assert!(
                indices.windows(2).all(|w| w[0] < w[1]),
                "indices not ascending for {query:?} in {haystack:?}: {indices:?}"
            );
            let hay: Vec<char> = haystack.chars().collect();
            let spelled: String = indices
                .iter()
                .flat_map(|&i| hay[i].to_lowercase())
                .collect();
            let wanted: String = query.chars().flat_map(char::to_lowercase).collect();
            assert_eq!(
                spelled, wanted,
                "indices {indices:?} for {query:?} in {haystack:?}"
            );
        }
    }

    /// Deterministic micro-benchmark: 10k synthetic names against a 3-char
    /// query. Run with `cargo test -p palette-core --release -- --ignored`.
    #[test]
    #[ignore = "micro-benchmark; run explicitly with --ignored"]
    fn bench_10k_haystacks() {
        const FIRST: &[&str] = &[
            "Fire", "Git", "File", "Task", "Term", "Web", "Photo", "Music", "Code", "Mail",
        ];
        const SECOND: &[&str] = &[
            "fox", "Status", "Manager", "Runner", "inal", "Browser", "Editor", "Player", "Viewer",
            "Client",
        ];
        let haystacks: Vec<String> = (0..10_000)
            .map(|i| {
                format!(
                    "{} {} {}",
                    FIRST[i % FIRST.len()],
                    SECOND[(i / 10) % SECOND.len()],
                    i % 97
                )
            })
            .collect();

        let start = std::time::Instant::now();
        let mut matched = 0usize;
        for haystack in &haystacks {
            if let Some(s) = fuzzy_score("fir", haystack) {
                std::hint::black_box(s);
                matched += 1;
            }
        }
        let elapsed = start.elapsed();

        let limit = if cfg!(debug_assertions) {
            std::time::Duration::from_millis(100)
        } else {
            std::time::Duration::from_millis(10)
        };
        println!("scored 10_000 haystacks ({matched} matched) in {elapsed:?}, limit {limit:?}");
        assert!(matched > 0);
        assert!(
            elapsed < limit,
            "10k scores took {elapsed:?}, limit {limit:?}"
        );
    }
}
