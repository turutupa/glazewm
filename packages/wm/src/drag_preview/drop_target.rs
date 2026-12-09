//! Pure drop target computation for a dragged tiling window.
//!
//! The geometry is a frozen `DropLayout` per displayed workspace, taken
//! without the dragged window (i.e. the layout of the *other* windows).
//! Computing targets against this snapshot instead of the live layout
//! means that reflowing the live layout for a preview can never change
//! which zone the cursor is in, which is the classic cause of drag
//! flicker (see dnd-kit issue #1128: collision checks against the
//! reflowed layout make the target oscillate).
//!
//! Both the live preview and the final drop use `drop_target_at`, so they
//! always agree.

use uuid::Uuid;
use wm_common::TilingDirection;
use wm_platform::{Point, Rect};

/// Kind of a node in a `DropLayout`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropNodeKind {
  /// The workspace (root of the layout).
  Workspace,

  /// A split container.
  Split,

  /// A tiling window.
  Window,
}

/// A tiling container in a frozen `DropLayout`.
#[derive(Clone, Debug, PartialEq)]
pub struct DropNode {
  /// ID of the container in the WM tree.
  pub id: Uuid,

  /// Kind of the container.
  pub kind: DropNodeKind,

  /// Rect of the container in the frozen layout.
  pub rect: Rect,

  /// Tiling direction of a workspace or split container. Unused for
  /// windows.
  pub tiling_direction: TilingDirection,

  /// Tiling size of the container (`1.0` for the workspace).
  pub tiling_size: f32,

  /// Whether the node is a workspace or split container with the
  /// accordion layout. An accordion's windows overlap, so it's treated as
  /// one block: windows are dropped beside it or into it, never split.
  pub is_accordion: bool,

  /// Tiling children, in tree order.
  pub children: Vec<DropNode>,
}

impl DropNode {
  /// Gets whether the node is a workspace or split container.
  fn is_direction_container(&self) -> bool {
    matches!(self.kind, DropNodeKind::Workspace | DropNodeKind::Split)
  }

  /// Visits this node and all of its descendants, depth-first.
  pub fn visit(&self, visitor: &mut impl FnMut(&DropNode)) {
    visitor(self);

    for child in &self.children {
      child.visit(visitor);
    }
  }
}

/// Frozen layout of one displayed workspace, without the dragged window.
#[derive(Clone, Debug, PartialEq)]
pub struct DropLayout {
  /// Bounds of the workspace's monitor. Used to pick the layout under
  /// the cursor, the same way `WmState::monitor_at_point` does.
  pub monitor_rect: Rect,

  /// Scale factor of the monitor (`1.0` at 96 DPI).
  pub scale_factor: f32,

  /// The workspace node.
  pub workspace: DropNode,
}

/// Where the dragged window is inserted, relative to a `DropLayout`.
#[derive(Clone, Debug, PartialEq)]
pub enum DropPlacement {
  /// Insert into the given workspace or split container before its
  /// tiling child at `index` (or after the last one if `index` equals
  /// the number of tiling children).
  ///
  /// Inserting "after child N" and "before child N + 1" is the same
  /// placement, so neighbouring halves of two windows map to one target
  /// and can't flicker between each other.
  Insert {
    /// ID of the workspace or split container.
    parent_id: Uuid,

    /// Index amongst the parent's tiling children in the layout.
    index: usize,
  },

  /// Wrap the given window in a new split container with the given
  /// direction, and insert the dragged window before or after it.
  ///
  /// If the window is the only tiling child of its workspace, the
  /// workspace takes the given direction instead of holding a single
  /// split container (e.g. `H[b]` gives `V[x b]`, not `H[V[x b]]`).
  Split {
    /// ID of the window to wrap.
    anchor_id: Uuid,

    /// Tiling direction of the new split container.
    tiling_direction: TilingDirection,

    /// Whether the dragged window goes after the anchor window.
    after: bool,
  },

  /// Put the dragged window beside a run of a container's tiling
  /// children (`start..end`), along the given direction: the run is
  /// wrapped in a new split container with the container's direction
  /// (unless it's a single child), and that is wrapped with the dragged
  /// window in a new split with the given direction.
  ///
  /// If the run is all of a workspace's tiling children, the workspace
  /// takes the given direction instead of holding a single split
  /// container (e.g. `H[a b]` up gives `V[x H[a b]]`). Produced by
  /// direction targets (see `grab_move`) and drops beside an accordion.
  Wrap {
    /// ID of the workspace or split container.
    parent_id: Uuid,

    /// Index of the run's first tiling child.
    start: usize,

    /// Index after the run's last tiling child.
    end: usize,

    /// Direction the dragged window is placed along.
    tiling_direction: TilingDirection,

    /// Whether the dragged window goes after the run.
    after: bool,
  },
}

/// A drop target: a placement within a workspace.
#[derive(Clone, Debug, PartialEq)]
pub struct DropTarget {
  /// ID of the workspace the placement is in.
  pub workspace_id: Uuid,

  /// Placement within the workspace.
  pub placement: DropPlacement,
}

/// Result of a drop target hit test.
#[derive(Clone, Debug, PartialEq)]
pub struct DropHit {
  /// The drop target under the point.
  pub target: DropTarget,

  /// Rect of the container the placement is relative to (`None` for an
  /// empty workspace). Its size sets the hysteresis margin.
  pub anchor_rect: Option<Rect>,

  /// Scale factor of the monitor that was hit.
  pub scale_factor: f32,
}

/// Side of a container that a point is closest to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DropPosition {
  Top,
  Bottom,
  Left,
  Right,
}

/// Gets the drop position for a point relative to a rect.
///
/// This divides the rect into an "X", creating four triangular
/// quadrants, to determine which side the point is closest to.
fn drop_position(point: &Point, rect: &Rect) -> DropPosition {
  let center = rect.center_point();
  let delta_x = point.x - center.x;
  let delta_y = point.y - center.y;

  if delta_x.abs() > delta_y.abs() {
    if delta_x > 0 {
      DropPosition::Right
    } else {
      DropPosition::Left
    }
  } else if delta_y > 0 {
    DropPosition::Bottom
  } else {
    DropPosition::Top
  }
}

/// Fraction of an accordion's width and height, around its center, where
/// a drop adds the window to the accordion instead of placing it beside.
/// Kept small: the rest of the accordion is for placing beside it.
const ACCORDION_JOIN_FRACTION: f32 = 0.1;

/// Fraction of an accordion's extent along its parent's direction, at
/// each end, where a drop goes beside it in the parent (e.g. the left
/// and right fifths of an accordion in a horizontal workspace).
const ACCORDION_SIDE_FRACTION: f32 = 0.2;

/// Gets the drop position for a point relative to an accordion in a
/// parent with the given direction.
///
/// Unlike the quadrants of `drop_position`, the accordion is split into
/// halves across the parent's direction (e.g. top and bottom halves in a
/// horizontal workspace), with a band at each end along it (see
/// `ACCORDION_SIDE_FRACTION`): an accordion is usually a tall column or a
/// wide row, where the quadrants would leave little room above or below.
fn accordion_drop_position(
  point: &Point,
  rect: &Rect,
  parent_direction: &TilingDirection,
) -> DropPosition {
  let center = rect.center_point();

  #[allow(clippy::cast_precision_loss)]
  let is_in_band = |offset: i32, extent: i32| {
    (offset.abs() as f32) * 2.0
      >= extent as f32 * (1.0 - 2.0 * ACCORDION_SIDE_FRACTION)
  };

  match parent_direction {
    TilingDirection::Horizontal => {
      let delta_x = point.x - center.x;

      if is_in_band(delta_x, rect.width()) {
        if delta_x > 0 {
          DropPosition::Right
        } else {
          DropPosition::Left
        }
      } else if point.y > center.y {
        DropPosition::Bottom
      } else {
        DropPosition::Top
      }
    }
    TilingDirection::Vertical => {
      let delta_y = point.y - center.y;

      if is_in_band(delta_y, rect.height()) {
        if delta_y > 0 {
          DropPosition::Bottom
        } else {
          DropPosition::Top
        }
      } else if point.x > center.x {
        DropPosition::Right
      } else {
        DropPosition::Left
      }
    }
  }
}

/// Gets whether a point is in the middle of a rect (see
/// `ACCORDION_JOIN_FRACTION`).
fn is_in_middle(point: &Point, rect: &Rect) -> bool {
  let center = rect.center_point();

  #[allow(clippy::cast_precision_loss)]
  let is_within = |offset: i32, extent: i32| {
    (offset.abs() as f32) * 2.0 <= extent as f32 * ACCORDION_JOIN_FRACTION
  };

  is_within(point.x - center.x, rect.width())
    && is_within(point.y - center.y, rect.height())
}

/// Gets the deepest workspace or split container whose rect contains the
/// point, defaulting to the workspace.
fn deepest_parent_at<'a>(
  workspace: &'a DropNode,
  point: &Point,
) -> &'a DropNode {
  let mut current = workspace;

  // An accordion is one block: its windows are never the nearest child.
  while let Some(child) = current.children.iter().find(|child| {
    child.is_direction_container()
      && !child.is_accordion
      && child.rect.contains_point(point)
  }) {
    current = child;
  }

  current
}

/// Computes the drop target within a single layout.
///
/// Same rules as the original drop logic:
///  1. The parent is the deepest container under the point.
///  2. An empty parent gets the window as its only child.
///  3. Otherwise, the nearest child is found (ties go to the later child),
///     and the point's quadrant on it decides the side.
///  4. A quadrant perpendicular to the parent's direction on a window
///     splits that window; any other quadrant inserts beside the child.
///
/// An accordion is one block (see `DropNode::is_accordion`): its center
/// adds the window to it, a half across the parent's direction puts the
/// window beside the whole accordion (see `accordion_drop_position`), and
/// in an accordion workspace every drop inserts.
#[must_use]
pub fn drop_hit_in_layout(layout: &DropLayout, point: &Point) -> DropHit {
  let workspace_id = layout.workspace.id;
  let parent = deepest_parent_at(&layout.workspace, point);

  let nearest = parent.children.iter().enumerate().reduce(
    |(acc_index, acc), (index, child)| {
      let is_acc_nearer = acc.rect.distance_to_point(point)
        < child.rect.distance_to_point(point);

      if is_acc_nearer {
        (acc_index, acc)
      } else {
        (index, child)
      }
    },
  );

  let Some((nearest_index, nearest)) = nearest else {
    return DropHit {
      target: DropTarget {
        workspace_id,
        placement: DropPlacement::Insert {
          parent_id: parent.id,
          index: 0,
        },
      },
      anchor_rect: None,
      scale_factor: layout.scale_factor,
    };
  };

  let position = if nearest.is_accordion {
    accordion_drop_position(point, &nearest.rect, &parent.tiling_direction)
  } else {
    drop_position(point, &nearest.rect)
  };
  let is_after =
    matches!(position, DropPosition::Bottom | DropPosition::Right);

  let is_perpendicular = match parent.tiling_direction {
    TilingDirection::Horizontal => {
      matches!(position, DropPosition::Top | DropPosition::Bottom)
    }
    TilingDirection::Vertical => {
      matches!(position, DropPosition::Left | DropPosition::Right)
    }
  };

  let placement =
    if nearest.is_accordion && is_in_middle(point, &nearest.rect) {
      // The middle of an accordion adds the window to it.
      DropPlacement::Insert {
        parent_id: nearest.id,
        index: nearest.children.len(),
      }
    } else if is_perpendicular && !parent.is_accordion {
      if nearest.kind == DropNodeKind::Window {
        DropPlacement::Split {
          anchor_id: nearest.id,
          tiling_direction: parent.tiling_direction.inverse(),
          after: is_after,
        }
      } else if nearest.is_accordion {
        // Beside the whole accordion, never between its windows.
        DropPlacement::Wrap {
          parent_id: parent.id,
          start: nearest_index,
          end: nearest_index + 1,
          tiling_direction: parent.tiling_direction.inverse(),
          after: is_after,
        }
      } else {
        DropPlacement::Insert {
          parent_id: parent.id,
          index: nearest_index + usize::from(is_after),
        }
      }
    } else {
      // In a workspace with the accordion layout, every drop adds the
      // window to it, beside the nearest window.
      DropPlacement::Insert {
        parent_id: parent.id,
        index: nearest_index + usize::from(is_after),
      }
    };

  DropHit {
    target: DropTarget {
      workspace_id,
      placement,
    },
    anchor_rect: Some(nearest.rect.clone()),
    scale_factor: layout.scale_factor,
  }
}

/// Computes the drop target under a point across all layouts.
///
/// Returns `None` if the point isn't on any layout's monitor (e.g. off
/// screen), in which case there's no valid drop target. Monitors are
/// tested in order and the first match wins, like
/// `WmState::monitor_at_point`.
#[must_use]
pub fn drop_hit_at(
  layouts: &[DropLayout],
  point: &Point,
) -> Option<DropHit> {
  layouts
    .iter()
    .find(|layout| layout.monitor_rect.contains_point(point))
    .map(|layout| drop_hit_in_layout(layout, point))
}

/// Computes the drop target under a point across all layouts.
///
/// See `drop_hit_at`.
#[must_use]
pub fn drop_target_at(
  layouts: &[DropLayout],
  point: &Point,
) -> Option<DropTarget> {
  drop_hit_at(layouts, point).map(|hit| hit.target)
}

/// Hysteresis margin settings for stable target checks (see
/// `is_stable_at`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hysteresis {
  /// Margin as a fraction of the anchor container's smaller side.
  pub margin_fraction: f32,

  /// Minimum margin in pixels at 96 DPI (scaled by the monitor's scale
  /// factor).
  pub min_margin_px: f32,

  /// Upper bound of the margin as a fraction of the anchor container's
  /// smaller side. Keeps every zone reachable: the smallest zone is a
  /// quadrant triangle of a square container, whose inscribed circle has
  /// a radius of `(sqrt(2) - 1) / 2 ≈ 0.207` of its side.
  pub max_margin_fraction: f32,

  /// Absolute floor of the margin in pixels at 96 DPI, applied after the
  /// `max_margin_fraction` cap, so jitter can't flip the zones of small
  /// containers.
  pub floor_margin_px: f32,

  /// Upper bound of `floor_margin_px` as a fraction of the anchor
  /// container's smaller side. Below `0.207`, so the zones of very small
  /// containers keep a reachable core.
  pub floor_max_fraction: f32,
}

impl Hysteresis {
  /// Default hysteresis: 10% of the anchor's smaller side (i.e. 20% of
  /// the depth of a quadrant zone), at least 24 px at 96 DPI, at most
  /// 15% of the smaller side, but never below 12 px (or 18% of the
  /// smaller side for containers under ~67 px).
  ///
  /// The fraction mirrors the `swapThreshold`-style dead zones of
  /// `SortableJS`, and the 24 px floor is larger than hand jitter and
  /// Chromium's tab drag thresholds (15 px vertical detach magnetism), so
  /// a resting hand can't cross a boundary by accident. Flipping between
  /// two zones takes a movement of twice the margin, so the 12 px floor
  /// still needs a 24 px swing.
  pub const DEFAULT: Hysteresis = Hysteresis {
    margin_fraction: 0.1,
    min_margin_px: 24.0,
    max_margin_fraction: 0.15,
    floor_margin_px: 12.0,
    floor_max_fraction: 0.18,
  };

  /// Gets the margin in pixels for a hit.
  #[must_use]
  pub fn margin_for(&self, hit: &DropHit) -> f32 {
    self.margin_for_rect(hit.anchor_rect.as_ref(), hit.scale_factor)
  }

  /// Gets the margin in pixels for a zone relative to the given rect
  /// (`None` for a zone without one, e.g. an empty workspace).
  #[must_use]
  pub fn margin_for_rect(
    &self,
    rect: Option<&Rect>,
    scale_factor: f32,
  ) -> f32 {
    let scale_factor = scale_factor.max(0.0);
    let min_margin = self.min_margin_px * scale_factor;

    match rect {
      Some(rect) => {
        #[allow(clippy::cast_precision_loss)]
        let side = rect.width().min(rect.height()).max(0) as f32;

        let floor = (self.floor_margin_px * scale_factor)
          .min(side * self.floor_max_fraction);

        (side * self.margin_fraction)
          .max(min_margin)
          .min(side * self.max_margin_fraction)
          .max(floor)
      }
      None => min_margin,
    }
  }
}

/// Unit offsets of the probe points around the cursor (8 directions).
const PROBE_DIRECTIONS: [(f32, f32); 8] = [
  (1.0, 0.0),
  (-1.0, 0.0),
  (0.0, 1.0),
  (0.0, -1.0),
  (
    std::f32::consts::FRAC_1_SQRT_2,
    std::f32::consts::FRAC_1_SQRT_2,
  ),
  (
    std::f32::consts::FRAC_1_SQRT_2,
    -std::f32::consts::FRAC_1_SQRT_2,
  ),
  (
    -std::f32::consts::FRAC_1_SQRT_2,
    std::f32::consts::FRAC_1_SQRT_2,
  ),
  (
    -std::f32::consts::FRAC_1_SQRT_2,
    -std::f32::consts::FRAC_1_SQRT_2,
  ),
];

/// Gets whether a point is clearly inside the zone of `target`: every
/// probe point at `margin` around it must hit the same target according
/// to `target_at` (including the same monitor).
///
/// Probes for which `target_at` returns `None` (off every monitor) are
/// ignored: there is no competing zone there, so zones along the outer
/// screen edges stay reachable right up to the edge. Probes that land on
/// another monitor do count, so crossing between monitors has hysteresis
/// too.
pub fn is_stable_at<T: PartialEq>(
  point: &Point,
  margin: f32,
  target: &T,
  target_at: impl Fn(&Point) -> Option<T>,
) -> bool {
  PROBE_DIRECTIONS.iter().all(|(unit_x, unit_y)| {
    #[allow(clippy::cast_possible_truncation)]
    let probe = Point {
      x: point.x + (unit_x * margin).round() as i32,
      y: point.y + (unit_y * margin).round() as i32,
    };

    target_at(&probe).is_none_or(|probe_target| probe_target == *target)
  })
}

#[cfg(test)]
pub(crate) mod tests {
  use super::*;

  /// Computes the drop target under a point, but only if the point is
  /// clearly inside the target's zone (see `is_stable_at`).
  pub fn stable_drop_target_at(
    layouts: &[DropLayout],
    point: &Point,
    hysteresis: &Hysteresis,
  ) -> Option<DropTarget> {
    let hit = drop_hit_at(layouts, point)?;
    let margin = hysteresis.margin_for(&hit);

    is_stable_at(point, margin, &hit.target, |probe| {
      drop_target_at(layouts, probe)
    })
    .then_some(hit.target)
  }

  /// Builds a window node.
  pub fn window(id: u128, rect: Rect) -> DropNode {
    DropNode {
      id: Uuid::from_u128(id),
      kind: DropNodeKind::Window,
      rect,
      tiling_direction: TilingDirection::Horizontal,
      tiling_size: 0.0,
      is_accordion: false,
      children: vec![],
    }
  }

  /// Builds a split or workspace node.
  pub fn container(
    id: u128,
    kind: DropNodeKind,
    direction: TilingDirection,
    rect: Rect,
    children: Vec<DropNode>,
  ) -> DropNode {
    DropNode {
      id: Uuid::from_u128(id),
      kind,
      rect,
      tiling_direction: direction,
      tiling_size: 1.0,
      is_accordion: false,
      children,
    }
  }

  /// Builds a layout on a 1000x1000 monitor at the origin.
  pub fn layout(workspace: DropNode) -> DropLayout {
    DropLayout {
      monitor_rect: Rect::from_xy(0, 0, 1000, 1000),
      scale_factor: 1.0,
      workspace,
    }
  }

  /// Horizontal workspace (ID 100) with two windows (IDs 1, 2), each
  /// 500x1000.
  pub fn two_windows() -> DropLayout {
    layout(container(
      100,
      DropNodeKind::Workspace,
      TilingDirection::Horizontal,
      Rect::from_xy(0, 0, 1000, 1000),
      vec![
        window(1, Rect::from_xy(0, 0, 500, 1000)),
        window(2, Rect::from_xy(500, 0, 500, 1000)),
      ],
    ))
  }

  /// Horizontal workspace (ID 100) with three windows (IDs 1-3).
  fn three_windows() -> DropLayout {
    layout(container(
      100,
      DropNodeKind::Workspace,
      TilingDirection::Horizontal,
      Rect::from_xy(0, 0, 900, 1000),
      vec![
        window(1, Rect::from_xy(0, 0, 300, 1000)),
        window(2, Rect::from_xy(300, 0, 300, 1000)),
        window(3, Rect::from_xy(600, 0, 300, 1000)),
      ],
    ))
  }

  /// Horizontal workspace (ID 100): window 1 on the left, and a vertical
  /// split (ID 200) with windows 2 (top) and 3 (bottom) on the right.
  pub fn nested() -> DropLayout {
    layout(container(
      100,
      DropNodeKind::Workspace,
      TilingDirection::Horizontal,
      Rect::from_xy(0, 0, 1000, 1000),
      vec![
        window(1, Rect::from_xy(0, 0, 500, 1000)),
        container(
          200,
          DropNodeKind::Split,
          TilingDirection::Vertical,
          Rect::from_xy(500, 0, 500, 1000),
          vec![
            window(2, Rect::from_xy(500, 0, 500, 500)),
            window(3, Rect::from_xy(500, 500, 500, 500)),
          ],
        ),
      ],
    ))
  }

  /// Shorthand for an `Insert` target in workspace 100.
  pub fn insert(parent: u128, index: usize) -> DropTarget {
    DropTarget {
      workspace_id: Uuid::from_u128(100),
      placement: DropPlacement::Insert {
        parent_id: Uuid::from_u128(parent),
        index,
      },
    }
  }

  /// Shorthand for a `Split` target in workspace 100.
  pub fn split(
    anchor: u128,
    tiling_direction: TilingDirection,
    after: bool,
  ) -> DropTarget {
    DropTarget {
      workspace_id: Uuid::from_u128(100),
      placement: DropPlacement::Split {
        anchor_id: Uuid::from_u128(anchor),
        tiling_direction,
        after,
      },
    }
  }

  /// Hit-tests a point in a single layout.
  fn target(layout: &DropLayout, x: i32, y: i32) -> Option<DropTarget> {
    drop_target_at(std::slice::from_ref(layout), &Point { x, y })
  }

  /// Like `nested`, with the right split (ID 200) an accordion.
  fn nested_accordion() -> DropLayout {
    let mut layout = nested();
    layout.workspace.children[1].is_accordion = true;
    layout
  }

  /// Live feedback: dropping a window under a vertical accordion split
  /// the accordion's bottom window, nesting a split in the accordion.
  #[test]
  fn accordion_is_one_block() {
    let layout = nested_accordion();
    let wrap = |after| DropTarget {
      workspace_id: Uuid::from_u128(100),
      placement: DropPlacement::Wrap {
        parent_id: Uuid::from_u128(100),
        start: 1,
        end: 2,
        tiling_direction: TilingDirection::Vertical,
        after,
      },
    };

    // Bottom and top halves: beside the whole accordion.
    assert_eq!(target(&layout, 750, 980), Some(wrap(true)));
    assert_eq!(target(&layout, 750, 20), Some(wrap(false)));
    // Live feedback: just below the middle was taken as joining it.
    assert_eq!(target(&layout, 760, 650), Some(wrap(true)));
    assert_eq!(target(&layout, 700, 520), Some(wrap(true)));
    assert_eq!(target(&layout, 650, 300), Some(wrap(false)));
    // Lower half, off to the side but outside the side bands.
    assert_eq!(target(&layout, 880, 800), Some(wrap(true)));
    // Center: added to the accordion.
    assert_eq!(target(&layout, 750, 500), Some(insert(200, 2)));
    assert_eq!(target(&layout, 770, 530), Some(insert(200, 2)));
    // Left and right fifths: beside it in the workspace.
    assert_eq!(target(&layout, 510, 500), Some(insert(100, 1)));
    assert_eq!(target(&layout, 590, 900), Some(insert(100, 1)));
    assert_eq!(target(&layout, 990, 500), Some(insert(100, 2)));
    // Window 1 is unaffected.
    assert_eq!(
      target(&layout, 250, 980),
      Some(split(1, TilingDirection::Vertical, true))
    );
  }

  #[test]
  fn accordion_workspace_only_inserts() {
    let mut layout = two_windows();
    layout.workspace.is_accordion = true;

    assert_eq!(target(&layout, 250, 50), Some(insert(100, 0)));
    assert_eq!(target(&layout, 750, 950), Some(insert(100, 2)));
    assert_eq!(target(&layout, 950, 500), Some(insert(100, 2)));
  }

  #[test]
  fn two_windows_targets() {
    let layout = two_windows();

    // Left quadrant of window 1: before it.
    assert_eq!(target(&layout, 50, 500), Some(insert(100, 0)));
    // Right quadrant of 1 and left quadrant of 2 are the same slot.
    assert_eq!(target(&layout, 450, 500), Some(insert(100, 1)));
    assert_eq!(target(&layout, 550, 500), Some(insert(100, 1)));
    // Right quadrant of window 2: after it.
    assert_eq!(target(&layout, 950, 500), Some(insert(100, 2)));
    // Top/bottom quadrants split the window vertically.
    assert_eq!(
      target(&layout, 250, 50),
      Some(split(1, TilingDirection::Vertical, false))
    );
    assert_eq!(
      target(&layout, 750, 950),
      Some(split(2, TilingDirection::Vertical, true))
    );
  }

  #[test]
  fn three_windows_targets() {
    let layout = three_windows();

    assert_eq!(target(&layout, 20, 500), Some(insert(100, 0)));
    assert_eq!(target(&layout, 280, 500), Some(insert(100, 1)));
    assert_eq!(target(&layout, 320, 500), Some(insert(100, 1)));
    assert_eq!(target(&layout, 580, 500), Some(insert(100, 2)));
    assert_eq!(target(&layout, 620, 500), Some(insert(100, 2)));
    assert_eq!(target(&layout, 880, 500), Some(insert(100, 3)));
    assert_eq!(
      target(&layout, 450, 100),
      Some(split(2, TilingDirection::Vertical, false))
    );
  }

  #[test]
  fn nested_split_targets() {
    let layout = nested();

    // Inside the vertical split: top/bottom insert, left/right split.
    assert_eq!(target(&layout, 750, 20), Some(insert(200, 0)));
    assert_eq!(target(&layout, 750, 480), Some(insert(200, 1)));
    assert_eq!(target(&layout, 750, 520), Some(insert(200, 1)));
    assert_eq!(target(&layout, 750, 980), Some(insert(200, 2)));
    assert_eq!(
      target(&layout, 980, 250),
      Some(split(2, TilingDirection::Horizontal, true))
    );
    assert_eq!(
      target(&layout, 520, 750),
      Some(split(3, TilingDirection::Horizontal, false))
    );
    // Left window, right quadrant: between window 1 and the split.
    assert_eq!(target(&layout, 480, 500), Some(insert(100, 1)));
  }

  #[test]
  fn empty_workspace_inserts_at_start() {
    let layout = layout(container(
      100,
      DropNodeKind::Workspace,
      TilingDirection::Horizontal,
      Rect::from_xy(0, 0, 1000, 1000),
      vec![],
    ));

    assert_eq!(target(&layout, 500, 500), Some(insert(100, 0)));
    assert_eq!(
      stable_drop_target_at(
        &[layout],
        &Point { x: 500, y: 500 },
        &Hysteresis::DEFAULT
      ),
      Some(insert(100, 0))
    );
  }

  #[test]
  fn off_screen_has_no_target() {
    assert_eq!(target(&two_windows(), 1500, 500), None);
  }

  #[test]
  fn picks_layout_by_monitor() {
    let mut right = two_windows();
    right.monitor_rect = Rect::from_xy(1000, 0, 1000, 1000);
    right.workspace.id = Uuid::from_u128(101);

    let layouts = [two_windows(), right];
    let hit = drop_target_at(&layouts, &Point { x: 1500, y: 500 });

    assert_eq!(
      hit.map(|target| target.workspace_id),
      Some(Uuid::from_u128(101))
    );
  }

  #[test]
  fn stable_target_requires_margin() {
    let layouts = [two_windows()];
    let hysteresis = Hysteresis::DEFAULT;

    // Margin for a 500x1000 window: max(50, 24) capped at 75 → 50 px.
    // On the diagonal between window 1's left and top quadrants: not
    // stable.
    assert_eq!(
      stable_drop_target_at(
        &layouts,
        &Point { x: 50, y: 300 },
        &hysteresis
      ),
      None
    );
    // Well inside the left quadrant: stable.
    assert_eq!(
      stable_drop_target_at(
        &layouts,
        &Point { x: 60, y: 500 },
        &hysteresis
      ),
      Some(insert(100, 0))
    );
    // Across the window boundary, both sides are the same slot: stable.
    assert_eq!(
      stable_drop_target_at(
        &layouts,
        &Point { x: 500, y: 500 },
        &hysteresis
      ),
      Some(insert(100, 1))
    );
  }

  #[test]
  fn margin_is_dpi_scaled_and_capped() {
    let hysteresis = Hysteresis::DEFAULT;
    let hit = |side: i32, scale_factor: f32| DropHit {
      target: insert(100, 0),
      anchor_rect: Some(Rect::from_xy(0, 0, side, side)),
      scale_factor,
    };

    // Floor of 24 px at 96 DPI, 48 px at 200%.
    assert!((hysteresis.margin_for(&hit(300, 1.0)) - 30.0).abs() < 0.01);
    assert!((hysteresis.margin_for(&hit(200, 1.0)) - 24.0).abs() < 0.01);
    assert!((hysteresis.margin_for(&hit(400, 2.0)) - 48.0).abs() < 0.01);
    // Capped at 15% of a small container, so its zones stay reachable.
    assert!((hysteresis.margin_for(&hit(100, 1.0)) - 15.0).abs() < 0.01);
    // Never below 12 px (scaled), unless that would make the zones of a
    // tiny container unreachable (then 18% of its side).
    assert!((hysteresis.margin_for(&hit(70, 1.0)) - 12.0).abs() < 0.01);
    assert!((hysteresis.margin_for(&hit(60, 1.0)) - 10.8).abs() < 0.01);
    assert!((hysteresis.margin_for(&hit(100, 2.0)) - 18.0).abs() < 0.01);
  }

  /// Gets the distinct stable targets over every point of a square
  /// window of the given side.
  fn stable_targets_of_square(side: i32) -> Vec<DropTarget> {
    let layout = layout(container(
      100,
      DropNodeKind::Workspace,
      TilingDirection::Horizontal,
      Rect::from_xy(0, 0, side, side),
      vec![window(1, Rect::from_xy(0, 0, side, side))],
    ));
    let layouts = [layout];
    let hysteresis = Hysteresis::DEFAULT;

    let mut found = vec![];
    for x in 0..=side {
      for y in 0..=side {
        if let Some(target) =
          stable_drop_target_at(&layouts, &Point { x, y }, &hysteresis)
        {
          if !found.contains(&target) {
            found.push(target);
          }
        }
      }
    }

    found
  }

  #[test]
  fn every_zone_of_a_small_window_is_reachable() {
    // The caps keep the margin below the radius of the quadrant
    // triangles' inscribed circle.
    assert_eq!(stable_targets_of_square(100).len(), 4);
    assert_eq!(stable_targets_of_square(60).len(), 4);
  }

  #[test]
  fn small_window_zones_resist_jitter() {
    // Two 70 px windows: jitter of ±8 px around the diagonal between
    // window 1's left and top zones never reaches a stable point on both
    // sides (a 12 px margin needs a swing of over 24 px).
    let layouts = [layout(container(
      100,
      DropNodeKind::Workspace,
      TilingDirection::Horizontal,
      Rect::from_xy(0, 0, 140, 70),
      vec![
        window(1, Rect::from_xy(0, 0, 70, 70)),
        window(2, Rect::from_xy(70, 0, 70, 70)),
      ],
    ))];
    let hysteresis = Hysteresis::DEFAULT;

    let stable = [-8, 8]
      .into_iter()
      .filter_map(|offset| {
        stable_drop_target_at(
          &layouts,
          &Point {
            x: 20 + offset,
            y: 20 - offset,
          },
          &hysteresis,
        )
      })
      .collect::<Vec<_>>();

    assert!(stable.len() <= 1, "both sides stable: {stable:?}");
  }
}
