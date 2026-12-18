use tokio::sync::mpsc;

use crate::{platform_impl, Dispatcher, WindowId};

/// Modifier key that activates a grab-and-move drag.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DragModifier {
  /// Either Alt key (but not `AltGr`, i.e. Ctrl+Alt).
  Alt,

  /// Either Windows key.
  Win,
}

/// Options for [`MouseDragHook::configure`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MouseDragOptions {
  /// Whether the hook is installed at all.
  pub enabled: bool,

  /// Modifier key that activates a drag.
  pub modifier: DragModifier,

  /// Whether modifier + right-drag resizes windows.
  pub resize_enabled: bool,
}

/// Lifecycle events for a hook-driven window drag.
#[derive(Clone, Copy, Debug)]
pub enum MouseDragEvent {
  /// A drag began on the given window (the cursor left the system drag
  /// threshold with the button held).
  Started { window_id: WindowId },

  /// The drag on the given window ended (button released, release
  /// lost, another button pressed, Esc, the window refused to move, or
  /// the hook was uninstalled mid-drag). Every `Started` is followed by
  /// exactly one `Ended`.
  Ended {
    window_id: WindowId,

    /// Whether the drag was cancelled with Esc. The window has then been
    /// moved back to its initial rect, and the drag should leave no
    /// trace (e.g. a tiling window returns to its original position).
    is_cancelled: bool,
  },
}

/// A hook for grab-and-move: holding a modifier key and left-dragging
/// anywhere on a managed window moves it. With resizing enabled,
/// right-dragging instead resizes the window from the nearest edge or
/// corner (picked from a 3x3 grid of the window). A modifier+click that
/// doesn't turn into a drag reaches the application unchanged.
///
/// Resize drags produce the same lifecycle events; the WM tells moves
/// and resizes apart by whether the window's size changed, as for native
/// drags.
///
/// Nothing is installed while the feature is disabled (see
/// [`MouseDragHook::configure`]). While enabled, the underlying system
/// mouse hook is only installed while the modifier is held or a drag
/// needs it, since every mouse event on the system goes through it.
///
/// The WM keeps the hook's set of managed window handles up to date;
/// unmanaged/ignored windows pass clicks through untouched, so window
/// rules (e.g. `ignore` for games) are respected automatically. Drag
/// lifecycle events are consumed via [`MouseDragHook::next_event`] so
/// the WM can apply the same interactive-drag handling as a native
/// title-bar drag.
///
/// # Platform-specific
///
/// Windows-only. On macOS this is an inert no-op that never yields
/// events.
#[derive(Debug)]
pub struct MouseDragHook {
  /// Sender handed to each installed hook. Kept here so the receiver
  /// never closes while no hook is installed.
  event_tx: mpsc::UnboundedSender<MouseDragEvent>,

  /// Receiver for outgoing drag lifecycle events.
  event_rx: mpsc::UnboundedReceiver<MouseDragEvent>,

  /// Dispatcher to install hooks on.
  dispatcher: Dispatcher,

  /// Latest set of managed window IDs, handed to newly installed hooks.
  managed_windows: Vec<WindowId>,

  /// Installed platform-specific hook, if enabled.
  inner: Option<platform_impl::MouseDragHook>,
}

impl MouseDragHook {
  /// Creates a new [`MouseDragHook`] without installing anything; call
  /// [`MouseDragHook::configure`] to enable it.
  #[must_use]
  pub fn new(dispatcher: &Dispatcher) -> Self {
    let (event_tx, event_rx) = mpsc::unbounded_channel();

    Self {
      event_tx,
      event_rx,
      dispatcher: dispatcher.clone(),
      managed_windows: Vec::new(),
      inner: None,
    }
  }

  /// Applies the options: installs the system hook when enabled and not
  /// yet installed, uninstalls it when disabled (ending any drag), and
  /// otherwise updates the installed hook in place.
  ///
  /// Returns an error if the hook can't be installed or uninstalled; the
  /// hook is then left uninstalled.
  pub fn configure(
    &mut self,
    options: MouseDragOptions,
  ) -> crate::Result<()> {
    if !options.enabled {
      return self.uninstall();
    }

    match &self.inner {
      Some(inner) => {
        inner.set_options(options);
        Ok(())
      }
      None => self.install(options),
    }
  }

  /// Like [`MouseDragHook::configure`], but always installs a fresh
  /// system hook when enabled. Recovers from Windows silently removing
  /// a hook that exceeded `LowLevelHooksTimeout`.
  pub fn reinstall(
    &mut self,
    options: MouseDragOptions,
  ) -> crate::Result<()> {
    if let Err(err) = self.uninstall() {
      tracing::warn!("Failed to uninstall mouse drag hook: {err}");
    }

    self.configure(options)
  }

  /// Gets whether the feature is enabled, i.e. the platform hook is set
  /// up (its system mouse hook may still be uninstalled while idle).
  #[must_use]
  pub fn is_enabled(&self) -> bool {
    self.inner.is_some()
  }

  /// Installs a new platform hook.
  fn install(&mut self, options: MouseDragOptions) -> crate::Result<()> {
    let inner = platform_impl::MouseDragHook::new(
      options,
      self.event_tx.clone(),
      &self.dispatcher,
    )?;

    inner.update_managed_windows(&self.managed_windows);
    self.inner = Some(inner);

    Ok(())
  }

  /// Uninstalls the platform hook, if installed.
  fn uninstall(&mut self) -> crate::Result<()> {
    match self.inner.take() {
      Some(mut inner) => inner.terminate(),
      None => Ok(()),
    }
  }

  /// Returns the next drag lifecycle event from the hook.
  ///
  /// This will block until an event is available.
  pub async fn next_event(&mut self) -> Option<MouseDragEvent> {
    self.event_rx.recv().await
  }

  /// Returns the next drag lifecycle event if one is already queued.
  pub fn try_next_event(&mut self) -> Option<MouseDragEvent> {
    self.event_rx.try_recv().ok()
  }

  /// Replaces the set of managed window IDs.
  pub fn update_managed_windows(&mut self, handles: &[WindowId]) {
    self.managed_windows.clear();
    self.managed_windows.extend_from_slice(handles);

    if let Some(inner) = &self.inner {
      inner.update_managed_windows(handles);
    }
  }

  /// Uninstalls the hook. Idempotent.
  pub fn terminate(&mut self) -> crate::Result<()> {
    self.uninstall()
  }
}
