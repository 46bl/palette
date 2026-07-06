//! Pure selection-navigation logic, kept GObject-free so it is unit-testable
//! without a display server.

/// Compute the next selected index when moving by `delta` (usually ±1) in a
/// list of `len` items. Wraps around at both ends, matching launcher
/// conventions. `None` means nothing is selected.
pub fn move_selection(len: usize, current: Option<u32>, delta: i32) -> Option<u32> {
    if len == 0 {
        return None;
    }
    let len = len as i64;
    let next = match current {
        None => {
            // First keypress lands on an end, not one past it.
            if delta >= 0 { 0 } else { len - 1 }
        }
        Some(cur) => (i64::from(cur) + i64::from(delta)).rem_euclid(len),
    };
    Some(next as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_list_never_selects() {
        assert_eq!(move_selection(0, None, 1), None);
        assert_eq!(move_selection(0, Some(3), -1), None);
    }

    #[test]
    fn down_from_nothing_selects_first() {
        assert_eq!(move_selection(5, None, 1), Some(0));
    }

    #[test]
    fn up_from_nothing_selects_last() {
        assert_eq!(move_selection(5, None, -1), Some(4));
    }

    #[test]
    fn moves_and_wraps() {
        assert_eq!(move_selection(3, Some(0), 1), Some(1));
        assert_eq!(move_selection(3, Some(2), 1), Some(0), "wraps at bottom");
        assert_eq!(move_selection(3, Some(0), -1), Some(2), "wraps at top");
    }

    #[test]
    fn single_item_stays_put() {
        assert_eq!(move_selection(1, Some(0), 1), Some(0));
        assert_eq!(move_selection(1, Some(0), -1), Some(0));
    }
}
