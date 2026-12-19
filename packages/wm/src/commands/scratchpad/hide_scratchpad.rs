#[cfg(target_os = "windows")]
use std::time::Duration;

use anyhow::Context;
use tracing::{info, warn};
#[cfg(target_os = "windows")]
use wm_common::HideMethod;
use wm_common::{DisplayState, WindowState};
#[cfg(target_os = "windows")]
use wm_platform::{NativeWindow, NativeWindowWindowsExt};

use super::{has_scratchpad_focus, shown_panel_edge};
#[cfg(target_os = "windows")]
use crate::animations::{
  drawer_hidden_frame, move_animation_steps, AnimationKind, SlideSide,
};
use crate::{
  animations::drawer_side,
  commands::{
    container::{detach_container, set_focused_descendant},
    window::update_window_state,
    workspace::deactivate_workspace,
  },
  models::{
    Container, Monitor, NonTilingWindow, WindowContainer, Workspace,
  },
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Hides a shown scratchpad window.
///
/// The window is made floating (if it isn't already), hidden with the
/// configured hide method, and detached from the container tree until
/// it's shown again. Focus moves to the next window on its workspace.
pub fn hide_scratchpad(
  window: WindowContainer,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let window_id = window.id();

  // Hidden windows are kept floating, so that they can be detached
  // without changing the layout of their workspace later.
  let window = if matches!(window.state(), WindowState::Floating(_)) {
    window
  } else {
    let floating =
      config.value.window_behavior.state_defaults.floating.clone();
    update_window_state(
      window,
      WindowState::Floating(floating),
      state,
      config,
    )?
  };

  info!("Hiding scratchpad window: {window}");

  let WindowContainer::NonTilingWindow(window) = window else {
    anyhow::bail!("Scratchpad window is not floating.");
  };

  let workspace = window.workspace().context("No workspace.")?;

  // A full-edge panel slides out to its edge like a drawer, if enabled.
  // LINT: `drawer_side` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  let drawer_side = state
    .scratchpads
    .by_window_id(window_id)
    .and_then(|entry| shown_panel_edge(entry, state, config))
    .and_then(drawer_side);

  // Get the container to focus once the window is removed. This is `None`
  // if the window isn't focused, e.g. when it hides because another
  // window got focus, which then keeps it.
  let focus_target = focus_target_after_hide(&window, &workspace, state);

  #[cfg(target_os = "windows")]
  {
    state
      .animations
      .cancel(window.native().id(), AnimationKind::Move);
    state
      .animations
      .cancel(window.native().id(), AnimationKind::Focus);
  }

  #[cfg(target_os = "windows")]
  let is_sliding_out = drawer_side
    .is_some_and(|side| slide_out_drawer(&window, side, state, config));

  #[cfg(not(target_os = "windows"))]
  let is_sliding_out = false;

  if !is_sliding_out {
    hide_native_window(&window, workspace.monitor(), state, config);
  }

  detach_container(window.clone().into())?;
  window.set_display_state(DisplayState::Hidden);
  window.set_active_drag(None);

  // No `WindowUnmanaged` event is emitted: the window is still managed
  // while hidden, and the watcher has to keep it to restore it if the WM
  // crashes. IPC clients see it leave the tree on their next query.

  if let Some(focus_target) = focus_target {
    set_focused_descendant(&focus_target, None);
    state.pending_sync.queue_focus_change();

    // Hiding the window makes the OS move focus elsewhere, which should
    // not override the WM's focus target.
    state.unmanaged_or_minimized_timestamp =
      Some(std::time::Instant::now());
  }

  state.scratchpads.stash(window_id, window);

  // A scratchpad can be hidden on a workspace that isn't displayed (when
  // it hides on focus loss), which is then left empty.
  if !workspace.config().keep_alive
    && !workspace.has_children()
    && !workspace.is_displayed()
  {
    deactivate_workspace(workspace, state)?;
  }

  Ok(())
}

/// Gets the container to focus after hiding a focused scratchpad window.
///
/// This is the container that had focus before the scratchpad was shown,
/// if it's still on the scratchpad's workspace. Otherwise, it's the most
/// recently focused window on that workspace (of any state, unlike when a
/// window closes), or the workspace itself.
///
/// Returns `None` if neither the scratchpad window nor one of its dialogs
/// is focused.
fn focus_target_after_hide(
  window: &NonTilingWindow,
  workspace: &Workspace,
  state: &WmState,
) -> Option<Container> {
  let has_focus = state
    .scratchpads
    .by_window_id(window.id())
    .is_some_and(|entry| has_scratchpad_focus(entry, state));

  if !has_focus {
    return None;
  }

  let prev_focus = state
    .scratchpads
    .by_window_id(window.id())
    .and_then(|entry| entry.prev_focus_id)
    .and_then(|id| state.container_by_id(id))
    .filter(|container| {
      container.id() != window.id()
        && container
          .workspace()
          .is_some_and(|other| other.id() == workspace.id())
        && !is_minimized(container)
    });

  if prev_focus.is_some() {
    return prev_focus;
  }

  workspace
    .descendant_focus_order()
    .filter(|descendant| descendant.id() != window.id())
    .find(|descendant| {
      descendant.as_window_container().is_ok() && !is_minimized(descendant)
    })
    .or_else(|| Some(workspace.clone().into()))
}

/// Whether the container is a minimized window.
fn is_minimized(container: &Container) -> bool {
  container
    .as_window_container()
    .is_ok_and(|window| window.state() == WindowState::Minimized)
}

/// Hides the native window where it is, with the given hide method:
/// cloaked (and taken off the taskbar unless `show_all_in_taskbar`) or
/// hidden. Does nothing for `HideMethod::PlaceInCorner`, which moves it
/// instead. Failures are logged, since the window might already be gone.
#[cfg(target_os = "windows")]
fn hide_native_in_place(
  native: &NativeWindow,
  hide_method: &HideMethod,
  show_all_in_taskbar: bool,
) {
  let result = match hide_method {
    HideMethod::Cloak => native.set_cloaked(true).and_then(|()| {
      if show_all_in_taskbar {
        Ok(())
      } else {
        native.set_taskbar_visibility(false)
      }
    }),
    HideMethod::Hide => native.hide(),
    HideMethod::PlaceInCorner => Ok(()),
  };

  if let Err(err) = result {
    warn!("Failed to hide scratchpad window: {err}");
  }
}

/// Starts sliding a shown full-edge panel out to its edge like a drawer
/// (`animations.scratchpad_slide`), hiding it once it's off its monitor.
///
/// The slide starts where the window is, so a panel hidden while still
/// sliding in turns around. Showing it again during the slide cancels
/// it, and it slides back in from where it is (see `drawer_start`).
///
/// Returns `false` without starting anything if the slide is off, the
/// hide method is `PlaceInCorner` (which moves hidden windows itself), or
/// the window isn't shown; the caller then hides it right away.
#[cfg(target_os = "windows")]
fn slide_out_drawer(
  window: &NonTilingWindow,
  side: SlideSide,
  state: &mut WmState,
  config: &UserConfig,
) -> bool {
  let slide_config = &config.value.animations.scratchpad_slide;
  let hide_method = config.value.general.hide_method.clone();

  if !slide_config.enabled
    || hide_method == HideMethod::PlaceInCorner
    || window.display_state() != DisplayState::Shown
  {
    return false;
  }

  // Same coordinate space as the frames `platform_sync` animates, which
  // include shadow borders.
  let Ok(current) = window.native().frame_with_shadows() else {
    return false;
  };

  let Ok(shown) = window.to_rect().and_then(|rect| {
    Ok(rect.apply_delta(&window.total_border_delta()?, None))
  }) else {
    return false;
  };

  let native = window.native().clone();
  let mut steps = move_animation_steps(
    native.clone(),
    current,
    drawer_hidden_frame(&shown, side),
    false,
    Duration::ZERO,
    false,
  );

  // Once off its edge, it's hidden there. A cancelled slide isn't hidden:
  // it's cancelled by the window being shown (or hidden) again.
  let mut move_to_end = steps.finish;
  let show_all_in_taskbar = config.value.general.show_all_in_taskbar;
  steps.finish = Box::new(move || {
    move_to_end();
    hide_native_in_place(&native, &hide_method, show_all_in_taskbar);
  });

  state.animations.start(
    window.native().id(),
    AnimationKind::Move,
    Duration::from_millis(u64::from(slide_config.duration_ms)),
    slide_config.easing,
    steps,
  );

  true
}

/// Hides a scratchpad window that was hidden in the previous session and
/// is restored hidden (see `restore_session`), without an animation.
///
/// The window isn't in the container tree. It's hidden where it is, with
/// the configured hide method (in the corner of its nearest monitor for
/// `HideMethod::PlaceInCorner`).
pub fn hide_restored_scratchpad(
  window: &NonTilingWindow,
  state: &WmState,
  config: &UserConfig,
) {
  let monitor = state.nearest_monitor(&window.native());
  hide_native_window(window, monitor, state, config);
}

/// Hides the native window with the configured hide method, where the
/// `HideMethod::PlaceInCorner` method uses a corner of `monitor`. Failures
/// are logged, since the window might already be gone.
fn hide_native_window(
  window: &NonTilingWindow,
  monitor: Option<Monitor>,
  state: &WmState,
  // LINT: `config` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  config: &UserConfig,
) {
  // On macOS, `HideMethod::PlaceInCorner` is the only hide method.
  #[cfg(target_os = "windows")]
  {
    let hide_method = &config.value.general.hide_method;

    hide_native_in_place(
      &window.native(),
      hide_method,
      config.value.general.show_all_in_taskbar,
    );

    if *hide_method != HideMethod::PlaceInCorner {
      return;
    }
  }

  let Some((monitor, hide_corner)) = monitor.and_then(|monitor| {
    state
      .monitors_by_hide_corner()
      .into_iter()
      .find(|(other, _)| other.id() == monitor.id())
  }) else {
    warn!("No monitor to hide scratchpad window on.");
    return;
  };

  let hidden_frame = hide_corner.hidden_frame(
    &monitor.native_properties().working_area,
    &window.native_properties().frame,
  );

  if let Err(err) = window.native().set_frame(&hidden_frame) {
    warn!("Failed to hide scratchpad window: {err}");
  }
}
