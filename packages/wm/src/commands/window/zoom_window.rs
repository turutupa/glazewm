use std::collections::HashSet;

use anyhow::Context;
use uuid::Uuid;

use crate::{
  commands::container::set_focused_descendant,
  models::{Container, TilingWindow, WindowContainer, Workspace, Zoom},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Zooms a tiling window: it fills its monitor, above the other windows
/// of its workspace, without leaving its place in the layout.
///
/// Focuses the window, since a zoom ends once another tiling window of
/// its workspace gets focus. Replaces any other zoom of the workspace.
pub fn zoom_window(
  window: &TilingWindow,
  maximized: bool,
  state: &mut WmState,
) -> anyhow::Result<()> {
  if window.zoom_maximized() == Some(maximized) {
    return Ok(());
  }

  let workspace = window.workspace().context("No workspace.")?;
  end_zoom(&workspace, state);

  tracing::info!(
    "Zooming window: {}",
    WindowContainer::from(window.clone())
  );

  workspace.set_zoom(Some(Zoom {
    window_id: window.id(),
    maximized,
    tiling_window_ids: tiling_window_ids(&workspace),
  }));

  let container = Container::from(window.clone());

  if state.focused_container().map(|focused| focused.id())
    != Some(window.id())
  {
    set_focused_descendant(&container, None);
    state.pending_sync.queue_focus_change();
  }

  state
    .pending_sync
    .queue_container_to_redraw(container)
    .queue_workspace_to_reorder(workspace);

  state.pending_zoom_changes.push(window.id());

  Ok(())
}

/// Ends the zoom of a workspace, which puts the zoomed window back in its
/// place in the layout. Does nothing if no window of it is zoomed.
pub fn end_zoom(workspace: &Workspace, state: &mut WmState) {
  let Some(window_id) = workspace.zoomed_window_id() else {
    return;
  };

  tracing::info!("Ending zoom on workspace: {workspace}");
  workspace.set_zoom(None);

  if let Some(window) = state.container_by_id(window_id) {
    state.pending_sync.queue_container_to_redraw(window);
  }

  state
    .pending_sync
    .queue_workspace_to_reorder(workspace.clone());

  state.pending_zoom_changes.push(window_id);
}

/// Ends the zooms that no longer apply (see `is_zoom_valid`), and all of
/// them when `window_behavior.fullscreen_as_zoom` is off.
///
/// Runs after each event and command. Only workspaces with a zoom are
/// looked at, so this is cheap when nothing is zoomed.
pub fn end_invalid_zooms(state: &mut WmState, config: &UserConfig) {
  let fullscreen_as_zoom = config.value.window_behavior.fullscreen_as_zoom;

  for workspace in state.workspaces() {
    let should_end = match workspace.borrow_zoom() {
      Some(zoom) => {
        !fullscreen_as_zoom || !is_zoom_valid(&workspace, &zoom)
      }
      None => false,
    };

    if should_end {
      end_zoom(&workspace, state);
    }
  }
}

/// Gets whether a workspace's zoom still applies.
///
/// It does while the zoomed window is a tiling window of the workspace
/// that isn't being dragged, is the most recently focused tiling window
/// of the workspace, and no tiling window joined the workspace since the
/// zoom started. Floating windows (e.g. scratchpads and dialogs) can be
/// focused without ending it.
fn is_zoom_valid(workspace: &Workspace, zoom: &Zoom) -> bool {
  let mut is_window_valid = false;

  for descendant in workspace.descendants() {
    let Some(window) = descendant.as_tiling_window() else {
      continue;
    };

    let window_id = window.id();

    // A tiling window joined the workspace since the zoom started.
    if !zoom.tiling_window_ids.contains(&window_id) {
      return false;
    }

    if window_id == zoom.window_id {
      is_window_valid = window.active_drag().is_none();
    }
  }

  is_window_valid
    && workspace
      .descendant_focus_order()
      .find(Container::is_tiling_window)
      .is_some_and(|window| window.id() == zoom.window_id)
}

/// Gets the IDs of the tiling windows of a workspace.
fn tiling_window_ids(workspace: &Workspace) -> HashSet<Uuid> {
  workspace
    .descendants()
    .filter(Container::is_tiling_window)
    .map(|window| window.id())
    .collect()
}

#[cfg(test)]
mod tests {
  use wm_common::{FloatingStateConfig, WindowState};

  use super::*;
  use crate::{
    commands::container::{attach_container, detach_container},
    models::{Monitor, NonTilingWindow},
    traits::PositionGetters,
  };

  /// Creates a workspace with three tiling windows and one floating
  /// window, where the first tiling window is focused and zoomed.
  fn zoomed_workspace(
  ) -> (Monitor, Workspace, Vec<TilingWindow>, NonTilingWindow) {
    let windows = (0..3)
      .map(|_| TilingWindow::mock().call())
      .collect::<Vec<_>>();

    let floating = NonTilingWindow::mock()
      .state(WindowState::Floating(FloatingStateConfig::default()))
      .call();

    let workspace = Workspace::mock()
      .tiling_containers(windows.iter().cloned().map(Into::into).collect())
      .non_tiling_windows(vec![floating.clone()])
      .call();

    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    set_focused_descendant(&windows[0].clone().into(), None);

    workspace.set_zoom(Some(Zoom {
      window_id: windows[0].id(),
      maximized: false,
      tiling_window_ids: tiling_window_ids(&workspace),
    }));

    (monitor, workspace, windows, floating)
  }

  fn zoom_of(workspace: &Workspace) -> Zoom {
    workspace.zoom().expect("Workspace has no zoom.")
  }

  #[test]
  fn zoom_getters_only_report_the_zoomed_window() {
    let (_monitor, workspace, windows, _floating) = zoomed_workspace();

    assert_eq!(workspace.zoomed_window_id(), Some(windows[0].id()));
    assert!(windows[0].is_zoomed());
    assert_eq!(windows[0].zoom_maximized(), Some(false));
    assert!(!windows[1].is_zoomed());
    assert_eq!(windows[1].zoom_maximized(), None);

    workspace.set_zoom(Some(Zoom {
      maximized: true,
      ..zoom_of(&workspace)
    }));
    assert_eq!(windows[0].zoom_maximized(), Some(true));

    workspace.set_zoom(None);
    assert_eq!(workspace.zoomed_window_id(), None);
    assert!(workspace.borrow_zoom().is_none());
    assert!(!windows[0].is_zoomed());
  }

  #[test]
  fn zoom_is_valid_while_its_window_is_focused() {
    let (_monitor, workspace, _windows, _floating) = zoomed_workspace();
    assert!(is_zoom_valid(&workspace, &zoom_of(&workspace)));
  }

  #[test]
  fn focusing_another_tiling_window_ends_zoom() {
    let (_monitor, workspace, windows, _floating) = zoomed_workspace();
    set_focused_descendant(&windows[1].clone().into(), None);
    assert!(!is_zoom_valid(&workspace, &zoom_of(&workspace)));
  }

  #[test]
  fn focusing_a_floating_window_keeps_zoom() {
    let (_monitor, workspace, _windows, floating) = zoomed_workspace();
    set_focused_descendant(&floating.into(), None);
    assert!(is_zoom_valid(&workspace, &zoom_of(&workspace)));
  }

  #[test]
  fn new_tiling_window_ends_zoom() {
    let (_monitor, workspace, _windows, _floating) = zoomed_workspace();

    attach_container(
      &TilingWindow::mock().call().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();

    assert!(!is_zoom_valid(&workspace, &zoom_of(&workspace)));
  }

  #[test]
  fn closing_another_window_keeps_zoom() {
    let (_monitor, workspace, windows, _floating) = zoomed_workspace();
    detach_container(windows[2].clone().into()).unwrap();
    assert!(is_zoom_valid(&workspace, &zoom_of(&workspace)));
  }

  #[test]
  fn removing_zoomed_window_ends_zoom() {
    let (_monitor, workspace, windows, _floating) = zoomed_workspace();
    detach_container(windows[0].clone().into()).unwrap();
    assert!(!is_zoom_valid(&workspace, &zoom_of(&workspace)));
  }

  #[test]
  fn zoomed_window_fills_its_monitor() {
    let (monitor, workspace, windows, _floating) = zoomed_workspace();

    assert_eq!(windows[0].display_rect().unwrap(), {
      #[cfg(target_os = "windows")]
      {
        monitor.native_properties().bounds
      }
      #[cfg(target_os = "macos")]
      {
        monitor.native_properties().working_area
      }
    });

    // Its siblings keep their places: the zoomed window still has its
    // place in the layout.
    assert_eq!(
      windows[1].display_rect().unwrap(),
      windows[1].to_rect().unwrap()
    );
    assert_ne!(
      windows[0].display_rect().unwrap(),
      windows[0].to_rect().unwrap()
    );

    workspace.set_zoom(Some(Zoom {
      maximized: true,
      ..zoom_of(&workspace)
    }));

    assert_eq!(
      windows[0].display_rect().unwrap(),
      monitor.native_properties().working_area
    );
  }

  #[test]
  fn maximized_zoom_is_over_monitor_when_working_area_is_whole_monitor() {
    let (_monitor, workspace, windows, _floating) = zoomed_workspace();

    // A zoom that isn't maximized covers the whole monitor.
    #[cfg(target_os = "windows")]
    assert!(windows[0].is_zoomed_over_monitor());
    assert!(!windows[1].is_zoomed_over_monitor());

    // A maximized zoom leaves the taskbar's part of the monitor free.
    workspace.set_zoom(Some(Zoom {
      maximized: true,
      ..zoom_of(&workspace)
    }));
    assert!(!windows[0].is_zoomed_over_monitor());

    // With an auto-hidden taskbar, the working area is the whole monitor.
    let zoom = zoom_of(&workspace);
    let window = TilingWindow::mock().call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![window.clone().into()])
      .call();
    let _monitor = Monitor::mock()
      .working_area(crate::test_utils::mock_bounds())
      .workspaces(vec![workspace.clone()])
      .call();
    workspace.set_zoom(Some(Zoom {
      window_id: window.id(),
      tiling_window_ids: tiling_window_ids(&workspace),
      ..zoom
    }));
    assert!(window.is_zoomed_over_monitor());

    workspace.set_zoom(None);
    assert!(!window.is_zoomed_over_monitor());
  }
}
