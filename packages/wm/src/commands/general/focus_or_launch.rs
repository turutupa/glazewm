use std::time::{Duration, Instant};

use anyhow::Context;
use tracing::info;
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
/// With `workspace` set, the command always goes to that workspace:
/// - A matching window on the workspace is focused.
/// - If a matching window exists only on other workspaces, the workspace
///   is focused and the window is left where it is.
/// - If no window matches, the app is launched and its window is placed on
///   the workspace once it appears.
///
/// Without `workspace`, an existing window is focused wherever it is.
pub fn focus_or_launch(
  args: &InvokeFocusOrLaunchCommand,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let matching_windows = state
    .root_container
    .descendant_focus_order()
    .filter_map(|container| container.as_window_container().ok())
    .filter(|window| is_match(&args.filter, window))
    .collect::<Vec<_>>();

  let existing_window = match &args.workspace {
    Some(name) => matching_windows.iter().find(|window| {
      window
        .workspace()
        .is_some_and(|workspace| workspace.config().name == *name)
    }),
    None => matching_windows.first(),
  };

  if let (Some(name), None, false) = (
    &args.workspace,
    existing_window,
    matching_windows.is_empty(),
  ) {
    info!(
      "`focus-or-launch` window is on another workspace; showing {name}."
    );
    return show_workspace(name, state, config);
  }

  if let Some(window) = existing_window.cloned() {
    info!("Focusing existing window for `focus-or-launch`: {window}");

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

    return focus_container(&window.into(), state, config);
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
  if let Some(name) = &args.workspace {
    show_workspace(name, state, config)?;
  }

  shell_exec(&args.command.join(" "), args.hide_window, state)?;

  state.pending_launches.push(PendingLaunch {
    filter: args.filter.clone(),
    workspace: args.workspace.clone(),
    expires_at: now + LAUNCH_TIMEOUT,
  });

  Ok(())
}

/// Focuses the named workspace unless it's already focused.
///
/// Refocusing the focused workspace is skipped, since it can toggle away
/// from it (`general.toggle_workspace_on_refocus`).
fn show_workspace(
  name: &str,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let focused_name = state
    .focused_container()
    .and_then(|container| container.workspace())
    .map(|workspace| workspace.config().name);

  if focused_name.as_deref() == Some(name) {
    return Ok(());
  }

  focus_workspace(WorkspaceTarget::Name(name.to_string()), state, config)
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
