//! Tree operations for placing a dragged tiling window: taking it out of
//! the layout, snapshotting the other windows' layout, and inserting it
//! at a `DropTarget`.
//!
//! A drop is split into "take the window out" and "insert it at the
//! target" (instead of a single `move_container_within_tree`), so the
//! tree is in its "others only" shape in between. That shape is what
//! the frozen `DropLayout`s describe, so targets computed against them
//! can be resolved against the live tree by ID.

use std::collections::HashMap;

use anyhow::Context;
use uuid::Uuid;
use wm_common::{GapsConfig, TilingDirection, TilingLayout, VecDequeExt};

use super::drop_target::{
  DropLayout, DropNode, DropNodeKind, DropPlacement, DropTarget,
};
use crate::{
  commands::container::{
    attach_container, detach_container, flatten_child_split_containers,
    flatten_split_container, wrap_in_split_container,
  },
  models::{
    Container, Monitor, SplitContainer, TilingContainer, TilingWindow,
    Workspace,
  },
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters,
    TilingSizeGetters,
  },
  wm_state::WmState,
};

/// Takes a tiling window out of the tiling layout, resizing its siblings
/// and flattening redundant split containers, the same way a dragged
/// window leaves the layout when it turns floating: a split container
/// left with a single child is flattened, then redundant nesting above
/// it.
pub fn detach_dragged_window(window: &TilingWindow) -> anyhow::Result<()> {
  // Parent, grandparent and great-grandparent.
  let ancestors = window.ancestors().take(3).collect::<Vec<_>>();

  detach_container(window.clone().into())?;

  if let Some(split_parent) = ancestors
    .first()
    .and_then(|parent| parent.as_split().cloned())
  {
    if !split_parent.is_detached() && split_parent.child_count() == 1 {
      flatten_split_container(split_parent)?;
    }
  }

  for ancestor in ancestors.iter().rev() {
    flatten_child_split_containers(ancestor)?;
  }

  Ok(())
}

/// Builds the frozen layout node for a workspace, split container or
/// tiling window, including its tiling descendants.
fn drop_node(container: &Container) -> anyhow::Result<DropNode> {
  let kind = match container {
    Container::Workspace(_) => DropNodeKind::Workspace,
    Container::Split(_) => DropNodeKind::Split,
    Container::TilingWindow(_) => DropNodeKind::Window,
    _ => anyhow::bail!("Not a tiling container: {}", container.id()),
  };

  let children = container
    .tiling_children()
    .map(|child| drop_node(&child.into()))
    .collect::<anyhow::Result<Vec<_>>>()?;

  Ok(DropNode {
    id: container.id(),
    kind,
    rect: container.to_rect()?,
    tiling_direction: container
      .as_direction_container()
      .map_or(TilingDirection::Horizontal, |direction| {
        direction.tiling_direction()
      }),
    tiling_size: container
      .as_tiling_container()
      .map_or(1.0, |tiling| tiling.tiling_size()),
    is_accordion: container.as_direction_container().is_ok_and(
      |direction| direction.tiling_layout() == TilingLayout::Accordion,
    ),
    children,
  })
}

/// Builds the frozen layout of a workspace on a monitor.
pub fn drop_layout(
  monitor: &Monitor,
  workspace: &Workspace,
) -> anyhow::Result<DropLayout> {
  Ok(DropLayout {
    monitor_rect: monitor.to_rect()?,
    scale_factor: monitor.native_properties().scale_factor,
    workspace: drop_node(&workspace.clone().into())?,
  })
}

/// Builds the frozen layouts of every displayed workspace, in monitor
/// order (the order `WmState::monitor_at_point` tests them in).
pub fn displayed_layouts(
  state: &WmState,
) -> anyhow::Result<Vec<DropLayout>> {
  state
    .monitors()
    .iter()
    .filter_map(|monitor| {
      monitor
        .displayed_workspace()
        .map(|workspace| drop_layout(monitor, &workspace))
    })
    .collect()
}

/// Gets all containers in the tree by their ID.
pub fn containers_by_id(state: &WmState) -> HashMap<Uuid, Container> {
  state
    .root_container
    .self_and_descendants()
    .map(|container| (container.id(), container))
    .collect()
}

/// Gets whether the live tree has the same tiling structure (IDs and
/// child order) as a frozen layout node.
pub fn layout_matches_tree(
  node: &DropNode,
  containers: &HashMap<Uuid, Container>,
) -> bool {
  let Some(container) = containers.get(&node.id) else {
    return false;
  };

  let children = container.tiling_children().collect::<Vec<_>>();

  children.len() == node.children.len()
    && children
      .iter()
      .zip(&node.children)
      .all(|(child, child_node)| child.id() == child_node.id)
    && node
      .children
      .iter()
      .all(|child_node| layout_matches_tree(child_node, containers))
}

/// Applies the tiling sizes and directions of a frozen layout node to
/// the live tree. Only valid if `layout_matches_tree` holds.
pub fn apply_layout_sizes(
  node: &DropNode,
  containers: &HashMap<Uuid, Container>,
) {
  node.visit(&mut |node| {
    let Some(container) = containers.get(&node.id) else {
      return;
    };

    if let Ok(tiling) = container.as_tiling_container() {
      tiling.set_tiling_size(node.tiling_size);
    }

    if let Ok(direction) = container.as_direction_container() {
      direction.set_tiling_direction(node.tiling_direction.clone());
    }
  });
}

/// Inserts a detached tiling window at a drop target.
///
/// The target's containers are resolved by ID, so the live tree must
/// have the "others only" shape the target was computed against.
pub fn attach_dragged_window(
  window: &TilingWindow,
  target: &DropTarget,
  containers: &HashMap<Uuid, Container>,
  gaps_config: &GapsConfig,
) -> anyhow::Result<()> {
  match &target.placement {
    DropPlacement::Insert { parent_id, index } => {
      let parent = containers
        .get(parent_id)
        .context("Drop target parent no longer exists.")?;

      let tiling_children = parent.tiling_children().collect::<Vec<_>>();

      // Map the index amongst tiling children to an index amongst all
      // children (workspaces also hold non-tiling windows).
      let live_index = match tiling_children.get(*index) {
        Some(child) => child.index(),
        None => {
          tiling_children.last().map_or(0, |child| child.index() + 1)
        }
      };

      attach_container(&window.clone().into(), parent, Some(live_index))
    }
    DropPlacement::Split {
      anchor_id,
      tiling_direction,
      after,
    } => {
      let anchor = containers
        .get(anchor_id)
        .and_then(|anchor| anchor.as_tiling_container().ok())
        .context("Drop target window no longer exists.")?;

      let parent =
        anchor.parent().context("Drop target has no parent.")?;

      attach_beside(
        window,
        &parent,
        &[anchor],
        tiling_direction,
        *after,
        gaps_config,
      )
    }
    DropPlacement::Wrap {
      parent_id,
      start,
      end,
      tiling_direction,
      after,
    } => {
      let parent = containers
        .get(parent_id)
        .context("Drop target parent no longer exists.")?;

      let tiling_children = parent.tiling_children().collect::<Vec<_>>();
      let run = tiling_children
        .get(*start..*end)
        .filter(|run| !run.is_empty())
        .context("Drop target children no longer exist.")?;

      attach_beside(
        window,
        parent,
        run,
        tiling_direction,
        *after,
        gaps_config,
      )
    }
  }
}

/// Puts a window beside a run of a parent's tiling children, along a
/// direction (see `DropPlacement::Wrap`).
///
/// A run of several children is first wrapped in a new split container
/// with the parent's direction. If the run is all of a workspace's
/// tiling children, the workspace takes the direction and the window is
/// inserted beside the run, as workspaces are kept flattened.
/// Otherwise, the run is wrapped with the window in a new split container
/// with the direction.
fn attach_beside(
  window: &TilingWindow,
  parent: &Container,
  run: &[TilingContainer],
  tiling_direction: &TilingDirection,
  after: bool,
  gaps_config: &GapsConfig,
) -> anyhow::Result<()> {
  let direction_parent = parent.as_direction_container()?;
  let is_whole_workspace =
    parent.is_workspace() && parent.tiling_children().count() == run.len();

  let target: TilingContainer = match run {
    [] => anyhow::bail!("No containers to put the window beside."),
    [single] => single.clone(),
    _ => {
      let split_container = SplitContainer::new(
        direction_parent.tiling_direction(),
        gaps_config.clone(),
      );
      wrap_in_split_container(&split_container, parent, run)?;
      split_container.into()
    }
  };

  if is_whole_workspace {
    direction_parent.set_tiling_direction(tiling_direction.clone());

    return attach_container(
      &window.clone().into(),
      parent,
      Some(target.index() + usize::from(after)),
    );
  }

  let split_container =
    SplitContainer::new(tiling_direction.clone(), gaps_config.clone());

  wrap_in_split_container(&split_container, parent, &[target])?;

  attach_container(
    &window.clone().into(),
    &split_container.into(),
    Some(usize::from(after)),
  )
}

/// Gives focus back to the dragged window within its workspace after it
/// was re-attached (attaching appends it last in focus order).
///
/// Only the focus order inside the workspace changes: the focused
/// monitor and the displayed workspaces are left alone while the drag
/// is in progress, so a workspace switch or focus change made mid-drag
/// is never undone.
pub fn refocus_in_workspace(window: &TilingWindow) {
  let mut target: Container = window.clone().into();

  while let Some(parent) = target.parent() {
    parent
      .borrow_child_focus_order_mut()
      .shift_to_index(0, target.id());

    if parent.is_workspace() {
      break;
    }

    target = parent;
  }
}

#[cfg(test)]
mod tests {
  use wm_common::GapsConfig;

  use super::*;
  use crate::{
    drag_preview::drop_target::tests::insert, models::RootContainer,
  };

  /// Builds `root > monitor > workspace` with the given tiling children
  /// and returns the root and the workspace.
  fn workspace_with(
    direction: TilingDirection,
    children: Vec<crate::models::TilingContainer>,
  ) -> (RootContainer, Workspace) {
    let workspace = Workspace::mock()
      .tiling_direction(direction)
      .tiling_containers(children)
      .call();

    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();
    let root = RootContainer::new();
    attach_container(&monitor.into(), &root.clone().into(), None)
      .expect("Monitor should attach.");

    (root, workspace)
  }

  /// Gets all containers under a root by ID.
  fn by_id(root: &RootContainer) -> HashMap<Uuid, Container> {
    root
      .self_and_descendants()
      .map(|container| (container.id(), container))
      .collect()
  }

  /// Gets the IDs of a container's children.
  fn child_ids(container: &Container) -> Vec<Uuid> {
    container.children().iter().map(CommonGetters::id).collect()
  }

  /// Retargets a test target (workspace 100, parent 100) at a real
  /// workspace.
  fn retarget(
    mut target: DropTarget,
    workspace: &Workspace,
  ) -> DropTarget {
    target.workspace_id = workspace.id();
    if let DropPlacement::Insert { parent_id, .. } = &mut target.placement
    {
      *parent_id = workspace.id();
    }
    target
  }

  #[test]
  fn insert_places_window_between_siblings() {
    let windows = [
      TilingWindow::mock().tiling_size(0.5).call(),
      TilingWindow::mock().tiling_size(0.5).call(),
    ];
    let dragged = TilingWindow::mock().call();
    let (root, workspace) = workspace_with(
      TilingDirection::Horizontal,
      windows.iter().map(|w| w.clone().into()).collect(),
    );

    attach_dragged_window(
      &dragged,
      &retarget(insert(100, 1), &workspace),
      &by_id(&root),
      &GapsConfig::default(),
    )
    .expect("Attach should work.");

    assert_eq!(
      child_ids(&workspace.clone().into()),
      vec![windows[0].id(), dragged.id(), windows[1].id()]
    );
    let total: f32 = workspace
      .tiling_children()
      .map(|child| child.tiling_size())
      .sum();
    assert!((total - 1.0).abs() < 0.001);
  }

  #[test]
  fn split_wraps_anchor_window() {
    let windows = [
      TilingWindow::mock().tiling_size(0.5).call(),
      TilingWindow::mock().tiling_size(0.5).call(),
    ];
    let dragged = TilingWindow::mock().call();
    let (root, workspace) = workspace_with(
      TilingDirection::Horizontal,
      windows.iter().map(|w| w.clone().into()).collect(),
    );

    let target = DropTarget {
      workspace_id: workspace.id(),
      placement: DropPlacement::Split {
        anchor_id: windows[1].id(),
        tiling_direction: TilingDirection::Vertical,
        after: true,
      },
    };

    attach_dragged_window(
      &dragged,
      &target,
      &by_id(&root),
      &GapsConfig::default(),
    )
    .expect("Attach should work.");

    let parent = dragged.parent().expect("Dragged window has a parent.");
    let split = parent.as_split().expect("Parent is a split.");
    assert_eq!(split.tiling_direction(), TilingDirection::Vertical);
    assert_eq!(child_ids(&parent), vec![windows[1].id(), dragged.id()]);
    assert_eq!(
      child_ids(&workspace.clone().into()),
      vec![windows[0].id(), split.id()]
    );
  }

  #[test]
  fn detach_then_attach_round_trips_structure() {
    // H[a V[b x]]: taking `x` out flattens the split; the layout then
    // matches the snapshot, and inserting `x` back by `Split` target
    // restores the shape.
    let a = TilingWindow::mock().tiling_size(0.5).call();
    let b = TilingWindow::mock().tiling_size(0.5).call();
    let x = TilingWindow::mock().tiling_size(0.5).call();
    let split_container = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![b.clone().into(), x.clone().into()])
      .call();
    let (root, workspace) = workspace_with(
      TilingDirection::Horizontal,
      vec![a.clone().into(), split_container.into()],
    );

    detach_dragged_window(&x).expect("Detach should work.");
    assert_eq!(child_ids(&workspace.clone().into()), vec![a.id(), b.id()]);

    let target = DropTarget {
      workspace_id: workspace.id(),
      placement: DropPlacement::Split {
        anchor_id: b.id(),
        tiling_direction: TilingDirection::Vertical,
        after: true,
      },
    };

    attach_dragged_window(
      &x,
      &target,
      &by_id(&root),
      &GapsConfig::default(),
    )
    .expect("Attach should work.");

    let parent = x.parent().expect("Window has a parent.");
    assert_eq!(child_ids(&parent), vec![b.id(), x.id()]);
    assert_eq!(parent.parent().map(|p| p.id()), Some(workspace.id()));
  }

  #[test]
  fn attach_fails_for_missing_target() {
    let a = TilingWindow::mock().call();
    let dragged = TilingWindow::mock().call();
    let (root, workspace) =
      workspace_with(TilingDirection::Horizontal, vec![a.into()]);

    let mut target = retarget(insert(100, 0), &workspace);
    target.placement = DropPlacement::Insert {
      parent_id: Uuid::new_v4(),
      index: 0,
    };

    assert!(attach_dragged_window(
      &dragged,
      &target,
      &by_id(&root),
      &GapsConfig::default()
    )
    .is_err());
    assert!(dragged.is_detached());
  }
}
