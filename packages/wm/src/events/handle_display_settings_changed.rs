use anyhow::Context;
use wm_common::try_warn;

use crate::{
  commands::monitor::{
    add_monitor, disconnect_monitor,
    move_bounded_workspaces_to_new_monitor, sort_monitors, update_monitor,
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

  // Remove monitors that no longer have a corresponding display and move
  // their workspaces to other monitors.
  //
  // Prevent removal of the last monitor (i.e. for when all monitors are
  // disconnected). This will cause the WM's monitors to mismatch the OS
  // monitor state, however, it'll be updated correctly when a new monitor
  // is connected again.
  for pending_monitor in pending_monitors {
    if state.monitors().len() > 1 {
      disconnect_monitor(pending_monitor, state, config)?;
    }
  }

  // Sort monitors by position.
  sort_monitors(&state.root_container)?;

  // Windows whose floating placement was restored from a disconnected
  // monitor record. These shouldn't be re-centered below.
  let mut restored_window_ids = Vec::new();

  for new_monitor in new_monitors {
    restored_window_ids.extend(move_bounded_workspaces_to_new_monitor(
      &new_monitor,
      state,
      config,
    )?);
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
  use super::*;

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
