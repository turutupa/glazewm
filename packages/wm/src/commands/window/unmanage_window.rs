use anyhow::Context;
use wm_common::{WindowState, WmEvent};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;

use crate::{
  commands::container::{
    detach_container, flatten_child_split_containers,
    set_focused_descendant,
  },
  drag_preview::cancel_drag_preview,
  models::WindowContainer,
  traits::{CommonGetters, WindowGetters},
  wm_state::WmState,
};

#[allow(clippy::needless_pass_by_value)]
pub fn unmanage_window(
  window: WindowContainer,
  state: &mut WmState,
) -> anyhow::Result<()> {
  // A window closing mid-drag first goes back to its original position,
  // so the others reflow from the layout they had before the drag.
  if state.drag_preview_window_id() == Some(window.id()) {
    if let Err(err) = cancel_drag_preview(state) {
      tracing::warn!("Failed to cancel drag preview: {err}");
    }
  }

  // Create iterator of parent, grandparent, and great-grandparent.
  let ancestors = window.ancestors().take(3).collect::<Vec<_>>();

  // Get container to switch focus to after the window has been removed.
  let focus_target = state.focus_target_after_removal(&window.clone());

  // Clear the insertion target, since it's no longer needed. This isn't a
  // reference cycle (the target container doesn't reference the window),
  // but it releases the target container right away instead of when the
  // last reference to the detached window is dropped.
  if let WindowContainer::NonTilingWindow(ref non_tiling) = window {
    non_tiling.set_insertion_target(None);
  }

  detach_container(window.clone().into())?;
  state.scratchpads.remove(window.id());

  // A window on a hidden workspace is cloaked. If its app hides it (e.g.
  // to the tray) and shows it again later, it would stay cloaked: shown
  // by its app but invisible, and never managed again, since cloaked
  // windows aren't managed.
  #[cfg(target_os = "windows")]
  if window.native().is_cloaked_by_wm() {
    if let Err(err) = window.native().set_cloaked(false) {
      tracing::warn!("Failed to uncloak unmanaged window: {err}");
    }
  }
  state.cursor.forget_position(window.id());
  state.screen_filling_windows.remove(&window.id());

  // After detaching the container, flatten any redundant split containers.
  // For example, in the layout V[1 H[2]] where container 1 is detached to
  // become V[H[2]], this will then need to be flattened to V[2].
  for ancestor in ancestors.iter().rev() {
    flatten_child_split_containers(ancestor)?;
  }

  state.emit_event(WmEvent::WindowUnmanaged {
    unmanaged_id: window.id(),
    #[allow(clippy::cast_possible_wrap, clippy::unnecessary_cast)]
    unmanaged_handle: window.native().id().0 as isize,
  });

  // Reassign focus to suitable target.
  if let Some(focus_target) = focus_target {
    set_focused_descendant(&focus_target, None);
    state.pending_sync.queue_focus_change();
    state.unmanaged_or_minimized_timestamp =
      Some(std::time::Instant::now());
  }

  // Sibling containers need to be redrawn if the window was tiling.
  if window.state() == WindowState::Tiling {
    let ancestor_to_redraw = ancestors
      .into_iter()
      .find(|ancestor| !ancestor.is_detached())
      .context("No ancestor to redraw.")?;

    state
      .pending_sync
      .queue_containers_to_redraw(ancestor_to_redraw.tiling_children());
  }

  Ok(())
}
