use tracing::debug;
use wm_common::{try_warn, WindowRuleEvent};
use wm_platform::NativeWindow;

use crate::{
  commands::{
    scratchpad::{claim_launched_scratchpad, show_scratchpad},
    window::run_window_rules,
  },
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Handles a change of a window's title.
///
/// Updates the cached title, then claims the window for a launched
/// scratchpad or runs `title_change` window rules. Does nothing when the
/// title is the same as the cached one, since apps often re-send it.
pub fn handle_window_title_changed(
  native_window: &NativeWindow,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(native_window);

  if let Some(window) = found_window {
    let title = try_warn!(window.native().title());

    if window.native_properties_ref().title == title {
      return Ok(());
    }

    debug!("Window title changed: {window}");

    window.update_native_properties(|properties| {
      properties.title = title;
    });

    // A launched scratchpad's window might only match once its title is
    // set.
    if claim_launched_scratchpad(&window, state, config) {
      return show_scratchpad(window.id(), state, config);
    }

    // Run window rules for title change events.
    run_window_rules(
      window,
      &WindowRuleEvent::TitleChange,
      state,
      config,
    )?;
  }

  Ok(())
}
