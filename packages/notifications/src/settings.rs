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
  /// App sections pinned to the top.
  pub pinned: Vec<String>,
  /// App sections in the order the user dragged them into, top first.
  /// Sections not listed follow, newest first.
  pub order: Vec<String>,
  /// Whether every conversation is shown expanded instead of as a
  /// one-line preview (narrow and short layouts).
  pub expand_all: bool,
  /// Whether opening notifications in their app dismisses them.
  pub clear_on_open: bool,
}

impl Default for Settings {
  fn default() -> Self {
    Self {
      theme: "windows".to_string(),
      view: ViewMode::Grouped,
      pinned: Vec::new(),
      order: Vec::new(),
      expand_all: false,
      clear_on_open: true,
    }
  }
}

/// Most sections kept in `order` or `pinned`, to bound the settings
/// file.
const MAX_ORDER: usize = 200;

impl Settings {
  /// Pins `section` to the top, or unpins it.
  pub fn toggle_pin(&mut self, section: &str) {
    if let Some(index) = self.pinned.iter().position(|key| key == section)
    {
      self.pinned.remove(index);
    } else {
      self.pinned.push(section.to_string());
      self.pinned.truncate(MAX_ORDER);
    }
  }

  /// Sets the order from a drag: the given sections first, in that
  /// order, then previously placed sections not given.
  pub fn set_order(&mut self, order: Vec<String>) {
    let mut next: Vec<String> = Vec::new();
    for key in order.into_iter().chain(self.order.drain(..)) {
      if !key.is_empty() && !next.contains(&key) {
        next.push(key);
      }
    }
    next.truncate(MAX_ORDER);
    self.order = next;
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
      pinned: vec!["outlook".to_string()],
      order: vec!["slack".to_string()],
      expand_all: true,
      clear_on_open: false,
    };
    let text = toml::to_string(&settings).expect("encode");
    assert_eq!(Settings::from_toml(&text).expect("decode"), settings);
  }

  #[test]
  fn pins_and_unpins() {
    let mut settings = Settings::default();
    settings.toggle_pin("slack");
    settings.toggle_pin("outlook");
    assert_eq!(settings.pinned, ["slack", "outlook"]);
    settings.toggle_pin("slack");
    assert_eq!(settings.pinned, ["outlook"]);
    assert!(settings.order.is_empty(), "pins leave the drag order alone");
  }

  #[test]
  fn drag_order_keeps_other_placed_sections() {
    let mut settings = Settings {
      order: vec!["a".into(), "b".into(), "c".into()],
      ..Settings::default()
    };
    settings.set_order(vec![
      "c".into(),
      "x".into(),
      "a".into(),
      "c".into(),
    ]);
    assert_eq!(settings.order, ["c", "x", "a", "b"]);
  }

  #[test]
  fn rejects_bad_view() {
    assert!(Settings::from_toml("view = 'cards'").is_err());
  }
}
