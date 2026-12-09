use wm_common::WmEvent;

use crate::{drag_preview::cancel_drag_preview, wm_state::WmState};

/// Pauses or unpauses the WM.
///
/// Pausing mid-drag cancels any drag preview, since drag events are
/// ignored while paused.
pub fn toggle_pause(state: &mut WmState) {
  let is_paused = !state.is_paused;

  if is_paused {
    if let Err(err) = cancel_drag_preview(state) {
      tracing::warn!("Failed to cancel drag preview: {err}");
    }
  }

  state.is_paused = is_paused;

  // Redraw full container tree on unpause.
  if !is_paused {
    state
      .pending_sync
      .queue_container_to_redraw(state.root_container.clone());
  }

  state.emit_event(WmEvent::PauseChanged { is_paused });
}
