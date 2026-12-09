use std::time::{Duration, Instant};

use anyhow::Context;
use tracing::info;
use uuid::Uuid;
use wm_common::{InvokeFocusOrLaunchCommand, WindowFilter, WindowState};

use super::shell_exec;
use crate::{
  commands::{
    container::set_focused_descendant,
    window::{move_window_to_workspace, update_window_state},
    workspace::focus_workspace,
  },
  models::{Container, WindowContainer, WorkspaceTarget},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// How long a launched app has to show its window before the launch is
/// forgotten.
///
/// While a launch is pending, invoking the same command again does not
/// launch a second instance.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(20);

/// A launch by `focus-or-launch` whose window hasn't appeared yet.
#[derive(Clone, Debug)]
pub struct PendingLaunch {
  /// Filter that the launched window will match.
  pub filter: WindowFilter,

  /// Workspace to place the launched window on.
  pub workspace: Option<String>,

  /// When the launch is forgotten.
  pub expires_at: Instant,
}

/// Focuses the most recently focused window matching the filter, or runs
/// the launch command if no window matches.
///
/// - If a matching window is already focused, focus returns to the
///   container that was focused before the previous invocation.
/// - If `workspace` is set, an existing window is moved to that workspace,
///   and a launched window is placed there once it appears.
pub fn focus_or_launch(
  args: &InvokeFocusOrLaunchCommand,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let focused_container =
    state.focused_container().context("No focused container.")?;

  if let Ok(focused_window) = focused_container.as_window_container() {
    if is_match(&args.filter, &focused_window) {
      return focus_return_target(&focused_window, state, config);
    }
  }

  let return_target = focused_container.id();

  let existing_window = state
    .root_container
    .descendant_focus_order()
    .filter_map(|container| container.as_window_container().ok())
    .find(|window| is_match(&args.filter, window));

  if let Some(window) = existing_window {
    info!("Focusing existing window for `focus-or-launch`: {window}");
    let window =
      bring_to_workspace(window, args.workspace.as_ref(), state, config)?;

    let window = if window.state() == WindowState::Minimized {
      update_window_state(
        window.clone(),
        window.toggled_state(WindowState::Minimized, config),
        state,
        config,
      )?
    } else {
      window
    };

    focus_container(&window.into(), state, config)?;
    state.focus_or_launch_return = Some(return_target);
    return Ok(());
  }

  let now = Instant::now();
  state
    .pending_launches
    .retain(|launch| launch.expires_at > now);

  if state
    .pending_launches
    .iter()
    .any(|launch| launch.filter == args.filter)
  {
    info!("Skipping `focus-or-launch`: the app is still launching.");
    return Ok(());
  }

  // Switch to the target workspace first, so that the window appears there
  // if the app opens it on the focused workspace.
  // The name is compared first, since refocusing the focused workspace
  // can toggle away from it (`general.toggle_workspace_on_refocus`).
  if let Some(name) = &args.workspace {
    let focused_name = focused_container
      .workspace()
      .map(|workspace| workspace.config().name);

    if focused_name.as_ref() != Some(name) {
      focus_workspace(WorkspaceTarget::Name(name.clone()), state, config)?;
    }
  }

  shell_exec(&args.command.join(" "), args.hide_window, state)?;

  state.pending_launches.push(PendingLaunch {
    filter: args.filter.clone(),
    workspace: args.workspace.clone(),
    expires_at: now + LAUNCH_TIMEOUT,
  });
  state.focus_or_launch_return = Some(return_target);

  Ok(())
}

/// Places and focuses a newly managed window if it belongs to a pending
/// `focus-or-launch` launch.
///
/// The app may take a while to start, so the window is moved to the
/// launch's workspace even if focus moved elsewhere in the meantime.
pub fn claim_pending_launch(
  window: WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let now = Instant::now();
  state
    .pending_launches
    .retain(|launch| launch.expires_at > now);

  let Some(index) = state
    .pending_launches
    .iter()
    .position(|launch| is_match(&launch.filter, &window))
  else {
    return Ok(());
  };

  let launch = state.pending_launches.remove(index);
  info!("Placing window launched by `focus-or-launch`: {window}");

  let window =
    bring_to_workspace(window, launch.workspace.as_ref(), state, config)?;

  focus_container(&window.into(), state, config)
}

/// Moves the window to the named workspace if it's on another one.
///
/// Returns the window after the move.
fn bring_to_workspace(
  window: WindowContainer,
  workspace_name: Option<&String>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  let Some(name) = workspace_name else {
    return Ok(window);
  };

  let current_name =
    window.workspace().context("No workspace.")?.config().name;

  if current_name != *name {
    move_window_to_workspace(
      window.clone(),
      WorkspaceTarget::Name(name.clone()),
      state,
      config,
    )?;
  }

  Ok(window)
}

/// Returns focus to the container that was focused before the last
/// `focus-or-launch` jump.
///
/// Falls back to the most recently focused workspace if that container
/// no longer exists.
fn focus_return_target(
  current_window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let return_target = state
    .focus_or_launch_return
    .take()
    .and_then(|id: Uuid| state.container_by_id(id))
    .filter(|container| container.id() != current_window.id());

  match return_target {
    Some(container) => focus_container(&container, state, config),
    None if state.recent_workspace_name.is_some() => {
      focus_workspace(WorkspaceTarget::Recent, state, config)
    }
    None => Ok(()),
  }
}

/// Focuses a window or workspace, displaying its workspace first if it's
/// hidden.
fn focus_container(
  container: &Container,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let workspace = container.workspace().context("No workspace.")?;

  if !workspace.is_displayed() {
    focus_workspace(
      WorkspaceTarget::Name(workspace.config().name),
      state,
      config,
    )?;
  }

  set_focused_descendant(container, None);
  state.pending_sync.queue_focus_change().queue_cursor_jump();

  Ok(())
}

/// Whether the window matches the filter.
fn is_match(filter: &WindowFilter, window: &WindowContainer) -> bool {
  let properties = window.native_properties();

  #[cfg(target_os = "windows")]
  let class = Some(properties.class_name.as_str());
  #[cfg(not(target_os = "windows"))]
  let class = None;

  filter.is_match(&properties.process_name, class, &properties.title)
}
