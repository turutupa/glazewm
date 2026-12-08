//! Platform-agnostic state and geometry for grab-and-move drags.
//!
//! Everything here is pure (no Win32 calls), so the drag lifecycle and
//! the move/resize math can be unit-tested without a live hook.

use std::collections::VecDeque;

use crate::{Point, Rect, WindowId};

/// Mouse button that drives a drag session.
///
/// Values refer to logical buttons, as reported by `WH_MOUSE_LL` (i.e.
/// after the system's primary/secondary button swap is applied).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DragButton {
  /// Primary button; drags move the window.
  Left,

  /// Secondary button; drags resize the window.
  Right,
}

impl DragButton {
  /// Index of the button into per-button state arrays.
  fn index(self) -> usize {
    match self {
      Self::Left => 0,
      Self::Right => 1,
    }
  }
}

/// Horizontal edge of a window that follows the cursor during a resize.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HorizontalEdge {
  Left,
  Right,
}

/// Vertical edge of a window that follows the cursor during a resize.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum VerticalEdge {
  Top,
  Bottom,
}

/// Edges of a window that follow the cursor during a resize. Edges that
/// are `None` stay put, as do the edges opposite to the moving ones.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ResizeEdges {
  pub horizontal: Option<HorizontalEdge>,
  pub vertical: Option<VerticalEdge>,
}

/// Kind of operation performed by a drag session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DragKind {
  /// The window follows the cursor without changing size.
  Move,

  /// The given edges follow the cursor.
  Resize(ResizeEdges),
}

/// Minimum window size enforced while resizing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MinSize {
  pub width: i32,
  pub height: i32,
}

/// One third of a window along a single axis.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GridBand {
  Start,
  Middle,
  End,
}

/// Gets which third of the span `[start, start + length)` contains
/// `pos`. Positions outside the span are clamped to the nearest band.
fn grid_band(start: i32, length: i32, pos: i32) -> GridBand {
  if length <= 0 {
    return GridBand::Middle;
  }

  let offset = i64::from(pos) - i64::from(start);
  let length = i64::from(length);

  if offset * 3 < length {
    GridBand::Start
  } else if offset * 3 < length * 2 {
    GridBand::Middle
  } else {
    GridBand::End
  }
}

/// Gets whether `pos` lies in the first half of the span
/// `[start, start + length)`.
fn is_in_first_half(start: i32, length: i32, pos: i32) -> bool {
  (i64::from(pos) - i64::from(start)) * 2 < i64::from(length)
}

/// Picks the edges to resize from where a click lands on a window,
/// AltSnap-style: the window is split into a 3x3 grid, corner cells map
/// to that corner, edge cells to that edge, and the center cell to the
/// nearest corner.
pub(crate) fn resize_edges_at(rect: &Rect, point: &Point) -> ResizeEdges {
  let column = grid_band(rect.left, rect.width(), point.x);
  let row = grid_band(rect.top, rect.height(), point.y);

  let horizontal = match column {
    GridBand::Start => Some(HorizontalEdge::Left),
    GridBand::End => Some(HorizontalEdge::Right),
    GridBand::Middle => None,
  };

  let vertical = match row {
    GridBand::Start => Some(VerticalEdge::Top),
    GridBand::End => Some(VerticalEdge::Bottom),
    GridBand::Middle => None,
  };

  if column != GridBand::Middle || row != GridBand::Middle {
    return ResizeEdges {
      horizontal,
      vertical,
    };
  }

  // Center cell: resize from the nearest corner.
  ResizeEdges {
    horizontal: Some(
      if is_in_first_half(rect.left, rect.width(), point.x) {
        HorizontalEdge::Left
      } else {
        HorizontalEdge::Right
      },
    ),
    vertical: Some(
      if is_in_first_half(rect.top, rect.height(), point.y) {
        VerticalEdge::Top
      } else {
        VerticalEdge::Bottom
      },
    ),
  }
}

/// Computes the window rect for a move, keeping the window at the same
/// offset from the cursor as at grab time.
pub(crate) fn moved_rect(
  initial: &Rect,
  grab_point: &Point,
  cursor: &Point,
) -> Rect {
  Rect::from_xy(
    initial.left + (cursor.x - grab_point.x),
    initial.top + (cursor.y - grab_point.y),
    initial.width(),
    initial.height(),
  )
}

/// Computes the window rect for a resize. The moving edges follow the
/// cursor; the opposite edges stay put.
///
/// The result never gets smaller than `min_size` (or the initial size,
/// if that is already smaller), so dragging past the opposite edge stops
/// the window at its minimum size instead of flipping it.
pub(crate) fn resized_rect(
  initial: &Rect,
  edges: ResizeEdges,
  grab_point: &Point,
  cursor: &Point,
  min_size: MinSize,
) -> Rect {
  let delta_x = cursor.x - grab_point.x;
  let delta_y = cursor.y - grab_point.y;

  // A window that is already smaller than the minimum keeps its size
  // floor, rather than jumping to the minimum on the first move.
  let min_width = min_size.width.min(initial.width()).max(0);
  let min_height = min_size.height.min(initial.height()).max(0);

  let mut rect = initial.clone();

  match edges.horizontal {
    Some(HorizontalEdge::Left) => {
      rect.left = (initial.left + delta_x).min(initial.right - min_width);
    }
    Some(HorizontalEdge::Right) => {
      rect.right = (initial.right + delta_x).max(initial.left + min_width);
    }
    None => {}
  }

  match edges.vertical {
    Some(VerticalEdge::Top) => {
      rect.top = (initial.top + delta_y).min(initial.bottom - min_height);
    }
    Some(VerticalEdge::Bottom) => {
      rect.bottom =
        (initial.bottom + delta_y).max(initial.top + min_height);
    }
    None => {}
  }

  rect
}

/// Parameters for starting a drag session.
#[derive(Clone, Debug)]
pub(crate) struct SessionStart {
  /// Window being dragged.
  pub window_id: WindowId,

  /// Button that drives the drag.
  pub button: DragButton,

  /// Operation to perform.
  pub kind: DragKind,

  /// Window rect at grab time.
  pub initial_rect: Rect,

  /// Cursor position at grab time.
  pub grab_point: Point,

  /// Minimum window size while resizing.
  pub min_size: MinSize,
}

/// An in-progress drag session.
#[derive(Clone, Debug)]
struct DragSession {
  /// Unique, increasing ID of the session.
  generation: u64,

  /// Session parameters.
  start: SessionStart,

  /// Whether the driving button has been observed physically down
  /// during the session. Lost button releases are only detected after
  /// this, so a platform that doesn't report swallowed presses can't
  /// end the session prematurely.
  button_seen_down: bool,

  /// Last rect handed to the mover, to skip redundant updates.
  last_rect: Rect,
}

impl DragSession {
  /// Computes the window rect for the given cursor position.
  fn target_rect(&self, cursor: &Point) -> Rect {
    let start = &self.start;

    match start.kind {
      DragKind::Move => {
        moved_rect(&start.initial_rect, &start.grab_point, cursor)
      }
      DragKind::Resize(edges) => resized_rect(
        &start.initial_rect,
        edges,
        &start.grab_point,
        cursor,
        start.min_size,
      ),
    }
  }

  /// Builds the command that ends this session.
  fn end_command(&self) -> MoverCommand {
    MoverCommand::End {
      generation: self.generation,
      window_id: self.start.window_id,
    }
  }
}

/// Work item for the mover thread. Commands are processed in order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MoverCommand {
  /// A session started: notify the WM.
  Start {
    generation: u64,
    window_id: WindowId,
  },

  /// Apply a new window rect for a session.
  Apply {
    generation: u64,
    window_id: WindowId,
    rect: Rect,
    kind: DragKind,
  },

  /// A session ended: notify the WM.
  End {
    generation: u64,
    window_id: WindowId,
  },
}

/// Tracks the drag session lifecycle from raw mouse input.
///
/// Every exit path of a session yields exactly one `MoverCommand::End`,
/// so the WM always sees a matching `Ended` for each `Started`.
#[derive(Debug, Default)]
pub(crate) struct SessionTracker {
  /// The in-progress session, if any.
  active: Option<DragSession>,

  /// Generation of the most recently started session.
  last_generation: u64,

  /// Per-button flag for a release that must be swallowed, because the
  /// matching press was swallowed by a session that has since ended.
  swallow_up: [bool; 2],
}

impl SessionTracker {
  /// Gets whether a session is in progress.
  pub fn is_active(&self) -> bool {
    self.active.is_some()
  }

  /// Gets the button driving the in-progress session.
  pub fn active_button(&self) -> Option<DragButton> {
    self.active.as_ref().map(|session| session.start.button)
  }

  /// Starts a new session, ending any in-progress one first.
  ///
  /// Returns the `End` command for the replaced session (if any), then
  /// the `Start` command for the new one.
  pub fn start(
    &mut self,
    start: SessionStart,
  ) -> (Option<MoverCommand>, MoverCommand) {
    let ended = self.end_active();

    self.last_generation += 1;
    self.swallow_up[start.button.index()] = false;

    let command = MoverCommand::Start {
      generation: self.last_generation,
      window_id: start.window_id,
    };

    self.active = Some(DragSession {
      generation: self.last_generation,
      last_rect: start.initial_rect.clone(),
      start,
      button_seen_down: false,
    });

    (ended, command)
  }

  /// Ends the in-progress session (e.g. when the hook is disabled).
  ///
  /// The driving button is presumed still held, so its release will be
  /// swallowed to pair with the swallowed press.
  pub fn end_active(&mut self) -> Option<MoverCommand> {
    let session = self.active.take()?;
    self.swallow_up[session.start.button.index()] = true;
    Some(session.end_command())
  }

  /// Handles any button press. A press while a session is active ends
  /// that session.
  ///
  /// `button` is `None` for buttons that never drive a drag (middle,
  /// X buttons).
  pub fn on_button_down(
    &mut self,
    button: Option<DragButton>,
  ) -> Option<MoverCommand> {
    let ended = self.end_active();

    // A fresh press means any earlier release of this button is gone;
    // the release that follows belongs to this new press. This also
    // covers a second press of the driving button, whose release was
    // lost.
    if let Some(button) = button {
      self.swallow_up[button.index()] = false;
    }

    ended
  }

  /// Handles a button release.
  ///
  /// Returns the `End` command (if the release ends the session) and
  /// whether the release must be swallowed.
  pub fn on_button_up(
    &mut self,
    button: DragButton,
  ) -> (Option<MoverCommand>, bool) {
    let is_driving_button = self
      .active
      .as_ref()
      .is_some_and(|session| session.start.button == button);

    if is_driving_button {
      let ended = self.end_active();
      self.swallow_up[button.index()] = false;
      return (ended, true);
    }

    let swallow = std::mem::take(&mut self.swallow_up[button.index()]);
    (None, swallow)
  }

  /// Handles a cursor move.
  ///
  /// `is_button_down` is the physical state of the driving button. Once
  /// it has been seen down, seeing it up means its release was lost
  /// (e.g. consumed by another hook or a secure desktop), and the
  /// session ends.
  ///
  /// Returns an `Apply` command with the new window rect, an `End`
  /// command, or `None` when there is nothing to do.
  pub fn on_move(
    &mut self,
    cursor: &Point,
    is_button_down: bool,
  ) -> Option<MoverCommand> {
    let session = self.active.as_mut()?;

    if is_button_down {
      session.button_seen_down = true;
    } else if session.button_seen_down {
      // The release was lost, so there is no release left to swallow.
      let session = self.active.take()?;
      return Some(session.end_command());
    }

    let rect = session.target_rect(cursor);

    if rect == session.last_rect {
      return None;
    }

    session.last_rect = rect.clone();

    Some(MoverCommand::Apply {
      generation: session.generation,
      window_id: session.start.window_id,
      rect,
      kind: session.start.kind,
    })
  }
}

/// Command queue between the hook (producer) and the mover thread
/// (consumer).
///
/// Consecutive `Apply` commands of a session are coalesced, so a slow
/// window receives one current rect whenever it's ready instead of a
/// backlog of stale ones (which renders as a rubber-band slide). Ending
/// a session discards its queued `Apply` commands.
#[derive(Debug, Default)]
pub(crate) struct MoverQueue {
  commands: VecDeque<MoverCommand>,
}

impl MoverQueue {
  /// Adds a command to the queue.
  pub fn push(&mut self, command: MoverCommand) {
    match &command {
      MoverCommand::Apply { generation, .. } => {
        if let Some(MoverCommand::Apply {
          generation: last_generation,
          ..
        }) = self.commands.back()
        {
          if last_generation == generation {
            self.commands.pop_back();
          }
        }
      }
      MoverCommand::End { generation, .. } => {
        self.commands.retain(|queued| {
          !matches!(
            queued,
            MoverCommand::Apply { generation: queued_generation, .. }
              if queued_generation == generation
          )
        });
      }
      MoverCommand::Start { .. } => {}
    }

    self.commands.push_back(command);
  }

  /// Takes the oldest command from the queue.
  pub fn pop(&mut self) -> Option<MoverCommand> {
    self.commands.pop_front()
  }

  /// Gets whether the queue is empty.
  pub fn is_empty(&self) -> bool {
    self.commands.is_empty()
  }
}

/// Mover-side guard that drops `Apply` commands for sessions that are
/// not the current one (e.g. a late update that raced with the session
/// ending).
#[derive(Debug, Default)]
pub(crate) struct MoverFilter {
  current: Option<u64>,
}

impl MoverFilter {
  /// Gets whether the mover should execute the command, updating the
  /// current session as `Start`/`End` commands pass through.
  pub fn accept(&mut self, command: &MoverCommand) -> bool {
    match command {
      MoverCommand::Start { generation, .. } => {
        self.current = Some(*generation);
        true
      }
      MoverCommand::Apply { generation, .. } => {
        self.current == Some(*generation)
      }
      MoverCommand::End { generation, .. } => {
        if self.current == Some(*generation) {
          self.current = None;
        }

        true
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Window rect used throughout the tests: 300x300 at (100, 100), so
  /// each grid cell is 100x100.
  fn window_rect() -> Rect {
    Rect::from_xy(100, 100, 300, 300)
  }

  /// Shorthand for building `ResizeEdges`.
  fn edges(
    horizontal: Option<HorizontalEdge>,
    vertical: Option<VerticalEdge>,
  ) -> ResizeEdges {
    ResizeEdges {
      horizontal,
      vertical,
    }
  }

  /// Shorthand for building a `Point`.
  fn point(x: i32, y: i32) -> Point {
    Point { x, y }
  }

  /// Minimum size used throughout the tests.
  const MIN: MinSize = MinSize {
    width: 50,
    height: 40,
  };

  /// Session parameters for window 42, grabbed at (150, 150).
  fn session_start(button: DragButton, kind: DragKind) -> SessionStart {
    SessionStart {
      window_id: WindowId(42),
      button,
      kind,
      initial_rect: window_rect(),
      grab_point: point(150, 150),
      min_size: MIN,
    }
  }

  #[test]
  fn grid_corner_cells_select_corners() {
    let rect = window_rect();

    assert_eq!(
      resize_edges_at(&rect, &point(110, 110)),
      edges(Some(HorizontalEdge::Left), Some(VerticalEdge::Top))
    );
    assert_eq!(
      resize_edges_at(&rect, &point(390, 110)),
      edges(Some(HorizontalEdge::Right), Some(VerticalEdge::Top))
    );
    assert_eq!(
      resize_edges_at(&rect, &point(110, 390)),
      edges(Some(HorizontalEdge::Left), Some(VerticalEdge::Bottom))
    );
    assert_eq!(
      resize_edges_at(&rect, &point(390, 390)),
      edges(Some(HorizontalEdge::Right), Some(VerticalEdge::Bottom))
    );
  }

  #[test]
  fn grid_edge_cells_select_single_edges() {
    let rect = window_rect();

    assert_eq!(
      resize_edges_at(&rect, &point(250, 110)),
      edges(None, Some(VerticalEdge::Top))
    );
    assert_eq!(
      resize_edges_at(&rect, &point(250, 390)),
      edges(None, Some(VerticalEdge::Bottom))
    );
    assert_eq!(
      resize_edges_at(&rect, &point(110, 250)),
      edges(Some(HorizontalEdge::Left), None)
    );
    assert_eq!(
      resize_edges_at(&rect, &point(390, 250)),
      edges(Some(HorizontalEdge::Right), None)
    );
  }

  #[test]
  fn grid_center_cell_selects_nearest_corner() {
    let rect = window_rect();

    assert_eq!(
      resize_edges_at(&rect, &point(240, 240)),
      edges(Some(HorizontalEdge::Left), Some(VerticalEdge::Top))
    );
    assert_eq!(
      resize_edges_at(&rect, &point(260, 240)),
      edges(Some(HorizontalEdge::Right), Some(VerticalEdge::Top))
    );
    assert_eq!(
      resize_edges_at(&rect, &point(240, 260)),
      edges(Some(HorizontalEdge::Left), Some(VerticalEdge::Bottom))
    );
    assert_eq!(
      resize_edges_at(&rect, &point(260, 260)),
      edges(Some(HorizontalEdge::Right), Some(VerticalEdge::Bottom))
    );
  }

  #[test]
  fn grid_cell_boundaries_and_outside_points() {
    let rect = window_rect();

    // Exactly one third in is the center cell; exactly halfway down
    // picks the lower half.
    assert_eq!(
      resize_edges_at(&rect, &point(200, 250)),
      edges(Some(HorizontalEdge::Left), Some(VerticalEdge::Bottom))
    );
    assert_eq!(
      resize_edges_at(&rect, &point(199, 250)),
      edges(Some(HorizontalEdge::Left), None)
    );
    assert_eq!(
      resize_edges_at(&rect, &point(300, 250)),
      edges(Some(HorizontalEdge::Right), None)
    );

    // Points outside the rect clamp to the nearest band.
    assert_eq!(
      resize_edges_at(&rect, &point(0, 0)),
      edges(Some(HorizontalEdge::Left), Some(VerticalEdge::Top))
    );
    assert_eq!(
      resize_edges_at(&rect, &point(1000, 1000)),
      edges(Some(HorizontalEdge::Right), Some(VerticalEdge::Bottom))
    );

    // Degenerate rects don't panic.
    let empty = Rect::from_xy(0, 0, 0, 0);
    let _ = resize_edges_at(&empty, &point(0, 0));
  }

  #[test]
  fn move_keeps_grab_offset() {
    let rect =
      moved_rect(&window_rect(), &point(150, 150), &point(170, 90));
    assert_eq!(rect, Rect::from_xy(120, 40, 300, 300));
  }

  #[test]
  fn resize_each_single_edge() {
    let grab = point(150, 150);
    let cursor = point(160, 130);
    let initial = window_rect();

    assert_eq!(
      resized_rect(
        &initial,
        edges(Some(HorizontalEdge::Left), None),
        &grab,
        &cursor,
        MIN
      ),
      Rect::from_ltrb(110, 100, 400, 400)
    );
    assert_eq!(
      resized_rect(
        &initial,
        edges(Some(HorizontalEdge::Right), None),
        &grab,
        &cursor,
        MIN
      ),
      Rect::from_ltrb(100, 100, 410, 400)
    );
    assert_eq!(
      resized_rect(
        &initial,
        edges(None, Some(VerticalEdge::Top)),
        &grab,
        &cursor,
        MIN
      ),
      Rect::from_ltrb(100, 80, 400, 400)
    );
    assert_eq!(
      resized_rect(
        &initial,
        edges(None, Some(VerticalEdge::Bottom)),
        &grab,
        &cursor,
        MIN
      ),
      Rect::from_ltrb(100, 100, 400, 380)
    );
  }

  #[test]
  fn resize_each_corner() {
    let grab = point(150, 150);
    let cursor = point(140, 170);
    let initial = window_rect();

    assert_eq!(
      resized_rect(
        &initial,
        edges(Some(HorizontalEdge::Left), Some(VerticalEdge::Top)),
        &grab,
        &cursor,
        MIN
      ),
      Rect::from_ltrb(90, 120, 400, 400)
    );
    assert_eq!(
      resized_rect(
        &initial,
        edges(Some(HorizontalEdge::Right), Some(VerticalEdge::Top)),
        &grab,
        &cursor,
        MIN
      ),
      Rect::from_ltrb(100, 120, 390, 400)
    );
    assert_eq!(
      resized_rect(
        &initial,
        edges(Some(HorizontalEdge::Left), Some(VerticalEdge::Bottom)),
        &grab,
        &cursor,
        MIN
      ),
      Rect::from_ltrb(90, 100, 400, 420)
    );
    assert_eq!(
      resized_rect(
        &initial,
        edges(Some(HorizontalEdge::Right), Some(VerticalEdge::Bottom)),
        &grab,
        &cursor,
        MIN
      ),
      Rect::from_ltrb(100, 100, 390, 420)
    );
  }

  #[test]
  fn resize_clamps_to_min_size_without_flipping() {
    let grab = point(150, 150);
    let initial = window_rect();

    // Drag the top-left corner far past the bottom-right corner.
    let rect = resized_rect(
      &initial,
      edges(Some(HorizontalEdge::Left), Some(VerticalEdge::Top)),
      &grab,
      &point(2000, 2000),
      MIN,
    );
    assert_eq!(rect, Rect::from_ltrb(350, 360, 400, 400));

    // Drag the bottom-right corner far past the top-left corner.
    let rect = resized_rect(
      &initial,
      edges(Some(HorizontalEdge::Right), Some(VerticalEdge::Bottom)),
      &grab,
      &point(-2000, -2000),
      MIN,
    );
    assert_eq!(rect, Rect::from_ltrb(100, 100, 150, 140));
  }

  #[test]
  fn resize_of_undersized_window_does_not_jump() {
    let initial = Rect::from_xy(0, 0, 30, 20);
    let grab = point(5, 5);

    // No cursor movement: the rect is unchanged even though it's below
    // the minimum size.
    let rect = resized_rect(
      &initial,
      edges(Some(HorizontalEdge::Left), Some(VerticalEdge::Top)),
      &grab,
      &grab,
      MIN,
    );
    assert_eq!(rect, initial);

    // Shrinking further is not possible.
    let rect = resized_rect(
      &initial,
      edges(Some(HorizontalEdge::Left), Some(VerticalEdge::Top)),
      &grab,
      &point(100, 100),
      MIN,
    );
    assert_eq!(rect, initial);
  }

  #[test]
  fn session_start_move_and_release() {
    let mut tracker = SessionTracker::default();

    let (ended, started) =
      tracker.start(session_start(DragButton::Left, DragKind::Move));
    assert_eq!(ended, None);
    assert_eq!(
      started,
      MoverCommand::Start {
        generation: 1,
        window_id: WindowId(42)
      }
    );
    assert!(tracker.is_active());
    assert_eq!(tracker.active_button(), Some(DragButton::Left));

    assert_eq!(
      tracker.on_move(&point(160, 170), true),
      Some(MoverCommand::Apply {
        generation: 1,
        window_id: WindowId(42),
        rect: Rect::from_xy(110, 120, 300, 300),
        kind: DragKind::Move,
      })
    );

    // Same position again: nothing to apply.
    assert_eq!(tracker.on_move(&point(160, 170), true), None);

    // A release of the other button is not swallowed and doesn't end
    // the session.
    assert_eq!(tracker.on_button_up(DragButton::Right), (None, false));
    assert!(tracker.is_active());

    assert_eq!(
      tracker.on_button_up(DragButton::Left),
      (
        Some(MoverCommand::End {
          generation: 1,
          window_id: WindowId(42)
        }),
        true
      )
    );
    assert!(!tracker.is_active());

    // A later, unrelated release passes through.
    assert_eq!(tracker.on_button_up(DragButton::Left), (None, false));
  }

  #[test]
  fn session_resize_applies_resized_rect() {
    let mut tracker = SessionTracker::default();
    let resize = DragKind::Resize(edges(
      Some(HorizontalEdge::Right),
      Some(VerticalEdge::Bottom),
    ));

    let _ = tracker.start(session_start(DragButton::Right, resize));

    assert_eq!(
      tracker.on_move(&point(170, 160), true),
      Some(MoverCommand::Apply {
        generation: 1,
        window_id: WindowId(42),
        rect: Rect::from_ltrb(100, 100, 420, 410),
        kind: resize,
      })
    );

    assert!(
      tracker.on_button_up(DragButton::Right).1,
      "the right-button release must be swallowed (no context menu)"
    );
  }

  #[test]
  fn session_ends_when_button_is_lost() {
    let mut tracker = SessionTracker::default();
    let _ = tracker.start(session_start(DragButton::Left, DragKind::Move));

    // Button not yet observed down: keep going (state not trusted yet).
    assert!(matches!(
      tracker.on_move(&point(151, 150), false),
      Some(MoverCommand::Apply { .. })
    ));
    assert!(tracker.is_active());

    assert!(matches!(
      tracker.on_move(&point(152, 150), true),
      Some(MoverCommand::Apply { .. })
    ));

    // Button observed up after being down: the release was lost.
    assert_eq!(
      tracker.on_move(&point(153, 150), false),
      Some(MoverCommand::End {
        generation: 1,
        window_id: WindowId(42)
      })
    );
    assert!(!tracker.is_active());

    // Late moves after the end are ignored.
    assert_eq!(tracker.on_move(&point(200, 200), true), None);

    // The lost release must not swallow the next real release.
    assert_eq!(tracker.on_button_up(DragButton::Left), (None, false));
  }

  #[test]
  fn second_button_down_ends_session() {
    let mut tracker = SessionTracker::default();
    let _ = tracker.start(session_start(DragButton::Left, DragKind::Move));

    // A right press mid-drag ends the session.
    assert_eq!(
      tracker.on_button_down(Some(DragButton::Right)),
      Some(MoverCommand::End {
        generation: 1,
        window_id: WindowId(42)
      })
    );
    assert!(!tracker.is_active());

    // The right release passes through (its press was not swallowed).
    assert_eq!(tracker.on_button_up(DragButton::Right), (None, false));

    // The left release is swallowed to pair with the swallowed press.
    assert_eq!(tracker.on_button_up(DragButton::Left), (None, true));
    assert_eq!(tracker.on_button_up(DragButton::Left), (None, false));
  }

  #[test]
  fn repeated_press_of_driving_button_does_not_swallow_later_release() {
    let mut tracker = SessionTracker::default();
    let _ = tracker.start(session_start(DragButton::Left, DragKind::Move));

    // Left pressed again without a release (the release was lost).
    assert!(tracker.on_button_down(Some(DragButton::Left)).is_some());

    // The release that follows belongs to the new press, which the
    // application saw.
    assert_eq!(tracker.on_button_up(DragButton::Left), (None, false));
  }

  #[test]
  fn other_button_press_ends_session() {
    let mut tracker = SessionTracker::default();
    let _ =
      tracker.start(session_start(DragButton::Right, DragKind::Move));

    // Middle/X buttons aren't drag buttons but still end the session.
    assert!(tracker.on_button_down(None).is_some());
    assert!(!tracker.is_active());
    assert_eq!(tracker.on_button_up(DragButton::Right), (None, true));
  }

  #[test]
  fn start_while_active_ends_previous_session() {
    let mut tracker = SessionTracker::default();
    let _ = tracker.start(session_start(DragButton::Left, DragKind::Move));

    let (ended, started) =
      tracker.start(session_start(DragButton::Right, DragKind::Move));

    assert_eq!(
      ended,
      Some(MoverCommand::End {
        generation: 1,
        window_id: WindowId(42)
      })
    );
    assert_eq!(
      started,
      MoverCommand::Start {
        generation: 2,
        window_id: WindowId(42)
      }
    );
  }

  #[test]
  fn end_active_is_idempotent() {
    let mut tracker = SessionTracker::default();
    assert_eq!(tracker.end_active(), None);

    let _ = tracker.start(session_start(DragButton::Left, DragKind::Move));
    assert!(tracker.end_active().is_some());
    assert_eq!(tracker.end_active(), None);

    // The release of the still-held button is swallowed.
    assert_eq!(tracker.on_button_up(DragButton::Left), (None, true));
  }

  /// Builds a move `Apply` command for window 42.
  fn apply(generation: u64, x: i32) -> MoverCommand {
    MoverCommand::Apply {
      generation,
      window_id: WindowId(42),
      rect: Rect::from_xy(x, 0, 10, 10),
      kind: DragKind::Move,
    }
  }

  #[test]
  fn queue_coalesces_applies() {
    let mut queue = MoverQueue::default();
    let start = MoverCommand::Start {
      generation: 1,
      window_id: WindowId(42),
    };

    queue.push(start.clone());
    queue.push(apply(1, 1));
    queue.push(apply(1, 2));
    queue.push(apply(1, 3));

    assert_eq!(queue.pop(), Some(start));
    assert_eq!(queue.pop(), Some(apply(1, 3)));
    assert_eq!(queue.pop(), None);
    assert!(queue.is_empty());
  }

  #[test]
  fn queue_end_discards_stale_applies() {
    let mut queue = MoverQueue::default();
    let end = MoverCommand::End {
      generation: 1,
      window_id: WindowId(42),
    };

    queue.push(apply(1, 1));
    queue.push(end.clone());

    assert_eq!(queue.pop(), Some(end));
    assert_eq!(queue.pop(), None);
  }

  #[test]
  fn filter_ignores_applies_of_ended_sessions() {
    let mut filter = MoverFilter::default();

    // No session yet.
    assert!(!filter.accept(&apply(1, 0)));

    assert!(filter.accept(&MoverCommand::Start {
      generation: 1,
      window_id: WindowId(42)
    }));
    assert!(filter.accept(&apply(1, 0)));

    assert!(filter.accept(&MoverCommand::End {
      generation: 1,
      window_id: WindowId(42)
    }));

    // A late update for the ended session is dropped.
    assert!(!filter.accept(&apply(1, 1)));

    // Updates of an old session are dropped once a newer one starts.
    assert!(filter.accept(&MoverCommand::Start {
      generation: 2,
      window_id: WindowId(42)
    }));
    assert!(!filter.accept(&apply(1, 2)));
    assert!(filter.accept(&apply(2, 2)));
  }
}
