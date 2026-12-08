use std::collections::HashSet;

use tracing::info;
use uuid::Uuid;
use wm_common::WmEvent;

use super::move_workspace_to_monitor;
use crate::{
  commands::{
    container::set_focused_descendant,
    workspace::{activate_workspace, deactivate_workspace},
  },
  models::{Container, DisconnectedMonitor, Monitor, Workspace},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Workspaces to restore onto a reconnected monitor.
#[derive(Debug, PartialEq, Eq)]
pub struct WorkspaceRestorePlan {
  /// Names of the workspaces to move back to the monitor, in recorded
  /// focus order.
  pub workspace_names: Vec<String>,

  /// Name of the workspace to display on the monitor.
  pub displayed_name: Option<String>,
}

/// Decides which recorded workspaces to restore onto a reconnected
/// monitor, and which of them to display.
///
/// Workspaces bound via `bind_to_monitor` to another connected monitor
/// are skipped, so the config binding always wins over the record.
/// Bindings to a monitor index that isn't connected can't be honored, so
/// they don't prevent a restore. The displayed workspace is the first
/// restorable workspace in the recorded focus order.
pub fn plan_workspace_restore(
  recorded_names: &[String],
  monitor_index: usize,
  monitor_count: usize,
  bound_monitor_index: impl Fn(&str) -> Option<usize>,
) -> WorkspaceRestorePlan {
  let workspace_names = recorded_names
    .iter()
    .filter(|name| {
      bound_monitor_index(name).is_none_or(|bound_index| {
        bound_index == monitor_index || bound_index >= monitor_count
      })
    })
    .cloned()
    .collect::<Vec<_>>();

  let displayed_name = workspace_names.first().cloned();

  WorkspaceRestorePlan {
    workspace_names,
    displayed_name,
  }
}

/// Restores the workspaces, the displayed workspace and the floating
/// window placements of a reconnected monitor from its disconnection
/// record.
///
/// Must run after the workspaces bound to the monitor have been moved to
/// it. Doesn't change which monitor has focus.
///
/// Returns the IDs of the windows whose floating placement was restored.
pub fn restore_disconnected_monitor(
  monitor: &Monitor,
  record: &DisconnectedMonitor,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<Vec<Uuid>> {
  let plan = plan_workspace_restore(
    &record.workspace_names,
    monitor.index(),
    state.monitors().len(),
    |name| bound_monitor_index(name, config),
  );

  info!(
    "Restoring workspaces {:?} to monitor '{}'.",
    plan.workspace_names, record.identity.device_name
  );

  let existing_workspace_ids = state
    .workspaces()
    .iter()
    .map(CommonGetters::id)
    .collect::<HashSet<_>>();

  for name in &plan.workspace_names {
    if let Some(workspace) = state.workspace_by_name(name) {
      if !is_on_monitor(&workspace, monitor) {
        move_workspace_to_monitor(&workspace, monitor, state, config)?;
      }

      continue;
    }

    // Empty workspaces are destroyed on disconnect. Only the displayed
    // one is re-activated, so the monitor shows what it showed before.
    let is_inactive_config = config
      .inactive_workspace_configs(&state.workspaces())
      .iter()
      .any(|workspace_config| workspace_config.name == *name);

    if plan.displayed_name.as_ref() == Some(name) && is_inactive_config {
      activate_workspace(
        Some(name),
        Some(monitor.clone()),
        state,
        config,
      )?;
    }
  }

  let restored_window_ids =
    restore_floating_placements(monitor, record, state);

  remove_backfill_workspaces(monitor, &existing_workspace_ids, state)?;

  if let Some(name) = &plan.displayed_name {
    display_workspace(monitor, name, state)?;
  }

  state.emit_event(WmEvent::MonitorUpdated {
    updated_monitor: monitor.to_dto()?,
  });

  Ok(restored_window_ids)
}

/// Gets the index of the monitor that a workspace is bound to in the
/// user config.
fn bound_monitor_index(
  workspace_name: &str,
  config: &UserConfig,
) -> Option<usize> {
  config
    .value
    .workspaces
    .iter()
    .find(|workspace_config| workspace_config.name == workspace_name)
    .and_then(|workspace_config| workspace_config.bind_to_monitor)
    .and_then(|index| usize::try_from(index).ok())
}

/// Whether the workspace is a child of the given monitor.
fn is_on_monitor(workspace: &Workspace, monitor: &Monitor) -> bool {
  workspace
    .monitor()
    .is_some_and(|parent| parent.id() == monitor.id())
}

/// Puts the windows on the monitor's workspaces back at their recorded
/// floating placements, scaled to the monitor's current working area.
///
/// Returns the IDs of the windows whose floating placement was restored.
fn restore_floating_placements(
  monitor: &Monitor,
  record: &DisconnectedMonitor,
  state: &mut WmState,
) -> Vec<Uuid> {
  let working_area = monitor.native_properties().working_area;
  let mut restored_window_ids = Vec::new();

  for workspace in monitor.workspaces() {
    let windows = workspace
      .descendants()
      .filter_map(|descendant| descendant.as_window_container().ok())
      .collect::<Vec<_>>();

    for window in windows {
      if let Some(placement) = record.floating_placements.get(&window.id())
      {
        window
          .set_floating_placement(placement.to_absolute(&working_area));
        restored_window_ids.push(window.id());
      }
    }

    state.pending_sync.queue_container_to_redraw(workspace);
  }

  restored_window_ids
}

/// Removes empty workspaces that were activated during the restore to
/// backfill monitors whose workspaces were moved away, if they're no
/// longer needed.
///
/// Only workspaces that didn't exist before the restore are considered.
/// Displayed workspaces (which includes the focused one) are kept, so no
/// monitor is left without a displayed workspace.
fn remove_backfill_workspaces(
  monitor: &Monitor,
  existing_workspace_ids: &HashSet<Uuid>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let workspaces_to_remove = state
    .workspaces()
    .into_iter()
    .filter(|workspace| {
      !existing_workspace_ids.contains(&workspace.id())
        && !is_on_monitor(workspace, monitor)
        && !workspace.has_children()
        && !workspace.config().keep_alive
        && !workspace.is_displayed()
        && workspace
          .monitor()
          .is_some_and(|parent| parent.child_count() > 1)
    })
    .collect::<Vec<_>>();

  for workspace in workspaces_to_remove {
    deactivate_workspace(workspace, state)?;
  }

  Ok(())
}

/// Displays the given workspace on the monitor without changing which
/// monitor has focus.
///
/// Skipped if the monitor holds the focused workspace and it's a
/// different one, since switching away from it would move focus.
fn display_workspace(
  monitor: &Monitor,
  workspace_name: &str,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let Some(workspace) = state
    .workspace_by_name(workspace_name)
    .filter(|workspace| is_on_monitor(workspace, monitor))
  else {
    return Ok(());
  };

  let Some(displayed_workspace) = monitor.displayed_workspace() else {
    return Ok(());
  };

  if displayed_workspace.id() == workspace.id() {
    return Ok(());
  }

  let has_other_focused_workspace = state
    .focused_container()
    .and_then(|focused| focused.workspace())
    .is_some_and(|focused| is_on_monitor(&focused, monitor));

  if has_other_focused_workspace {
    info!(
      "Not displaying restored workspace {workspace}, since the monitor \
       holds the focused workspace."
    );
    return Ok(());
  }

  // Shift the workspace to the front of the monitor's focus order only.
  // Using the workspace itself as the end ancestor leaves the root's
  // focus order (i.e. which monitor has focus) untouched.
  let workspace_container: Container = workspace.clone().into();
  set_focused_descendant(&workspace_container, Some(&workspace_container));

  state
    .pending_sync
    .queue_container_to_redraw(displayed_workspace.clone())
    .queue_container_to_redraw(workspace.clone());

  state.emit_event(WmEvent::WorkspaceUpdated {
    updated_workspace: displayed_workspace.to_dto()?,
  });

  state.emit_event(WmEvent::WorkspaceUpdated {
    updated_workspace: workspace.to_dto()?,
  });

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Converts string slices to owned workspace names.
  fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(ToString::to_string).collect()
  }

  #[test]
  fn restores_all_unbound_workspaces_in_focus_order() {
    let plan =
      plan_workspace_restore(&names(&["3", "1", "2"]), 1, 2, |_| None);

    assert_eq!(
      plan,
      WorkspaceRestorePlan {
        workspace_names: names(&["3", "1", "2"]),
        displayed_name: Some("3".to_string()),
      }
    );
  }

  #[test]
  fn skips_workspaces_bound_to_another_connected_monitor() {
    let bindings = |name: &str| (name == "3").then_some(0);
    let plan = plan_workspace_restore(&names(&["3", "1"]), 1, 2, bindings);

    assert_eq!(
      plan,
      WorkspaceRestorePlan {
        workspace_names: names(&["1"]),
        displayed_name: Some("1".to_string()),
      }
    );
  }

  #[test]
  fn keeps_workspaces_bound_to_this_monitor() {
    let bindings = |name: &str| (name == "1").then_some(1);
    let plan = plan_workspace_restore(&names(&["1", "2"]), 1, 2, bindings);

    assert_eq!(plan.workspace_names, names(&["1", "2"]));
    assert_eq!(plan.displayed_name, Some("1".to_string()));
  }

  #[test]
  fn ignores_bindings_to_disconnected_monitor_index() {
    let bindings = |name: &str| (name == "1").then_some(2);
    let plan = plan_workspace_restore(&names(&["1", "2"]), 1, 2, bindings);

    assert_eq!(plan.workspace_names, names(&["1", "2"]));
  }

  #[test]
  fn plans_nothing_without_restorable_workspaces() {
    let plan = plan_workspace_restore(&names(&["1"]), 1, 2, |_| Some(0));

    assert_eq!(
      plan,
      WorkspaceRestorePlan {
        workspace_names: Vec::new(),
        displayed_name: None,
      }
    );

    let plan = plan_workspace_restore(&[], 0, 1, |_| None);
    assert_eq!(plan.displayed_name, None);
  }
}
