//! Pure state machine that decides when the drag preview's target
//! changes.
//!
//! Three mechanisms keep the preview from flickering:
//!
//!  1. Targets are computed against frozen `DropLayout`s, so the preview
//!     reflowing the live layout can't move the zones.
//!  2. Hysteresis: a new target only becomes a candidate once the cursor
//!     is clearly inside its zone (see `stable_drop_target_at`). Within
//!     the margin of a boundary, nothing changes.
//!  3. Dwell: a candidate must stay the winner for `dwell` before it's
//!     committed, so a fast flick across a zone never shows it.
//!
//! The layout is only changed when the committed target changes.

use std::time::{Duration, Instant};

use wm_platform::Point;

use super::drop_target::{
  drop_target_at, stable_drop_target_at, DropLayout, DropTarget,
  Hysteresis,
};

/// Default dwell before a new target is committed.
///
/// 80 ms keeps the total delay (dwell + redraw) around the 100 ms limit
/// below which a response feels instantaneous, while being longer than
/// the time a quick flick spends crossing a zone.
pub const DEFAULT_DWELL: Duration = Duration::from_millis(80);

/// A target of the drag preview.
#[derive(Clone, Debug, PartialEq)]
pub enum PreviewTarget {
  /// The dragged window's original position in the tree (restored
  /// exactly, including sizes).
  Origin,

  /// A drop target in a frozen layout.
  Drop(DropTarget),
}

/// A candidate target waiting for its dwell to pass.
#[derive(Clone, Debug, PartialEq)]
struct PendingTarget {
  /// The candidate.
  target: PreviewTarget,

  /// When the candidate first became the stable target.
  since: Instant,
}

/// Tracks the committed preview target from cursor positions over time.
#[derive(Clone, Debug)]
pub struct PreviewTracker {
  /// Target currently shown in the layout.
  committed: PreviewTarget,

  /// Candidate waiting for its dwell to pass.
  pending: Option<PendingTarget>,

  /// Drop target equivalent to the original position, if it can be
  /// expressed as one. Hitting it maps to `PreviewTarget::Origin`.
  origin_equivalent: Option<DropTarget>,

  /// Dwell before a new candidate is committed.
  dwell: Duration,

  /// Hysteresis margins.
  hysteresis: Hysteresis,
}

impl PreviewTracker {
  /// Creates a tracker whose committed target is the original position.
  #[must_use]
  pub fn new(
    origin_equivalent: Option<DropTarget>,
    dwell: Duration,
    hysteresis: Hysteresis,
  ) -> Self {
    Self {
      committed: PreviewTarget::Origin,
      pending: None,
      origin_equivalent,
      dwell,
      hysteresis,
    }
  }

  /// Gets the committed target.
  #[must_use]
  pub fn committed(&self) -> &PreviewTarget {
    &self.committed
  }

  /// Gets when the pending candidate's dwell passes, if there is one.
  ///
  /// The caller should call `update` at that time even if the cursor
  /// hasn't moved, so a candidate commits while the cursor rests.
  #[must_use]
  pub fn deadline(&self) -> Option<Instant> {
    self
      .pending
      .as_ref()
      .map(|pending| pending.since + self.dwell)
  }

  /// Maps a drop target to `PreviewTarget::Origin` when it's equivalent
  /// to the original position.
  fn normalize(&self, target: DropTarget) -> PreviewTarget {
    if self.origin_equivalent.as_ref() == Some(&target) {
      PreviewTarget::Origin
    } else {
      PreviewTarget::Drop(target)
    }
  }

  /// Feeds the cursor position at the given time.
  ///
  /// Returns the new committed target if it changed.
  pub fn update(
    &mut self,
    layouts: &[DropLayout],
    cursor: &Point,
    now: Instant,
  ) -> Option<PreviewTarget> {
    let stable = stable_drop_target_at(layouts, cursor, &self.hysteresis)
      .map(|target| self.normalize(target));

    match stable {
      Some(candidate) if candidate == self.committed => {
        // Back in the committed zone: forget any candidate.
        self.pending = None;
        None
      }
      Some(candidate) => {
        let is_same_candidate = self
          .pending
          .as_ref()
          .is_some_and(|pending| pending.target == candidate);

        if !is_same_candidate {
          self.pending = Some(PendingTarget {
            target: candidate,
            since: now,
          });
        }

        self.commit_if_dwelled(now)
      }
      None => {
        // Near a boundary (or off screen). Keep the candidate only while
        // the cursor is still within its zone; a boundary band never
        // starts a candidate of its own.
        let raw = drop_target_at(layouts, cursor)
          .map(|target| self.normalize(target));

        let is_in_pending_zone = self
          .pending
          .as_ref()
          .is_some_and(|pending| Some(&pending.target) == raw.as_ref());

        if !is_in_pending_zone {
          self.pending = None;
        }

        self.commit_if_dwelled(now)
      }
    }
  }

  /// Commits the pending candidate if it has dwelled long enough.
  fn commit_if_dwelled(&mut self, now: Instant) -> Option<PreviewTarget> {
    let has_dwelled = self.pending.as_ref().is_some_and(|pending| {
      now.saturating_duration_since(pending.since) >= self.dwell
    });

    if !has_dwelled {
      return None;
    }

    let pending = self.pending.take()?;
    self.committed = pending.target.clone();
    Some(pending.target)
  }

  /// Settles the target for a drop at the given cursor position.
  ///
  /// A drop can't flicker, so a candidate that is clearly under the
  /// cursor wins without waiting for its dwell. Near a boundary, the
  /// committed (visible) target wins.
  ///
  /// Returns `None` if the cursor isn't over any monitor, i.e. there is
  /// no valid drop target.
  pub fn settle(
    &mut self,
    layouts: &[DropLayout],
    cursor: &Point,
  ) -> Option<PreviewTarget> {
    drop_target_at(layouts, cursor)?;

    if let Some(stable) =
      stable_drop_target_at(layouts, cursor, &self.hysteresis)
    {
      self.committed = self.normalize(stable);
    }

    self.pending = None;
    Some(self.committed.clone())
  }
}

#[cfg(test)]
mod tests {
  use uuid::Uuid;
  use wm_common::TilingDirection;
  use wm_platform::Rect;

  use super::*;
  use crate::drag_preview::drop_target::{
    tests::{container, insert, layout, split, two_windows, window},
    DropNodeKind,
  };

  /// Builds a tracker whose origin equals the given target.
  fn tracker(origin: Option<DropTarget>) -> PreviewTracker {
    PreviewTracker::new(origin, DEFAULT_DWELL, Hysteresis::DEFAULT)
  }

  /// No committed changes.
  const NO_CHANGES: [PreviewTarget; 0] = [];

  /// A point.
  fn p(x: i32, y: i32) -> Point {
    Point { x, y }
  }

  /// Feeds a sequence of `(x, y, ms)` samples and collects every
  /// committed change.
  fn feed(
    tracker: &mut PreviewTracker,
    layouts: &[DropLayout],
    t0: Instant,
    samples: impl IntoIterator<Item = (i32, i32, u64)>,
  ) -> Vec<PreviewTarget> {
    samples
      .into_iter()
      .filter_map(|(x, y, ms)| {
        tracker.update(layouts, &p(x, y), t0 + Duration::from_millis(ms))
      })
      .collect()
  }

  /// Horizontal workspace with four 250 px windows (IDs 1-4).
  fn four_windows() -> DropLayout {
    layout(container(
      100,
      DropNodeKind::Workspace,
      TilingDirection::Horizontal,
      Rect::from_xy(0, 0, 1000, 1000),
      vec![
        window(1, Rect::from_xy(0, 0, 250, 1000)),
        window(2, Rect::from_xy(250, 0, 250, 1000)),
        window(3, Rect::from_xy(500, 0, 250, 1000)),
        window(4, Rect::from_xy(750, 0, 250, 1000)),
      ],
    ))
  }

  /// Converts a non-negative sample number to milliseconds.
  fn ms(value: i32) -> u64 {
    u64::try_from(value).unwrap_or(0)
  }

  #[test]
  fn starts_at_origin() {
    let tracker = tracker(None);
    assert_eq!(tracker.committed(), &PreviewTarget::Origin);
    assert_eq!(tracker.deadline(), None);
  }

  #[test]
  fn boundary_jitter_never_flips() {
    // Cursor on the diagonal between window 1's left (insert 0) and top
    // (split) quadrants, jittering ±5 px for 5 s at 125 Hz.
    let layouts = [two_windows()];
    let t0 = Instant::now();

    for origin in [None, Some(insert(100, 0)), Some(insert(100, 1))] {
      let mut tracker = tracker(origin);
      let samples = (0..625u64).map(|i| {
        let offset = if i % 2 == 0 { 5 } else { -5 };
        (50 + offset, 300 - offset, i * 8)
      });

      let changes = feed(&mut tracker, &layouts, t0, samples);
      assert!(changes.len() <= 1, "flipped: {changes:?}");
    }
  }

  #[test]
  fn jitter_across_window_boundary_is_one_slot() {
    // Between windows 1 and 2, both halves are the same slot.
    let layouts = [two_windows()];
    let t0 = Instant::now();
    let mut tracker = tracker(Some(insert(100, 0)));

    let samples = (0..500u64).map(|i| {
      let offset = if i % 2 == 0 { 5 } else { -5 };
      (500 + offset, 500, i * 10)
    });

    let changes = feed(&mut tracker, &layouts, t0, samples);
    assert_eq!(changes, vec![PreviewTarget::Drop(insert(100, 1))]);
  }

  #[test]
  fn jitter_on_zone_boundary_with_committed_side_is_stable() {
    // Committed to window 2's left quadrant, then jitter on the diagonal
    // between it and window 2's top quadrant.
    let layouts = [two_windows()];
    let t0 = Instant::now();
    let mut tracker = tracker(None);

    let settle =
      feed(&mut tracker, &layouts, t0, [(560, 500, 0), (560, 500, 100)]);
    assert_eq!(settle, vec![PreviewTarget::Drop(insert(100, 1))]);

    // Window 2's center is (750, 500); (550, 300) is on its diagonal.
    let samples = (0..600u64).map(|i| {
      let offset = if i % 3 == 0 { 5 } else { -5 };
      (550 + offset, 300 + offset / 2, 200 + i * 8)
    });

    assert_eq!(feed(&mut tracker, &layouts, t0, samples), NO_CHANGES);
  }

  #[test]
  fn slow_sweep_changes_once_per_boundary() {
    // Sweep from the far left to the far right at 1 px per 4 ms.
    let layouts = [four_windows()];
    let t0 = Instant::now();
    let mut tracker = tracker(Some(insert(100, 0)));

    let samples = (10..=990).map(|x| (x, 500, ms(x) * 4));
    let changes = feed(&mut tracker, &layouts, t0, samples);

    assert_eq!(
      changes,
      vec![
        PreviewTarget::Drop(insert(100, 1)),
        PreviewTarget::Drop(insert(100, 2)),
        PreviewTarget::Drop(insert(100, 3)),
        PreviewTarget::Drop(insert(100, 4)),
      ]
    );
  }

  #[test]
  fn slow_sweep_back_and_forth_is_symmetric() {
    let layouts = [four_windows()];
    let t0 = Instant::now();
    let mut tracker = tracker(Some(insert(100, 2)));

    // Start in the slot between windows 2 and 3 (origin), go right one
    // slot, then back.
    let right = (500..=740).map(|x| (x, 500, ms(x - 500) * 4));
    let left = (0..=240).map(|i| (740 - i, 500, 1000 + ms(i) * 4));

    let changes = feed(&mut tracker, &layouts, t0, right.chain(left));

    assert_eq!(
      changes,
      vec![PreviewTarget::Drop(insert(100, 3)), PreviewTarget::Origin]
    );
  }

  #[test]
  fn fast_flick_skips_intermediate_targets() {
    // Cross three slots in 60 ms; only the final one commits.
    let layouts = [four_windows()];
    let t0 = Instant::now();
    let mut tracker = tracker(Some(insert(100, 0)));

    let flick = (0..=13).map(|i| (20 + i * 70, 500, ms(i) * 5));
    let changes = feed(&mut tracker, &layouts, t0, flick);
    assert_eq!(changes, NO_CHANGES);

    // Resting at the end: commits once the dwell passes, with no further
    // cursor movement needed (the caller ticks at the deadline).
    let deadline =
      tracker.deadline().expect("Candidate should be pending.");
    let change = tracker.update(&layouts, &p(930, 500), deadline);
    assert_eq!(change, Some(PreviewTarget::Drop(insert(100, 4))));
  }

  #[test]
  fn flick_through_and_back_shows_nothing() {
    let layouts = [four_windows()];
    let t0 = Instant::now();
    let mut tracker = tracker(Some(insert(100, 1)));

    // From slot 1 into slot 2 for 40 ms and back.
    let samples = [
      (250, 500, 0),
      (500, 500, 10),
      (500, 500, 50),
      (250, 500, 60),
      (250, 500, 500),
    ];
    assert_eq!(feed(&mut tracker, &layouts, t0, samples), NO_CHANGES);
    assert_eq!(tracker.committed(), &PreviewTarget::Origin);
  }

  #[test]
  fn returning_to_start_restores_origin() {
    let layouts = [four_windows()];
    let t0 = Instant::now();
    let mut tracker = tracker(Some(insert(100, 1)));

    let changes = feed(
      &mut tracker,
      &layouts,
      t0,
      [
        (250, 500, 0),
        (750, 500, 10),
        (750, 500, 200),
        (250, 500, 300),
        (250, 500, 500),
      ],
    );

    assert_eq!(
      changes,
      vec![PreviewTarget::Drop(insert(100, 3)), PreviewTarget::Origin]
    );
  }

  #[test]
  fn settle_commits_clear_candidate_immediately() {
    let layouts = [four_windows()];
    let t0 = Instant::now();
    let mut tracker = tracker(Some(insert(100, 1)));

    assert_eq!(
      feed(&mut tracker, &layouts, t0, [(750, 500, 0)]),
      NO_CHANGES
    );
    assert_eq!(
      tracker.settle(&layouts, &p(750, 500)),
      Some(PreviewTarget::Drop(insert(100, 3)))
    );
  }

  #[test]
  fn settle_near_boundary_keeps_committed() {
    let layouts = [two_windows()];
    let mut tracker = tracker(Some(insert(100, 1)));

    // On window 1's left/top diagonal: not clearly in either zone.
    assert_eq!(
      tracker.settle(&layouts, &p(50, 300)),
      Some(PreviewTarget::Origin)
    );
  }

  #[test]
  fn settle_off_screen_has_no_target() {
    let layouts = [two_windows()];
    let mut tracker = tracker(None);

    assert_eq!(tracker.settle(&layouts, &p(5000, 500)), None);
  }

  #[test]
  fn split_targets_need_dwell_too() {
    let layouts = [two_windows()];
    let t0 = Instant::now();
    let mut tracker = tracker(Some(insert(100, 1)));

    let changes = feed(
      &mut tracker,
      &layouts,
      t0,
      [(750, 60, 0), (750, 60, 79), (750, 60, 80)],
    );

    assert_eq!(
      changes,
      vec![PreviewTarget::Drop(split(
        2,
        TilingDirection::Vertical,
        false
      ))]
    );
  }

  #[test]
  fn monitor_edge_jitter_never_flips() {
    // Two monitors side by side; jitter across their shared edge.
    let mut right = two_windows();
    right.monitor_rect = Rect::from_xy(1000, 0, 1000, 1000);
    right.workspace.id = Uuid::from_u128(101);
    right.workspace.rect = Rect::from_xy(1000, 0, 1000, 1000);
    right.workspace.children = vec![
      window(10, Rect::from_xy(1000, 0, 500, 1000)),
      window(11, Rect::from_xy(1500, 0, 500, 1000)),
    ];

    let layouts = [two_windows(), right];
    let t0 = Instant::now();
    let mut tracker = tracker(Some(insert(100, 2)));

    let samples = (0..500u64).map(|i| {
      let offset = if i % 2 == 0 { 4 } else { -4 };
      (1000 + offset, 500, i * 8)
    });

    assert_eq!(feed(&mut tracker, &layouts, t0, samples), NO_CHANGES);
  }
}
