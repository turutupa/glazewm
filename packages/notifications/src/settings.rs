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
#[allow(
  clippy::struct_excessive_bools,
  reason = "Independent on/off options, each saved as is."
)]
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
  /// App sections folded down to their header.
  pub collapsed: Vec<String>,
  /// Whether every conversation is shown expanded instead of as a
  /// one-line preview (narrow and short layouts).
  pub expand_all: bool,
  /// Whether opening notifications in their app dismisses them.
  pub clear_on_open: bool,
  /// Whether senders' pictures hosted by Slack are loaded (the only
  /// network request the viewer can make; off by default).
  pub slack_photos: bool,
  /// Whether a Slack conversation's notifications are dismissed once
  /// it has been open in the Slack window for a moment.
  pub clear_read_in_slack: bool,
  /// Whether Outlook mails are shown in full, with their whole
  /// conversation, read from classic Outlook (off by default).
  pub outlook_full_mail: bool,
  /// Whether the Today panel shows the day's meetings, read from the
  /// classic Outlook calendar (off by default).
  pub outlook_today: bool,
  /// Names the user goes by, highlighted when a message mentions them.
  pub my_names: Vec<String>,
}

impl Default for Settings {
  fn default() -> Self {
    Self {
      theme: "windows".to_string(),
      view: ViewMode::Grouped,
      pinned: Vec::new(),
      order: Vec::new(),
      collapsed: Vec::new(),
      expand_all: false,
      clear_on_open: true,
      slack_photos: false,
      clear_read_in_slack: true,
      outlook_full_mail: false,
      outlook_today: false,
      my_names: Vec::new(),
    }
  }
}

/// Most names kept in `my_names`, and longest name.
const MAX_NAMES: usize = 8;
const MAX_NAME_LEN: usize = 64;

/// Most sections kept in `order` or `pinned`, to bound the settings
/// file.
const MAX_ORDER: usize = 200;

/// Adds `section` to `list`, or removes it if present.
fn toggle(list: &mut Vec<String>, section: &str) {
  if let Some(index) = list.iter().position(|key| key == section) {
    list.remove(index);
  } else if !section.is_empty() {
    list.push(section.to_string());
    list.truncate(MAX_ORDER);
  }
}

impl Settings {
  /// Pins `section` to the top, or unpins it.
  pub fn toggle_pin(&mut self, section: &str) {
    toggle(&mut self.pinned, section);
  }

  /// Folds `section` down to its header, or unfolds it.
  pub fn toggle_collapsed(&mut self, section: &str) {
    toggle(&mut self.collapsed, section);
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

  /// Sets the user's names: trimmed, non-empty, without duplicates and
  /// bounded in count and length.
  pub fn set_my_names(&mut self, names: Vec<String>) {
    let mut next: Vec<String> = Vec::new();
    for name in names {
      let name = name.trim();
      let duplicate = next.iter().any(|n| n.eq_ignore_ascii_case(name));
      if !name.is_empty()
        && name.chars().count() <= MAX_NAME_LEN
        && !duplicate
      {
        next.push(name.to_string());
      }
    }
    next.truncate(MAX_NAMES);
    self.my_names = next;
  }
}

/// Returns the names to highlight by default from an account's display
/// name: the full name and the first name. A directory-style
/// `Last, First` name is turned around first.
#[must_use]
pub fn names_from_display(display: &str) -> Vec<String> {
  let display = display.trim();
  let full = match display.split_once(',') {
    Some((last, first)) if !first.trim().is_empty() => {
      format!("{} {}", first.trim(), last.trim())
    }
    _ => display.to_string(),
  };
  let full = full.split_whitespace().collect::<Vec<_>>().join(" ");

  let mut settings = Settings::default();
  let first = full.split(' ').next().unwrap_or_default().to_string();
  settings.set_my_names(vec![full, first]);
  settings.my_names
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
      collapsed: vec!["app:Contoso.App".to_string()],
      expand_all: true,
      clear_on_open: false,
      slack_photos: true,
      clear_read_in_slack: false,
      outlook_full_mail: true,
      outlook_today: true,
      my_names: vec!["Sam".to_string()],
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
  fn folds_and_unfolds_sections() {
    let mut settings = Settings::default();
    settings.toggle_collapsed("outlook");
    settings.toggle_collapsed("");
    assert_eq!(settings.collapsed, ["outlook"]);
    settings.toggle_collapsed("outlook");
    assert_eq!(settings.collapsed, Vec::<String>::new());
    assert_eq!(settings.pinned, Vec::<String>::new());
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
  fn cleans_my_names() {
    let mut settings = Settings::default();
    let mut names =
      vec![" Sam ".to_string(), String::new(), "sam".to_string()];
    names.push("x".repeat(MAX_NAME_LEN + 1));
    names.extend((0..20).map(|i| format!("Name {i}")));
    settings.set_my_names(names);
    assert_eq!(settings.my_names.len(), MAX_NAMES);
    assert_eq!(settings.my_names[0], "Sam");
    assert_eq!(settings.my_names[1], "Name 0");
  }

  #[test]
  fn default_names_from_display_names() {
    assert_eq!(
      names_from_display("Sam  Lee Ortiz"),
      ["Sam Lee Ortiz", "Sam"]
    );
    assert_eq!(
      names_from_display("Lee Ortiz, Sam"),
      ["Sam Lee Ortiz", "Sam"]
    );
    assert_eq!(names_from_display("Sam"), ["Sam"]);
    assert_eq!(names_from_display("  "), Vec::<String>::new());
  }

  #[test]
  fn rejects_bad_view() {
    assert!(Settings::from_toml("view = 'cards'").is_err());
  }
}
