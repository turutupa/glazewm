//! Puts a saved session back into a freshly populated `WmState`.
//!
//! Runs at startup, after the monitors were added and before any window
//! is managed. Windows of the snapshot are only restored if a live window
//! still has their handle, process and class (see `claim_window`); the
//! rest of the snapshot is pruned around them so the tree stays valid.
//! Windows that aren't restored are left to `manage_window`.

use std::collections::{HashMap, HashSet};

use anyhow::Context;
use tracing::{info, warn};
use uuid::Uuid;
use wm_common::{
  DisplayState, GapsConfig, VecDequeExt, WindowRuleConfig, WindowState,
};
use wm_platform::NativeWindow;

use super::snapshot::{
  rule_fingerprint, SavedNode, SavedScratchpadEntry, SavedWindow,
  SavedWindowState, SavedWorkspace, SessionSnapshot,
};
use crate::{
  commands::{
    container::{
      flatten_child_split_containers, move_container_within_tree,
    },
    monitor::move_workspace_to_monitor,
    workspace::{
      activate_workspace, deactivate_workspace, sort_workspaces,
    },
  },
  models::{
    Container, Monitor, MonitorIdentity, NativeWindowProperties,
    NonTilingWindow, SplitContainer, Sticky, TilingWindow,
    WindowContainer, Workspace, Zoom,
  },
  scratchpads::ScratchpadEntry,
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters,
    TilingSizeGetters, WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

/// Tolerance within which the tiling sizes of siblings are taken to sum
/// to 1, so that a snapshot of a valid tree is restored exactly.
const TILING_SIZE_TOLERANCE: f32 = 1e-4;

/// A window that exists now, which a saved window can be restored to.
#[derive(Clone, Debug)]
pub struct LiveWindow {
  /// The native window.
  pub native: NativeWindow,

  /// Its current native properties.
  pub properties: NativeWindowProperties,

  /// ID of the process that owns it.
  pub process_id: u32,

  /// Whether it's hidden, e.g. because a previous run of the WM hid it
  /// and couldn't show it again. Such a window is shown again if it's
  /// restored on a displayed workspace.
  pub is_hidden: bool,
}

/// Restores a snapshot into the state.
///
/// `live_windows` are the manageable windows that exist now, keyed by
/// their native handle (see `handle_of`). Each is restored at most once.
/// `fallback_monitor` gets the workspaces of saved monitors that aren't
/// connected anymore (the first monitor if `None`), unless they're bound
/// to another connected monitor (`bind_to_monitor`).
///
/// Never leaves a half-restored window behind: a workspace that can't be
/// restored is skipped (and logged), and its windows are left to
/// `manage_window`, like any window that isn't in the tree afterwards.
/// Every monitor keeps a workspace. Doesn't set focus, which the caller
/// does once every window is managed.
///
/// Returns the IDs of the restored windows, in the tree and hidden.
pub fn restore_snapshot(
  snapshot: SessionSnapshot,
  live_windows: &mut HashMap<i64, LiveWindow>,
  fallback_monitor: Option<Monitor>,
  state: &mut WmState,
  config: &UserConfig,
) -> HashSet<Uuid> {
  let mut restorer = Restorer::new(live_windows, config);

  let monitors = state.monitors();
  let identities = monitors
    .iter()
    .map(|monitor| {
      MonitorIdentity::from_properties(&monitor.native_properties())
    })
    .collect::<Vec<_>>();

  let Some(fallback_monitor) =
    fallback_monitor.or_else(|| monitors.first().cloned())
  else {
    warn!("No monitor to restore the session on.");
    return HashSet::new();
  };

  // Workspace names in their monitor's focus order, for each monitor the
  // snapshot had and that is still connected.
  let mut focus_orders = Vec::<(Monitor, Vec<String>)>::new();

  for saved_monitor in snapshot.monitors {
    let matched = match_monitor(&saved_monitor.identity, &identities)
      .and_then(|index| monitors.get(index).cloned());

    if matched.is_none() {
      info!(
        "Monitor {} is gone. Restoring its workspaces on {}, or on the \
         monitor they're bound to.",
        saved_monitor.identity.device_name, fallback_monitor
      );
    }

    let mut workspaces = saved_monitor.workspaces;
    workspaces.sort_by_key(|workspace| workspace.focus_rank);

    if let Some(monitor) = &matched {
      let is_new = focus_orders
        .iter()
        .all(|(other, _)| other.id() != monitor.id());

      if is_new {
        focus_orders.push((
          monitor.clone(),
          workspaces.iter().map(|ws| ws.name.clone()).collect(),
        ));
      }
    }

    for saved_workspace in workspaces {
      let name = saved_workspace.name.clone();

      // A workspace of a monitor that's gone goes to the monitor it's
      // bound to, if that one is connected.
      let target_monitor = matched.clone().unwrap_or_else(|| {
        bound_monitor(&name, &monitors, config)
          .unwrap_or_else(|| fallback_monitor.clone())
      });

      if let Err(err) = restore_workspace(
        saved_workspace,
        &target_monitor,
        matched.is_none(),
        &mut restorer,
        state,
        config,
      ) {
        warn!("Failed to restore workspace {name}: {err:?}");
      }
    }
  }

  for (monitor, names) in focus_orders {
    restore_focus_order(&monitor, &names, state);
  }

  restore_scratchpads(
    snapshot.scratchpads.entries,
    &mut restorer,
    state,
    config,
  );

  let restored_ids = restorer.claimed_ids;
  state
    .scratchpads
    .restore_memory(snapshot.scratchpads.memory, |window_id| {
      restored_ids.contains(&window_id)
    });

  // Only a workspace that's still configured can be toggled back to.
  state.recent_workspace_name =
    snapshot.recent_workspace_name.filter(|name| {
      config
        .value
        .workspaces
        .iter()
        .any(|workspace| workspace.name == *name)
    });

  if let Err(err) = ensure_monitors_have_workspace(state, config) {
    warn!("Failed to give every monitor a workspace: {err:?}");
  }

  if let Err(err) = deactivate_unused_workspaces(state) {
    warn!("Failed to deactivate unused workspaces: {err:?}");
  }

  restored_ids
}

/// Gets the connected monitor that the named workspace is bound to
/// (`bind_to_monitor`), if any.
fn bound_monitor(
  name: &str,
  monitors: &[Monitor],
  config: &UserConfig,
) -> Option<Monitor> {
  let index = config
    .value
    .workspaces
    .iter()
    .find(|workspace| workspace.name == name)?
    .bind_to_monitor?;

  monitors
    .iter()
    .find(|monitor| monitor.index() == index as usize)
    .cloned()
}

/// Finds the connected monitor that a saved monitor identity refers to.
///
/// Matches by device UUID or device path first. Otherwise falls back to
/// the hardware ID, but only if exactly one connected monitor has it.
///
/// Returns the index of the monitor in `connected`.
pub fn match_monitor(
  saved: &MonitorIdentity,
  connected: &[MonitorIdentity],
) -> Option<usize> {
  connected
    .iter()
    .position(|identity| identity.is_same_device(saved))
    .or_else(|| {
      let mut matches = connected
        .iter()
        .enumerate()
        .filter(|(_, identity)| identity.shares_hardware_id(saved))
        .map(|(index, _)| index);

      let index = matches.next()?;
      matches.next().is_none().then_some(index)
    })
}

/// Prunes a saved list of children down to what can be restored.
///
/// Keeps the windows that `keep` accepts, drops splits left empty and
/// replaces splits left with one child by that child (which takes the
/// split's place and size). Non-tiling windows are only kept as
/// children of a workspace. Tiling sizes of the remaining siblings are
/// normalized to sum to 1; a missing or invalid one (e.g. `null`, which
/// is how JSON saves a size that isn't finite) is replaced.
pub fn prune_children(
  children: Vec<SavedNode>,
  is_workspace: bool,
  keep: &mut dyn FnMut(&SavedWindow) -> bool,
) -> Vec<SavedNode> {
  let mut pruned = children
    .into_iter()
    .filter_map(|node| prune_node(node, is_workspace, keep))
    .collect::<Vec<_>>();

  normalize_tiling_sizes(&mut pruned);
  pruned
}

/// Prunes a saved node (see `prune_children`).
///
/// Returns `None` if nothing of it is left.
fn prune_node(
  node: SavedNode,
  is_workspace_child: bool,
  keep: &mut dyn FnMut(&SavedWindow) -> bool,
) -> Option<SavedNode> {
  match node {
    SavedNode::Window(mut window) => {
      let is_tiling =
        matches!(window.window.state, SavedWindowState::Tiling);

      // Whether a window is tiling follows its state. A tiling window
      // without a size gets an invalid one, which is then replaced.
      window.tiling_size = if is_tiling {
        Some(window.tiling_size.unwrap_or(f32::NAN))
      } else {
        None
      };

      ((is_tiling || is_workspace_child) && keep(&window.window))
        .then_some(SavedNode::Window(window))
    }
    SavedNode::Split(mut split) => {
      split.children = prune_children(split.children, false, keep);

      match split.children.len() {
        0 => None,
        1 => {
          let mut child = split.children.pop()?;
          child.set_tiling_size(split.tiling_size);
          child.set_focus_rank(split.focus_rank);
          Some(child)
        }
        _ => Some(SavedNode::Split(split)),
      }
    }
  }
}

/// Scales the tiling sizes of sibling nodes so that they sum to 1.
///
/// Sizes that already sum to 1 are left as they are. Sizes that can't be
/// scaled (not finite, or not positive) are replaced by equal sizes.
#[allow(clippy::cast_precision_loss)]
fn normalize_tiling_sizes(nodes: &mut [SavedNode]) {
  let sizes = nodes
    .iter()
    .filter_map(SavedNode::tiling_size)
    .collect::<Vec<_>>();

  if sizes.is_empty() {
    return;
  }

  let is_valid = sizes.iter().all(|size| size.is_finite() && *size > 0.0);
  let sum = sizes.iter().sum::<f32>();

  if is_valid && (sum - 1.0).abs() <= TILING_SIZE_TOLERANCE {
    return;
  }

  let equal_size = 1.0 / sizes.len() as f32;

  for node in nodes.iter_mut() {
    if let Some(size) = node.tiling_size() {
      node.set_tiling_size(if is_valid { size / sum } else { equal_size });
    }
  }
}

/// What a restore keeps track of besides the state.
struct Restorer<'a> {
  /// Live windows not restored yet, keyed by native handle.
  live_windows: &'a mut HashMap<i64, LiveWindow>,

  /// Live windows claimed by saved windows but not yet built, keyed by
  /// the saved window's ID.
  claimed: HashMap<Uuid, LiveWindow>,

  /// IDs of the saved windows that were claimed.
  claimed_ids: HashSet<Uuid>,

  /// Window rules of the config, by their fingerprint.
  rules: HashMap<String, WindowRuleConfig>,

  /// Gaps of the config, which tiling containers keep a copy of.
  gaps: GapsConfig,
}

impl<'a> Restorer<'a> {
  /// Creates a restorer for the given live windows.
  fn new(
    live_windows: &'a mut HashMap<i64, LiveWindow>,
    config: &UserConfig,
  ) -> Self {
    let rules = config
      .all_window_rules()
      .into_iter()
      .filter_map(|rule| {
        rule_fingerprint(&rule).map(|fingerprint| (fingerprint, rule))
      })
      .collect();

    Self {
      live_windows,
      claimed: HashMap::new(),
      claimed_ids: HashSet::new(),
      rules,
      gaps: config.value.gaps.clone(),
    }
  }

  /// Claims the live window that a saved window refers to, if there is
  /// one: same handle, same process ID and name, and on Windows the same
  /// class name. That rules out a handle that was reused by a window of
  /// another process. A window that was minimized and no longer is (or
  /// the other way around) isn't claimed either, since its state no
  /// longer holds.
  ///
  /// Returns whether it was claimed.
  fn claim_window(&mut self, saved: &SavedWindow) -> bool {
    if self.claimed_ids.contains(&saved.id) {
      warn!("Window {} is twice in the session. Skipping it.", saved.id);
      return false;
    }

    let Some(live) = self.live_windows.get(&saved.handle) else {
      return false;
    };

    #[cfg(target_os = "windows")]
    let is_same_class = saved
      .class_name
      .as_ref()
      .is_none_or(|class_name| *class_name == live.properties.class_name);

    #[cfg(not(target_os = "windows"))]
    let is_same_class = true;

    let is_same_window = live.process_id == saved.process_id
      && live.properties.process_name == saved.process_name
      && is_same_class;

    if !is_same_window {
      info!(
        "Handle of window {} now belongs to another window. Skipping it.",
        saved.id
      );
      return false;
    }

    let was_minimized = matches!(saved.state, SavedWindowState::Minimized);

    if was_minimized != live.properties.is_minimized {
      info!(
        "Window {} was minimized or restored meanwhile. Skipping it.",
        saved.id
      );
      return false;
    }

    if let Some(live) = self.live_windows.remove(&saved.handle) {
      self.claimed.insert(saved.id, live);
      self.claimed_ids.insert(saved.id);
    }

    true
  }

  /// Builds the container of a claimed window.
  ///
  /// Returns `None` if the window wasn't claimed.
  fn build_window(
    &mut self,
    saved: &SavedWindow,
    tiling_size: Option<f32>,
  ) -> Option<WindowContainer> {
    let live = self.claimed.remove(&saved.id)?;

    // Rules that changed in the config since count as not done.
    let done_window_rules = saved
      .done_window_rules
      .iter()
      .filter_map(|fingerprint| self.rules.get(fingerprint).cloned())
      .collect::<Vec<_>>();

    let state = WindowState::from(&saved.state);
    let prev_state = saved.prev_state.as_ref().map(WindowState::from);
    let border_delta = (&saved.border_delta).into();
    let floating_placement = (&saved.floating_placement).into();
    let is_hidden = live.is_hidden;

    let window: WindowContainer = if let Some(tiling_size) = tiling_size {
      let window = TilingWindow::new(
        Some(saved.id),
        live.native,
        live.properties,
        prev_state,
        border_delta,
        floating_placement,
        saved.has_custom_floating_placement,
        self.gaps.clone(),
        done_window_rules,
        None,
      );

      window.set_tiling_size(tiling_size);
      window.into()
    } else {
      let window = NonTilingWindow::new(
        Some(saved.id),
        live.native,
        live.properties,
        state,
        prev_state,
        border_delta,
        None,
        floating_placement,
        saved.has_custom_floating_placement,
        done_window_rules,
        None,
      );

      window.set_sticky(saved.sticky.as_ref().map(|sticky| Sticky {
        shown_on_top_before: sticky.shown_on_top_before,
      }));

      window.into()
    };

    // The redraw shows a hidden window if its workspace is displayed, and
    // leaves it hidden otherwise.
    if is_hidden {
      window.set_display_state(DisplayState::Hidden);
    }

    Some(window)
  }

  /// Builds the containers of pruned saved children under a parent that
  /// has no children yet, with the saved focus order.
  fn build_children(
    &mut self,
    parent: &Container,
    children: Vec<SavedNode>,
  ) {
    let mut focus_ranks = Vec::new();

    for node in children {
      let focus_rank = node.focus_rank();

      let child: Option<Container> = match node {
        SavedNode::Window(window) => self
          .build_window(&window.window, window.tiling_size)
          .map(Into::into),
        SavedNode::Split(split) => {
          let container =
            SplitContainer::new(split.tiling_direction, self.gaps.clone());
          container.set_tiling_layout(split.tiling_layout);
          container.set_tiling_size(split.tiling_size);

          let container = Container::from(container);
          self.build_children(&container, split.children);
          Some(container)
        }
      };

      if let Some(child) = child {
        focus_ranks.push((focus_rank, child.id()));
        parent.borrow_children_mut().push_back(child.clone());
        *child.borrow_parent_mut() = Some(parent.clone());
      }
    }

    focus_ranks.sort_by_key(|(focus_rank, _)| *focus_rank);
    *parent.borrow_child_focus_order_mut() =
      focus_ranks.into_iter().map(|(_, id)| id).collect();
  }
}

/// Restores a workspace and its windows onto the given monitor.
///
/// The workspace is moved there if it's active elsewhere, and activated
/// there if it isn't active. It stays where it is if moving it would
/// leave its monitor without a workspace (see `ensure_workspace`). A
/// workspace that's no longer in the config is skipped, and so is one
/// that already has windows.
fn restore_workspace(
  saved: SavedWorkspace,
  monitor: &Monitor,
  is_relocated: bool,
  restorer: &mut Restorer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(workspace) =
    ensure_workspace(&saved.name, monitor, state, config)?
  else {
    info!(
      "Workspace {} is no longer in the config. Not restoring it.",
      saved.name
    );
    return Ok(());
  };

  if workspace.has_children() {
    warn!(
      "Workspace {} already has windows. Not restoring it.",
      workspace
    );
    return Ok(());
  }

  // A workspace that stayed on another monitor is restored there, like
  // one whose monitor is gone.
  let is_relocated = is_relocated
    || workspace
      .monitor()
      .is_none_or(|other| other.id() != monitor.id());

  workspace.set_tiling_direction(saved.tiling_direction);
  workspace.set_tiling_layout(saved.tiling_layout);

  let children = prune_children(saved.children, true, &mut |window| {
    restorer.claim_window(window)
  });

  let container = Container::from(workspace.clone());
  restorer.build_children(&container, children);
  flatten_bottom_up(&container)?;

  // A workspace whose monitor is gone keeps its floating windows on the
  // new monitor, like `move_workspace_to_monitor` does.
  if is_relocated {
    let workspace_rect = workspace.to_rect()?;

    for window in workspace
      .descendants()
      .filter_map(|descendant| descendant.as_window_container().ok())
    {
      window.set_has_pending_dpi_adjustment(true);
      window.set_floating_placement(
        window
          .floating_placement()
          .translate_to_center(&workspace_rect),
      );
    }
  }

  if let Some(zoom) = saved.zoom {
    let tiling_window_ids = workspace
      .descendants()
      .filter_map(|descendant| descendant.as_tiling_window().cloned())
      .map(|window| window.id())
      .collect::<HashSet<_>>();

    if tiling_window_ids.contains(&zoom.window_id) {
      workspace.set_zoom(Some(Zoom {
        window_id: zoom.window_id,
        maximized: zoom.maximized,
        tiling_window_ids,
      }));

      // Marks the window as fullscreen for the taskbar again.
      state.pending_zoom_changes.push(zoom.window_id);
    }
  }

  state.pending_sync.queue_container_to_redraw(workspace);
  Ok(())
}

/// Gets the workspace with the given name on the given monitor, moving
/// or activating it there as needed.
///
/// A workspace that's the only one of another monitor is only moved if
/// a workspace can be activated there in its place. Otherwise it stays
/// on that monitor, which must never be left without a workspace.
///
/// Returns `None` if no workspace of that name is in the config.
fn ensure_workspace(
  name: &str,
  monitor: &Monitor,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<Option<Workspace>> {
  if let Some(workspace) = state.workspace_by_name(name) {
    let origin = workspace.monitor().context("No monitor.")?;

    if origin.id() == monitor.id() {
      return Ok(Some(workspace));
    }

    // Activated before the move, so that a move never happens unless the
    // origin keeps a workspace.
    if origin.child_count() == 1 {
      if let Err(err) =
        activate_workspace(None, Some(origin.clone()), state, config)
      {
        info!(
          "Restoring workspace {name} on {origin}, which has no other \
           workspace to display: {err}"
        );

        return Ok(Some(workspace));
      }
    }

    move_workspace_to_monitor(&workspace, monitor, state, config)?;
    return Ok(Some(workspace));
  }

  let is_configured = config
    .value
    .workspaces
    .iter()
    .any(|workspace| workspace.name == name);

  if !is_configured {
    return Ok(None);
  }

  activate_workspace(Some(name), Some(monitor.clone()), state, config)?;

  state
    .workspace_by_name(name)
    .context("Activated workspace not found.")
    .map(Some)
}

/// Flattens redundant split containers in a restored subtree, children
/// first.
fn flatten_bottom_up(container: &Container) -> anyhow::Result<()> {
  let splits = container
    .children()
    .into_iter()
    .filter(Container::is_split)
    .collect::<Vec<_>>();

  for split in &splits {
    flatten_bottom_up(split)?;
  }

  flatten_child_split_containers(container)
}

/// Puts a monitor's workspaces back in their saved focus order, which
/// also makes the saved displayed workspace the displayed one.
/// Workspaces that weren't saved for the monitor come after them.
fn restore_focus_order(
  monitor: &Monitor,
  names: &[String],
  state: &WmState,
) {
  let ids = names
    .iter()
    .filter_map(|name| state.workspace_by_name(name))
    .filter(|workspace| {
      workspace
        .monitor()
        .is_some_and(|other| other.id() == monitor.id())
    })
    .map(|workspace| workspace.id())
    .collect::<Vec<_>>();

  let mut focus_order = monitor.borrow_child_focus_order_mut();

  for id in ids.into_iter().rev() {
    focus_order.shift_to_index(0, id);
  }
}

/// Restores scratchpad entries. A hidden window is restored as hidden,
/// out of the tree; a shown one only if its window was restored in the
/// tree. Entries of named scratchpads that are no longer in the config
/// are dropped.
fn restore_scratchpads(
  entries: Vec<SavedScratchpadEntry>,
  restorer: &mut Restorer,
  state: &mut WmState,
  config: &UserConfig,
) {
  for entry in entries {
    let is_configured = entry.name.as_ref().is_none_or(|name| {
      config
        .value
        .scratchpads
        .iter()
        .any(|scratchpad| scratchpad.name == *name)
    });

    if !is_configured {
      info!("Scratchpad {:?} is no longer in the config.", entry.name);
      continue;
    }

    // A hidden window is restored out of the tree, while a shown one
    // must have been restored in the tree.
    let (window, hidden_window) = if let Some(saved) = &entry.hidden_window
    {
      let Some(window) =
        restore_hidden_window(saved, entry.window_id, restorer)
      else {
        continue;
      };

      (WindowContainer::from(window.clone()), Some(window))
    } else {
      let Some(window) = state
        .container_by_id(entry.window_id)
        .and_then(|container| container.as_window_container().ok())
      else {
        continue;
      };

      (window, None)
    };

    state.scratchpads.insert(ScratchpadEntry::new(
      entry.name,
      window.id(),
      window.native().clone(),
    ));

    if let Some(hidden_window) = hidden_window {
      state.scratchpads.stash(window.id(), hidden_window);
    }

    state
      .scratchpads
      .set_prev_focus(entry.window_id, entry.prev_focus_id);
  }
}

/// Restores the hidden window of a scratchpad entry, as a hidden
/// floating window out of the tree.
///
/// Returns `None` if it can't be restored: it's no longer open, it isn't
/// the entry's window, or it isn't floating.
fn restore_hidden_window(
  saved: &SavedWindow,
  window_id: Uuid,
  restorer: &mut Restorer,
) -> Option<NonTilingWindow> {
  // Hidden scratchpads are always floating. Any other state (only in an
  // edited file) would make the window impossible to place or describe.
  let is_floating =
    matches!(saved.state, SavedWindowState::Floating { .. });

  if saved.id != window_id || !is_floating || !restorer.claim_window(saved)
  {
    return None;
  }

  let window = restorer
    .build_window(saved, None)?
    .as_non_tiling_window()
    .cloned()?;

  window.set_display_state(DisplayState::Hidden);
  Some(window)
}

/// Gives every monitor without a workspace one, in case a restore step
/// failed halfway: a newly activated one if a configured workspace is
/// inactive, or else a hidden one (preferably empty) of a monitor that
/// has several.
pub(super) fn ensure_monitors_have_workspace(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  for monitor in state.monitors() {
    if monitor.child_count() > 0
      || activate_workspace(None, Some(monitor.clone()), state, config)
        .is_ok()
    {
      continue;
    }

    let workspace = state
      .workspaces()
      .into_iter()
      .filter(|workspace| {
        !workspace.is_displayed()
          && workspace
            .monitor()
            .is_some_and(|other| other.child_count() > 1)
      })
      .min_by_key(CommonGetters::has_children)
      .with_context(|| format!("No workspace to give {monitor}."))?;

    info!("Moving workspace {workspace} to {monitor}, which has none.");

    move_container_within_tree(
      &workspace.clone().into(),
      &monitor.clone().into(),
      0,
      state,
    )?;

    let workspace_rect = workspace.to_rect()?;

    for window in workspace
      .descendants()
      .filter_map(|descendant| descendant.as_window_container().ok())
    {
      window.set_has_pending_dpi_adjustment(true);
      window.set_floating_placement(
        window
          .floating_placement()
          .translate_to_center(&workspace_rect),
      );
    }

    sort_workspaces(&monitor, config)?;
    state.pending_sync.queue_container_to_redraw(workspace);
  }

  Ok(())
}

/// Deactivates the workspaces that are empty, not displayed and not
/// `keep_alive`, e.g. the ones activated on startup before the saved
/// workspaces took their place. A monitor's only workspace is never
/// deactivated.
fn deactivate_unused_workspaces(state: &WmState) -> anyhow::Result<()> {
  for workspace in state.workspaces() {
    let is_only_workspace = workspace
      .monitor()
      .is_none_or(|monitor| monitor.child_count() <= 1);

    if !workspace.config().keep_alive
      && !workspace.has_children()
      && !workspace.is_displayed()
      && !is_only_workspace
    {
      deactivate_workspace(workspace, state)?;
    }
  }

  Ok(())
}
