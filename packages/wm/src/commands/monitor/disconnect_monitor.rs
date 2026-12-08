use std::collections::HashMap;

use tracing::info;

use crate::{
  commands::monitor::remove_monitor,
  models::{
    DisconnectedMonitor, Monitor, MonitorIdentity, RelativePlacement,
  },
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Records a monitor's identity, workspaces and floating window
/// placements, then removes it from the container tree, moving its
/// workspaces to `target_monitor`.
///
/// Workspaces that another device's record already holds are borrowed
/// (they belong to that disconnected monitor), so they're left out of
/// this monitor's record along with their windows' placements.
///
/// The record allows the workspaces and placements to be restored when
/// the same physical monitor reconnects (see
/// `restore_disconnected_monitor`).
pub fn disconnect_monitor(
  monitor: Monitor,
  target_monitor: &Monitor,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let properties = monitor.native_properties();
  let identity = MonitorIdentity::from_properties(&properties);

  // Own workspaces ordered by focus (displayed workspace first).
  let workspaces = monitor
    .child_focus_order()
    .filter_map(|container| container.as_workspace().cloned())
    .filter(|workspace| {
      !state
        .disconnected_monitors
        .is_held_by_other_device(&workspace.config().name, &identity)
    })
    .collect::<Vec<_>>();

  let workspace_names = workspaces
    .iter()
    .map(|workspace| workspace.config().name)
    .collect::<Vec<_>>();

  // Floating placements relative to the monitor's working area. Windows
  // whose placement isn't on this monitor are skipped.
  let floating_placements = workspaces
    .iter()
    .flat_map(CommonGetters::descendants)
    .filter_map(|descendant| descendant.as_window_container().ok())
    .filter_map(|window| {
      RelativePlacement::from_absolute(
        &window.floating_placement(),
        &properties.working_area,
      )
      .map(|placement| (window.id(), placement))
    })
    .collect::<HashMap<_, _>>();

  info!(
    "Recording disconnected monitor '{}' with workspaces: {:?}",
    identity.device_name, workspace_names
  );

  state.disconnected_monitors.record(DisconnectedMonitor {
    identity,
    workspace_names,
    floating_placements,
  });

  remove_monitor(monitor, target_monitor, state, config)
}
