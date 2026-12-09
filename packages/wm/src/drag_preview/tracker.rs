//! Pure state machine that decides when the drag preview's target
//! changes.
//!
//! Three mechanisms keep the preview from flickering:
//!
//!  1. Targets are computed against frozen `DropLayout`s, so the preview
//!     reflowing the live layout can't move the zones.
//!  2. Hysteresis: a new target only becomes a candidate once the cursor
//!     is clearly inside its zone (see `is_stable_at`). Within the margin
//!     of a boundary, nothing changes.
//!  3. Dwell: a candidate must stay the winner for `dwell` before it's
//!     committed, so a fast flick across a zone never shows it.
//!
//! The dragged window's own original rect (`OriginZone`) is a zone of its
//! own on top of the frozen layouts: while the cursor is inside it, the
//! target is the origin, and leaving it needs the same margin as any
//! other zone. The frozen layouts are taken without the dragged window,
//! so without this zone its area would belong to its neighbours' zones
//! and the layout would reshuffle as soon as the drag starts.
//!
//! Inside the origin zone, the target is picked by the direction the
//! window was moved in (see `grab_move`): the origin in the dead zone
//! around the grab point, else the window on that side of its group. The
//! direction has its own hysteresis, and the same dwell applies. Once
//! the committed target was picked inside the zone, direction changes
//! inside it don't need the zone's margin (which only guards entering
//! and leaving it), so they also work with the cursor near the zone's
//! edge, e.g. on a title bar.
//!
//! The layout is only changed when the committed target changes.

use std::time::{Duration, Instant};

use wm_platform::{Point, Rect};

use super::{
  drop_target::{
    drop_hit_at, drop_target_at, is_stable_at, DropLayout, DropTarget,
    Hysteresis,
  },
  grab_move::{classify, displacement, GrabDirection, GrabMoves},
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

/// The dragged window's original rect, frozen at drag start.
#[derive(Clone, Debug)]
pub struct OriginZone {
  /// Rect of the window at its origin.
  pub rect: Rect,

  /// Scale factor of the monitor the rect is on.
  pub scale_factor: f32,

  /// Direction targets inside the rect, if any. Without them, the whole
  /// rect maps to the origin.
  pub moves: Option<GrabMoves>,
}

/// A candidate target waiting for its dwell to pass.
#[derive(Clone, Debug, PartialEq)]
struct PendingTarget {
  /// The candidate.
  target: PreviewTarget,

  /// When the candidate first became the stable target.
  since: Instant,

  /// Whether the candidate was last picked inside the origin zone.
  from_zone: bool,
}

/// Tracks the committed preview target from cursor positions over time.
#[derive(Clone, Debug)]
pub struct PreviewTracker {
  /// Target currently shown in the layout.
  committed: PreviewTarget,

  /// Candidate waiting for its dwell to pass.
  pending: Option<PendingTarget>,

  /// The dragged window's original rect, if it's on screen. The cursor
  /// being inside it maps to `PreviewTarget::Origin`.
  origin_zone: Option<OriginZone>,

  /// Drop target equivalent to the original position, if it can be
  /// expressed as one. Hitting it maps to `PreviewTarget::Origin`.
  origin_equivalent: Option<DropTarget>,

  /// Dwell before a new candidate is committed.
  dwell: Duration,

  /// Hysteresis margins.
  hysteresis: Hysteresis,

  /// Direction the window was moved in from the grab point (`None` in
  /// the dead zone), classified from every cursor sample.
  grab_direction: Option<GrabDirection>,

  /// Whether the committed target was picked inside the origin zone.
  /// While it is, targets inside the zone don't need its margin.
  committed_in_zone: bool,
}

impl PreviewTracker {
  /// Creates a tracker whose committed target is the original position.
  ///
  /// The drag starts with the cursor at the grab point inside the origin
  /// zone, so the origin counts as picked inside the zone.
  #[must_use]
  pub fn new(
    origin_zone: Option<OriginZone>,
    origin_equivalent: Option<DropTarget>,
    dwell: Duration,
    hysteresis: Hysteresis,
  ) -> Self {
    Self {
      committed: PreviewTarget::Origin,
      pending: None,
      origin_zone,
      origin_equivalent,
      dwell,
      hysteresis,
      grab_direction: None,
      committed_in_zone: true,
    }
  }

  /// Gets the committed target.
  #[must_use]
  pub fn committed(&self) -> &PreviewTarget {
    &self.committed
  }

  /// Sets the committed target (the one actually shown) and forgets any
  /// candidate. Used when a committed target couldn't be applied.
  pub fn reset(&mut self, committed: PreviewTarget) {
    self.committed = committed;
    self.pending = None;
  }

  /// Forgets any candidate, so there is no deadline.
  pub fn clear_pending(&mut self) {
    self.pending = None;
  }

  /// Sets the origin zone (`None` while it isn't on screen, e.g. its
  /// workspace is no longer displayed).
  ///
  /// Once the zone was off screen, the cursor has left it: coming back
  /// needs its margin again.
  pub fn set_origin_zone(&mut self, origin_zone: Option<OriginZone>) {
    if origin_zone.is_none() {
      self.committed_in_zone = false;
    }

    self.origin_zone = origin_zone;
  }

  /// Gets the origin zone if it contains the point.
  fn origin_zone_at(&self, point: &Point) -> Option<&OriginZone> {
    self
      .origin_zone
      .as_ref()
      .filter(|zone| zone.rect.contains_point(point))
  }

  /// Classifies the cursor's displacement from the grab point, with
  /// hysteresis relative to the previous direction.
  ///
  /// Every sample is classified, inside the origin zone or not, so the
  /// direction is current whenever the cursor is inside it.
  fn observe(&mut self, cursor: &Point) {
    let direction = self
      .origin_zone
      .as_ref()
      .and_then(|zone| zone.moves.as_ref())
      .map(|moves| {
        classify(
          displacement(&moves.grab_point, cursor),
          self.grab_direction,
          &moves.thresholds,
        )
      });

    if let Some(direction) = direction {
      self.grab_direction = direction;
    }
  }

  /// Gets the target inside the origin zone: the target of the current
  /// direction, or the origin in the dead zone.
  fn zone_target(&self, zone: &OriginZone) -> PreviewTarget {
    zone
      .moves
      .as_ref()
      .zip(self.grab_direction)
      .and_then(|(moves, direction)| moves.target(direction))
      .map_or(PreviewTarget::Origin, |target| {
        self.normalize(target.clone())
      })
  }

  /// Gets the target under a point, without hysteresis.
  ///
  /// Returns `None` if the point isn't on any monitor.
  fn target_at(
    &self,
    layouts: &[DropLayout],
    point: &Point,
  ) -> Option<PreviewTarget> {
    if let Some(zone) = self.origin_zone_at(point) {
      return Some(self.zone_target(zone));
    }

    drop_target_at(layouts, point).map(|target| self.normalize(target))
  }

  /// Gets the target under a point, but only if the point is clearly
  /// inside its zone (see `is_stable_at`), and whether it was picked
  /// inside the origin zone.
  ///
  /// Inside the origin zone, the target is stable without the margin if
  /// the committed target was also picked inside it.
  ///
  /// Returns `None` when the point is within the margin of a zone
  /// boundary or off screen.
  fn stable_target_at(
    &self,
    layouts: &[DropLayout],
    point: &Point,
  ) -> Option<(PreviewTarget, bool)> {
    let (target, margin, from_zone) =
      if let Some(zone) = self.origin_zone_at(point) {
        let target = self.zone_target(zone);

        if self.committed_in_zone {
          return Some((target, true));
        }

        let margin = self
          .hysteresis
          .margin_for_rect(Some(&zone.rect), zone.scale_factor);
        (target, margin, true)
      } else {
        let hit = drop_hit_at(layouts, point)?;
        let margin = self.hysteresis.margin_for(&hit);
        (self.normalize(hit.target), margin, false)
      };

    is_stable_at(point, margin, &target, |probe| {
      self.target_at(layouts, probe)
    })
    .then_some((target, from_zone))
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
    self.observe(cursor);
    self.step(layouts, cursor, now)
  }

  /// Updates the candidate for the cursor position (with the direction
  /// already classified) and commits it once its dwell has passed.
  ///
  /// Returns the new committed target if it changed.
  fn step(
    &mut self,
    layouts: &[DropLayout],
    cursor: &Point,
    now: Instant,
  ) -> Option<PreviewTarget> {
    match self.stable_target_at(layouts, cursor) {
      Some((candidate, from_zone)) if candidate == self.committed => {
        // Back in the committed zone: forget any candidate.
        self.pending = None;
        self.committed_in_zone = from_zone;
        None
      }
      Some((candidate, from_zone)) => {
        match self.pending.as_mut() {
          Some(pending) if pending.target == candidate => {
            pending.from_zone = from_zone;
          }
          _ => {
            tracing::debug!(
              "Drag preview candidate at cursor ({}, {}), in own area:                {from_zone}: {candidate:?}",
              cursor.x,
              cursor.y
            );
            self.pending = Some(PendingTarget {
              target: candidate,
              since: now,
              from_zone,
            });
          }
        }

        self.commit_if_dwelled(now)
      }
      None => {
        // Near a boundary (or off screen). Keep the candidate only while
        // the cursor is still within its zone; a boundary band never
        // starts a candidate of its own.
        let raw = self.target_at(layouts, cursor);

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
    self.committed_in_zone = pending.from_zone;
    Some(pending.target)
  }

  /// Settles the target for a drop at the given cursor position and
  /// time.
  ///
  /// Outside the origin zone, a drop can't flicker, so a candidate that
  /// is clearly under the cursor wins without waiting for its dwell; near
  /// a boundary, the committed (visible) target wins. Inside the origin
  /// zone, the target depends on how the window was moved rather than on
  /// where it is, so a quick move and release would drop at a layout
  /// never shown: the committed target wins, unless a candidate's dwell
  /// has passed by `now`.
  ///
  /// Returns `None` if the cursor isn't over any monitor, i.e. there is
  /// no valid drop target.
  pub fn settle(
    &mut self,
    layouts: &[DropLayout],
    cursor: &Point,
    now: Instant,
  ) -> Option<PreviewTarget> {
    self.observe(cursor);
    self.target_at(layouts, cursor)?;

    if self.origin_zone_at(cursor).is_some() {
      self.step(layouts, cursor, now);
    } else if let Some((stable, from_zone)) =
      self.stable_target_at(layouts, cursor)
    {
      self.committed = stable;
      self.committed_in_zone = from_zone;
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
  use crate::drag_preview::{
    drop_target::{
      tests::{container, insert, layout, split, two_windows, window},
      DropNodeKind,
    },
    grab_move::thresholds,
  };

  /// Builds a tracker whose origin equals the given target.
  fn tracker(origin: Option<DropTarget>) -> PreviewTracker {
    PreviewTracker::new(None, origin, DEFAULT_DWELL, Hysteresis::DEFAULT)
  }

  /// Builds a tracker for a window that was the middle third of
  /// `H[1 x 2]`: the frozen layout is `two_windows`, and the origin zone
  /// covers the middle third.
  fn middle_third_tracker() -> PreviewTracker {
    PreviewTracker::new(
      Some(OriginZone {
        rect: Rect::from_xy(333, 0, 334, 1000),
        scale_factor: 1.0,
        moves: None,
      }),
      Some(insert(100, 1)),
      DEFAULT_DWELL,
      Hysteresis::DEFAULT,
    )
  }

  /// Frozen layout of `H[a b]` without `a`: window 2 (`b`) fills the
  /// workspace.
  fn lone_window() -> DropLayout {
    layout(container(
      100,
      DropNodeKind::Workspace,
      TilingDirection::Horizontal,
      Rect::from_xy(0, 0, 1000, 1000),
      vec![window(2, Rect::from_xy(0, 0, 1000, 1000))],
    ))
  }

  /// Rect of `a` in `H[a b]`.
  fn left_half() -> Rect {
    Rect::from_xy(0, 0, 500, 1000)
  }

  /// Builds a tracker for `a` in `H[a b]` grabbed at the given point,
  /// with the given thresholds and direction targets (up, down, left,
  /// right).
  fn grab_tracker(
    grab_point: Point,
    thresholds: [f32; 4],
    targets: [Option<DropTarget>; 4],
    origin_equivalent: Option<DropTarget>,
  ) -> PreviewTracker {
    PreviewTracker::new(
      Some(OriginZone {
        rect: left_half(),
        scale_factor: 1.0,
        moves: Some(GrabMoves {
          grab_point,
          thresholds,
          targets,
        }),
      }),
      origin_equivalent,
      DEFAULT_DWELL,
      Hysteresis::DEFAULT,
    )
  }

  /// `a` in `H[a b]` grabbed at its center, with its real direction
  /// targets: up and down split `b`; left and right are along the group's
  /// axis, so the origin.
  fn h_pair_tracker() -> PreviewTracker {
    grab_tracker(
      p(250, 500),
      [24.0; 4],
      [
        Some(split(2, TilingDirection::Vertical, false)),
        Some(split(2, TilingDirection::Vertical, true)),
        None,
        None,
      ],
      Some(insert(100, 0)),
    )
  }

  /// Distinct synthetic targets in all four directions, grabbed at the
  /// given point.
  fn four_way_tracker(grab_point: Point) -> PreviewTracker {
    grab_tracker(grab_point, [24.0; 4], four_way_targets(), None)
  }

  /// Targets of `four_way_tracker` (up, down, left, right).
  fn four_way_targets() -> [Option<DropTarget>; 4] {
    [
      Some(split(2, TilingDirection::Vertical, false)),
      Some(split(2, TilingDirection::Vertical, true)),
      Some(insert(100, 0)),
      Some(insert(100, 1)),
    ]
  }

  /// Gets the committed target of a direction of `four_way_tracker`.
  fn four_way(direction: GrabDirection) -> PreviewTarget {
    four_way_targets()[direction.index()]
      .clone()
      .map_or(PreviewTarget::Origin, PreviewTarget::Drop)
  }

  #[test]
  fn moving_up_inside_own_rect_targets_above_group() {
    let layouts = [lone_window()];
    let t0 = Instant::now();
    let mut tracker = h_pair_tracker();

    let changes = feed(
      &mut tracker,
      &layouts,
      t0,
      [
        (250, 500, 0),
        (250, 460, 10),
        (250, 460, 50),
        (250, 460, 90),
      ],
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
  fn small_moves_around_grab_point_change_nothing() {
    let layouts = [lone_window()];
    let t0 = Instant::now();
    let mut tracker = h_pair_tracker();

    // Every point within 20 px of the grab point, resting on each.
    let samples = (-20..=20)
      .step_by(4)
      .flat_map(|dx: i32| {
        (-20..=20).step_by(4).map(move |dy: i32| (dx, dy))
      })
      .filter(|(dx, dy)| dx * dx + dy * dy <= 400)
      .enumerate()
      .flat_map(|(i, (dx, dy))| {
        let t = u64::try_from(i).unwrap_or(0) * 200;
        [(250 + dx, 500 + dy, t), (250 + dx, 500 + dy, t + 150)]
      });

    assert_eq!(feed(&mut tracker, &layouts, t0, samples), NO_CHANGES);
  }

  #[test]
  fn returning_to_grab_point_restores_origin() {
    let layouts = [lone_window()];
    let t0 = Instant::now();
    let mut tracker = h_pair_tracker();

    let changes = feed(
      &mut tracker,
      &layouts,
      t0,
      [
        (250, 440, 0),
        (250, 440, 100),
        (250, 500, 200),
        (250, 500, 300),
      ],
    );

    assert_eq!(
      changes,
      vec![
        PreviewTarget::Drop(split(2, TilingDirection::Vertical, false)),
        PreviewTarget::Origin
      ]
    );
  }

  #[test]
  fn direction_giving_origin_layout_is_origin() {
    // Moving `a` left in `H[a b]` gives `H[a b]`.
    let layouts = [lone_window()];
    let t0 = Instant::now();
    let mut tracker = h_pair_tracker();

    let changes =
      feed(&mut tracker, &layouts, t0, [(150, 500, 0), (150, 500, 200)]);

    assert_eq!(changes, NO_CHANGES);
  }

  #[test]
  fn equivalent_target_outside_own_rect_doesnt_reflow() {
    // Up inside `a` and the top of `b` are the same target.
    let layouts = [lone_window()];
    let t0 = Instant::now();
    let mut tracker = h_pair_tracker();

    let changes = feed(
      &mut tracker,
      &layouts,
      t0,
      [
        (250, 440, 0),
        (250, 440, 100),
        (700, 60, 200),
        (700, 60, 400),
      ],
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
  fn diagonal_jitter_commits_at_most_once() {
    // Up-left of the grab point at 60 px, ±5 px for 4 s at 125 Hz.
    let layouts = [lone_window()];
    let t0 = Instant::now();
    let mut tracker = four_way_tracker(p(250, 500));

    let samples = (0..500u64).map(|i| {
      let offset = if i % 2 == 0 { 5 } else { -5 };
      (250 - 42 + offset, 500 - 42 - offset, i * 8)
    });

    let changes = feed(&mut tracker, &layouts, t0, samples);
    assert!(changes.len() <= 1, "flipped: {changes:?}");
  }

  #[test]
  fn threshold_radius_jitter_commits_at_most_once() {
    let layouts = [lone_window()];
    let t0 = Instant::now();
    let mut tracker = four_way_tracker(p(250, 500));

    for (dx, dy) in [(0, -1), (0, 1), (-1, 0), (1, 0)] {
      let samples = (0..500u64).map(|i| {
        let radius = if i % 2 == 0 { 20 } else { 28 };
        (250 + dx * radius, 500 + dy * radius, i * 8)
      });

      let changes = feed(&mut tracker, &layouts, t0, samples);
      assert!(changes.len() <= 1, "flipped: {changes:?}");

      // Back to the grab point before the next direction.
      feed(
        &mut tracker,
        &layouts,
        t0,
        [(250, 500, 4000), (250, 500, 4100)],
      );
      tracker.reset(PreviewTarget::Origin);
    }
  }

  #[test]
  fn fast_flick_across_directions_commits_final_one() {
    let layouts = [lone_window()];
    let t0 = Instant::now();
    let mut tracker = four_way_tracker(p(250, 500));

    let changes = feed(
      &mut tracker,
      &layouts,
      t0,
      [
        (250, 450, 0),
        (250, 450, 30),
        (200, 500, 40),
        (200, 500, 70),
        (300, 500, 80),
        (300, 500, 110),
        (250, 550, 120),
        (250, 550, 300),
      ],
    );

    assert_eq!(changes, vec![four_way(GrabDirection::Down)]);
  }

  #[test]
  fn title_bar_grab_tiny_moves_never_reflow_then_direction_works() {
    // Grabbed near the top right corner of `a`: within the zone's margin
    // of the edge shared with `b`.
    let layouts = [lone_window()];
    let t0 = Instant::now();
    let mut tracker = four_way_tracker(p(485, 15));

    let tiny = (0..200u64).map(|i| {
      let offset = i32::try_from(i % 11).unwrap_or(0) - 5;
      (485 + offset, 15 + offset / 2, i * 8)
    });
    assert_eq!(feed(&mut tracker, &layouts, t0, tiny), NO_CHANGES);

    // Down along the shared edge: still within the zone's margin, yet
    // the direction commits.
    let changes = feed(
      &mut tracker,
      &layouts,
      t0,
      [(485, 60, 2000), (485, 60, 2100)],
    );
    assert_eq!(changes, vec![four_way(GrabDirection::Down)]);
  }

  #[test]
  fn threshold_scales_with_dpi() {
    // A 45 px move up on a 600 px tall window: past the 36 px threshold
    // (6% of its height) at 100%, under the 72 px one at 225%.
    let zone = Rect::from_xy(0, 0, 600, 600);
    let room = [f32::INFINITY; 4];

    let commits = |scale_factor: f32| {
      let mut tracker = PreviewTracker::new(
        Some(OriginZone {
          rect: zone.clone(),
          scale_factor,
          moves: Some(GrabMoves {
            grab_point: p(300, 300),
            thresholds: thresholds(&zone, scale_factor, room),
            targets: four_way_targets(),
          }),
        }),
        None,
        DEFAULT_DWELL,
        Hysteresis::DEFAULT,
      );

      feed(
        &mut tracker,
        &[lone_window()],
        Instant::now(),
        [(300, 255, 0), (300, 255, 200)],
      )
    };

    assert_eq!(commits(1.0), vec![four_way(GrabDirection::Up)]);
    assert_eq!(commits(2.25), NO_CHANGES);
  }

  #[test]
  fn settle_inside_own_rect_drops_shown_or_dwelled_target() {
    let layouts = [lone_window()];
    let t0 = Instant::now();
    let below =
      PreviewTarget::Drop(split(2, TilingDirection::Vertical, true));

    // Released right away: the shown origin is dropped.
    let mut tracker = h_pair_tracker();
    assert_eq!(
      feed(&mut tracker, &layouts, t0, [(250, 650, 0)]),
      NO_CHANGES
    );
    assert_eq!(
      tracker.settle(&layouts, &p(250, 650), t0 + ms_after(10)),
      Some(PreviewTarget::Origin)
    );

    // Released once the dwell has passed (before the tick showed it).
    let mut tracker = h_pair_tracker();
    assert_eq!(
      feed(&mut tracker, &layouts, t0, [(250, 650, 0)]),
      NO_CHANGES
    );
    assert_eq!(
      tracker.settle(&layouts, &p(250, 650), t0 + DEFAULT_DWELL),
      Some(below)
    );
  }

  /// A duration in milliseconds.
  fn ms_after(value: u64) -> Duration {
    Duration::from_millis(value)
  }

  #[test]
  fn cursor_inside_origin_zone_never_reflows() {
    // Without the origin zone, the top of the middle third is the top
    // quadrant of window 1 or 2 (a split).
    let layouts = [two_windows()];
    let t0 = Instant::now();
    let mut tracker = middle_third_tracker();

    for y in [15, 300, 500, 985] {
      let samples = (333..=667)
        .step_by(5)
        .flat_map(|x| [(x, y, 0), (x, y, 100), (x, y, 200)])
        .collect::<Vec<_>>();

      for (x, y, ms) in samples {
        let change = tracker.update(
          &layouts,
          &p(x, y),
          t0 + Duration::from_millis(ms),
        );
        assert_eq!(change, None, "reflowed at ({x}, {y})");
      }

      assert_eq!(
        tracker.settle(&layouts, &p(500, y), t0 + ms_after(300)),
        Some(PreviewTarget::Origin)
      );
    }
  }

  #[test]
  fn leaving_origin_zone_needs_margin_and_return_restores() {
    let layouts = [two_windows()];
    let t0 = Instant::now();
    let mut tracker = middle_third_tracker();

    // Just outside the zone's left edge, in window 1's top (split) zone
    // but within the margin: no change.
    assert_eq!(
      feed(&mut tracker, &layouts, t0, [(320, 60, 0), (320, 60, 200)]),
      NO_CHANGES
    );

    // Clearly in window 1's left zone, then back into the zone.
    let changes = feed(
      &mut tracker,
      &layouts,
      t0,
      [
        (100, 500, 300),
        (100, 500, 400),
        (500, 15, 500),
        (500, 15, 600),
      ],
    );

    assert_eq!(
      changes,
      vec![PreviewTarget::Drop(insert(100, 0)), PreviewTarget::Origin]
    );
  }

  #[test]
  fn origin_zone_off_screen_is_ignored() {
    // E.g. the origin workspace is no longer displayed.
    let layouts = [two_windows()];
    let t0 = Instant::now();
    let mut tracker = middle_third_tracker();
    tracker.set_origin_zone(None);

    let changes =
      feed(&mut tracker, &layouts, t0, [(400, 60, 0), (400, 60, 100)]);

    assert_eq!(
      changes,
      vec![PreviewTarget::Drop(split(
        1,
        TilingDirection::Vertical,
        false
      ))]
    );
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
      tracker.settle(&layouts, &p(750, 500), t0),
      Some(PreviewTarget::Drop(insert(100, 3)))
    );
  }

  #[test]
  fn settle_near_boundary_keeps_committed() {
    let layouts = [two_windows()];
    let mut tracker = tracker(Some(insert(100, 1)));

    // On window 1's left/top diagonal: not clearly in either zone.
    assert_eq!(
      tracker.settle(&layouts, &p(50, 300), Instant::now()),
      Some(PreviewTarget::Origin)
    );
  }

  #[test]
  fn settle_off_screen_has_no_target() {
    let layouts = [two_windows()];
    let mut tracker = tracker(None);

    assert_eq!(
      tracker.settle(&layouts, &p(5000, 500), Instant::now()),
      None
    );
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
