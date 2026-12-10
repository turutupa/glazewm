//! System integration: colours, opening apps and hiding the panel.

use std::{os::windows::process::CommandExt, process::Command, thread};

use anyhow::bail;
use url::Url;
use windows::{
  core::{w, HSTRING},
  Foundation::TypedEventHandler,
  Win32::{
    Foundation::HWND,
    UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
  },
  UI::{
    Color,
    ViewManagement::{UIColorType, UISettings},
  },
};

use crate::ipc::SystemColors;

/// Process creation flag that keeps a console window from appearing.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Watches the system's light/dark setting and accent colour.
///
/// Keeps the `UISettings` object alive so its change event keeps
/// firing.
pub struct ColorWatcher {
  settings: UISettings,
}

impl ColorWatcher {
  /// Starts watching; `on_change` runs on a system thread.
  pub fn new(
    on_change: impl Fn(SystemColors) + Send + 'static,
  ) -> anyhow::Result<Self> {
    let settings = UISettings::new()?;

    settings.ColorValuesChanged(&TypedEventHandler::new(
      move |_, _| {
        if let Ok(colors) = UISettings::new().and_then(|s| read_colors(&s))
        {
          on_change(colors);
        }
        Ok(())
      },
    ))?;

    Ok(Self { settings })
  }

  /// Reads the current colours.
  pub fn current(&self) -> anyhow::Result<SystemColors> {
    Ok(read_colors(&self.settings)?)
  }
}

/// Reads the colours from `settings`.
fn read_colors(
  settings: &UISettings,
) -> windows::core::Result<SystemColors> {
  let background = settings.GetColorValue(UIColorType::Background)?;
  let accent = settings.GetColorValue(UIColorType::Accent)?;

  Ok(SystemColors {
    dark: is_dark(background),
    accent: hex(accent),
  })
}

/// Whether a background colour is dark.
fn is_dark(color: Color) -> bool {
  u16::from(color.R) + u16::from(color.G) + u16::from(color.B) < 384
}

/// Formats a colour as `#rrggbb`.
fn hex(color: Color) -> String {
  format!("#{:02x}{:02x}{:02x}", color.R, color.G, color.B)
}

/// Opens a URI through protocol activation.
pub fn open_uri(uri: &Url) -> anyhow::Result<()> {
  shell_open(uri.as_str())
}

/// Brings an app to the front (or starts it) by its AUMID.
pub fn activate_app(aumid: &str) -> anyhow::Result<()> {
  let valid = !aumid.is_empty()
    && !aumid
      .to_ascii_lowercase()
      .starts_with("windows.systemtoast.")
    && aumid
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || "._-!{}".contains(c));

  if !valid {
    bail!("App cannot be activated.");
  }

  shell_open(&format!("shell:AppsFolder\\{aumid}"))
}

/// Runs `ShellExecuteW` with the `open` verb.
fn shell_open(target: &str) -> anyhow::Result<()> {
  let target = HSTRING::from(target);

  // SAFETY: All string arguments are valid, NUL-terminated wide strings
  // that outlive the call.
  let result = unsafe {
    ShellExecuteW(
      Some(HWND::default()),
      w!("open"),
      &target,
      None,
      None,
      SW_SHOWNORMAL,
    )
  };

  // Values above 32 mean success.
  if result.0 as isize <= 32 {
    bail!("ShellExecute failed ({}).", result.0 as isize);
  }

  Ok(())
}

/// Hides the panel through the `GlazeWM` scratchpad command.
///
/// Calls `fallback` if the command cannot run or fails (e.g. `GlazeWM`
/// is not running), so the window can hide itself.
pub fn hide_via_glazewm(fallback: impl FnOnce() + Send + 'static) {
  let spawned = Command::new("glazewm")
    .args(["command", "toggle-scratchpad", "--name", "notifications"])
    .creation_flags(CREATE_NO_WINDOW)
    .spawn();

  match spawned {
    Ok(mut child) => {
      thread::spawn(move || match child.wait() {
        Ok(status) if status.success() => {}
        _ => fallback(),
      });
    }
    Err(err) => {
      tracing::info!("GlazeWM CLI unavailable ({err}); hiding window.");
      fallback();
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn colors() {
    let black = Color {
      A: 255,
      R: 0,
      G: 0,
      B: 0,
    };
    let white = Color {
      A: 255,
      R: 255,
      G: 255,
      B: 255,
    };
    assert!(is_dark(black));
    assert!(!is_dark(white));
    assert_eq!(
      hex(Color {
        A: 255,
        R: 1,
        G: 171,
        B: 255
      }),
      "#01abff"
    );
  }
}
