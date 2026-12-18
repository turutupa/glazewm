use std::time::Instant;

use tracing::{info, warn};
use uuid::Uuid;
use wm_platform::NativeWindow;

use super::{hide_scratchpad, release_scratchpad, show_scratchpad};
use crate::{
  models::WindowContainer,
  scratchpads::ScratchpadEntry,
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Hides shown scratchpads with `hide_on_focus_loss` that are no longer
/// focused.
///
/// Called after each command and event, so that it reacts to focus
/// changes made by the WM as well as by the user.
///
/// A scratchpad stays shown while one of its own dialogs (e.g. a file
/// picker) is focused, since hiding it would leave the dialog behind.
///
/// # Platform-specific
///
/// - **macOS**: Dialogs aren't recognized, since macOS has no owner
///   windows. Most macOS dialogs are sheets, which aren't separate
///   windows.
pub fn hide_unfocused_scratchpads(
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  // Only the config is checked first, so that nothing else is looked up
  // while no such scratchpad is shown, which is most of the time.
  let hides_on_focus_loss = |entry: &&ScratchpadEntry| {
    !entry.is_stashed()
      && entry
        .name
        .as_deref()
        .and_then(|name| config.scratchpad_config(name))
        .is_some_and(|scratchpad| scratchpad.hide_on_focus_loss)
  };

  if !state
    .scratchpads
    .entries()
    .iter()
    .any(|entry| hides_on_focus_loss(&entry))
  {
    return Ok(());
  }

  let focused = FocusedWindow::of(state);

  let windows_to_hide = state
    .scratchpads
    .entries()
    .iter()
    .filter(hides_on_focus_loss)
    .filter(|entry| !focused.holds_focus_of(entry))
    .filter_map(|entry| state.container_by_id(entry.window_id))
    .filter_map(|container| container.as_window_container().ok())
    .collect::<Vec<_>>();

  for window in windows_to_hide {
    hide_scratchpad(window, state, config)?;
  }

  Ok(())
}

/// Updates scratchpads after the config is reloaded.
///
/// Placements the user gave scratchpads are forgotten, so that changes
/// to the config take effect. Windows of named scratchpads that were
/// removed from the config become normal windows: a hidden one is shown
/// on the focused workspace, since nothing could show it anymore.
pub fn update_scratchpads_on_reload(
  state: &mut WmState,
  config: &mut UserConfig,
) {
  state.scratchpads.forget_all_placements();

  let removed = state
    .scratchpads
    .entries()
    .iter()
    .filter(|entry| {
      entry
        .name
        .as_deref()
        .is_some_and(|name| config.scratchpad_config(name).is_none())
    })
    .map(|entry| (entry.window_id, entry.is_stashed()))
    .collect::<Vec<_>>();

  for (window_id, is_stashed) in removed {
    // The rest of the reload still has to run, so a window that can't be
    // shown is only logged. It's restored when the WM exits.
    if is_stashed {
      if let Err(err) = show_scratchpad(window_id, state, config) {
        warn!("Failed to show removed scratchpad window: {err}");
        continue;
      }
    }

    release_scratchpad(window_id, state, config);
  }
}

/// Whether the window is a dialog of the scratchpad window, i.e. owned by
/// it.
///
/// # Platform-specific
///
/// - **macOS**: Always `false`.
pub fn is_dialog_of(
  window: &NativeWindow,
  scratchpad: &NativeWindow,
) -> bool {
  #[cfg(target_os = "windows")]
  {
    use wm_platform::NativeWindowWindowsExt;

    window.is_owned_by(scratchpad)
  }
  #[cfg(not(target_os = "windows"))]
  {
    let _ = (window, scratchpad);
    false
  }
}

/// Whether a shown scratchpad window, or one of its dialogs, has focus.
pub fn has_scratchpad_focus(
  entry: &ScratchpadEntry,
  state: &WmState,
) -> bool {
  !entry.is_stashed() && FocusedWindow::of(state).holds_focus_of(entry)
}

/// Whether any shown scratchpad window, or one of its dialogs, has focus.
///
/// Focus doesn't follow the cursor away from it then (see
/// `handle_mouse_move`), so that reaching for its edges to resize it, or
/// a nudge of the mouse right after it's shown, doesn't move focus to the
/// window under the cursor (which would hide a scratchpad with
/// `hide_on_focus_loss`). Clicking another window still focuses it.
///
/// Runs on every mouse move, so the focused window is only looked up when
/// a scratchpad is shown, and only once.
pub fn scratchpad_has_focus(state: &WmState) -> bool {
  let mut shown = state
    .scratchpads
    .entries()
    .iter()
    .filter(|entry| !entry.is_stashed())
    .peekable();

  if shown.peek().is_none() {
    return false;
  }

  let focused = FocusedWindow::of(state);
  shown.any(|entry| focused.holds_focus_of(entry))
}

/// The focused container, as the scratchpad hooks compare it against
/// scratchpads.
struct FocusedWindow {
  /// ID of the focused container, if any.
  id: Option<Uuid>,

  /// Native window of the focused container, if it's a window.
  native: Option<NativeWindow>,
}

impl FocusedWindow {
  /// Gets the focused container of the state.
  fn of(state: &WmState) -> Self {
    let focused = state.focused_container();

    Self {
      id: focused.as_ref().map(CommonGetters::id),
      native: focused
        .and_then(|focused| focused.as_window_container().ok())
        .map(|window| window.native().clone()),
    }
  }

  /// Whether the scratchpad holds focus (see `holds_focus`).
  ///
  /// Asks the OS for dialogs only if the scratchpad itself isn't focused.
  fn holds_focus_of(&self, entry: &ScratchpadEntry) -> bool {
    holds_focus(entry, self.id, |scratchpad| {
      self
        .native
        .as_ref()
        .is_some_and(|native| is_dialog_of(native, scratchpad))
    })
  }
}

/// Whether the scratchpad holds focus: it's shown, and either it or a
/// window for which `is_dialog` returns `true` (given the scratchpad's
/// native window) has focus.
fn holds_focus(
  entry: &ScratchpadEntry,
  focused_id: Option<Uuid>,
  is_dialog: impl Fn(&NativeWindow) -> bool,
) -> bool {
  !entry.is_stashed()
    && (focused_id == Some(entry.window_id) || is_dialog(&entry.native))
}

/// Makes a new window the scratchpad that was launched for it, if it
/// matches a scratchpad whose `launch` command recently ran. The caller
/// shows it with `show_scratchpad` afterwards.
///
/// Only windows appearing after a launch become scratchpads this way, so
/// that opening a matching window normally doesn't turn it into one. This
/// is checked both when the window is managed and when its title changes,
/// since apps like terminals often set their title after opening.
///
/// Returns whether the window became a scratchpad.
pub fn claim_launched_scratchpad(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> bool {
  // Nothing to claim; this runs on every title change, so skip the rest.
  if !state.scratchpads.has_launches() {
    return false;
  }

  // A released window can still match (e.g. when its title changes), but
  // it's no longer the user's scratchpad.
  if state.scratchpads.by_window_id(window.id()).is_some()
    || state.scratchpads.is_released(window.id())
  {
    return false;
  }

  let pending_launches =
    state.scratchpads.pending_launches(Instant::now());

  let launched_name = pending_launches.into_iter().find(|name| {
    state.scratchpads.by_name(name).is_none()
      && config.scratchpad_config(name).is_some_and(|scratchpad| {
        UserConfig::window_matches(window, &scratchpad.match_window)
      })
  });

  let Some(name) = launched_name else {
    return false;
  };

  info!("Launched window became scratchpad '{name}': {window}");

  state.scratchpads.insert(ScratchpadEntry::new(
    Some(name),
    window.id(),
    window.native().clone(),
  ));

  true
}

#[cfg(test)]
mod tests {
  use uuid::Uuid;
  use wm_platform::NativeWindow;

  use super::holds_focus;
  use crate::{models::NonTilingWindow, scratchpads::ScratchpadEntry};

  /// Creates a shown scratchpad entry.
  fn shown() -> ScratchpadEntry {
    ScratchpadEntry::new(None, Uuid::new_v4(), NativeWindow::mock())
  }

  #[test]
  fn shown_focused_scratchpad_holds_focus() {
    let entry = shown();
    assert!(holds_focus(&entry, Some(entry.window_id), |_| false));
  }

  #[test]
  fn focused_scratchpad_skips_dialog_check() {
    let entry = shown();
    assert!(holds_focus(&entry, Some(entry.window_id), |_| {
      panic!("Dialogs are checked although the scratchpad is focused.")
    }));
  }

  #[test]
  fn focused_dialog_holds_focus_for_its_scratchpad() {
    let entry = shown();
    assert!(holds_focus(&entry, Some(Uuid::new_v4()), |_| true));
  }

  #[test]
  fn other_focused_window_does_not() {
    let entry = shown();
    assert!(!holds_focus(&entry, Some(Uuid::new_v4()), |_| false));
  }

  #[test]
  fn nothing_focused_does_not() {
    let entry = shown();
    assert!(!holds_focus(&entry, None, |_| false));
  }

  #[test]
  fn hidden_scratchpad_never_holds_focus() {
    let mut entry = shown();
    entry.stashed = Some(NonTilingWindow::mock().call());

    assert!(!holds_focus(&entry, Some(entry.window_id), |_| true));
  }
}
