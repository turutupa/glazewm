// The `windows` or `console` subsystem (default is `console`) determines
// whether a console window is spawned on launch, if not already ran
// through a console. The following prevents this additional console window
// in release mode.
#![cfg_attr(
  all(not(debug_assertions), target_os = "windows"),
  windows_subsystem = "windows"
)]
#![warn(clippy::all, clippy::pedantic)]
#![feature(iterator_try_collect)]

#[cfg(target_os = "macos")]
use std::io::IsTerminal;
use std::{env, path::PathBuf, process, time::Duration};

use anyhow::{Context, Error};
use tokio::{process::Command, signal};
use tracing::Level;
use tracing_subscriber::{
  fmt::{self, writer::MakeWriterExt},
  layer::SubscriberExt,
};
use wm_common::{
  AppCommand, GrabAndMoveModifier, InvokeCommand, Verbosity, WmEvent,
};
#[cfg(target_os = "macos")]
use wm_platform::DispatcherExtMacOs;
use wm_platform::{
  Dispatcher, DisplayListener, DragModifier, EventLoop,
  KeybindingListener, MouseDragEvent, MouseDragHook, MouseDragOptions,
  MouseEventKind, MouseListener, PlatformEvent, SingleInstance,
  WindowEvent, WindowEventNotification, WindowId, WindowListener,
};

use crate::{
  ipc_server::IpcServer, sys_tray::SystemTray, traits::WindowGetters,
  user_config::UserConfig, wm::WindowManager,
};

/// Maps the config-level grab-and-move modifier to its platform
/// representation.
fn drag_modifier(modifier: &GrabAndMoveModifier) -> DragModifier {
  match modifier {
    GrabAndMoveModifier::Alt => DragModifier::Alt,
    GrabAndMoveModifier::Win => DragModifier::Win,
  }
}

/// Builds the grab-and-move hook options from the user config. The hook
/// is disabled while the WM is paused.
fn mouse_drag_options(
  config: &UserConfig,
  is_paused: bool,
) -> MouseDragOptions {
  let grab_and_move = &config.value.general.grab_and_move;

  MouseDragOptions {
    enabled: grab_and_move.enabled && !is_paused,
    modifier: drag_modifier(&grab_and_move.modifier),
    resize_enabled: grab_and_move.resize,
  }
}

/// Installs, updates or removes the grab-and-move hook. Failures are
/// logged and leave the feature off, rather than stopping the WM.
fn sync_mouse_drag_hook(
  hook: &mut MouseDragHook,
  options: MouseDragOptions,
  reinstall: bool,
) {
  let result = if reinstall {
    hook.reinstall(options)
  } else {
    hook.configure(options)
  };

  if let Err(err) = result {
    tracing::warn!("Failed to set up grab-and-move: {err}");
  }
}

/// Sleeps until the given deadline, or forever if there is none.
async fn sleep_until_deadline(deadline: Option<std::time::Instant>) {
  match deadline {
    Some(deadline) => {
      tokio::time::sleep_until(tokio::time::Instant::from_std(deadline))
        .await;
    }
    None => std::future::pending().await,
  }
}

/// Gets the IDs of all windows managed by the WM.
fn managed_window_ids(wm: &WindowManager) -> Vec<WindowId> {
  wm.state
    .windows()
    .iter()
    .map(|window| window.native().id())
    .collect()
}

/// Gets whether a WM event can come with a change to the set of managed
/// windows, so the grab-and-move hook's copy of it must be refreshed.
///
/// Besides managing and unmanaging, scratchpads are detached from the
/// tree while hidden and reattached when shown, without either event;
/// both come with a focus change (a shown scratchpad is focused, and
/// hiding a focused one focuses another window). Config reloads and
/// pausing can enable the hook, which then needs the current set.
///
/// The match is exhaustive on purpose, so new events must be classified.
fn can_change_managed_windows(event: &WmEvent) -> bool {
  match event {
    WmEvent::WindowManaged { .. }
    | WmEvent::WindowUnmanaged { .. }
    | WmEvent::FocusChanged { .. }
    | WmEvent::UserConfigChanged { .. }
    | WmEvent::PauseChanged { .. } => true,
    WmEvent::ApplicationExiting
    | WmEvent::CursorSettingsChanged { .. }
    | WmEvent::BindingModesChanged { .. }
    | WmEvent::FocusedContainerMoved { .. }
    | WmEvent::MonitorAdded { .. }
    | WmEvent::MonitorRemoved { .. }
    | WmEvent::MonitorUpdated { .. }
    | WmEvent::TilingDirectionChanged { .. }
    | WmEvent::TilingLayoutChanged { .. }
    | WmEvent::WorkspaceActivated { .. }
    | WmEvent::WorkspaceDeactivated { .. }
    | WmEvent::WorkspaceUpdated { .. } => false,
  }
}

/// Handles a grab-and-move drag lifecycle event by feeding it through
/// the same path as a native interactive move/resize, so `active_drag`
/// and tiling reflow behave identically to a title-bar or border drag.
fn process_mouse_drag_event(
  wm: &mut WindowManager,
  config: &mut UserConfig,
  event: MouseDragEvent,
) -> anyhow::Result<()> {
  tracing::debug!("Received mouse drag event: {:?}", event);

  let (window_id, is_start, is_cancelled) = match event {
    MouseDragEvent::Started { window_id } => (window_id, true, false),
    MouseDragEvent::Ended {
      window_id,
      is_cancelled,
    } => (window_id, false, is_cancelled),
  };

  // The hook only starts drags on managed windows, but the window can
  // be unmanaged by the time the event is processed.
  let native_window = wm
    .state
    .windows()
    .iter()
    .find(|window| window.native().id() == window_id)
    .map(|window| window.native().clone());

  // A cancelled drag restores the window only with `drag_preview`
  // enabled; otherwise it ends like any other drag, as it always has.
  match native_window {
    Some(native_window)
      if is_cancelled && config.value.general.drag_preview =>
    {
      wm.process_window_drag_cancelled(&native_window, config)
    }
    Some(native_window) => wm.process_event(
      PlatformEvent::Window(WindowEvent::MovedOrResized {
        window: native_window,
        is_interactive_start: is_start,
        is_interactive_end: !is_start,
        notification: WindowEventNotification(None),
      }),
      config,
    ),
    None => Ok(()),
  }
}

mod animations;
mod commands;
mod cursor;
mod drag_preview;
mod events;
mod ipc_server;
mod models;
mod pending_sync;
mod scratchpads;
mod session;
mod sys_tray;
mod traits;
mod user_config;
mod wm;
mod wm_state;

#[cfg(test)]
mod test_utils;

/// Main entry point for the application.
///
/// Conditionally starts the WM or runs a CLI command based on the given
/// subcommand.
fn main() -> anyhow::Result<()> {
  let args = std::env::args().collect::<Vec<_>>();
  let app_command = AppCommand::parse_with_default(&args);

  if let AppCommand::Start {
    config_path,
    verbosity,
  } = app_command
  {
    let rt = tokio::runtime::Runtime::new()?;
    let (event_loop, dispatcher) = EventLoop::new()?;

    let task_handle = std::thread::spawn(move || {
      rt.block_on(async {
        let start_res =
          start_wm(config_path, verbosity, &dispatcher).await;

        if let Err(err) = &start_res {
          // If unable to start the WM, the error is fatal and a message
          // dialog is shown.
          tracing::error!("{:?}", err);
          dispatcher.show_error_dialog("Fatal error", &err.to_string());
        }

        if let Err(err) = dispatcher.stop_event_loop() {
          // Forcefully exit the process to ensure the event loop is
          // stopped.
          tracing::error!("Failed to stop event loop gracefully: {}", err);
          process::exit(1);
        }

        start_res
      })
    });

    // Run event loop (blocks until shutdown). This must be on the main
    // thread for macOS compatibility.
    event_loop.run()?;

    // Wait for clean exit of the WM.
    task_handle.join().unwrap()
  } else {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(wm_cli::start(args))
  }
}

#[allow(clippy::too_many_lines)]
async fn start_wm(
  config_path: Option<PathBuf>,
  verbosity: Verbosity,
  dispatcher: &Dispatcher,
) -> anyhow::Result<()> {
  setup_logging(&verbosity)?;

  // Ensure that only one instance of the WM is running.
  let _single_instance = SingleInstance::new()?;

  #[cfg(target_os = "macos")]
  {
    if !dispatcher.has_ax_permission(true) {
      anyhow::bail!(
        "Accessibility permissions are not granted. In System Preferences, \
         go to Privacy & Security > Accessibility and enable GlazeWM."
      );
    }
  }

  // Parse and validate user config.
  let mut config = UserConfig::new(config_path)?;

  // Add application icon to system tray.
  let mut tray = SystemTray::new(&config.path, dispatcher.clone())?;

  let mut wm = WindowManager::new(&mut config, dispatcher.clone())?;

  let mut ipc_server = IpcServer::start().await?;

  // On Windows, start watcher process for restoring hidden windows on
  // crash. macOS' hidden windows are always accessible.
  #[cfg(target_os = "windows")]
  if let Err(err) = start_watcher_process() {
    tracing::warn!(
      "Failed to start watcher process: {err}{}",
      cfg!(debug_assertions)
        .then_some(".\n Run `cargo build -p wm-watcher` to build it.")
        .unwrap_or_default()
    );
  }

  // On macOS, update the current process' PATH variable so that
  // `shell-exec` can resolve programs defined in the shell's PATH. Skip if
  // running via a terminal.
  #[cfg(target_os = "macos")]
  if !std::io::stdin().is_terminal() {
    update_path_env();
  }

  // Start listening for platform events after populating initial state.
  let mut window_listener = WindowListener::new(dispatcher)?;
  let mut display_listener = DisplayListener::new(dispatcher)?;
  let mut mouse_listener = MouseListener::new(
    if config.value.general.focus_follows_cursor {
      &[MouseEventKind::Move, MouseEventKind::LeftButtonUp]
    } else {
      &[MouseEventKind::LeftButtonUp]
    },
    dispatcher,
  )?;
  let mut keybinding_listener = KeybindingListener::new(
    &config
      .active_keybinding_configs(&[], false)
      .flat_map(|kb| kb.bindings)
      .collect::<Vec<_>>(),
    dispatcher,
  )?;

  // The grab-and-move hook is only installed while the feature is on;
  // failing to install it is not fatal.
  let mut mouse_drag_hook = MouseDragHook::new(dispatcher);
  mouse_drag_hook.update_managed_windows(&managed_window_ids(&wm));
  sync_mouse_drag_hook(
    &mut mouse_drag_hook,
    mouse_drag_options(&config, wm.state.is_paused),
    false,
  );

  // Run user's startup commands.
  if let Err(err) = wm.process_commands(
    &config.value.general.startup_commands.clone(),
    None,
    &mut config,
  ) {
    tracing::error!("{:?}", err);
    dispatcher.show_error_dialog("Non-fatal error", &err.to_string());
  }

  // Create an interval for periodically cleaning up invalid windows.
  let mut cleanup_interval = tokio::time::interval(Duration::from_secs(5));
  cleanup_interval
    .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

  loop {
    // Wakes the loop when a pending drag preview target's dwell passes,
    // so it commits even while the cursor rests.
    let drag_preview_deadline = wm.state.drag_preview_deadline();

    // Wakes the loop when a debounced session save is due.
    let session_save_deadline = wm.state.session.deadline();

    let res = tokio::select! {
      _ = signal::ctrl_c() => {
        tracing::info!("Received SIGINT signal.");
        break;
      },
      Some(()) = wm.exit_rx.recv() => {
        tracing::info!("Exiting through WM command.");
        break;
      },
      Some(()) = tray.exit_rx.recv() => {
        tracing::info!("Exiting through system tray.");
        break;
      },
      Some(event) = mouse_listener.next_event() => {
        tracing::debug!("Received mouse event: {:?}", event);
        wm.process_event(PlatformEvent::Mouse(event), &mut config)
      },
      Some(event) = mouse_drag_hook.next_event() => {
        process_mouse_drag_event(&mut wm, &mut config, event)
      },
      Some(event) = window_listener.next_event() => {
        // Handle queued drag events first: a drag's `Started` is sent
        // before its first move, but `select!` may pick the move's
        // window event first, which would then not count as a drag.
        while let Some(drag_event) = mouse_drag_hook.try_next_event() {
          if let Err(err) =
            process_mouse_drag_event(&mut wm, &mut config, drag_event)
          {
            tracing::error!("{:?}", err);
          }
        }

        tracing::debug!("Received window event: {:?}", event);
        wm.process_event(PlatformEvent::Window(event), &mut config)
      },
      Some(()) = display_listener.next_event() => {
        tracing::debug!("Received display settings changed event.");
        wm.process_event(PlatformEvent::DisplaySettingsChanged, &mut config)
      },
      Some(event) = keybinding_listener.next_event() => {
        tracing::debug!("Received keyboard event: {:?}", event);
        wm.process_event(PlatformEvent::Keybinding(event), &mut config)
      }
      () = sleep_until_deadline(drag_preview_deadline),
        if drag_preview_deadline.is_some() =>
      {
        wm.process_drag_preview_tick(&config)
      },
      () = sleep_until_deadline(session_save_deadline),
        if session_save_deadline.is_some() =>
      {
        wm.state.save_session_if_due();
        Ok(())
      },
      _ = cleanup_interval.tick() => {
        if wm.state.is_paused {
          Ok(())
        } else {
          wm.state.cleanup_invalid_windows()
        }
      },
      Some((
        message,
        response_tx,
        disconnection_tx
      )) = ipc_server.message_rx.recv() => {
        tracing::info!("Received IPC message: {:?}", message);

        if let Err(err) = ipc_server.process_message(
          message,
          &response_tx,
          &disconnection_tx,
          &mut wm,
          &mut config,
        ) {
          tracing::error!("{:?}", err);
        }

        Ok(())
      },
      Some(wm_event) = wm.event_rx.recv() => {
        tracing::debug!("Received WM event: {:?}", wm_event);

        // Keep the grab-and-move hook's set of managed windows fresh,
        // only on events that can change it and only while the feature
        // is on (enabling it refreshes the set first, below). The update
        // is diff-checked internally.
        if mouse_drag_hook.is_enabled()
          && can_change_managed_windows(&wm_event)
        {
          mouse_drag_hook.update_managed_windows(&managed_window_ids(&wm));
        }

        // Disable mouse listener when the WM is paused.
        if let WmEvent::PauseChanged { is_paused } = wm_event {
          let _ = mouse_listener.enable(!is_paused);
        }

        // Update keybinding and mouse listeners on config changes.
        if matches!(
          wm_event,
          WmEvent::UserConfigChanged { .. }
            | WmEvent::BindingModesChanged { .. }
            | WmEvent::PauseChanged { .. }
            | WmEvent::CursorSettingsChanged { .. }
        ) {
          keybinding_listener.update(
            &config
              .active_keybinding_configs(&wm.state.binding_modes, false)
              .flat_map(|kb| kb.bindings)
              .collect::<Vec<_>>(),
          );

          mouse_listener.set_enabled_events(
            if wm.state.cursor.focus_follows_cursor(&config) {
              &[MouseEventKind::Move, MouseEventKind::LeftButtonUp]
            } else {
              &[MouseEventKind::LeftButtonUp]
            },
          )?;

          // Install or remove the grab-and-move hook. A config reload
          // installs a fresh one, which also recovers a hook that
          // Windows removed for being too slow.
          let drag_options =
            mouse_drag_options(&config, wm.state.is_paused);

          // The set isn't kept current while the feature is off.
          if drag_options.enabled && !mouse_drag_hook.is_enabled() {
            mouse_drag_hook
              .update_managed_windows(&managed_window_ids(&wm));
          }

          sync_mouse_drag_hook(
            &mut mouse_drag_hook,
            drag_options,
            matches!(wm_event, WmEvent::UserConfigChanged { .. }),
          );
        }

        if let Err(err) = ipc_server.process_event(wm_event) {
          tracing::error!("{:?}", err);
        }

        Ok(())
      },
      Some(()) = tray.config_reload_rx.recv() => {
        wm.process_commands(
          &vec![InvokeCommand::WmReloadConfig],
          None,
          &mut config,
        ).map(|_| ())
      },
    };

    if let Err(err) = res {
      tracing::error!("{:?}", err);
      dispatcher.show_error_dialog("Non-fatal error", &err.to_string());
    }
  }

  tracing::info!("Window manager shutting down.");
  wm.cleanup(&mut config, &mut ipc_server);

  Ok(())
}

/// Initialize logging with the specified verbosity level.
///
/// Error logs are saved to `~/.glzr/glazewm/errors.log`.
fn setup_logging(verbosity: &Verbosity) -> anyhow::Result<()> {
  let error_log_dir = home::home_dir()
    .context("Unable to get home directory.")?
    .join(".glzr/glazewm/");

  let error_writer =
    tracing_appender::rolling::never(error_log_dir, "errors.log");

  let subscriber = tracing_subscriber::registry()
    .with(
      // Output to stdout with specified verbosity level.
      fmt::Layer::new()
        .with_writer(std::io::stdout.with_max_level(verbosity.level())),
    )
    .with(
      // Output to error log file.
      fmt::Layer::new()
        .with_writer(error_writer.with_max_level(Level::ERROR)),
    );

  tracing::subscriber::set_global_default(subscriber)?;

  tracing::info!(
    "Starting WM with log level {:?}.",
    verbosity.level().to_string()
  );

  Ok(())
}

/// Launches watcher binary (Windows-only). This is a separate process that
/// is responsible for restoring hidden windows in case the main WM process
/// crashes.
///
/// This assumes the watcher binary exists in the same directory as the
/// WM binary.
#[allow(unused)]
fn start_watcher_process() -> anyhow::Result<tokio::process::Child, Error>
{
  let watcher_path = env::current_exe()?
    .parent()
    .context("Failed to resolve path to the watcher process.")?
    .join("glazewm-watcher");

  Command::new(&watcher_path)
    .spawn()
    .context("Failed to start watcher process.")
}

/// Updates the current process' PATH by querying the login shell.
///
/// Apps launched outside a terminal (Spotlight, Finder, login items)
/// inherit a PATH that only contains `/usr/bin:/bin:/usr/sbin:/sbin`. This
/// causes `shell-exec` to fail for binaries that aren't in the system
/// PATH.
#[cfg(target_os = "macos")]
fn update_path_env() {
  let shell =
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());

  // Use `-l` and `-i` (login + interactive) so that both profile and rc
  // files are sourced.
  let path_var = match std::process::Command::new(&shell)
    .args(["-lic", "printf '%s' \"$PATH\""])
    .output()
  {
    Ok(output) if output.status.success() => {
      String::from_utf8(output.stdout)
        .ok()
        .filter(|path| !path.is_empty())
    }
    _ => None,
  };

  if let Some(path) = path_var {
    std::env::set_var("PATH", path);
  } else {
    tracing::warn!(
      "Failed to query login shell for PATH. Keeping existing PATH."
    );
  }
}

#[cfg(test)]
mod tests {
  use wm_common::WmEvent;

  use super::can_change_managed_windows;

  #[test]
  fn managed_windows_refresh_only_on_relevant_events() {
    assert!(can_change_managed_windows(&WmEvent::PauseChanged {
      is_paused: false
    }));
    assert!(can_change_managed_windows(&WmEvent::WindowUnmanaged {
      unmanaged_id: uuid::Uuid::nil(),
      unmanaged_handle: 1,
    }));

    assert!(!can_change_managed_windows(&WmEvent::ApplicationExiting));
    assert!(!can_change_managed_windows(
      &WmEvent::CursorSettingsChanged {
        focus_follows_cursor: true,
        cursor_jump_enabled: false,
      }
    ));
  }
}
