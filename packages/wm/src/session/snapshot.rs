//! The state saved with the session, and how it's read from `WmState`.
//!
//! This is a model of its own rather than the IPC DTOs, so that either
//! can change without breaking the other. Its `version` changes whenever
//! a change makes older snapshots unreadable.

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wm_common::{
  FloatingStateConfig, FullscreenStateConfig, TilingDirection,
  TilingLayout, WindowState,
};
use wm_platform::{LengthValue, NativeWindow, Rect, RectDelta, WindowId};

use crate::{
  models::{Container, MonitorIdentity, WindowContainer},
  scratchpads::ScratchpadMemory,
  traits::{
    CommonGetters, TilingDirectionGetters, TilingSizeGetters,
    WindowGetters,
  },
  wm_state::WmState,
};

/// Version of the snapshot format. Snapshots of other versions are
/// ignored.
pub const SNAPSHOT_VERSION: u32 = 1;

/// The state of the WM, as saved with the session.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SessionSnapshot {
  /// Version of the format (`SNAPSHOT_VERSION`).
  pub version: u32,

  /// Login session the snapshot was taken in (see
  /// `wm_platform::login_session_id`). Native window handles are only
  /// valid within it.
  pub session_key: String,

  /// Monitors, each with its workspaces.
  pub monitors: Vec<SavedMonitor>,

  /// ID of the focused window, if a window was focused.
  pub focused_window_id: Option<Uuid>,

  /// Name of the most recently focused workspace (see
  /// `WmState::recent_workspace_name`).
  pub recent_workspace_name: Option<String>,

  /// Scratchpads, including their hidden windows.
  pub scratchpads: SavedScratchpads,
}

/// A monitor and its workspaces.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SavedMonitor {
  /// Identity of the monitor, as used to recognize reconnected monitors.
  pub identity: MonitorIdentity,

  /// The monitor's workspaces, in the monitor's order.
  pub workspaces: Vec<SavedWorkspace>,
}

/// A workspace and its container tree.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SavedWorkspace {
  /// Name of the workspace, as in the config.
  pub name: String,

  /// Place of the workspace in its monitor's focus order. The workspace
  /// with rank 0 is the one the monitor displays.
  pub focus_rank: usize,

  /// Tiling direction of the workspace.
  pub tiling_direction: TilingDirection,

  /// Tiling layout of the workspace.
  pub tiling_layout: TilingLayout,

  /// The zoomed window of the workspace, if any.
  pub zoom: Option<SavedZoom>,

  /// Children of the workspace, in order.
  pub children: Vec<SavedNode>,
}

/// A zoomed tiling window (see `Zoom`).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SavedZoom {
  /// ID of the zoomed window.
  pub window_id: Uuid,

  /// Whether the zoom fills the monitor's working area instead of the
  /// whole monitor.
  pub maximized: bool,
}

/// A child container of a workspace or split container.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SavedNode {
  /// A split container.
  Split(SavedSplit),

  /// A window.
  Window(SavedTreeWindow),
}

impl SavedNode {
  /// Gets the place of the node in its parent's focus order.
  pub fn focus_rank(&self) -> usize {
    match self {
      Self::Split(split) => split.focus_rank,
      Self::Window(window) => window.focus_rank,
    }
  }

  /// Sets the place of the node in its parent's focus order.
  pub fn set_focus_rank(&mut self, focus_rank: usize) {
    match self {
      Self::Split(split) => split.focus_rank = focus_rank,
      Self::Window(window) => window.focus_rank = focus_rank,
    }
  }

  /// Gets the tiling size of the node, or `None` for a non-tiling
  /// window.
  pub fn tiling_size(&self) -> Option<f32> {
    match self {
      Self::Split(split) => Some(split.tiling_size),
      Self::Window(window) => window.tiling_size,
    }
  }

  /// Sets the tiling size of the node. Does nothing for a non-tiling
  /// window.
  pub fn set_tiling_size(&mut self, tiling_size: f32) {
    match self {
      Self::Split(split) => split.tiling_size = tiling_size,
      Self::Window(window) => {
        if window.tiling_size.is_some() {
          window.tiling_size = Some(tiling_size);
        }
      }
    }
  }
}

/// A split container and its children.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SavedSplit {
  /// Place of the split container in its parent's focus order.
  pub focus_rank: usize,

  /// Tiling size of the split container.
  pub tiling_size: f32,

  /// Tiling direction of the split container.
  pub tiling_direction: TilingDirection,

  /// Tiling layout of the split container.
  pub tiling_layout: TilingLayout,

  /// Children of the split container, in order.
  pub children: Vec<SavedNode>,
}

/// A window in the container tree.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SavedTreeWindow {
  /// Place of the window in its parent's focus order.
  pub focus_rank: usize,

  /// Tiling size of the window, or `None` if it isn't tiling.
  pub tiling_size: Option<f32>,

  /// The window.
  pub window: SavedWindow,
}

/// A window: its identity, and the state the WM keeps for it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SavedWindow {
  /// ID of the window's container. Restored windows keep it, so that
  /// what refers to it (e.g. a scratchpad's placement) still does.
  pub id: Uuid,

  /// Native handle of the window (see `WindowId`).
  pub handle: i64,

  /// ID of the process that owns the window. Checked along with the
  /// process name (and class name on Windows), so that a handle reused
  /// by another window is never mistaken for the saved one.
  pub process_id: u32,

  /// Name of the process that owns the window.
  pub process_name: String,

  /// Class name of the window, on Windows.
  pub class_name: Option<String>,

  /// State of the window.
  pub state: SavedWindowState,

  /// State of the window before its current one, if any.
  pub prev_state: Option<SavedWindowState>,

  /// Where the window goes when floating.
  pub floating_placement: SavedRect,

  /// Whether the floating placement was set by the user.
  pub has_custom_floating_placement: bool,

  /// Border delta of the window (see `adjust-borders`).
  pub border_delta: SavedRectDelta,

  /// Sticky marker of the window, if it's sticky.
  pub sticky: Option<SavedSticky>,

  /// Window rules the window already ran, as their JSON serialization
  /// (see `rule_fingerprint`).
  pub done_window_rules: Vec<String>,
}

/// State of a window (see `WindowState`).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SavedWindowState {
  /// Tiling.
  Tiling,

  /// Floating.
  Floating {
    /// Whether the window is centered.
    centered: bool,

    /// Whether the window is shown on top.
    shown_on_top: bool,
  },

  /// Fullscreen.
  Fullscreen {
    /// Whether the window is maximized.
    maximized: bool,

    /// Whether the window is shown on top.
    shown_on_top: bool,
  },

  /// Minimized.
  Minimized,
}

impl From<&WindowState> for SavedWindowState {
  fn from(state: &WindowState) -> Self {
    match state {
      WindowState::Tiling => Self::Tiling,
      WindowState::Floating(config) => Self::Floating {
        centered: config.centered,
        shown_on_top: config.shown_on_top,
      },
      WindowState::Fullscreen(config) => Self::Fullscreen {
        maximized: config.maximized,
        shown_on_top: config.shown_on_top,
      },
      WindowState::Minimized => Self::Minimized,
    }
  }
}

impl From<&SavedWindowState> for WindowState {
  fn from(state: &SavedWindowState) -> Self {
    match *state {
      SavedWindowState::Tiling => Self::Tiling,
      SavedWindowState::Floating {
        centered,
        shown_on_top,
      } => Self::Floating(FloatingStateConfig {
        centered,
        shown_on_top,
      }),
      SavedWindowState::Fullscreen {
        maximized,
        shown_on_top,
      } => Self::Fullscreen(FullscreenStateConfig {
        maximized,
        shown_on_top,
      }),
      SavedWindowState::Minimized => Self::Minimized,
    }
  }
}

/// A rect, by its edges.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SavedRect {
  /// X-coordinate of the left edge.
  pub left: i32,

  /// Y-coordinate of the top edge.
  pub top: i32,

  /// X-coordinate of the right edge.
  pub right: i32,

  /// Y-coordinate of the bottom edge.
  pub bottom: i32,
}

impl From<&Rect> for SavedRect {
  fn from(rect: &Rect) -> Self {
    Self {
      left: rect.left,
      top: rect.top,
      right: rect.right,
      bottom: rect.bottom,
    }
  }
}

impl From<&SavedRect> for Rect {
  fn from(rect: &SavedRect) -> Self {
    Rect::from_ltrb(rect.left, rect.top, rect.right, rect.bottom)
  }
}

/// A delta on each side of a rect (see `RectDelta`).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SavedRectDelta {
  /// Delta on the left side.
  pub left: LengthValue,

  /// Delta on the top side.
  pub top: LengthValue,

  /// Delta on the right side.
  pub right: LengthValue,

  /// Delta on the bottom side.
  pub bottom: LengthValue,
}

impl From<&RectDelta> for SavedRectDelta {
  fn from(delta: &RectDelta) -> Self {
    Self {
      left: delta.left.clone(),
      top: delta.top.clone(),
      right: delta.right.clone(),
      bottom: delta.bottom.clone(),
    }
  }
}

impl From<&SavedRectDelta> for RectDelta {
  fn from(delta: &SavedRectDelta) -> Self {
    RectDelta::new(
      delta.left.clone(),
      delta.top.clone(),
      delta.right.clone(),
      delta.bottom.clone(),
    )
  }
}

/// Sticky marker of a window (see `Sticky`).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SavedSticky {
  /// Whether the window was shown on top before it was made sticky, or
  /// `None` if it wasn't floating then.
  pub shown_on_top_before: Option<bool>,
}

/// Scratchpads, as saved with the session.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct SavedScratchpads {
  /// Scratchpad entries, in order (which is the stash's order).
  pub entries: Vec<SavedScratchpadEntry>,

  /// What the scratchpads remember besides their entries.
  pub memory: ScratchpadMemory,
}

/// A window that belongs to a scratchpad (see `ScratchpadEntry`).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SavedScratchpadEntry {
  /// Name of the scratchpad, or `None` for a window of the stash.
  pub name: Option<String>,

  /// ID of the window. A shown window is saved in the container tree.
  pub window_id: Uuid,

  /// ID of the container to focus when the scratchpad is hidden.
  pub prev_focus_id: Option<Uuid>,

  /// The window, if it's hidden. Hidden windows aren't in the tree.
  pub hidden_window: Option<SavedWindow>,
}

/// Gets the native handle of a window ID, as saved in a snapshot.
///
/// Returns `None` if the ID doesn't fit the saved handle type.
pub fn handle_of(window_id: WindowId) -> Option<i64> {
  #[cfg(target_os = "windows")]
  {
    i64::try_from(window_id.0).ok()
  }
  #[cfg(target_os = "macos")]
  {
    Some(i64::from(window_id.0))
  }
}

/// Gets how a window rule is identified in a snapshot: its JSON
/// serialization. A rule that was changed in the config since no longer
/// matches it, and so counts as not done.
pub fn rule_fingerprint(
  rule: &wm_common::WindowRuleConfig,
) -> Option<String> {
  serde_json::to_string(rule).ok()
}

/// Takes a snapshot of the state.
///
/// `process_id_of` gets the ID of the process that owns a window. A
/// window it returns `None` for (e.g. because it was just closed) is
/// left out, which the restore handles like a window that no longer
/// exists.
pub fn capture_snapshot(
  state: &WmState,
  session_key: &str,
  process_id_of: &dyn Fn(&NativeWindow) -> Option<u32>,
) -> SessionSnapshot {
  let monitors = state
    .monitors()
    .into_iter()
    .map(|monitor| SavedMonitor {
      identity: MonitorIdentity::from_properties(
        &monitor.native_properties(),
      ),
      workspaces: monitor
        .workspaces()
        .into_iter()
        .map(|workspace| SavedWorkspace {
          name: workspace.config().name,
          focus_rank: workspace.focus_index(),
          tiling_direction: workspace.tiling_direction(),
          tiling_layout: workspace.tiling_layout(),
          zoom: workspace.borrow_zoom().map(|zoom| SavedZoom {
            window_id: zoom.window_id,
            maximized: zoom.maximized,
          }),
          children: save_children(
            &workspace.clone().into(),
            process_id_of,
          ),
        })
        .collect(),
    })
    .collect();

  let focused_window_id = state
    .focused_container()
    .filter(|focused| focused.as_window_container().is_ok())
    .map(|focused| focused.id());

  let entries = state
    .scratchpads
    .entries()
    .iter()
    .filter_map(|entry| {
      // A hidden window that can't be saved is left out with its entry.
      let hidden_window = match &entry.stashed {
        Some(window) => {
          Some(save_window(&window.clone().into(), process_id_of)?)
        }
        None => None,
      };

      Some(SavedScratchpadEntry {
        name: entry.name.clone(),
        window_id: entry.window_id,
        prev_focus_id: entry.prev_focus_id,
        hidden_window,
      })
    })
    .collect();

  SessionSnapshot {
    version: SNAPSHOT_VERSION,
    session_key: session_key.to_string(),
    monitors,
    focused_window_id,
    recent_workspace_name: state.recent_workspace_name.clone(),
    scratchpads: SavedScratchpads {
      entries,
      memory: state.scratchpads.memory(),
    },
  }
}

/// Saves the children of a workspace or split container.
fn save_children(
  parent: &Container,
  process_id_of: &dyn Fn(&NativeWindow) -> Option<u32>,
) -> Vec<SavedNode> {
  parent
    .children()
    .into_iter()
    .filter_map(|child| match &child {
      Container::Split(split) => Some(SavedNode::Split(SavedSplit {
        focus_rank: split.focus_index(),
        tiling_size: split.tiling_size(),
        tiling_direction: split.tiling_direction(),
        tiling_layout: split.tiling_layout(),
        children: save_children(&child, process_id_of),
      })),
      Container::TilingWindow(window) => {
        save_window(&window.clone().into(), process_id_of).map(|saved| {
          SavedNode::Window(SavedTreeWindow {
            focus_rank: window.focus_index(),
            tiling_size: Some(window.tiling_size()),
            window: saved,
          })
        })
      }
      Container::NonTilingWindow(window) => {
        save_window(&window.clone().into(), process_id_of).map(|saved| {
          SavedNode::Window(SavedTreeWindow {
            focus_rank: window.focus_index(),
            tiling_size: None,
            window: saved,
          })
        })
      }
      _ => None,
    })
    .collect()
}

/// Saves a window.
///
/// Returns `None` if the ID of its process can't be read.
fn save_window(
  window: &WindowContainer,
  process_id_of: &dyn Fn(&NativeWindow) -> Option<u32>,
) -> Option<SavedWindow> {
  let native = window.native().clone();
  let handle = handle_of(native.id())?;
  let process_id = process_id_of(&native)?;
  let properties = window.native_properties_ref();

  #[cfg(target_os = "windows")]
  let class_name = Some(properties.class_name.clone());
  #[cfg(not(target_os = "windows"))]
  let class_name = None;

  Some(SavedWindow {
    id: window.id(),
    handle,
    process_id,
    process_name: properties.process_name.clone(),
    class_name,
    state: SavedWindowState::from(&window.state()),
    prev_state: window.prev_state().as_ref().map(SavedWindowState::from),
    floating_placement: SavedRect::from(&window.floating_placement()),
    has_custom_floating_placement: window.has_custom_floating_placement(),
    border_delta: SavedRectDelta::from(&window.border_delta()),
    sticky: window.as_non_tiling_window().and_then(|window| {
      window.sticky().map(|sticky| SavedSticky {
        shown_on_top_before: sticky.shown_on_top_before,
      })
    }),
    done_window_rules: window
      .done_window_rules_ref()
      .iter()
      .filter_map(rule_fingerprint)
      .collect(),
  })
}
