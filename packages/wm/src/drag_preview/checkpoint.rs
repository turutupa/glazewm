//! Exact snapshot and restore of workspace subtrees.

use std::collections::{HashSet, VecDeque};

use anyhow::bail;
use uuid::Uuid;
use wm_common::TilingDirection;

use crate::{
  models::{Container, Workspace},
  traits::{CommonGetters, TilingDirectionGetters, TilingSizeGetters},
};

/// Saved state of one container.
#[derive(Debug)]
struct ContainerRecord {
  /// The container itself (kept alive so it can be re-attached).
  container: Container,

  /// Parent at capture time.
  parent: Option<Container>,

  /// Children at capture time.
  children: VecDeque<Container>,

  /// Child focus order at capture time.
  child_focus_order: VecDeque<Uuid>,

  /// Tiling size, for tiling containers.
  tiling_size: Option<f32>,

  /// Tiling direction, for workspaces and split containers.
  tiling_direction: Option<TilingDirection>,
}

impl ContainerRecord {
  /// Records the current state of a container.
  fn capture(container: &Container) -> Self {
    Self {
      container: container.clone(),
      parent: container.parent(),
      children: container.children(),
      child_focus_order: container.borrow_child_focus_order().clone(),
      tiling_size: container
        .as_tiling_container()
        .ok()
        .map(|tiling| tiling.tiling_size()),
      tiling_direction: container
        .as_direction_container()
        .ok()
        .map(|direction| direction.tiling_direction()),
    }
  }

  /// Writes the recorded state back to the container.
  ///
  /// A workspace keeps its current parent (it may have been moved to
  /// another monitor) and its current non-tiling windows (see
  /// `merge_non_tiling`).
  fn restore(&self) {
    let container = &self.container;

    if container.is_workspace() {
      let (children, child_focus_order) = self.merge_non_tiling();
      *container.borrow_children_mut() = children;
      *container.borrow_child_focus_order_mut() = child_focus_order;
    } else {
      container.borrow_parent_mut().clone_from(&self.parent);
      container.borrow_children_mut().clone_from(&self.children);
      container
        .borrow_child_focus_order_mut()
        .clone_from(&self.child_focus_order);
    }

    if let (Some(tiling_size), Ok(tiling)) =
      (self.tiling_size, container.as_tiling_container())
    {
      tiling.set_tiling_size(tiling_size);
    }

    if let (Some(tiling_direction), Ok(direction)) =
      (&self.tiling_direction, container.as_direction_container())
    {
      direction.set_tiling_direction(tiling_direction.clone());
    }
  }

  /// Gets a workspace's recorded children and focus order, with its
  /// non-tiling windows as they are now: windows that left the workspace
  /// since the capture are dropped, and windows that joined it are kept
  /// at their current focus position (and appended to the children).
  ///
  /// Unchanged non-tiling windows keep their recorded positions, so the
  /// result is exactly the recorded state when none changed.
  fn merge_non_tiling(&self) -> (VecDeque<Container>, VecDeque<Uuid>) {
    let current_non_tiling = self
      .container
      .children()
      .into_iter()
      .filter(Container::is_non_tiling_window)
      .collect::<Vec<_>>();

    let is_current_non_tiling = |id: Uuid| {
      current_non_tiling
        .iter()
        .any(|container| container.id() == id)
    };

    let mut children = self
      .children
      .iter()
      .filter(|child| {
        !child.is_non_tiling_window() || is_current_non_tiling(child.id())
      })
      .cloned()
      .collect::<VecDeque<_>>();

    let mut child_focus_order = self
      .child_focus_order
      .iter()
      .copied()
      .filter(|id| children.iter().any(|child| child.id() == *id))
      .collect::<VecDeque<_>>();

    let current_focus_order =
      self.container.borrow_child_focus_order().clone();

    for window in &current_non_tiling {
      if children.iter().any(|child| child.id() == window.id()) {
        continue;
      }

      children.push_back(window.clone());

      let focus_index = current_focus_order
        .iter()
        .position(|id| *id == window.id())
        .unwrap_or(child_focus_order.len())
        .min(child_focus_order.len());

      child_focus_order.insert(focus_index, window.id());
    }

    (children, child_focus_order)
  }
}

/// Exact snapshot of a set of workspace subtrees: parents, children,
/// focus order, tiling sizes and directions.
///
/// Restoring re-links the same container instances, so split containers
/// that were flattened in between come back with their original IDs.
/// It's only allowed while the captured workspaces are still attached
/// and hold the same tiling windows (see `can_restore`), i.e. no tiling
/// window was managed, unmanaged, replaced or moved elsewhere in the
/// meantime.
///
/// Anything outside the workspace subtrees is left alone: the root's
/// and monitors' focus order (i.e. the focused monitor and the displayed
/// workspaces) and non-tiling windows, which may change while the
/// checkpoint is held.
#[derive(Debug)]
pub struct TreeCheckpoint {
  /// Records of the captured workspaces and their tiling descendants.
  records: Vec<ContainerRecord>,

  /// Captured workspaces.
  workspaces: Vec<Workspace>,

  /// IDs of the tiling windows inside the captured workspaces.
  window_ids: HashSet<Uuid>,
}

impl TreeCheckpoint {
  /// Captures the given workspace's subtree.
  #[must_use]
  pub fn capture(workspace: &Workspace) -> Self {
    let mut checkpoint = Self {
      records: vec![],
      workspaces: vec![],
      window_ids: HashSet::new(),
    };

    checkpoint.add_workspace(workspace);
    checkpoint
  }

  /// Adds a workspace's subtree to the checkpoint. Does nothing if the
  /// workspace is already captured.
  pub fn add_workspace(&mut self, workspace: &Workspace) {
    if self.has_workspace(&workspace.id()) {
      return;
    }

    for container in workspace.self_and_descendants() {
      if container.is_non_tiling_window() {
        continue;
      }

      if container.is_tiling_window() {
        self.window_ids.insert(container.id());
      }

      self.records.push(ContainerRecord::capture(&container));
    }

    self.workspaces.push(workspace.clone());
  }

  /// Gets whether the workspace with the given ID is captured.
  #[must_use]
  pub fn has_workspace(&self, workspace_id: &Uuid) -> bool {
    self
      .workspaces
      .iter()
      .any(|workspace| workspace.id() == *workspace_id)
  }

  /// Gets the captured workspaces, starting with the one passed to
  /// `capture`.
  #[must_use]
  pub fn workspaces(&self) -> &[Workspace] {
    &self.workspaces
  }

  /// Gets whether the checkpoint can be restored without losing or
  /// resurrecting anything: the captured workspaces and tiling windows
  /// are still attached, and the captured workspaces hold exactly the
  /// captured tiling windows.
  #[must_use]
  pub fn can_restore(&self) -> bool {
    let are_workspaces_attached = self
      .workspaces
      .iter()
      .all(|workspace| !workspace.is_detached());

    let are_windows_attached = self
      .records
      .iter()
      .filter(|record| record.container.is_tiling_window())
      .all(|record| !record.container.is_detached());

    let current_window_ids = self
      .workspaces
      .iter()
      .flat_map(CommonGetters::descendants)
      .filter(Container::is_tiling_window)
      .map(|container| container.id())
      .collect::<HashSet<_>>();

    are_workspaces_attached
      && are_windows_attached
      && current_window_ids == self.window_ids
  }

  /// Restores the captured state exactly.
  ///
  /// Split containers created since the capture are detached and
  /// emptied. Returns an error, without changing anything, if
  /// `can_restore` is `false`.
  pub fn restore(&self) -> anyhow::Result<()> {
    if !self.can_restore() {
      bail!("Container tree changed since the checkpoint was taken.");
    }

    let recorded_ids = self
      .records
      .iter()
      .map(|record| record.container.id())
      .collect::<HashSet<_>>();

    // Containers created since the capture (only split containers, as
    // checked above) become unreachable once the records are restored.
    let created = self
      .workspaces
      .iter()
      .flat_map(CommonGetters::descendants)
      .filter(|container| {
        !container.is_non_tiling_window()
          && !recorded_ids.contains(&container.id())
      })
      .collect::<Vec<_>>();

    for record in &self.records {
      record.restore();
    }

    for container in created {
      *container.borrow_parent_mut() = None;
      container.borrow_children_mut().clear();
      container.borrow_child_focus_order_mut().clear();
    }

    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use wm_common::GapsConfig;

  use super::*;
  use crate::{
    commands::container::{
      attach_container, detach_container, set_focused_descendant,
    },
    models::{Monitor, NonTilingWindow, SplitContainer, TilingWindow},
  };

  /// Builds `monitor > workspace H[1 V[2 3]]` and returns the monitor,
  /// the workspace and the three windows.
  fn tree() -> (Monitor, Workspace, [TilingWindow; 3]) {
    let windows = [
      TilingWindow::mock().tiling_size(0.5).call(),
      TilingWindow::mock().tiling_size(0.5).call(),
      TilingWindow::mock().tiling_size(0.5).call(),
    ];

    let split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![
        windows[1].clone().into(),
        windows[2].clone().into(),
      ])
      .call();

    let workspace = Workspace::mock()
      .tiling_containers(vec![windows[0].clone().into(), split.into()])
      .call();

    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    (monitor, workspace, windows)
  }

  /// Describes a container subtree as a string, e.g. `H[a V[b c]]`.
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

  #[test]
  fn restores_flattened_split_exactly() {
    let (_monitor, workspace, windows) = tree();
    let names = [
      (windows[0].id(), "a"),
      (windows[1].id(), "b"),
      (windows[2].id(), "c"),
    ];
    let split_id = windows[1].parent().map(|parent| parent.id());
    let sizes = windows
      .iter()
      .map(TilingSizeGetters::tiling_size)
      .collect::<Vec<_>>();

    let checkpoint = TreeCheckpoint::capture(&workspace);

    // Detach window `c`, which flattens the split.
    super::super::placement::detach_dragged_window(&windows[2])
      .expect("Detach should work.");
    assert_eq!(describe(&workspace.clone().into(), &names), "H[a b]");

    // Attaching `c` elsewhere creates a new split.
    let new_split = SplitContainer::new(
      TilingDirection::Vertical,
      GapsConfig::default(),
    );
    crate::commands::container::wrap_in_split_container(
      &new_split,
      &workspace.clone().into(),
      &[windows[0].clone().into()],
    )
    .expect("Wrap should work.");
    attach_container(
      &windows[2].clone().into(),
      &new_split.clone().into(),
      Some(0),
    )
    .expect("Attach should work.");
    assert_eq!(describe(&workspace.clone().into(), &names), "H[V[c a] b]");

    assert!(checkpoint.can_restore());
    checkpoint.restore().expect("Restore should work.");

    assert_eq!(describe(&workspace.clone().into(), &names), "H[a V[b c]]");
    assert_eq!(windows[1].parent().map(|parent| parent.id()), split_id);
    assert_eq!(
      windows
        .iter()
        .map(TilingSizeGetters::tiling_size)
        .collect::<Vec<_>>(),
      sizes
    );
    assert!(new_split.is_detached());
    assert_eq!(new_split.child_count(), 0);
  }

  #[test]
  fn refuses_restore_after_window_removed() {
    let (_monitor, workspace, windows) = tree();
    let checkpoint = TreeCheckpoint::capture(&workspace);

    // Another window goes away (e.g. it was closed) after the capture.
    detach_container(windows[0].clone().into())
      .expect("Detach should work.");

    assert!(!checkpoint.can_restore());
    assert!(checkpoint.restore().is_err());
    // Nothing was changed by the refused restore.
    assert!(windows[0].is_detached());
  }

  #[test]
  fn refuses_restore_after_window_added() {
    let (_monitor, workspace, _) = tree();
    let checkpoint = TreeCheckpoint::capture(&workspace);

    let extra = TilingWindow::mock().call();
    attach_container(&extra.into(), &workspace.clone().into(), None)
      .expect("Attach should work.");

    assert!(!checkpoint.can_restore());
  }

  #[test]
  fn keeps_non_tiling_windows_opened_or_closed_since_capture() {
    let (_monitor, workspace, windows) = tree();
    let closed = NonTilingWindow::mock().call();
    attach_container(
      &closed.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .expect("Attach should work.");

    let checkpoint = TreeCheckpoint::capture(&workspace);

    // A floating window opens and gets focus; another one closes.
    let opened = NonTilingWindow::mock().call();
    attach_container(
      &opened.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .expect("Attach should work.");
    set_focused_descendant(&opened.clone().into(), None);
    detach_container(closed.clone().into()).expect("Detach should work.");

    assert!(checkpoint.can_restore());
    checkpoint.restore().expect("Restore should work.");

    let children = workspace
      .children()
      .iter()
      .map(CommonGetters::id)
      .collect::<Vec<_>>();
    let split_id = windows[1].parent().map(|parent| parent.id());
    assert_eq!(
      children,
      vec![
        windows[0].id(),
        split_id.expect("Window has a parent."),
        opened.id()
      ]
    );
    assert_eq!(
      workspace.borrow_child_focus_order().front(),
      Some(&opened.id())
    );
    assert!(closed.is_detached());
  }

  #[test]
  fn leaves_monitor_focus_order_alone() {
    // Workspace 2 is displayed after the capture (e.g. a workspace
    // switch mid-drag): restoring workspace 1 must not undo that.
    let (monitor, workspace, windows) = tree();
    let other = TilingWindow::mock().call();
    let other_workspace = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![other.clone().into()])
      .call();
    attach_container(
      &other_workspace.clone().into(),
      &monitor.clone().into(),
      None,
    )
    .expect("Attach should work.");
    set_focused_descendant(&windows[0].clone().into(), None);

    let checkpoint = TreeCheckpoint::capture(&workspace);
    set_focused_descendant(&other.clone().into(), None);
    checkpoint.restore().expect("Restore should work.");

    assert_eq!(
      monitor
        .displayed_workspace()
        .map(|workspace| workspace.id()),
      Some(other_workspace.id())
    );
  }
}
