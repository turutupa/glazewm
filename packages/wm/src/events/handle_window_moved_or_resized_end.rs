use anyhow::Context;
use wm_common::{try_warn, FullscreenStateConfig, WindowState};
use wm_platform::{LengthValue, NativeWindow};

use crate::{
  commands::{
    scratchpad::remember_scratchpad_placement,
    window::{set_window_size, update_window_state},
  },
  drag_preview::{
    cancel_drag_preview, drop_dragged_window, finish_drag_preview,
  },
  events::update_floating_window_position,
  models::{Monitor, NonTilingWindow, WindowContainer},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Gets whether a dragged floating window should become fullscreen where
/// it was dropped (i.e. it covers the workspace of the nearest monitor).
///
/// Dragging a scratchpad to cover the workspace doesn't make it
/// fullscreen, since that would turn it back into a normal window.
fn should_fullscreen_on_drop(
  window: &NonTilingWindow,
  nearest_monitor: &Monitor,
  state: &WmState,
) -> anyhow::Result<bool> {
  if state.scratchpads.by_window_id(window.id()).is_some() {
    return Ok(false);
  }

  window.should_fullscreen(
    &nearest_monitor
      .displayed_workspace()
      .context("No workspace.")?,
  )
}

/// Handles the event for when a window is finished being moved or resized
/// by the user (e.g. via the window's drag handles).
///
/// This resizes the window if it's a tiling window and attach a dragged
/// floating window.
///
/// TODO: Move this to a better location - maybe a new `active_drag_ext`
/// mod.
pub fn handle_window_moved_or_resized_end(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(active_drag) = window.active_drag() else {
    return Ok(());
  };

  match &window {
    WindowContainer::NonTilingWindow(window) => {
      let is_maximized = try_warn!(window.native().is_maximized());

      window.update_native_properties(|properties| {
        properties.is_maximized = is_maximized;
      });

      let nearest_monitor = state
        .nearest_monitor(&window.native())
        .context("Failed to get workspace of nearest monitor.")?;

      let should_fullscreen =
        should_fullscreen_on_drop(window, &nearest_monitor, state)?;

      if is_maximized || should_fullscreen {
        let fullscreen_state = if let WindowState::Fullscreen(
          fullscreen_state,
        ) = window.state()
        {
          fullscreen_state
        } else {
          config
            .value
            .window_behavior
            .state_defaults
            .fullscreen
            .clone()
        };

        let window = update_window_state(
          window.clone().into(),
          WindowState::Fullscreen(FullscreenStateConfig {
            maximized: is_maximized,
            ..fullscreen_state
          }),
          state,
          config,
        )?;

        window.set_active_drag(None);

        if is_maximized {
          // Dequeue the window from redraw if it's maximized, since the
          // window is already in the correct state.
          state
            .pending_sync
            .dequeue_container_from_redraw(window.clone());
        } else {
          // Force a redraw to snap the window to the monitor edges.
          // TODO: Skip redraw if it's already matches fullscreen frame.
          state.pending_sync.queue_container_to_redraw(window.clone());
        }

        return Ok(());
      }

      if active_drag.is_from_floating {
        update_floating_window_position(
          window,
          window.native_properties().frame,
          &nearest_monitor,
          state,
        )?;
        window.set_active_drag(None);

        // A scratchpad keeps the placement it was dragged to.
        remember_scratchpad_placement(&window.clone().into(), state)?;
      } else {
        // Window is a temporary floating window that should be
        // reverted back to tiling.
        let result = drop_as_tiling_window(window, state, config);

        // Always clear the drag state, even when the drop fails —
        // leaving `active_drag` set on error makes every subsequent
        // event re-enter drag handling and error again. The conversion
        // may have replaced the container instance, so clear it on
        // whichever container now represents the window.
        window.set_active_drag(None);
        if let Some(live_container) = state.container_by_id(window.id()) {
          if let Ok(live_window) = live_container.as_window_container() {
            live_window.set_active_drag(None);
          }
        }

        result?;
      }
    }
    WindowContainer::TilingWindow(window)
      if state.drag_preview_window_id() == Some(window.id()) =>
    {
      // On Windows, Esc during a native title-bar drag puts the window
      // back at its initial rect before the drag ends; treat that as a
      // cancel. (The preview never repositions the dragged window, so it
      // can't be at that rect for any other reason than ending up
      // exactly where it started, which is the origin anyway.)
      if window.native_properties().frame == active_drag.initial_position {
        cancel_drag_preview(state)?;
      } else {
        let cursor = state.dispatcher.cursor_position().ok();
        finish_drag_preview(cursor.as_ref(), state, &config.value.gaps)?;
      }

      window.set_active_drag(None);
    }
    WindowContainer::TilingWindow(window) => {
      tracing::info!(
        "Tiling window move/resize ended: {}",
        window.as_window_container()?
      );

      let frame = window.native_properties().frame;

      // Update the window's size based on the new frame position. This
      // means we use the actual window dimensions as the source of truth.
      set_window_size(
        window.clone().into(),
        Some(LengthValue::from_px(frame.width())),
        Some(LengthValue::from_px(frame.height())),
        state,
      )?;

      window.set_active_drag(None);

      // Force a redraw of the window to snap it back to its original
      // position. This is necessary when:
      // - The window is the only tiling window in the workspace.
      // - The window is not past the movement threshold for transitioning
      //   to floating while being dragged.
      // - Resizing in a direction that doesn't change the window's tiling
      //   size.
      state.pending_sync.queue_container_to_redraw(window.clone());
    }
  }

  Ok(())
}

/// Handles the end of a drag that was cancelled (e.g. Esc during a
/// grab-and-move drag): the window goes back to where it was.
///
/// - With a drag preview, the tree is restored exactly.
/// - A tiling window that was made temporarily floating goes back to its
///   remembered tiling position, regardless of the cursor.
/// - Other drags end as usual (the window was already moved back to its
///   initial rect).
pub fn handle_window_drag_cancelled(
  native_window: &NativeWindow,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(window) = state.window_from_native(native_window) else {
    return Ok(());
  };

  if state.is_paused {
    return Ok(());
  }

  let Some(active_drag) = window.active_drag() else {
    return Ok(());
  };

  let frame = try_warn!(window.native().frame());
  window.update_native_properties(|properties| {
    properties.frame = frame;
  });

  if state.drag_preview_window_id() == Some(window.id()) {
    cancel_drag_preview(state)?;
    window.set_active_drag(None);
    return Ok(());
  }

  if let WindowContainer::NonTilingWindow(non_tiling) = &window {
    let is_temporary_floating = !active_drag.is_from_floating
      && matches!(non_tiling.state(), WindowState::Floating(_));

    if is_temporary_floating {
      tracing::info!("Tiling window drag cancelled: {window}");

      let window = update_window_state(
        window.clone(),
        WindowState::Tiling,
        state,
        config,
      );

      // Clear the drag state on whichever container now represents the
      // window, even if the conversion failed.
      non_tiling.set_active_drag(None);
      if let Ok(window) = &window {
        window.set_active_drag(None);
      }

      return window.map(|_| ());
    }
  }

  handle_window_moved_or_resized_end(&window, state, config)
}

/// Handles transition from temporary floating window to tiling window on
/// drag end.
fn drop_as_tiling_window(
  moved_window: &NonTilingWindow,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  tracing::info!(
    "Tiling window drag ended: {}",
    moved_window.as_window_container()?
  );

  let mouse_pos = state.dispatcher.cursor_position()?;

  // Convert the window back to tiling BEFORE resolving drop targets.
  // `update_window_state` re-inserts the window at its remembered
  // tiling position and can flatten redundant split containers —
  // mutating the tree. Containers captured before this call can end up
  // detached, which fails the drop move with "No common ancestor" and
  // can orphan windows into detached subtrees (observed 2026-07-12 via
  // grab-and-move; reachable from native title-bar drags too).
  let moved_window = update_window_state(
    moved_window.clone().into(),
    WindowState::Tiling,
    state,
    config,
  )?;

  let tiling_window = moved_window
    .as_tiling_window()
    .context("Window is not tiling after conversion.")?;

  // Same drop target computation as the live drag preview. Targets are
  // resolved by ID after the window is taken out again, so they always
  // refer to the current tree.
  drop_dragged_window(tiling_window, &mouse_pos, state, config)?;

  Ok(moved_window)
}
