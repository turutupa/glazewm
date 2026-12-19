use std::time::Instant;

use anyhow::{bail, Context};
use tokio::sync::mpsc::{self};
use tracing::warn;
use uuid::Uuid;
#[cfg(target_os = "windows")]
use wm_common::TitleBarVisibility;
use wm_common::{
  FloatingStateConfig, FullscreenStateConfig, InvokeCommand, WindowState,
  WmEvent,
};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
use wm_platform::{
  Dispatcher, LengthUnit, LengthValue, NativeWindow, PlatformEvent,
  RectDelta, WindowEvent,
};

use crate::{
  commands::{
    container::{
      focus_container_by_id, focus_in_direction, set_tiling_direction,
      set_tiling_layout, toggle_tiling_direction, toggle_tiling_layout,
    },
    general::{
      cycle_focus, disable_binding_mode, enable_binding_mode,
      focus_or_launch, platform_sync, reload_config, set_cursor_jump,
      set_focus_follows_cursor, shell_exec, toggle_pause,
    },
    monitor::focus_monitor,
    scratchpad::{
      cycle_scratchpad, dock_scratchpad, hide_unfocused_scratchpads,
      release_scratchpad, remember_scratchpad_placement,
      reorder_scratchpad, reset_scratchpad, resize_scratchpad,
      scratchpad_native_frame, send_to_scratchpad, toggle_scratchpad,
    },
    window::{
      end_invalid_zooms, end_zoom, follow_workspace_switches,
      ignore_window, is_sticky, move_window_in_direction,
      move_window_to_workspace, resize_window_by, resize_window_toward,
      set_sticky, set_window_position, set_window_size,
      update_window_state, zoom_window, WindowPositionTarget,
    },
    workspace::{
      focus_workspace, move_workspace_in_direction,
      update_workspace_config,
    },
  },
  drag_preview::tick_drag_preview,
  events::{
    handle_display_settings_changed, handle_mouse_move,
    handle_window_destroyed, handle_window_drag_cancelled,
    handle_window_focused, handle_window_hidden,
    handle_window_minimize_ended, handle_window_minimized,
    handle_window_moved_or_resized, handle_window_shown,
    handle_window_title_changed,
  },
  ipc_server::IpcServer,
  models::{Container, TilingWindow, WindowContainer, WorkspaceTarget},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub struct WindowManager {
  pub event_rx: mpsc::UnboundedReceiver<WmEvent>,
  pub exit_rx: mpsc::UnboundedReceiver<()>,
  pub state: WmState,
}

impl WindowManager {
  pub fn new(
    config: &mut UserConfig,
    dispatcher: Dispatcher,
  ) -> anyhow::Result<Self> {
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (exit_tx, exit_rx) = mpsc::unbounded_channel();

    let mut state = WmState::new(dispatcher, event_tx, exit_tx);
    state.populate(config)?;

    Ok(Self {
      event_rx,
      exit_rx,
      state,
    })
  }

  pub fn process_event(
    &mut self,
    event: PlatformEvent,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    let state = &mut self.state;

    match event {
      PlatformEvent::DisplaySettingsChanged => {
        handle_display_settings_changed(state, config)
      }
      PlatformEvent::Keybinding(keybinding_event) => {
        // Find the keybinding config that matches this keybinding.
        let commands = config
          .active_keybinding_configs(
            &self.state.binding_modes,
            self.state.is_paused,
          )
          .find(|kb_config| {
            kb_config.bindings.contains(&keybinding_event.0)
          })
          .map(|kb_config| kb_config.commands.clone());

        if let Some(commands) = commands {
          self.process_commands(&commands, None, config)?;
        }

        // Return early since we don't want to redraw twice.
        return Ok(());
      }
      PlatformEvent::Mouse(event) => {
        handle_mouse_move(&event, state, config)
      }
      PlatformEvent::Window(window_event) => match window_event {
        WindowEvent::Focused { window, .. } => {
          handle_window_focused(&window, state, config)
        }
        WindowEvent::Shown { window, .. } => {
          handle_window_shown(window, state, config)
        }
        WindowEvent::Hidden { window, .. } => {
          handle_window_hidden(&window, state, config)
        }
        WindowEvent::MovedOrResized {
          window,
          is_interactive_start,
          is_interactive_end,
          ..
        } => handle_window_moved_or_resized(
          &window,
          is_interactive_start,
          is_interactive_end,
          state,
          config,
        ),
        WindowEvent::Minimized { window, .. } => {
          handle_window_minimized(&window, state, config)
        }
        WindowEvent::MinimizeEnded { window, .. } => {
          handle_window_minimize_ended(&window, state, config)
        }
        WindowEvent::TitleChanged { window, .. } => {
          handle_window_title_changed(&window, state, config)
        }
        WindowEvent::Destroyed { window_id, .. } => {
          handle_window_destroyed(window_id, state)
        }
      },
    }?;

    if !state.is_paused {
      Self::run_hooks(state, config)?;
    }

    if !state.is_paused && state.pending_sync.has_changes() {
      platform_sync(state, config)?;
    }

    Ok(())
  }

  /// Runs the checks that react to any change of focus or of displayed
  /// workspaces, after each event and command.
  ///
  /// Windows that follow workspace switches are moved along first, so
  /// that they're never hidden along with the workspace they were on.
  ///
  /// The focus hooks are skipped when nothing they read changed since
  /// they last ran (see `WmState::focus_hooks_due`). Zooms are always
  /// checked, since a drag can start without any queued change; that's
  /// cheap, as only workspaces with a zoom are looked at.
  fn run_hooks(
    state: &mut WmState,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    if state.focus_hooks_due() {
      let result = Self::run_focus_hooks(state, config);

      // A failed run is retried after the next event.
      if result.is_err() {
        state.invalidate_focus_hook_inputs();
      }

      result?;
    }

    end_invalid_zooms(state, config);
    Ok(())
  }

  /// Runs the hooks that react to changes of focus or of displayed
  /// workspaces.
  fn run_focus_hooks(
    state: &mut WmState,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    follow_workspace_switches(state, config)?;
    hide_unfocused_scratchpads(state, config)
  }

  /// Gets the tiling window that the fullscreen commands zoom instead
  /// (`window_behavior.fullscreen_as_zoom`), if any.
  fn zoomable_window(
    window: &WindowContainer,
    config: &UserConfig,
  ) -> Option<TilingWindow> {
    config
      .value
      .window_behavior
      .fullscreen_as_zoom
      .then(|| window.as_tiling_window().cloned())
      .flatten()
  }

  /// Gets a window from the container tree by its ID.
  fn window_by_id(id: Uuid, state: &WmState) -> Option<WindowContainer> {
    state
      .container_by_id(id)
      .and_then(|container| container.as_window_container().ok())
  }

  /// Handles a drag that was cancelled (e.g. Esc during a grab-and-move
  /// drag), putting the window back where it was.
  pub fn process_window_drag_cancelled(
    &mut self,
    native_window: &NativeWindow,
    config: &UserConfig,
  ) -> anyhow::Result<()> {
    let state = &mut self.state;
    // The hooks don't run here, so they run after the next event instead.
    state.invalidate_focus_hook_inputs();
    handle_window_drag_cancelled(native_window, state, config)?;

    if !state.is_paused && state.pending_sync.has_changes() {
      platform_sync(state, config)?;
    }

    Ok(())
  }

  /// Re-evaluates the drag preview without cursor movement, so a pending
  /// target commits once its dwell passes while the cursor rests.
  pub fn process_drag_preview_tick(
    &mut self,
    config: &UserConfig,
  ) -> anyhow::Result<()> {
    let state = &mut self.state;

    if state.is_paused || state.drag_preview.is_none() {
      return Ok(());
    }

    // On error, the pending target is dropped (so the tick isn't
    // rescheduled), but any change made before the error still syncs.
    let cursor = state
      .dispatcher
      .cursor_position()
      .map_err(anyhow::Error::from);
    let result =
      tick_drag_preview(cursor, Instant::now(), state, &config.value.gaps);

    if state.pending_sync.has_changes() {
      // The hooks don't run here, so they run after the next event
      // instead.
      state.invalidate_focus_hook_inputs();
      platform_sync(state, config)?;
    }

    result
  }

  pub fn process_commands(
    &mut self,
    commands: &Vec<InvokeCommand>,
    subject_container_id: Option<Uuid>,
    config: &mut UserConfig,
  ) -> anyhow::Result<Uuid> {
    let state = &mut self.state;

    // Get the container to run WM commands with.
    let subject_container = match subject_container_id {
      Some(id) => state.container_by_id(id).with_context(|| {
        format!("No container found with the given ID '{id}'.")
      })?,
      None => state
        .focused_container()
        .context("No subject container for command.")?,
    };

    let new_subject_container_id = WindowManager::run_commands(
      commands,
      subject_container,
      state,
      config,
    )?;

    if state.is_paused {
      // The changes are synced below without the hooks seeing them.
      state.invalidate_focus_hook_inputs();
    } else {
      Self::run_hooks(state, config)?;
    }

    // Commands can change the scratchpads without anything to sync (e.g.
    // a remembered placement). Other changes are noted by the sync.
    let scratchpad_revision = state.scratchpads.revision();
    state.session.note_changes(false, scratchpad_revision);

    if state.pending_sync.has_changes() {
      platform_sync(state, config)?;
    }

    Ok(new_subject_container_id)
  }

  pub fn run_commands(
    commands: &Vec<InvokeCommand>,
    subject_container: Container,
    state: &mut WmState,
    config: &mut UserConfig,
  ) -> anyhow::Result<Uuid> {
    let mut current_subject_container = subject_container;

    for command in commands {
      WindowManager::run_command(
        command,
        current_subject_container.clone(),
        state,
        config,
      )?;

      // Update the subject container in case the container type changes.
      // For example, when going from a tiling to a floating window.
      current_subject_container =
        if current_subject_container.is_detached() {
          match state.container_by_id(current_subject_container.id()) {
            Some(container) => container,
            None => break,
          }
        } else {
          current_subject_container
        }
    }

    Ok(current_subject_container.id())
  }

  #[allow(clippy::too_many_lines)]
  pub fn run_command(
    command: &InvokeCommand,
    subject_container: Container,
    state: &mut WmState,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    // No-op if WM is currently paused.
    if state.is_paused && *command != InvokeCommand::WmTogglePause {
      return Ok(());
    }

    if subject_container.is_detached() {
      bail!("Cannot run command because subject container is detached.");
    }

    match &command {
      InvokeCommand::AdjustBorders(args) => {
        match subject_container.as_window_container() {
          Ok(window) => {
            let args = args.clone();
            let border_delta = RectDelta::new(
              args.left.unwrap_or(LengthValue::from_px(0)),
              args.top.unwrap_or(LengthValue::from_px(0)),
              args.right.unwrap_or(LengthValue::from_px(0)),
              args.bottom.unwrap_or(LengthValue::from_px(0)),
            );

            window.set_border_delta(border_delta);
            state.pending_sync.queue_container_to_redraw(window);

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::Close => {
        match subject_container.as_window_container() {
          Ok(window) => {
            // Window handle might no longer be valid here.
            if let Err(err) = window.native().close() {
              warn!("Failed to close window: {:?}", err);
            }

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::Focus(args) => {
        if let Some(direction) = &args.direction {
          focus_in_direction(&subject_container, direction, state)?;
        }

        if let Some(direction) = &args.workspace_in_direction {
          focus_workspace(
            WorkspaceTarget::Direction(direction.clone()),
            state,
            config,
          )?;
        }

        if let Some(container_id) = &args.container_id {
          focus_container_by_id(container_id, state)?;
        }

        if let Some(name) = &args.workspace {
          focus_workspace(
            WorkspaceTarget::Name(name.clone()),
            state,
            config,
          )?;
        }

        if let Some(monitor_index) = &args.monitor {
          focus_monitor(*monitor_index, state, config)?;
        }

        if args.next_active_workspace {
          focus_workspace(WorkspaceTarget::NextActive, state, config)?;
        }

        if args.prev_active_workspace {
          focus_workspace(WorkspaceTarget::PreviousActive, state, config)?;
        }

        if args.next_workspace {
          focus_workspace(WorkspaceTarget::Next, state, config)?;
        }

        if args.prev_workspace {
          focus_workspace(WorkspaceTarget::Previous, state, config)?;
        }

        if args.recent_workspace {
          focus_workspace(WorkspaceTarget::Recent, state, config)?;
        }

        if args.next_active_workspace_on_monitor {
          focus_workspace(
            WorkspaceTarget::NextActiveInMonitor,
            state,
            config,
          )?;
        }

        if args.prev_active_workspace_on_monitor {
          focus_workspace(
            WorkspaceTarget::PreviousActiveInMonitor,
            state,
            config,
          )?;
        }

        Ok(())
      }
      InvokeCommand::FocusOrLaunch(args) => {
        focus_or_launch(args, state, config)
      }
      InvokeCommand::Ignore => {
        match subject_container.as_window_container() {
          Ok(window) => ignore_window(window, state),
          _ => Ok(()),
        }
      }
      InvokeCommand::Move(args) => {
        match subject_container.as_window_container() {
          Ok(window) => {
            let window_id = window.id();
            let workspace_id =
              window.workspace().map(|workspace| workspace.id());

            if let Some(direction) = &args.direction {
              // A floating scratchpad is docked to an edge instead of
              // being nudged, since it's placed by its edge.
              let is_floating_scratchpad =
                state.scratchpads.by_window_id(window_id).is_some()
                  && matches!(window.state(), WindowState::Floating(_));

              if is_floating_scratchpad {
                dock_scratchpad(&window, direction, state, config)?;
              } else {
                move_window_in_direction(
                  window.clone(),
                  direction,
                  state,
                  config,
                )?;
              }
            }

            if let Some(direction) = &args.workspace_in_direction {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Direction(direction.clone()),
                state,
                config,
              )?;
            }

            if let Some(name) = &args.workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Name(name.clone()),
                state,
                config,
              )?;
            }

            if args.next_active_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::NextActive,
                state,
                config,
              )?;
            }

            if args.prev_active_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::PreviousActive,
                state,
                config,
              )?;
            }

            if args.next_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Next,
                state,
                config,
              )?;
            }

            if args.prev_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Previous,
                state,
                config,
              )?;
            }

            if args.recent_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Recent,
                state,
                config,
              )?;
            }

            if args.next_active_workspace_on_monitor {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::NextActiveInMonitor,
                state,
                config,
              )?;
            }

            if args.prev_active_workspace_on_monitor {
              move_window_to_workspace(
                window,
                WorkspaceTarget::PreviousActiveInMonitor,
                state,
                config,
              )?;
            }

            // Moving a window to another workspace puts it there for good:
            // a scratchpad becomes a normal window and a sticky window
            // stops following workspace switches. A move that didn't
            // change the workspace (e.g. to the one it's already on)
            // keeps both.
            if args.moves_to_workspace() {
              if let Some(window) = Self::window_by_id(window_id, state)
                .filter(|window| {
                  window.workspace().map(|workspace| workspace.id())
                    != workspace_id
                })
              {
                release_scratchpad(window_id, state, config);
                set_sticky(window, false, state, config)?;
              }
            }

            Ok(())
          }

          _ => Ok(()),
        }
      }
      InvokeCommand::MoveWorkspace { direction } => {
        let workspace =
          subject_container.workspace().context("No workspace.")?;

        move_workspace_in_direction(&workspace, direction, state, config)
      }
      InvokeCommand::Position(args) => {
        match subject_container.as_window_container() {
          Ok(window) => {
            let target = if args.centered {
              WindowPositionTarget::Centered
            } else {
              WindowPositionTarget::Coordinates(args.x_pos, args.y_pos)
            };

            set_window_position(window.clone(), &target, state)?;
            remember_scratchpad_placement(&window, state)
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::UpdateWorkspaceConfig {
        workspace,
        new_config,
      } => {
        let workspace = if let Some(workspace_name) = workspace {
          state
            .workspace_by_name(workspace_name)
            .context("Workspace doesn't exist.")?
        } else {
          subject_container.workspace().context("No workspace.")?
        };
        update_workspace_config(&workspace, state, config, new_config)
      }
      InvokeCommand::Resize(args) => {
        match subject_container.as_window_container() {
          // A floating scratchpad keeps its dock and remembers its size
          // there, like with `resize-scratchpad`.
          Ok(window) => resize_window_by(
            &window,
            args.width.clone(),
            args.height.clone(),
            state,
            config,
          ),
          _ => Ok(()),
        }
      }
      InvokeCommand::ResizeToward { direction, step } => {
        match subject_container.as_window_container() {
          Ok(window) => resize_window_toward(
            &window,
            direction,
            &step.clone().unwrap_or(LengthValue {
              amount: 0.02,
              unit: LengthUnit::Percentage,
            }),
            state,
            config,
          ),
          _ => Ok(()),
        }
      }
      InvokeCommand::SetFloating {
        centered,
        shown_on_top,
        x_pos,
        y_pos,
        width,
        height,
      } => match subject_container.as_window_container() {
        Ok(window) => {
          let floating_defaults =
            &config.value.window_behavior.state_defaults.floating;
          let centered = centered.unwrap_or(floating_defaults.centered);

          let window = update_window_state(
            window.clone(),
            WindowState::Floating(FloatingStateConfig {
              centered,
              shown_on_top: shown_on_top
                .unwrap_or(floating_defaults.shown_on_top),
            }),
            state,
            config,
          )?;

          // Allow size and position to be set if window has not previously
          // been manually placed.
          if !window.has_custom_floating_placement() {
            if width.is_some() || height.is_some() {
              set_window_size(
                window.clone(),
                width.clone(),
                height.clone(),
                state,
              )?;
            }

            if centered {
              set_window_position(
                window,
                &WindowPositionTarget::Centered,
                state,
              )?;
            } else if x_pos.is_some() || y_pos.is_some() {
              set_window_position(
                window,
                &WindowPositionTarget::Coordinates(*x_pos, *y_pos),
                state,
              )?;
            }
          }

          Ok(())
        }
        _ => Ok(()),
      },
      InvokeCommand::SetFullscreen {
        maximized,
        shown_on_top,
      } => match subject_container.as_window_container() {
        Ok(window) => {
          let fullscreen_defaults =
            &config.value.window_behavior.state_defaults.fullscreen;

          let maximized =
            maximized.unwrap_or(fullscreen_defaults.maximized);

          if let Some(window) = Self::zoomable_window(&window, config) {
            return zoom_window(&window, maximized, state);
          }

          update_window_state(
            window.clone(),
            WindowState::Fullscreen(FullscreenStateConfig {
              maximized,
              shown_on_top: shown_on_top
                .unwrap_or(fullscreen_defaults.shown_on_top),
            }),
            state,
            config,
          )?;

          Ok(())
        }
        _ => Ok(()),
      },
      InvokeCommand::SetMinimized => {
        match subject_container.as_window_container() {
          Ok(window) => {
            update_window_state(
              window.clone(),
              WindowState::Minimized,
              state,
              config,
            )?;

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::SetTiling => {
        match subject_container.as_window_container() {
          Ok(window) => {
            // A zoomed window goes back to its place in the layout.
            if let Some(workspace) = window
              .as_tiling_window()
              .filter(|window| window.is_zoomed())
              .and_then(CommonGetters::workspace)
            {
              end_zoom(&workspace, state);
            }

            update_window_state(
              window,
              WindowState::Tiling,
              state,
              config,
            )?;

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::SetTitleBarVisibility {
        // LINT: `visibility` is only used on Windows.
        #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
        visibility,
      } => match subject_container.as_window_container() {
        #[cfg(target_os = "windows")]
        Ok(window) => {
          _ = window.native().set_title_bar_visibility(
            *visibility == TitleBarVisibility::Shown,
          );
          Ok(())
        }
        _ => Ok(()),
      },
      // LINT: `args` is only used on Windows.
      #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
      InvokeCommand::SetTransparency(args) => {
        match subject_container.as_window_container() {
          #[cfg(target_os = "windows")]
          Ok(window) => {
            if let Some(opacity) = &args.opacity {
              _ = window.native().set_transparency(opacity);
            }

            if let Some(opacity_delta) = &args.opacity_delta {
              _ = window.native().adjust_transparency(opacity_delta);
            }

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::ShellExec {
        hide_window,
        command,
      } => shell_exec(&command.join(" "), *hide_window, state),
      InvokeCommand::Size(args) => {
        match subject_container.as_window_container() {
          Ok(window) => {
            set_window_size(
              window.clone(),
              args.width.clone(),
              args.height.clone(),
              state,
            )?;

            remember_scratchpad_placement(&window, state)
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::ToggleFloating {
        centered,
        shown_on_top,
      } => match subject_container.as_window_container() {
        Ok(window) => {
          let floating_defaults =
            &config.value.window_behavior.state_defaults.floating;

          let centered = centered.unwrap_or(floating_defaults.centered);
          let target_state = WindowState::Floating(FloatingStateConfig {
            centered,
            shown_on_top: shown_on_top
              .unwrap_or(floating_defaults.shown_on_top),
          });

          let window = update_window_state(
            window.clone(),
            window.toggled_state(target_state, config),
            state,
            config,
          )?;

          if !window.has_custom_floating_placement() && centered {
            set_window_position(
              window,
              &WindowPositionTarget::Centered,
              state,
            )?;
          }

          Ok(())
        }
        _ => Ok(()),
      },
      InvokeCommand::ToggleFullscreen {
        maximized,
        shown_on_top,
      } => match subject_container.as_window_container() {
        Ok(window) => {
          let fullscreen_defaults =
            &config.value.window_behavior.state_defaults.fullscreen;

          let maximized =
            maximized.unwrap_or(fullscreen_defaults.maximized);

          if let Some(window) = Self::zoomable_window(&window, config) {
            return if window.is_zoomed() {
              let workspace =
                window.workspace().context("No workspace.")?;
              end_zoom(&workspace, state);
              Ok(())
            } else {
              zoom_window(&window, maximized, state)
            };
          }

          let target_state =
            WindowState::Fullscreen(FullscreenStateConfig {
              maximized,
              shown_on_top: shown_on_top
                .unwrap_or(fullscreen_defaults.shown_on_top),
            });

          update_window_state(
            window.clone(),
            window.toggled_state(target_state, config),
            state,
            config,
          )?;

          Ok(())
        }
        _ => Ok(()),
      },
      InvokeCommand::ToggleScratchpad { name } => {
        toggle_scratchpad(name.as_deref(), state, config)
      }
      InvokeCommand::SendToScratchpad { name } => {
        match subject_container.as_window_container() {
          Ok(window) => {
            send_to_scratchpad(window, name.as_deref(), state, config)
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::CycleScratchpad(step) => {
        cycle_scratchpad(step.into(), state, config)
      }
      InvokeCommand::ReorderScratchpad(step) => {
        reorder_scratchpad(step.into(), state);
        Ok(())
      }
      InvokeCommand::ResetScratchpad { name } => reset_scratchpad(
        name.as_deref(),
        subject_container.as_window_container().ok(),
        state,
        config,
      ),
      InvokeCommand::ResizeScratchpad(args) => {
        if let Ok(window) = subject_container.as_window_container() {
          let actual_frame = scratchpad_native_frame(&window);

          resize_scratchpad(
            &window,
            args.into(),
            args.into(),
            &args.step_or_default(),
            actual_frame.as_ref(),
            state,
            config,
          )
        } else {
          tracing::info!(
            "Not resizing, focused container is not a scratchpad."
          );
          Ok(())
        }
      }
      InvokeCommand::SetSticky => {
        match subject_container.as_window_container() {
          Ok(window) => set_sticky(window, true, state, config),
          _ => Ok(()),
        }
      }
      InvokeCommand::UnsetSticky => {
        match subject_container.as_window_container() {
          Ok(window) => set_sticky(window, false, state, config),
          _ => Ok(()),
        }
      }
      InvokeCommand::ToggleSticky => {
        match subject_container.as_window_container() {
          Ok(window) => {
            let is_sticky = is_sticky(&window);
            set_sticky(window, !is_sticky, state, config)
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::ToggleMinimized => {
        match subject_container.as_window_container() {
          Ok(window) => {
            update_window_state(
              window.clone(),
              window.toggled_state(WindowState::Minimized, config),
              state,
              config,
            )?;

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::ToggleTiling => {
        match subject_container.as_window_container() {
          Ok(window) => {
            update_window_state(
              window.clone(),
              window.toggled_state(WindowState::Tiling, config),
              state,
              config,
            )?;

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::ToggleTilingDirection => {
        toggle_tiling_direction(subject_container, state, config)
      }
      InvokeCommand::SetTilingDirection { tiling_direction } => {
        set_tiling_direction(
          subject_container,
          state,
          config,
          tiling_direction,
        )
      }
      InvokeCommand::SetTilingLayout { layouts } => {
        set_tiling_layout(subject_container, state, layouts)
      }
      InvokeCommand::ToggleTilingLayout => {
        toggle_tiling_layout(subject_container, state)
      }
      InvokeCommand::WmCycleFocus {
        omit_floating,
        omit_fullscreen,
        omit_minimized,
        omit_tiling,
      } => cycle_focus(
        *omit_floating,
        *omit_fullscreen,
        *omit_minimized,
        *omit_tiling,
        state,
        config,
      ),
      InvokeCommand::WmDisableBindingMode { name } => {
        disable_binding_mode(name, state);
        Ok(())
      }
      InvokeCommand::WmEnableBindingMode { name } => {
        enable_binding_mode(name, state, config)
      }
      InvokeCommand::WmExit => state.emit_exit(),
      InvokeCommand::WmRedraw => {
        state
          .pending_sync
          .queue_container_to_redraw(state.root_container.clone());

        Ok(())
      }
      InvokeCommand::WmReloadConfig => reload_config(state, config),
      InvokeCommand::WmSetCursorJump { value } => {
        set_cursor_jump(*value, state, config);
        Ok(())
      }
      InvokeCommand::WmSetFocusFollowsCursor { value } => {
        set_focus_follows_cursor(*value, state, config);
        Ok(())
      }
      InvokeCommand::WmTogglePause => {
        toggle_pause(state);
        Ok(())
      }
    }
  }

  /// Runs cleanup tasks when the WM is exiting.
  pub(crate) fn cleanup(
    &mut self,
    config: &mut UserConfig,
    ipc_server: &mut IpcServer,
  ) {
    self.state.emit_event(WmEvent::ApplicationExiting);

    // Ensure that the WM is unpaused, otherwise, shutdown commands won't
    // get executed.
    self.state.is_paused = false;

    // Run user's shutdown commands.
    if let Err(err) = self.process_commands(
      &config.value.general.shutdown_commands.clone(),
      None,
      config,
    ) {
      tracing::warn!("Failed to run shutdown commands: {:?}", err);
    }

    // Save the session as it is now, before the windows are shown on
    // drop, and wait until it's written.
    self.state.save_session(true);
    self.state.session.finish();

    // Emit remaining WM events before exiting.
    while let Ok(wm_event) = self.event_rx.try_recv() {
      tracing::info!(
        "Emitting WM event before shutting down: {:?}",
        wm_event
      );

      if let Err(err) = ipc_server.process_event(wm_event) {
        tracing::warn!("{:?}", err);
      }
    }
  }
}
