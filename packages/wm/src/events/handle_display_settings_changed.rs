use anyhow::Context;
use wm_common::try_warn;
use wm_platform::Display;

use crate::{
  commands::monitor::{
    add_monitor, disconnect_monitor,
    move_bounded_workspaces_to_new_monitor, restore_disconnected_monitor,
    sort_monitors, update_monitor,
  },
  models::{Monitor, MonitorIdentity, NativeMonitorProperties},
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Syncs the WM's monitors with the OS displays.
///
/// Updates monitors that still have a display, adds monitors for new
/// displays (restoring their workspaces if they were disconnected
/// before), and records and removes monitors whose display is gone.
pub fn handle_display_settings_changed(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  tracing::info!("Display settings changed.");

  // Ignore the event if retrieval of the displays or their properties
  // fails (can happen transiently during sleep/wake).
  let displays = try_warn!(state
    .dispatcher
    .sorted_displays()
    .map_err(anyhow::Error::from)
    .and_then(|displays| {
      displays
        .into_iter()
        .map(|display| {
          let properties = NativeMonitorProperties::try_from(&display)?;
          Ok((display, properties))
        })
        .try_collect::<Vec<_>>()
    }));

  sync_monitors(displays, state, config)
}

/// Syncs the WM's monitors with the given OS displays and their
/// properties.
///
/// Order matters for restoring disconnected monitors: new monitors get
/// their recorded workspaces back before departing monitors are removed,
/// and departing monitors hand their workspaces to a monitor that stays,
/// so no monitor records workspaces it only borrowed.
fn sync_monitors(
  displays: Vec<(Display, NativeMonitorProperties)>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let mut pending_monitors = state.monitors();
  let mut unmatched_displays = Vec::new();

  // Match each display to an existing monitor and update it.
  for (display, properties) in displays {
    match find_matching_monitor(&pending_monitors, &properties) {
      Some((monitor, index)) => {
        update_monitor(monitor, &display, properties, state)?;
        pending_monitors.remove(index);
      }
      None => unmatched_displays.push((display, properties)),
    }
  }

  let mut new_monitors: Vec<Monitor> = Vec::new();

  // Pair unmatched displays with unmatched monitors, or add new ones.
  for (display, properties) in unmatched_displays {
    let identity = MonitorIdentity::from_properties(&properties);

    let pending_ids = pending_monitors
      .iter()
      .map(CommonGetters::id)
      .collect::<Vec<_>>();

    let pending_identities = pending_monitors
      .iter()
      .map(|monitor| {
        MonitorIdentity::from_properties(&monitor.native_properties())
      })
      .collect::<Vec<_>>();

    let has_record = state
      .disconnected_monitors
      .find(&identity, &state.monitor_identities_except(&pending_ids))
      .is_some();

    match pair_unmatched_display(
      &identity,
      &pending_identities,
      has_record,
    ) {
      DisplayPairing::Reuse(index) => {
        let monitor = pending_monitors.remove(index);
        update_monitor(&monitor, &display, properties, state)?;
      }
      DisplayPairing::AddNew => {
        let monitor = add_monitor(display, properties, state)?;
        new_monitors.push(monitor);
      }
    }
  }

  // Monitors that no longer have a corresponding display get removed.
  // Prevent removal of the last monitor (i.e. for when all monitors are
  // disconnected) by keeping the last pending one when no other monitor
  // stays. This will cause the WM's monitors to mismatch the OS monitor
  // state, however, it'll be updated correctly when a new monitor is
  // connected again.
  let stays_connected = pending_monitors.len() < state.monitors().len();
  if !stays_connected {
    pending_monitors.pop();
  }

  let departing_ids = pending_monitors
    .iter()
    .map(CommonGetters::id)
    .collect::<Vec<_>>();

  // Sort monitors by position.
  sort_monitors(&state.root_container)?;

  // Restore the workspaces of reconnected monitors while the departing
  // monitors still hold them, so they aren't recorded as the departing
  // monitors' own. Windows whose floating placement was restored
  // shouldn't be re-centered below.
  let mut restored_window_ids = Vec::new();

  for new_monitor in &new_monitors {
    restored_window_ids.extend(restore_disconnected_monitor(
      new_monitor,
      &departing_ids,
      state,
      config,
    ));
  }

  // Record and remove the departing monitors, moving their workspaces to
  // a monitor that stays.
  let target_monitor = state
    .monitors()
    .into_iter()
    .find(|monitor| !departing_ids.contains(&monitor.id()));

  if let Some(target_monitor) = target_monitor {
    for pending_monitor in pending_monitors {
      disconnect_monitor(pending_monitor, &target_monitor, state, config)?;
    }
  }

  sort_monitors(&state.root_container)?;

  for new_monitor in &new_monitors {
    move_bounded_workspaces_to_new_monitor(new_monitor, state, config)?;
  }

  for window in state.windows() {
    // Display setting changes can spread windows out sporadically, so mark
    // all windows as needing a DPI adjustment (just in case).
    window.set_has_pending_dpi_adjustment(true);

    // Need to update floating position of moved windows when a monitor is
    // disconnected or if the primary display is changed. The primary
    // display dictates the position of 0,0.
    let workspace = window.workspace().context("No workspace.")?;

    let should_recenter = if restored_window_ids.contains(&window.id()) {
      false
    } else if window.has_custom_floating_placement() {
      let workspace_rect = workspace.to_rect()?;

      // Keep the placement if it still intersects the workspace, since
      // `PlatformEvent::DisplaySettingsChanged` can be triggered by
      // non-monitor changes (e.g. unplugging a USB device).
      window
        .floating_placement()
        .intersection_area(&workspace_rect)
        == 0
    } else {
      true
    };

    if should_recenter {
      window.set_floating_placement(
        window
          .floating_placement()
          .translate_to_center(&workspace.to_rect()?),
      );
    }
  }

  // Redraw full container tree.
  state
    .pending_sync
    .queue_container_to_redraw(state.root_container.clone());

  Ok(())
}

/// How to handle a display that matched none of the existing monitors.
#[derive(Debug, PartialEq, Eq)]
enum DisplayPairing {
  /// Reuse the unmatched monitor at the given index for the display.
  Reuse(usize),

  /// Add a new monitor for the display.
  AddNew,
}

/// Decides whether an unmatched display should take over one of the
/// unmatched (pending) monitors or be added as a new monitor.
///
/// In order of preference:
/// 1. Reuse a pending monitor with the same hardware ID.
/// 2. Add a new monitor if the display has a disconnected monitor record,
///    so its workspaces get restored. The pending monitors are then
///    recorded and removed in turn, which keeps their workspaces for when
///    their own displays come back (e.g. after sleep, where the last
///    monitor is never removed).
/// 3. Reuse a pending monitor with the same device name.
/// 4. Reuse the first pending monitor.
/// 5. Add a new monitor if there are no pending monitors.
fn pair_unmatched_display(
  display: &MonitorIdentity,
  pending_monitors: &[MonitorIdentity],
  has_record: bool,
) -> DisplayPairing {
  if pending_monitors.is_empty() {
    return DisplayPairing::AddNew;
  }

  if let Some(index) = pending_monitors
    .iter()
    .position(|pending| pending.shares_hardware_id(display))
  {
    return DisplayPairing::Reuse(index);
  }

  if has_record {
    return DisplayPairing::AddNew;
  }

  let index = pending_monitors
    .iter()
    .position(|pending| pending.device_name == display.device_name)
    .unwrap_or(0);

  DisplayPairing::Reuse(index)
}

/// Finds the monitor matching the given display properties.
///
/// Returns the monitor and its index within the list of monitors.
fn find_matching_monitor<'a>(
  monitors: &'a [Monitor],
  properties: &NativeMonitorProperties,
) -> Option<(&'a Monitor, usize)> {
  monitors.iter().enumerate().find_map(|(index, monitor)| {
    let existing = monitor.native_properties();

    let is_match = {
      #[cfg(target_os = "macos")]
      {
        existing.device_uuid == properties.device_uuid
      }

      // On Windows, match the monitor by:
      // 1. Its handle
      // 2. Its device path
      // 3. Its hardware ID (if unique)
      //
      // Monitor handles and device paths are unique, but can change over
      // time. The hardware ID is not guaranteed to be unique, so we
      // match against that last.
      #[cfg(target_os = "windows")]
      {
        existing.handle == properties.handle
          || existing.device_path.as_deref().is_some_and(|device_path| {
            properties.device_path.as_deref() == Some(device_path)
          })
          || existing.hardware_id.as_deref().is_some_and(|hardware_id| {
            let is_unique = monitors
              .iter()
              .filter(|other_monitor| {
                other_monitor.native_properties().hardware_id.as_deref()
                  == Some(hardware_id)
              })
              .count()
              == 1;

            is_unique
              && properties.hardware_id.as_deref() == Some(hardware_id)
          })
      }
    };

    is_match.then_some((monitor, index))
  })
}

#[cfg(test)]
mod tests {
  use tokio::sync::mpsc;
  use wm_common::WorkspaceConfig;
  use wm_platform::{Dispatcher, Rect};

  use super::*;
  use crate::commands::workspace::activate_workspace;

  /// Creates a config with six `keep_alive` workspaces named "1" to "6".
  fn mock_config() -> anyhow::Result<UserConfig> {
    UserConfig::mock(
      (1..=6)
        .map(|index| WorkspaceConfig {
          name: index.to_string(),
          display_name: None,
          bind_to_monitor: None,
          keep_alive: true,
          tiling_layout: None,
        })
        .collect(),
    )
  }

  /// Creates an empty `WmState`.
  fn mock_state() -> WmState {
    let (event_tx, _) = mpsc::unbounded_channel();
    let (exit_tx, _) = mpsc::unbounded_channel();
    WmState::new(Dispatcher::mock(), event_tx, exit_tx)
  }

  /// Creates a 1000x1000 display at the given x-coordinate, identified by
  /// `id` (device path and hardware ID on Windows, UUID on macOS).
  fn display(id: &str, x: i32) -> (Display, NativeMonitorProperties) {
    let rect = Rect::from_xy(x, 0, 1000, 1000);

    #[allow(unused_mut)]
    let mut properties = NativeMonitorProperties::mock()
      .device_name(id.to_string())
      .bounds(rect.clone())
      .working_area(rect)
      .call();

    #[cfg(target_os = "windows")]
    {
      properties.handle = isize::try_from(x).unwrap_or_default() + 100_000;
      properties.device_path = Some(id.to_string());
      properties.hardware_id = Some(format!("hw-{id}"));
    }

    #[cfg(target_os = "macos")]
    {
      properties.device_uuid = id.to_string();
    }

    (Display::mock(), properties)
  }

  /// Gets the monitor with the given device name.
  fn monitor_named(
    state: &WmState,
    name: &str,
  ) -> anyhow::Result<Monitor> {
    state
      .monitors()
      .into_iter()
      .find(|monitor| monitor.native_properties().device_name == name)
      .context("No monitor with that name.")
  }

  /// Gets the sorted workspace names of each monitor, in monitor order.
  fn workspaces_by_monitor(state: &WmState) -> Vec<(String, Vec<String>)> {
    state
      .monitors()
      .into_iter()
      .map(|monitor| {
        let mut names = monitor
          .workspaces()
          .into_iter()
          .map(|workspace| workspace.config().name)
          .collect::<Vec<_>>();
        names.sort();
        (monitor.native_properties().device_name, names)
      })
      .collect()
  }

  /// Activates an extra workspace on the monitor with the given name.
  fn activate_on(
    name: &str,
    workspace: &str,
    state: &mut WmState,
    config: &UserConfig,
  ) -> anyhow::Result<()> {
    let monitor = monitor_named(state, name)?;
    activate_workspace(Some(workspace), Some(monitor), state, config)
  }

  /// Converts string slices to owned workspace names.
  fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(ToString::to_string).collect()
  }

  /// Undocking with two external monitors left of the laptop and
  /// redocking puts every workspace back on its own monitor.
  #[test]
  fn undock_and_redock_restores_each_monitor() -> anyhow::Result<()> {
    let config = mock_config()?;
    let mut state = mock_state();
    let docked =
      || vec![display("E2", -2000), display("E1", -1000), display("L", 0)];

    sync_monitors(docked(), &mut state, &config)?;
    activate_on("E2", "4", &mut state, &config)?;
    activate_on("E1", "5", &mut state, &config)?;
    let before = workspaces_by_monitor(&state);
    assert!(before.iter().all(|(_, names)| !names.is_empty()));

    sync_monitors(vec![display("L", 0)], &mut state, &config)?;
    assert_eq!(
      workspaces_by_monitor(&state),
      vec![("L".to_string(), names(&["1", "2", "3", "4", "5"]))]
    );

    sync_monitors(docked(), &mut state, &config)?;
    assert_eq!(workspaces_by_monitor(&state), before);
    Ok(())
  }

  /// Sleeping, waking with the lid closed (only the external monitor
  /// returns) and then opening the lid puts every workspace back on its
  /// own monitor.
  #[test]
  fn clamshell_sleep_and_wake_restores_each_monitor() -> anyhow::Result<()>
  {
    let config = mock_config()?;
    let mut state = mock_state();
    let docked = || vec![display("E1", -1000), display("L", 0)];

    sync_monitors(docked(), &mut state, &config)?;
    activate_on("E1", "4", &mut state, &config)?;
    let before = workspaces_by_monitor(&state);

    // Sleep: all displays vanish and the last monitor is kept.
    sync_monitors(Vec::new(), &mut state, &config)?;
    assert_eq!(
      workspaces_by_monitor(&state),
      vec![("L".to_string(), names(&["1", "2", "4"]))]
    );

    // Wake with the lid closed.
    sync_monitors(vec![display("E1", -1000)], &mut state, &config)?;
    assert_eq!(
      workspaces_by_monitor(&state),
      vec![("E1".to_string(), names(&["1", "2", "4"]))]
    );

    // Open the lid.
    sync_monitors(docked(), &mut state, &config)?;
    assert_eq!(workspaces_by_monitor(&state), before);
    Ok(())
  }

  /// A monitor that is disconnected after receiving another departing
  /// monitor's workspaces doesn't record them as its own.
  #[test]
  fn borrowed_workspaces_stay_in_home_record() -> anyhow::Result<()> {
    let config = mock_config()?;
    let mut state = mock_state();

    sync_monitors(
      vec![display("E2", -2000), display("E1", -1000), display("L", 0)],
      &mut state,
      &config,
    )?;

    let e2 = monitor_named(&state, "E2")?;
    let e1 = monitor_named(&state, "E1")?;
    let laptop = monitor_named(&state, "L")?;
    let e2_names = workspaces_by_monitor(&state)
      .into_iter()
      .find(|(name, _)| name == "E2")
      .map(|(_, names)| names)
      .context("No workspaces for E2.")?;

    let e1_identity =
      MonitorIdentity::from_properties(&e1.native_properties());
    let e2_identity =
      MonitorIdentity::from_properties(&e2.native_properties());

    disconnect_monitor(e2, &e1, &mut state, &config)?;
    disconnect_monitor(e1, &laptop, &mut state, &config)?;

    let e1_record = state
      .disconnected_monitors
      .take(&e1_identity, &[])
      .context("No record for E1.")?;
    assert!(e1_record
      .workspace_names
      .iter()
      .all(|name| !e2_names.contains(name)));

    let e2_record = state
      .disconnected_monitors
      .take(&e2_identity, &[])
      .context("No record for E2.")?;
    assert_eq!(e2_record.workspace_names, e2_names);
    Ok(())
  }

  /// Creates an identity with the given hardware ID and device name.
  fn identity(
    hardware_id: Option<&str>,
    device_name: &str,
  ) -> MonitorIdentity {
    MonitorIdentity {
      device_uuid: None,
      device_path: None,
      hardware_id: hardware_id.map(ToString::to_string),
      device_name: device_name.to_string(),
    }
  }

  #[test]
  fn adds_new_monitor_without_pending_monitors() {
    let display = identity(Some("DEL"), "DISPLAY1");

    assert_eq!(
      pair_unmatched_display(&display, &[], false),
      DisplayPairing::AddNew
    );
  }

  #[test]
  fn prefers_pending_monitor_with_same_hardware_id() {
    let display = identity(Some("DEL"), "DISPLAY1");
    let pending = [
      identity(Some("BOE"), "DISPLAY1"),
      identity(Some("DEL"), "DISPLAY2"),
    ];

    assert_eq!(
      pair_unmatched_display(&display, &pending, true),
      DisplayPairing::Reuse(1)
    );
  }

  #[test]
  fn adds_new_monitor_for_recorded_display() {
    // E.g. after sleep, the laptop screen returns while the external
    // monitor that was kept as the last monitor is still pending.
    let display = identity(Some("BOE"), "DISPLAY1");
    let pending = [identity(Some("DEL"), "DISPLAY1")];

    assert_eq!(
      pair_unmatched_display(&display, &pending, true),
      DisplayPairing::AddNew
    );
  }

  #[test]
  fn falls_back_to_pending_monitor_with_same_device_name() {
    let display = identity(None, "DISPLAY2");
    let pending = [identity(None, "DISPLAY1"), identity(None, "DISPLAY2")];

    assert_eq!(
      pair_unmatched_display(&display, &pending, false),
      DisplayPairing::Reuse(1)
    );
  }

  #[test]
  fn falls_back_to_first_pending_monitor() {
    let display = identity(Some("LG"), "DISPLAY3");
    let pending = [
      identity(Some("BOE"), "DISPLAY1"),
      identity(Some("DEL"), "DISPLAY2"),
    ];

    assert_eq!(
      pair_unmatched_display(&display, &pending, false),
      DisplayPairing::Reuse(0)
    );
  }
}
