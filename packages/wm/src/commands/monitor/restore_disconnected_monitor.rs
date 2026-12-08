use std::collections::{HashMap, HashSet};

use tracing::{info, warn};
use uuid::Uuid;
use wm_common::WmEvent;

use super::move_workspace_to_monitor;
use crate::{
  commands::{
    container::set_focused_descendant,
    workspace::{activate_workspace, deactivate_workspace},
  },
  models::{
    Container, DisconnectedMonitor, Monitor, MonitorIdentity, Workspace,
  },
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
/// window placements a newly added monitor had when it was last
/// disconnected, if it has a disconnected monitor record.
///
/// `departing_monitor_ids` are the monitors about to be removed in the
/// same display change. They are left out when matching the record and
/// when working out the monitor's final index for `bind_to_monitor`.
/// Expects the monitors to be sorted.
///
/// Which monitor has focus only changes if the focused workspace is one
/// of the restored workspaces: it then moves home to this monitor and
/// focus follows it (like moving a workspace between monitors), and a
/// focus change and cursor jump are queued.
///
/// Failures to restore a workspace are logged and don't stop the rest of
/// the restore. The unrestored part of the record is kept for the next
/// time the monitor connects.
///
/// Returns the IDs of the windows whose floating placement was restored.
pub fn restore_disconnected_monitor(
  monitor: &Monitor,
  departing_monitor_ids: &[Uuid],
  state: &mut WmState,
  config: &UserConfig,
) -> Vec<Uuid> {
  let identity =
    MonitorIdentity::from_properties(&monitor.native_properties());

  let mut excluded_ids = departing_monitor_ids.to_vec();
  excluded_ids.push(monitor.id());
  let other_connected = state.monitor_identities_except(&excluded_ids);

  let Some(record) = state
    .disconnected_monitors
    .take(&identity, &other_connected)
  else {
    return Vec::new();
  };

  // Index and count of the monitors that remain after the departing ones
  // are removed.
  let remaining_monitors = state
    .monitors()
    .into_iter()
    .filter(|other| !departing_monitor_ids.contains(&other.id()))
    .collect::<Vec<_>>();

  let monitor_index = remaining_monitors
    .iter()
    .position(|other| other.id() == monitor.id())
    .unwrap_or_else(|| monitor.index());

  let plan = plan_workspace_restore(
    &record.workspace_names,
    monitor_index,
    remaining_monitors.len(),
    |name| bound_monitor_index(name, config),
  );

  info!(
    "Restoring workspaces {:?} to monitor '{}'.",
    plan.workspace_names, record.identity.device_name
  );

  let initial_focused_monitor_id = focused_monitor_id(state);

  let existing_workspace_ids = state
    .workspaces()
    .iter()
    .map(CommonGetters::id)
    .collect::<HashSet<_>>();

  let mut unrestored_names = Vec::new();

  for name in &plan.workspace_names {
    if let Err(err) =
      restore_workspace(monitor, name, &plan, state, config)
    {
      warn!("Failed to restore workspace '{name}': {err:?}");

      // The move may have failed after the workspace was moved (e.g. no
      // workspace config left to backfill the origin monitor).
      let was_moved = state
        .workspace_by_name(name)
        .is_some_and(|workspace| is_on_monitor(&workspace, monitor));

      if !was_moved {
        unrestored_names.push(name.clone());
      }
    }
  }

  let restored_window_ids =
    restore_floating_placements(monitor, &record, state);

  if let Err(err) =
    remove_backfill_workspaces(monitor, &existing_workspace_ids, state)
  {
    warn!("Failed to remove backfill workspaces: {err:?}");
  }

  if let Some(name) = &plan.displayed_name {
    if let Err(err) = display_workspace(monitor, name, state) {
      warn!("Failed to display restored workspace '{name}': {err:?}");
    }
  }

  // Focus followed a restored workspace to this monitor.
  if focused_monitor_id(state) != initial_focused_monitor_id {
    state.pending_sync.queue_focus_change().queue_cursor_jump();
  }

  match monitor.to_dto() {
    Ok(updated_monitor) => {
      state.emit_event(WmEvent::MonitorUpdated { updated_monitor });
    }
    Err(err) => warn!("Failed to emit monitor update: {err:?}"),
  }

  // Keep the unrestored part of the record for the next reconnect.
  if !unrestored_names.is_empty() {
    let floating_placements = record
      .floating_placements
      .into_iter()
      .filter(|(id, _)| !restored_window_ids.contains(id))
      .collect::<HashMap<_, _>>();

    state.disconnected_monitors.record(DisconnectedMonitor {
      identity: record.identity,
      workspace_names: unrestored_names,
      floating_placements,
    });
  }

  restored_window_ids
}

/// Moves a recorded workspace back to the monitor.
///
/// A workspace that no longer exists is only re-activated if it's the one
/// to display, since empty workspaces are destroyed on disconnect.
fn restore_workspace(
  monitor: &Monitor,
  name: &str,
  plan: &WorkspaceRestorePlan,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if let Some(workspace) = state.workspace_by_name(name) {
    if !is_on_monitor(&workspace, monitor) {
      move_workspace_to_monitor(&workspace, monitor, state, config)?;
    }

    return Ok(());
  }

  let is_inactive_config = config
    .inactive_workspace_configs(&state.workspaces())
    .iter()
    .any(|workspace_config| workspace_config.name == name);

  if plan.displayed_name.as_deref() == Some(name) && is_inactive_config {
    activate_workspace(Some(name), Some(monitor.clone()), state, config)?;
  }

  Ok(())
}

/// Gets the ID of the monitor that holds the focused container.
fn focused_monitor_id(state: &WmState) -> Option<Uuid> {
  state
    .focused_container()
    .and_then(|focused| focused.monitor())
    .map(|monitor| monitor.id())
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
      // By design, this overwrites any placement the window got while
      // the monitor was away, so it returns to where it was on this
      // monitor.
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
/// different one, since switching away from it would move focus. The
/// previously displayed workspace is deactivated if it's empty and not
/// `keep_alive`, like on a normal workspace switch.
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
    updated_workspace: workspace.to_dto()?,
  });

  if !displayed_workspace.has_children()
    && !displayed_workspace.config().keep_alive
  {
    deactivate_workspace(displayed_workspace, state)?;
  } else {
    state.emit_event(WmEvent::WorkspaceUpdated {
      updated_workspace: displayed_workspace.to_dto()?,
    });
  }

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
