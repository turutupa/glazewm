use tracing::info;
use wm_common::WmEvent;

use crate::{
  commands::{
    container::{detach_container, move_container_within_tree},
    workspace::{deactivate_workspace, sort_workspaces},
  },
  models::Monitor,
  traits::CommonGetters,
  user_config::UserConfig,
  wm_state::WmState,
};

/// Removes a monitor from the container tree, moving its non-empty and
/// `keep_alive` workspaces to the target monitor.
///
/// The target must be a monitor that stays connected (not one that is
/// about to be removed as well), so workspaces don't hop between departing
/// monitors.
#[allow(clippy::needless_pass_by_value)]
pub fn remove_monitor(
  monitor: Monitor,
  target_monitor: &Monitor,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  info!("Removing monitor: {monitor}");

  let (workspaces_to_move, empty_workspaces): (Vec<_>, Vec<_>) =
    monitor.workspaces().into_iter().partition(|workspace| {
      workspace.has_children() || workspace.config().keep_alive
    });

  for workspace in workspaces_to_move {
    // Move workspace to target monitor.
    move_container_within_tree(
      &workspace.clone().into(),
      &target_monitor.clone().into(),
      target_monitor.child_count(),
      state,
    )?;

    sort_workspaces(target_monitor, config)?;

    state.emit_event(WmEvent::WorkspaceUpdated {
      updated_workspace: workspace.to_dto()?,
    });
  }

  // Deactivate the remaining empty workspaces before detaching the
  // monitor. Without this, the monitor and its workspace children keep
  // each other alive through their `Rc` parent and child references.
  for workspace in empty_workspaces {
    deactivate_workspace(workspace, state)?;
  }

  detach_container(monitor.clone().into())?;

  state.emit_event(WmEvent::MonitorRemoved {
    removed_id: monitor.id(),
    removed_device_name: monitor.native_properties().device_name,
  });

  Ok(())
}
