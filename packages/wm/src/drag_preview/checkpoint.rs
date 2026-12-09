//! Exact snapshot and restore of parts of the container tree.

use std::collections::{HashSet, VecDeque};

use anyhow::bail;
use uuid::Uuid;
use wm_common::TilingDirection;

use crate::{
  models::{Container, RootContainer, Workspace},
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
  fn restore(&self) {
    let container = &self.container;

    container.borrow_parent_mut().clone_from(&self.parent);
    container.borrow_children_mut().clone_from(&self.children);
    container
      .borrow_child_focus_order_mut()
      .clone_from(&self.child_focus_order);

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
}

/// Exact snapshot of the root, the monitors and a set of workspace
/// subtrees: parents, children, focus order, tiling sizes and
/// directions.
///
/// Restoring re-links the same container instances, so split containers
/// that were flattened in between come back with their original IDs.
/// It's only allowed while the same windows are still in the captured
/// workspaces (see `can_restore`), i.e. nothing was managed, unmanaged
/// or replaced there in the meantime.
#[derive(Debug)]
pub struct TreeCheckpoint {
  /// Records of the root, the monitors and the captured workspaces'
  /// subtrees.
  records: Vec<ContainerRecord>,

  /// Captured workspaces.
  workspaces: Vec<Workspace>,

  /// IDs of the non-split containers inside the captured workspaces
  /// (the workspaces themselves and their windows).
  leaf_ids: HashSet<Uuid>,
}

impl TreeCheckpoint {
  /// Captures the root, its monitors and the given workspace's subtree.
  #[must_use]
  pub fn capture(root: &RootContainer, workspace: &Workspace) -> Self {
    let root: Container = root.clone().into();

    let mut checkpoint = Self {
      records: root
        .children()
        .iter()
        .chain(std::iter::once(&root))
        .map(ContainerRecord::capture)
        .collect(),
      workspaces: vec![],
      leaf_ids: HashSet::new(),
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
      if !container.is_split() {
        self.leaf_ids.insert(container.id());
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
  /// resurrecting anything: the root and monitors still have the same
  /// children, every captured window is still attached, and the captured
  /// workspaces hold exactly the captured windows.
  #[must_use]
  pub fn can_restore(&self) -> bool {
    let is_root_or_monitor_unchanged = self
      .records
      .iter()
      .filter(|record| {
        record.container.is_root() || record.container.is_monitor()
      })
      .all(|record| {
        let current = record.container.borrow_children();
        current.len() == record.children.len()
          && current
            .iter()
            .zip(&record.children)
            .all(|(current, recorded)| current.id() == recorded.id())
      });

    let are_leaves_attached = self
      .records
      .iter()
      .filter(|record| !record.container.is_split())
      .all(|record| {
        record.container.is_detached() == record.parent.is_none()
      });

    let current_leaf_ids = self
      .workspaces
      .iter()
      .flat_map(CommonGetters::self_and_descendants)
      .filter(|container| !container.is_split())
      .map(|container| container.id())
      .collect::<HashSet<_>>();

    is_root_or_monitor_unchanged
      && are_leaves_attached
      && current_leaf_ids == self.leaf_ids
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
      .filter(|container| !recorded_ids.contains(&container.id()))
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
    commands::container::detach_container,
    models::{Monitor, SplitContainer, TilingWindow},
  };

  /// Builds `root > monitor > workspace H[1 V[2 3]]` and returns the
  /// root, the workspace and the three windows.
  fn tree() -> (RootContainer, Workspace, [TilingWindow; 3]) {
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
    let root = RootContainer::new();
    crate::commands::container::attach_container(
      &monitor.into(),
      &root.clone().into(),
      None,
    )
    .expect("Monitor should attach.");

    (root, workspace, windows)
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
    let (root, workspace, windows) = tree();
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

    let checkpoint = TreeCheckpoint::capture(&root, &workspace);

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
    crate::commands::container::attach_container(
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
    let (root, workspace, windows) = tree();
    let checkpoint = TreeCheckpoint::capture(&root, &workspace);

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
    let (root, workspace, _) = tree();
    let checkpoint = TreeCheckpoint::capture(&root, &workspace);

    let extra = TilingWindow::mock().call();
    crate::commands::container::attach_container(
      &extra.into(),
      &workspace.clone().into(),
      None,
    )
    .expect("Attach should work.");

    assert!(!checkpoint.can_restore());
  }
}
