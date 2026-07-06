//! Result aggregation: normalize per-provider scores, apply provider
//! weights and frecency boosts, drop exact duplicates, and produce one
//! deterministically ordered list.
//!
//! Providers score on arbitrary self-consistent scales (the fuzzy matcher's
//! raw output, RSS bytes, recency indices…). Normalizing by the provider's
//! per-query maximum puts every group on [0, 1] before weighting, so no
//! provider can drown out the others by inflating raw numbers.

use std::collections::HashMap;

use crate::frecency;
use crate::types::ResultItem;

pub struct ProviderGroup {
    pub provider_id: &'static str,
    /// Weight the broker obtained from `Provider::weight(prefix)`.
    pub weight: f32,
    pub items: Vec<ResultItem>,
}

/// Aggregate all provider groups of one query generation.
///
/// `frecency_of` maps an item id to its frecency mass (0.0 when unknown);
/// the caller supplies a snapshot-backed closure so this stays pure.
pub fn aggregate(groups: &[ProviderGroup], frecency_of: &dyn Fn(&str) -> f32) -> Vec<ResultItem> {
    // Dedup on (provider, id): keeps the higher-scored duplicate. Duplicate
    // titles from *different* providers are intentionally kept — "Spotify
    // (launch)" and "Spotify (focus window)" are semantically different.
    let mut best: HashMap<(String, String), (f32, f32, ResultItem)> = HashMap::new();

    for group in groups {
        let max_raw = group.items.iter().map(|i| i.score).fold(0.0_f32, f32::max);
        for item in &group.items {
            let norm = if max_raw > 0.0 {
                (item.score / max_raw).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let mass = frecency_of(&item.id).max(0.0);
            let final_score = norm * group.weight + frecency::boost(mass);
            let key = (item.provider_id.clone(), item.id.clone());
            let candidate = (final_score, mass, item.clone());
            match best.get(&key) {
                Some((existing, _, _)) if *existing >= final_score => {}
                _ => {
                    best.insert(key, candidate);
                }
            }
        }
    }

    let mut out: Vec<(f32, f32, ResultItem)> = best.into_values().collect();
    out.sort_by(|(sa, fa, ia), (sb, fb, ib)| {
        sb.partial_cmp(sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| fb.partial_cmp(fa).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| ia.title.len().cmp(&ib.title.len()))
            .then_with(|| ia.title.cmp(&ib.title))
            .then_with(|| ia.id.cmp(&ib.id))
    });
    out.into_iter()
        .map(|(score, _, mut item)| {
            item.score = score;
            item
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Action;

    fn item(provider: &str, id: &str, title: &str, score: f32) -> ResultItem {
        ResultItem {
            id: id.into(),
            title: title.into(),
            subtitle: None,
            score,
            provider_id: provider.into(),
            icon: None,
            actions: vec![Action::new("go", "Go")],
        }
    }

    const NO_FRECENCY: &dyn Fn(&str) -> f32 = &|_| 0.0;

    #[test]
    fn normalization_makes_providers_comparable() {
        // Provider A scores in the hundreds, provider B in fractions; the
        // per-provider best should tie at norm=1.0 * weight.
        let groups = vec![
            ProviderGroup {
                provider_id: "a",
                weight: 1.0,
                items: vec![item("a", "a:1", "AAA Big scores", 500.0)],
            },
            ProviderGroup {
                provider_id: "b",
                weight: 1.0,
                items: vec![item("b", "b:1", "BB Small scores", 0.4)],
            },
        ];
        let out = aggregate(&groups, NO_FRECENCY);
        assert_eq!(out.len(), 2);
        assert!((out[0].score - out[1].score).abs() < 1e-6);
        // Tie broken by shorter title ("AAA Big scores" is 14 chars).
        assert_eq!(out[0].id, "a:1");
    }

    #[test]
    fn provider_weights_order_equal_matches() {
        let groups = vec![
            ProviderGroup {
                provider_id: "procs",
                weight: 0.7,
                items: vec![item("procs", "p:spotify", "Spotify", 10.0)],
            },
            ProviderGroup {
                provider_id: "apps",
                weight: 1.0,
                items: vec![item("apps", "a:spotify", "Spotify", 10.0)],
            },
        ];
        let out = aggregate(&groups, NO_FRECENCY);
        assert_eq!(out[0].provider_id, "apps");
        assert_eq!(out[1].provider_id, "procs");
    }

    #[test]
    fn frecency_reorders_near_ties_but_not_clear_wins() {
        let frecent = |id: &str| if id == "a:used" { 50.0 } else { 0.0 };
        // Near tie: frecency wins.
        let groups = vec![ProviderGroup {
            provider_id: "a",
            weight: 1.0,
            items: vec![
                item("a", "a:used", "Used often", 9.9),
                item("a", "a:fresh", "Fresh", 10.0),
            ],
        }];
        let out = aggregate(&groups, &frecent);
        assert_eq!(out[0].id, "a:used");

        // Clear win: match quality beats frecency (boost is capped at 0.35).
        let groups = vec![ProviderGroup {
            provider_id: "a",
            weight: 1.0,
            items: vec![
                item("a", "a:used", "Used often", 4.0),
                item("a", "a:fresh", "Fresh", 10.0),
            ],
        }];
        let out = aggregate(&groups, &frecent);
        assert_eq!(out[0].id, "a:fresh");
    }

    #[test]
    fn exact_duplicates_are_dropped_keeping_higher() {
        let groups = vec![
            ProviderGroup {
                provider_id: "a",
                weight: 1.0,
                items: vec![item("a", "a:x", "X", 5.0), item("a", "a:x", "X", 9.0)],
            },
            // Same id under a different provider is NOT a duplicate.
            ProviderGroup {
                provider_id: "b",
                weight: 1.0,
                items: vec![item("b", "a:x", "X (window)", 3.0)],
            },
        ];
        let out = aggregate(&groups, NO_FRECENCY);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn deterministic_order_for_full_ties() {
        let groups = vec![ProviderGroup {
            provider_id: "a",
            weight: 1.0,
            items: vec![item("a", "a:2", "Same", 1.0), item("a", "a:1", "Same", 1.0)],
        }];
        let first = aggregate(&groups, NO_FRECENCY);
        for _ in 0..10 {
            assert_eq!(aggregate(&groups, NO_FRECENCY), first);
        }
        assert_eq!(first[0].id, "a:1", "id is the final tie-break");
    }

    #[test]
    fn empty_input_is_fine() {
        assert!(aggregate(&[], NO_FRECENCY).is_empty());
        let groups = vec![ProviderGroup {
            provider_id: "a",
            weight: 1.0,
            items: vec![],
        }];
        assert!(aggregate(&groups, NO_FRECENCY).is_empty());
    }
}
