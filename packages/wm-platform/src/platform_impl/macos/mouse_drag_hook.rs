use tokio::sync::mpsc;

use crate::{Dispatcher, MouseDragEvent, MouseDragOptions, WindowId};

/// Inert macOS stand-in for the Windows mouse drag hook.
///
/// Grab-and-move relies on `WH_MOUSE_LL` (a Windows-only mechanism), so
/// this stub accepts all calls and never sends an event.
#[derive(Debug)]
pub struct MouseDragHook {
  _event_tx: mpsc::UnboundedSender<MouseDragEvent>,
}

impl MouseDragHook {
  /// Creates the inert stub.
  #[allow(clippy::unnecessary_wraps)]
  pub fn new(
    _options: MouseDragOptions,
    event_tx: mpsc::UnboundedSender<MouseDragEvent>,
    _dispatcher: &Dispatcher,
  ) -> crate::Result<Self> {
    Ok(Self {
      _event_tx: event_tx,
    })
  }

  /// Ignores option updates.
  pub fn set_options(&self, _options: MouseDragOptions) {}

  /// Ignores managed window updates.
  pub fn update_managed_windows(&self, _handles: &[WindowId]) {}

  /// Does nothing; there is nothing to uninstall.
  #[allow(clippy::unnecessary_wraps)]
  pub fn terminate(&mut self) -> crate::Result<()> {
    Ok(())
  }
}
