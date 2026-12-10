use uuid::Uuid;

/// A tiling window zoomed to fill its monitor, over the other windows of
/// its workspace, while keeping its place in the layout.
///
/// Each workspace has at most one zoom.
#[derive(Clone, Debug, PartialEq)]
pub struct Zoom {
  /// ID of the zoomed tiling window.
  pub window_id: Uuid,

  /// Whether the window is maximized (filling the monitor's working area,
  /// leaving the taskbar visible) instead of covering the whole monitor.
  ///
  /// # Platform-specific
  ///
  /// - **Windows**: The OS maximizes the window if it has a maximize
  ///   button, so it looks like any maximized window.
  pub maximized: bool,

  /// Tiling windows of the workspace when the zoom started. A tiling
  /// window joining the workspace afterwards ends the zoom.
  pub tiling_window_ids: Vec<Uuid>,
}
