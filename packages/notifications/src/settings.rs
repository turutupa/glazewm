//! Settings stored in `~/.glzr/glazewm/notifications/settings.toml`.
//!
//! This is the only file the viewer writes.

use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

/// How notifications are listed.
#[derive(
  Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum ViewMode {
  /// Grouped by conversation, sender or app.
  #[default]
  Grouped,
  /// One flat list, newest first.
  Timeline,
}

/// Persisted user settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
  /// Theme ID (built-in ID or `user:<file stem>`).
  pub theme: String,
  /// Grouped or timeline view.
  pub view: ViewMode,
}

impl Default for Settings {
  fn default() -> Self {
    Self {
      theme: "windows".to_string(),
      view: ViewMode::Grouped,
    }
  }
}

/// Returns the viewer's directory, `~/.glzr/glazewm/notifications`.
pub fn app_dir() -> anyhow::Result<PathBuf> {
  let home = home::home_dir().context("No home directory.")?;
  Ok(home.join(".glzr").join("glazewm").join("notifications"))
}

impl Settings {
  /// Parses settings from TOML; unknown keys are ignored.
  pub fn from_toml(text: &str) -> anyhow::Result<Self> {
    toml::from_str(text).context("Invalid settings file.")
  }

  /// Loads settings from `path`, or defaults if the file is missing or
  /// invalid.
  #[must_use]
  pub fn load(path: &Path) -> Self {
    match std::fs::read_to_string(path) {
      Ok(text) => Self::from_toml(&text).unwrap_or_else(|err| {
        tracing::warn!("Using default settings: {err:#}");
        Self::default()
      }),
      Err(_) => Self::default(),
    }
  }

  /// Writes settings to `path`, creating its directory.
  pub fn save(&self, path: &Path) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
      std::fs::create_dir_all(dir)
        .with_context(|| format!("Cannot create {}.", dir.display()))?;
    }

    let text = toml::to_string(self).context("Cannot encode settings.")?;
    std::fs::write(path, text)
      .with_context(|| format!("Cannot write {}.", path.display()))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn defaults_to_grouped_windows_theme() {
    let settings = Settings::from_toml("").expect("empty is valid");
    assert_eq!(settings, Settings::default());
    assert_eq!(settings.view, ViewMode::Grouped);
    assert_eq!(settings.theme, "windows");
  }

  #[test]
  fn round_trips() {
    let settings = Settings {
      theme: "nord".to_string(),
      view: ViewMode::Timeline,
    };
    let text = toml::to_string(&settings).expect("encode");
    assert_eq!(Settings::from_toml(&text).expect("decode"), settings);
  }

  #[test]
  fn rejects_bad_view() {
    assert!(Settings::from_toml("view = 'cards'").is_err());
  }
}
