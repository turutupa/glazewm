use tracing::info;
use wm_common::{ScratchpadWorkspaceSwitch, WindowState};

use crate::{
  commands::{
    container::move_container_within_tree, workspace::deactivate_workspace,
  },
  models::NonTilingWindow,
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Moves windows that follow workspace switches to the workspace their
/// monitor now displays.
///
/// Floating windows that are sticky, and shown scratchpads with
/// `on_workspace_switch: follow`, stay on screen when their monitor
/// switches to another workspace. They keep their position and don't
/// take focus from the workspace's windows. On an empty workspace, the
/// window that moved along is its only window, so it gets focus.
///
/// Called after each event and command, before the platform sync, so
/// that they are never hidden along with the workspace they were on.
///
/// Only the direct children of workspaces that aren't displayed are
/// looked at, since non-tiling windows are always direct children of
/// their workspace.
pub fn follow_workspace_switches(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let mut moves = Vec::new();

  for monitor in state.monitors() {
    let Some(target_workspace) = monitor.displayed_workspace() else {
      continue;
    };

    for workspace in monitor.workspaces() {
      if workspace.id() == target_workspace.id() {
        continue;
      }

      moves.extend(
        workspace
          .borrow_children()
          .iter()
          .filter_map(|child| child.as_non_tiling_window())
          .filter(|window| {
            follows_workspace_switches(window, state, config)
          })
          .map(|window| {
            (window.clone(), workspace.clone(), target_workspace.clone())
          }),
      );
    }
  }

  for (window, workspace, target_workspace) in moves {
    info!(
      "Moving window along to workspace {}: {}",
      target_workspace.config().name,
      window.as_window_container()?
    );

    move_container_within_tree(
      &window.clone().into(),
      &target_workspace.clone().into(),
      target_workspace.child_count(),
      state,
    )?;

    state
      .pending_sync
      .queue_container_to_redraw(window)
      .queue_workspace_to_reorder(target_workspace);

    // The workspace switch kept the previous workspace alive while the
    // window was still on it.
    if !workspace.config().keep_alive
      && !workspace.has_children()
      && !workspace.is_displayed()
    {
      deactivate_workspace(workspace, state)?;
    }
  }

  Ok(())
}

/// Whether the window follows workspace switches: it's floating, and
/// either sticky or a shown scratchpad with `on_workspace_switch:
/// follow`.
///
/// Scratchpads with `hide_on_focus_loss` never follow, even when sticky:
/// switching workspace moves focus away from them, so they're hidden
/// instead (by `hide_unfocused_scratchpads`). Moving one along first
/// would make it the focused window of an empty workspace, and keep it
/// shown.
fn follows_workspace_switches(
  window: &NonTilingWindow,
  state: &WmState,
  config: &UserConfig,
) -> bool {
  let is_sticky = window.is_sticky();
  let entry = state.scratchpads.by_window_id(window.id());

  // Most windows are neither, so this is all that's checked for them.
  if !is_sticky && entry.is_none() {
    return false;
  }

  let scratchpad = entry
    .and_then(|entry| entry.name.as_deref())
    .and_then(|name| config.scratchpad_config(name));

  let follows = match scratchpad {
    Some(scratchpad) => {
      !scratchpad.hide_on_focus_loss
        && (is_sticky
          || scratchpad.on_workspace_switch
            == ScratchpadWorkspaceSwitch::Follow)
    }
    None => is_sticky,
  };

  follows && matches!(window.state(), WindowState::Floating(_))
}
