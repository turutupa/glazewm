//! Classification of notifications into sources, conversations and
//! priority.

use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use url::Url;

use crate::{mail::thread_key, model::RawNotification};

/// AUMID of the Slack desktop app.
pub const SLACK_AUMID: &str = "com.tinyspeck.slackdesktop";

/// Where a notification comes from, which decides how it is grouped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
  /// Slack: grouped by conversation.
  Slack,
  /// Outlook: grouped by sender.
  Outlook,
  /// Any other app: grouped by app.
  App,
}

/// Kind of a Slack conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ConversationKind {
  /// Direct message with one person.
  Dm,
  /// Named channel.
  Channel,
  /// Group direct message.
  Group,
}

/// The parts of a Slack `launch` URI that identify a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlackLink {
  /// Conversation ID (`D…`, `C…` or other).
  pub id: String,
  /// Workspace (team) ID.
  pub team: Option<String>,
  /// Message timestamp.
  pub message: Option<String>,
  /// Thread timestamp, for replies in a thread.
  pub thread_ts: Option<String>,
}

/// Returns the source of a notification from its AUMID.
#[must_use]
pub fn source_of(aumid: &str) -> Source {
  let lower = aumid.to_ascii_lowercase();

  // The Store app's AUMID adds a package suffix
  // (`com.tinyspeck.slackdesktop_<id>!Slack`).
  if lower.starts_with(SLACK_AUMID) {
    Source::Slack
  } else if lower.contains("outlook") {
    Source::Outlook
  } else {
    Source::App
  }
}

/// Whether notifications from this AUMID are low priority (system,
/// security and vendor update toasts), shown collapsed.
#[must_use]
pub fn is_low_priority(aumid: &str) -> bool {
  let lower = aumid.to_ascii_lowercase();

  lower.starts_with("windows.systemtoast.")
    || lower.contains("defender")
    || lower.contains("sechealthui")
    || lower.starts_with("dell")
    || lower.contains(".dell")
    || lower.contains("dellinc.")
    || lower.contains("supportassist")
}

/// Parses a Slack `launch` URI (`slack://…?id=…&team=…`).
///
/// Returns `None` if it is not a `slack:` URI or has no `id`.
#[must_use]
pub fn parse_slack_launch(launch: &str) -> Option<SlackLink> {
  let url = Url::parse(launch.trim()).ok()?;

  if url.scheme() != "slack" {
    return None;
  }

  let mut link = SlackLink {
    id: String::new(),
    team: None,
    message: None,
    thread_ts: None,
  };

  for (key, value) in url.query_pairs() {
    let value = value.trim();
    if value.is_empty() {
      continue;
    }

    match key.as_ref() {
      "id" => link.id = value.to_string(),
      "team" => link.team = Some(value.to_string()),
      "message" => link.message = Some(value.to_string()),
      "thread_ts" => link.thread_ts = Some(value.to_string()),
      _ => {}
    }
  }

  (!link.id.is_empty()).then_some(link)
}

/// Returns the kind of a Slack conversation.
///
/// Uses the conversation ID when known (`D…` = DM, `C…` = channel,
/// anything else = group); otherwise the toast title (`#…` = channel,
/// a comma-separated list of names = group, else DM).
#[must_use]
pub fn conversation_kind(
  conversation_id: Option<&str>,
  title: &str,
) -> ConversationKind {
  let title = title.trim();
  if let Some(id) = conversation_id {
    return match id.chars().next() {
      Some('D') => ConversationKind::Dm,
      // Slack gives group DMs `C` IDs too; only channels have a `#` title.
      Some('C') if title.starts_with('#') => ConversationKind::Channel,
      _ => ConversationKind::Group,
    };
  }

  if title.starts_with('#') {
    ConversationKind::Channel
  } else if title.contains(", ") {
    ConversationKind::Group
  } else {
    ConversationKind::Dm
  }
}

/// Returns the sender of an Outlook mail toast (its first text).
#[must_use]
pub fn outlook_sender(notification: &RawNotification) -> Option<&str> {
  notification.text(0)
}

/// Matches a line that is only a meeting time, e.g. `Wed 3:00 PM`,
/// `3:00 PM - 3:30 PM` or `12/10 15:00`.
static TIME_LINE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(
    r"(?i)^(?:[a-z]{3,9},?\s+)?(?:\d{1,2}/\d{1,2}(?:/\d{2,4})?\s+)?\d{1,2}:\d{2}(?:\s?[ap]\.?m\.?)?(?:\s*[-–]\s*\d{1,2}:\d{2}(?:\s?[ap]\.?m\.?)?)?$",
  )
  .expect("valid regex")
});

/// Returns the value of `key` in an app's `launch` arguments when they
/// are a query string (`a=1&b=2`).
#[must_use]
pub fn launch_arg(launch: &str, key: &str) -> Option<String> {
  url::form_urlencoded::parse(launch.trim().as_bytes())
    .find(|(name, _)| name == key)
    .map(|(_, value)| value.into_owned())
}

/// Whether a time line (`Wed 3:00 PM`, `In 5 minutes`, `Now`) is the
/// time of a meeting.
#[must_use]
pub fn is_time_line(text: &str) -> bool {
  let text = text.trim();
  let lower = text.to_lowercase();

  text.len() <= 64 && TIME_LINE.is_match(text)
    || lower == "now"
    || (lower.starts_with("in ")
      && (lower.ends_with("minutes") || lower.ends_with("minute")))
}

/// Whether an Outlook toast is a calendar reminder rather than mail.
///
/// The new Outlook says so in its `launch` arguments
/// (`notificationType=EventReminder`). Otherwise reminders are told by
/// their texts (meeting title, location and time): a text that is only
/// a time, a Teams meeting location, or "In N minutes" / "Now" marks
/// one.
#[must_use]
pub fn is_outlook_reminder(notification: &RawNotification) -> bool {
  let kind = notification
    .launch
    .as_deref()
    .and_then(|launch| launch_arg(launch, "notificationType"));
  if let Some(kind) = kind {
    return kind.eq_ignore_ascii_case("EventReminder");
  }

  notification.texts.iter().skip(1).any(|text| {
    is_time_line(text) || text.to_lowercase().contains("teams meeting")
  })
}

/// Returns the key of the app section a notification is listed under:
/// `slack`, `outlook` or `app:<AUMID>`.
#[must_use]
pub fn section_key(notification: &RawNotification) -> String {
  if is_low_priority(&notification.aumid) {
    return format!("app:{}", notification.aumid);
  }

  match source_of(&notification.aumid) {
    Source::Slack => "slack".to_string(),
    Source::Outlook => "outlook".to_string(),
    Source::App => format!("app:{}", notification.aumid),
  }
}

/// Returns the key notifications are grouped by, unique across sources.
#[must_use]
pub fn group_key(notification: &RawNotification) -> String {
  if is_low_priority(&notification.aumid) {
    return format!("app:{}", notification.aumid);
  }

  match source_of(&notification.aumid) {
    Source::Slack => {
      let link =
        notification.launch.as_deref().and_then(parse_slack_launch);

      match link {
        Some(link) => {
          format!("slack:{}:{}", link.team.unwrap_or_default(), link.id)
        }
        None => format!(
          "slack-title:{}",
          notification.text(0).unwrap_or_default()
        ),
      }
    }
    Source::Outlook if is_outlook_reminder(notification) => format!(
      "outlook-reminder:{}",
      notification.text(0).unwrap_or_default().to_lowercase()
    ),
    // Mail is grouped into conversations by subject; mail without a
    // subject is grouped by sender.
    Source::Outlook => match notification.text(1).and_then(thread_key) {
      Some(thread) => format!("outlook-thread:{thread}"),
      None => format!(
        "outlook:{}",
        outlook_sender(notification)
          .unwrap_or_default()
          .to_lowercase()
      ),
    },
    Source::App => format!("app:{}", notification.aumid),
  }
}

/// Whether an image URL is a Slack-hosted picture.
#[must_use]
pub fn is_slack_image(image: &str) -> bool {
  Url::parse(image).is_ok_and(|url| {
    url.scheme() == "https"
      && url
        .host_str()
        .is_some_and(|host| host.ends_with(".slack-edge.com"))
  })
}

/// Returns the workspace and user IDs in a Slack avatar URL
/// (`https://ca.slack-edge.com/T…-U…-<hash>-<size>`).
#[must_use]
pub fn slack_user(image: &str) -> Option<(String, String)> {
  if !is_slack_image(image) {
    return None;
  }

  let url = Url::parse(image).ok()?;
  let first = url.path_segments()?.next()?;
  let mut parts = first.split('-');
  let (team, user) = (parts.next()?, parts.next()?);

  let id = |value: &str, prefixes: &[char]| {
    value.len() >= 3
      && value.starts_with(prefixes)
      && value.chars().all(|c| c.is_ascii_alphanumeric())
  };

  (id(team, &['T', 'E']) && id(user, &['U', 'W']))
    .then(|| (team.to_string(), user.to_string()))
}

/// Returns the `slack://` URI that opens a direct message with a user.
#[must_use]
pub fn slack_user_uri(team: &str, user: &str) -> Option<Url> {
  let mut url = Url::parse("slack://user").ok()?;
  url
    .query_pairs_mut()
    .append_pair("team", team)
    .append_pair("id", user);
  Some(url)
}

/// Returns the address the page loads a notification's picture from:
/// Slack pictures by URL (only if `remote` allows it), local files
/// through the viewer's own `/img/<id>` path.
#[must_use]
pub fn page_image(id: u32, image: &str, remote: bool) -> Option<String> {
  if is_slack_image(image) {
    return remote.then(|| image.to_string());
  }

  std::path::Path::new(image)
    .is_absolute()
    .then(|| format!("/img/{id}"))
}

/// Whether a `launch` string can be opened through protocol activation.
///
/// Only absolute URIs with a scheme other than ones that would run code
/// or read files are allowed.
#[must_use]
pub fn launch_uri(launch: &str) -> Option<Url> {
  let url = Url::parse(launch.trim()).ok()?;

  let blocked = ["file", "javascript", "vbscript", "data", "about"];
  if blocked.contains(&url.scheme()) {
    return None;
  }

  Some(url)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn toast(
    aumid: &str,
    texts: &[&str],
    launch: Option<&str>,
  ) -> RawNotification {
    RawNotification {
      id: 1,
      aumid: aumid.to_string(),
      app_name: "App".to_string(),
      texts: texts.iter().map(ToString::to_string).collect(),
      launch: launch.map(ToString::to_string),
      image: None,
      header: None,
      created_ms: 0,
    }
  }

  #[test]
  fn store_slack_aumid_is_slack() {
    assert_eq!(
      source_of("com.tinyspeck.slackdesktop_0abcdefghij0!Slack"),
      Source::Slack
    );
  }

  #[test]
  fn detects_outlook_reminders() {
    let outlook = "Microsoft.Office.OUTLOOK.EXE.15";
    for texts in [
      &["Design sync", "Room 4; or online", "Wed 3:00 PM"][..],
      &["Design sync", "Microsoft Teams Meeting"][..],
      &["Design sync", "3:00 PM - 3:30 PM"][..],
      &["Design sync", "In 5 minutes"][..],
      &["Design sync", "12/10 15:00"][..],
    ] {
      assert!(
        is_outlook_reminder(&toast(outlook, texts, None)),
        "{texts:?}"
      );
    }

    for texts in [
      &["Sample Sender", "Lunch", "See you at 3:00 PM by the door"][..],
      &["Sample Sender", "Re: plan", "Preview text"][..],
    ] {
      assert!(
        !is_outlook_reminder(&toast(outlook, texts, None)),
        "{texts:?}"
      );
    }

    let reminder = toast(outlook, &["Design Sync", "Wed 3:00 PM"], None);
    assert_eq!(group_key(&reminder), "outlook-reminder:design sync");
  }

  #[test]
  fn new_outlook_says_which_toasts_are_reminders() {
    let outlook = "Microsoft.OutlookForWindows_8wekyb3d8bbwe!App";
    let reminder = toast(
      outlook,
      &["Design sync", "Room 4"],
      Some("notificationType=EventReminder&buttonId=Click&itemId=AA%3D"),
    );
    assert!(is_outlook_reminder(&reminder));

    // Mail whose preview looks like a meeting time is still mail.
    let mail = toast(
      outlook,
      &["Sample Sender", "Lunch", "3:00 PM"],
      Some("notificationType=NewEmail&buttonId=Click&itemId=AA%3D"),
    );
    assert!(!is_outlook_reminder(&mail));

    assert_eq!(
      launch_arg("a=1&itemId=AA%3D", "itemId").as_deref(),
      Some("AA=")
    );
    assert_eq!(launch_arg("a=1", "b"), None);
  }

  #[test]
  fn section_keys() {
    assert_eq!(section_key(&toast(SLACK_AUMID, &["x"], None)), "slack");
    assert_eq!(
      section_key(&toast("Microsoft.Office.OUTLOOK.EXE.15", &["x"], None)),
      "outlook"
    );
    assert_eq!(
      section_key(&toast("Contoso.App", &["x"], None)),
      "app:Contoso.App"
    );
  }

  #[test]
  fn parses_slack_launch() {
    let link = parse_slack_launch(
      "slack://channel?id=C0TEST&team=T0TEST&message=1700000000.000100&thread_ts=1699999999.000200",
    )
    .expect("valid link");

    assert_eq!(link.id, "C0TEST");
    assert_eq!(link.team.as_deref(), Some("T0TEST"));
    assert_eq!(link.message.as_deref(), Some("1700000000.000100"));
    assert_eq!(link.thread_ts.as_deref(), Some("1699999999.000200"));
  }

  #[test]
  fn rejects_non_slack_or_missing_id() {
    assert!(parse_slack_launch("https://example.com/?id=C1").is_none());
    assert!(parse_slack_launch("slack://channel?team=T1").is_none());
    assert!(parse_slack_launch("slack://channel?id=").is_none());
    assert!(parse_slack_launch("not a uri").is_none());
  }

  #[test]
  fn decodes_percent_encoded_slack_values() {
    let link = parse_slack_launch("slack://channel?id=D0TEST&team=T%30X")
      .expect("link");
    assert_eq!(link.team.as_deref(), Some("T0X"));
  }

  #[test]
  fn conversation_kind_from_id() {
    assert_eq!(conversation_kind(Some("D123"), "x"), ConversationKind::Dm);
    assert_eq!(
      conversation_kind(Some("C123"), "#x"),
      ConversationKind::Channel
    );
    assert_eq!(
      conversation_kind(Some("C123"), "Ann Example, Bo Sample"),
      ConversationKind::Group
    );
    assert_eq!(
      conversation_kind(Some("G123"), "#x"),
      ConversationKind::Group
    );
  }

  #[test]
  fn conversation_kind_from_title() {
    assert_eq!(
      conversation_kind(None, "#general"),
      ConversationKind::Channel
    );
    assert_eq!(
      conversation_kind(None, "Ann Example, Bo Sample"),
      ConversationKind::Group
    );
    assert_eq!(
      conversation_kind(None, "Ann Example"),
      ConversationKind::Dm
    );
  }

  #[test]
  fn classifies_sources() {
    assert_eq!(source_of(SLACK_AUMID), Source::Slack);
    assert_eq!(
      source_of("Microsoft.Office.OUTLOOK.EXE.15"),
      Source::Outlook
    );
    assert_eq!(
      source_of("Microsoft.OutlookForWindows_8wekyb3d8bbwe!Microsoft.OutlookforWindows"),
      Source::Outlook
    );
    assert_eq!(source_of("Some.Other.App"), Source::App);
  }

  #[test]
  fn classifies_low_priority() {
    assert!(is_low_priority(
      "Windows.SystemToast.SecurityAndMaintenance"
    ));
    assert!(is_low_priority("Windows.Defender.SecurityCenter"));
    assert!(is_low_priority(
      "Microsoft.Windows.SecHealthUI_cw5n1h2txyewy!SecHealthUI"
    ));
    assert!(is_low_priority("DellInc.DellUpdate_htrsf667h5kn2!App"));
    assert!(is_low_priority("Dell.SupportAssist"));
    assert!(!is_low_priority(SLACK_AUMID));
    assert!(!is_low_priority("Microsoft.Office.OUTLOOK.EXE.15"));
    assert!(!is_low_priority("Contoso.Modeller"));
  }

  #[test]
  fn outlook_sender_is_first_text() {
    let mail = toast(
      "Microsoft.Office.OUTLOOK.EXE.15",
      &["  Sample Sender ", "Subject", "Preview"],
      None,
    );
    assert_eq!(outlook_sender(&mail), Some("Sample Sender"));
    assert_eq!(outlook_sender(&toast("Outlook", &[" "], None)), None);
  }

  #[test]
  fn group_keys() {
    let by_id = toast(
      SLACK_AUMID,
      &["#general", "hi"],
      Some("slack://channel?id=C1&team=T1"),
    );
    assert_eq!(group_key(&by_id), "slack:T1:C1");

    let by_title = toast(SLACK_AUMID, &["#general", "hi"], None);
    assert_eq!(group_key(&by_title), "slack-title:#general");

    let outlook = "Microsoft.Office.OUTLOOK.EXE.15";
    let mail_a = toast(outlook, &["Sample Sender", "Plan", "a"], None);
    let mail_b = toast(outlook, &["Ann Example", "RE: plan", "b"], None);
    assert_eq!(group_key(&mail_a), "outlook-thread:plan");
    assert_eq!(group_key(&mail_a), group_key(&mail_b));

    let other = toast(outlook, &["Sample Sender", "Budget", "c"], None);
    assert_ne!(group_key(&mail_a), group_key(&other));

    let no_subject = toast(outlook, &["Sample Sender", " RE: "], None);
    assert_eq!(group_key(&no_subject), "outlook:sample sender");

    let app = toast("Contoso.Modeller", &["Done"], None);
    assert_eq!(group_key(&app), "app:Contoso.Modeller");

    let low = toast("Windows.SystemToast.Example", &["x"], None);
    assert_eq!(group_key(&low), "app:Windows.SystemToast.Example");
  }

  #[test]
  fn slack_users_from_avatar_urls() {
    assert_eq!(
      slack_user("https://ca.slack-edge.com/T0TEST1-U0TEST2-abcdef-512"),
      Some(("T0TEST1".to_string(), "U0TEST2".to_string()))
    );
    assert_eq!(
      slack_user(
        "https://avatars.slack-edge.com/2026-01-01/123_ab12_512.png"
      ),
      None
    );
    assert_eq!(slack_user("https://example.com/T0TEST1-U0TEST2-a"), None);
    assert_eq!(
      slack_user("http://ca.slack-edge.com/T0TEST1-U0TEST2-a"),
      None
    );
    assert_eq!(
      slack_user_uri("T1", "U2").map(String::from).as_deref(),
      Some("slack://user?team=T1&id=U2")
    );
  }

  #[test]
  fn page_images() {
    let slack = "https://ca.slack-edge.com/T1-U2-a-512";
    assert_eq!(page_image(5, slack, true).as_deref(), Some(slack));
    assert_eq!(page_image(5, slack, false), None);
    assert_eq!(page_image(5, "https://evil.example/x.png", true), None);
    assert_eq!(
      page_image(7, "C:\\Users\\x\\AppData\\pic", false).as_deref(),
      Some("/img/7")
    );
    assert_eq!(page_image(7, "relative\\pic", true), None);
  }

  #[test]
  fn launch_uri_blocks_unsafe_schemes() {
    assert!(launch_uri("slack://channel?id=C1").is_some());
    assert!(launch_uri("ms-settings:windowsupdate").is_some());
    assert!(launch_uri("file:///C:/x.exe").is_none());
    assert!(launch_uri("javascript:alert(1)").is_none());
    assert!(launch_uri("--plain-arguments").is_none());
  }
}
