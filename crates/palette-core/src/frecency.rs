//! Pure frecency math. Storage (SQLite) lives in palette-providers; this
//! module only turns launch-age samples into a bounded ranking boost so it
//! can be unit-tested without a database.

/// Weight of the frecency boost relative to normalized match scores (which
/// land in [0, ~1] after aggregation). A maxed-out frecency adds +0.35 —
/// enough to reorder near-ties, never enough to beat a clearly better match.
pub const FRECENCY_WEIGHT: f32 = 0.35;

/// Saturation half-point: at a frecency mass of 8.0 the boost is half of
/// [`FRECENCY_WEIGHT`].
pub const FRECENCY_HALF: f32 = 8.0;

const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;

/// Contribution of one launch, by age.
pub fn age_weight(age_secs: u64) -> f32 {
    match age_secs {
        a if a < HOUR => 1.0,
        a if a < DAY => 0.6,
        a if a < 7 * DAY => 0.25,
        a if a < 30 * DAY => 0.1,
        _ => 0.03,
    }
}

/// Total frecency mass for a set of launch ages (seconds before now).
pub fn frecency_mass(ages_secs: impl IntoIterator<Item = u64>) -> f32 {
    ages_secs.into_iter().map(age_weight).sum()
}

/// Saturating boost added to an item's final score.
pub fn boost(mass: f32) -> f32 {
    if mass <= 0.0 {
        return 0.0;
    }
    FRECENCY_WEIGHT * mass / (mass + FRECENCY_HALF)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decay_buckets() {
        assert_eq!(age_weight(0), 1.0);
        assert_eq!(age_weight(HOUR - 1), 1.0);
        assert_eq!(age_weight(HOUR), 0.6);
        assert_eq!(age_weight(DAY), 0.25);
        assert_eq!(age_weight(7 * DAY), 0.1);
        assert_eq!(age_weight(30 * DAY), 0.03);
    }

    #[test]
    fn recent_launches_dominate() {
        let recent = frecency_mass([60, 120, 300]); // three within the hour
        let old = frecency_mass([40 * DAY, 45 * DAY, 50 * DAY]);
        assert!(recent > old * 10.0);
    }

    #[test]
    fn boost_saturates_below_weight() {
        assert_eq!(boost(0.0), 0.0);
        let small = boost(1.0);
        let large = boost(1000.0);
        assert!(small > 0.0 && small < large);
        assert!(large < FRECENCY_WEIGHT, "boost must never exceed the cap");
        // Half-point property.
        let half = boost(FRECENCY_HALF);
        assert!((half - FRECENCY_WEIGHT / 2.0).abs() < 1e-6);
    }
}
