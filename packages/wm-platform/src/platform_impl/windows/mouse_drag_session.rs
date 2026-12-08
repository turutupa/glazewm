//! Platform-agnostic state and geometry for grab-and-move drags.
//!
//! Everything here is pure (no Win32 calls), so the drag lifecycle and
//! the move math can be unit-tested without a live hook.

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

  /// Secondary button.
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

/// Parameters for starting a drag session.
#[derive(Clone, Debug)]
pub(crate) struct SessionStart {
  /// Window being dragged.
  pub window_id: WindowId,

  /// Button that drives the drag.
  pub button: DragButton,

  /// Window rect at grab time.
  pub initial_rect: Rect,

  /// Cursor position at grab time.
  pub grab_point: Point,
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
    moved_rect(&self.start.initial_rect, &self.start.grab_point, cursor)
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

  /// Window rect used throughout the tests.
  fn window_rect() -> Rect {
    Rect::from_xy(100, 100, 300, 300)
  }

  /// Shorthand for building a `Point`.
  fn point(x: i32, y: i32) -> Point {
    Point { x, y }
  }

  /// Session parameters for window 42, grabbed at (150, 150).
  fn session_start(button: DragButton) -> SessionStart {
    SessionStart {
      window_id: WindowId(42),
      button,
      initial_rect: window_rect(),
      grab_point: point(150, 150),
    }
  }

  #[test]
  fn move_keeps_grab_offset() {
    let rect =
      moved_rect(&window_rect(), &point(150, 150), &point(170, 90));
    assert_eq!(rect, Rect::from_xy(120, 40, 300, 300));
  }

  #[test]
  fn session_start_move_and_release() {
    let mut tracker = SessionTracker::default();

    let (ended, started) = tracker.start(session_start(DragButton::Left));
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
  fn session_ends_when_button_is_lost() {
    let mut tracker = SessionTracker::default();
    let _ = tracker.start(session_start(DragButton::Left));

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
    let _ = tracker.start(session_start(DragButton::Left));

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
    let _ = tracker.start(session_start(DragButton::Left));

    // Left pressed again without a release (the release was lost).
    assert!(tracker.on_button_down(Some(DragButton::Left)).is_some());

    // The release that follows belongs to the new press, which the
    // application saw.
    assert_eq!(tracker.on_button_up(DragButton::Left), (None, false));
  }

  #[test]
  fn other_button_press_ends_session() {
    let mut tracker = SessionTracker::default();
    let _ = tracker.start(session_start(DragButton::Left));

    // Middle/X buttons aren't drag buttons but still end the session.
    assert!(tracker.on_button_down(None).is_some());
    assert!(!tracker.is_active());
    assert_eq!(tracker.on_button_up(DragButton::Left), (None, true));
  }

  #[test]
  fn start_while_active_ends_previous_session() {
    let mut tracker = SessionTracker::default();
    let _ = tracker.start(session_start(DragButton::Left));

    let (ended, started) = tracker.start(session_start(DragButton::Left));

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

    let _ = tracker.start(session_start(DragButton::Left));
    assert!(tracker.end_active().is_some());
    assert_eq!(tracker.end_active(), None);

    // The release of the still-held button is swallowed.
    assert_eq!(tracker.on_button_up(DragButton::Left), (None, true));
  }

  /// Builds an `Apply` command for window 42.
  fn apply(generation: u64, x: i32) -> MoverCommand {
    MoverCommand::Apply {
      generation,
      window_id: WindowId(42),
      rect: Rect::from_xy(x, 0, 10, 10),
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
