use std::collections::HashMap;

use uuid::Uuid;
use wm_common::CursorJumpKind;
use wm_platform::{Point, Rect};

use crate::{pending_sync::CursorJumpReason, user_config::UserConfig};

/// Most windows to remember a cursor position for. Positions of the
/// windows used least recently are forgotten first.
const MAX_REMEMBERED_POSITIONS: usize = 64;

/// Cursor behavior that can be changed while the WM runs, and where the
/// cursor last was within each window.
#[derive(Debug, Default)]
pub struct CursorState {
  /// Overrides `general.focus_follows_cursor` until the config is
  /// reloaded (see `wm-set-focus-follows-cursor`).
  focus_follows_cursor: Option<bool>,

  /// Overrides `general.cursor_jump.enabled` until the config is reloaded
  /// (see `wm-set-cursor-jump`).
  cursor_jump: Option<bool>,

  /// Where the cursor last was within each window, as a fraction of the
  /// window's size, with the order in which they were remembered.
  positions: HashMap<Uuid, (RelativePosition, u64)>,

  /// Counter for the order in which positions were remembered.
  position_count: u64,

  /// The window that had focus when the WM last synced focus.
  last_focused_window: Option<Uuid>,
}

/// A position within a rectangle, as a fraction of its width and height
/// from its top-left corner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RelativePosition {
  pub x: f32,
  pub y: f32,
}

impl CursorState {
  /// Whether focus follows the cursor, as set by the config or overridden
  /// at runtime.
  #[must_use]
  pub fn focus_follows_cursor(&self, config: &UserConfig) -> bool {
    self
      .focus_follows_cursor
      .unwrap_or(config.value.general.focus_follows_cursor)
  }

  /// Whether the cursor jumps on focus changes, as set by the config or
  /// overridden at runtime.
  #[must_use]
  pub fn cursor_jump_enabled(&self, config: &UserConfig) -> bool {
    self
      .cursor_jump
      .unwrap_or(config.value.general.cursor_jump.enabled)
  }

  /// Overrides whether focus follows the cursor, until the config is
  /// reloaded.
  pub fn set_focus_follows_cursor(&mut self, enabled: bool) {
    self.focus_follows_cursor = Some(enabled);
  }

  /// Overrides whether the cursor jumps on focus changes, until the config
  /// is reloaded.
  pub fn set_cursor_jump(&mut self, enabled: bool) {
    self.cursor_jump = Some(enabled);
  }

  /// Goes back to the config's settings, e.g. when it's reloaded.
  pub fn clear_overrides(&mut self) {
    self.focus_follows_cursor = None;
    self.cursor_jump = None;
  }

  /// Gets the window that had focus when the WM last synced focus.
  #[must_use]
  pub fn last_focused_window(&self) -> Option<Uuid> {
    self.last_focused_window
  }

  /// Sets the window that has focus once the WM has synced focus.
  pub fn set_last_focused_window(&mut self, window_id: Option<Uuid>) {
    self.last_focused_window = window_id;
  }

  /// Remembers where the cursor is within a window, if it's within it.
  pub fn remember_position(
    &mut self,
    window_id: Uuid,
    window_rect: &Rect,
    cursor: &Point,
  ) {
    let Some(position) = relative_position(window_rect, cursor) else {
      return;
    };

    self.position_count += 1;
    self
      .positions
      .insert(window_id, (position, self.position_count));

    if self.positions.len() > MAX_REMEMBERED_POSITIONS {
      let oldest = self
        .positions
        .iter()
        .min_by_key(|(_, (_, order))| *order)
        .map(|(id, _)| *id);

      if let Some(oldest) = oldest {
        self.positions.remove(&oldest);
      }
    }
  }

  /// Gets where the cursor last was within a window, placed within its
  /// current rectangle, or `None` if no position is remembered for it.
  #[must_use]
  pub fn remembered_position(
    &self,
    window_id: Uuid,
    window_rect: &Rect,
  ) -> Option<Point> {
    self
      .positions
      .get(&window_id)
      .map(|(position, _)| absolute_position(window_rect, *position))
  }

  /// Forgets the cursor position remembered for a window, e.g. when it's
  /// unmanaged.
  pub fn forget_position(&mut self, window_id: Uuid) {
    self.positions.remove(&window_id);

    if self.last_focused_window == Some(window_id) {
      self.last_focused_window = None;
    }
  }
}

/// Gets the kind of focus change the cursor jumps for.
///
/// `cursor_on_target_monitor` is whether the cursor is on the monitor of
/// the newly focused container, or `None` if that's unknown, in which case
/// it's treated as being on it.
#[must_use]
pub fn jump_kind(
  reason: CursorJumpReason,
  cursor_on_target_monitor: Option<bool>,
) -> CursorJumpKind {
  match (cursor_on_target_monitor, reason) {
    (Some(false), _) => CursorJumpKind::Monitor,
    (_, CursorJumpReason::WorkspaceFocus) => CursorJumpKind::Workspace,
    (_, CursorJumpReason::FocusChange) => CursorJumpKind::Window,
  }
}

/// Gets the position of a point within a rectangle, or `None` if it's
/// outside of it or the rectangle is empty.
#[must_use]
pub fn relative_position(
  rect: &Rect,
  point: &Point,
) -> Option<RelativePosition> {
  if rect.width() <= 0 || rect.height() <= 0 || !rect.contains_point(point)
  {
    return None;
  }

  #[allow(clippy::cast_precision_loss)]
  Some(RelativePosition {
    x: (point.x - rect.x()) as f32 / rect.width() as f32,
    y: (point.y - rect.y()) as f32 / rect.height() as f32,
  })
}

/// Gets the point at a relative position within a rectangle, kept inside
/// of it.
#[must_use]
pub fn absolute_position(
  rect: &Rect,
  position: RelativePosition,
) -> Point {
  #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
  let offset = |fraction: f32, length: i32| -> i32 {
    let max = (length - 1).max(0);
    ((fraction.clamp(0.0, 1.0) * length as f32).round() as i32).min(max)
  };

  Point {
    x: rect.x() + offset(position.x, rect.width()),
    y: rect.y() + offset(position.y, rect.height()),
  }
}

#[cfg(test)]
mod tests {
  use uuid::Uuid;
  use wm_common::CursorJumpKind;
  use wm_platform::{Point, Rect};

  use super::{
    absolute_position, jump_kind, relative_position, CursorState,
    RelativePosition, MAX_REMEMBERED_POSITIONS,
  };
  use crate::pending_sync::CursorJumpReason;

  #[test]
  fn classifies_focus_changes() {
    use CursorJumpReason::{FocusChange, WorkspaceFocus};

    assert_eq!(jump_kind(FocusChange, Some(true)), CursorJumpKind::Window);
    assert_eq!(jump_kind(FocusChange, None), CursorJumpKind::Window);
    assert_eq!(
      jump_kind(WorkspaceFocus, Some(true)),
      CursorJumpKind::Workspace
    );

    // A workspace on another monitor counts as a monitor change.
    assert_eq!(
      jump_kind(WorkspaceFocus, Some(false)),
      CursorJumpKind::Monitor
    );
    assert_eq!(
      jump_kind(FocusChange, Some(false)),
      CursorJumpKind::Monitor
    );
  }

  #[test]
  fn relative_position_round_trips() {
    let rect = Rect::from_xy(100, 200, 400, 300);
    let point = Point { x: 200, y: 350 };

    let position =
      relative_position(&rect, &point).expect("point is inside");
    assert_eq!(position, RelativePosition { x: 0.25, y: 0.5 });
    assert_eq!(absolute_position(&rect, position), point);
  }

  #[test]
  fn ignores_points_outside_and_empty_rects() {
    let rect = Rect::from_xy(0, 0, 100, 100);

    assert!(relative_position(&rect, &Point { x: 150, y: 50 }).is_none());
    assert!(relative_position(
      &Rect::from_xy(0, 0, 0, 100),
      &Point { x: 0, y: 50 }
    )
    .is_none());
  }

  #[test]
  fn scales_position_to_resized_window_and_keeps_it_inside() {
    let position = RelativePosition { x: 0.5, y: 1.0 };

    assert_eq!(
      absolute_position(&Rect::from_xy(1000, 0, 200, 100), position),
      Point { x: 1100, y: 99 }
    );
  }

  #[test]
  fn remembers_positions_per_window() {
    let mut cursor = CursorState::default();
    let window = Uuid::new_v4();
    let rect = Rect::from_xy(0, 0, 100, 100);

    cursor.remember_position(window, &rect, &Point { x: 10, y: 20 });
    assert_eq!(
      cursor.remembered_position(window, &Rect::from_xy(0, 0, 200, 200)),
      Some(Point { x: 20, y: 40 })
    );

    // A cursor outside the window keeps the previous position.
    cursor.remember_position(window, &rect, &Point { x: 500, y: 500 });
    assert_eq!(
      cursor.remembered_position(window, &rect),
      Some(Point { x: 10, y: 20 })
    );

    cursor.forget_position(window);
    assert_eq!(cursor.remembered_position(window, &rect), None);
  }

  #[test]
  fn forgets_least_recently_remembered_positions_first() {
    let mut cursor = CursorState::default();
    let rect = Rect::from_xy(0, 0, 100, 100);
    let point = Point { x: 50, y: 50 };

    let windows = (0..=MAX_REMEMBERED_POSITIONS)
      .map(|_| Uuid::new_v4())
      .collect::<Vec<_>>();

    for window in &windows {
      cursor.remember_position(*window, &rect, &point);
    }

    assert_eq!(cursor.remembered_position(windows[0], &rect), None);
    assert!(cursor.remembered_position(windows[1], &rect).is_some());
    assert!(cursor
      .remembered_position(windows[MAX_REMEMBERED_POSITIONS], &rect)
      .is_some());
  }

  #[test]
  fn overrides_last_until_cleared() {
    let mut cursor = CursorState::default();

    cursor.set_focus_follows_cursor(true);
    cursor.set_cursor_jump(false);
    assert_eq!(cursor.focus_follows_cursor, Some(true));
    assert_eq!(cursor.cursor_jump, Some(false));

    cursor.clear_overrides();
    assert_eq!(cursor.focus_follows_cursor, None);
    assert_eq!(cursor.cursor_jump, None);
  }
}
