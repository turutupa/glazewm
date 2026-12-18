//! Platform-agnostic state and geometry for grab-and-move drags.
//!
//! Everything here is pure (no Win32 calls), so the drag lifecycle and
//! the move/resize math can be unit-tested without a live hook.

use std::{
  collections::VecDeque,
  time::{Duration, Instant},
};

use windows::Win32::UI::Input::KeyboardAndMouse::{
  VIRTUAL_KEY, VK_LMENU, VK_LWIN, VK_MENU, VK_RMENU, VK_RWIN,
};

use crate::{DragModifier, Point, Rect, WindowId};

/// Time after a session starts from which a physically released button
/// ends it, once the button state is known to be reliable (see
/// `SessionTracker::on_move`).
pub(crate) const LOST_RELEASE_GRACE: Duration = Duration::from_millis(150);

/// How long the mover waits for a posted (asynchronous) window update
/// to land before sending the next one or the session's `Ended` event.
pub(crate) const IN_FLIGHT_TIMEOUT: Duration = Duration::from_millis(50);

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

/// Size of the rectangle, centered on the press point, that the cursor
/// must leave before a press turns into a drag (`SM_CXDRAG` and
/// `SM_CYDRAG` on Windows).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DragThreshold {
  pub width: i32,
  pub height: i32,
}

/// Modifier keys held at the time of a press.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ModifierKeys {
  pub alt: bool,
  pub ctrl: bool,
  pub win: bool,
}

/// Gets whether the held keys activate a grab with the given modifier.
///
/// Ctrl+Alt never activates an Alt grab: `AltGr` (right Alt on many
/// international layouts) is reported as Ctrl+Alt, and is used to type
/// characters rather than as a modifier.
pub(crate) fn is_grab_modifier_active(
  modifier: DragModifier,
  keys: ModifierKeys,
) -> bool {
  match modifier {
    DragModifier::Alt => keys.alt && !keys.ctrl,
    DragModifier::Win => keys.win,
  }
}

/// A key press or release being handled by the keyboard hook.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct KeyTransition {
  pub key: VIRTUAL_KEY,
  pub is_down: bool,
}

/// Gets whether a key of the given drag modifier is held (either side).
///
/// Ctrl is not considered, so `AltGr` counts as Alt here; this only
/// decides whether a grab is possible, `is_grab_modifier_active` decides
/// whether a press starts one.
///
/// `transition` is the key event being handled, if any. Low-level hooks
/// run before the system key state is updated, so the event's own key
/// is taken from the event, and `is_key_down` is only asked about the
/// other keys.
pub(crate) fn is_drag_modifier_held(
  modifier: DragModifier,
  transition: Option<KeyTransition>,
  is_key_down: impl Fn(VIRTUAL_KEY) -> bool,
) -> bool {
  let (generic, sides) = match modifier {
    DragModifier::Alt => (Some(VK_MENU), [VK_LMENU, VK_RMENU]),
    DragModifier::Win => (None, [VK_LWIN, VK_RWIN]),
  };

  match transition {
    // Injected input may use the side-less code, which stands for both
    // keys.
    Some(transition) if Some(transition.key) == generic => {
      transition.is_down
    }
    Some(transition) if sides.contains(&transition.key) => {
      transition.is_down
        || sides
          .into_iter()
          .any(|key| key != transition.key && is_key_down(key))
    }
    _ => sides.into_iter().any(is_key_down),
  }
}

/// Inputs that decide whether the low-level mouse hook is installed.
// LINT: Independent facts gathered from different sources; a state
// machine or enum would not fit them better.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct MouseHookDemand {
  /// Whether the drag hook was terminated (feature disabled, WM paused
  /// or shutting down).
  pub is_terminated: bool,

  /// Whether key events reach the drag hook (i.e. the keyboard hook is
  /// installed). Without them, a modifier press can't install the mouse
  /// hook in time, so it stays installed.
  pub is_observing_keys: bool,

  /// Whether the drag modifier is held.
  pub is_modifier_held: bool,

  /// Whether a drag session (or a press that may become one) is in
  /// progress. It continues after the modifier is released.
  pub is_session_active: bool,

  /// Whether the release of a swallowed press is still to come (its
  /// button is held), which must be swallowed too.
  pub is_release_pending: bool,
}

/// Gets whether the low-level mouse hook must be installed.
///
/// A low-level mouse hook makes the system wait on the hook thread for
/// every mouse event, so it's only installed while a grab can start
/// (modifier held) or a session still needs mouse input.
pub(crate) fn needs_mouse_hook(demand: MouseHookDemand) -> bool {
  !demand.is_terminated
    && (!demand.is_observing_keys
      || demand.is_modifier_held
      || demand.is_session_active
      || demand.is_release_pending)
}

/// Gets whether the cursor left the drag rectangle around the press
/// point, i.e. whether a press is a drag rather than a click.
pub(crate) fn is_past_drag_threshold(
  grab_point: &Point,
  cursor: &Point,
  threshold: DragThreshold,
) -> bool {
  let delta_x = (i64::from(cursor.x) - i64::from(grab_point.x)).abs();
  let delta_y = (i64::from(cursor.y) - i64::from(grab_point.y)).abs();

  delta_x * 2 > i64::from(threshold.width)
    || delta_y * 2 > i64::from(threshold.height)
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

/// Gets whether a posted (asynchronous) window update can be considered
/// done: the window left the rect it had before the update (it may have
/// adjusted the requested rect, e.g. snapping to a character grid), it
/// reached the requested rect, it's gone (`current` is `None`), or the
/// update timed out (e.g. the window is hung).
pub(crate) fn is_update_settled(
  before: &Rect,
  target: &Rect,
  current: Option<&Rect>,
  elapsed: Duration,
) -> bool {
  match current {
    None => true,
    Some(current) => {
      current != before
        || current == target
        || elapsed >= IN_FLIGHT_TIMEOUT
    }
  }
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

  /// Movement needed before the press becomes a drag.
  pub drag_threshold: DragThreshold,

  /// Time of the press.
  pub started_at: Instant,
}

/// An in-progress drag session.
#[derive(Clone, Debug)]
struct DragSession {
  /// Unique, increasing ID of the session.
  generation: u64,

  /// Session parameters.
  start: SessionStart,

  /// Whether the cursor left the drag threshold, i.e. the WM was told
  /// about the drag (`Start` was emitted). Until then, the press is
  /// still a potential click.
  has_begun: bool,

  /// Whether the driving button has been observed physically down.
  button_seen_down: bool,

  /// Whether the driving button was observed physically up after the
  /// grace period (only meaningful while `button_seen_down` is false).
  seen_up_after_grace: bool,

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
      DragKind::Resize(edges) => resize_rect_for(start, edges, cursor),
    }
  }

  /// Builds the command that ends this session.
  fn end_command(&self) -> MoverCommand {
    MoverCommand::End {
      generation: self.generation,
      window_id: self.start.window_id,
      is_cancelled: false,
    }
  }

  /// Builds the command that ends this session as cancelled.
  fn cancel_command(&self) -> MoverCommand {
    MoverCommand::End {
      generation: self.generation,
      window_id: self.start.window_id,
      is_cancelled: true,
    }
  }

  /// Builds an `Apply` command for the given rect.
  fn apply_command(&self, rect: Rect) -> MoverCommand {
    MoverCommand::Apply {
      generation: self.generation,
      window_id: self.start.window_id,
      rect,
      kind: self.start.kind,
    }
  }
}

/// Computes the resize rect of a session for the given cursor position.
fn resize_rect_for(
  start: &SessionStart,
  edges: ResizeEdges,
  cursor: &Point,
) -> Rect {
  resized_rect(
    &start.initial_rect,
    edges,
    &start.grab_point,
    cursor,
    start.min_size,
  )
}

/// Work item for the mover thread. Commands are processed in order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MoverCommand {
  /// A drag began: notify the WM.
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

  /// A drag ended: notify the WM.
  End {
    generation: u64,
    window_id: WindowId,

    /// Whether the drag was cancelled (Esc).
    is_cancelled: bool,
  },
}

/// Synthetic input to send so the application still receives a press
/// that the hook swallowed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Replay {
  /// Press the button (it's still physically held).
  Press(DragButton),

  /// Press and release the button.
  Click(DragButton),
}

/// Result of feeding one input to the `SessionTracker`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct TrackerOutput {
  /// Commands for the mover, in order.
  commands: [Option<MoverCommand>; 3],

  /// Whether the hook must swallow the input.
  pub swallow: bool,

  /// Input to replay for the application, if any.
  pub replay: Option<Replay>,
}

impl TrackerOutput {
  /// Appends a command.
  fn push(&mut self, command: MoverCommand) {
    if let Some(slot) =
      self.commands.iter_mut().find(|slot| slot.is_none())
    {
      *slot = Some(command);
    } else {
      debug_assert!(false, "Too many mover commands for one input.");
    }
  }

  /// Appends the output of another step.
  fn extend(&mut self, other: TrackerOutput) {
    for command in other.commands.into_iter().flatten() {
      self.push(command);
    }

    self.swallow |= other.swallow;
    self.replay = self.replay.or(other.replay);
  }

  /// Takes the commands, in order.
  pub fn take_commands(&mut self) -> impl Iterator<Item = MoverCommand> {
    std::mem::take(&mut self.commands).into_iter().flatten()
  }

  /// Gets the commands, in order.
  #[cfg(test)]
  fn commands(&self) -> Vec<MoverCommand> {
    self.commands.iter().flatten().cloned().collect()
  }
}

/// Physical state sampled during a mouse move.
#[derive(Clone, Debug)]
pub(crate) struct MoveInput {
  /// Cursor position.
  pub cursor: Point,

  /// Whether the driving button is physically down.
  pub is_button_down: bool,

  /// Whether Esc is down.
  pub is_escape_down: bool,

  /// Time of the move.
  pub now: Instant,
}

/// Tracks the drag session lifecycle from raw mouse input.
///
/// A press with the modifier held starts a session, but the WM only
/// hears about it (`Start`) once the cursor leaves the drag threshold.
/// A press released before that is a click and is replayed to the
/// application. Every `Start` is followed by exactly one `End`.
#[derive(Debug, Default)]
pub(crate) struct SessionTracker {
  /// The in-progress session, if any.
  active: Option<DragSession>,

  /// Generation of the most recently started session.
  last_generation: u64,

  /// Per-button flag for a release that must be swallowed, because the
  /// matching press was swallowed by a session that has since ended.
  swallow_up: [bool; 2],

  /// Whether the physical button state reflects presses swallowed by
  /// the hook, learned from completed sessions. `None` until known.
  ///
  /// The lost-release fallback relies on it: if swallowed presses
  /// weren't reflected, every drag would look released.
  is_button_state_reliable: Option<bool>,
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

  /// Gets the buttons whose next release will be swallowed, because
  /// their press was swallowed by a session that has since ended.
  pub fn pending_releases(&self) -> impl Iterator<Item = DragButton> + '_ {
    [DragButton::Left, DragButton::Right]
      .into_iter()
      .filter(|button| self.swallow_up[button.index()])
  }

  /// Starts a new session for a swallowed press, ending any in-progress
  /// one first.
  pub fn start(&mut self, start: SessionStart) -> TrackerOutput {
    let mut output = self.interrupt();

    self.last_generation += 1;
    self.swallow_up[start.button.index()] = false;

    self.active = Some(DragSession {
      generation: self.last_generation,
      last_rect: start.initial_rect.clone(),
      start,
      has_begun: false,
      button_seen_down: false,
      seen_up_after_grace: false,
    });

    output.swallow = true;
    output
  }

  /// Ends the in-progress session while its button is still held (e.g.
  /// the hook is being disabled).
  ///
  /// A drag that began ends, and the button's release will be swallowed
  /// to pair with the swallowed press. A press that hadn't turned into a
  /// drag is replayed, so the application gets the press and the real
  /// release.
  pub fn interrupt(&mut self) -> TrackerOutput {
    let mut output = TrackerOutput::default();

    let Some(session) = self.active.take() else {
      return output;
    };

    if session.has_begun {
      output.push(session.end_command());
      self.swallow_up[session.start.button.index()] = true;
    } else {
      output.replay = Some(Replay::Press(session.start.button));
    }

    output
  }

  /// Ends the session with the given generation after the window
  /// refused to be moved (e.g. it belongs to an elevated process).
  ///
  /// The press is replayed so the application still gets it, and the
  /// real release passes through.
  pub fn abort(&mut self, generation: u64) -> TrackerOutput {
    let mut output = TrackerOutput::default();

    let is_current = self
      .active
      .as_ref()
      .is_some_and(|session| session.generation == generation);

    if !is_current {
      return output;
    }

    if let Some(session) = self.active.take() {
      if session.has_begun {
        output.push(session.end_command());
      }

      output.replay = Some(Replay::Press(session.start.button));
    }

    output
  }

  /// Ends the in-progress session because its button's release was
  /// lost. A drag ends; a pending click is replayed as a whole.
  fn end_lost_release(&mut self) -> TrackerOutput {
    let mut output = TrackerOutput::default();

    if let Some(session) = self.active.take() {
      if session.has_begun {
        output.push(session.end_command());
      } else {
        output.replay = Some(Replay::Click(session.start.button));
      }
    }

    output
  }

  /// Handles any button press. A press while a session is active ends
  /// that session.
  ///
  /// `button` is `None` for buttons that never drive a drag (middle,
  /// X buttons).
  pub fn on_button_down(
    &mut self,
    button: Option<DragButton>,
  ) -> TrackerOutput {
    let output = if button.is_some() && button == self.active_button() {
      // A second press of the driving button: its release was lost.
      self.end_lost_release()
    } else {
      self.interrupt()
    };

    // A fresh press means any earlier release of this button is gone;
    // the release that follows belongs to this new press.
    if let Some(button) = button {
      self.swallow_up[button.index()] = false;
    }

    output
  }

  /// Handles a button release.
  ///
  /// The release of the driving button ends the session: a drag ends,
  /// and a press that never left the drag threshold is replayed as a
  /// click. Either way, the release itself is swallowed.
  pub fn on_button_up(&mut self, button: DragButton) -> TrackerOutput {
    let mut output = TrackerOutput::default();

    let is_driving_button = self.active_button() == Some(button);

    if !is_driving_button {
      output.swallow =
        std::mem::take(&mut self.swallow_up[button.index()]);
      return output;
    }

    if let Some(session) = self.active.take() {
      self.learn_button_state(&session);

      if session.has_begun {
        output.push(session.end_command());
      } else {
        output.replay = Some(Replay::Click(button));
      }
    }

    self.swallow_up[button.index()] = false;
    output.swallow = true;
    output
  }

  /// Records whether the physical button state reflected the swallowed
  /// press of a session that ended with a normal release.
  fn learn_button_state(&mut self, session: &DragSession) {
    if session.button_seen_down {
      self.is_button_state_reliable = Some(true);
    } else if session.seen_up_after_grace {
      self.is_button_state_reliable = Some(false);
    }
  }

  /// Handles a cursor move.
  ///
  /// - Esc cancels the session: a drag snaps back to its initial rect and
  ///   ends; a pending click is dropped.
  /// - A physically released driving button means its release was lost
  ///   (e.g. consumed by a secure desktop or another hook): the session
  ///   ends. This applies once the button was seen down in this session,
  ///   or, when the button state is known to reflect swallowed presses,
  ///   from `LOST_RELEASE_GRACE` after the press.
  /// - Otherwise, once the cursor leaves the drag threshold, the drag
  ///   begins and the window follows the cursor.
  pub fn on_move(&mut self, input: &MoveInput) -> TrackerOutput {
    let mut output = TrackerOutput::default();

    let is_reliable = self.is_button_state_reliable == Some(true);

    let Some(session) = self.active.as_mut() else {
      return output;
    };

    if input.is_escape_down {
      let session = self.active.take();

      if let Some(session) = session {
        if session.has_begun {
          output.push(
            session.apply_command(session.start.initial_rect.clone()),
          );
          output.push(session.cancel_command());
        }

        // The press was swallowed and is not replayed, so its release
        // must be swallowed too.
        self.swallow_up[session.start.button.index()] = true;
      }

      return output;
    }

    let is_past_grace = input
      .now
      .saturating_duration_since(session.start.started_at)
      >= LOST_RELEASE_GRACE;

    if input.is_button_down {
      session.button_seen_down = true;
    } else {
      if is_past_grace {
        session.seen_up_after_grace = true;
      }

      if session.button_seen_down || (is_reliable && is_past_grace) {
        output.extend(self.end_lost_release());
        return output;
      }
    }

    if !session.has_begun {
      if !is_past_drag_threshold(
        &session.start.grab_point,
        &input.cursor,
        session.start.drag_threshold,
      ) {
        return output;
      }

      session.has_begun = true;
      output.push(MoverCommand::Start {
        generation: session.generation,
        window_id: session.start.window_id,
      });
    }

    let rect = session.target_rect(&input.cursor);

    if rect != session.last_rect {
      session.last_rect = rect.clone();
      output.push(session.apply_command(rect));
    }

    output
  }
}

/// Command queue between the hook (producer) and the mover thread
/// (consumer).
///
/// Consecutive `Apply` commands of a session are coalesced, so a slow
/// window receives one current rect whenever it's ready instead of a
/// backlog of stale ones (which renders as a rubber-band slide). The
/// last queued `Apply` of a session is kept when it ends, so a final
/// rect (e.g. the snap-back of a cancelled drag) is still applied;
/// `Apply` commands that arrive after the `End` are dropped by
/// `MoverFilter`.
#[derive(Debug, Default)]
pub(crate) struct MoverQueue {
  commands: VecDeque<MoverCommand>,
}

impl MoverQueue {
  /// Adds a command to the queue.
  pub fn push(&mut self, command: MoverCommand) {
    if let MoverCommand::Apply { generation, .. } = &command {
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

    self.commands.push_back(command);
  }

  /// Takes the oldest command from the queue.
  pub fn pop(&mut self) -> Option<MoverCommand> {
    self.commands.pop_front()
  }

  /// Gets the oldest command without removing it.
  pub fn front(&self) -> Option<&MoverCommand> {
    self.commands.front()
  }

  /// Gets whether the queue is empty.
  #[cfg(test)]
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

  /// Drag threshold used throughout the tests (moves of more than 2 px
  /// start a drag).
  const THRESHOLD: DragThreshold = DragThreshold {
    width: 4,
    height: 4,
  };

  /// Session parameters for window 42, grabbed at (150, 150) at `t0`.
  fn session_start(
    button: DragButton,
    kind: DragKind,
    t0: Instant,
  ) -> SessionStart {
    SessionStart {
      window_id: WindowId(42),
      button,
      kind,
      initial_rect: window_rect(),
      grab_point: point(150, 150),
      min_size: MIN,
      drag_threshold: THRESHOLD,
      started_at: t0,
    }
  }

  /// Builds a move input `ms` milliseconds after `t0`.
  fn mv(
    x: i32,
    y: i32,
    is_button_down: bool,
    t0: Instant,
    ms: u64,
  ) -> MoveInput {
    MoveInput {
      cursor: point(x, y),
      is_button_down,
      is_escape_down: false,
      now: t0 + Duration::from_millis(ms),
    }
  }

  /// `Start` command of session `generation` on window 42.
  fn start_cmd(generation: u64) -> MoverCommand {
    MoverCommand::Start {
      generation,
      window_id: WindowId(42),
    }
  }

  /// `End` command of session `generation` on window 42.
  fn end_cmd(generation: u64) -> MoverCommand {
    MoverCommand::End {
      generation,
      window_id: WindowId(42),
      is_cancelled: false,
    }
  }

  /// Cancelled `End` command of session `generation` on window 42.
  fn cancel_cmd(generation: u64) -> MoverCommand {
    MoverCommand::End {
      generation,
      window_id: WindowId(42),
      is_cancelled: true,
    }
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
  fn altgr_does_not_activate_alt_grab() {
    let alt = ModifierKeys {
      alt: true,
      ..ModifierKeys::default()
    };
    let altgr = ModifierKeys {
      alt: true,
      ctrl: true,
      win: false,
    };
    let win = ModifierKeys {
      win: true,
      ..ModifierKeys::default()
    };

    assert!(is_grab_modifier_active(DragModifier::Alt, alt));
    assert!(!is_grab_modifier_active(DragModifier::Alt, altgr));
    assert!(!is_grab_modifier_active(DragModifier::Alt, win));
    assert!(!is_grab_modifier_active(
      DragModifier::Alt,
      ModifierKeys::default()
    ));

    assert!(is_grab_modifier_active(DragModifier::Win, win));
    assert!(is_grab_modifier_active(
      DragModifier::Win,
      ModifierKeys { ctrl: true, ..win }
    ));
    assert!(!is_grab_modifier_active(DragModifier::Win, alt));
  }

  #[test]
  fn drag_threshold_decision() {
    let grab = point(100, 100);

    // Within the 4x4 rectangle centered on the press: still a click.
    assert!(!is_past_drag_threshold(&grab, &point(100, 100), THRESHOLD));
    assert!(!is_past_drag_threshold(&grab, &point(102, 98), THRESHOLD));

    // Outside on either axis: a drag.
    assert!(is_past_drag_threshold(&grab, &point(103, 100), THRESHOLD));
    assert!(is_past_drag_threshold(&grab, &point(100, 97), THRESHOLD));

    // Odd sizes: 5 px wide means more than 2.5 px away.
    let odd = DragThreshold {
      width: 5,
      height: 5,
    };
    assert!(!is_past_drag_threshold(&grab, &point(102, 100), odd));
    assert!(is_past_drag_threshold(&grab, &point(103, 100), odd));
  }

  #[test]
  fn update_settles_when_moved_reached_gone_or_timed_out() {
    let before = Rect::from_xy(0, 0, 10, 10);
    let target = Rect::from_xy(5, 0, 10, 10);
    let short = Duration::from_millis(1);

    // Not yet applied.
    assert!(!is_update_settled(&before, &target, Some(&before), short));

    // Applied exactly, or adjusted by the window.
    assert!(is_update_settled(&before, &target, Some(&target), short));
    assert!(is_update_settled(
      &before,
      &target,
      Some(&Rect::from_xy(4, 0, 10, 10)),
      short
    ));

    // Window gone, or hung for too long.
    assert!(is_update_settled(&before, &target, None, short));
    assert!(is_update_settled(
      &before,
      &target,
      Some(&before),
      IN_FLIGHT_TIMEOUT
    ));
  }

  #[test]
  fn drag_begins_past_threshold_and_ends_on_release() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();

    let output =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t0));
    assert!(output.swallow);
    assert_eq!(output.commands(), Vec::new());
    assert!(tracker.is_active());
    assert_eq!(tracker.active_button(), Some(DragButton::Left));

    // Jitter within the threshold: nothing happens yet.
    assert_eq!(
      tracker.on_move(&mv(151, 151, true, t0, 5)),
      TrackerOutput::default()
    );

    // Past the threshold: the drag begins and the window follows.
    let output = tracker.on_move(&mv(160, 170, true, t0, 10));
    assert_eq!(
      output.commands(),
      vec![
        start_cmd(1),
        MoverCommand::Apply {
          generation: 1,
          window_id: WindowId(42),
          rect: Rect::from_xy(110, 120, 300, 300),
          kind: DragKind::Move,
        }
      ]
    );

    // Same position again: nothing to apply.
    assert_eq!(
      tracker.on_move(&mv(160, 170, true, t0, 15)).commands(),
      Vec::new()
    );

    // A release of the other button is not swallowed and doesn't end
    // the session.
    assert_eq!(
      tracker.on_button_up(DragButton::Right),
      TrackerOutput::default()
    );
    assert!(tracker.is_active());

    let output = tracker.on_button_up(DragButton::Left);
    assert_eq!(output.commands(), vec![end_cmd(1)]);
    assert!(output.swallow);
    assert_eq!(output.replay, None);
    assert!(!tracker.is_active());

    // A later, unrelated release passes through.
    assert!(!tracker.on_button_up(DragButton::Left).swallow);
  }

  #[test]
  fn release_within_threshold_replays_click() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();
    let _ =
      tracker.start(session_start(DragButton::Right, DragKind::Move, t0));

    let _ = tracker.on_move(&mv(152, 149, true, t0, 5));

    let output = tracker.on_button_up(DragButton::Right);
    assert_eq!(output.commands(), Vec::new(), "the WM never hears of it");
    assert!(output.swallow);
    assert_eq!(output.replay, Some(Replay::Click(DragButton::Right)));
  }

  #[test]
  fn resize_session_applies_resized_rect() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();
    let resize = DragKind::Resize(edges(
      Some(HorizontalEdge::Right),
      Some(VerticalEdge::Bottom),
    ));

    let _ = tracker.start(session_start(DragButton::Right, resize, t0));

    let output = tracker.on_move(&mv(170, 160, true, t0, 5));
    assert_eq!(
      output.commands(),
      vec![
        start_cmd(1),
        MoverCommand::Apply {
          generation: 1,
          window_id: WindowId(42),
          rect: Rect::from_ltrb(100, 100, 420, 410),
          kind: resize,
        }
      ]
    );

    let output = tracker.on_button_up(DragButton::Right);
    assert!(output.swallow, "no context menu after a resize");
    assert_eq!(output.replay, None);
  }

  #[test]
  fn button_seen_down_then_up_ends_session() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t0));

    let _ = tracker.on_move(&mv(160, 150, true, t0, 5));

    // Up right away (before the grace period), after being seen down.
    let output = tracker.on_move(&mv(161, 150, false, t0, 10));
    assert_eq!(output.commands(), vec![end_cmd(1)]);
    assert!(!tracker.is_active());

    // Late moves are ignored, and the lost release must not swallow the
    // next real release.
    assert_eq!(
      tracker.on_move(&mv(200, 200, true, t0, 20)),
      TrackerOutput::default()
    );
    assert!(!tracker.on_button_up(DragButton::Left).swallow);
  }

  #[test]
  fn lost_release_uses_grace_once_button_state_is_reliable() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();

    // First session teaches the tracker that the button state reflects
    // swallowed presses.
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t0));
    let _ = tracker.on_move(&mv(150, 150, true, t0, 5));
    let _ = tracker.on_button_up(DragButton::Left);

    // Second session: no move ever sees the button down (e.g. the
    // release was lost right after the press).
    let t1 = t0 + Duration::from_secs(1);
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t1));

    // Inside the grace period an "up" reading is not trusted yet...
    let output = tracker.on_move(&mv(170, 150, false, t1, 50));
    assert!(tracker.is_active());
    assert_eq!(output.commands().first(), Some(&start_cmd(2)));

    // ...after it, the drag ends.
    let output = tracker.on_move(&mv(171, 150, false, t1, 200));
    assert!(!tracker.is_active());
    assert_eq!(output.commands(), vec![end_cmd(2)]);

    // Same for a press that never became a drag: replayed as a click.
    let t2 = t1 + Duration::from_secs(1);
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t2));
    let output = tracker.on_move(&mv(150, 150, false, t2, 200));
    assert!(!tracker.is_active());
    assert_eq!(output.replay, Some(Replay::Click(DragButton::Left)));
  }

  #[test]
  fn lost_release_fallback_is_off_when_button_state_is_unreliable() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();

    // A normal session where the button never read as down: swallowed
    // presses aren't reflected on this system.
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t0));
    let _ = tracker.on_move(&mv(170, 150, false, t0, 300));
    let _ = tracker.on_button_up(DragButton::Left);

    // Later sessions are not ended by "up" readings.
    let t1 = t0 + Duration::from_secs(1);
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t1));
    let _ = tracker.on_move(&mv(170, 150, false, t1, 500));
    assert!(tracker.is_active());
  }

  #[test]
  fn escape_cancels_drag_and_restores_rect() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t0));
    let _ = tracker.on_move(&mv(170, 150, true, t0, 5));

    let output = tracker.on_move(&MoveInput {
      is_escape_down: true,
      ..mv(180, 150, true, t0, 10)
    });

    assert_eq!(
      output.commands(),
      vec![
        MoverCommand::Apply {
          generation: 1,
          window_id: WindowId(42),
          rect: window_rect(),
          kind: DragKind::Move,
        },
        cancel_cmd(1)
      ]
    );
    assert!(!tracker.is_active());

    // The still-held button's release is swallowed.
    assert!(tracker.on_button_up(DragButton::Left).swallow);
  }

  #[test]
  fn escape_before_threshold_drops_click() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t0));

    let output = tracker.on_move(&MoveInput {
      is_escape_down: true,
      ..mv(150, 150, true, t0, 10)
    });

    assert_eq!(output, TrackerOutput::default());
    assert!(tracker.on_button_up(DragButton::Left).swallow);
  }

  #[test]
  fn other_button_down_ends_drag() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t0));
    let _ = tracker.on_move(&mv(170, 150, true, t0, 5));

    let output = tracker.on_button_down(Some(DragButton::Right));
    assert_eq!(output.commands(), vec![end_cmd(1)]);
    assert!(!output.swallow);
    assert!(!tracker.is_active());

    // The right release passes through; the left one is swallowed to
    // pair with the swallowed press.
    assert!(!tracker.on_button_up(DragButton::Right).swallow);
    assert!(tracker.on_button_up(DragButton::Left).swallow);
    assert!(!tracker.on_button_up(DragButton::Left).swallow);
  }

  #[test]
  fn other_button_down_before_threshold_replays_press() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t0));

    // Middle/X buttons aren't drag buttons but still end the session.
    let output = tracker.on_button_down(None);
    assert_eq!(output.commands(), Vec::new());
    assert_eq!(output.replay, Some(Replay::Press(DragButton::Left)));

    // The replayed press pairs with the real release.
    assert!(!tracker.on_button_up(DragButton::Left).swallow);
  }

  #[test]
  fn repeated_press_of_driving_button_ends_session() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t0));
    let _ = tracker.on_move(&mv(170, 150, true, t0, 5));

    // Left pressed again without a release (the release was lost).
    let output = tracker.on_button_down(Some(DragButton::Left));
    assert_eq!(output.commands(), vec![end_cmd(1)]);

    // The release that follows belongs to the new press.
    assert!(!tracker.on_button_up(DragButton::Left).swallow);
  }

  #[test]
  fn start_while_active_ends_previous_session() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t0));
    let _ = tracker.on_move(&mv(170, 150, true, t0, 5));

    let output =
      tracker.start(session_start(DragButton::Right, DragKind::Move, t0));
    assert_eq!(output.commands(), vec![end_cmd(1)]);
    assert!(output.swallow);

    // The new session gets the next generation.
    let output = tracker.on_move(&mv(170, 150, true, t0, 10));
    assert_eq!(output.commands().first(), Some(&start_cmd(2)));
  }

  #[test]
  fn interrupt_is_idempotent() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();
    assert_eq!(tracker.interrupt(), TrackerOutput::default());

    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t0));
    let _ = tracker.on_move(&mv(170, 150, true, t0, 5));
    assert_eq!(tracker.interrupt().commands(), vec![end_cmd(1)]);
    assert_eq!(tracker.interrupt(), TrackerOutput::default());

    // The release of the still-held button is swallowed.
    assert!(tracker.on_button_up(DragButton::Left).swallow);
  }

  #[test]
  fn abort_ends_matching_session_and_replays_press() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t0));
    let _ = tracker.on_move(&mv(170, 150, true, t0, 5));

    // A stale generation is ignored.
    assert_eq!(tracker.abort(7), TrackerOutput::default());
    assert!(tracker.is_active());

    let output = tracker.abort(1);
    assert_eq!(output.commands(), vec![end_cmd(1)]);
    assert_eq!(output.replay, Some(Replay::Press(DragButton::Left)));
    assert!(!tracker.is_active());

    // The real release reaches the application.
    assert!(!tracker.on_button_up(DragButton::Left).swallow);
  }

  #[test]
  fn queue_coalesces_applies() {
    let mut queue = MoverQueue::default();

    queue.push(start_cmd(1));
    queue.push(apply(1, 1));
    queue.push(apply(1, 2));
    queue.push(apply(1, 3));

    assert_eq!(queue.front(), Some(&start_cmd(1)));
    assert_eq!(queue.pop(), Some(start_cmd(1)));
    assert_eq!(queue.pop(), Some(apply(1, 3)));
    assert_eq!(queue.pop(), None);
    assert!(queue.is_empty());
  }

  #[test]
  fn queue_keeps_final_apply_before_end() {
    let mut queue = MoverQueue::default();

    queue.push(apply(1, 1));
    queue.push(apply(1, 2));
    queue.push(end_cmd(1));

    assert_eq!(queue.pop(), Some(apply(1, 2)));
    assert_eq!(queue.pop(), Some(end_cmd(1)));
    assert_eq!(queue.pop(), None);
  }

  #[test]
  fn filter_ignores_applies_of_ended_sessions() {
    let mut filter = MoverFilter::default();

    // No session yet.
    assert!(!filter.accept(&apply(1, 0)));

    assert!(filter.accept(&start_cmd(1)));
    assert!(filter.accept(&apply(1, 0)));
    assert!(filter.accept(&end_cmd(1)));

    // A late update for the ended session is dropped.
    assert!(!filter.accept(&apply(1, 1)));

    // Updates of an old session are dropped once a newer one starts.
    assert!(filter.accept(&start_cmd(2)));
    assert!(!filter.accept(&apply(1, 2)));
    assert!(filter.accept(&apply(2, 2)));
  }

  /// Shorthand for a key transition.
  fn key(key: VIRTUAL_KEY, is_down: bool) -> KeyTransition {
    KeyTransition { key, is_down }
  }

  #[test]
  fn modifier_held_from_key_state_without_transition() {
    let none_down = |_: VIRTUAL_KEY| false;
    let right_alt_down = |key: VIRTUAL_KEY| key == VK_RMENU;
    let left_win_down = |key: VIRTUAL_KEY| key == VK_LWIN;

    assert!(!is_drag_modifier_held(DragModifier::Alt, None, none_down));
    assert!(is_drag_modifier_held(
      DragModifier::Alt,
      None,
      right_alt_down
    ));
    assert!(!is_drag_modifier_held(
      DragModifier::Alt,
      None,
      left_win_down
    ));

    assert!(is_drag_modifier_held(
      DragModifier::Win,
      None,
      left_win_down
    ));
    assert!(!is_drag_modifier_held(
      DragModifier::Win,
      None,
      right_alt_down
    ));
  }

  #[test]
  fn modifier_transition_overrides_stale_key_state() {
    // Press: the key state doesn't show it yet.
    assert!(is_drag_modifier_held(
      DragModifier::Alt,
      Some(key(VK_LMENU, true)),
      |_| false
    ));

    // Release: the key state still shows it as down.
    assert!(!is_drag_modifier_held(
      DragModifier::Alt,
      Some(key(VK_LMENU, false)),
      |key| key == VK_LMENU
    ));

    // Release of one side while the other is still held.
    assert!(is_drag_modifier_held(
      DragModifier::Win,
      Some(key(VK_LWIN, false)),
      |key| key == VK_LWIN || key == VK_RWIN
    ));

    // The side-less Alt code stands for both sides.
    assert!(is_drag_modifier_held(
      DragModifier::Alt,
      Some(key(VK_MENU, true)),
      |_| false
    ));
    assert!(!is_drag_modifier_held(
      DragModifier::Alt,
      Some(key(VK_MENU, false)),
      |key| key == VK_LMENU
    ));
  }

  #[test]
  fn unrelated_transition_falls_back_to_key_state() {
    // E.g. the injected mask key, or Ctrl of `AltGr`.
    let other = Some(key(VIRTUAL_KEY(0xE8), true));

    assert!(is_drag_modifier_held(DragModifier::Alt, other, |key| {
      key == VK_LMENU
    }));
    assert!(!is_drag_modifier_held(DragModifier::Alt, other, |_| false));

    // An Alt event says nothing about Win.
    assert!(!is_drag_modifier_held(
      DragModifier::Win,
      Some(key(VK_LMENU, true)),
      |_| false
    ));
  }

  #[test]
  fn mouse_hook_installed_only_when_needed() {
    let idle = MouseHookDemand {
      is_observing_keys: true,
      ..MouseHookDemand::default()
    };

    // Idle: no mouse hook.
    assert!(!needs_mouse_hook(idle));

    // Each reason on its own installs it.
    for demand in [
      MouseHookDemand {
        is_modifier_held: true,
        ..idle
      },
      MouseHookDemand {
        is_session_active: true,
        ..idle
      },
      MouseHookDemand {
        is_release_pending: true,
        ..idle
      },
      MouseHookDemand {
        is_observing_keys: false,
        ..idle
      },
    ] {
      assert!(needs_mouse_hook(demand), "{demand:?}");

      // Never once terminated.
      assert!(!needs_mouse_hook(MouseHookDemand {
        is_terminated: true,
        ..demand
      }));
    }
  }

  #[test]
  fn session_keeps_mouse_hook_after_modifier_release() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t0));
    let _ = tracker.on_move(&mv(170, 150, true, t0, 5));

    let demand = |tracker: &SessionTracker| MouseHookDemand {
      is_observing_keys: true,
      is_modifier_held: false,
      is_session_active: tracker.is_active(),
      is_release_pending: tracker.pending_releases().next().is_some(),
      ..MouseHookDemand::default()
    };

    // Modifier released mid-drag: the drag still needs the hook.
    assert!(needs_mouse_hook(demand(&tracker)));

    // The drag ends with the button release: the hook can go.
    let _ = tracker.on_button_up(DragButton::Left);
    assert!(!needs_mouse_hook(demand(&tracker)));
  }

  #[test]
  fn pending_release_tracked_until_swallowed() {
    let t0 = Instant::now();
    let mut tracker = SessionTracker::default();
    let _ =
      tracker.start(session_start(DragButton::Left, DragKind::Move, t0));
    assert_eq!(tracker.pending_releases().count(), 0);

    // Esc ends the session; the held button's release is still to come.
    let _ = tracker.on_move(&MoveInput {
      is_escape_down: true,
      ..mv(180, 150, true, t0, 10)
    });
    assert!(!tracker.is_active());
    assert_eq!(
      tracker.pending_releases().collect::<Vec<_>>(),
      vec![DragButton::Left]
    );

    // The release is swallowed and clears it.
    assert!(tracker.on_button_up(DragButton::Left).swallow);
    assert_eq!(tracker.pending_releases().count(), 0);
  }
}
