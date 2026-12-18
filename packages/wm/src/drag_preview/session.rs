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
//! are re-taken, without moving the window, when the displayed
//! workspaces change or when windows open or close in a workspace the
//! next target involves. The exact checkpoint of the origin is kept as
//! long as it can still be restored; otherwise the current position
//! becomes the new origin.
//!
//! The preview only changes workspace subtrees: the focused monitor and
//! the displayed workspaces are never touched until the drop, so a
//! workspace switch or focus change made mid-drag is never undone.

use std::{collections::HashSet, time::Instant};

use anyhow::Context;
use tracing::{info, warn};
use uuid::Uuid;
use wm_common::{GapsConfig, TilingDirection, TilingLayout, WmEvent};
use wm_platform::{Point, Rect};

use super::{
  checkpoint::TreeCheckpoint,
  drop_target::{
    DropLayout, DropNode, DropNodeKind, DropPlacement, DropTarget,
    Hysteresis,
  },
  grab_move::{edge_room, thresholds, GrabDirection, GrabMoves},
  placement::{
    apply_layout_sizes, attach_dragged_window, containers_by_id,
    detach_dragged_window, displayed_layouts, layout_matches_tree,
    refocus_in_workspace,
  },
  tracker::{OriginZone, PreviewTarget, PreviewTracker, DEFAULT_DWELL},
};
use crate::{
  commands::container::{attach_container, set_focused_descendant},
  models::{Container, TilingWindow, Workspace},
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters, WindowGetters,
  },
  wm_state::WmState,
};

/// State of an in-progress drag preview.
#[derive(Debug)]
pub struct DragPreview {
  /// The dragged window.
  ///
  /// Kept as a handle rather than an ID so that checking the preview's
  /// validity doesn't need a search of the whole tree. The window
  /// changing state (e.g. to floating) replaces this container with a new
  /// one, which leaves this handle detached.
  window: TilingWindow,

  /// Exact snapshot of the touched workspaces with the window at its
  /// origin.
  checkpoint: TreeCheckpoint,

  /// Workspace the window started in.
  origin_workspace: Workspace,

  /// The window's rect at its origin, with its direction targets.
  origin_zone: OriginZone,

  /// Cursor position when the drag started.
  grab_point: Point,

  /// Frozen layouts of the displayed workspaces without the window.
  layouts: Vec<DropLayout>,

  /// Decides when the committed target changes.
  tracker: PreviewTracker,

  /// Whether the window had focus at drag start.
  had_focus: bool,

  /// ID of the monitor the window started on.
  origin_monitor_id: Uuid,

  /// Focused monitor and displayed workspaces at drag start (see
  /// `focus_context`).
  focus_context: Vec<Uuid>,
}

impl DragPreview {
  /// Gets the ID of the dragged window.
  #[must_use]
  pub fn window_id(&self) -> Uuid {
    self.window.id()
  }

  /// Gets when the preview should be re-evaluated even without cursor
  /// movement (a pending target's dwell passing).
  #[must_use]
  pub fn deadline(&self) -> Option<Instant> {
    self.tracker.deadline()
  }

  /// Gets whether the preview still belongs to an ongoing drag: its
  /// window exists, is still a tiling window and is still being dragged.
  ///
  /// A preview that isn't valid is never used (see
  /// `clear_invalid_drag_preview`). A new drag can only start once the
  /// previous one ended (its drag state was cleared), so a preview can't
  /// carry over from one drag to the next.
  ///
  /// The window is in the tree if its chain of ancestors ends at the
  /// root, which takes time proportional to the tree's depth rather than
  /// its size. A window that is no longer tiling has been replaced by a
  /// new container (see `update_window_state`), so this one is detached.
  #[must_use]
  pub fn is_valid(&self, state: &WmState) -> bool {
    self.window.active_drag().is_some()
      && self
        .window
        .ancestors()
        .last()
        .is_some_and(|root| root.id() == state.root_container.id())
  }

  /// Gets the dragged window if the preview is still valid (see
  /// `DragPreview::is_valid`).
  fn valid_window(&self, state: &WmState) -> Option<TilingWindow> {
    self.is_valid(state).then(|| self.window.clone())
  }

  /// Gets the workspaces touched by the preview.
  fn workspaces(&self) -> &[Workspace] {
    self.checkpoint.workspaces()
  }

  /// Gets whether the frozen layouts are of the currently displayed
  /// workspaces, on monitors with the same rects.
  fn layouts_are_current(&self, state: &WmState) -> bool {
    let frozen = self
      .layouts
      .iter()
      .map(|layout| (layout.workspace.id, layout.monitor_rect.clone()));

    displayed_workspaces(state).eq(frozen)
  }

  /// Enables the origin zone only while the origin workspace is
  /// displayed: once it's hidden, other windows are shown there.
  fn sync_origin_zone(&mut self) {
    let origin_zone = self
      .origin_workspace
      .is_displayed()
      .then(|| self.origin_zone.clone());

    self.tracker.set_origin_zone(origin_zone);
  }
}

/// Gets the displayed workspace IDs with their monitor's rect, in
/// monitor order (the same order as `displayed_layouts`).
fn displayed_workspaces(
  state: &WmState,
) -> impl Iterator<Item = (Uuid, Rect)> {
  state.monitors().into_iter().filter_map(|monitor| {
    let workspace = monitor.displayed_workspace()?;
    Some((workspace.id(), monitor.to_rect().ok()?))
  })
}

/// Gets the focused monitor order and the displayed workspaces. If it's
/// unchanged at drop, nothing changed focus or switched workspaces
/// mid-drag.
fn focus_context(state: &WmState) -> Vec<Uuid> {
  let root: Container = state.root_container.clone().into();
  let monitor_order = root.borrow_child_focus_order().clone();

  monitor_order
    .into_iter()
    .chain(
      displayed_workspaces(state).map(|(workspace_id, _)| workspace_id),
    )
    .collect()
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

  /// IDs of the tiling windows (at any depth) in the sibling next to the
  /// window that direction targets move it with (see `neighbour`).
  /// Empty if the window has no tiling siblings.
  neighbour_window_ids: HashSet<Uuid>,
}

/// Gets the IDs of the tiling windows in a container (itself included).
fn tiling_window_ids(container: &Container) -> HashSet<Uuid> {
  container
    .self_and_descendants()
    .filter(Container::is_tiling_window)
    .map(|container| container.id())
    .collect()
}

/// Gets the sibling next to the window that it's moved with across its
/// group's axis: the only neighbour of a window at either end of its
/// group, or for a window between two others, the one on the side of the
/// window it was grabbed on (the previous one if grabbed at the center).
fn neighbour(
  window: &TilingWindow,
  grab_point: &Point,
  parent_direction: &TilingDirection,
) -> anyhow::Result<Option<Container>> {
  let is_tiling =
    |container: &Container| container.as_tiling_container().is_ok();
  let previous = window.prev_siblings().find(is_tiling);
  let next = window.next_siblings().find(is_tiling);

  let (previous, next) = match (previous, next) {
    (Some(previous), Some(next)) => (previous, next),
    (only, None) | (None, only) => return Ok(only),
  };

  let center = window.to_rect()?.center_point();
  let is_before_center = match parent_direction {
    TilingDirection::Horizontal => grab_point.x <= center.x,
    TilingDirection::Vertical => grab_point.y <= center.y,
  };

  Ok(Some(if is_before_center { previous } else { next }))
}

impl OriginSlot {
  /// Records the window's slot, for a drag grabbed at `grab_point`.
  fn of(
    window: &TilingWindow,
    grab_point: &Point,
  ) -> anyhow::Result<Self> {
    let parent = window.parent().context("No parent.")?;
    let direction_parent = parent.as_direction_container()?;
    let parent_direction = direction_parent.tiling_direction();

    // A window in an accordion has no direction targets: its own area is
    // shared with the other windows of the accordion.
    let neighbour =
      if direction_parent.tiling_layout() == TilingLayout::Accordion {
        None
      } else {
        neighbour(window, grab_point, &parent_direction)?
      };

    Ok(Self {
      neighbour_window_ids: neighbour
        .map_or_else(HashSet::new, |neighbour| {
          tiling_window_ids(&neighbour)
        }),
      parent_direction,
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

  /// Gets the drop target for moving the window in a direction from this
  /// slot: on that side of its neighbour (see `neighbour`). Must be
  /// called with the window taken out.
  ///
  /// The neighbour is the sibling the window is stacked with, so that in a
  /// row of three, one window can be moved beside the window next to it
  /// without the third. With two siblings, it's the whole group. In the
  /// frozen layout its windows are found by their IDs (see `find_group`),
  /// as taking the window out may have flattened the parent away or merged
  /// the neighbour into its grandparent. With `axis` the direction's axis:
  ///
  ///  1. If the original parent runs along `axis` (the window would only
  ///     be reordered within its group), or the window was alone in its
  ///     workspace, there's no target (`None`): the own area stays the
  ///     origin, and reordering goes through the neighbour zones.
  ///  2. A neighbour running along `axis` gets the window at that end.
  ///  3. Else, if the neighbour's parent runs along `axis`, the window
  ///     goes beside the neighbour in it.
  ///  4. Else, the neighbour is wrapped with the window in a new split
  ///     along `axis` (a whole workspace: the workspace turns to `axis`,
  ///     with its old children wrapped beside the window).
  ///
  /// The result is flattened as the tree normally is, e.g. `H[a b]` up
  /// gives `V[a b]`, down `V[b a]`; `V[a b]` left gives `H[a b]`;
  /// `H[a V[b c]]` up gives `V[a b c]`; `H[a b c]` up gives
  /// `H[V[a b] c]`; `c` down in `H[a V[b d] c]` gives `H[a V[b d c]]`.
  /// Moving `b` left in `H[a V[b c]]` gives `H[a b c]`, and in
  /// `H[a V[b H[c d]]]` gives `H[a b c d]`.
  ///
  /// Returns `None` if the target is the original layout or can't be
  /// expressed in the frozen layout.
  fn direction_target(
    &self,
    direction: GrabDirection,
    workspace_id: Uuid,
    layouts: &[DropLayout],
  ) -> Option<DropTarget> {
    let axis = direction.axis();
    let after = direction.is_after();

    // Along the group's own axis, reordering goes through the neighbour
    // zones. A window alone in its workspace has no group, so its own area
    // is always the origin.
    if self.parent_direction == axis
      || self.neighbour_window_ids.is_empty()
    {
      return None;
    }

    let layout = layouts
      .iter()
      .find(|layout| layout.workspace.id == workspace_id)?;

    let placement = match find_group(
      &layout.workspace,
      None,
      &self.neighbour_window_ids,
    )? {
      // An accordion running along `axis` isn't joined: the window goes
      // beside it, like beside a window.
      Group::Node { node, .. }
        if node.kind != DropNodeKind::Window
          && !node.is_accordion
          && node.tiling_direction == axis =>
      {
        DropPlacement::Insert {
          parent_id: node.id,
          index: if after { node.children.len() } else { 0 },
        }
      }
      Group::Node {
        node,
        parent: Some(parent),
      } => {
        let index = parent
          .children
          .iter()
          .position(|child| child.id == node.id)?;

        if parent.tiling_direction == axis {
          DropPlacement::Insert {
            parent_id: parent.id,
            index: index + usize::from(after),
          }
        } else if node.kind == DropNodeKind::Window {
          DropPlacement::Split {
            anchor_id: node.id,
            tiling_direction: axis,
            after,
          }
        } else {
          DropPlacement::Wrap {
            parent_id: parent.id,
            start: index,
            end: index + 1,
            tiling_direction: axis,
            after,
          }
        }
      }
      Group::Node { node, parent: None } => DropPlacement::Wrap {
        parent_id: node.id,
        start: 0,
        end: node.children.len(),
        tiling_direction: axis,
        after,
      },
      Group::Run { parent, start, end } => {
        if parent.tiling_direction == axis {
          DropPlacement::Insert {
            parent_id: parent.id,
            index: if after { end } else { start },
          }
        } else {
          DropPlacement::Wrap {
            parent_id: parent.id,
            start,
            end,
            tiling_direction: axis,
            after,
          }
        }
      }
    };

    Some(DropTarget {
      workspace_id,
      placement,
    })
  }
}

/// Where a group of windows is in a frozen layout.
enum Group<'a> {
  /// A whole node, with its parent (`None` for the workspace).
  Node {
    /// The node holding exactly the group's windows.
    node: &'a DropNode,

    /// The node's parent.
    parent: Option<&'a DropNode>,
  },

  /// A run of a container's children (`start..end`), e.g. after a split
  /// container was merged into a parent with the same direction.
  Run {
    /// The container.
    parent: &'a DropNode,

    /// Index of the run's first child.
    start: usize,

    /// Index after the run's last child.
    end: usize,
  },
}

/// Gets the IDs of the windows in a frozen layout node.
fn window_ids(node: &DropNode) -> HashSet<Uuid> {
  let mut ids = HashSet::new();

  node.visit(&mut |node| {
    if node.kind == DropNodeKind::Window {
      ids.insert(node.id);
    }
  });

  ids
}

/// Finds a group of windows in a frozen layout: the deepest node holding
/// all of them, which is either exactly the group or a container where
/// the group is a run of children.
///
/// Returns `None` if the windows aren't all in the layout or are spread
/// over non-adjacent children.
fn find_group<'a>(
  node: &'a DropNode,
  parent: Option<&'a DropNode>,
  group_ids: &HashSet<Uuid>,
) -> Option<Group<'a>> {
  let ids = window_ids(node);

  if !ids.is_superset(group_ids) {
    return None;
  }

  if let Some(group) = node
    .children
    .iter()
    .find_map(|child| find_group(child, Some(node), group_ids))
  {
    return Some(group);
  }

  if ids == *group_ids {
    return Some(Group::Node { node, parent });
  }

  // Each child must be entirely in the group or entirely out of it.
  let is_in_group = node
    .children
    .iter()
    .map(|child| {
      let child_ids = window_ids(child);

      if child_ids.is_subset(group_ids) {
        Some(true)
      } else if child_ids.is_disjoint(group_ids) {
        Some(false)
      } else {
        None
      }
    })
    .collect::<Option<Vec<_>>>()?;

  let start = is_in_group.iter().position(|is_in| *is_in)?;
  let end = start
    + is_in_group[start..]
      .iter()
      .take_while(|is_in| **is_in)
      .count();

  is_in_group[end..]
    .iter()
    .all(|is_in| !is_in)
    .then_some(Group::Run {
      parent: node,
      start,
      end,
    })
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

/// Snapshot of the tree around the dragged window at its current
/// position.
struct Snapshot {
  /// Exact checkpoint of the window's workspace.
  checkpoint: TreeCheckpoint,

  /// The window's workspace.
  workspace: Workspace,

  /// The window's rect, with its direction targets.
  origin_zone: OriginZone,

  /// Drop target equivalent to the window's position, if any.
  origin_equivalent: Option<DropTarget>,

  /// Frozen layouts of every displayed workspace without the window.
  layouts: Vec<DropLayout>,
}

/// Snapshots the tree around the dragged window at its current
/// position, with direction targets relative to that position for a
/// drag grabbed at `grab_point`. The tree is left unchanged.
fn snapshot(
  window: &TilingWindow,
  grab_point: &Point,
  state: &WmState,
) -> anyhow::Result<Snapshot> {
  let workspace =
    window.workspace().context("Window has no workspace.")?;
  let monitor =
    workspace.monitor().context("Workspace has no monitor.")?;
  let checkpoint = TreeCheckpoint::capture(&workspace);
  let origin_slot = OriginSlot::of(window, grab_point)?;
  let rect = window.to_rect()?;
  let scale_factor = monitor.native_properties().scale_factor;

  let monitor_rects = state
    .monitors()
    .iter()
    .filter_map(|monitor| monitor.to_rect().ok())
    .collect::<Vec<_>>();
  let room = edge_room(grab_point, &monitor.to_rect()?, &monitor_rects);

  // Take the window out to see the other windows' layout, then put
  // everything back exactly.
  let frozen = detach_dragged_window(window).and_then(|()| {
    let layouts = displayed_layouts(state)?;
    let origin_equivalent =
      origin_slot.drop_target(workspace.id(), &layouts);
    let targets = GrabDirection::ALL.map(|direction| {
      origin_slot.direction_target(direction, workspace.id(), &layouts)
    });
    Ok((layouts, origin_equivalent, targets))
  });

  restore_origin(window, &checkpoint, state)?;
  let (layouts, origin_equivalent, targets) = frozen?;

  let origin_zone = OriginZone {
    moves: Some(GrabMoves {
      grab_point: grab_point.clone(),
      thresholds: thresholds(&rect, scale_factor, room),
      targets,
    }),
    rect,
    scale_factor,
  };

  Ok(Snapshot {
    checkpoint,
    workspace,
    origin_zone,
    origin_equivalent,
    layouts,
  })
}

/// Creates a tracker for a snapshot, committed to its origin.
fn tracker_for(snapshot: &Snapshot) -> PreviewTracker {
  PreviewTracker::new(
    None,
    snapshot.origin_equivalent.clone(),
    DEFAULT_DWELL,
    Hysteresis::DEFAULT,
  )
}

/// Re-takes the frozen layouts without moving the window.
///
/// The original checkpoint (and the origin zone) are kept if it can
/// still be restored. Otherwise, the current position becomes the new
/// origin, and is what the window is shown at.
///
/// The origin zone's direction targets are kept with the checkpoint:
/// they're relative to the origin, and the origin workspace still holds
/// the same tiling windows as long as the checkpoint can be restored. A
/// re-snapshot therefore never changes the target under the cursor.
fn refresh(
  preview: &mut DragPreview,
  window: &TilingWindow,
  state: &WmState,
) -> anyhow::Result<()> {
  let snapshot = snapshot(window, &preview.grab_point, state)?;

  if preview.checkpoint.can_restore() {
    preview.tracker.clear_pending();
  } else {
    info!("Drag preview origin changed; using the current position.");
    preview.tracker = tracker_for(&snapshot);
    preview.checkpoint = snapshot.checkpoint;
    preview.origin_workspace = snapshot.workspace;
    preview.origin_zone = snapshot.origin_zone;
  }

  preview.layouts = snapshot.layouts;
  preview.sync_origin_zone();

  Ok(())
}

/// Gets the dragged window of the preview, if the preview is valid.
fn preview_window(state: &WmState) -> Option<TilingWindow> {
  state
    .drag_preview
    .as_ref()
    .and_then(|preview| preview.valid_window(state))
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

  // Capture a workspace before the preview first changes it, so it can
  // be restored on cancel.
  preview.checkpoint.add_workspace(&target_workspace);

  let slot = (window.parent(), window.index());
  detach_dragged_window(window)?;

  let result = (|| {
    // With the window out, the tree is in its "others only" shape
    // again. Reset the other windows' sizes to the snapshot, so repeated
    // previews don't accumulate rounding drift. Only workspaces the
    // preview touched are reset; the others may have been resized since.
    let containers = containers_by_id(state);
    let mut is_target_intact = false;

    for layout in &preview.layouts {
      if preview.checkpoint.has_workspace(&layout.workspace.id)
        && layout_matches_tree(&layout.workspace, &containers)
      {
        apply_layout_sizes(&layout.workspace, &containers);
        is_target_intact |=
          layout.workspace.id == drop_target.workspace_id;
      }
    }

    if !is_target_intact {
      anyhow::bail!("Workspace layout changed since the snapshot.");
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

  if preview.had_focus {
    refocus_in_workspace(window);
  }

  Ok(())
}

/// Gets whether a frozen layout's workspace still holds the same tiling
/// windows (ignoring the dragged window).
fn has_same_windows(
  layout: &DropLayout,
  window_id: Uuid,
  state: &WmState,
) -> bool {
  let mut layout_ids = std::collections::HashSet::new();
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
    .collect::<std::collections::HashSet<_>>();

  live_ids == layout_ids
}

/// Gets whether the frozen layouts are still valid for moving the window
/// to a target: the target's workspace and the window's current
/// workspace (if displayed) still hold the same tiling windows.
///
/// Windows opening or closing in any other workspace don't matter.
fn are_target_windows_unchanged(
  preview: &DragPreview,
  target: &DropTarget,
  window: &TilingWindow,
  state: &WmState,
) -> bool {
  let layout_of = |workspace_id: Uuid| {
    preview
      .layouts
      .iter()
      .find(|layout| layout.workspace.id == workspace_id)
  };

  let is_target_unchanged = layout_of(target.workspace_id)
    .is_some_and(|layout| has_same_windows(layout, window.id(), state));

  let is_current_unchanged = window
    .workspace()
    .and_then(|workspace| layout_of(workspace.id()))
    .is_none_or(|layout| has_same_windows(layout, window.id(), state));

  is_target_unchanged && is_current_unchanged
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
/// `grab_point` is the cursor position when the drag started; inside the
/// window's own rect, targets are picked by the cursor's displacement
/// from it (see `grab_move`).
///
/// The committed target starts at the window's origin, so nothing moves
/// until the cursor clearly moves away from the grab point or leaves the
/// window's own rect for another zone. Any leftover preview is ended
/// first and never reused.
pub fn start_drag_preview(
  window: &TilingWindow,
  grab_point: &Point,
  state: &mut WmState,
) -> anyhow::Result<()> {
  info!("Starting drag preview: {}", window.as_window_container()?);

  match state.drag_preview.as_ref().map(DragPreview::window_id) {
    Some(window_id) if window_id == window.id() => {
      discard_drag_preview(state)?;
    }
    Some(_) => cancel_drag_preview(state)?,
    None => {}
  }

  let had_focus = state
    .focused_container()
    .is_some_and(|focused| focused.id() == window.id());
  let origin_monitor =
    window.monitor().context("Window has no monitor.")?;

  let snapshot = snapshot(window, grab_point, state)?;

  let mut preview = DragPreview {
    window: window.clone(),
    tracker: tracker_for(&snapshot),
    checkpoint: snapshot.checkpoint,
    origin_workspace: snapshot.workspace,
    origin_zone: snapshot.origin_zone,
    grab_point: grab_point.clone(),
    layouts: snapshot.layouts,
    had_focus,
    origin_monitor_id: origin_monitor.id(),
    focus_context: focus_context(state),
  };

  preview.sync_origin_zone();
  tracing::debug!(
    "Drag preview origin: grab {:?}, zone {:?}",
    preview.grab_point,
    preview.origin_zone
  );
  state.drag_preview = Some(preview);

  Ok(())
}

/// Feeds the cursor position to the drag preview: re-snapshots if
/// needed, then moves the window in the tree if the committed target
/// changes.
///
/// `may_refresh` limits re-snapshotting to once per cursor position.
fn update_preview(
  preview: &mut DragPreview,
  window: &TilingWindow,
  cursor: &Point,
  now: Instant,
  state: &mut WmState,
  gaps_config: &GapsConfig,
  may_refresh: bool,
) -> anyhow::Result<()> {
  if may_refresh && !preview.layouts_are_current(state) {
    info!("Displayed workspaces changed; re-snapshotting drag preview.");
    refresh(preview, window, state)?;
  }

  let shown = preview.tracker.committed().clone();

  let Some(target) = preview.tracker.update(&preview.layouts, cursor, now)
  else {
    return Ok(());
  };

  if let PreviewTarget::Drop(drop_target) = &target {
    if !are_target_windows_unchanged(preview, drop_target, window, state) {
      // The target was computed against a stale layout: re-snapshot
      // without moving the window, then re-evaluate from there.
      preview.tracker.reset(shown);

      if !may_refresh {
        return Ok(());
      }

      info!("Windows changed under the drag; re-snapshotting.");
      refresh(preview, window, state)?;

      return update_preview(
        preview,
        window,
        cursor,
        now,
        state,
        gaps_config,
        false,
      );
    }
  }

  info!(
    "Drag preview target at cursor ({}, {}), grab ({}, {}): {target:?}",
    cursor.x, cursor.y, preview.grab_point.x, preview.grab_point.y
  );

  let result = apply_target(preview, &target, window, state, gaps_config);
  queue_redraw(preview, state);

  if let Err(err) = result {
    warn!("Drag preview target failed, re-snapshotting: {err}");

    if restore_origin(window, &preview.checkpoint, state).is_ok() {
      preview.tracker.reset(PreviewTarget::Origin);
    } else {
      ensure_attached(window, &preview.checkpoint, state)?;
    }

    refresh(preview, window, state)?;
    queue_redraw(preview, state);
  }

  Ok(())
}

/// Feeds the cursor position to the drag preview, moving the window in
/// the tree if the committed target changes.
///
/// If the tree changed under the drag, the preview re-snapshots without
/// moving the window. Returns an error (with the preview ended and the
/// window still in the tree) only if that fails; the caller should then
/// fall back to a drag without preview.
pub fn update_drag_preview(
  cursor: &Point,
  now: Instant,
  state: &mut WmState,
  gaps_config: &GapsConfig,
) -> anyhow::Result<()> {
  clear_invalid_drag_preview(state);

  let Some(window) = preview_window(state) else {
    return Ok(());
  };

  let Some(mut preview) = state.drag_preview.take() else {
    return Ok(());
  };

  let result = update_preview(
    &mut preview,
    &window,
    cursor,
    now,
    state,
    gaps_config,
    true,
  );

  if let Err(err) = result {
    if restore_origin(&window, &preview.checkpoint, state).is_err() {
      ensure_attached(&window, &preview.checkpoint, state)?;
    }

    queue_redraw(&preview, state);
    return Err(err);
  }

  state.drag_preview = Some(preview);
  Ok(())
}

/// Re-evaluates the drag preview when a pending target's dwell passes,
/// with the cursor position read at that time.
///
/// If the cursor position can't be read, the pending target is dropped
/// (so there is no deadline left to wake up for) and the error is
/// returned; the next cursor movement re-evaluates as usual.
pub fn tick_drag_preview(
  cursor: anyhow::Result<Point>,
  now: Instant,
  state: &mut WmState,
  gaps_config: &GapsConfig,
) -> anyhow::Result<()> {
  match cursor {
    Ok(cursor) => update_drag_preview(&cursor, now, state, gaps_config),
    Err(err) => {
      if let Some(preview) = state.drag_preview.as_mut() {
        preview.tracker.clear_pending();
      }

      Err(err.context("No cursor position for the drag preview."))
    }
  }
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
  clear_invalid_drag_preview(state);

  let Some(window) = preview_window(state) else {
    return Ok(());
  };

  let Some(mut preview) = state.drag_preview.take() else {
    return Ok(());
  };

  window.set_active_drag(None);

  // Workspaces switched since the last update: resolve the drop against
  // what's on screen now.
  if !preview.layouts_are_current(state) {
    if let Err(err) = refresh(&mut preview, &window, state) {
      warn!("Failed to re-snapshot drag preview for the drop: {err}");
    }
  }

  let shown = preview.tracker.committed().clone();
  let target = match cursor {
    Some(cursor) => preview
      .tracker
      .settle(&preview.layouts, cursor, Instant::now())
      .unwrap_or(PreviewTarget::Origin),
    None => shown.clone(),
  };

  info!("Drag preview dropped at: {target:?}");

  let dropped_at = if target == shown {
    target
  } else if let PreviewTarget::Drop(drop_target) = &target {
    if are_target_windows_unchanged(&preview, drop_target, &window, state)
    {
      drop_at(&mut preview, target.clone(), &window, state, gaps_config)?
    } else {
      warn!("Windows changed under the drag; keeping the shown target.");
      shown
    }
  } else {
    drop_at(&mut preview, target.clone(), &window, state, gaps_config)?
  };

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

  // The window keeps focus, including on another monitor, unless focus
  // or the displayed workspaces were changed mid-drag.
  if preview.had_focus && focus_context(state) == preview.focus_context {
    set_focused_descendant(&window.clone().into(), None);
  }

  if dropped_at != PreviewTarget::Origin && window.has_focus(None) {
    state.emit_event(WmEvent::FocusedContainerMoved {
      focused_container: window.to_dto()?,
    });
  }

  Ok(())
}

/// Moves the window to the drop target. If that fails, the window goes
/// back to its origin (or, if that fails too, stays in the tree).
///
/// Returns the target the window ended up at.
fn drop_at(
  preview: &mut DragPreview,
  target: PreviewTarget,
  window: &TilingWindow,
  state: &WmState,
  gaps_config: &GapsConfig,
) -> anyhow::Result<PreviewTarget> {
  let Err(err) =
    apply_target(preview, &target, window, state, gaps_config)
  else {
    return Ok(target);
  };

  warn!("Failed to drop at the target: {err}");

  if restore_origin(window, &preview.checkpoint, state).is_err() {
    ensure_attached(window, &preview.checkpoint, state)?;
  }

  Ok(PreviewTarget::Origin)
}

/// Ends the drag preview by restoring the window's original position in
/// the tree, including sizes, but leaves the window's drag state alone
/// (the drag goes on without preview, e.g. after the window was made
/// non-tiling or the preview was turned off mid-drag).
///
/// If the tree changed under the drag so it can't be restored exactly,
/// the window is left where it is.
pub fn discard_drag_preview(state: &mut WmState) -> anyhow::Result<()> {
  let Some(preview) = state.drag_preview.take() else {
    return Ok(());
  };

  // Looked up by ID rather than using the preview's handle: a window
  // that left tiling was replaced by a new container, and the detached
  // handle must not be put back in the tree.
  let window = state
    .container_by_id(preview.window_id())
    .and_then(|container| container.as_tiling_window().cloned());

  if let Some(window) = &window {
    info!("Ending drag preview: {}", window.as_window_container()?);

    if let Err(err) = restore_origin(window, &preview.checkpoint, state) {
      warn!("Can't restore the dragged window's original position: {err}");
      ensure_attached(window, &preview.checkpoint, state)?;
    }
  }

  queue_redraw(&preview, state);

  Ok(())
}

/// Ends the drag preview and the drag, restoring the window's original
/// position in the tree, including sizes.
///
/// If the tree changed under the drag so it can't be restored exactly,
/// the window is left where it is.
pub fn cancel_drag_preview(state: &mut WmState) -> anyhow::Result<()> {
  let Some(window_id) =
    state.drag_preview.as_ref().map(DragPreview::window_id)
  else {
    return Ok(());
  };

  discard_drag_preview(state)?;

  let window = state
    .container_by_id(window_id)
    .and_then(|container| container.as_window_container().ok());

  if let Some(window) = window {
    window.set_active_drag(None);
    state.pending_sync.queue_container_to_redraw(window);
  }

  Ok(())
}

/// Ends a drag preview that is no longer valid (see
/// `DragPreview::is_valid`), restoring the window's original position if
/// it's still a tiling window.
pub fn clear_invalid_drag_preview(state: &mut WmState) {
  let is_invalid = state
    .drag_preview
    .as_ref()
    .is_some_and(|preview| !preview.is_valid(state));

  if is_invalid {
    info!("Clearing stale drag preview.");

    if let Err(err) = discard_drag_preview(state) {
      warn!("Failed to clear stale drag preview: {err}");
    }
  }
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use tokio::sync::mpsc;
  use wm_common::{ActiveDrag, FloatingStateConfig, WindowState};
  use wm_platform::Dispatcher;

  use super::*;
  use crate::{
    commands::container::replace_container,
    models::{Monitor, NonTilingWindow, SplitContainer, TilingContainer},
    traits::TilingSizeGetters,
  };

  /// Builds an empty WM state.
  fn empty_state() -> WmState {
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    WmState::new(Dispatcher::mock(), event_tx, exit_tx)
  }

  /// Attaches monitors to the state's root.
  fn attach_monitors(state: &WmState, monitors: Vec<Monitor>) {
    for monitor in monitors {
      attach_container(
        &monitor.into(),
        &state.root_container.clone().into(),
        None,
      )
      .expect("Monitor should attach.");
    }
  }

  /// Builds a WM state with one monitor whose displayed workspace has
  /// the given tiling children.
  fn state_with(
    direction: TilingDirection,
    children: Vec<TilingContainer>,
  ) -> (WmState, Workspace) {
    let state = empty_state();

    let workspace = Workspace::mock()
      .tiling_direction(direction)
      .tiling_containers(children)
      .call();
    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();
    attach_monitors(&state, vec![monitor]);

    (state, workspace)
  }

  /// Builds a WM state with two side-by-side monitors, each displaying a
  /// horizontal workspace with the given tiling children.
  fn two_monitor_state(
    left: Vec<TilingContainer>,
    right: Vec<TilingContainer>,
  ) -> (WmState, Workspace, Workspace) {
    let state = empty_state();

    let left_workspace = Workspace::mock().tiling_containers(left).call();
    let right_workspace = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(right)
      .call();

    let left_monitor = Monitor::mock()
      .workspaces(vec![left_workspace.clone()])
      .call();
    let right_monitor = Monitor::mock()
      .bounds(Rect::from_xy(1680, 0, 1680, 1050))
      .working_area(Rect::from_xy(1680, 0, 1680, 1000))
      .workspaces(vec![right_workspace.clone()])
      .call();
    attach_monitors(&state, vec![left_monitor, right_monitor]);

    (state, left_workspace, right_workspace)
  }

  /// Marks a window as being dragged.
  fn drag(window: &TilingWindow) {
    window.set_active_drag(Some(ActiveDrag {
      operation: None,
      is_from_floating: false,
      initial_position: Rect::from_xy(0, 0, 0, 0),
    }));
  }

  /// Describes the tree under a container, e.g. `H[a V[b c]]`.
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

  /// `H[x V[a b]]` with `x` (dragged) as the left column.
  fn two_columns() -> (WmState, Workspace, [TilingWindow; 3]) {
    let x = TilingWindow::mock().tiling_size(0.5).call();
    let a = TilingWindow::mock().tiling_size(0.5).call();
    let b = TilingWindow::mock().tiling_size(0.5).call();
    let split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![a.clone().into(), b.clone().into()])
      .call();
    let (state, workspace) = state_with(
      TilingDirection::Horizontal,
      vec![x.clone().into(), split.clone().into()],
    );
    split.set_tiling_size(0.5);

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

  /// A point at the given offset from a workspace's left edge, at its
  /// vertical center.
  fn from_left(workspace: &Workspace, offset: i32) -> Point {
    let rect = workspace.to_rect().expect("Workspace has a rect.");
    Point {
      x: rect.left + offset,
      y: rect.center_point().y,
    }
  }

  /// A point at the given offset from a workspace's right edge, at its
  /// vertical center.
  fn from_right(workspace: &Workspace, offset: i32) -> Point {
    let rect = workspace.to_rect().expect("Workspace has a rect.");
    Point {
      x: rect.right - offset,
      y: rect.center_point().y,
    }
  }

  /// Starts a drag preview grabbed at the given point.
  fn start_at(
    window: &TilingWindow,
    grab_point: &Point,
    state: &mut WmState,
  ) {
    start_drag_preview(window, grab_point, state)
      .expect("Start should work.");
  }

  /// Starts a drag preview grabbed at the window's center.
  fn start(window: &TilingWindow, state: &mut WmState) {
    let center =
      window.to_rect().expect("Window has a rect.").center_point();
    start_at(window, &center, state);
  }

  /// A point offset from another.
  fn offset(point: &Point, dx: i32, dy: i32) -> Point {
    Point {
      x: point.x + dx,
      y: point.y + dy,
    }
  }

  /// Rests at each point in turn (a second apart) and describes the
  /// workspace after each.
  fn rest_each(
    points: &[Point],
    workspace: &Workspace,
    names: &[(Uuid, &str)],
    state: &mut WmState,
  ) -> Vec<String> {
    let config = GapsConfig::default();
    let t0 = Instant::now();

    points
      .iter()
      .zip(0u64..)
      .map(|(point, i)| {
        rest_at(point, t0 + Duration::from_secs(i), state, &config);
        describe(&workspace.clone().into(), names)
      })
      .collect()
  }

  /// `H[x b]` (or `V[x b]`) with `x` dragged.
  fn pair(
    direction: TilingDirection,
  ) -> (WmState, Workspace, [TilingWindow; 2]) {
    let x = TilingWindow::mock().tiling_size(0.5).call();
    let b = TilingWindow::mock().tiling_size(0.5).call();
    let (state, workspace) =
      state_with(direction, vec![x.clone().into(), b.clone().into()]);

    drag(&x);
    (state, workspace, [x, b])
  }

  #[test]
  fn moving_up_in_horizontal_pair_stacks_vertically() {
    let (mut state, workspace, [x, b]) = pair(TilingDirection::Horizontal);
    let names = [(x.id(), "x"), (b.id(), "b")];
    let before = sizes(&[&x, &b]);
    let grab = x.to_rect().expect("Window has a rect.").center_point();

    start_at(&x, &grab, &mut state);

    let shapes = rest_each(
      &[
        // Under the threshold: nothing.
        offset(&grab, 0, -15),
        offset(&grab, 15, 10),
        // Up, down, then back to the grab point.
        offset(&grab, 0, -80),
        offset(&grab, 5, 80),
        grab.clone(),
      ],
      &workspace,
      &names,
      &mut state,
    );

    assert_eq!(shapes, ["H[x b]", "H[x b]", "V[x b]", "V[b x]", "H[x b]"]);
    assert_eq!(sizes(&[&x, &b]), before);
  }

  #[test]
  fn moving_left_in_vertical_pair_puts_side_by_side() {
    let (mut state, workspace, [x, b]) = pair(TilingDirection::Vertical);
    let names = [(x.id(), "x"), (b.id(), "b")];
    let grab = x.to_rect().expect("Window has a rect.").center_point();

    start_at(&x, &grab, &mut state);

    let shapes = rest_each(
      &[
        // Up: along the group's own axis, so no direction target.
        offset(&grab, 0, -80),
        offset(&grab, -150, 0),
      ],
      &workspace,
      &names,
      &mut state,
    );

    assert_eq!(shapes, ["V[x b]", "H[x b]"]);
  }

  #[test]
  fn moving_up_from_column_beside_split_stacks_all() {
    // `H[x V[a b]]`: up gives `V[x a b]`, down `V[a b x]`; right is along
    // the group's axis, so the origin.
    let (mut state, workspace, [a, x, b]) = two_columns();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
    let grab = x.to_rect().expect("Window has a rect.").center_point();

    start_at(&x, &grab, &mut state);

    let shapes = rest_each(
      &[
        offset(&grab, 0, -80),
        offset(&grab, 0, 80),
        offset(&grab, 150, 0),
        grab.clone(),
      ],
      &workspace,
      &names,
      &mut state,
    );

    assert_eq!(
      shapes,
      ["V[x a b]", "V[a b x]", "H[x V[a b]]", "H[x V[a b]]"]
    );
  }

  #[test]
  fn moving_up_from_middle_of_three_stacks_with_grabbed_side() {
    // `H[a x b]`: up stacks `x` with the neighbour on the side it was
    // grabbed on (`a` at the center); cancel restores exactly.
    let expected = [
      (-20, "H[V[x a] b]"),
      (0, "H[V[x a] b]"),
      (20, "H[a V[x b]]"),
    ];

    for (grab_dx, shape) in expected {
      let (mut state, workspace, [a, x, b]) = three_windows();
      let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
      let before = sizes(&[&a, &x, &b]);
      let center = x.to_rect().expect("Window has a rect.").center_point();
      let grab = offset(&center, grab_dx, 0);

      start_at(&x, &grab, &mut state);

      let shapes = rest_each(
        &[offset(&grab, 0, -80)],
        &workspace,
        &names,
        &mut state,
      );
      assert_eq!(shapes, [shape], "grabbed at {grab_dx}");

      cancel_drag_preview(&mut state).expect("Cancel should work.");
      assert_eq!(describe(&workspace.clone().into(), &names), "H[a x b]");
      assert_eq!(sizes(&[&a, &x, &b]), before);
    }
  }

  /// Live feedback: in a row of three, moving the last window down put
  /// it under both others instead of under the window next to it.
  #[test]
  fn moving_down_from_end_of_three_stacks_with_neighbour() {
    let a = TilingWindow::mock().tiling_size(1.0 / 3.0).call();
    let b = TilingWindow::mock().tiling_size(1.0 / 3.0).call();
    let x = TilingWindow::mock().tiling_size(1.0 / 3.0).call();
    let (mut state, workspace) = state_with(
      TilingDirection::Horizontal,
      vec![a.clone().into(), b.clone().into(), x.clone().into()],
    );
    drag(&x);
    let names = [(a.id(), "a"), (b.id(), "b"), (x.id(), "x")];
    let grab = x.to_rect().expect("Window has a rect.").center_point();

    start_at(&x, &grab, &mut state);
    let shapes = rest_each(
      &[offset(&grab, 0, 80), offset(&grab, 0, -80)],
      &workspace,
      &names,
      &mut state,
    );

    assert_eq!(shapes, ["H[a V[b x]]", "H[a V[x b]]"]);
  }

  /// In `H[a V[b c] x]`, moving `x` down joins the stack next to it.
  #[test]
  fn moving_down_beside_stack_joins_it() {
    let a = TilingWindow::mock().tiling_size(1.0 / 3.0).call();
    let b = TilingWindow::mock().tiling_size(0.5).call();
    let c = TilingWindow::mock().tiling_size(0.5).call();
    let x = TilingWindow::mock().tiling_size(1.0 / 3.0).call();
    let stack = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![b.clone().into(), c.clone().into()])
      .call();
    let (mut state, workspace) = state_with(
      TilingDirection::Horizontal,
      vec![a.clone().into(), stack.clone().into(), x.clone().into()],
    );
    stack.set_tiling_size(1.0 / 3.0);
    drag(&x);
    let names =
      [(a.id(), "a"), (b.id(), "b"), (c.id(), "c"), (x.id(), "x")];
    let grab = x.to_rect().expect("Window has a rect.").center_point();

    start_at(&x, &grab, &mut state);
    let shapes =
      rest_each(&[offset(&grab, 0, 80)], &workspace, &names, &mut state);

    assert_eq!(shapes, ["H[a V[b c x]]"]);

    cancel_drag_preview(&mut state).expect("Cancel should work.");
    assert_eq!(
      describe(&workspace.clone().into(), &names),
      "H[a V[b c] x]"
    );
  }

  #[test]
  fn moving_left_out_of_nested_split_joins_parent() {
    // `H[a V[x b]]`: left gives `H[a x b]`, up is the origin.
    let a = TilingWindow::mock().tiling_size(0.5).call();
    let x = TilingWindow::mock().tiling_size(0.5).call();
    let b = TilingWindow::mock().tiling_size(0.5).call();
    let split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![x.clone().into(), b.clone().into()])
      .call();
    let (mut state, workspace) = state_with(
      TilingDirection::Horizontal,
      vec![a.clone().into(), split.clone().into()],
    );
    split.set_tiling_size(0.5);
    drag(&x);
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
    let grab = x.to_rect().expect("Window has a rect.").center_point();

    start_at(&x, &grab, &mut state);

    let shapes = rest_each(
      &[offset(&grab, 0, -80), offset(&grab, -80, 0)],
      &workspace,
      &names,
      &mut state,
    );

    assert_eq!(shapes, ["H[a V[x b]]", "H[a x b]"]);
  }

  /// Review finding: a re-snapshot with a direction target shown dropped
  /// the direction targets, so the shown target reverted to the origin
  /// by itself.
  #[test]
  fn resnapshot_keeps_shown_direction_target() {
    let a = TilingWindow::mock().tiling_size(1.0 / 3.0).call();
    let x = TilingWindow::mock().tiling_size(1.0 / 3.0).call();
    let b = TilingWindow::mock().tiling_size(1.0 / 3.0).call();
    let shown_right = TilingWindow::mock().call();
    let hidden_right = TilingWindow::mock().call();
    let mut state = empty_state();

    let left = Workspace::mock()
      .tiling_containers(vec![
        a.clone().into(),
        x.clone().into(),
        b.clone().into(),
      ])
      .call();
    let second = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![shown_right.into()])
      .call();
    let third = Workspace::mock()
      .name("3".to_string())
      .tiling_containers(vec![hidden_right.clone().into()])
      .call();
    let left_monitor =
      Monitor::mock().workspaces(vec![left.clone()]).call();
    let right_monitor = Monitor::mock()
      .bounds(Rect::from_xy(1680, 0, 1680, 1050))
      .working_area(Rect::from_xy(1680, 0, 1680, 1000))
      .workspaces(vec![second, third])
      .call();
    attach_monitors(&state, vec![left_monitor, right_monitor]);
    set_focused_descendant(&x.clone().into(), None);
    drag(&x);
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
    let grab = x.to_rect().expect("Window has a rect.").center_point();

    start_at(&x, &grab, &mut state);
    let up = offset(&grab, 0, -80);
    let config = GapsConfig::default();
    rest_at(&up, Instant::now(), &mut state, &config);
    let shown = describe(&left.clone().into(), &names);
    assert_eq!(shown, "H[V[x a] b]");

    // Workspace switch on the other monitor; the cursor rests.
    set_focused_descendant(&hidden_right.into(), None);
    rest_at(
      &up,
      Instant::now() + Duration::from_secs(1),
      &mut state,
      &config,
    );

    assert_eq!(describe(&left.clone().into(), &names), shown);
  }

  /// Review finding: a quick release inside the window's own rect
  /// dropped a direction target that was never shown.
  #[test]
  fn quick_release_inside_own_rect_drops_what_was_shown() {
    let config = GapsConfig::default();
    let (mut state, workspace, [a, x, b]) = three_windows();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
    let grab = x.to_rect().expect("Window has a rect.").center_point();

    start_at(&x, &grab, &mut state);
    let up = offset(&grab, 0, -80);
    update_drag_preview(&up, Instant::now(), &mut state, &config)
      .expect("Update should work.");
    let shown = describe(&workspace.clone().into(), &names);

    finish_drag_preview(Some(&up), &mut state, &config)
      .expect("Finish should work.");

    assert_eq!(shown, "H[a x b]");
    assert_eq!(describe(&workspace.clone().into(), &names), shown);
  }

  /// Builds `H[a V[x H[b c]]]` with `x` dragged.
  fn split_over_row() -> (WmState, Workspace, [TilingWindow; 4]) {
    let a = TilingWindow::mock().tiling_size(0.5).call();
    let x = TilingWindow::mock().tiling_size(0.5).call();
    let b = TilingWindow::mock().tiling_size(0.5).call();
    let c = TilingWindow::mock().tiling_size(0.5).call();
    let row = SplitContainer::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![b.clone().into(), c.clone().into()])
      .call();
    let column = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![x.clone().into(), row.clone().into()])
      .call();
    let (state, workspace) = state_with(
      TilingDirection::Horizontal,
      vec![a.clone().into(), column.clone().into()],
    );
    column.set_tiling_size(0.5);
    row.set_tiling_size(0.5);

    drag(&x);
    (state, workspace, [a, x, b, c])
  }

  /// Review finding: in `H[a V[x H[b c]]]`, taking `x` out merges
  /// `H[b c]` into the workspace, and no direction had a target.
  #[test]
  fn directions_survive_merged_group() {
    let expected = [
      ((0, -80), "H[a V[x H[b c]]]"),
      ((0, 80), "H[a V[x H[b c]]]"),
      ((-80, 0), "H[a x b c]"),
      ((80, 0), "H[a b c x]"),
    ];

    for ((dx, dy), shape) in expected {
      let (mut state, workspace, [a, x, b, c]) = split_over_row();
      let names =
        [(a.id(), "a"), (x.id(), "x"), (b.id(), "b"), (c.id(), "c")];
      let before = sizes(&[&a, &x, &b, &c]);
      let grab = x.to_rect().expect("Window has a rect.").center_point();

      start_at(&x, &grab, &mut state);
      let shapes = rest_each(
        &[offset(&grab, dx, dy)],
        &workspace,
        &names,
        &mut state,
      );
      assert_eq!(shapes, [shape], "moving ({dx}, {dy})");

      cancel_drag_preview(&mut state).expect("Cancel should work.");
      assert_eq!(
        describe(&workspace.clone().into(), &names),
        "H[a V[x H[b c]]]"
      );
      assert_eq!(sizes(&[&a, &x, &b, &c]), before);
    }
  }

  /// Like `directions_survive_merged_group`, with the merged group first
  /// and a window after it: `H[V[x H[a b]] c]`.
  #[test]
  fn directions_survive_merged_group_before_sibling() {
    let a = TilingWindow::mock().tiling_size(0.5).call();
    let x = TilingWindow::mock().tiling_size(0.5).call();
    let b = TilingWindow::mock().tiling_size(0.5).call();
    let c = TilingWindow::mock().tiling_size(0.5).call();
    let row = SplitContainer::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![a.clone().into(), b.clone().into()])
      .call();
    let column = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![x.clone().into(), row.clone().into()])
      .call();
    let (mut state, workspace) = state_with(
      TilingDirection::Horizontal,
      vec![column.clone().into(), c.clone().into()],
    );
    column.set_tiling_size(0.5);
    row.set_tiling_size(0.5);
    drag(&x);
    let names =
      [(a.id(), "a"), (x.id(), "x"), (b.id(), "b"), (c.id(), "c")];
    let grab = x.to_rect().expect("Window has a rect.").center_point();

    start_at(&x, &grab, &mut state);
    let shapes = rest_each(
      &[
        offset(&grab, 80, 0),
        offset(&grab, 5, 80),
        offset(&grab, -80, 0),
      ],
      &workspace,
      &names,
      &mut state,
    );

    // Down is along the original group's axis: the origin.
    assert_eq!(shapes, ["H[a b x c]", "H[V[x H[a b]] c]", "H[x a b c]"]);
  }

  /// Review finding: moving up in `H[x b]` dropped as `H[V[x b]]`
  /// instead of the flattened `V[x b]`.
  #[test]
  fn moving_up_in_pair_drops_flattened_and_cancel_restores() {
    let config = GapsConfig::default();
    let (mut state, workspace, [x, b]) = pair(TilingDirection::Horizontal);
    let names = [(x.id(), "x"), (b.id(), "b")];
    let before = sizes(&[&x, &b]);
    let grab = x.to_rect().expect("Window has a rect.").center_point();
    let up = offset(&grab, 0, -80);

    start_at(&x, &grab, &mut state);
    rest_at(&up, Instant::now(), &mut state, &config);
    assert_eq!(describe(&workspace.clone().into(), &names), "V[x b]");

    cancel_drag_preview(&mut state).expect("Cancel should work.");
    assert_eq!(describe(&workspace.clone().into(), &names), "H[x b]");
    assert_eq!(sizes(&[&x, &b]), before);

    drag(&x);
    start_at(&x, &grab, &mut state);
    rest_at(&up, Instant::now(), &mut state, &config);
    finish_drag_preview(Some(&up), &mut state, &config)
      .expect("Finish should work.");
    assert_eq!(describe(&workspace.clone().into(), &names), "V[x b]");
  }

  /// Live feedback: in `H[x b]`, a 72 px move right right after the grab
  /// swapped the windows while `x` still covered its own area.
  #[test]
  fn small_move_along_group_axis_stays_origin() {
    let (mut state, workspace, [x, b]) = pair(TilingDirection::Horizontal);
    let names = [(x.id(), "x"), (b.id(), "b")];
    let grab = x.to_rect().expect("Window has a rect.").center_point();

    start_at(&x, &grab, &mut state);
    let shapes = rest_each(
      &[offset(&grab, 72, 19), offset(&grab, -123, 0)],
      &workspace,
      &names,
      &mut state,
    );

    assert_eq!(shapes, ["H[x b]", "H[x b]"]);
  }

  /// Live feedback: moving up across the group's axis still stacks, but
  /// only after the dwell.
  #[test]
  fn move_across_group_axis_targets_after_dwell() {
    let config = GapsConfig::default();
    let (mut state, workspace, [x, b]) = pair(TilingDirection::Horizontal);
    let names = [(x.id(), "x"), (b.id(), "b")];
    let grab = x.to_rect().expect("Window has a rect.").center_point();
    let up = offset(&grab, 0, -150);
    let t0 = Instant::now();

    start_at(&x, &grab, &mut state);
    update_drag_preview(&up, t0, &mut state, &config)
      .expect("Update should work.");
    assert_eq!(describe(&workspace.clone().into(), &names), "H[x b]");

    update_drag_preview(
      &up,
      t0 + Duration::from_millis(100),
      &mut state,
      &config,
    )
    .expect("Update should work.");
    assert_eq!(describe(&workspace.clone().into(), &names), "V[x b]");
  }

  /// Live feedback: in `V[x b]`, moving left puts the windows side by
  /// side.
  #[test]
  fn move_left_across_vertical_group_targets_left() {
    let (mut state, workspace, [x, b]) = pair(TilingDirection::Vertical);
    let names = [(x.id(), "x"), (b.id(), "b")];
    let grab = x.to_rect().expect("Window has a rect.").center_point();

    start_at(&x, &grab, &mut state);
    let shapes =
      rest_each(&[offset(&grab, -150, 0)], &workspace, &names, &mut state);

    assert_eq!(shapes, ["H[x b]"]);
  }

  /// Live feedback: wandering along the group's axis inside the own area
  /// cycled through targets.
  #[test]
  fn wandering_along_group_axis_never_commits() {
    let config = GapsConfig::default();
    let (mut state, workspace, [x, b]) = pair(TilingDirection::Horizontal);
    let names = [(x.id(), "x"), (b.id(), "b")];
    let grab = x.to_rect().expect("Window has a rect.").center_point();
    let t0 = Instant::now();

    start_at(&x, &grab, &mut state);

    // ±400 px along the axis (a 400 ms triangle wave) with ±20 px of
    // drift across it, every 8 ms for 2 s.
    let mut changed = vec![];
    for i in 0..250i32 {
      let phase = (i * 8) % 400;
      let dx = if phase < 200 {
        -400 + phase * 4
      } else {
        400 - (phase - 200) * 4
      };
      let dy = (i % 5) * 10 - 20;
      let cursor = offset(&grab, dx, dy);
      let now =
        t0 + Duration::from_millis(u64::try_from(i * 8).unwrap_or(0));

      update_drag_preview(&cursor, now, &mut state, &config)
        .expect("Update should work.");

      let shape = describe(&workspace.clone().into(), &names);
      if shape != "H[x b]" {
        changed.push((dx, dy, shape));
      }
    }

    assert_eq!(changed, Vec::<(i32, i32, String)>::new());
  }

  #[test]
  fn direction_drop_keeps_sizes_whole() {
    let config = GapsConfig::default();
    let (mut state, workspace, [a, x, b]) = three_windows();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
    let grab = x.to_rect().expect("Window has a rect.").center_point();
    let down = offset(&grab, 0, 80);

    start_at(&x, &grab, &mut state);
    rest_at(&down, Instant::now(), &mut state, &config);
    finish_drag_preview(Some(&down), &mut state, &config)
      .expect("Finish should work.");

    assert_eq!(describe(&workspace.clone().into(), &names), "H[V[a x] b]");

    let totals = std::iter::once(workspace.clone().into())
      .chain(workspace.descendants().filter(Container::is_split))
      .map(|container: Container| {
        container
          .tiling_children()
          .map(|child| child.tiling_size())
          .sum::<f32>()
      })
      .collect::<Vec<_>>();
    assert!(
      totals.iter().all(|total| (total - 1.0).abs() < 0.001),
      "{totals:?}"
    );
  }

  #[test]
  fn title_bar_grab_with_tiny_moves_never_reflows() {
    let (mut state, workspace, [a, x, b]) = three_windows();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
    let x_rect = x.to_rect().expect("Window has a rect.");
    let grab = Point {
      x: x_rect.center_point().x,
      y: x_rect.top + 15,
    };

    start_at(&x, &grab, &mut state);

    // Up is capped by the room left above (see `EDGE_ROOM_FRACTION`), so
    // only moves under 11 px count as tiny there.
    let points = [(-12, 0), (12, 0), (0, -8), (0, 12), (9, 9), (-6, -6)]
      .iter()
      .map(|(dx, dy)| offset(&grab, *dx, *dy))
      .collect::<Vec<_>>();
    let shapes = rest_each(&points, &workspace, &names, &mut state);

    assert!(shapes.iter().all(|shape| shape == "H[a x b]"), "{shapes:?}");
  }

  #[test]
  fn start_leaves_tree_unchanged() {
    let (mut state, workspace, [a, x, b]) = three_windows();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
    let before = sizes(&[&a, &x, &b]);

    start(&x, &mut state);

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

    start(&x, &mut state);

    // Far left edge of the screen: insert before `a`.
    let left = from_left(&workspace, 60);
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
    let x_center = x.to_rect().expect("Window has a rect.").center_point();
    let t0 = Instant::now();

    start(&x, &mut state);

    // Top of `a`: split it vertically with `x` on top.
    let a_rect = a.to_rect().expect("Window has a rect.");
    let top_of_a = Point {
      x: a_rect.center_point().x,
      y: a_rect.top + 40,
    };
    rest_at(&top_of_a, t0, &mut state, &config);
    assert_eq!(describe(&workspace.clone().into(), &names), "H[V[x a] b]");

    // Back on the window's own original rect: exact restore.
    rest_at(&x_center, t0 + Duration::from_secs(1), &mut state, &config);
    assert_eq!(describe(&workspace.clone().into(), &names), "H[a x b]");
    assert_eq!(sizes(&[&a, &x, &b]), before);
  }

  #[test]
  fn drop_keeps_previewed_target() {
    let config = GapsConfig::default();
    let (mut state, workspace, [a, x, b]) = three_windows();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];

    start(&x, &mut state);

    let right = from_right(&workspace, 60);
    rest_at(&right, Instant::now(), &mut state, &config);
    assert_eq!(describe(&workspace.clone().into(), &names), "H[a b x]");

    finish_drag_preview(Some(&right), &mut state, &config)
      .expect("Finish should work.");

    assert_eq!(describe(&workspace.clone().into(), &names), "H[a b x]");
    assert!(state.drag_preview.is_none());
    assert!(x.active_drag().is_none());
    // The dropped window is laid out normally.
    assert!(redraw_ids(&state).contains(&x.id()));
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

    start(&x, &mut state);

    rest_at(
      &from_left(&workspace, 60),
      Instant::now(),
      &mut state,
      &config,
    );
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

    start(&x, &mut state);

    rest_at(
      &from_left(&workspace, 60),
      Instant::now(),
      &mut state,
      &config,
    );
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

    start(&x, &mut state);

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

    start(&x, &mut state);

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
  fn window_opened_in_dragged_workspace_resnapshots_in_place() {
    let config = GapsConfig::default();
    let (mut state, workspace, [a, x, b]) = three_windows();

    start(&x, &mut state);

    // Another window is opened mid-drag.
    let c = TilingWindow::mock().call();
    attach_container(&c.clone().into(), &workspace.clone().into(), None)
      .expect("Attach should work.");
    let names =
      [(a.id(), "a"), (x.id(), "x"), (b.id(), "b"), (c.id(), "c")];

    // The stale target is refused, the preview re-snapshots with the
    // window where it is, and the target then commits from the fresh
    // snapshot.
    let left = from_left(&workspace, 60);
    rest_at(&left, Instant::now(), &mut state, &config);

    assert_eq!(describe(&workspace.clone().into(), &names), "H[x a b c]");
    assert!(state.drag_preview.is_some());
  }

  /// Finding: the layout reflowed right after drag start while the
  /// cursor was still on the window's own title bar.
  #[test]
  fn title_bar_drag_inside_own_slot_never_reflows() {
    let config = GapsConfig::default();
    let a = TilingWindow::mock().tiling_size(1.0 / 3.0).call();
    let x = TilingWindow::mock().tiling_size(1.0 / 3.0).call();
    let b = TilingWindow::mock().tiling_size(1.0 / 3.0).call();
    let (mut state, workspace) = state_with(
      TilingDirection::Horizontal,
      vec![a.clone().into(), x.clone().into(), b.clone().into()],
    );
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
    let x_rect = x.to_rect().expect("Window has a rect.");

    let mut changed = vec![];
    for cursor_x in (x_rect.left..x_rect.right).step_by(20) {
      cancel_drag_preview(&mut state).expect("Cancel should work.");
      drag(&x);

      let cursor = Point {
        x: cursor_x,
        y: x_rect.top + 15,
      };
      start_at(&x, &cursor, &mut state);
      rest_at(&cursor, Instant::now(), &mut state, &config);

      let shape = describe(&workspace.clone().into(), &names);
      if shape != "H[a x b]" {
        changed.push((cursor_x, shape));
      }
    }

    assert_eq!(changed, Vec::<(i32, String)>::new());
  }

  /// Finding: in `H[x V[a b]]`, taking `x` out flattens and flips the
  /// workspace, so its slot had no equivalent drop target.
  #[test]
  fn two_column_origin_is_recognised() {
    let config = GapsConfig::default();
    let (mut state, workspace, [a, x, b]) = two_columns();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
    let x_rect = x.to_rect().expect("Window has a rect.");

    let cursor = Point {
      x: x_rect.center_point().x,
      y: x_rect.top + 15,
    };
    start_at(&x, &cursor, &mut state);
    rest_at(&cursor, Instant::now(), &mut state, &config);

    assert_eq!(describe(&workspace.clone().into(), &names), "H[x V[a b]]");
  }

  /// Finding: in `H[x V[a b]]`, returning to the start never restored
  /// the origin.
  #[test]
  fn two_column_return_to_start_restores() {
    let config = GapsConfig::default();
    let (mut state, workspace, [a, x, b]) = two_columns();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];
    let before = sizes(&[&a, &x, &b]);
    let x_center = x.to_rect().expect("Window has a rect.").center_point();
    let a_rect = a.to_rect().expect("Window has a rect.");
    let t0 = Instant::now();

    start(&x, &mut state);

    // Right edge of `a`: split it, `x` after it.
    let right_of_a = Point {
      x: a_rect.right - 40,
      y: a_rect.center_point().y,
    };
    rest_at(&right_of_a, t0, &mut state, &config);
    assert_ne!(describe(&workspace.clone().into(), &names), "H[x V[a b]]");

    rest_at(&x_center, t0 + Duration::from_secs(1), &mut state, &config);
    assert_eq!(describe(&workspace.clone().into(), &names), "H[x V[a b]]");
    assert_eq!(sizes(&[&a, &x, &b]), before);
  }

  /// Builds one monitor with workspace 1 `[a x]` (displayed, `x`
  /// focused) and workspace 2 `[c]`.
  fn two_workspaces(
  ) -> (WmState, Monitor, Workspace, Workspace, [TilingWindow; 3]) {
    let state = empty_state();
    let a = TilingWindow::mock().call();
    let x = TilingWindow::mock().call();
    let c = TilingWindow::mock().call();

    let first = Workspace::mock()
      .tiling_containers(vec![a.clone().into(), x.clone().into()])
      .call();
    let second = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![c.clone().into()])
      .call();
    let monitor = Monitor::mock()
      .workspaces(vec![first.clone(), second.clone()])
      .call();
    attach_monitors(&state, vec![monitor.clone()]);
    set_focused_descendant(&x.clone().into(), None);

    drag(&x);
    (state, monitor, first, second, [a, x, c])
  }

  /// Finding: cancel restored the monitor's focus order, undoing a
  /// workspace switch made mid-drag.
  #[test]
  fn cancel_after_workspace_switch_keeps_displayed_workspace() {
    let (mut state, monitor, first, second, [a, x, c]) = two_workspaces();
    let names = [(a.id(), "a"), (x.id(), "x"), (c.id(), "c")];

    start(&x, &mut state);

    // Workspace switch mid-drag.
    set_focused_descendant(&c.clone().into(), None);
    cancel_drag_preview(&mut state).expect("Cancel should work.");

    assert_eq!(
      monitor
        .displayed_workspace()
        .map(|workspace| workspace.id()),
      Some(second.id())
    );
    assert_eq!(describe(&first.clone().into(), &names), "H[a x]");
    // The window is laid out (i.e. hidden with its workspace).
    assert!(redraw_ids(&state).contains(&x.id()));
  }

  /// Finding: after a workspace switch mid-drag, targets were still
  /// computed against the hidden workspace, so the window could be
  /// dropped into it and disappear.
  #[test]
  fn workspace_switch_mid_drag_targets_displayed_workspace() {
    let config = GapsConfig::default();
    let (mut state, monitor, first, second, [a, x, c]) = two_workspaces();
    let names = [(a.id(), "a"), (x.id(), "x"), (c.id(), "c")];

    start(&x, &mut state);
    set_focused_descendant(&c.clone().into(), None);

    let left = from_left(&second, 60);
    rest_at(&left, Instant::now(), &mut state, &config);
    assert_eq!(describe(&second.clone().into(), &names), "H[x c]");
    assert_eq!(describe(&first.clone().into(), &names), "H[a]");

    finish_drag_preview(Some(&left), &mut state, &config)
      .expect("Finish should work.");

    assert_eq!(
      x.workspace().map(|workspace| workspace.id()),
      Some(second.id())
    );
    assert_eq!(
      monitor
        .displayed_workspace()
        .map(|workspace| workspace.id()),
      Some(second.id())
    );
  }

  /// Finding: a tiling window opening on another monitor mid-drag made
  /// the dragged window snap back to its origin and forward again.
  #[test]
  fn window_opened_on_other_monitor_doesnt_snap_back() {
    let config = GapsConfig::default();
    let a = TilingWindow::mock().tiling_size(0.5).call();
    let x = TilingWindow::mock().tiling_size(0.3).call();
    let b = TilingWindow::mock().tiling_size(0.2).call();
    let other = TilingWindow::mock().call();
    let (mut state, left_workspace, right_workspace) = two_monitor_state(
      vec![a.clone().into(), x.clone().into(), b.clone().into()],
      vec![other.into()],
    );
    drag(&x);
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];

    start(&x, &mut state);
    rest_at(
      &from_left(&left_workspace, 60),
      Instant::now(),
      &mut state,
      &config,
    );
    assert_eq!(
      describe(&left_workspace.clone().into(), &names),
      "H[x a b]"
    );

    let opened = TilingWindow::mock().call();
    attach_container(
      &opened.into(),
      &right_workspace.clone().into(),
      None,
    )
    .expect("Attach should work.");

    // Clear of the hysteresis margin of the edge shared with the other
    // monitor.
    let right = from_right(&left_workspace, 200);
    let t0 = Instant::now() + Duration::from_secs(1);
    let shapes = (0..=300u64)
      .step_by(10)
      .map(|ms| {
        update_drag_preview(
          &right,
          t0 + Duration::from_millis(ms),
          &mut state,
          &config,
        )
        .expect("Update should work.");

        describe(&left_workspace.clone().into(), &names)
      })
      .collect::<Vec<_>>();

    assert!(
      shapes.iter().all(|shape| shape != "H[a x b]"),
      "snapped back to the origin: {shapes:?}"
    );
    assert_eq!(shapes.last().map(String::as_str), Some("H[a b x]"));
  }

  /// Finding: the preview reset the sizes of every displayed workspace
  /// to its snapshot, including ones it never touched.
  #[test]
  fn untouched_workspace_sizes_are_kept() {
    let config = GapsConfig::default();
    let a = TilingWindow::mock().tiling_size(0.5).call();
    let x = TilingWindow::mock().tiling_size(0.3).call();
    let b = TilingWindow::mock().tiling_size(0.2).call();
    let first = TilingWindow::mock().tiling_size(0.5).call();
    let second = TilingWindow::mock().tiling_size(0.5).call();
    let (mut state, left_workspace, _) = two_monitor_state(
      vec![a.into(), x.clone().into(), b.into()],
      vec![first.clone().into(), second.clone().into()],
    );
    drag(&x);

    start(&x, &mut state);

    // The other monitor's windows are resized mid-drag.
    first.set_tiling_size(0.7);
    second.set_tiling_size(0.3);

    rest_at(
      &from_left(&left_workspace, 60),
      Instant::now(),
      &mut state,
      &config,
    );

    assert_eq!(sizes(&[&first, &second]), vec![0.7, 0.3]);
  }

  /// Finding: a floating window opened in the origin workspace mid-drag
  /// made the origin impossible to restore.
  #[test]
  fn cancel_restores_after_floating_window_opened() {
    let config = GapsConfig::default();
    let (mut state, workspace, [a, x, b]) = three_windows();
    let floating = NonTilingWindow::mock().call();
    let names = [
      (a.id(), "a"),
      (x.id(), "x"),
      (b.id(), "b"),
      (floating.id(), "f"),
    ];

    start(&x, &mut state);
    rest_at(
      &from_left(&workspace, 60),
      Instant::now(),
      &mut state,
      &config,
    );

    attach_container(
      &floating.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .expect("Attach should work.");
    assert_eq!(describe(&workspace.clone().into(), &names), "H[x a b f]");

    cancel_drag_preview(&mut state).expect("Cancel should work.");

    assert_eq!(describe(&workspace.clone().into(), &names), "H[a x b f]");
  }

  /// Finding: a preview outlived its drag and could be reused (and kept
  /// the window out of redraws).
  #[test]
  fn stale_preview_is_never_used() {
    let config = GapsConfig::default();
    let (mut state, workspace, [a, x, b]) = three_windows();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];

    start(&x, &mut state);
    rest_at(
      &from_left(&workspace, 60),
      Instant::now(),
      &mut state,
      &config,
    );

    // The drag ends without the preview being finished.
    x.set_active_drag(None);

    assert_eq!(state.drag_preview_window_id(), None);
    assert_eq!(state.drag_preview_deadline(), None);
    assert!(redraw_ids(&state).contains(&x.id()));

    clear_invalid_drag_preview(&mut state);

    assert!(state.drag_preview.is_none());
    assert_eq!(describe(&workspace.clone().into(), &names), "H[a x b]");
  }

  /// The preview's window handle stops being valid once the window is
  /// replaced by a non-tiling container with the same ID, even though
  /// the replacement is still dragged.
  #[test]
  fn preview_of_replaced_window_is_invalid() {
    let (mut state, workspace, [_a, x, _b]) = three_windows();

    start(&x, &mut state);
    assert_eq!(state.drag_preview_window_id(), Some(x.id()));

    let floating = x.to_non_tiling(
      WindowState::Floating(FloatingStateConfig::default()),
      None,
    );
    floating.set_active_drag(x.active_drag());
    replace_container(&floating.into(), &workspace.into(), x.index())
      .expect("Replace should work.");

    assert!(x.is_detached());
    assert_eq!(state.drag_preview_window_id(), None);
    assert_eq!(state.drag_preview_deadline(), None);
  }

  /// The preview stops being valid once the window's workspace is taken
  /// out of the tree, even though the window itself is still attached to
  /// the workspace.
  #[test]
  fn preview_in_detached_workspace_is_invalid() {
    let (mut state, workspace, [_a, x, _b]) = three_windows();

    start(&x, &mut state);
    assert_eq!(state.drag_preview_window_id(), Some(x.id()));

    let monitor = workspace.parent().expect("Workspace has a monitor.");
    *workspace.borrow_parent_mut() = None;
    monitor
      .borrow_children_mut()
      .retain(|child| child.id() != workspace.id());

    assert!(!x.is_detached());
    assert_eq!(state.drag_preview_window_id(), None);
  }

  #[test]
  fn discard_restores_origin_and_keeps_drag() {
    let config = GapsConfig::default();
    let (mut state, workspace, [a, x, b]) = three_windows();
    let names = [(a.id(), "a"), (x.id(), "x"), (b.id(), "b")];

    start(&x, &mut state);
    rest_at(
      &from_left(&workspace, 60),
      Instant::now(),
      &mut state,
      &config,
    );

    discard_drag_preview(&mut state).expect("Discard should work.");

    assert!(state.drag_preview.is_none());
    assert_eq!(describe(&workspace.clone().into(), &names), "H[a x b]");
    assert!(x.active_drag().is_some());
  }

  /// Finding: a cursor error on the dwell tick left the deadline in the
  /// past, so the main loop spun.
  #[test]
  fn cursor_error_on_tick_clears_deadline() {
    let config = GapsConfig::default();
    let (mut state, workspace, [_a, x, _b]) = three_windows();
    let t0 = Instant::now();

    start(&x, &mut state);
    update_drag_preview(
      &from_left(&workspace, 60),
      t0,
      &mut state,
      &config,
    )
    .expect("Update should work.");
    assert!(state.drag_preview_deadline().is_some());

    let result = tick_drag_preview(
      Err(anyhow::anyhow!("No cursor.")),
      t0 + Duration::from_millis(100),
      &mut state,
      &config,
    );

    assert!(result.is_err());
    assert_eq!(state.drag_preview_deadline(), None);
    assert!(state.drag_preview.is_some());
  }
}
