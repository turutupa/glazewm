use anyhow::Context;
use wm_common::{
  try_warn, FullscreenStateConfig, TilingDirection, WindowState,
};
use wm_platform::{LengthValue, NativeWindow, Point, Rect};

use crate::{
  commands::{
    container::{move_container_within_tree, wrap_in_split_container},
    scratchpad::remember_scratchpad_drag,
    window::{set_window_size, update_window_state},
  },
  drag_preview::{
    cancel_drag_preview, clear_invalid_drag_preview, discard_drag_preview,
    finish_drag_preview,
  },
  events::update_floating_window_position,
  models::{
    DirectionContainer, Monitor, NonTilingWindow, SplitContainer,
    TilingContainer, TilingWindow, WindowContainer,
  },
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters, WindowGetters,
  },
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
#[allow(clippy::too_many_lines)]
pub fn handle_window_moved_or_resized_end(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  clear_invalid_drag_preview(state);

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
        let placement_before = window.floating_placement();

        update_floating_window_position(
          window,
          window.native_properties().frame,
          &nearest_monitor,
          state,
        )?;
        window.set_active_drag(None);

        // A scratchpad keeps the placement it was dragged to, or stays at
        // its edge if only its free edge was dragged.
        remember_scratchpad_drag(
          &window.clone().into(),
          &placement_before,
          state,
          config,
        )?;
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
      let result = end_drag_preview(
        window,
        &active_drag.initial_position,
        state,
        config,
      );

      // Clear the drag state even if ending the preview failed.
      window.set_active_drag(None);
      if let Some(live_container) = state.container_by_id(window.id()) {
        if let Ok(live_window) = live_container.as_window_container() {
          live_window.set_active_drag(None);
        }
      }

      result?;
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

/// Max distance in pixels between each edge of the window's frame at
/// drag end and its initial frame, for the drag to count as cancelled.
const CANCELLED_DRAG_TOLERANCE_PX: i32 = 4;

/// Gets whether two rects are equal within a tolerance on every edge.
fn is_near_rect(a: &Rect, b: &Rect, tolerance: i32) -> bool {
  (a.left - b.left).abs() <= tolerance
    && (a.top - b.top).abs() <= tolerance
    && (a.right - b.right).abs() <= tolerance
    && (a.bottom - b.bottom).abs() <= tolerance
}

/// Ends the drag of a tiling window with a drag preview.
///
/// - Maximized by the OS during the drag (e.g. Aero Snap): the preview is
///   discarded and the window goes fullscreen (maximized), as without a
///   preview.
/// - Cancelled (Esc during a native title-bar drag puts the window back at
///   its initial rect): the tree is restored.
/// - Otherwise, the window is dropped at the cursor.
fn end_drag_preview(
  window: &TilingWindow,
  initial_frame: &Rect,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let is_maximized =
    window.native().is_maximized().unwrap_or_else(|err| {
      tracing::warn!("Failed to get maximized state: {err}");
      false
    });

  if is_maximized {
    discard_drag_preview(state)?;

    window.update_native_properties(|properties| {
      properties.is_maximized = true;
    });

    let window = update_window_state(
      window.clone().into(),
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: true,
        ..config
          .value
          .window_behavior
          .state_defaults
          .fullscreen
          .clone()
      }),
      state,
      config,
    )?;

    window.set_active_drag(None);

    // The window is already in the correct state.
    state.pending_sync.dequeue_container_from_redraw(window);

    return Ok(());
  }

  // Read the frame now rather than trusting the cached one.
  let frame = window
    .native()
    .frame()
    .unwrap_or_else(|_| window.native_properties().frame);

  // The preview never repositions the dragged window, so it's only back
  // at (about) its initial rect after a cancel, or when it was dropped
  // where it started, which resolves to the origin anyway (the cursor
  // is then inside the window's original rect).
  if is_near_rect(&frame, initial_frame, CANCELLED_DRAG_TOLERANCE_PX) {
    return cancel_drag_preview(state);
  }

  let cursor = state.dispatcher.cursor_position().ok();
  finish_drag_preview(cursor.as_ref(), state, &config.value.gaps)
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

  // Before anything that can return early, so the preview never
  // outlives the drag.
  if state.drag_preview_window_id() == Some(window.id()) {
    return cancel_drag_preview(state);
  }

  let Some(active_drag) = window.active_drag() else {
    return Ok(());
  };

  let frame = try_warn!(window.native().frame());
  window.update_native_properties(|properties| {
    properties.frame = frame;
  });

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
#[allow(clippy::too_many_lines)]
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
  let mouse_workspace = state
    .monitor_at_point(&mouse_pos)
    .and_then(|monitor| monitor.displayed_workspace())
    .or_else(|| moved_window.workspace())
    .context("Couldn't find workspace for window drop.")?;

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

  // Get the workspace, split containers, and other windows under the
  // dragged window.
  let containers_at_pos = state
    .containers_at_point(&mouse_workspace.clone().into(), &mouse_pos)
    .into_iter()
    .filter(|container| container.id() != moved_window.id());

  // Get the deepest direction container under the dragged window.
  let target_parent: DirectionContainer = containers_at_pos
    .filter_map(|container| container.as_direction_container().ok())
    .fold(mouse_workspace.into(), |acc, container| {
      if container.ancestors().count() > acc.ancestors().count() {
        container
      } else {
        acc
      }
    });

  // If the target parent has no other tiling children (i.e. an empty
  // workspace, or only the moved window itself), then add the window
  // directly.
  let has_other_tiling_children = target_parent
    .tiling_children()
    .any(|container| container.id() != moved_window.id());

  if !has_other_tiling_children {
    move_container_within_tree(
      &moved_window.clone().into(),
      &target_parent.clone().into(),
      0,
      state,
    )?;

    // (The pre-drag insertion target was already consumed by the
    // tiling conversion above; tiling windows don't carry one.)
    return Ok(moved_window);
  }

  let nearest_container = target_parent
    .children()
    .into_iter()
    .filter_map(|container| container.as_tiling_container().ok())
    .filter(|container| container.id() != moved_window.id())
    .try_fold(None, |acc: Option<TilingContainer>, container| match acc {
      Some(acc) => {
        let is_nearer = acc.to_rect()?.distance_to_point(&mouse_pos)
          < container.to_rect()?.distance_to_point(&mouse_pos);

        anyhow::Ok(Some(if is_nearer { acc } else { container }))
      }
      None => Ok(Some(container)),
    })?
    .context("No nearest container.")?;

  let tiling_direction = target_parent.tiling_direction();
  let drop_position =
    drop_position(&mouse_pos, &nearest_container.to_rect()?);

  let should_split = nearest_container.is_tiling_window()
    && match tiling_direction {
      TilingDirection::Horizontal => {
        drop_position == DropPosition::Top
          || drop_position == DropPosition::Bottom
      }
      TilingDirection::Vertical => {
        drop_position == DropPosition::Left
          || drop_position == DropPosition::Right
      }
    };

  if should_split {
    let split_container = SplitContainer::new(
      tiling_direction.inverse(),
      config.value.gaps.clone(),
    );

    wrap_in_split_container(
      &split_container,
      &target_parent.clone().into(),
      &[nearest_container],
    )?;

    let target_index = match drop_position {
      DropPosition::Top | DropPosition::Left => 0,
      _ => 1,
    };

    move_container_within_tree(
      &moved_window.clone().into(),
      &split_container.into(),
      target_index,
      state,
    )?;
  } else {
    let target_index = match drop_position {
      DropPosition::Top | DropPosition::Left => nearest_container.index(),
      _ => nearest_container.index() + 1,
    };

    move_container_within_tree(
      &moved_window.clone().into(),
      &target_parent.clone().into(),
      target_index,
      state,
    )?;
  }

  state.pending_sync.queue_container_to_redraw(target_parent);

  Ok(moved_window)
}

/// Represents where the window was dropped over another.
#[derive(Debug, Clone, PartialEq)]
enum DropPosition {
  Top,
  Bottom,
  Left,
  Right,
}

/// Gets the drop position for a window based on the mouse position.
///
/// This approach divides the window rect into an "X", creating four
/// triangular quadrants, to determine which side the cursor is closest to.
fn drop_position(mouse_pos: &Point, rect: &Rect) -> DropPosition {
  let delta_x = mouse_pos.x - rect.center_point().x;
  let delta_y = mouse_pos.y - rect.center_point().y;

  if delta_x.abs() > delta_y.abs() {
    // Window is in the left or right triangle.
    if delta_x > 0 {
      DropPosition::Right
    } else {
      DropPosition::Left
    }
  } else {
    // Window is in the top or bottom triangle.
    if delta_y > 0 {
      DropPosition::Bottom
    } else {
      DropPosition::Top
    }
  }
}
