// LINT: Reveals are only animated on Windows.
#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use uuid::Uuid;
use wm_common::ScratchpadPosition;
use wm_platform::Rect;

use super::SlideSide;

/// A hidden scratchpad window being shown, which slides in from the edge
/// that it's shown at (`animations.scratchpad`), or in from fully off
/// that edge like a drawer if it's a full-edge panel
/// (`animations.scratchpad_slide`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScratchpadReveal {
  /// ID of the scratchpad window.
  pub window_id: Uuid,

  /// Side that the window slides in from.
  pub side: SlideSide,

  /// Whether it slides like a drawer (see `drawer_start`).
  pub is_drawer: bool,
}

impl ScratchpadReveal {
  /// Creates a reveal for a scratchpad at the given position. Bars and
  /// sidebars slide in from their edge, and centered scratchpads drop in
  /// from above.
  #[must_use]
  pub fn new(window_id: Uuid, position: ScratchpadPosition) -> Self {
    let side = match position {
      ScratchpadPosition::Center | ScratchpadPosition::Top => {
        SlideSide::Top
      }
      ScratchpadPosition::Bottom => SlideSide::Bottom,
      ScratchpadPosition::Left => SlideSide::Left,
      ScratchpadPosition::Right => SlideSide::Right,
    };

    Self {
      window_id,
      side,
      is_drawer: false,
    }
  }

  /// Creates a drawer reveal for a full-edge panel at the given edge.
  ///
  /// Returns `None` for the center, which has no panel.
  #[must_use]
  pub fn drawer(
    window_id: Uuid,
    edge: ScratchpadPosition,
  ) -> Option<Self> {
    drawer_side(edge).map(|side| Self {
      window_id,
      side,
      is_drawer: true,
    })
  }
}

/// Gets the side a full-edge panel at the given edge slides in from and
/// out to, or `None` for the center.
#[must_use]
pub fn drawer_side(edge: ScratchpadPosition) -> Option<SlideSide> {
  match edge {
    ScratchpadPosition::Center => None,
    ScratchpadPosition::Top => Some(SlideSide::Top),
    ScratchpadPosition::Bottom => Some(SlideSide::Bottom),
    ScratchpadPosition::Left => Some(SlideSide::Left),
    ScratchpadPosition::Right => Some(SlideSide::Right),
  }
}

/// Pixels of a slid-out drawer's frame kept over its monitor.
///
/// A window that touches no monitor at all is moved to another DPI
/// context by Windows, and some apps (e.g. Chrome) then keep a stale
/// size after sliding back in without a resize: they stop answering hit
/// tests, so their edges can't be dragged. The frame includes the
/// invisible resize borders, so this pixel never shows.
pub const DRAWER_KEEP_ON_MONITOR_PX: i32 = 1;

/// Gets where a drawer shown at `shown` is when it's slid out: moved
/// across its edge until only `DRAWER_KEEP_ON_MONITOR_PX` of its frame
/// is left before that edge. A panel is flush against its monitor's
/// edge, so it's just off its own monitor, yet still on it for Windows.
#[must_use]
pub fn drawer_hidden_frame(shown: &Rect, side: SlideSide) -> Rect {
  let keep = DRAWER_KEEP_ON_MONITOR_PX;
  let (offset_x, offset_y) = match side {
    SlideSide::Left => (-(shown.width() - keep).max(0), 0),
    SlideSide::Right => ((shown.width() - keep).max(0), 0),
    SlideSide::Top => (0, -(shown.height() - keep).max(0)),
    SlideSide::Bottom => (0, (shown.height() - keep).max(0)),
  };

  Rect::from_xy(
    shown.x() + offset_x,
    shown.y() + offset_y,
    shown.width(),
    shown.height(),
  )
}

/// Gets where a drawer sliding in to `target` starts.
///
/// A drawer still sliding out (or slid out and left there) is at
/// `current`, somewhere on its way between its hidden frame and
/// `target`: it turns around from there, so a toggle mid-slide reverses
/// it without a jump. Anywhere else, including already at `target`
/// (e.g. hidden without sliding), it starts from its hidden frame.
#[must_use]
pub fn drawer_start(
  current: Option<&Rect>,
  target: &Rect,
  side: SlideSide,
) -> Rect {
  let hidden = drawer_hidden_frame(target, side);

  current
    .filter(|current| is_on_drawer_path(current, &hidden, target))
    .cloned()
    .unwrap_or(hidden)
}

/// Whether `current` lies on the straight path from `hidden` to `target`
/// (including `hidden`, excluding `target`), at the same size.
fn is_on_drawer_path(
  current: &Rect,
  hidden: &Rect,
  target: &Rect,
) -> bool {
  let between = |value: i32, from: i32, to: i32| {
    value != to && value >= from.min(to) && value <= from.max(to)
  };

  if current.width() != target.width()
    || current.height() != target.height()
  {
    return false;
  }

  if hidden.y() == target.y() {
    current.y() == target.y()
      && between(current.x(), hidden.x(), target.x())
  } else {
    current.x() == target.x()
      && between(current.y(), hidden.y(), target.y())
  }
}

#[cfg(test)]
mod tests {
  use uuid::Uuid;
  use wm_common::ScratchpadPosition;
  use wm_platform::Rect;

  use super::{
    drawer_hidden_frame, drawer_side, drawer_start, ScratchpadReveal,
  };
  use crate::animations::SlideSide;

  #[test]
  fn slides_in_from_the_edge_of_the_position() {
    let side =
      |position| ScratchpadReveal::new(Uuid::new_v4(), position).side;

    assert_eq!(side(ScratchpadPosition::Center), SlideSide::Top);
    assert_eq!(side(ScratchpadPosition::Top), SlideSide::Top);
    assert_eq!(side(ScratchpadPosition::Bottom), SlideSide::Bottom);
    assert_eq!(side(ScratchpadPosition::Left), SlideSide::Left);
    assert_eq!(side(ScratchpadPosition::Right), SlideSide::Right);
  }

  #[test]
  fn drawers_slide_from_their_edge_and_never_from_the_center() {
    let id = Uuid::new_v4();
    let drawer = ScratchpadReveal::drawer(id, ScratchpadPosition::Left)
      .expect("left drawer");

    assert!(drawer.is_drawer);
    assert_eq!(drawer.side, SlideSide::Left);
    assert!(
      !ScratchpadReveal::new(id, ScratchpadPosition::Left).is_drawer
    );
    assert!(
      ScratchpadReveal::drawer(id, ScratchpadPosition::Center).is_none()
    );
    assert_eq!(drawer_side(ScratchpadPosition::Top), Some(SlideSide::Top));
    assert_eq!(
      drawer_side(ScratchpadPosition::Bottom),
      Some(SlideSide::Bottom)
    );
  }

  #[test]
  fn drawer_hides_just_past_its_edge() {
    // A left panel on a second monitor at x = 1920: it hides just past
    // that monitor's left edge, not the first monitor's.
    let left = Rect::from_xy(1920, 40, 400, 1000);
    assert_eq!(
      drawer_hidden_frame(&left, SlideSide::Left),
      Rect::from_xy(1521, 40, 400, 1000)
    );

    let right = Rect::from_xy(1520, 40, 400, 1000);
    assert_eq!(
      drawer_hidden_frame(&right, SlideSide::Right),
      Rect::from_xy(1919, 40, 400, 1000)
    );

    // A top bar drops down from above its edge.
    let top = Rect::from_xy(0, 40, 1920, 300);
    assert_eq!(
      drawer_hidden_frame(&top, SlideSide::Top),
      Rect::from_xy(0, -259, 1920, 300)
    );

    let bottom = Rect::from_xy(0, 780, 1920, 300);
    assert_eq!(
      drawer_hidden_frame(&bottom, SlideSide::Bottom),
      Rect::from_xy(0, 1079, 1920, 300)
    );
  }

  /// Owner's bug report: a left panel slid out entirely off its (only)
  /// monitor, and after sliding back in Chrome answered no hit tests, so
  /// its right edge couldn't be resized. The hidden frame must keep
  /// touching the monitor it's flush against.
  #[test]
  fn hidden_drawer_still_touches_its_monitor() {
    let monitor = Rect::from_xy(0, 0, 3840, 2400);

    for (shown, side) in [
      (Rect::from_xy(0, 0, 1620, 2400), SlideSide::Left),
      (Rect::from_xy(2220, 0, 1620, 2400), SlideSide::Right),
      (Rect::from_xy(0, 0, 3840, 900), SlideSide::Top),
      (Rect::from_xy(0, 1500, 3840, 900), SlideSide::Bottom),
    ] {
      let hidden = drawer_hidden_frame(&shown, side);

      let overlap_x =
        hidden.right.min(monitor.right) - hidden.left.max(monitor.left);
      let overlap_y =
        hidden.bottom.min(monitor.bottom) - hidden.top.max(monitor.top);
      assert!(overlap_x >= 1 && overlap_y >= 1, "{side:?}: {hidden:?}");

      // And only by that pixel.
      assert!(overlap_x <= 1 || overlap_y <= 1, "{side:?}: {hidden:?}");
    }
  }

  #[test]
  fn drawer_starts_off_its_edge() {
    let target = Rect::from_xy(0, 0, 400, 1000);
    let hidden = Rect::from_xy(-399, 0, 400, 1000);

    assert_eq!(drawer_start(None, &target, SlideSide::Left), hidden);

    // Slid out and left there.
    assert_eq!(
      drawer_start(Some(&hidden), &target, SlideSide::Left),
      hidden
    );

    // Hidden without sliding: still at its target, so it slides in from
    // off its edge rather than not at all.
    assert_eq!(
      drawer_start(Some(&target), &target, SlideSide::Left),
      hidden
    );
  }

  #[test]
  fn toggle_mid_slide_turns_the_drawer_around() {
    let target = Rect::from_xy(0, 0, 1920, 300);
    let halfway = Rect::from_xy(0, -150, 1920, 300);

    assert_eq!(
      drawer_start(Some(&halfway), &target, SlideSide::Top),
      halfway
    );
  }

  #[test]
  fn drawer_elsewhere_starts_off_its_edge() {
    let target = Rect::from_xy(0, 0, 400, 1000);
    let hidden = Rect::from_xy(-399, 0, 400, 1000);

    // Beyond the hidden frame, off the path, resized, or past the target.
    for current in [
      Rect::from_xy(-800, 0, 400, 1000),
      Rect::from_xy(-200, 50, 400, 1000),
      Rect::from_xy(-200, 0, 300, 1000),
      Rect::from_xy(100, 0, 400, 1000),
    ] {
      assert_eq!(
        drawer_start(Some(&current), &target, SlideSide::Left),
        hidden
      );
    }
  }
}
