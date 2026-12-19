//! Badge logic: which notifications are new since the panel was last
//! shown.

use std::collections::HashMap;

/// Tracks when each notification was first seen, relative to the last
/// time the panel was shown.
///
/// A notification is "new" if it arrived after the panel was last
/// hidden. This is not the platform's read state.
#[derive(Debug, Default)]
pub struct BadgeTracker {
  /// Arrival sequence number per notification ID.
  arrivals: HashMap<u32, u64>,
  /// Last sequence number handed out.
  sequence: u64,
  /// Arrivals at or below this sequence number have been shown.
  seen_up_to: u64,
}

impl BadgeTracker {
  /// Creates a tracker for which every notification is new.
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }

  /// Records the current set of notification IDs.
  ///
  /// IDs not seen before get the next arrival number; IDs no longer
  /// present are forgotten.
  pub fn observe(&mut self, ids: &[u32]) {
    self.arrivals.retain(|id, _| ids.contains(id));

    for id in ids {
      if !self.arrivals.contains_key(id) {
        self.sequence += 1;
        self.arrivals.insert(*id, self.sequence);
      }
    }
  }

  /// Marks every notification observed so far as shown.
  pub fn mark_shown(&mut self) {
    self.seen_up_to = self.sequence;
  }

  /// Whether the notification arrived after the panel was last shown.
  #[must_use]
  pub fn is_new(&self, id: u32) -> bool {
    self
      .arrivals
      .get(&id)
      .is_some_and(|arrival| *arrival > self.seen_up_to)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn everything_is_new_before_first_show() {
    let mut badges = BadgeTracker::new();
    badges.observe(&[1, 2]);
    assert!(badges.is_new(1));
    assert!(badges.is_new(2));
    assert!(!badges.is_new(3));
  }

  #[test]
  fn only_later_arrivals_are_new_after_show() {
    let mut badges = BadgeTracker::new();
    badges.observe(&[1, 2]);
    badges.mark_shown();
    assert!(!badges.is_new(1));

    badges.observe(&[1, 2, 3]);
    assert!(!badges.is_new(2));
    assert!(badges.is_new(3));

    badges.mark_shown();
    assert!(!badges.is_new(3));
  }

  #[test]
  fn removed_then_readded_id_is_new_again() {
    let mut badges = BadgeTracker::new();
    badges.observe(&[1]);
    badges.mark_shown();
    badges.observe(&[]);
    badges.observe(&[1]);
    assert!(badges.is_new(1));
  }

  #[test]
  fn repeated_observe_keeps_arrival() {
    let mut badges = BadgeTracker::new();
    badges.observe(&[1]);
    badges.mark_shown();
    badges.observe(&[1]);
    badges.observe(&[1]);
    assert!(!badges.is_new(1));
  }
}
