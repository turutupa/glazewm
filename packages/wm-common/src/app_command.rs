use std::{iter, path::PathBuf};

use clap::{error::KindFormatter, Args, Parser, ValueEnum};
use serde::{Deserialize, Deserializer, Serialize};
use tracing::Level;
use uuid::Uuid;
use wm_platform::{Delta, Direction, LengthValue, OpacityValue};

use crate::TilingDirection;

const VERSION: &str = env!("VERSION_NUMBER");

#[derive(Clone, Debug, Parser)]
#[clap(name = "glazewm", author, version = VERSION, about, long_about = None)]
pub enum AppCommand {
  /// Starts the window manager.
  Start {
    /// Custom path to user config file.
    ///
    /// The default path is `%userprofile%/.glzr/glazewm/config.yaml`
    #[clap(short = 'c', long = "config", value_hint = clap::ValueHint::FilePath)]
    config_path: Option<PathBuf>,

    #[clap(flatten)]
    verbosity: Verbosity,
  },

  /// Retrieves and outputs a specific part of the window manager's state.
  ///
  /// Requires an already running instance of the window manager.
  #[clap(alias = "q")]
  Query {
    #[clap(subcommand)]
    command: QueryCommand,
  },

  /// Invokes a window manager command.
  ///
  /// Requires an already running instance of the window manager.
  #[clap(alias = "c")]
  Command {
    #[clap(long = "id")]
    subject_container_id: Option<Uuid>,

    #[clap(subcommand)]
    command: InvokeCommand,
  },

  /// Subscribes to one or more WM events (e.g. `window_close`), and
  /// continuously outputs the incoming events.
  ///
  /// Requires an already running instance of the window manager.
  Sub {
    /// WM event(s) to subscribe to.
    #[clap(short = 'e', long, value_enum, num_args = 1..)]
    events: Vec<SubscribableEvent>,
  },

  /// Unsubscribes from a prior event subscription.
  ///
  /// Requires an already running instance of the window manager.
  Unsub {
    /// Subscription ID to unsubscribe from.
    #[clap(long = "id")]
    subscription_id: Uuid,
  },
}

impl AppCommand {
  /// Parses `AppCommand` from command line arguments.
  ///
  /// Defaults to `AppCommand::Start` if no arguments are provided.
  #[must_use]
  pub fn parse_with_default(args: &Vec<String>) -> Self {
    if args.len() == 1 {
      AppCommand::Start {
        config_path: None,
        verbosity: Verbosity {
          verbose: false,
          quiet: false,
        },
      }
    } else {
      AppCommand::parse_from(args)
    }
  }
}

/// Verbosity flags to be used with `#[command(flatten)]`.
#[derive(Args, Clone, Debug)]
#[clap(about = None, long_about = None)]
pub struct Verbosity {
  /// Enables verbose logging.
  #[clap(short = 'v', long, action)]
  verbose: bool,

  /// Disables logging.
  #[clap(short = 'q', long, action, conflicts_with = "verbose")]
  quiet: bool,
}

impl Verbosity {
  /// Gets the log level based on the verbosity flags.
  #[must_use]
  pub fn level(&self) -> Level {
    match (self.verbose, self.quiet) {
      (true, _) => Level::DEBUG,
      (_, true) => Level::ERROR,
      _ => Level::INFO,
    }
  }
}

#[derive(Clone, Debug, Parser)]
pub enum QueryCommand {
  /// Outputs metadata about the application (e.g. version number).
  AppMetadata,
  /// Outputs the active binding modes.
  BindingModes,
  /// Outputs the focused container (either a window or an empty
  /// workspace).
  Focused,
  /// Outputs the tiling direction of the focused container.
  TilingDirection,
  /// Outputs all monitors.
  Monitors,
  /// Outputs all windows.
  Windows,
  /// Outputs all active workspaces.
  Workspaces,
  /// Outputs whether the window manager is paused.
  Paused,
}

#[derive(Clone, Debug, PartialEq, ValueEnum)]
#[clap(rename_all = "snake_case")]
pub enum SubscribableEvent {
  All,
  ApplicationExiting,
  BindingModesChanged,
  FocusChanged,
  FocusedContainerMoved,
  MonitorAdded,
  MonitorUpdated,
  MonitorRemoved,
  TilingDirectionChanged,
  UserConfigChanged,
  WindowManaged,
  WindowUnmanaged,
  WorkspaceActivated,
  WorkspaceDeactivated,
  WorkspaceUpdated,
  PauseChanged,
}

#[derive(Clone, Debug, Parser, PartialEq, Serialize)]
pub enum InvokeCommand {
  AdjustBorders(InvokeAdjustBordersCommand),
  Close,
  Focus(InvokeFocusCommand),
  /// Focuses a window matching the given filter, or runs the launch
  /// command if no such window exists.
  FocusOrLaunch(InvokeFocusOrLaunchCommand),
  Ignore,
  Move(InvokeMoveCommand),
  MoveWorkspace {
    #[clap(long)]
    direction: Direction,
  },
  Position(InvokePositionCommand),
  Resize(InvokeResizeCommand),
  UpdateWorkspaceConfig {
    #[clap(long, allow_hyphen_values = true)]
    workspace: Option<String>,
    #[clap(flatten)]
    new_config: InvokeUpdateWorkspaceConfig,
  },
  SetFloating {
    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    shown_on_top: Option<bool>,

    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    centered: Option<bool>,

    #[clap(long, allow_hyphen_values = true)]
    x_pos: Option<i32>,

    #[clap(long, allow_hyphen_values = true)]
    y_pos: Option<i32>,

    #[clap(long, allow_hyphen_values = true)]
    width: Option<LengthValue>,

    #[clap(long, allow_hyphen_values = true)]
    height: Option<LengthValue>,
  },
  SetFullscreen {
    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    shown_on_top: Option<bool>,

    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    maximized: Option<bool>,
  },
  SetMinimized,
  SetTiling,
  SetTitleBarVisibility {
    #[clap(required = true, value_enum)]
    visibility: TitleBarVisibility,
  },
  SetTransparency(SetTransparencyCommand),
  ShellExec {
    #[clap(long, action)]
    hide_window: bool,

    #[clap(required = true, trailing_var_arg = true)]
    command: Vec<String>,
  },
  // Reuse `InvokeResizeCommand` struct.
  Size(InvokeResizeCommand),
  ToggleFloating {
    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    shown_on_top: Option<bool>,

    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    centered: Option<bool>,
  },
  ToggleFullscreen {
    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    shown_on_top: Option<bool>,

    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    maximized: Option<bool>,
  },
  ToggleMinimized,
  ToggleTiling,
  ToggleTilingDirection,
  SetTilingDirection {
    #[clap(required = true)]
    tiling_direction: TilingDirection,
  },
  WmCycleFocus {
    #[clap(long, default_value_t = false)]
    omit_floating: bool,

    #[clap(long, default_value_t = false)]
    omit_fullscreen: bool,

    #[clap(long, default_value_t = true)]
    omit_minimized: bool,

    #[clap(long, default_value_t = false)]
    omit_tiling: bool,
  },
  WmDisableBindingMode {
    #[clap(long)]
    name: String,
  },
  WmEnableBindingMode {
    #[clap(long)]
    name: String,
  },
  WmExit,
  WmRedraw,
  WmReloadConfig,
  WmTogglePause,
}

impl<'de> Deserialize<'de> for InvokeCommand {
  fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
  where
    D: Deserializer<'de>,
  {
    // Clap expects an array of string slices where the first argument is
    // the binary name/path. When deserializing commands from the user
    // config, we therefore have to prepend an additional empty argument.
    let unparsed = String::deserialize(deserializer)?;
    let unparsed_split = iter::once("").chain(unparsed.split_whitespace());

    InvokeCommand::try_parse_from(unparsed_split).map_err(|err| {
      // Format the error message and remove the "error: " prefix.
      let err_msg = err.apply::<KindFormatter>().to_string();
      serde::de::Error::custom(err_msg.trim_start_matches("error: "))
    })
  }
}

#[derive(Clone, Debug, PartialEq, Serialize, ValueEnum)]
#[clap(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum TitleBarVisibility {
  Shown,
  Hidden,
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
#[group(required = true, multiple = true)]
pub struct InvokeAdjustBordersCommand {
  #[clap(long, allow_hyphen_values = true)]
  pub top: Option<LengthValue>,

  #[clap(long, allow_hyphen_values = true)]
  pub right: Option<LengthValue>,

  #[clap(long, allow_hyphen_values = true)]
  pub bottom: Option<LengthValue>,

  #[clap(long, allow_hyphen_values = true)]
  pub left: Option<LengthValue>,
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
#[group(required = true, multiple = false)]
#[allow(clippy::struct_excessive_bools)]
pub struct InvokeFocusCommand {
  #[clap(long)]
  pub direction: Option<Direction>,

  #[clap(long)]
  pub container_id: Option<Uuid>,

  #[clap(long)]
  pub workspace_in_direction: Option<Direction>,

  #[clap(long)]
  pub workspace: Option<String>,

  #[clap(long)]
  pub monitor: Option<usize>,

  #[clap(long)]
  pub next_active_workspace: bool,

  #[clap(long)]
  pub prev_active_workspace: bool,

  #[clap(long)]
  pub next_workspace: bool,

  #[clap(long)]
  pub prev_workspace: bool,

  #[clap(long)]
  pub next_active_workspace_on_monitor: bool,

  #[clap(long)]
  pub prev_active_workspace_on_monitor: bool,

  #[clap(long)]
  pub recent_workspace: bool,
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
pub struct InvokeFocusOrLaunchCommand {
  #[clap(flatten)]
  pub filter: WindowFilter,

  /// Workspace the command always goes to. A matching window there is
  /// focused, and a launched window is placed there.
  #[clap(long)]
  pub workspace: Option<String>,

  /// Whether to hide the console window of the launch command.
  #[clap(long, action)]
  pub hide_window: bool,

  /// Command to run when no matching window exists.
  #[clap(required = true, trailing_var_arg = true)]
  pub command: Vec<String>,
}

/// Filter that selects windows by process name, class and title.
///
/// All given fields must match.
#[derive(Args, Clone, Debug, Default, PartialEq, Serialize)]
#[group(required = true, multiple = true)]
pub struct WindowFilter {
  /// Process name, compared case-insensitively, without the `.exe`
  /// extension and ignoring spaces, dashes and underscores (e.g.
  /// `spotify`, or `hermes-agent` for `Hermes Agent`).
  #[clap(long)]
  pub process: Option<String>,

  /// Regex matched against the window class.
  #[clap(long, value_parser = parse_regex)]
  pub class: Option<String>,

  /// Regex matched against the window title.
  #[clap(long, value_parser = parse_regex)]
  pub title: Option<String>,
}

impl WindowFilter {
  /// Whether a window with the given properties matches the filter.
  ///
  /// # Platform-specific
  ///
  /// - **macOS**: Windows have no class, so pass `None` for `class`; a
  ///   filter with a class never matches.
  #[must_use]
  pub fn is_match(
    &self,
    process: &str,
    class: Option<&str>,
    title: &str,
  ) -> bool {
    let is_process_match = self.process.as_ref().is_none_or(|expected| {
      normalize_process(expected) == normalize_process(process)
    });

    let is_class_match = self.class.as_ref().is_none_or(|pattern| {
      class.is_some_and(|class| is_regex_match(pattern, class))
    });

    let is_title_match = self
      .title
      .as_ref()
      .is_none_or(|pattern| is_regex_match(pattern, title));

    is_process_match && is_class_match && is_title_match
  }
}

/// Normalizes a process name for comparison.
///
/// Config commands are split on whitespace, so a name with spaces (e.g.
/// `Hermes Agent`) can only be written with the spaces left out or
/// replaced (e.g. `hermes-agent`).
fn normalize_process(process: &str) -> String {
  strip_exe(process)
    .chars()
    .filter(|c| !matches!(c, ' ' | '-' | '_'))
    .flat_map(char::to_lowercase)
    .collect()
}

/// Removes a trailing `.exe` extension (any case) from a process name.
fn strip_exe(process: &str) -> &str {
  let len = process.len();

  if len >= 4
    && process.is_char_boundary(len - 4)
    && process[len - 4..].eq_ignore_ascii_case(".exe")
  {
    &process[..len - 4]
  } else {
    process
  }
}

/// Whether `value` matches the regex `pattern`.
///
/// Patterns are validated when parsed, so an invalid one never matches.
fn is_regex_match(pattern: &str, value: &str) -> bool {
  regex::Regex::new(pattern).is_ok_and(|re| re.is_match(value))
}

/// Validates a regex argument.
fn parse_regex(value: &str) -> Result<String, String> {
  regex::Regex::new(value)
    .map(|_| value.to_string())
    .map_err(|err| err.to_string())
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
#[group(required = true, multiple = false)]
#[allow(clippy::struct_excessive_bools)]
pub struct InvokeMoveCommand {
  /// Direction to move the window.
  #[clap(long)]
  pub direction: Option<Direction>,

  /// Move window to workspace in specified direction.
  #[clap(long)]
  pub workspace_in_direction: Option<Direction>,

  /// Name of workspace to move the window.
  #[clap(long)]
  pub workspace: Option<String>,

  #[clap(long)]
  pub next_active_workspace: bool,

  #[clap(long)]
  pub prev_active_workspace: bool,

  #[clap(long)]
  pub next_workspace: bool,

  #[clap(long)]
  pub prev_workspace: bool,

  #[clap(long)]
  pub next_active_workspace_on_monitor: bool,

  #[clap(long)]
  pub prev_active_workspace_on_monitor: bool,

  #[clap(long)]
  pub recent_workspace: bool,
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
#[group(required = true, multiple = true)]
pub struct InvokeResizeCommand {
  #[clap(long, allow_hyphen_values = true)]
  pub width: Option<LengthValue>,

  #[clap(long, allow_hyphen_values = true)]
  pub height: Option<LengthValue>,
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
#[group(required = true, multiple = true)]
pub struct SetTransparencyCommand {
  #[clap(long)]
  pub opacity: Option<OpacityValue>,

  #[clap(long, allow_hyphen_values = true)]
  pub opacity_delta: Option<Delta<OpacityValue>>,
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
#[group(required = true, multiple = true)]
pub struct InvokePositionCommand {
  #[clap(long, action)]
  pub centered: bool,

  #[clap(long, allow_hyphen_values = true)]
  pub x_pos: Option<i32>,

  #[clap(long, allow_hyphen_values = true)]
  pub y_pos: Option<i32>,
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
#[group(required = true, multiple = true)]
pub struct InvokeUpdateWorkspaceConfig {
  #[clap(long, allow_hyphen_values = true)]
  pub name: Option<String>,

  #[clap(long, allow_hyphen_values = true)]
  pub display_name: Option<String>,

  #[clap(long)]
  pub bind_to_monitor: Option<u32>,

  #[clap(long)]
  pub keep_alive: Option<bool>,
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Parses a command the same way as the user config does.
  fn parse(command: &str) -> Result<InvokeCommand, clap::Error> {
    InvokeCommand::try_parse_from(
      iter::once("").chain(command.split_whitespace()),
    )
  }

  #[test]
  fn parses_focus_or_launch() {
    let command = parse(
      "focus-or-launch --process spotify --workspace p spotify --minimized",
    )
    .expect("Command should parse.");

    assert_eq!(
      command,
      InvokeCommand::FocusOrLaunch(InvokeFocusOrLaunchCommand {
        filter: WindowFilter {
          process: Some("spotify".to_string()),
          ..WindowFilter::default()
        },
        workspace: Some("p".to_string()),
        hide_window: false,
        command: vec!["spotify".to_string(), "--minimized".to_string()],
      })
    );
  }

  #[test]
  fn focus_or_launch_requires_filter_and_command() {
    assert!(parse("focus-or-launch spotify").is_err());
    assert!(parse("focus-or-launch --process spotify").is_err());
    assert!(parse("focus-or-launch --title ( spotify").is_err());
  }

  #[test]
  fn filter_matches_process_without_case_or_extension() {
    let filter = WindowFilter {
      process: Some("Spotify.exe".to_string()),
      ..WindowFilter::default()
    };

    assert!(filter.is_match("spotify", None, "Spotify Premium"));
    assert!(filter.is_match("SPOTIFY.EXE", None, ""));
    assert!(!filter.is_match("spotifyd", None, ""));
  }

  #[test]
  fn filter_matches_process_names_with_spaces() {
    let filter = WindowFilter {
      process: Some("hermes-agent".to_string()),
      ..WindowFilter::default()
    };

    assert!(filter.is_match("Hermes Agent", None, ""));
    assert!(filter.is_match("HermesAgent.exe", None, ""));
    assert!(!filter.is_match("Hermes", None, ""));
  }

  #[test]
  fn filter_requires_every_field() {
    let filter = WindowFilter {
      process: Some("chrome".to_string()),
      class: Some("^Chrome_WidgetWin_1$".to_string()),
      title: Some("Gmail".to_string()),
    };

    assert!(filter.is_match(
      "chrome",
      Some("Chrome_WidgetWin_1"),
      "Inbox - Gmail"
    ));
    assert!(!filter.is_match(
      "chrome",
      Some("Chrome_WidgetWin_1"),
      "Docs"
    ));
    assert!(!filter.is_match("chrome", None, "Inbox - Gmail"));
    assert!(!filter.is_match(
      "msedge",
      Some("Chrome_WidgetWin_1"),
      "Gmail"
    ));
  }

  #[test]
  fn strip_exe_handles_short_and_multibyte_names() {
    assert_eq!(strip_exe("a.EXE"), "a");
    assert_eq!(strip_exe("exe"), "exe");
    assert_eq!(strip_exe("ééé"), "ééé");
  }
}
