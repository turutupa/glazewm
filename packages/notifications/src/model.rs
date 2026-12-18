use serde::Serialize;

/// A notification as read from the notification source.
///
/// Holds only what the viewer shows; it is kept in memory and never
/// written to disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RawNotification {
  /// Identifier assigned by the notification platform.
  pub id: u32,

  /// App user model ID of the app that raised the notification.
  pub aumid: String,

  /// Display name of the app that raised the notification.
  pub app_name: String,

  /// Text elements of the toast's generic binding, in order.
  pub texts: Vec<String>,

  /// The toast's `launch` argument, when the source exposes it.
  pub launch: Option<String>,

  /// Source of the toast's app logo override (usually the sender's
  /// picture): an `https:` URL or a local file path.
  pub image: Option<String>,

  /// The toast's header title (a conversation name, for chat apps).
  pub header: Option<String>,

  /// Creation time as milliseconds since the Unix epoch.
  pub created_ms: i64,
}

/// 100 ns ticks between 1601-01-01 and the Unix epoch.
const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;

/// Converts a Windows `DateTime` (100 ns ticks since 1601-01-01 UTC) to
/// milliseconds since the Unix epoch.
#[must_use]
pub fn ticks_to_unix_ms(ticks: i64) -> i64 {
  (ticks - UNIX_EPOCH_TICKS) / 10_000
}

/// Returns a readable app name from an AUMID, for apps whose display
/// name cannot be read.
///
/// Uses the part after `!` for packaged apps, else the last dotted part
/// that is not a number or `exe`.
#[must_use]
pub fn name_from_aumid(aumid: &str) -> String {
  let tail = aumid.rsplit('!').next().unwrap_or(aumid);

  tail
    .split('.')
    .rev()
    .find(|part| {
      !part.is_empty()
        && !part.eq_ignore_ascii_case("exe")
        && !part.chars().all(|c| c.is_ascii_digit())
    })
    .unwrap_or(tail)
    .to_string()
}

impl RawNotification {
  /// Returns the text element at `index`, trimmed, or `None` if it is
  /// missing or empty.
  #[must_use]
  pub fn text(&self, index: usize) -> Option<&str> {
    self
      .texts
      .get(index)
      .map(|text| text.trim())
      .filter(|text| !text.is_empty())
  }

  /// Joins the non-empty text elements from `start` onwards with
  /// newlines.
  #[must_use]
  pub fn texts_from(&self, start: usize) -> String {
    self
      .texts
      .iter()
      .skip(start)
      .map(|text| text.trim())
      .filter(|text| !text.is_empty())
      .collect::<Vec<_>>()
      .join("\n")
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn converts_ticks() {
    assert_eq!(ticks_to_unix_ms(UNIX_EPOCH_TICKS), 0);
    assert_eq!(ticks_to_unix_ms(UNIX_EPOCH_TICKS + 15_000), 1);
  }

  #[test]
  fn names_from_aumid() {
    assert_eq!(
      name_from_aumid("Microsoft.Office.OUTLOOK.EXE.15"),
      "OUTLOOK"
    );
    assert_eq!(name_from_aumid("Contoso.App_abc123!Modeller"), "Modeller");
    assert_eq!(name_from_aumid("plain"), "plain");
  }

  #[test]
  fn text_helpers_skip_blank() {
    let n = RawNotification {
      id: 1,
      aumid: String::new(),
      app_name: String::new(),
      texts: vec![" a ".into(), " ".into(), "b".into()],
      launch: None,
      image: None,
      header: None,
      created_ms: 0,
    };
    assert_eq!(n.text(0), Some("a"));
    assert_eq!(n.text(1), None);
    assert_eq!(n.texts_from(1), "b");
  }
}
