use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wm_platform::Rect;

use crate::models::NativeMonitorProperties;

/// Maximum number of disconnected monitor records to keep.
///
/// Once exceeded, the oldest record is dropped.
pub const MAX_DISCONNECTED_MONITORS: usize = 16;

/// Identifiers of a physical monitor, used to recognize it when it
/// reconnects.
///
/// Fields that don't apply to the current platform are `None`.
///
/// Serializable, since it's also saved with the session (see
/// `SessionSnapshot`).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct MonitorIdentity {
  /// Stable UUID of the display (macOS only).
  pub device_uuid: Option<String>,

  /// Device interface path of the display (Windows only).
  ///
  /// Unique per connection, but changes when the monitor is plugged into
  /// a different port or dock.
  pub device_path: Option<String>,

  /// Hardware ID of the display (Windows only).
  ///
  /// Identifies the monitor model, so it isn't unique when identical
  /// monitors are connected.
  pub hardware_id: Option<String>,

  /// Human-readable device name.
  ///
  /// Not a reliable identifier (e.g. Windows can reassign `\\.\DISPLAYn`
  /// names after sleep), so it's only used as a pairing heuristic and
  /// for logging.
  pub device_name: String,
}

impl MonitorIdentity {
  /// Creates an identity from the native properties of a monitor.
  pub fn from_properties(properties: &NativeMonitorProperties) -> Self {
    Self {
      #[cfg(target_os = "macos")]
      device_uuid: Some(properties.device_uuid.clone()),
      #[cfg(not(target_os = "macos"))]
      device_uuid: None,
      #[cfg(target_os = "windows")]
      device_path: properties.device_path.clone(),
      #[cfg(not(target_os = "windows"))]
      device_path: None,
      #[cfg(target_os = "windows")]
      hardware_id: properties.hardware_id.clone(),
      #[cfg(not(target_os = "windows"))]
      hardware_id: None,
      device_name: properties.device_name.clone(),
    }
  }

  /// Whether both identities refer to the same physical device by a
  /// unique identifier (device UUID or device path).
  pub fn is_same_device(&self, other: &Self) -> bool {
    is_some_and_equal(
      self.device_uuid.as_ref(),
      other.device_uuid.as_ref(),
    ) || is_some_and_equal(
      self.device_path.as_ref(),
      other.device_path.as_ref(),
    )
  }

  /// Whether both identities have the same (non-empty) hardware ID.
  pub fn shares_hardware_id(&self, other: &Self) -> bool {
    is_some_and_equal(
      self.hardware_id.as_ref(),
      other.hardware_id.as_ref(),
    )
  }
}

/// Whether both values are `Some` and equal.
fn is_some_and_equal(a: Option<&String>, b: Option<&String>) -> bool {
  a.is_some() && a == b
}

/// A rect expressed as fractions of an outer rect (e.g. a monitor's
/// working area).
///
/// Used to put floating windows back at the same spot on a monitor, even
/// if its resolution or working area changed in the meantime.
#[derive(Clone, Debug, PartialEq)]
pub struct RelativePlacement {
  /// Offset of the left edge from the outer rect's left edge, as a
  /// fraction of the outer rect's width.
  pub left: f64,

  /// Offset of the top edge from the outer rect's top edge, as a fraction
  /// of the outer rect's height.
  pub top: f64,

  /// Width as a fraction of the outer rect's width.
  pub width: f64,

  /// Height as a fraction of the outer rect's height.
  pub height: f64,
}

impl RelativePlacement {
  /// Creates a placement of `rect` relative to `area`.
  ///
  /// Returns `None` if `area` is empty or `rect` doesn't intersect it
  /// (i.e. the rect isn't on that area, so there is nothing to restore).
  pub fn from_absolute(rect: &Rect, area: &Rect) -> Option<Self> {
    if area.width() <= 0 || area.height() <= 0 {
      return None;
    }

    if rect.intersection_area(area) == 0 {
      return None;
    }

    let area_width = f64::from(area.width());
    let area_height = f64::from(area.height());

    Some(Self {
      left: f64::from(rect.left - area.left) / area_width,
      top: f64::from(rect.top - area.top) / area_height,
      width: f64::from(rect.width()) / area_width,
      height: f64::from(rect.height()) / area_height,
    })
  }

  /// Converts the placement back to an absolute rect within `area`.
  ///
  /// The rect is scaled to the size of `area`, then shrunk and moved as
  /// needed so that it lies fully inside `area`.
  pub fn to_absolute(&self, area: &Rect) -> Rect {
    let area_width = area.width().max(1);
    let area_height = area.height().max(1);

    let width = scale(self.width, area_width).clamp(1, area_width);
    let height = scale(self.height, area_height).clamp(1, area_height);

    let left = (area.left + scale(self.left, area_width))
      .clamp(area.left, area.left + area_width - width);

    let top = (area.top + scale(self.top, area_height))
      .clamp(area.top, area.top + area_height - height);

    Rect::from_xy(left, top, width, height)
  }
}

/// Multiplies a length by a fraction, rounded to the nearest pixel.
#[allow(clippy::cast_possible_truncation)]
fn scale(fraction: f64, length: i32) -> i32 {
  // Saturating cast; values are bounded by the clamps of the caller.
  (fraction * f64::from(length)).round() as i32
}

/// Record of a monitor that was disconnected, used to restore its
/// workspaces and floating window placements when it reconnects.
#[derive(Clone, Debug)]
pub struct DisconnectedMonitor {
  /// Identity of the disconnected monitor.
  pub identity: MonitorIdentity,

  /// Names of the workspaces that were on the monitor, in focus order
  /// (the first one was displayed).
  pub workspace_names: Vec<String>,

  /// Floating placements of the windows on the monitor's workspaces,
  /// relative to the monitor's working area, keyed by window ID.
  pub floating_placements: HashMap<Uuid, RelativePlacement>,
}

/// Bounded registry of disconnected monitor records, oldest first.
///
/// Records don't expire with time; a record is dropped once its monitor
/// reconnects, once it's superseded by a newer record, or once the
/// registry exceeds `MAX_DISCONNECTED_MONITORS`.
#[derive(Debug, Default)]
pub struct DisconnectedMonitors {
  records: VecDeque<DisconnectedMonitor>,
}

impl DisconnectedMonitors {
  /// Adds a record for a monitor that was just disconnected.
  ///
  /// Older records for the same device are replaced. The new record's
  /// workspaces and windows are removed from older records, since they
  /// were last seen on the new record's monitor. Older records left
  /// without workspaces are dropped, and the oldest records are dropped
  /// once the registry is over capacity. A new record without workspaces
  /// only replaces older records of its device and isn't kept itself.
  pub fn record(&mut self, record: DisconnectedMonitor) {
    self.records.retain_mut(|existing| {
      if existing.identity.is_same_device(&record.identity) {
        return false;
      }

      existing
        .workspace_names
        .retain(|name| !record.workspace_names.contains(name));

      existing
        .floating_placements
        .retain(|id, _| !record.floating_placements.contains_key(id));

      !existing.workspace_names.is_empty()
    });

    if !record.workspace_names.is_empty() {
      self.records.push_back(record);
    }

    while self.records.len() > MAX_DISCONNECTED_MONITORS {
      self.records.pop_front();
    }
  }

  /// Finds the record matching the given monitor identity.
  ///
  /// Matches by device UUID or device path first (newest record wins).
  /// Otherwise falls back to the hardware ID, but only when it's unique:
  /// exactly one record has it and none of `other_connected` (the
  /// connected monitors, excluding the one being matched) has it.
  ///
  /// Returns the index of the matching record.
  pub fn find(
    &self,
    identity: &MonitorIdentity,
    other_connected: &[MonitorIdentity],
  ) -> Option<usize> {
    let device_match = self
      .records
      .iter()
      .rposition(|record| record.identity.is_same_device(identity));

    device_match.or_else(|| {
      let mut hardware_matches = self
        .records
        .iter()
        .enumerate()
        .filter(|(_, record)| record.identity.shares_hardware_id(identity))
        .map(|(index, _)| index);

      let index = hardware_matches.next()?;

      let is_unique = hardware_matches.next().is_none()
        && !other_connected
          .iter()
          .any(|connected| connected.shares_hardware_id(identity));

      is_unique.then_some(index)
    })
  }

  /// Whether a record of another device than `identity` holds the given
  /// workspace name.
  ///
  /// Such a workspace was only borrowed by the `identity` monitor while
  /// its home monitor was disconnected.
  pub fn is_held_by_other_device(
    &self,
    workspace_name: &str,
    identity: &MonitorIdentity,
  ) -> bool {
    self.records.iter().any(|record| {
      !record.identity.is_same_device(identity)
        && record
          .workspace_names
          .iter()
          .any(|name| name == workspace_name)
    })
  }

  /// Removes and returns the record matching the given monitor identity.
  ///
  /// See `DisconnectedMonitors::find` for the matching rules.
  pub fn take(
    &mut self,
    identity: &MonitorIdentity,
    other_connected: &[MonitorIdentity],
  ) -> Option<DisconnectedMonitor> {
    let index = self.find(identity, other_connected)?;
    self.records.remove(index)
  }

  /// Number of records in the registry.
  #[cfg(test)]
  pub fn len(&self) -> usize {
    self.records.len()
  }

  /// Whether the registry has no records.
  #[cfg(test)]
  pub fn is_empty(&self) -> bool {
    self.records.is_empty()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Creates a Windows-style identity.
  fn windows_identity(path: &str, hardware_id: &str) -> MonitorIdentity {
    MonitorIdentity {
      device_uuid: None,
      device_path: Some(path.to_string()),
      hardware_id: Some(hardware_id.to_string()),
      device_name: String::new(),
    }
  }

  /// Creates a macOS-style identity.
  fn macos_identity(uuid: &str) -> MonitorIdentity {
    MonitorIdentity {
      device_uuid: Some(uuid.to_string()),
      device_path: None,
      hardware_id: None,
      device_name: String::new(),
    }
  }

  /// Creates a record without floating placements.
  fn record(
    identity: MonitorIdentity,
    workspace_names: &[&str],
  ) -> DisconnectedMonitor {
    DisconnectedMonitor {
      identity,
      workspace_names: workspace_names
        .iter()
        .map(ToString::to_string)
        .collect(),
      floating_placements: HashMap::new(),
    }
  }

  #[test]
  fn matches_by_device_path() {
    let mut registry = DisconnectedMonitors::default();
    registry.record(record(windows_identity("path-a", "DEL1"), &["1"]));
    registry.record(record(windows_identity("path-b", "DEL2"), &["2"]));

    let found = registry
      .take(&windows_identity("path-b", "OTHER"), &[])
      .map(|record| record.workspace_names);

    assert_eq!(found, Some(vec!["2".to_string()]));
    assert_eq!(registry.len(), 1);
  }

  #[test]
  fn device_path_takes_precedence_over_hardware_id() {
    let mut registry = DisconnectedMonitors::default();
    registry.record(record(windows_identity("path-a", "DEL"), &["1"]));
    registry.record(record(windows_identity("path-b", "LG"), &["2"]));

    // Same hardware ID as the first record, same path as the second.
    let index = registry.find(&windows_identity("path-b", "DEL"), &[]);

    assert_eq!(index, Some(1));
  }

  #[test]
  fn matches_by_unique_hardware_id_on_new_port() {
    let mut registry = DisconnectedMonitors::default();
    registry.record(record(windows_identity("dock-1", "DEL"), &["1"]));

    let connected = [windows_identity("laptop", "BOE")];
    let index =
      registry.find(&windows_identity("dock-2", "DEL"), &connected);

    assert_eq!(index, Some(0));
  }

  #[test]
  fn ignores_hardware_id_shared_with_connected_monitor() {
    let mut registry = DisconnectedMonitors::default();
    registry.record(record(windows_identity("dock-1", "DEL"), &["1"]));

    let connected = [windows_identity("dock-3", "DEL")];
    let index =
      registry.find(&windows_identity("dock-2", "DEL"), &connected);

    assert_eq!(index, None);
  }

  #[test]
  fn ignores_hardware_id_shared_between_records() {
    let mut registry = DisconnectedMonitors::default();
    registry.record(record(windows_identity("dock-1", "DEL"), &["1"]));
    registry.record(record(windows_identity("dock-2", "DEL"), &["2"]));

    let index = registry.find(&windows_identity("dock-3", "DEL"), &[]);

    assert_eq!(index, None);
  }

  #[test]
  fn ignores_missing_identifiers() {
    let mut registry = DisconnectedMonitors::default();
    registry.record(record(MonitorIdentity::default(), &["1"]));

    assert_eq!(registry.find(&MonitorIdentity::default(), &[]), None);
  }

  #[test]
  fn matches_by_device_uuid() {
    let mut registry = DisconnectedMonitors::default();
    registry.record(record(macos_identity("uuid-a"), &["1"]));
    registry.record(record(macos_identity("uuid-b"), &["2"]));

    assert_eq!(registry.find(&macos_identity("uuid-a"), &[]), Some(0));
    assert_eq!(registry.find(&macos_identity("uuid-c"), &[]), None);
  }

  #[test]
  fn record_replaces_record_of_same_device() {
    let mut registry = DisconnectedMonitors::default();
    registry.record(record(macos_identity("uuid-a"), &["1"]));
    registry.record(record(macos_identity("uuid-a"), &["2"]));

    let found = registry
      .take(&macos_identity("uuid-a"), &[])
      .map(|record| record.workspace_names);

    assert_eq!(found, Some(vec!["2".to_string()]));
    assert!(registry.is_empty());
  }

  #[test]
  fn record_keeps_identical_monitors_on_different_ports() {
    let mut registry = DisconnectedMonitors::default();
    registry.record(record(windows_identity("dock-1", "DEL"), &["1"]));
    registry.record(record(windows_identity("dock-2", "DEL"), &["2"]));

    assert_eq!(registry.len(), 2);
  }

  #[test]
  fn record_moves_workspaces_and_windows_to_newest_record() {
    let window_a = Uuid::new_v4();
    let window_b = Uuid::new_v4();
    let placement = RelativePlacement {
      left: 0.0,
      top: 0.0,
      width: 0.5,
      height: 0.5,
    };

    let mut older = record(macos_identity("uuid-a"), &["1", "2"]);
    older
      .floating_placements
      .insert(window_a, placement.clone());
    older
      .floating_placements
      .insert(window_b, placement.clone());

    let mut newer = record(macos_identity("uuid-b"), &["2"]);
    newer.floating_placements.insert(window_b, placement);

    let mut registry = DisconnectedMonitors::default();
    registry.record(older);
    registry.record(newer);

    let older = registry.take(&macos_identity("uuid-a"), &[]);
    assert_eq!(
      older.as_ref().map(|record| record.workspace_names.clone()),
      Some(vec!["1".to_string()])
    );
    assert_eq!(
      older.map(|record| {
        record
          .floating_placements
          .keys()
          .copied()
          .collect::<Vec<_>>()
      }),
      Some(vec![window_a])
    );
  }

  #[test]
  fn record_drops_superseded_records_without_workspaces() {
    let mut registry = DisconnectedMonitors::default();
    registry.record(record(macos_identity("uuid-a"), &["1"]));
    registry.record(record(macos_identity("uuid-b"), &["1"]));

    assert_eq!(registry.len(), 1);
    assert_eq!(registry.find(&macos_identity("uuid-a"), &[]), None);
  }

  #[test]
  fn record_drops_oldest_when_over_capacity() {
    let mut registry = DisconnectedMonitors::default();

    for index in 0..=MAX_DISCONNECTED_MONITORS {
      let name = index.to_string();
      registry.record(record(
        macos_identity(&format!("uuid-{index}")),
        &[name.as_str()],
      ));
    }

    assert_eq!(registry.len(), MAX_DISCONNECTED_MONITORS);
    assert_eq!(registry.find(&macos_identity("uuid-0"), &[]), None);
    assert!(registry.find(&macos_identity("uuid-1"), &[]).is_some());
  }

  #[test]
  fn relative_placement_round_trips_on_same_area() {
    let area = Rect::from_xy(1920, 0, 2560, 1400);
    let rect = Rect::from_xy(2200, 300, 800, 600);

    let placement = RelativePlacement::from_absolute(&rect, &area);

    assert_eq!(placement.map(|p| p.to_absolute(&area)), Some(rect));
  }

  #[test]
  fn relative_placement_scales_to_different_area() {
    let old_area = Rect::from_xy(0, 0, 2000, 1000);
    let new_area = Rect::from_xy(-1000, 100, 1000, 500);
    let rect = Rect::from_xy(500, 250, 1000, 500);

    let placement = RelativePlacement::from_absolute(&rect, &old_area);

    assert_eq!(
      placement.map(|p| p.to_absolute(&new_area)),
      Some(Rect::from_xy(-750, 225, 500, 250))
    );
  }

  #[test]
  fn relative_placement_clamps_inside_area() {
    let area = Rect::from_xy(0, 0, 1000, 1000);

    // Overhangs the bottom-right corner.
    let overhanging = RelativePlacement {
      left: 0.9,
      top: 0.8,
      width: 0.5,
      height: 0.5,
    };
    assert_eq!(
      overhanging.to_absolute(&area),
      Rect::from_xy(500, 500, 500, 500)
    );

    // Overhangs the top-left corner and is larger than the area.
    let oversized = RelativePlacement {
      left: -0.2,
      top: -0.1,
      width: 1.5,
      height: 0.3,
    };
    assert_eq!(
      oversized.to_absolute(&area),
      Rect::from_xy(0, 0, 1000, 300)
    );
  }

  #[test]
  fn relative_placement_requires_overlap_and_non_empty_area() {
    let area = Rect::from_xy(0, 0, 1000, 1000);

    let outside = Rect::from_xy(2000, 0, 100, 100);
    assert_eq!(RelativePlacement::from_absolute(&outside, &area), None);

    let empty_area = Rect::from_xy(0, 0, 0, 1000);
    let rect = Rect::from_xy(0, 0, 100, 100);
    assert_eq!(RelativePlacement::from_absolute(&rect, &empty_area), None);
  }
}
