use tracing::info;
use wm_common::{OnOffToggle, WmEvent};

use crate::{user_config::UserConfig, wm_state::WmState};

/// Turns focus following the cursor on or off until the config is
/// reloaded (`wm-set-focus-follows-cursor`).
pub fn set_focus_follows_cursor(
  value: OnOffToggle,
  state: &mut WmState,
  config: &UserConfig,
) {
  let enabled = value.apply(state.cursor.focus_follows_cursor(config));
  info!("Setting focus follows cursor to {enabled}.");

  state.cursor.set_focus_follows_cursor(enabled);
  emit_cursor_settings(state, config);
}

/// Turns cursor jumps on or off until the config is reloaded
/// (`wm-set-cursor-jump`).
pub fn set_cursor_jump(
  value: OnOffToggle,
  state: &mut WmState,
  config: &UserConfig,
) {
  let enabled = value.apply(state.cursor.cursor_jump_enabled(config));
  info!("Setting cursor jump to {enabled}.");

  state.cursor.set_cursor_jump(enabled);
  emit_cursor_settings(state, config);
}

/// Emits the cursor settings in effect, so that the mouse listener and
/// IPC subscribers (e.g. a status bar) pick them up.
pub fn emit_cursor_settings(state: &WmState, config: &UserConfig) {
  state.emit_event(WmEvent::CursorSettingsChanged {
    focus_follows_cursor: state.cursor.focus_follows_cursor(config),
    cursor_jump_enabled: state.cursor.cursor_jump_enabled(config),
  });
}

#[cfg(test)]
mod tests {
  use clap::Parser;
  use wm_common::{
    CursorJumpConfig, CursorJumpKind, InvokeCommand, OnOffToggle,
  };

  /// Parses a command as written in the config or the CLI.
  fn parse(command: &str) -> Result<InvokeCommand, clap::Error> {
    InvokeCommand::try_parse_from(
      std::iter::once("").chain(command.split_whitespace()),
    )
  }

  #[test]
  fn parses_cursor_setting_commands() {
    assert!(matches!(
      parse("wm-set-focus-follows-cursor toggle"),
      Ok(InvokeCommand::WmSetFocusFollowsCursor {
        value: OnOffToggle::Toggle
      })
    ));
    assert!(matches!(
      parse("wm-set-cursor-jump off"),
      Ok(InvokeCommand::WmSetCursorJump {
        value: OnOffToggle::Off
      })
    ));
    assert!(parse("wm-set-cursor-jump").is_err());
    assert!(parse("wm-set-cursor-jump maybe").is_err());
  }

  #[test]
  fn applies_on_off_and_toggle() {
    for current in [false, true] {
      assert!(OnOffToggle::On.apply(current));
      assert!(!OnOffToggle::Off.apply(current));
      assert_eq!(OnOffToggle::Toggle.apply(current), !current);
    }
  }

  #[test]
  fn parses_cursor_jump_options_from_yaml() {
    let config: CursorJumpConfig = serde_yaml::from_str(
      "enabled: true\ntrigger: 'window_focus'\non_workspace_focus: false\nremember_position: true",
    )
    .expect("valid cursor_jump config");

    assert!(config.enabled);
    assert!(config.remember_position);
    assert!(config.jumps_on(CursorJumpKind::Window));
    assert!(!config.jumps_on(CursorJumpKind::Workspace));
    assert!(config.jumps_on(CursorJumpKind::Monitor));

    // Existing configs keep working.
    let config: CursorJumpConfig =
      serde_yaml::from_str("enabled: true\ntrigger: 'monitor_focus'")
        .expect("valid cursor_jump config");
    assert!(!config.jumps_on(CursorJumpKind::Window));
    assert!(config.jumps_on(CursorJumpKind::Monitor));
  }
}
