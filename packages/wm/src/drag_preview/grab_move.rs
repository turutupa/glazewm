//! Direction targets inside the dragged window's own area.
//!
//! While the cursor is inside the window's original rect (the origin
//! zone), the target isn't picked by where the cursor is, but by which
//! way the window was moved: the cursor's displacement from the grab
//! point (where the window was grabbed, wherever on the window that is).
//!
//! - Below a threshold, the target is the origin (dead zone).
//! - Past it, the dominant axis picks a direction, and the target is "the
//!   window on that side of the sibling next to it" (see `neighbour` and
//!   `direction_target` in `session` for the rules).
//!
//! Only the axis perpendicular to the group's tiling direction has
//! direction targets (up and down in a horizontal group, left and right
//! in a vertical one): that's what the neighbour zones can't express.
//! Along the group's own axis, the own area stays the origin and windows
//! are reordered through the neighbour zones once the cursor reaches a
//! neighbour; otherwise a move of a few dozen pixels would swap windows
//! while the dragged one still covers its own area.
//!
//! Two hysteresis bands keep this from flickering:
//!
//! - Radius: leaving the origin needs `threshold`, returning to it needs
//!   `RETURN_RATIO * threshold` (a Schmitt trigger).
//! - Angle: switching to the other axis needs that axis' component to be
//!   more than `AXIS_SWITCH_RATIO` times the current one, i.e. a dead band
//!   around the 45° diagonals. Moves along the group's axis are still
//!   classified (and map to the origin), so this band also applies when
//!   turning from them to the perpendicular axis.

use wm_common::TilingDirection;
use wm_platform::{Point, Rect};

use super::drop_target::DropTarget;

/// Minimum threshold in pixels at 96 DPI (scaled by the monitor's scale
/// factor, e.g. 72 px at 225%).
///
/// Well above hand jitter and the OS drag thresholds (4-10 px), and above
/// the incidental drift of a drag that's meant to go elsewhere, so a grab
/// followed by adjustments never reflows.
pub const MIN_THRESHOLD_PX: f32 = 32.0;

/// Threshold as a fraction of the window's extent along the direction's
/// axis, for large windows (e.g. 139 px for a 2310 px tall window when
/// moving up or down).
pub const THRESHOLD_FRACTION: f32 = 0.06;

/// Returning to the origin needs the displacement to drop to this
/// fraction of the threshold. The 40% band (at least 29 px at 225% DPI)
/// is far larger than the jitter of a resting hand (a few px), so
/// hovering at the threshold radius can't toggle.
pub const RETURN_RATIO: f32 = 0.6;

/// Switching to the other axis needs that axis' component to exceed the
/// current axis' component by this ratio: the direction only changes
/// once the movement is more than ~54.5° away from the current axis
/// (`atan(1.4)`), leaving a 19° dead band around each 45° diagonal. The
/// same ratio is commonly used for direction locking of pan gestures.
pub const AXIS_SWITCH_RATIO: f32 = 1.4;

/// Near a screen edge (with no monitor beyond), the threshold towards
/// that edge is capped to this fraction of the room left before the
/// edge, since the cursor can't move further. E.g. a title bar grabbed
/// 15 px below the top of the screen can still move the window up, by
/// moving the cursor at least 11 px up, while smaller moves don't.
pub const EDGE_ROOM_FRACTION: f32 = 0.75;

/// Floor of the edge-capped threshold in pixels at 96 DPI, unless the
/// room left is smaller (then the threshold is the room itself).
pub const EDGE_MIN_THRESHOLD_PX: f32 = 8.0;

/// Smallest threshold in pixels: with no room left at all, a direction
/// can't be reached, rather than be picked without any movement.
const MIN_EDGE_ROOM_PX: f32 = 1.0;

/// A direction the window was moved in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrabDirection {
  /// Towards the top.
  Up,

  /// Towards the bottom.
  Down,

  /// Towards the left.
  Left,

  /// Towards the right.
  Right,
}

impl GrabDirection {
  /// All directions, in `index` order.
  pub const ALL: [GrabDirection; 4] = [
    GrabDirection::Up,
    GrabDirection::Down,
    GrabDirection::Left,
    GrabDirection::Right,
  ];

  /// Gets the index of the direction in `ALL`.
  #[must_use]
  pub fn index(self) -> usize {
    match self {
      GrabDirection::Up => 0,
      GrabDirection::Down => 1,
      GrabDirection::Left => 2,
      GrabDirection::Right => 3,
    }
  }

  /// Gets the tiling direction of the axis the direction is on.
  #[must_use]
  pub fn axis(self) -> TilingDirection {
    match self {
      GrabDirection::Up | GrabDirection::Down => TilingDirection::Vertical,
      GrabDirection::Left | GrabDirection::Right => {
        TilingDirection::Horizontal
      }
    }
  }

  /// Gets whether the direction points to the end of its axis (down or
  /// right), i.e. the window goes after the others.
  #[must_use]
  pub fn is_after(self) -> bool {
    matches!(self, GrabDirection::Down | GrabDirection::Right)
  }

  /// Gets the direction on the horizontal axis with the sign of `dx`.
  fn horizontal(dx: f32) -> Self {
    if dx < 0.0 {
      GrabDirection::Left
    } else {
      GrabDirection::Right
    }
  }

  /// Gets the direction on the vertical axis with the sign of `dy`.
  fn vertical(dy: f32) -> Self {
    if dy < 0.0 {
      GrabDirection::Up
    } else {
      GrabDirection::Down
    }
  }
}

/// The direction targets of a drag, frozen at drag start.
#[derive(Clone, Debug)]
pub struct GrabMoves {
  /// Cursor position when the drag started.
  pub grab_point: Point,

  /// Threshold per direction (indexed by `GrabDirection::index`), see
  /// `thresholds`.
  pub thresholds: [f32; 4],

  /// Target per direction (indexed by `GrabDirection::index`). `None`
  /// where moving that way gives the original layout.
  pub targets: [Option<DropTarget>; 4],
}

impl GrabMoves {
  /// Gets the target for a direction.
  #[must_use]
  pub fn target(&self, direction: GrabDirection) -> Option<&DropTarget> {
    self.targets[direction.index()].as_ref()
  }
}

/// Gets the threshold per direction (indexed by `GrabDirection::index`).
///
/// The base threshold is `MIN_THRESHOLD_PX` (DPI-scaled), or
/// `THRESHOLD_FRACTION` of the window's extent along the direction's
/// axis (its height for up and down, its width for left and right) if
/// that's larger. Towards a screen edge it's capped to
/// `EDGE_ROOM_FRACTION` of the room left (`room` per direction,
/// `f32::INFINITY` if another monitor lies beyond).
#[must_use]
pub fn thresholds(
  window_rect: &Rect,
  scale_factor: f32,
  room: [f32; 4],
) -> [f32; 4] {
  let scale_factor = scale_factor.max(0.0);

  GrabDirection::ALL.map(|direction| {
    let extent = match direction.axis() {
      TilingDirection::Horizontal => window_rect.width(),
      TilingDirection::Vertical => window_rect.height(),
    };

    #[allow(clippy::cast_precision_loss)]
    let extent = extent.max(0) as f32;

    let base =
      (MIN_THRESHOLD_PX * scale_factor).max(extent * THRESHOLD_FRACTION);
    let room = room[direction.index()];

    // The floor never exceeds the room itself, so the direction stays
    // reachable (by moving the cursor to the edge) whenever there's room.
    let floor = (EDGE_MIN_THRESHOLD_PX * scale_factor).min(room);

    base
      .min((room * EDGE_ROOM_FRACTION).max(floor))
      .max(MIN_EDGE_ROOM_PX)
  })
}

/// Gets the room in pixels between a point and each edge of its monitor
/// (indexed by `GrabDirection::index`), or `f32::INFINITY` where another
/// monitor lies beyond that edge.
#[must_use]
pub fn edge_room(
  point: &Point,
  monitor_rect: &Rect,
  monitor_rects: &[Rect],
) -> [f32; 4] {
  GrabDirection::ALL.map(|direction| {
    let (room, beyond) = match direction {
      GrabDirection::Up => (
        point.y - monitor_rect.top,
        Point {
          x: point.x,
          y: monitor_rect.top - 1,
        },
      ),
      GrabDirection::Down => (
        monitor_rect.bottom - point.y,
        Point {
          x: point.x,
          y: monitor_rect.bottom + 1,
        },
      ),
      GrabDirection::Left => (
        point.x - monitor_rect.left,
        Point {
          x: monitor_rect.left - 1,
          y: point.y,
        },
      ),
      GrabDirection::Right => (
        monitor_rect.right - point.x,
        Point {
          x: monitor_rect.right + 1,
          y: point.y,
        },
      ),
    };

    let has_monitor_beyond = monitor_rects
      .iter()
      .any(|rect| rect.contains_point(&beyond));

    if has_monitor_beyond {
      f32::INFINITY
    } else {
      #[allow(clippy::cast_precision_loss)]
      let room = room.max(0) as f32;
      room
    }
  })
}

/// Classifies a displacement from the grab point into a direction, with
/// hysteresis relative to the previous classification.
///
/// Returns `None` for the dead zone around the grab point (the origin).
#[must_use]
pub fn classify(
  displacement: (f32, f32),
  previous: Option<GrabDirection>,
  thresholds: &[f32; 4],
) -> Option<GrabDirection> {
  let (dx, dy) = displacement;
  let radius = dx.hypot(dy);

  let Some(previous) = previous else {
    let dominant = if dx.abs() > dy.abs() {
      GrabDirection::horizontal(dx)
    } else {
      GrabDirection::vertical(dy)
    };

    return (radius >= thresholds[dominant.index()]).then_some(dominant);
  };

  if radius <= RETURN_RATIO * thresholds[previous.index()] {
    return None;
  }

  let is_horizontal = previous.axis() == TilingDirection::Horizontal;
  let (along, across) = if is_horizontal { (dx, dy) } else { (dy, dx) };

  let direction = if across.abs() > AXIS_SWITCH_RATIO * along.abs() {
    if is_horizontal {
      GrabDirection::vertical(dy)
    } else {
      GrabDirection::horizontal(dx)
    }
  } else if is_horizontal {
    GrabDirection::horizontal(dx)
  } else {
    GrabDirection::vertical(dy)
  };

  // Staying in the previous direction only needs the return band, but a
  // new direction needs its full threshold, so that turning after a move
  // isn't an easier way to trigger a direction than moving straight.
  let threshold = if direction == previous {
    RETURN_RATIO * thresholds[direction.index()]
  } else {
    thresholds[direction.index()]
  };

  if radius >= threshold {
    Some(direction)
  } else if direction == previous {
    None
  } else {
    // Not far enough for the new direction yet: keep the previous one
    // while still outside its return band.
    Some(previous)
  }
}

/// Gets the displacement of a point from the grab point.
#[must_use]
pub fn displacement(grab_point: &Point, point: &Point) -> (f32, f32) {
  #[allow(clippy::cast_precision_loss)]
  let displacement = (
    (point.x - grab_point.x) as f32,
    (point.y - grab_point.y) as f32,
  );

  displacement
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Uniform thresholds.
  const T: [f32; 4] = [30.0; 4];

  /// Feeds displacements in order and collects the classifications.
  fn run(samples: &[(f32, f32)]) -> Vec<Option<GrabDirection>> {
    let mut previous = None;

    samples
      .iter()
      .map(|sample| {
        previous = classify(*sample, previous, &T);
        previous
      })
      .collect()
  }

  #[test]
  fn dead_zone_and_dominant_axis() {
    assert_eq!(classify((10.0, -20.0), None, &T), None);
    assert_eq!(classify((10.0, -40.0), None, &T), Some(GrabDirection::Up));
    assert_eq!(
      classify((-40.0, 10.0), None, &T),
      Some(GrabDirection::Left)
    );
    assert_eq!(classify((0.0, 31.0), None, &T), Some(GrabDirection::Down));
    assert_eq!(
      classify((31.0, 0.0), None, &T),
      Some(GrabDirection::Right)
    );
  }

  #[test]
  fn return_needs_smaller_radius() {
    let up = Some(GrabDirection::Up);

    // Between 0.6 and 1.0 of the threshold: keeps the direction.
    assert_eq!(classify((0.0, -20.0), up, &T), up);
    // Below 0.6 of the threshold: back to the origin.
    assert_eq!(classify((0.0, -17.0), up, &T), None);
  }

  #[test]
  fn turning_needs_the_full_threshold_of_the_new_direction() {
    let left = Some(GrabDirection::Left);

    // Past left's return band and the axis switch angle, but short of
    // up's own threshold (radius 29 < 30): stays left.
    assert_eq!(classify((-15.0, -25.0), left, &T), left);
    // Up past its own threshold: switches.
    assert_eq!(
      classify((-15.0, -31.0), left, &T),
      Some(GrabDirection::Up)
    );

    // With a larger up threshold, the same turn keeps left until up's
    // full threshold is reached.
    let thresholds = {
      let mut thresholds = T;
      thresholds[GrabDirection::Up.index()] = 60.0;
      thresholds
    };
    assert_eq!(classify((-25.0, -37.0), left, &thresholds), left);
    assert_eq!(
      classify((-25.0, -61.0), left, &thresholds),
      Some(GrabDirection::Up)
    );
  }

  #[test]
  fn axis_switch_needs_clear_angle() {
    let up = Some(GrabDirection::Up);

    // 45° and slightly past it: stays on the current axis.
    assert_eq!(classify((-40.0, -40.0), up, &T), up);
    assert_eq!(classify((-50.0, -40.0), up, &T), up);
    // Past 1.4x: switches.
    assert_eq!(
      classify((-57.0, -40.0), up, &T),
      Some(GrabDirection::Left)
    );
  }

  #[test]
  fn diagonal_jitter_never_flips() {
    // Around the up-left diagonal at 60 px, ±5 px (±7°) for 1000 steps.
    let samples = (0..1000)
      .map(|i| {
        let offset = if i % 2 == 0 { 5.0 } else { -5.0 };
        (-42.0 + offset, -42.0 - offset)
      })
      .collect::<Vec<_>>();

    let mut changes = run(&samples);
    changes.dedup();
    assert_eq!(changes.len(), 1, "{changes:?}");
  }

  #[test]
  fn threshold_radius_jitter_never_flips() {
    // Straight up, jittering ±5 px around the threshold radius.
    let samples = (0..1000)
      .map(|i| {
        let offset = if i % 2 == 0 { 5.0 } else { -5.0 };
        (0.0, -30.0 + offset)
      })
      .collect::<Vec<_>>();

    // Starts inside the radius, leaves it once and never returns.
    let mut changes = run(&samples);
    changes.dedup();
    assert_eq!(changes, vec![None, Some(GrabDirection::Up)]);
  }

  #[test]
  fn thresholds_scale_with_dpi_and_size() {
    let room = [f32::INFINITY; 4];
    let near = |value: f32, expected: f32| (value - expected).abs() < 0.1;

    // A small window: 32 px at 100%, 72 px at 225%, on both axes.
    let small = Rect::from_xy(0, 0, 400, 300);
    assert!(thresholds(&small, 1.0, room).iter().all(|t| near(*t, 32.0)));
    assert!(thresholds(&small, 2.25, room)
      .iter()
      .all(|t| near(*t, 72.0)));

    // The window from the 4K report (1853 x 2310 at 225%): 6% of its
    // height up and down, 6% of its width left and right.
    let large = Rect::from_xy(45, 45, 1853, 2310);
    let [up, down, left, right] = thresholds(&large, 2.25, room);
    assert!(near(up, 138.6) && near(down, 138.6), "{up} {down}");
    assert!(near(left, 111.2) && near(right, 111.2), "{left} {right}");
  }

  #[test]
  fn thresholds_shrink_towards_close_screen_edge() {
    let window = Rect::from_xy(0, 0, 1000, 800);
    let room = [40.0, f32::INFINITY, 20.0, 500.0];
    let thresholds = thresholds(&window, 2.25, room);

    // Up: three quarters of the 40 px left.
    assert!((thresholds[0] - 30.0).abs() < 0.01);
    assert!((thresholds[1] - 72.0).abs() < 0.01);
    // Left: floor of 8 px at 225%.
    assert!((thresholds[2] - 18.0).abs() < 0.01);
    assert!((thresholds[3] - 72.0).abs() < 0.01);
  }

  /// Review finding: under 8 px (DPI-scaled) from an edge, the floor
  /// exceeded the room, so that direction was unreachable.
  #[test]
  fn direction_towards_edge_is_reachable_with_any_room() {
    let window = Rect::from_xy(0, 0, 1000, 800);

    for room in [1.0, 2.0, 5.0, 12.0, 17.0] {
      let thresholds =
        thresholds(&window, 2.25, [room, f32::INFINITY, 0.0, 500.0]);

      // Moving the cursor all the way up to the edge.
      assert_eq!(
        classify((0.0, -room), None, &thresholds),
        Some(GrabDirection::Up),
        "room {room}"
      );
    }

    // With no room at all, nothing is picked without moving.
    let thresholds =
      thresholds(&window, 2.25, [0.0, f32::INFINITY, 0.0, 500.0]);
    assert_eq!(classify((0.0, 0.0), None, &thresholds), None);
  }

  #[test]
  fn edge_room_ignores_edges_with_a_monitor_beyond() {
    let left = Rect::from_xy(0, 0, 1000, 1000);
    let right = Rect::from_xy(1000, 0, 1000, 1000);
    let room =
      edge_room(&Point { x: 900, y: 30 }, &left, &[left.clone(), right]);

    assert_eq!(room, [30.0, 970.0, 900.0, f32::INFINITY]);
  }
}
