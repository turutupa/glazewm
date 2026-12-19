//! Tests of taking a snapshot of the state and restoring it.

use std::collections::{HashMap, HashSet};

use tokio::sync::mpsc;
use uuid::Uuid;
use wm_common::{
  DisplayState, FloatingStateConfig, FullscreenStateConfig,
  ScratchpadPosition, TilingDirection, TilingLayout, WindowState,
};
use wm_platform::{Dispatcher, Display, NativeWindow, Rect};

use super::{
  capture_snapshot, ensure_monitors_have_workspace, handle_of,
  prune_children, restore_snapshot, CaptureContext, LiveWindow,
  RuleFingerprints, SavedNode, SavedWindowState, SessionSnapshot,
};
use crate::{
  commands::container::{attach_container, set_focused_descendant},
  models::{
    Container, Monitor, NativeMonitorProperties, NonTilingWindow,
    SplitContainer, Sticky, TilingWindow, WindowContainer, Workspace,
    Zoom,
  },
  scratchpads::{
    Dock, PlacementKey, RelativePlacement, ResizeAnchor, ResizedSize,
    ScratchpadEntry,
  },
  traits::{
    CommonGetters, TilingDirectionGetters, TilingSizeGetters,
    WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

/// Login session of the snapshots in these tests.
const SESSION_KEY: &str = "session-a";

/// Device path (or UUID on macOS) of the monitor in these tests.
const MONITOR_PATH: &str = "monitor-a";

/// Creates the config of these tests: three workspaces, a named
/// scratchpad and a window rule.
fn config() -> UserConfig {
  UserConfig::mock_from_yaml(
    r"
workspaces:
  - name: '1'
  - name: '2'
  - name: '3'
scratchpads:
  - name: 'term'
window_rules:
  - commands: ['set-floating']
    match:
      - window_process: { equals: 'app5' }
",
  )
}

/// Creates a `WmState` with the given monitors attached.
fn mock_state(monitors: &[Monitor]) -> anyhow::Result<WmState> {
  let (event_tx, _) = mpsc::unbounded_channel();
  let (exit_tx, _) = mpsc::unbounded_channel();
  let state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);

  for monitor in monitors {
    attach_container(
      &monitor.clone().into(),
      &state.root_container.clone().into(),
      None,
    )?;
  }

  Ok(state)
}

/// Creates a monitor that is identified by `path`, with the given
/// workspaces.
fn monitor(
  path: &str,
  workspaces: Vec<Workspace>,
) -> anyhow::Result<Monitor> {
  #[cfg_attr(
    not(any(target_os = "windows", target_os = "macos")),
    allow(unused_mut)
  )]
  let mut properties = NativeMonitorProperties::mock()
    .device_name(path.to_string())
    .call();

  #[cfg(target_os = "windows")]
  {
    properties.device_path = Some(path.to_string());
  }

  #[cfg(target_os = "macos")]
  {
    properties.device_uuid = path.to_string();
  }

  let monitor = Monitor::new(Display::mock(), properties);

  for workspace in workspaces {
    attach_container(&workspace.into(), &monitor.clone().into(), None)?;
  }

  Ok(monitor)
}

/// Gets the ID of the process that owns a mock window in these tests.
fn process_id_of(native: &NativeWindow) -> Option<u32> {
  handle_of(native.id())
    .and_then(|handle| u32::try_from(handle).ok())
    .map(|handle| 1000 + handle)
}

/// Takes a snapshot of the state, with the window rules of the given
/// config.
fn capture(state: &WmState, config: &UserConfig) -> SessionSnapshot {
  let rules = RuleFingerprints::new(&config.all_window_rules());

  capture_snapshot(
    state,
    &mut CaptureContext {
      session_key: SESSION_KEY,
      rules: &rules,
      process_id_of: &mut |window| process_id_of(&window.native()),
    },
  )
}

/// Creates a tiling window with the given native handle.
fn tiling(handle: u32, tiling_size: f32) -> TilingWindow {
  TilingWindow::mock()
    .tiling_size(tiling_size)
    .process_name(format!("app{handle}"))
    .native(NativeWindow::mock_with_id(handle))
    .call()
}

/// Creates a non-tiling window with the given native handle and state.
fn non_tiling(handle: u32, state: WindowState) -> NonTilingWindow {
  NonTilingWindow::mock()
    .process_name(format!("app{handle}"))
    .floating_placement(Rect::from_xy(
      100 + 10 * i32::try_from(handle).unwrap_or_default(),
      80,
      400,
      300,
    ))
    .state(state)
    .native(NativeWindow::mock_with_id(handle))
    .call()
}

/// Creates a floating window with the given native handle.
fn floating(handle: u32) -> NonTilingWindow {
  non_tiling(
    handle,
    WindowState::Floating(FloatingStateConfig::default()),
  )
}

/// Creates a split container with the given children and layout.
fn split(
  tiling_direction: TilingDirection,
  tiling_layout: TilingLayout,
  children: Vec<(Container, f32)>,
) -> anyhow::Result<SplitContainer> {
  let split = SplitContainer::mock()
    .tiling_direction(tiling_direction)
    .call();
  split.set_tiling_layout(tiling_layout);

  for (child, _) in &children {
    attach_container(child, &split.clone().into(), None)?;
  }

  for (child, tiling_size) in children {
    child.as_tiling_container()?.set_tiling_size(tiling_size);
  }

  Ok(split)
}

/// Windows of the session built by `session_state`, by their handle.
struct Windows {
  tiling: HashMap<u32, TilingWindow>,
  non_tiling: HashMap<u32, NonTilingWindow>,
}

/// Builds a state with all that a session can have:
///
/// - Workspace 1 (horizontal, displayed): `t1` and a vertical accordion
///   with `t2` and a horizontal split of `t3` (zoomed and focused) and
///   `t4`; floating `f5` (sticky, custom placement, a done window rule),
///   fullscreen `f6`, minimized `m7`, and the shown named scratchpad
///   `f10`.
/// - Workspace 2 (vertical accordion): `t8` and `t9` (released from a
///   scratchpad).
/// - Hidden stash windows `h11` (docked as a panel) and `h12` (resized and
///   the stash's current window).
#[allow(clippy::too_many_lines)]
fn session_state(
  config: &UserConfig,
) -> anyhow::Result<(WmState, Windows)> {
  let t1 = tiling(1, 1.0);
  let t2 = tiling(2, 1.0);
  let t3 = tiling(3, 1.0);
  let t4 = tiling(4, 1.0);
  let t8 = tiling(8, 1.0);
  let t9 = tiling(9, 1.0);

  let f5 = floating(5);
  let f6 = non_tiling(
    6,
    WindowState::Fullscreen(FullscreenStateConfig {
      maximized: false,
      shown_on_top: true,
    }),
  );
  let m7 = non_tiling(7, WindowState::Minimized);
  let f10 = floating(10);
  let h11 = floating(11);
  let h12 = floating(12);

  m7.set_prev_state(WindowState::Tiling);
  f5.set_has_custom_floating_placement(true);
  f5.set_sticky(Some(Sticky {
    shown_on_top_before: Some(false),
  }));
  f5.set_done_window_rules(config.value.window_rules.clone());

  let inner = split(
    TilingDirection::Horizontal,
    TilingLayout::Tiles,
    vec![(t3.clone().into(), 0.5), (t4.clone().into(), 0.5)],
  )?;

  let accordion = split(
    TilingDirection::Vertical,
    TilingLayout::Accordion,
    vec![(t2.clone().into(), 0.25), (inner.into(), 0.75)],
  )?;

  let workspace_1 = Workspace::mock()
    .name("1".to_string())
    .non_tiling_windows(vec![
      f5.clone(),
      f6.clone(),
      m7.clone(),
      f10.clone(),
    ])
    .call();

  attach_container(
    &t1.clone().into(),
    &workspace_1.clone().into(),
    Some(0),
  )?;
  attach_container(
    &accordion.clone().into(),
    &workspace_1.clone().into(),
    Some(1),
  )?;
  t1.set_tiling_size(0.4);
  accordion.set_tiling_size(0.6);

  let workspace_2 = Workspace::mock()
    .name("2".to_string())
    .tiling_direction(TilingDirection::Vertical)
    .tiling_containers(vec![t8.clone().into(), t9.clone().into()])
    .call();
  workspace_2.set_tiling_layout(TilingLayout::Accordion);

  let monitor =
    monitor(MONITOR_PATH, vec![workspace_1.clone(), workspace_2.clone()])?;
  let mut state = mock_state(&[monitor])?;

  // Focus `t8` first, then `t3`, so that each container's focus order
  // differs from its order of children.
  set_focused_descendant(&t8.clone().into(), None);
  set_focused_descendant(&f6.clone().into(), None);
  set_focused_descendant(&t3.clone().into(), None);

  workspace_1.set_zoom(Some(Zoom {
    window_id: t3.id(),
    maximized: true,
    tiling_window_ids: HashSet::new(),
  }));

  state.recent_workspace_name = Some("2".to_string());

  let area = Rect::from_xy(0, 0, 1000, 1000);
  let scratchpads = &mut state.scratchpads;

  scratchpads.insert(ScratchpadEntry::new(
    Some("term".to_string()),
    f10.id(),
    f10.native().clone(),
  ));
  scratchpads.set_prev_focus(f10.id(), Some(t1.id()));

  for window in [&h11, &h12] {
    scratchpads.insert(ScratchpadEntry::new(
      None,
      window.id(),
      window.native().clone(),
    ));
    scratchpads.stash(window.id(), window.clone());
  }

  scratchpads.set_stash_current(h12.id());
  scratchpads.remember_placement(
    PlacementKey::Name("term".to_string()),
    RelativePlacement::from_rect(
      &Rect::from_xy(100, 200, 300, 400),
      &area,
    )
    .ok_or_else(|| anyhow::anyhow!("placement"))?,
  );
  scratchpads.set_dock(
    PlacementKey::Window(h11.id()),
    Dock::panel(ScratchpadPosition::Left),
  );
  scratchpads.remember_size(
    PlacementKey::Window(h12.id()),
    ScratchpadPosition::Center,
    ResizedSize::from_rect(
      &Rect::from_xy(0, 0, 500, 250),
      &area,
      ResizeAnchor::Free,
    )
    .ok_or_else(|| anyhow::anyhow!("size"))?,
  );
  scratchpads.mark_released(t9.id());

  let windows = Windows {
    tiling: [(1, t1), (2, t2), (3, t3), (4, t4), (8, t8), (9, t9)]
      .into_iter()
      .collect(),
    non_tiling: [
      (5, f5),
      (6, f6),
      (7, m7),
      (10, f10),
      (11, h11),
      (12, h12),
    ]
    .into_iter()
    .collect(),
  };

  Ok((state, windows))
}

/// Gets the windows of a state as live windows, as they'd be found on
/// startup, keyed by handle.
fn live_windows(state: &WmState) -> HashMap<i64, LiveWindow> {
  let stashed = state
    .scratchpads
    .entries()
    .iter()
    .filter_map(|entry| entry.stashed.clone())
    .map(WindowContainer::from);

  state
    .windows()
    .into_iter()
    .chain(stashed)
    .filter_map(|window| {
      let native = window.native().clone();
      let handle = handle_of(native.id())?;
      let mut properties = window.native_properties();
      properties.is_minimized = window.state() == WindowState::Minimized;

      Some((
        handle,
        LiveWindow {
          process_id: process_id_of(&native)?,
          native,
          properties,
          is_hidden: false,
        },
      ))
    })
    .collect()
}

/// Creates the state of a fresh start: the monitor with one empty
/// workspace, as `populate` leaves it before restoring.
fn fresh_state() -> anyhow::Result<WmState> {
  let workspace = Workspace::mock().name("1".to_string()).call();
  mock_state(&[monitor(MONITOR_PATH, vec![workspace])?])
}

/// Restores a snapshot into a fresh state, and focuses its focused
/// window like `populate` does.
fn restore(
  snapshot: &SessionSnapshot,
  live: &mut HashMap<i64, LiveWindow>,
  config: &UserConfig,
) -> anyhow::Result<WmState> {
  let mut state = fresh_state()?;
  restore_snapshot(snapshot.clone(), live, None, &mut state, config);

  if let Some(focused) = snapshot
    .focused_window_id
    .and_then(|id| state.container_by_id(id))
  {
    set_focused_descendant(&focused, None);
  }

  Ok(state)
}

/// Asserts that the container tree is valid: tiling sizes of siblings
/// sum to 1, splits have at least two children and aren't redundant,
/// and focus orders list exactly the children.
fn assert_tree_valid(state: &WmState) {
  for container in state.root_container.self_and_descendants() {
    let child_ids = container
      .children()
      .iter()
      .map(CommonGetters::id)
      .collect::<HashSet<_>>();
    let focus_ids = container
      .borrow_child_focus_order()
      .iter()
      .copied()
      .collect::<HashSet<_>>();
    let id = container.id();
    assert_eq!(child_ids, focus_ids, "Focus order of {id}.");

    let Ok(direction_container) = container.as_direction_container()
    else {
      continue;
    };

    let sizes = container
      .tiling_children()
      .map(|child| child.tiling_size())
      .collect::<Vec<_>>();

    if !sizes.is_empty() {
      let sum = sizes.iter().sum::<f32>();
      assert!((sum - 1.0).abs() < 1e-4, "Sizes of {id}: {sizes:?}.");
    }

    if let Some(split) = container.as_split() {
      assert!(split.child_count() >= 2, "Split {id} has one child.");
    }

    for child in container.children() {
      if let Some(child_split) = child.as_split() {
        let is_redundant = child_split.tiling_direction()
          == direction_container.tiling_direction()
          && child_split.tiling_layout()
            == direction_container.tiling_layout();
        let child_id = child.id();
        assert!(!is_redundant, "Split {child_id} is redundant.");
      }
    }
  }
}

#[test]
fn snapshot_round_trips_through_json_and_restore() -> anyhow::Result<()> {
  let config = config();
  let (state, _) = session_state(&config)?;
  let snapshot = capture(&state, &config);

  // The file format keeps everything.
  let json = serde_json::to_string_pretty(&snapshot)?;
  let parsed = serde_json::from_str::<SessionSnapshot>(&json)?;
  assert_eq!(parsed, snapshot);

  let mut live = live_windows(&state);
  let restored = restore(&parsed, &mut live, &config)?;

  assert!(live.is_empty(), "Every window is restored.");
  assert_tree_valid(&restored);

  let restored_snapshot = capture(&restored, &config);
  assert_eq!(restored_snapshot, snapshot);
  Ok(())
}

#[test]
fn restore_keeps_states_layouts_and_scratchpads() -> anyhow::Result<()> {
  let config = config();
  let (state, windows) = session_state(&config)?;
  let snapshot = capture(&state, &config);
  let restored = restore(&snapshot, &mut live_windows(&state), &config)?;

  let window = |handle: u32| -> anyhow::Result<WindowContainer> {
    let id = windows
      .tiling
      .get(&handle)
      .map(CommonGetters::id)
      .or_else(|| windows.non_tiling.get(&handle).map(CommonGetters::id))
      .ok_or_else(|| anyhow::anyhow!("no window {handle}"))?;

    restored
      .container_by_id(id)
      .and_then(|container| container.as_window_container().ok())
      .ok_or_else(|| anyhow::anyhow!("window {handle} not restored"))
  };

  // Layouts and the displayed workspace.
  let workspace_1 = restored
    .workspace_by_name("1")
    .ok_or_else(|| anyhow::anyhow!("no workspace 1"))?;
  let workspace_2 = restored
    .workspace_by_name("2")
    .ok_or_else(|| anyhow::anyhow!("no workspace 2"))?;
  assert!(workspace_1.is_displayed());
  assert_eq!(workspace_2.tiling_layout(), TilingLayout::Accordion);
  assert_eq!(workspace_2.tiling_direction(), TilingDirection::Vertical);

  let accordion = window(2)?
    .parent()
    .and_then(|parent| parent.as_split().cloned())
    .ok_or_else(|| anyhow::anyhow!("t2 not in a split"))?;
  assert_eq!(accordion.tiling_layout(), TilingLayout::Accordion);
  assert!((accordion.tiling_size() - 0.6).abs() < f32::EPSILON);

  // Window states.
  assert!(window(5)?
    .as_non_tiling_window()
    .and_then(NonTilingWindow::sticky)
    .is_some());
  assert!(window(5)?.has_custom_floating_placement());
  assert_eq!(window(5)?.done_window_rules(), config.value.window_rules);
  assert!(matches!(window(6)?.state(), WindowState::Fullscreen(_)));
  assert_eq!(window(7)?.state(), WindowState::Minimized);
  assert_eq!(window(7)?.prev_state(), Some(WindowState::Tiling));

  // Zoom and focus.
  assert_eq!(workspace_1.zoomed_window_id(), Some(window(3)?.id()));
  assert_eq!(
    restored.focused_container().map(|c| c.id()),
    Some(window(3)?.id())
  );

  // Scratchpads: the named one stays shown, the stash stays hidden in
  // its order, with what they remembered.
  let entries = restored.scratchpads.entries();
  assert_eq!(entries.len(), 3);
  assert_eq!(entries[0].name.as_deref(), Some("term"));
  assert!(!entries[0].is_stashed());
  assert_eq!(entries[0].prev_focus_id, Some(window(1)?.id()));

  let h11 = windows.non_tiling.get(&11).map(CommonGetters::id);
  let h12 = windows.non_tiling.get(&12).map(CommonGetters::id);
  assert_eq!(Some(entries[1].window_id), h11);
  assert_eq!(Some(entries[2].window_id), h12);
  assert!(entries[1].is_stashed() && entries[2].is_stashed());
  assert_eq!(restored.scratchpads.stash_current(), h12);
  assert!(restored.container_by_id(entries[1].window_id).is_none());
  assert!(restored.scratchpads.is_released(window(9)?.id()));
  assert!(h11.is_some_and(|id| {
    restored
      .scratchpads
      .dock(&PlacementKey::Window(id))
      .is_some()
  }));
  Ok(())
}

#[test]
fn restore_drops_dead_and_mismatched_windows() -> anyhow::Result<()> {
  let config = config();
  let (state, windows) = session_state(&config)?;
  let snapshot = capture(&state, &config);
  let mut live = live_windows(&state);

  // `t2` and `h11` were closed.
  live.remove(&2);
  live.remove(&11);

  // `t8`'s handle was reused by another process, and `f6`'s by another
  // app of the same process.
  live.entry(8).and_modify(|window| window.process_id += 1);
  live
    .entry(6)
    .and_modify(|window| window.properties.process_name = "other".into());

  // `m7` was restored from minimized meanwhile.
  live
    .entry(7)
    .and_modify(|window| window.properties.is_minimized = false);

  let restored = restore(&snapshot, &mut live, &config)?;
  assert_tree_valid(&restored);

  // Windows that weren't restored are left to be managed as new ones.
  let mut unrestored = live.keys().copied().collect::<Vec<_>>();
  unrestored.sort_unstable();
  assert_eq!(unrestored, vec![6, 7, 8]);

  let is_restored = |id: Uuid| restored.container_by_id(id).is_some();

  for (handle, window) in &windows.tiling {
    assert_eq!(is_restored(window.id()), ![2, 8].contains(handle));
  }

  // Without `t2`, the accordion only held the split of `t3` and `t4`,
  // which takes its place and size, and is then flattened into the
  // workspace, which has the same direction.
  let workspace_1 = restored
    .workspace_by_name("1")
    .ok_or_else(|| anyhow::anyhow!("no workspace 1"))?;
  let tiling_sizes = workspace_1
    .tiling_children()
    .map(|child| (child.id(), child.tiling_size()))
    .collect::<Vec<_>>();
  let ids = |handles: &[u32]| {
    handles
      .iter()
      .filter_map(|handle| windows.tiling.get(handle))
      .map(CommonGetters::id)
      .collect::<Vec<_>>()
  };
  assert_eq!(
    tiling_sizes.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
    ids(&[1, 3, 4])
  );

  // The dead hidden window's entry and dock are gone.
  let h11 = windows
    .non_tiling
    .get(&11)
    .map(CommonGetters::id)
    .ok_or_else(|| anyhow::anyhow!("no h11"))?;
  assert!(restored.scratchpads.by_window_id(h11).is_none());
  assert!(restored
    .scratchpads
    .dock(&PlacementKey::Window(h11))
    .is_none());
  assert_eq!(restored.scratchpads.entries().len(), 2);

  // `t9` is alone on workspace 2 and fills it.
  let t9 = windows
    .tiling
    .get(&9)
    .ok_or_else(|| anyhow::anyhow!("no t9"))?;
  let t9 = restored
    .container_by_id(t9.id())
    .and_then(|container| container.as_tiling_window().cloned())
    .ok_or_else(|| anyhow::anyhow!("t9 not restored"))?;
  assert!((t9.tiling_size() - 1.0).abs() < f32::EPSILON);
  Ok(())
}

#[test]
fn restore_moves_workspaces_of_missing_monitor() -> anyhow::Result<()> {
  let config = config();
  let (state, _) = session_state(&config)?;
  let mut snapshot = capture(&state, &config);

  // The saved monitor is no longer connected.
  for monitor in &mut snapshot.monitors {
    monitor.identity.device_path = Some("unplugged".to_string());
    monitor.identity.device_uuid = Some("unplugged".to_string());
    monitor.identity.hardware_id = None;
  }

  let mut live = live_windows(&state);
  let restored = restore(&snapshot, &mut live, &config)?;

  assert!(live.is_empty(), "Every window is restored.");
  assert_tree_valid(&restored);

  let monitor = restored
    .monitors()
    .first()
    .cloned()
    .ok_or_else(|| anyhow::anyhow!("no monitor"))?;
  let names = monitor
    .workspaces()
    .iter()
    .map(|workspace| workspace.config().name)
    .collect::<Vec<_>>();
  assert_eq!(names, vec!["1", "2"]);

  // Their windows are adjusted to the monitor they're on now.
  assert!(restored
    .windows()
    .iter()
    .all(WindowGetters::has_pending_dpi_adjustment));
  Ok(())
}

#[test]
fn restore_skips_workspaces_removed_from_config() -> anyhow::Result<()> {
  let (state, windows) = session_state(&config())?;
  let snapshot = capture(&state, &config());

  // Workspace 2 and the named scratchpad are no longer in the config.
  let config = UserConfig::mock_from_yaml(
    r"
workspaces:
  - name: '1'
  - name: '3'
",
  );

  let mut live = live_windows(&state);
  let restored = restore(&snapshot, &mut live, &config)?;
  assert_tree_valid(&restored);

  assert!(restored.workspace_by_name("2").is_none());

  // The windows of workspace 2 are left to be managed as new ones.
  let mut unrestored = live.keys().copied().collect::<Vec<_>>();
  unrestored.sort_unstable();
  assert_eq!(unrestored, vec![8, 9]);

  // The window of the named scratchpad stays, as a normal window.
  let f10 = windows
    .non_tiling
    .get(&10)
    .map(CommonGetters::id)
    .ok_or_else(|| anyhow::anyhow!("no f10"))?;
  assert!(restored.container_by_id(f10).is_some());
  assert!(restored.scratchpads.by_window_id(f10).is_none());

  // The recent workspace was 2, which can't be toggled back to.
  assert_eq!(snapshot.recent_workspace_name.as_deref(), Some("2"));
  assert_eq!(restored.recent_workspace_name, None);
  Ok(())
}

#[test]
fn prune_flattens_and_normalizes() -> anyhow::Result<()> {
  let config = config();
  let (state, windows) = session_state(&config)?;
  let snapshot = capture(&state, &config);

  let children = snapshot
    .monitors
    .first()
    .and_then(|monitor| monitor.workspaces.first())
    .map(|workspace| workspace.children.clone())
    .ok_or_else(|| anyhow::anyhow!("no workspace"))?;

  let id =
    |handle: u32| windows.tiling.get(&handle).map(CommonGetters::id);

  // Keeps only `t1` and `t4`: the accordion and its split are left with
  // one window, which takes the accordion's place, and the sizes are
  // scaled to fill the workspace.
  let kept = [id(1), id(4)];
  let pruned = prune_children(children, true, &mut |window| {
    kept.contains(&Some(window.id))
  });

  let tiling = pruned
    .iter()
    .filter_map(|node| match node {
      SavedNode::Window(window) => window
        .tiling_size
        .map(|tiling_size| (window.window.id, tiling_size)),
      SavedNode::Split(_) => None,
    })
    .collect::<Vec<_>>();

  assert_eq!(pruned.len(), 2, "Only the two windows are left.");
  assert_eq!(
    tiling.iter().map(|(id, _)| Some(*id)).collect::<Vec<_>>(),
    kept.to_vec()
  );
  assert!(
    (tiling.iter().map(|(_, size)| size).sum::<f32>() - 1.0).abs() < 1e-4
  );
  assert!((tiling[0].1 - 0.4).abs() < 1e-4);
  Ok(())
}

/// Device path (or UUID on macOS) of a second monitor.
const MONITOR_B_PATH: &str = "monitor-b";

/// Creates a config with the given workspaces, besides the scratchpad
/// and window rule of `config`.
fn config_with_workspaces(workspaces: &str) -> UserConfig {
  UserConfig::mock_from_yaml(&format!(
    r"
workspaces:
{workspaces}
scratchpads:
  - name: 'term'
window_rules:
  - commands: ['set-floating']
    match:
      - window_process: {{ equals: 'app5' }}
"
  ))
}

/// Creates the state of a fresh start with two monitors, as `populate`
/// leaves it before restoring: each with one empty workspace.
fn fresh_two_monitor_state(
  workspace_a: &str,
  workspace_b: &str,
) -> anyhow::Result<WmState> {
  let workspace_a = Workspace::mock().name(workspace_a.to_string()).call();
  let workspace_b = Workspace::mock().name(workspace_b.to_string()).call();

  mock_state(&[
    monitor(MONITOR_PATH, vec![workspace_a])?,
    monitor(MONITOR_B_PATH, vec![workspace_b])?,
  ])
}

/// Gets the names of a monitor's workspaces, in order.
fn workspace_names(monitor: &Monitor) -> Vec<String> {
  monitor
    .workspaces()
    .iter()
    .map(|workspace| workspace.config().name)
    .collect()
}

/// Gets the monitors of a state.
fn two_monitors(state: &WmState) -> anyhow::Result<(Monitor, Monitor)> {
  let monitors = state.monitors();

  match monitors.as_slice() {
    [a, b] => Ok((a.clone(), b.clone())),
    _ => anyhow::bail!("expected two monitors"),
  }
}

#[test]
fn restore_never_leaves_monitor_without_workspace() -> anyhow::Result<()> {
  // Workspaces 1 and 2 were both on monitor A. Now monitor B is
  // connected too, and holds workspace 2, the only one it can have.
  let config = config_with_workspaces("  - name: '1'\n  - name: '2'");
  let (state, _) = session_state(&config)?;
  let snapshot = capture(&state, &config);

  let mut live = live_windows(&state);
  let mut restored = fresh_two_monitor_state("1", "2")?;
  restore_snapshot(snapshot, &mut live, None, &mut restored, &config);

  assert!(live.is_empty(), "Every window is restored.");
  assert_tree_valid(&restored);

  // Workspace 2 stays on B, with its windows, rather than leaving B
  // without a workspace.
  let (monitor_a, monitor_b) = two_monitors(&restored)?;
  assert_eq!(workspace_names(&monitor_a), vec!["1"]);
  assert_eq!(workspace_names(&monitor_b), vec!["2"]);

  let workspace_2 = restored
    .workspace_by_name("2")
    .ok_or_else(|| anyhow::anyhow!("no workspace 2"))?;
  assert_eq!(workspace_2.descendants().count(), 2);
  assert!(workspace_2.is_displayed());
  Ok(())
}

#[test]
fn restore_moves_workspace_when_monitor_keeps_one() -> anyhow::Result<()> {
  // As above, but with a third workspace that B can display instead.
  let config =
    config_with_workspaces("  - name: '1'\n  - name: '2'\n  - name: '3'");
  let (state, _) = session_state(&config)?;
  let snapshot = capture(&state, &config);

  let mut live = live_windows(&state);
  let mut restored = fresh_two_monitor_state("1", "2")?;
  restore_snapshot(snapshot, &mut live, None, &mut restored, &config);

  assert!(live.is_empty(), "Every window is restored.");
  assert_tree_valid(&restored);

  let (monitor_a, monitor_b) = two_monitors(&restored)?;
  assert_eq!(workspace_names(&monitor_a), vec!["1", "2"]);
  assert_eq!(workspace_names(&monitor_b), vec!["3"]);
  Ok(())
}

#[test]
fn monitor_without_workspace_gets_one() -> anyhow::Result<()> {
  let config = config_with_workspaces("  - name: '1'\n  - name: '2'");

  // B lost its workspace, and every configured workspace is active.
  let workspace_1 = Workspace::mock().name("1".to_string()).call();
  let workspace_2 = Workspace::mock().name("2".to_string()).call();
  let mut state = mock_state(&[
    monitor(MONITOR_PATH, vec![workspace_1, workspace_2])?,
    monitor(MONITOR_B_PATH, Vec::new())?,
  ])?;

  ensure_monitors_have_workspace(&mut state, &config)?;

  // A keeps its displayed workspace, and gives B its hidden one.
  let (monitor_a, monitor_b) = two_monitors(&state)?;
  assert_eq!(workspace_names(&monitor_a), vec!["1"]);
  assert_eq!(workspace_names(&monitor_b), vec!["2"]);
  assert_tree_valid(&state);
  Ok(())
}

#[test]
fn restore_moves_workspaces_of_missing_monitor_to_bound_monitor(
) -> anyhow::Result<()> {
  // Workspace 2 is bound to the second monitor.
  let config = config_with_workspaces(
    "  - name: '1'\n  - name: '2'\n    bind_to_monitor: 1\n  - name: '3'",
  );
  let (state, _) = session_state(&config)?;
  let mut snapshot = capture(&state, &config);

  // The saved monitor is no longer connected.
  for monitor in &mut snapshot.monitors {
    monitor.identity.device_path = Some("unplugged".to_string());
    monitor.identity.device_uuid = Some("unplugged".to_string());
    monitor.identity.hardware_id = None;
  }

  let mut live = live_windows(&state);
  let mut restored = fresh_two_monitor_state("1", "3")?;
  restore_snapshot(snapshot, &mut live, None, &mut restored, &config);

  assert!(live.is_empty(), "Every window is restored.");
  assert_tree_valid(&restored);

  let monitor_of = |name: &str| {
    restored
      .workspace_by_name(name)
      .and_then(|workspace| workspace.monitor())
      .map(|monitor| monitor.id())
  };

  let (monitor_a, monitor_b) = two_monitors(&restored)?;
  assert_eq!(monitor_of("1"), Some(monitor_a.id()));
  assert_eq!(monitor_of("2"), Some(monitor_b.id()));
  Ok(())
}

#[test]
fn restore_skips_hidden_scratchpad_that_isnt_floating(
) -> anyhow::Result<()> {
  let config = config();
  let (state, windows) = session_state(&config)?;
  let mut snapshot = capture(&state, &config);

  // Only an edited file can have a hidden scratchpad that isn't floating.
  let h11 = windows
    .non_tiling
    .get(&11)
    .map(CommonGetters::id)
    .ok_or_else(|| anyhow::anyhow!("no h11"))?;

  for entry in &mut snapshot.scratchpads.entries {
    if let Some(window) = entry
      .hidden_window
      .as_mut()
      .filter(|window| window.id == h11)
    {
      window.state = SavedWindowState::Tiling;
    }
  }

  let mut live = live_windows(&state);
  let restored = restore(&snapshot, &mut live, &config)?;
  assert_tree_valid(&restored);

  // It's left to be managed as a new window.
  assert!(restored.scratchpads.by_window_id(h11).is_none());
  assert_eq!(live.keys().copied().collect::<Vec<_>>(), vec![11]);
  Ok(())
}

#[test]
fn restore_claims_hidden_windows() -> anyhow::Result<()> {
  let config = config();
  let (state, windows) = session_state(&config)?;
  let snapshot = capture(&state, &config);

  // Every saved window, also the hidden ones, is looked up by handle.
  let mut handles = snapshot.window_handles();
  handles.sort_unstable();
  assert_eq!(handles, (1..=12).collect::<Vec<_>>());

  // `t1` (on the displayed workspace) and `t8` (on a hidden one) are
  // still hidden by the previous run.
  let mut live = live_windows(&state);
  for handle in [1, 8] {
    live
      .entry(handle)
      .and_modify(|window| window.is_hidden = true);
  }

  let restored = restore(&snapshot, &mut live, &config)?;
  assert!(live.is_empty(), "Every window is restored.");

  let display_state = |handle: u32| {
    windows
      .tiling
      .get(&handle)
      .and_then(|window| restored.container_by_id(window.id()))
      .and_then(|container| container.as_window_container().ok())
      .map(|window| window.display_state())
  };

  // The redraw shows `t1` from here, and leaves `t8` hidden.
  assert_eq!(display_state(1), Some(DisplayState::Hidden));
  assert_eq!(display_state(8), Some(DisplayState::Hidden));
  assert_eq!(display_state(2), Some(DisplayState::Shown));
  Ok(())
}

#[test]
fn restore_runs_only_new_manage_rules() -> anyhow::Result<()> {
  // A rule floats `app2`, but the user tiled `t2` since.
  let old_config = UserConfig::mock_from_yaml(
    r"
workspaces:
  - name: '1'
  - name: '2'
window_rules:
  - commands: ['set-floating']
    match:
      - window_process: { equals: 'app2' }
",
  );
  let (state, windows) = session_state(&old_config)?;
  let snapshot = capture(&state, &old_config);

  // A rule that floats `app1` was added since.
  let mut config = UserConfig::mock_from_yaml(
    r"
workspaces:
  - name: '1'
  - name: '2'
window_rules:
  - commands: ['set-floating']
    match:
      - window_process: { equals: 'app2' }
  - commands: ['set-floating']
    match:
      - window_process: { equals: 'app1' }
",
  );

  let mut restored = fresh_state()?;
  let window_ids = restore_snapshot(
    snapshot.clone(),
    &mut live_windows(&state),
    None,
    &mut restored,
    &config,
  );

  let saved_rules = snapshot
    .manage_rules
    .ok_or_else(|| anyhow::anyhow!("no manage rules"))?
    .into_iter()
    .collect::<HashSet<_>>();
  restored.run_new_manage_rules(&window_ids, &saved_rules, &mut config);

  let state_of = |handle: u32| {
    windows
      .tiling
      .get(&handle)
      .and_then(|window| restored.container_by_id(window.id()))
      .and_then(|container| container.as_window_container().ok())
      .map(|window| window.state())
  };

  assert!(matches!(state_of(1), Some(WindowState::Floating(_))));
  assert_eq!(state_of(2), Some(WindowState::Tiling));
  Ok(())
}

#[test]
fn non_finite_values_are_saved_and_restored_as_invalid(
) -> anyhow::Result<()> {
  let config = config();
  let (state, windows) = session_state(&config)?;

  // A size that isn't finite is saved as one that the restore replaces.
  if let Some(t1) = windows.tiling.get(&1) {
    t1.set_tiling_size(f32::NAN);
  }

  let json = serde_json::to_string(&capture(&state, &config))?;
  assert!(serde_json::from_str::<SessionSnapshot>(&json).is_ok());

  // A file with `null` sizes and placements (as JSON saves values that
  // aren't finite) is read, and its values are replaced.
  let mut value = serde_json::to_value(capture(&state, &config))?;
  let children = &mut value["monitors"][0]["workspaces"][0]["children"];
  children[0]["tiling_size"] = serde_json::Value::Null;
  children[1]["tiling_size"] = serde_json::Value::Null;
  value["scratchpads"]["memory"]["placements"][0][1]["x"] =
    serde_json::Value::Null;

  let snapshot = serde_json::from_value::<SessionSnapshot>(value)?;
  let mut live = live_windows(&state);
  let restored = restore(&snapshot, &mut live, &config)?;

  assert!(live.is_empty(), "Every window is restored.");
  assert_tree_valid(&restored);

  let t1 = windows
    .tiling
    .get(&1)
    .and_then(|window| restored.container_by_id(window.id()))
    .and_then(|container| container.as_tiling_window().cloned())
    .ok_or_else(|| anyhow::anyhow!("t1 not restored"))?;
  assert!((t1.tiling_size() - 0.5).abs() < 1e-4);

  // The placement that isn't valid is forgotten.
  assert_eq!(
    restored
      .scratchpads
      .placement(&PlacementKey::Name("term".to_string())),
    None
  );
  Ok(())
}

#[test]
fn scratchpad_revision_counts_saved_changes() {
  let mut scratchpads = crate::scratchpads::Scratchpads::default();
  let window = floating(1);
  let key = PlacementKey::Window(window.id());

  let start = scratchpads.revision();
  scratchpads.insert(ScratchpadEntry::new(
    None,
    window.id(),
    window.native().clone(),
  ));
  let inserted = scratchpads.revision();
  assert_ne!(inserted, start);

  // Reading, or setting what's already set, isn't a change.
  let _ = scratchpads.placement(&key);
  scratchpads.set_prev_focus(window.id(), None);
  assert_eq!(scratchpads.revision(), inserted);

  scratchpads.set_dock(key, Dock::panel(ScratchpadPosition::Left));
  assert_ne!(scratchpads.revision(), inserted);
}
