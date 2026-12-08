use std::collections::{HashMap, VecDeque};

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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
  /// once the registry is over capacity.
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

    self.records.push_back(record);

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
