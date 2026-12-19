//! Built-in and user themes.
//!
//! Built-in themes live in the page's CSS. User themes are files in
//! `~/.glzr/glazewm/notifications/themes/`, either CSS declarations
//! (`--bg: #101010;`) or TOML (`bg = "#101010"`), and are turned into
//! CSS custom properties.

use std::path::Path;

use anyhow::{bail, Context};
use serde::Serialize;

/// A theme the user can pick.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ThemeInfo {
  /// ID stored in settings.
  pub id: String,
  /// Name shown in the picker.
  pub name: String,
}

/// Built-in themes as `(id, name)`.
pub const BUILT_IN: [(&str, &str); 6] = [
  ("windows", "Windows"),
  ("gruvbox", "Gruvbox dark"),
  ("mocha", "Catppuccin Mocha"),
  ("nord", "Nord"),
  ("tokyo", "Tokyo Night"),
  ("sol-light", "Solarized light"),
];

/// Prefix of user theme IDs.
pub const USER_PREFIX: &str = "user:";

/// A user theme, parsed and validated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserTheme {
  /// Theme info (`user:<file stem>`).
  pub info: ThemeInfo,
  /// Custom properties as `(name without --, value)`.
  pub vars: Vec<(String, String)>,
}

impl UserTheme {
  /// Returns the CSS rule applying this theme.
  #[must_use]
  pub fn to_css(&self) -> String {
    let body =
      self
        .vars
        .iter()
        .fold(String::new(), |mut body, (name, value)| {
          body.push_str("--");
          body.push_str(name);
          body.push(':');
          body.push_str(value);
          body.push(';');
          body
        });

    format!(":root[data-theme=\"user\"]{{{body}}}")
  }
}

/// Lists the built-in themes followed by the given user themes.
#[must_use]
pub fn all_themes(user: &[UserTheme]) -> Vec<ThemeInfo> {
  BUILT_IN
    .iter()
    .map(|(id, name)| ThemeInfo {
      id: (*id).to_string(),
      name: (*name).to_string(),
    })
    .chain(user.iter().map(|theme| theme.info.clone()))
    .collect()
}

/// Resolves a theme given by ID or by name (case-insensitive, e.g. from
/// `--theme`) to its ID.
#[must_use]
pub fn resolve(wanted: &str, themes: &[ThemeInfo]) -> Option<String> {
  let wanted = wanted.trim();

  themes
    .iter()
    .find(|theme| {
      theme.id.eq_ignore_ascii_case(wanted)
        || theme.name.eq_ignore_ascii_case(wanted)
        || theme
          .id
          .strip_prefix(USER_PREFIX)
          .is_some_and(|stem| stem.eq_ignore_ascii_case(wanted))
    })
    .map(|theme| theme.id.clone())
}

/// Loads every valid user theme from `dir`, sorted by name.
///
/// Invalid files are skipped with a warning.
#[must_use]
pub fn load_user_themes(dir: &Path) -> Vec<UserTheme> {
  let Ok(entries) = std::fs::read_dir(dir) else {
    return Vec::new();
  };

  let mut themes: Vec<UserTheme> = entries
    .filter_map(Result::ok)
    .map(|entry| entry.path())
    .filter_map(|path| match load_user_theme(&path) {
      Ok(theme) => theme,
      Err(err) => {
        tracing::warn!("Skipping theme {}: {err:#}", path.display());
        None
      }
    })
    .collect();

  themes.sort_by(|a, b| a.info.name.cmp(&b.info.name));
  themes
}

/// Loads one user theme file; returns `None` for non-theme files.
fn load_user_theme(path: &Path) -> anyhow::Result<Option<UserTheme>> {
  let extension = path
    .extension()
    .and_then(|ext| ext.to_str())
    .map(str::to_ascii_lowercase);

  let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
    return Ok(None);
  };

  let text = || {
    std::fs::read_to_string(path)
      .with_context(|| format!("Cannot read {}.", path.display()))
  };

  let vars = match extension.as_deref() {
    Some("css") => parse_css_vars(&text()?)?,
    Some("toml") => parse_toml_vars(&text()?)?,
    _ => return Ok(None),
  };

  Ok(Some(UserTheme {
    info: ThemeInfo {
      id: format!("{USER_PREFIX}{stem}"),
      name: stem.to_string(),
    },
    vars,
  }))
}

/// Parses CSS custom property declarations (`--name: value;`).
///
/// Only declarations are allowed: no selectors, blocks, at-rules or
/// `url(…)`.
pub fn parse_css_vars(
  text: &str,
) -> anyhow::Result<Vec<(String, String)>> {
  let text = strip_css_comments(text);

  text
    .split(';')
    .map(str::trim)
    .filter(|decl| !decl.is_empty())
    .map(|decl| {
      let (name, value) = decl.split_once(':').with_context(|| {
        format!("Expected `--name: value` in `{decl}`.")
      })?;

      let name = name.trim().strip_prefix("--").with_context(|| {
        format!("`{}` is not a custom property.", name.trim())
      })?;

      validate_var(name, value.trim())
    })
    .collect()
}

/// Parses a TOML theme: top-level `name = "value"` string pairs.
pub fn parse_toml_vars(
  text: &str,
) -> anyhow::Result<Vec<(String, String)>> {
  let table: toml::Table =
    toml::from_str(text).context("Invalid TOML.")?;

  table
    .into_iter()
    .map(|(name, value)| match value {
      toml::Value::String(value) => {
        validate_var(name.trim_start_matches("--"), value.trim())
      }
      _ => bail!("`{name}` must be a string."),
    })
    .collect()
}

/// Checks a custom property name and value are safe to put in a style
/// rule.
fn validate_var(
  name: &str,
  value: &str,
) -> anyhow::Result<(String, String)> {
  let name_ok = !name.is_empty()
    && name
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');

  if !name_ok {
    bail!("Invalid property name `{name}`.");
  }

  let lower = value.to_ascii_lowercase();
  let value_ok = !value.is_empty()
    && !value.chars().any(|c| {
      matches!(c, ';' | '{' | '}' | '<' | '>' | '"' | '\'' | '\\' | '@')
    })
    && !lower.contains("url(")
    && !lower.contains("image-set(")
    && !lower.contains("expression(");

  if !value_ok {
    bail!("Invalid value for `--{name}`.");
  }

  Ok((name.to_string(), value.to_string()))
}

/// Removes `/* … */` comments.
fn strip_css_comments(text: &str) -> String {
  let mut out = String::with_capacity(text.len());
  let mut rest = text;

  while let Some(start) = rest.find("/*") {
    out.push_str(&rest[..start]);
    rest = match rest[start + 2..].find("*/") {
      Some(end) => &rest[start + 2 + end + 2..],
      None => "",
    };
  }

  out.push_str(rest);
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn parses_css_declarations() {
    let vars = parse_css_vars(
      "/* mine */\n--bg: #101010;\n  --ac: rgb(1 2 3) ;\n--sb:#333",
    )
    .expect("valid");
    assert_eq!(
      vars,
      [
        ("bg".to_string(), "#101010".to_string()),
        ("ac".to_string(), "rgb(1 2 3)".to_string()),
        ("sb".to_string(), "#333".to_string()),
      ]
    );
  }

  #[test]
  fn rejects_unsafe_css() {
    assert!(parse_css_vars("body { color: red }").is_err());
    assert!(
      parse_css_vars("--bg: url(https://example.com/x.png)").is_err()
    );
    assert!(parse_css_vars("color: red").is_err());
    assert!(parse_css_vars("--bg: red</style>").is_err());
    assert!(parse_css_vars("@import 'x';").is_err());
  }

  #[test]
  fn parses_toml_theme() {
    let mut vars = parse_toml_vars("bg = \"#000\"\n\"--tx\" = \"#fff\"")
      .expect("valid");
    vars.sort();
    assert_eq!(
      vars,
      [
        ("bg".to_string(), "#000".to_string()),
        ("tx".to_string(), "#fff".to_string()),
      ]
    );
    assert!(parse_toml_vars("bg = 1").is_err());
    assert!(parse_toml_vars("bg = \"x;y\"").is_err());
  }

  #[test]
  fn css_rule_is_scoped_to_user_theme() {
    let theme = UserTheme {
      info: ThemeInfo {
        id: "user:mine".to_string(),
        name: "mine".to_string(),
      },
      vars: vec![("bg".to_string(), "#000".to_string())],
    };
    assert_eq!(theme.to_css(), ":root[data-theme=\"user\"]{--bg:#000;}");
  }

  #[test]
  fn resolves_by_id_name_or_stem() {
    let user = UserTheme {
      info: ThemeInfo {
        id: "user:Mine".to_string(),
        name: "Mine".to_string(),
      },
      vars: Vec::new(),
    };
    let themes = all_themes(&[user]);
    assert_eq!(resolve("nord", &themes).as_deref(), Some("nord"));
    assert_eq!(resolve("Tokyo Night", &themes).as_deref(), Some("tokyo"));
    assert_eq!(resolve("mine", &themes).as_deref(), Some("user:Mine"));
    assert_eq!(resolve("unknown", &themes), None);
  }
}
