use std::{
  collections::{HashMap, HashSet, VecDeque},
  time::Instant,
};

use anyhow::Context;
use tokio::sync::mpsc::{self};
use tracing::warn;
use uuid::Uuid;
#[cfg(target_os = "windows")]
use wm_common::HideMethod;
use wm_common::{
  BindingModeConfig, HideCorner, WindowRuleConfig, WindowRuleEvent,
  WindowState, WmEvent,
};
use wm_platform::{
  Direction, Dispatcher, Display, NativeWindow, Point, Rect,
};
#[cfg(target_os = "windows")]
use wm_platform::{
  DispatcherExtWindows, NativeWindowWindowsExt, OpacityValue,
};

#[cfg(target_os = "windows")]
use crate::commands::window::manageable_properties;
use crate::{
  animations::{ScratchpadReveal, WindowAnimations, WorkspaceSlide},
  commands::{
    container::set_focused_descendant,
    general::{platform_sync, PendingLaunch},
    monitor::{add_monitor, move_bounded_workspaces_to_new_monitor},
    scratchpad::hide_restored_scratchpad,
    window::{
      check_is_manageable, manage_window, run_window_rules_where,
      unmanage_window,
    },
  },
  cursor::CursorState,
  drag_preview::DragPreview,
  models::{
    Container, DisconnectedMonitors, Monitor, MonitorIdentity,
    NativeMonitorProperties, RootContainer, WindowContainer, Workspace,
    WorkspaceTarget,
  },
  pending_sync::PendingSync,
  scratchpads::{ScratchpadEntry, Scratchpads},
  session::{
    capture_snapshot, handle_of, restore_snapshot, CaptureContext,
    LiveWindow, SessionPersistence, SessionSnapshot,
  },
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
};

/// What `WmState::restore_session` restored, for `populate` to finish.
struct RestoredSession {
  /// ID of the window that was focused, to focus it again once every
  /// window is managed.
  focused_window_id: Option<Uuid>,

  /// IDs of the restored windows.
  window_ids: HashSet<Uuid>,

  /// Fingerprints of the manage rules when the snapshot was taken (see
  /// `SessionSnapshot::manage_rules`).
  manage_rules: Option<HashSet<String>>,
}

pub struct WmState {
  /// Root node of the container tree. Monitors are the children of the
  /// root node, followed by workspaces, then split containers/windows.
  pub root_container: RootContainer,

  pub dispatcher: Dispatcher,

  pub pending_sync: PendingSync,

  /// Name of the most recently focused workspace.
  ///
  /// Used for the `general.toggle_workspace_on_refocus` option on
  /// workspace focus.
  pub recent_workspace_name: Option<String>,

  /// Launches by `focus-or-launch` whose window hasn't appeared yet.
  pub pending_launches: Vec<PendingLaunch>,

  /// The previously focused window that had focus effects applied.
  ///
  /// Used to efficiently update window effects by only removing focus
  /// effects from the previous window rather than all windows when focus
  /// changes.
  pub prev_effects_window: Option<WindowContainer>,

  /// Window animations that are currently running.
  pub animations: WindowAnimations,

  /// Workspace switch to animate on the next platform sync.
  pub pending_workspace_slide: Option<WorkspaceSlide>,

  /// Windows that belong to scratchpads, including hidden ones, which
  /// are not in the container tree.
  pub scratchpads: Scratchpads,

  /// Scratchpad window to slide in on the next platform sync.
  pub pending_scratchpad_reveal: Option<ScratchpadReveal>,

  /// ID of the scratchpad window whose size to animate on the next
  /// platform sync (`animations.scratchpad_resize`).
  pub pending_scratchpad_resize: Option<Uuid>,

  /// Card swaps of the last run of switches in an accordion, if any
  /// (`accordion_focus` with `style: card`). A new switch continues them
  /// while they're drawn.
  #[cfg(target_os = "windows")]
  pub card_swap: Option<crate::animations::RunningCardSwap>,

  /// IDs of tiling windows that were zoomed or unzoomed since the last
  /// platform sync, whose size change is animated
  /// (`animations.fullscreen`) and whose fullscreen mark for the taskbar
  /// is updated.
  pub pending_zoom_changes: Vec<Uuid>,

  /// IDs of the windows shown without border and with square corners,
  /// since they fill their screen (zoomed or fullscreen) or are a
  /// scratchpad's full-edge panel (see `is_bare`). Used to restore
  /// their window effects once they no longer do.
  pub screen_filling_windows: HashSet<Uuid>,

  /// Time since a previously focused window was unmanaged or minimized.
  ///
  /// Used to decide whether to override incoming focus events.
  pub unmanaged_or_minimized_timestamp: Option<Instant>,

  /// Configs of currently enabled binding modes.
  pub binding_modes: Vec<BindingModeConfig>,

  /// Windows that the WM should ignore. Windows can be added via the
  /// `ignore` command.
  pub ignored_windows: Vec<NativeWindow>,

  /// Whether the WM is paused.
  pub is_paused: bool,

  /// Whether the OS focused window is the same as the WM focused window.
  pub is_focus_synced: bool,

  /// Records of monitors that were disconnected, used to restore their
  /// workspaces and floating window placements when they reconnect.
  pub disconnected_monitors: DisconnectedMonitors,

  /// Cursor behavior overridden at runtime, and where the cursor last was
  /// within each window.
  pub cursor: CursorState,
  /// Live reflow preview of the tiling window being dragged, if any.
  pub drag_preview: Option<DragPreview>,

  /// Saving of the state for the next start (`general.restore_session`).
  pub session: SessionPersistence,

  /// What the focus hooks read when they last ran, or `None` if they
  /// have to run after the next event or command (see
  /// `focus_hooks_due`).
  focus_hook_inputs: Option<FocusHookInputs>,

  /// Whether the initial state has been populated.
  has_initialized: bool,

  /// Sender for emitting WM-related events.
  event_tx: mpsc::UnboundedSender<WmEvent>,

  /// Sender for gracefully shutting down the WM.
  exit_tx: mpsc::UnboundedSender<()>,
}

impl WmState {
  pub fn new(
    dispatcher: Dispatcher,
    event_tx: mpsc::UnboundedSender<WmEvent>,
    exit_tx: mpsc::UnboundedSender<()>,
  ) -> Self {
    Self {
      root_container: RootContainer::new(),
      dispatcher,
      pending_sync: PendingSync::default(),
      prev_effects_window: None,
      animations: WindowAnimations::default(),
      pending_workspace_slide: None,
      scratchpads: Scratchpads::default(),
      pending_scratchpad_reveal: None,
      pending_scratchpad_resize: None,
      #[cfg(target_os = "windows")]
      card_swap: None,
      pending_zoom_changes: Vec::new(),
      screen_filling_windows: HashSet::new(),
      recent_workspace_name: None,
      pending_launches: Vec::new(),
      unmanaged_or_minimized_timestamp: None,
      binding_modes: Vec::new(),
      ignored_windows: Vec::new(),
      is_paused: false,
      is_focus_synced: false,
      disconnected_monitors: DisconnectedMonitors::default(),
      cursor: CursorState::default(),
      drag_preview: None,
      session: SessionPersistence::default(),
      focus_hook_inputs: None,
      has_initialized: false,
      event_tx,
      exit_tx,
    }
  }

  /// Populates the initial WM state by creating containers for all
  /// existing windows and monitors.
  pub fn populate(
    &mut self,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    // Get the originally focused window when the WM was started.
    let focused_window = self.dispatcher.focused_window().ok();

    // Create a monitor, and consequently a workspace, for each detected
    // native monitor.
    for native_display in self.dispatcher.sorted_displays()? {
      if let Ok(native_properties) =
        NativeMonitorProperties::try_from(&native_display)
      {
        let monitor =
          add_monitor(native_display, native_properties, self)?;
        move_bounded_workspaces_to_new_monitor(&monitor, self, config)?;
      }
    }

    let visible_windows = self.dispatcher.visible_windows()?;

    // Restore the previous session's windows (`general.restore_session`).
    self.session.configure(config);
    let restored = self.session.load().map(|snapshot| {
      self.restore_session(snapshot, &visible_windows, config)
    });

    #[cfg(target_os = "windows")]
    let visible_windows = {
      let mut visible_windows = visible_windows;
      visible_windows.extend(self.recover_cloaked_windows());
      visible_windows
    };

    // Manage the other windows in reverse z-order (bottom to top). This
    // helps to preserve the original stacking order.
    for native_window in visible_windows.into_iter().rev() {
      let is_restored = self.window_from_native(&native_window).is_some()
        || self.scratchpads.stashed_by_native(&native_window).is_some();

      if is_restored {
        continue;
      }

      let nearest_workspace = self
        .nearest_monitor(&native_window)
        .and_then(|m| m.displayed_workspace());

      if let Some(workspace) = nearest_workspace {
        manage_window(
          native_window,
          Some(workspace.into()),
          self,
          config,
        )?;
      }
    }

    // Unknown for an older snapshot, whose windows run no rules.
    if let Some(restored) = &restored {
      if let Some(saved_rules) = &restored.manage_rules {
        self.run_new_manage_rules(
          &restored.window_ids,
          saved_rules,
          config,
        );
      }
    }

    let container_to_focus = restored
      .and_then(|restored| restored.focused_window_id)
      .and_then(|id| self.container_by_id(id))
      .filter(|container| container.as_window_container().is_ok())
      .or_else(|| {
        focused_window.and_then(|focused_window| {
          self.window_from_native(&focused_window).map(Into::into)
        })
      })
      .or_else(|| self.windows().pop().map(Into::into))
      .or_else(|| self.workspaces().pop().map(Into::into))
      .context("Failed to get container to focus.")?;

    set_focused_descendant(&container_to_focus, None);
    self.is_focus_synced = true;

    self
      .pending_sync
      .queue_focus_change()
      .queue_all_effects_update();

    for workspace in self.workspaces() {
      self.pending_sync.queue_workspace_to_reorder(workspace);
    }

    platform_sync(self, config)?;
    self.has_initialized = true;

    Ok(())
  }

  /// Restores a saved session at startup, before any window is managed
  /// (see `restore_snapshot`).
  ///
  /// Restored windows don't run their `on: manage` window rules again:
  /// their saved state is the result of those rules plus whatever the
  /// user changed since, which running them again would undo (and a
  /// `run_once` rule would run twice). Rules they already ran stay done,
  /// unless they were changed in the config meanwhile. Manage rules that
  /// are new or changed since the snapshot do run, once every window is
  /// managed (see `run_new_manage_rules`).
  fn restore_session(
    &mut self,
    snapshot: SessionSnapshot,
    visible_windows: &[NativeWindow],
    config: &UserConfig,
  ) -> RestoredSession {
    let mut live_windows = HashMap::new();

    for native in visible_windows {
      let Some(handle) = handle_of(native.id()) else {
        continue;
      };

      let Ok(Some(properties)) = check_is_manageable(native) else {
        continue;
      };

      let Ok(process_id) = native.process_id() else {
        continue;
      };

      live_windows.insert(
        handle,
        LiveWindow {
          native: native.clone(),
          properties,
          process_id,
          is_hidden: false,
        },
      );
    }

    #[cfg(target_os = "windows")]
    Self::add_hidden_saved_windows(&snapshot, &mut live_windows, config);

    let focused_window_id = snapshot.focused_window_id;
    let manage_rules = snapshot
      .manage_rules
      .clone()
      .map(|rules| rules.into_iter().collect());

    let fallback_monitor = self
      .dispatcher
      .primary_display()
      .ok()
      .and_then(|display| self.monitor_from_native(&display));

    let window_ids = restore_snapshot(
      snapshot,
      &mut live_windows,
      fallback_monitor,
      self,
      config,
    );

    // The OS might have put a window on another monitor than the one it's
    // restored to, so adjustments might need to be made because of DPI.
    for window in self.windows() {
      let has_dpi_difference = self
        .nearest_monitor(&window.native())
        .is_some_and(|monitor| {
          monitor
            .has_dpi_difference(&window.clone().into())
            .unwrap_or(false)
        });

      if has_dpi_difference {
        window.set_has_pending_dpi_adjustment(true);
      }
    }

    // Scratchpads that were hidden are hidden again. They were shown when
    // the WM exited (or by the watcher, if it crashed). Should the WM die
    // before its watcher runs, the next start still finds them (see
    // `add_hidden_saved_windows`).
    let hidden_scratchpads = self
      .scratchpads
      .entries()
      .iter()
      .filter_map(|entry| entry.stashed.clone())
      .collect::<Vec<_>>();

    for window in &hidden_scratchpads {
      hide_restored_scratchpad(window, self, config);
    }

    tracing::info!(
      "Restored the saved session: {} windows, {} hidden scratchpads.",
      self.windows().len(),
      hidden_scratchpads.len()
    );

    RestoredSession {
      focused_window_id,
      window_ids,
      manage_rules,
    }
  }

  /// Uncloaks the windows that an earlier run of the WM cloaked and left
  /// cloaked (e.g. it was killed, or it crashed along with its watcher),
  /// and that the restored session didn't claim.
  ///
  /// Left cloaked, they'd be invisible and never managed, since cloaked
  /// windows aren't managed: their apps would seem closed, and e.g.
  /// `focus-or-launch` would launch them again.
  ///
  /// Returns the uncloaked windows that are visible now, to be managed.
  #[cfg(target_os = "windows")]
  fn recover_cloaked_windows(&self) -> Vec<NativeWindow> {
    let cloaked_windows = match self.dispatcher.wm_cloaked_windows() {
      Ok(windows) => windows,
      Err(err) => {
        tracing::warn!("Failed to get cloaked windows: {err}");
        return Vec::new();
      }
    };

    cloaked_windows
      .into_iter()
      .filter(|native| {
        self.window_from_native(native).is_none()
          && self.scratchpads.stashed_by_native(native).is_none()
      })
      .filter(|native| {
        tracing::info!(
          "Uncloaking window left cloaked by an earlier run: {:?}",
          native.id()
        );

        if let Err(err) = native.set_cloaked(false) {
          tracing::warn!("Failed to uncloak window: {err}");
          return false;
        }

        native.is_visible().unwrap_or(false)
      })
      .collect()
  }

  /// Adds the saved windows that are hidden to the live windows, so that
  /// they're restored too: `visible_windows` leaves them out. A previous
  /// run of the WM hid them (on a workspace that wasn't displayed, or as
  /// hidden scratchpads) and couldn't show them again, e.g. because it
  /// was killed along with its watcher.
  ///
  /// Only windows hidden the way the WM hides windows (`hide_method`)
  /// are added, and like any live window, they're only restored if their
  /// process and class still match. A window hidden by its own app (e.g.
  /// to the tray) is left alone, unless the WM hides by hiding.
  #[cfg(target_os = "windows")]
  fn add_hidden_saved_windows(
    snapshot: &SessionSnapshot,
    live_windows: &mut HashMap<i64, LiveWindow>,
    config: &UserConfig,
  ) {
    for handle in snapshot.window_handles() {
      if live_windows.contains_key(&handle) {
        continue;
      }

      let Ok(raw_handle) = isize::try_from(handle) else {
        continue;
      };

      let native = NativeWindow::from_handle(raw_handle);

      if !native.is_valid() {
        continue;
      }

      let is_hidden = match config.value.general.hide_method {
        HideMethod::Cloak => native.is_cloaked().unwrap_or(false),
        HideMethod::Hide => native.is_visible().is_ok_and(|v| !v),
        HideMethod::PlaceInCorner => false,
      };

      if !is_hidden {
        continue;
      }

      let Ok(Some(properties)) = manageable_properties(&native) else {
        continue;
      };

      let Ok(process_id) = native.process_id() else {
        continue;
      };

      live_windows.insert(
        handle,
        LiveWindow {
          native,
          properties,
          process_id,
          is_hidden: true,
        },
      );
    }
  }

  /// Runs the `on: manage` window rules that are new or changed since
  /// the snapshot on the windows restored in the tree, e.g. a new
  /// `ignore` rule. The others already ran (see `restore_session`).
  ///
  /// `saved_rules` are the fingerprints of the manage rules when the
  /// snapshot was taken (see `SessionSnapshot::manage_rules`).
  pub(crate) fn run_new_manage_rules(
    &mut self,
    window_ids: &HashSet<Uuid>,
    saved_rules: &HashSet<String>,
    config: &mut UserConfig,
  ) {
    let rules = self.session.rules();
    let is_new = |rule: &WindowRuleConfig| {
      rules
        .of(rule)
        .is_none_or(|fingerprint| !saved_rules.contains(&fingerprint))
    };

    for window in self.windows() {
      if window.is_detached() || !window_ids.contains(&window.id()) {
        continue;
      }

      if let Err(err) = run_window_rules_where(
        window,
        &WindowRuleEvent::Manage,
        self,
        config,
        &is_new,
      ) {
        warn!(
          "Failed to run new window rules on a restored window: {err:?}"
        );
      }
    }
  }

  /// Saves the session if a debounced save is due (see `SaveSchedule`).
  pub fn save_session_if_due(&mut self) {
    if self.session.take_due(Instant::now()) {
      self.save_session(false);
    }
  }

  /// Saves the session now, unless nothing changed since the last save
  /// and `force` is `false` (see `SessionPersistence::save`). The
  /// snapshot is taken here, and written to disk by the session writer
  /// thread.
  pub fn save_session(&mut self, force: bool) {
    let Some(session_key) =
      self.session.session_key().map(ToString::to_string)
    else {
      return;
    };

    let rules = self.session.rules();
    let cached_process_ids = self.session.take_process_ids();
    let mut process_ids = HashMap::new();

    let snapshot = capture_snapshot(
      self,
      &mut CaptureContext {
        session_key: &session_key,
        rules: &rules,
        process_id_of: &mut |window| {
          let process_id =
            cached_process_ids
              .get(&window.id())
              .copied()
              .or_else(|| window.native().process_id().ok())?;

          process_ids.insert(window.id(), process_id);
          Some(process_id)
        },
      },
    );

    // Only the windows of this snapshot stay cached.
    self.session.set_process_ids(process_ids);
    self.session.save(snapshot, force);
  }

  pub fn monitors(&self) -> Vec<Monitor> {
    self.root_container.monitors()
  }

  pub fn workspaces(&self) -> Vec<Workspace> {
    self
      .monitors()
      .iter()
      .flat_map(Monitor::workspaces)
      .collect()
  }

  /// Gets workspaces sorted by their position in the user config.
  pub fn sorted_workspaces(&self, config: &UserConfig) -> Vec<Workspace> {
    let mut workspaces = self.workspaces();
    config.sort_workspaces(&mut workspaces);
    workspaces
  }

  pub fn windows(&self) -> Vec<WindowContainer> {
    self
      .root_container
      .descendants()
      .filter_map(|container| container.try_into().ok())
      .collect()
  }

  /// Gets the monitor that encompasses the largest portion of a given
  /// window.
  ///
  /// Defaults to the first monitor if the nearest monitor is invalid.
  pub fn nearest_monitor(
    &self,
    native_window: &NativeWindow,
  ) -> Option<Monitor> {
    self
      .monitor_from_native(
        &self.dispatcher.nearest_display(native_window).ok()?,
      )
      .or(self.monitors().first().cloned())
  }

  /// Gets monitor that corresponds to the given `Display`.
  pub fn monitor_from_native(
    &self,
    native_display: &Display,
  ) -> Option<Monitor> {
    self
      .monitors()
      .into_iter()
      .find(|monitor| monitor.native() == *native_display)
  }

  /// Gets the closest monitor in a given direction.
  ///
  /// Uses i3wm's algorithm for finding best guess.
  pub fn monitor_in_direction(
    &self,
    origin_monitor: &Monitor,
    direction: &Direction,
  ) -> anyhow::Result<Option<Monitor>> {
    let origin_rect = origin_monitor.native_properties().bounds;

    // Create a tuple of monitors and their rect.
    let monitors_with_rect = self
      .monitors()
      .into_iter()
      .map(|monitor| {
        let rect = monitor.native_properties().bounds;
        anyhow::Ok((monitor, rect))
      })
      .try_collect::<Vec<_>>()?;

    let closest_monitor = monitors_with_rect
      .into_iter()
      .filter(|(_, rect)| match direction {
        Direction::Right => {
          rect.x() > origin_rect.x() && rect.y_overlap(&origin_rect) > 0
        }
        Direction::Left => {
          rect.x() < origin_rect.x() && rect.y_overlap(&origin_rect) > 0
        }
        Direction::Down => {
          rect.y() > origin_rect.y() && rect.x_overlap(&origin_rect) > 0
        }
        Direction::Up => {
          rect.y() < origin_rect.y() && rect.x_overlap(&origin_rect) > 0
        }
      })
      .min_by(|(_, rect_a), (_, rect_b)| match direction {
        Direction::Right => rect_a.x().cmp(&rect_b.x()),
        Direction::Left => rect_b.x().cmp(&rect_a.x()),
        Direction::Down => rect_a.y().cmp(&rect_b.y()),
        Direction::Up => rect_b.y().cmp(&rect_a.y()),
      })
      .map(|(monitor, _)| monitor);

    Ok(closest_monitor)
  }

  /// Determines the preferred hide corner for each monitor. Used for
  /// [`HideMethod::PlaceInCorner`].
  ///
  /// The corner is chosen by simulating a 400x400 window frame in the
  /// bottom-left and bottom-right of the monitor's working area, then
  /// picking the side that overlaps the least with other monitors'
  /// working areas (ties favor bottom-right).
  pub fn monitors_by_hide_corner(&self) -> Vec<(Monitor, HideCorner)> {
    const TEST_FRAME_SIZE: i32 = 400;
    const VISIBLE_SLIVER: i32 = 1;

    let monitors = self.monitors();
    let working_areas = monitors
      .iter()
      .map(|monitor| monitor.native_properties().working_area)
      .collect::<Vec<_>>();

    monitors
      .into_iter()
      .enumerate()
      .map(|(idx, monitor)| {
        let monitor_rect = &working_areas[idx];
        let test_frame_y = monitor_rect.bottom - TEST_FRAME_SIZE;

        let left_test_frame = Rect::from_xy(
          monitor_rect.left - TEST_FRAME_SIZE + VISIBLE_SLIVER,
          test_frame_y,
          TEST_FRAME_SIZE,
          TEST_FRAME_SIZE,
        );

        let right_test_frame = Rect::from_xy(
          monitor_rect.right - VISIBLE_SLIVER,
          test_frame_y,
          TEST_FRAME_SIZE,
          TEST_FRAME_SIZE,
        );

        let overlap_area = |test_frame: &Rect| -> i32 {
          working_areas
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != idx)
            .map(|(_, rect)| test_frame.intersection_area(rect))
            .sum()
        };

        let left_overlap = overlap_area(&left_test_frame);
        let right_overlap = overlap_area(&right_test_frame);

        let corner = if left_overlap < right_overlap {
          HideCorner::BottomLeft
        } else {
          HideCorner::BottomRight
        };

        (monitor, corner)
      })
      .collect()
  }

  /// Gets window that corresponds to the given `NativeWindow`.
  pub fn window_from_native(
    &self,
    native_window: &NativeWindow,
  ) -> Option<WindowContainer> {
    self
      .windows()
      .into_iter()
      .find(|window| &*window.native() == native_window)
  }

  pub fn workspace_by_name(
    &self,
    workspace_name: &str,
  ) -> Option<Workspace> {
    self
      .workspaces()
      .into_iter()
      .find(|workspace| workspace.config().name == workspace_name)
  }

  /// Gets a workspace and its name by the given target.
  ///
  /// Returns a tuple of the workspace name and the `Workspace` instance
  /// if active.
  #[allow(clippy::too_many_lines)]
  pub fn workspace_by_target(
    &self,
    origin_workspace: &Workspace,
    target: WorkspaceTarget,
    config: &UserConfig,
  ) -> anyhow::Result<(Option<String>, Option<Workspace>)> {
    let (name, workspace) = match target {
      WorkspaceTarget::Name(name) => {
        #[allow(clippy::match_bool)]
        match origin_workspace.config().name == name {
          false => (Some(name.clone()), self.workspace_by_name(&name)),
          // Toggle the workspace if it's already focused.
          true if config.value.general.toggle_workspace_on_refocus => (
            self.recent_workspace_name.clone(),
            self
              .recent_workspace_name
              .as_ref()
              .and_then(|name| self.workspace_by_name(name)),
          ),
          true => (None, None),
        }
      }
      WorkspaceTarget::Recent => (
        self.recent_workspace_name.clone(),
        self
          .recent_workspace_name
          .as_ref()
          .and_then(|name| self.workspace_by_name(name)),
      ),
      WorkspaceTarget::NextActive => {
        let active_workspaces = self.sorted_workspaces(config);
        let origin_index = active_workspaces
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of given workspace.")?;

        let next_active_workspace = active_workspaces
          .get(origin_index + 1)
          .or_else(|| active_workspaces.first());

        (
          next_active_workspace.map(|workspace| workspace.config().name),
          next_active_workspace.cloned(),
        )
      }
      WorkspaceTarget::PreviousActive => {
        let active_workspaces = self.sorted_workspaces(config);
        let origin_index = active_workspaces
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of given workspace.")?;

        let prev_active_workspace = active_workspaces.get(
          origin_index
            .checked_sub(1)
            .unwrap_or(active_workspaces.len() - 1),
        );

        (
          prev_active_workspace.map(|workspace| workspace.config().name),
          prev_active_workspace.cloned(),
        )
      }
      WorkspaceTarget::NextActiveInMonitor => {
        let monitor = origin_workspace
          .monitor()
          .context("No monitor in workspace")?;

        let mut workspace_in_monitor = monitor.workspaces();
        config.sort_workspaces(&mut workspace_in_monitor);

        let origin_index = workspace_in_monitor
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of give workspace")?;

        let next_active_workspace_in_monitor = workspace_in_monitor
          .get(origin_index + 1)
          .or_else(|| workspace_in_monitor.first());

        (
          next_active_workspace_in_monitor
            .map(|workspace| workspace.config().name),
          next_active_workspace_in_monitor.cloned(),
        )
      }
      WorkspaceTarget::PreviousActiveInMonitor => {
        let monitor = origin_workspace
          .monitor()
          .context("No monitor in workspace")?;

        let mut workspace_in_monitor = monitor.workspaces();
        config.sort_workspaces(&mut workspace_in_monitor);

        let origin_index = workspace_in_monitor
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of give workspace")?;

        let prev_active_workspace_in_monitor = workspace_in_monitor.get(
          origin_index
            .checked_sub(1)
            .unwrap_or(workspace_in_monitor.len() - 1),
        );

        (
          prev_active_workspace_in_monitor
            .map(|workspace| workspace.config().name),
          prev_active_workspace_in_monitor.cloned(),
        )
      }
      WorkspaceTarget::Next => {
        let workspaces = &config.value.workspaces;
        let origin_name = origin_workspace.config().name.clone();
        let origin_index = workspaces
          .iter()
          .position(|workspace| workspace.name == origin_name)
          .context("Failed to get index of given workspace.")?;

        let next_workspace_config = workspaces
          .get(origin_index + 1)
          .or_else(|| workspaces.first());

        let next_workspace_name =
          next_workspace_config.map(|config| config.name.clone());

        let next_workspace = next_workspace_name
          .as_ref()
          .and_then(|name| self.workspace_by_name(name));

        (next_workspace_name, next_workspace)
      }
      WorkspaceTarget::Previous => {
        let workspaces = &config.value.workspaces;
        let origin_name = origin_workspace.config().name.clone();
        let origin_index = workspaces
          .iter()
          .position(|workspace| workspace.name == origin_name)
          .context("Failed to get index of given workspace.")?;

        let previous_workspace_config = workspaces.get(
          origin_index.checked_sub(1).unwrap_or(workspaces.len() - 1),
        );

        let previous_workspace_name =
          previous_workspace_config.map(|config| config.name.clone());

        let previous_workspace = previous_workspace_name
          .as_ref()
          .and_then(|name| self.workspace_by_name(name));

        (previous_workspace_name, previous_workspace)
      }

      WorkspaceTarget::Direction(direction) => {
        let origin_monitor =
          origin_workspace.monitor().context("No focused monitor.")?;

        let target_workspace = self
          .monitor_in_direction(&origin_monitor, &direction)?
          .and_then(|monitor| monitor.displayed_workspace());

        (
          target_workspace
            .as_ref()
            .map(|workspace| workspace.config().name),
          target_workspace,
        )
      }
    };

    Ok((name, workspace))
  }

  /// Gets windows that should be redrawn.
  ///
  /// When redrawing after a command that changes a window's type (e.g.
  /// tiling -> floating), the original detached window might still be
  /// queued for a redraw and should be filtered out.
  ///
  /// A tiling window with an active drag preview is never redrawn, since
  /// it follows the cursor until it's dropped.
  pub fn windows_to_redraw(&self) -> Vec<WindowContainer> {
    let preview_window_id = self.drag_preview_window_id();

    self
      .pending_sync
      .containers_to_redraw()
      .values()
      .flat_map(CommonGetters::self_and_descendants)
      .filter(|container| !container.is_detached())
      .filter(|container| {
        !(container.is_tiling_window()
          && Some(container.id()) == preview_window_id)
      })
      .filter_map(|container| container.try_into().ok())
      .collect()
  }

  /// Gets the drag preview if it's still valid (see
  /// `DragPreview::is_valid`).
  fn valid_drag_preview(&self) -> Option<&DragPreview> {
    self
      .drag_preview
      .as_ref()
      .filter(|preview| preview.is_valid(self))
  }

  /// Gets when the drag preview should be re-evaluated even if the cursor
  /// doesn't move (a pending target's dwell passing), if a valid preview
  /// is active.
  pub fn drag_preview_deadline(&self) -> Option<Instant> {
    self.valid_drag_preview().and_then(DragPreview::deadline)
  }

  /// Gets the ID of the window with a valid drag preview, if any.
  pub fn drag_preview_window_id(&self) -> Option<Uuid> {
    self.valid_drag_preview().map(DragPreview::window_id)
  }

  /// Gets the currently focused container. This can either be a window or
  /// a workspace without any descendant windows.
  pub fn focused_container(&self) -> Option<Container> {
    self.root_container.descendant_focus_order().next()
  }

  /// Whether the focus hooks (`follow_workspace_switches` and
  /// `hide_unfocused_scratchpads`) can have anything to do since they
  /// last ran. If so, records what they read now, for the next call.
  ///
  /// They only act on changes to the container tree or to window states,
  /// which are always queued for the platform sync, or on changes to the
  /// focused container, the displayed workspaces or the shown
  /// scratchpads, which are compared against what they read last time.
  /// So they're skipped for events that change none of these, e.g.
  /// animation frames, mouse moves and most title changes.
  ///
  /// What they read is recorded before they run, so that a change they
  /// make themselves (e.g. hiding a scratchpad moves focus) makes them
  /// run once more after the next event.
  pub fn focus_hooks_due(&mut self) -> bool {
    let is_unchanged = !self.pending_sync.has_changes()
      && self
        .focus_hook_inputs
        .as_ref()
        .is_some_and(|inputs| inputs.matches(self));

    if is_unchanged {
      return false;
    }

    self.focus_hook_inputs = Some(FocusHookInputs::capture(self));
    true
  }

  /// Makes the focus hooks run after the next event or command.
  ///
  /// For when they failed, and for changes that are synced to the
  /// platform without running them, which then no longer show as queued
  /// changes.
  pub fn invalidate_focus_hook_inputs(&mut self) {
    self.focus_hook_inputs = None;
  }

  /// Emits a WM event through an MSPC channel.
  ///
  /// Does not emit events while the WM is paused or populating initial
  /// state. This is to prevent events (e.g. workspace activation events)
  /// from being emitted via IPC server before the initial state is
  /// prepared.
  pub fn emit_event(&self, event: WmEvent) {
    if self.has_initialized
      && (!self.is_paused || matches!(event, WmEvent::PauseChanged { .. }))
    {
      if let Err(err) = self.event_tx.send(event) {
        warn!("Failed to send event: {}", err);
      }
    }
  }

  /// Starts graceful shutdown via an MSPC channel.
  pub fn emit_exit(&self) -> anyhow::Result<()> {
    self.exit_tx.send(())?;
    Ok(())
  }

  pub fn container_by_id(&self, id: Uuid) -> Option<Container> {
    self
      .root_container
      .self_and_descendants()
      .find(|container| container.id() == id)
  }

  /// Gets container to focus after the given window is unmanaged,
  /// minimized, or moved to another workspace.
  pub fn focus_target_after_removal(
    &self,
    removed_window: &WindowContainer,
  ) -> Option<Container> {
    // If the removed window is not focused, no need to change focus.
    if self.focused_container() != Some(removed_window.clone().into()) {
      return None;
    }

    // Get descendant focus order excluding the removed container.
    let workspace = removed_window.workspace()?;
    let descendant_focus_order = workspace
      .descendant_focus_order()
      .filter(|descendant| descendant.id() != removed_window.id())
      .collect::<Vec<_>>();

    // Get focus target that matches the removed window type. This applies
    // for windows that aren't in a minimized state.
    let focus_target_of_type = descendant_focus_order
      .iter()
      .filter_map(|descendant| descendant.as_window_container().ok())
      .find(|descendant| {
        matches!(
          (descendant.state(), removed_window.state()),
          (WindowState::Tiling, WindowState::Tiling)
            | (WindowState::Floating(_), WindowState::Floating(_))
            | (WindowState::Fullscreen(_), WindowState::Fullscreen(_))
        )
      })
      .map(Into::into);

    if focus_target_of_type.is_some() {
      return focus_target_of_type;
    }

    let non_minimized_focus_target = descendant_focus_order
      .iter()
      .filter_map(|descendant| descendant.as_window_container().ok())
      .find(|descendant| descendant.state() != WindowState::Minimized)
      .map(Into::into);

    non_minimized_focus_target
      .or(descendant_focus_order.first().cloned())
      .or(Some(workspace.into()))
  }

  /// Returns all containers that contain the given point.
  #[allow(clippy::unused_self)]
  pub fn containers_at_point(
    &self,
    origin_container: &Container,
    point: &Point,
  ) -> Vec<Container> {
    origin_container
      .descendants()
      .filter(|descendant| {
        descendant
          .to_rect()
          .is_ok_and(|rect| rect.contains_point(point))
      })
      .collect()
  }

  /// Returns the monitor that contains the given point.
  pub fn monitor_at_point(&self, point: &Point) -> Option<Monitor> {
    self
      .monitors()
      .iter()
      .find(|monitor| {
        monitor
          .to_rect()
          .is_ok_and(|rect| rect.contains_point(point))
      })
      .cloned()
  }

  /// Cleans up windows that are no longer alive.
  ///
  /// This addresses the "ghost window" issue where applications may
  /// terminate without sending window destroy events, leaving invalid
  /// windows in WM state.
  ///
  /// See: <https://github.com/glzr-io/glazewm/issues/1219>
  pub fn cleanup_invalid_windows(&mut self) -> anyhow::Result<()> {
    let (invalid_windows, valid_windows) = self
      .windows()
      .into_iter()
      .partition::<Vec<_>, _>(|window| !window.native().is_valid());

    // Nothing here is synced right away, so a removal is saved with the
    // session from here.
    if !invalid_windows.is_empty() {
      self.session.mark_dirty();
    }

    for window in invalid_windows {
      tracing::info!("Removing invalid window: {}", window);
      unmanage_window(window, self)?;
    }

    // Prune ignored windows that are no longer valid.
    self.ignored_windows.retain(NativeWindow::is_valid);

    // Prune hidden scratchpad windows that are no longer valid.
    for entry in self.scratchpads.remove_invalid_stashed() {
      tracing::info!(
        "Removing invalid scratchpad window: {:?}",
        entry.name
      );
      self.emit_stashed_window_removed(&entry);
      self.session.mark_dirty();
    }

    // Forget released scratchpad windows that are no longer managed. The
    // windows that were valid are the ones still managed, since only the
    // invalid ones were unmanaged.
    if self.scratchpads.has_released() {
      let managed_ids = valid_windows
        .iter()
        .map(CommonGetters::id)
        .collect::<HashSet<_>>();

      self
        .scratchpads
        .retain_released(|window_id| managed_ids.contains(&window_id));
    }

    // A launched scratchpad whose window never appeared usually has a
    // `match` that doesn't fit the app's window.
    for name in self.scratchpads.expire_launches(std::time::Instant::now())
    {
      tracing::warn!(
        "No window matching scratchpad '{name}' appeared after its launch \
        command ran. Check its `match` config."
      );
    }

    Ok(())
  }

  /// Emits `WindowUnmanaged` for a hidden scratchpad window that is no
  /// longer managed (e.g. because it was closed).
  pub fn emit_stashed_window_removed(&self, entry: &ScratchpadEntry) {
    self.emit_event(WmEvent::WindowUnmanaged {
      unmanaged_id: entry.window_id,
      #[allow(clippy::cast_possible_wrap, clippy::unnecessary_cast)]
      unmanaged_handle: entry.native.id().0 as isize,
    });
  }

  /// Gets the identities of all monitors, except the ones with the given
  /// IDs.
  ///
  /// Used when matching a monitor against disconnected monitor records,
  /// where the monitor being matched must not count towards the
  /// uniqueness of its own hardware ID.
  pub fn monitor_identities_except(
    &self,
    excluded_ids: &[Uuid],
  ) -> Vec<MonitorIdentity> {
    self
      .monitors()
      .into_iter()
      .filter(|monitor| !excluded_ids.contains(&monitor.id()))
      .map(|monitor| {
        MonitorIdentity::from_properties(&monitor.native_properties())
      })
      .collect()
  }
}

/// What the focus hooks read from `WmState`, other than the container
/// tree and window states (see `WmState::focus_hooks_due`).
#[derive(Debug, PartialEq, Eq)]
struct FocusHookInputs {
  /// ID of the focused container.
  focused_id: Option<Uuid>,

  /// ID of the workspace each monitor displays, in monitor order.
  displayed_workspace_ids: Vec<Option<Uuid>>,

  /// Window IDs of the shown scratchpads.
  shown_scratchpad_ids: Vec<Uuid>,
}

impl FocusHookInputs {
  /// Gets what the focus hooks read from the current state.
  fn capture(state: &WmState) -> Self {
    Self {
      focused_id: state.focused_container().map(|focused| focused.id()),
      displayed_workspace_ids: Self::displayed_workspace_ids(
        &state.root_container.borrow_children(),
      )
      .collect(),
      shown_scratchpad_ids: Self::shown_scratchpad_ids(&state.scratchpads)
        .collect(),
    }
  }

  /// Whether these are still what the focus hooks would read from the
  /// state. Compares without allocating, since it runs after every event.
  fn matches(&self, state: &WmState) -> bool {
    self.focused_id
      == state.focused_container().map(|focused| focused.id())
      && self
        .shown_scratchpad_ids
        .iter()
        .copied()
        .eq(Self::shown_scratchpad_ids(&state.scratchpads))
      && self.displayed_workspace_ids.iter().copied().eq(
        Self::displayed_workspace_ids(
          &state.root_container.borrow_children(),
        ),
      )
  }

  /// Gets the ID of the workspace each of the given root children (i.e.
  /// monitors) displays.
  fn displayed_workspace_ids(
    monitors: &VecDeque<Container>,
  ) -> impl Iterator<Item = Option<Uuid>> + '_ {
    monitors
      .iter()
      .filter_map(Container::as_monitor)
      .map(|monitor| {
        monitor
          .displayed_workspace()
          .map(|workspace| workspace.id())
      })
  }

  /// Gets the window IDs of the shown scratchpads.
  fn shown_scratchpad_ids(
    scratchpads: &Scratchpads,
  ) -> impl Iterator<Item = Uuid> + '_ {
    scratchpads
      .entries()
      .iter()
      .filter(|entry| !entry.is_stashed())
      .map(|entry| entry.window_id)
  }
}

impl Drop for WmState {
  fn drop(&mut self) {
    // Stop animations before resetting windows, so that no animation frame
    // lands after the reset.
    self.animations.cancel_all();

    // Hidden scratchpad windows are reset like any other window, so that
    // they're visible again after exit.
    let managed_windows = self
      .windows()
      .into_iter()
      .chain(
        self
          .scratchpads
          .take_all_stashed()
          .into_iter()
          .map(WindowContainer::from),
      )
      .collect::<Vec<_>>();

    for window in &managed_windows {
      // Redraw windows to their intended positions. On macOS, this will
      // unhide windows that are on other workspaces.
      if let Ok(rect) = window.to_rect() {
        if let Err(err) = window.native().set_frame(&rect) {
          warn!("Failed to redraw window on cleanup: {:?}", err);
        }
      }

      // Reset any effects on Windows.
      #[cfg(target_os = "windows")]
      {
        // Windows on hidden workspaces stay invisible after exit unless
        // they're uncloaked, since `show` has no effect on cloaked
        // windows. Uncloaking is a no-op for windows that aren't cloaked.
        if let Err(err) = window.native().set_cloaked(false) {
          warn!("Failed to uncloak window: {:?}", err);
        }

        if let Err(err) = window.native().show() {
          warn!("Failed to show window: {:?}", err);
        }

        let _ = window.native().set_taskbar_visibility(true);
        let _ = window.native().set_border_color(None);
        let _ = window
          .native()
          .set_transparency(&OpacityValue::from_alpha(u8::MAX));
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;

  use super::*;
  use crate::{
    commands::container::attach_container,
    models::{DisconnectedMonitor, NonTilingWindow, TilingWindow},
  };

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

  /// Creates a state with one monitor that has two workspaces, each with
  /// a tiling window, where the first window (and so the first
  /// workspace) is focused. The focus hooks have just run.
  fn hooks_ran_state(
  ) -> anyhow::Result<(WmState, Vec<Workspace>, Vec<TilingWindow>)> {
    let windows = (0..2)
      .map(|_| TilingWindow::mock().call())
      .collect::<Vec<_>>();

    let workspaces = windows
      .iter()
      .enumerate()
      .map(|(index, window)| {
        Workspace::mock()
          .name(index.to_string())
          .tiling_containers(vec![window.clone().into()])
          .call()
      })
      .collect::<Vec<_>>();

    let monitor = Monitor::mock().workspaces(workspaces.clone()).call();
    let mut state = mock_state(&[monitor])?;
    set_focused_descendant(&windows[0].clone().into(), None);

    assert!(state.focus_hooks_due(), "Hooks first run after startup.");
    assert!(!state.focus_hooks_due());

    Ok((state, workspaces, windows))
  }

  #[test]
  fn focus_hooks_skip_when_nothing_changed() -> anyhow::Result<()> {
    let (mut state, _workspaces, windows) = hooks_ran_state()?;

    // E.g. an animation frame or a mouse move.
    assert!(!state.focus_hooks_due());

    // Focusing the window that's already focused changes nothing.
    set_focused_descendant(&windows[0].clone().into(), None);
    assert!(!state.focus_hooks_due());
    Ok(())
  }

  #[test]
  fn focus_hooks_run_after_focus_change() -> anyhow::Result<()> {
    let (mut state, workspaces, windows) = hooks_ran_state()?;

    // Focusing the other workspace's window also displays it.
    set_focused_descendant(&windows[1].clone().into(), None);
    assert!(workspaces[1].is_displayed());
    assert!(state.focus_hooks_due());
    assert!(!state.focus_hooks_due());
    Ok(())
  }

  #[test]
  fn focus_hooks_run_after_queued_change() -> anyhow::Result<()> {
    let (mut state, _workspaces, windows) = hooks_ran_state()?;

    // E.g. a sticky window moved to another workspace, without a focus
    // change.
    state
      .pending_sync
      .queue_container_to_redraw(windows[1].clone());
    assert!(state.focus_hooks_due());

    state.pending_sync.clear();
    assert!(!state.focus_hooks_due());
    Ok(())
  }

  #[test]
  fn focus_hooks_run_after_scratchpad_shown_or_hidden(
  ) -> anyhow::Result<()> {
    let (mut state, workspaces, _windows) = hooks_ran_state()?;

    let scratchpad = NonTilingWindow::mock().call();
    attach_container(
      &scratchpad.clone().into(),
      &workspaces[0].clone().into(),
      None,
    )?;

    // Shown, but not focused.
    state.scratchpads.insert(ScratchpadEntry::new(
      None,
      scratchpad.id(),
      scratchpad.native().clone(),
    ));
    assert!(state.focus_hooks_due());
    assert!(!state.focus_hooks_due());

    state.scratchpads.stash(scratchpad.id(), scratchpad.clone());
    assert!(state.focus_hooks_due());
    assert!(!state.focus_hooks_due());
    Ok(())
  }

  #[test]
  fn focus_hooks_run_after_invalidation() -> anyhow::Result<()> {
    let (mut state, _workspaces, _windows) = hooks_ran_state()?;

    state.invalidate_focus_hook_inputs();
    assert!(state.focus_hooks_due());
    assert!(!state.focus_hooks_due());
    Ok(())
  }

  #[test]
  fn monitor_identities_except_excludes_given_monitors(
  ) -> anyhow::Result<()> {
    let laptop = Monitor::mock().device_name("laptop".to_string()).call();
    let external =
      Monitor::mock().device_name("external".to_string()).call();
    let state = mock_state(&[laptop.clone(), external])?;

    let names = state
      .monitor_identities_except(&[laptop.id()])
      .into_iter()
      .map(|identity| identity.device_name)
      .collect::<Vec<_>>();

    assert_eq!(names, vec!["external".to_string()]);
    Ok(())
  }

  /// A reconnected monitor on a new port must match its record by
  /// hardware ID, even though it's already attached to the state when
  /// the record is looked up.
  #[cfg(target_os = "windows")]
  #[test]
  fn attached_monitor_matches_record_by_hardware_id() -> anyhow::Result<()>
  {
    let with_ids = |name: &str, path: &str, hardware_id: &str| {
      let monitor = Monitor::mock().device_name(name.to_string()).call();
      let mut properties = monitor.native_properties();
      properties.device_path = Some(path.to_string());
      properties.hardware_id = Some(hardware_id.to_string());
      monitor.set_native_properties(properties);
      monitor
    };

    let laptop = with_ids("laptop", "internal", "BOE");
    let external = with_ids("external", "dock-2", "DEL");
    let mut state = mock_state(&[laptop, external.clone()])?;

    state.disconnected_monitors.record(DisconnectedMonitor {
      identity: MonitorIdentity {
        device_uuid: None,
        device_path: Some("dock-1".to_string()),
        hardware_id: Some("DEL".to_string()),
        device_name: "external".to_string(),
      },
      workspace_names: vec!["2".to_string()],
      floating_placements: HashMap::new(),
    });

    let identity =
      MonitorIdentity::from_properties(&external.native_properties());
    let other_connected =
      state.monitor_identities_except(&[external.id()]);

    let record = state
      .disconnected_monitors
      .take(&identity, &other_connected);

    assert_eq!(
      record.map(|record| record.workspace_names),
      Some(vec!["2".to_string()])
    );
    Ok(())
  }
}
