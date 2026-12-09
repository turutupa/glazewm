//! Live reflow preview while a tiling window is dragged.
//!
//! The dragged window stays a tiling window for the whole drag. When the
//! committed target changes, it's moved in the tree to that target and
//! the other windows are redrawn, while the dragged window itself is
//! never redrawn (it keeps following the cursor). On drop it's laid out
//! normally; on cancel, the tree is restored exactly.
//!
//! Snapshots: the frozen layouts are taken once, at drag start, for
//! every displayed workspace (with the dragged window taken out). They
//! are only re-taken if the tree changed under the drag (e.g. another
//! window opened or closed), in which case the current position becomes
//! the new origin.

use std::{collections::HashSet, time::Instant};

use anyhow::Context;
use tracing::{info, warn};
use uuid::Uuid;
use wm_common::{GapsConfig, TilingDirection, WmEvent};
use wm_platform::Point;

use super::{
  checkpoint::TreeCheckpoint,
  drop_target::{
    DropLayout, DropNode, DropNodeKind, DropPlacement, DropTarget,
    Hysteresis,
  },
  placement::{
    apply_layout_sizes, attach_dragged_window, containers_by_id,
    detach_dragged_window, displayed_layouts, layout_matches_tree,
    refocus_dragged_window,
  },
  tracker::{PreviewTarget, PreviewTracker, DEFAULT_DWELL},
};
use crate::{
  commands::container::attach_container,
  models::{Container, TilingWindow, Workspace},
  traits::{CommonGetters, TilingDirectionGetters, WindowGetters},
  wm_state::WmState,
};

/// State of an in-progress drag preview.
#[derive(Debug)]
pub struct DragPreview {
  /// ID of the dragged window.
  window_id: Uuid,

  /// Exact snapshot of the tree with the window at its origin.
  checkpoint: TreeCheckpoint,

  /// Frozen layouts of the displayed workspaces without the window.
  layouts: Vec<DropLayout>,

  /// Decides when the committed target changes.
  tracker: PreviewTracker,

  /// Whether the window had focus at drag start.
  had_focus: bool,

  /// ID of the monitor the window started on.
  origin_monitor_id: Uuid,
}

impl DragPreview {
  /// Gets the ID of the dragged window.
  #[must_use]
  pub fn window_id(&self) -> Uuid {
    self.window_id
  }

  /// Gets when the preview should be re-evaluated even without cursor
  /// movement (a pending target's dwell passing).
  #[must_use]
  pub fn deadline(&self) -> Option<Instant> {
    self.tracker.deadline()
  }

  /// Gets the workspaces touched by the preview.
  fn workspaces(&self) -> &[Workspace] {
    self.checkpoint.workspaces()
  }
}

/// Finds a node and its parent in a layout.
fn find_with_parent<'a>(
  node: &'a DropNode,
  id: Uuid,
  parent: Option<&'a DropNode>,
) -> Option<(Option<&'a DropNode>, &'a DropNode)> {
  if node.id == id {
    return Some((parent, node));
  }

  node
    .children
    .iter()
    .find_map(|child| find_with_parent(child, id, Some(node)))
}

/// Where the window was, relative to its parent, before it was taken
/// out.
struct OriginSlot {
  /// The original parent.
  parent: Container,

  /// Tiling direction of the original parent.
  parent_direction: TilingDirection,

  /// IDs of the window's tiling siblings, in order.
  sibling_ids: Vec<Uuid>,

  /// Number of tiling siblings before the window.
  index: usize,
}

impl OriginSlot {
  /// Records the window's slot.
  fn of(window: &TilingWindow) -> anyhow::Result<Self> {
    let parent = window.parent().context("No parent.")?;

    Ok(Self {
      parent_direction: parent
        .as_direction_container()?
        .tiling_direction(),
      sibling_ids: window.tiling_siblings().map(|s| s.id()).collect(),
      index: window
        .prev_siblings()
        .filter(|sibling| sibling.as_tiling_container().is_ok())
        .count(),
      parent,
    })
  }

  /// Gets the drop target that recreates this slot in the frozen
  /// layouts, if there is one. Must be called with the window taken out.
  fn drop_target(
    &self,
    workspace_id: Uuid,
    layouts: &[DropLayout],
  ) -> Option<DropTarget> {
    let layout = layouts
      .iter()
      .find(|layout| layout.workspace.id == workspace_id)?;

    if !self.parent.is_detached() {
      // The parent survived: the slot is an insert, as long as its
      // children weren't restructured by flattening.
      let (_, parent) =
        find_with_parent(&layout.workspace, self.parent.id(), None)?;

      let child_ids = parent
        .children
        .iter()
        .map(|child| child.id)
        .collect::<Vec<_>>();

      return (child_ids == self.sibling_ids
        && parent.tiling_direction == self.parent_direction)
        .then_some(DropTarget {
          workspace_id,
          placement: DropPlacement::Insert {
            parent_id: self.parent.id(),
            index: self.index,
          },
        });
    }

    // The parent was a split container with one other child, flattened
    // when the window was taken out: the slot splits that sibling.
    let [sibling_id] = self.sibling_ids.as_slice() else {
      return None;
    };

    let (grandparent, sibling) =
      find_with_parent(&layout.workspace, *sibling_id, None)?;

    let is_same_split = sibling.kind == DropNodeKind::Window
      && grandparent.is_some_and(|grandparent| {
        grandparent.tiling_direction.inverse() == self.parent_direction
      });

    is_same_split.then_some(DropTarget {
      workspace_id,
      placement: DropPlacement::Split {
        anchor_id: *sibling_id,
        tiling_direction: self.parent_direction.clone(),
        after: self.index == 1,
      },
    })
  }
}

/// Puts the window back in the tree if a failed step left it detached,
/// at the end of its origin workspace.
fn ensure_attached(
  window: &TilingWindow,
  checkpoint: &TreeCheckpoint,
  state: &WmState,
) -> anyhow::Result<()> {
  if !window.is_detached() {
    return Ok(());
  }

  let workspace = checkpoint
    .workspaces()
    .iter()
    .find(|workspace| !workspace.is_detached())
    .cloned()
    .or_else(|| {
      state
        .monitors()
        .first()
        .and_then(crate::models::Monitor::displayed_workspace)
    })
    .context("No workspace to put the dragged window back in.")?;

  attach_container(&window.clone().into(), &workspace.into(), None)
}

/// Restores the checkpoint, re-attaching the window first if needed.
fn restore_origin(
  window: &TilingWindow,
  checkpoint: &TreeCheckpoint,
  state: &WmState,
) -> anyhow::Result<()> {
  ensure_attached(window, checkpoint, state)?;
  checkpoint.restore()
}

/// Snapshots the tree around the dragged window at its current
/// position: an exact checkpoint, and the frozen layouts of every
/// displayed workspace without the window. The tree is left unchanged.
fn capture(
  window: &TilingWindow,
  state: &WmState,
) -> anyhow::Result<DragPreview> {
  let workspace =
    window.workspace().context("Window has no workspace.")?;
  let monitor =
    workspace.monitor().context("Workspace has no monitor.")?;
  let checkpoint =
    TreeCheckpoint::capture(&state.root_container, &workspace);
  let origin_slot = OriginSlot::of(window)?;

  let had_focus = state
    .focused_container()
    .is_some_and(|focused| focused.id() == window.id());

  // Take the window out to see the other windows' layout, then put
  // everything back exactly.
  let snapshot = detach_dragged_window(window).and_then(|()| {
    let layouts = displayed_layouts(state)?;
    let origin_equivalent =
      origin_slot.drop_target(workspace.id(), &layouts);
    Ok((layouts, origin_equivalent))
  });

  restore_origin(window, &checkpoint, state)?;
  let (layouts, origin_equivalent) = snapshot?;

  Ok(DragPreview {
    window_id: window.id(),
    checkpoint,
    layouts,
    tracker: PreviewTracker::new(
      origin_equivalent,
      DEFAULT_DWELL,
      Hysteresis::DEFAULT,
    ),
    had_focus,
    origin_monitor_id: monitor.id(),
  })
}

/// Gets the dragged window of the preview, if it's still a dragged tiling
/// window.
fn preview_window(state: &WmState) -> Option<TilingWindow> {
  let window_id = state.drag_preview.as_ref()?.window_id();

  state
    .container_by_id(window_id)
    .and_then(|container| container.as_tiling_window().cloned())
    .filter(|window| window.active_drag().is_some())
}

/// Moves the window to a preview target.
///
/// On error, the window may be detached; see `ensure_attached`.
fn apply_target(
  preview: &mut DragPreview,
  target: &PreviewTarget,
  window: &TilingWindow,
  state: &WmState,
  gaps_config: &GapsConfig,
) -> anyhow::Result<()> {
  let drop_target = match target {
    PreviewTarget::Origin => {
      return restore_origin(window, &preview.checkpoint, state);
    }
    PreviewTarget::Drop(drop_target) => drop_target,
  };

  let target_workspace = state
    .container_by_id(drop_target.workspace_id)
    .and_then(|container| container.as_workspace().cloned())
    .context("Drop target workspace no longer exists.")?;

  // Cheap check before touching the tree: windows opened or closed
  // since the snapshot make the frozen layouts stale.
  let is_any_stale = preview
    .layouts
    .iter()
    .any(|layout| !has_same_windows(layout, window.id(), state));

  if is_any_stale {
    anyhow::bail!("Windows changed since the drag started.");
  }

  // Capture a workspace before the preview first changes it, so it can
  // be restored on cancel.
  preview.checkpoint.add_workspace(&target_workspace);

  let slot = (window.parent(), window.index());
  detach_dragged_window(window)?;

  let result = (|| {
    // With the window out, the tree is in its "others only" shape
    // again. Reset the other windows' sizes to the snapshot, so repeated
    // previews don't accumulate rounding drift.
    let containers = containers_by_id(state);
    let mut is_target_intact = false;

    for layout in &preview.layouts {
      if layout_matches_tree(&layout.workspace, &containers) {
        apply_layout_sizes(&layout.workspace, &containers);
        is_target_intact |=
          layout.workspace.id == drop_target.workspace_id;
      }
    }

    if !is_target_intact {
      anyhow::bail!("Workspace layout changed since the drag started.");
    }

    attach_dragged_window(window, drop_target, &containers, gaps_config)
  })();

  // On failure, put the window back in its previous slot if that still
  // exists.
  if result.is_err() {
    if let (Some(parent), index) = slot {
      if !parent.is_detached() {
        attach_container(&window.clone().into(), &parent, Some(index))?;
      }
    }
  }

  result?;
  refocus_dragged_window(window, preview.had_focus);

  Ok(())
}

/// Gets whether a frozen layout's workspace still holds the same tiling
/// windows (ignoring the dragged window).
fn has_same_windows(
  layout: &DropLayout,
  window_id: Uuid,
  state: &WmState,
) -> bool {
  let mut layout_ids = HashSet::new();
  layout.workspace.visit(&mut |node| {
    if node.kind == DropNodeKind::Window {
      layout_ids.insert(node.id);
    }
  });

  let Some(workspace) = state.container_by_id(layout.workspace.id) else {
    return false;
  };

  let live_ids = workspace
    .descendants()
    .filter(|container| {
      container.is_tiling_window() && container.id() != window_id
    })
    .map(|container| container.id())
    .collect::<HashSet<_>>();

  live_ids == layout_ids
}

/// Queues the workspaces touched by the preview for redraw. The dragged
/// window itself is skipped while the preview is active (see
/// `WmState::windows_to_redraw`).
fn queue_redraw(preview: &DragPreview, state: &mut WmState) {
  for workspace in preview.workspaces() {
    if !workspace.is_detached() {
      state
        .pending_sync
        .queue_containers_to_redraw(workspace.tiling_children());
    }
  }
}

/// Starts a drag preview for a tiling window that started being moved.
///
/// The committed target starts at the window's origin, so nothing moves
/// until the cursor clearly enters another zone.
pub fn start_drag_preview(
  window: &TilingWindow,
  state: &mut WmState,
) -> anyhow::Result<()> {
  info!("Starting drag preview: {}", window.as_window_container()?);

  let preview = capture(window, state)?;
  state.drag_preview = Some(preview);

  Ok(())
}

/// Feeds the cursor position to the drag preview, moving the window in
/// the tree if the committed target changes.
///
/// If the tree changed under the drag so the target can't be applied,
/// the window goes back to its origin (when possible) and the preview is
/// re-snapshotted from there. Returns an error (with the preview ended
/// and the window still in the tree) only if that fails too; the caller
/// should then fall back to a drag without preview.
pub fn update_drag_preview(
  cursor: &Point,
  now: Instant,
  state: &mut WmState,
  gaps_config: &GapsConfig,
) -> anyhow::Result<()> {
  let Some(window) = preview_window(state) else {
    // The window was unmanaged, minimized or made non-tiling.
    state.drag_preview = None;
    return Ok(());
  };

  let Some(mut preview) = state.drag_preview.take() else {
    return Ok(());
  };

  let Some(target) = preview.tracker.update(&preview.layouts, cursor, now)
  else {
    state.drag_preview = Some(preview);
    return Ok(());
  };

  info!("Drag preview target: {target:?}");

  let result =
    apply_target(&mut preview, &target, &window, state, gaps_config);
  queue_redraw(&preview, state);

  if let Err(err) = result {
    warn!("Drag preview failed, re-snapshotting: {err}");

    if restore_origin(&window, &preview.checkpoint, state).is_err() {
      ensure_attached(&window, &preview.checkpoint, state)?;
    }

    let recaptured = capture(&window, state)?;
    queue_redraw(&recaptured, state);
    state.drag_preview = Some(recaptured);
    return Ok(());
  }

  state.drag_preview = Some(preview);
  Ok(())
}

/// Ends the drag preview with a drop at the cursor: the window stays at
/// the target and is laid out normally.
///
/// With no valid target under the cursor (off screen), the drop is
/// treated as a cancel. Without a cursor position (`None`), the shown
/// target is kept.
pub fn finish_drag_preview(
  cursor: Option<&Point>,
  state: &mut WmState,
  gaps_config: &GapsConfig,
) -> anyhow::Result<()> {
  let window = preview_window(state);

  let Some(mut preview) = state.drag_preview.take() else {
    return Ok(());
  };

  let Some(window) = window else {
    return Ok(());
  };

  window.set_active_drag(None);

  let shown = preview.tracker.committed().clone();
  let target = match cursor {
    Some(cursor) => preview
      .tracker
      .settle(&preview.layouts, cursor)
      .unwrap_or(PreviewTarget::Origin),
    None => shown.clone(),
  };

  info!("Drag preview dropped at: {target:?}");

  if target != shown {
    if let Err(err) =
      apply_target(&mut preview, &target, &window, state, gaps_config)
    {
      warn!("Failed to drop at the previewed target: {err}");

      if restore_origin(&window, &preview.checkpoint, state).is_err() {
        ensure_attached(&window, &preview.checkpoint, state)?;
      }
    }
  }

  queue_redraw(&preview, state);
  state.pending_sync.queue_container_to_redraw(window.clone());

  // Adjust for DPI if the window ends up on another monitor.
  let origin_monitor = state.container_by_id(preview.origin_monitor_id);
  if let (Some(monitor), Some(origin_monitor)) =
    (window.monitor(), origin_monitor)
  {
    if monitor.id() != origin_monitor.id()
      && monitor
        .has_dpi_difference(&origin_monitor)
        .is_ok_and(|is_different| is_different)
    {
      window.set_has_pending_dpi_adjustment(true);
    }
  }

  if target != PreviewTarget::Origin && window.has_focus(None) {
    state.emit_event(WmEvent::FocusedContainerMoved {
      focused_container: window.to_dto()?,
    });
  }

  Ok(())
}

/// Ends the drag preview by restoring the window's original position in
/// the tree, including sizes.
///
/// If the tree changed under the drag so it can't be restored exactly,
/// the window is left where it is.
pub fn cancel_drag_preview(state: &mut WmState) -> anyhow::Result<()> {
  let Some(preview) = state.drag_preview.take() else {
    return Ok(());
  };

  let window = state
    .container_by_id(preview.window_id)
    .and_then(|container| container.as_tiling_window().cloned());

  let Some(window) = window else {
    return Ok(());
  };

  info!("Cancelling drag preview: {}", window.as_window_container()?);
  window.set_active_drag(None);

  if let Err(err) = restore_origin(&window, &preview.checkpoint, state) {
    warn!("Can't restore the dragged window's original position: {err}");
    ensure_attached(&window, &preview.checkpoint, state)?;
  }

  queue_redraw(&preview, state);
  state.pending_sync.queue_container_to_redraw(window);

  Ok(())
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use tokio::sync::mpsc;
  use wm_common::ActiveDrag;
  use wm_platform::{Dispatcher, Rect};

  use super::*;
  use crate::{
    commands::container::attach_container,
    models::{Monitor, SplitContainer},
    traits::{PositionGetters, TilingSizeGetters},
  };

  /// Builds a WM state with one monitor whose displayed workspace has
  /// the given tiling children.
  fn state_with(
    direction: TilingDirection,
    children: Vec<crate::models::TilingContainer>,
  ) -> (WmState, Workspace) {
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);

    let workspace = Workspace::mock()
      .tiling_direction(direction)
      .tiling_containers(children)
      .call();
    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();
    attach_container(
      &monitor.into(),
      &state.root_container.clone().into(),
      None,
    )
    .expect("Monitor should attach.");

    (state, workspace)
  }

  /// Marks a window as being dragged.
  fn drag(window: &TilingWindow) {
    window.set_active_drag(Some(ActiveDrag {
      operation: None,
      is_from_floating: false,
      initial_position: Rect::from_xy(0, 0, 0, 0),
    }));
  }

  /// Describes the tree under a container, e.g. `H[a V[b c]]`, with
  /// tiling sizes rounded to 2 decimals for windows.
  fn describe(container: &Container, names: &[(Uuid, &str)]) -> String {
    match container.as_direction_container() {
      Ok(direction) => {
        let prefix = match direction.tiling_direction() {
          TilingDirection::Horizontal => "H",
          TilingDirection::Vertical => "V",
        };

        let children = container
          .children()
          .iter()
          .map(|child| describe(child, names))
          .collect::<Vec<_>>()
          .join(" ");

        format!("{prefix}[{children}]")
      }
      Err(_) => names
        .iter()
        .find(|(id, _)| *id == container.id())
        .map_or("?", |(_, name)| *name)
        .to_string(),
    }
  }

  /// IDs of the windows that would be redrawn, sorted and deduplicated.
  fn redraw_ids(state: &WmState) -> Vec<Uuid> {
    let mut ids = state
      .windows_to_redraw()
      .iter()
      .map(CommonGetters::id)
      .collect::<Vec<_>>();
    ids.sort();
    ids.dedup();
    ids
  }

  /// Sizes of the given windows.
  fn sizes(windows: &[&TilingWindow]) -> Vec<f32> {
    windows.iter().map(|window| window.tiling_size()).collect()
  }

  /// Three windows `a`, `x` (dragged), `b` side by side, with uneven
  /// sizes.
  fn three_windows() -> (WmState, Workspace, [TilingWindow; 3]) {
    let a = TilingWindow::mock().tiling_size(0.5).call();
    let x = TilingWindow::mock().tiling_size(0.3).call();
    let b = TilingWindow::mock().tiling_size(0.2).call();

    let (state, workspace) = state_with(
      TilingDirection::Horizontal,
      vec![a.clone().into(), x.clone().into(), b.clone().into()],
    );

    drag(&x);
    (state, workspace, [a, x, b])
  }

  /// Feeds a resting cursor long enough for any target to commit.
  fn rest_at(
    cursor: &Point,
    t0: Instant,
    state: &mut WmState,
    config: &GapsConfig,
  ) {
    for ms in [0, 50, 100, 200] {
      update_drag_preview(
        cursor,
        t0 + Duration::from_millis(ms),
        state,
        config,
      )
      .expect("Update should work.");
    }
  }

  #[test]
  fn start_leaves_tree_unchanged() {
    let (mut state, workspace, [a, x, b]) = three_windows();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
    let before = sizes(&[&a, &x, &b]);

    start_drag_preview(&x, &mut state).expect("Start should work.");

    assert_eq!(describe(&workspace.clone().into(), &names), "H[a x b]");
    assert_eq!(sizes(&[&a, &x, &b]), before);
    assert_eq!(
      state.drag_preview.as_ref().map(DragPreview::window_id),
      Some(x.id())
    );
    assert_eq!(redraw_ids(&state), Vec::<Uuid>::new());
  }

  #[test]
  fn preview_moves_window_and_cancel_restores_exactly() {
    let config = GapsConfig::default();
    let (mut state, workspace, [a, x, b]) = three_windows();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
    let before = sizes(&[&a, &x, &b]);

    start_drag_preview(&x, &mut state).expect("Start should work.");

    // Far left edge of the screen: insert before `a`.
    let rect = workspace.to_rect().expect("Workspace has a rect.");
    let left = Point {
      x: rect.left + 60,
      y: rect.center_point().y,
    };
    rest_at(&left, Instant::now(), &mut state, &config);
    assert_eq!(describe(&workspace.clone().into(), &names), "H[x a b]");

    // Only the other windows are redrawn during the preview; the dragged
    // window follows the cursor.
    let mut others = vec![a.id(), b.id()];
    others.sort();
    assert_eq!(redraw_ids(&state), others);

    cancel_drag_preview(&mut state).expect("Cancel should work.");

    assert_eq!(describe(&workspace.clone().into(), &names), "H[a x b]");
    assert_eq!(sizes(&[&a, &x, &b]), before);
    assert!(state.drag_preview.is_none());
    assert!(x.active_drag().is_none());
  }

  #[test]
  fn split_preview_and_return_to_origin() {
    let config = GapsConfig::default();
    let (mut state, workspace, [a, x, b]) = three_windows();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
    let before = sizes(&[&a, &x, &b]);
    let t0 = Instant::now();

    start_drag_preview(&x, &mut state).expect("Start should work.");

    // Top of `a`: split it vertically with `x` on top.
    let a_rect = a.to_rect().expect("Window has a rect.");
    let top_of_a = Point {
      x: a_rect.center_point().x,
      y: a_rect.top + 40,
    };
    rest_at(&top_of_a, t0, &mut state, &config);
    assert_eq!(describe(&workspace.clone().into(), &names), "H[V[x a] b]");

    // Back between `a` and `b` (the origin slot): exact restore.
    let origin_point = Point {
      x: a_rect.right,
      y: a_rect.center_point().y,
    };
    rest_at(
      &origin_point,
      t0 + Duration::from_secs(1),
      &mut state,
      &config,
    );
    assert_eq!(describe(&workspace.clone().into(), &names), "H[a x b]");
    assert_eq!(sizes(&[&a, &x, &b]), before);
  }

  #[test]
  fn drop_keeps_previewed_target() {
    let config = GapsConfig::default();
    let (mut state, workspace, [a, x, b]) = three_windows();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];

    start_drag_preview(&x, &mut state).expect("Start should work.");

    let rect = workspace.to_rect().expect("Workspace has a rect.");
    let right = Point {
      x: rect.right - 60,
      y: rect.center_point().y,
    };
    rest_at(&right, Instant::now(), &mut state, &config);
    assert_eq!(describe(&workspace.clone().into(), &names), "H[a b x]");

    finish_drag_preview(Some(&right), &mut state, &config)
      .expect("Finish should work.");

    assert_eq!(describe(&workspace.clone().into(), &names), "H[a b x]");
    assert!(state.drag_preview.is_none());
    assert!(x.active_drag().is_none());
    // The dropped window is laid out normally.
    assert!(state
      .windows_to_redraw()
      .iter()
      .any(|window| window.id() == x.id()));
    let total: f32 = workspace
      .tiling_children()
      .map(|child| crate::traits::TilingSizeGetters::tiling_size(&child))
      .sum();
    assert!((total - 1.0).abs() < 0.001);
  }

  #[test]
  fn drop_without_target_restores_origin() {
    let config = GapsConfig::default();
    let (mut state, workspace, [a, x, b]) = three_windows();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];

    start_drag_preview(&x, &mut state).expect("Start should work.");

    let rect = workspace.to_rect().expect("Workspace has a rect.");
    let left = Point {
      x: rect.left + 60,
      y: rect.center_point().y,
    };
    rest_at(&left, Instant::now(), &mut state, &config);
    assert_eq!(describe(&workspace.clone().into(), &names), "H[x a b]");

    // Released off screen: no valid target.
    finish_drag_preview(
      Some(&Point { x: -5000, y: -5000 }),
      &mut state,
      &config,
    )
    .expect("Finish should work.");

    assert_eq!(describe(&workspace.clone().into(), &names), "H[a x b]");
  }

  #[test]
  fn cancel_restores_flattened_split() {
    // H[a V[x b]]: taking `x` out flattens the split; cancel brings back
    // the same split container.
    let config = GapsConfig::default();
    let a = TilingWindow::mock().tiling_size(0.6).call();
    let x = TilingWindow::mock().tiling_size(0.7).call();
    let b = TilingWindow::mock().tiling_size(0.3).call();
    let split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![x.clone().into(), b.clone().into()])
      .call();
    let (mut state, workspace) = state_with(
      TilingDirection::Horizontal,
      vec![a.clone().into(), split.clone().into()],
    );
    split.set_tiling_size(0.4);
    a.set_tiling_size(0.6);
    drag(&x);
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
    let before = sizes(&[&a, &x, &b]);

    start_drag_preview(&x, &mut state).expect("Start should work.");

    let rect = workspace.to_rect().expect("Workspace has a rect.");
    let left = Point {
      x: rect.left + 60,
      y: rect.center_point().y,
    };
    rest_at(&left, Instant::now(), &mut state, &config);
    assert_eq!(describe(&workspace.clone().into(), &names), "H[x a b]");

    cancel_drag_preview(&mut state).expect("Cancel should work.");

    assert_eq!(describe(&workspace.clone().into(), &names), "H[a V[x b]]");
    assert_eq!(x.parent().map(|parent| parent.id()), Some(split.id()));
    assert_eq!(sizes(&[&a, &x, &b]), before);
    assert!((split.tiling_size() - 0.4).abs() < f32::EPSILON);
  }

  #[test]
  fn origin_of_flattened_split_is_recognised() {
    // H[a V[x b]]: the origin is "split `b`, `x` on top".
    let a = TilingWindow::mock().tiling_size(0.5).call();
    let x = TilingWindow::mock().tiling_size(0.5).call();
    let b = TilingWindow::mock().tiling_size(0.5).call();
    let split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![x.clone().into(), b.clone().into()])
      .call();
    let (mut state, workspace) = state_with(
      TilingDirection::Horizontal,
      vec![a.clone().into(), split.into()],
    );
    drag(&x);

    start_drag_preview(&x, &mut state).expect("Start should work.");

    let preview = state.drag_preview.as_ref().expect("Preview is active.");
    let expected = DropTarget {
      workspace_id: workspace.id(),
      placement: DropPlacement::Split {
        anchor_id: b.id(),
        tiling_direction: TilingDirection::Vertical,
        after: false,
      },
    };
    let mut tracker = preview.tracker.clone();
    let b_rect = preview
      .layouts
      .iter()
      .find_map(|layout| find_with_parent(&layout.workspace, b.id(), None))
      .map(|(_, node)| node.rect.clone())
      .expect("Window `b` is in the layout.");
    let top_of_b = Point {
      x: b_rect.center_point().x,
      y: b_rect.top + 40,
    };

    // Resting on the top of `b` maps to the origin: nothing changes.
    let layouts = preview.layouts.clone();
    for ms in [0, 100, 200] {
      assert_eq!(
        tracker.update(
          &layouts,
          &top_of_b,
          Instant::now() + Duration::from_millis(ms)
        ),
        None
      );
    }
    assert_eq!(
      super::super::drop_target::drop_target_at(&layouts, &top_of_b),
      Some(expected)
    );
  }

  #[test]
  fn unmanaged_window_ends_preview() {
    let config = GapsConfig::default();
    let (mut state, _workspace, [_a, x, _b]) = three_windows();

    start_drag_preview(&x, &mut state).expect("Start should work.");

    // The dragged window stops being dragged (e.g. it was replaced).
    x.set_active_drag(None);
    update_drag_preview(
      &Point { x: 0, y: 0 },
      Instant::now(),
      &mut state,
      &config,
    )
    .expect("Update should work.");

    assert!(state.drag_preview.is_none());
  }

  #[test]
  fn changed_tree_recaptures_at_origin() {
    let config = GapsConfig::default();
    let (mut state, workspace, [a, x, b]) = three_windows();

    start_drag_preview(&x, &mut state).expect("Start should work.");

    // Another window is opened mid-drag.
    let c = TilingWindow::mock().call();
    attach_container(&c.clone().into(), &workspace.clone().into(), None)
      .expect("Attach should work.");
    let names =
      [(a.id(), "a"), (x.id(), "x"), (b.id(), "b"), (c.id(), "c")];

    let rect = workspace.to_rect().expect("Workspace has a rect.");
    let left = Point {
      x: rect.left + 60,
      y: rect.center_point().y,
    };
    rest_at(&left, Instant::now(), &mut state, &config);

    // The stale target was refused; the window stays at its origin and
    // the preview continues from a fresh snapshot.
    assert_eq!(describe(&workspace.clone().into(), &names), "H[a x b c]");
    assert!(state.drag_preview.is_some());

    rest_at(
      &left,
      Instant::now() + Duration::from_secs(1),
      &mut state,
      &config,
    );
    assert_eq!(describe(&workspace.clone().into(), &names), "H[x a b c]");
  }
}
