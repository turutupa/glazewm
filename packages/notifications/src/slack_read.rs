//! Working out which Slack conversation the user is reading from the
//! Slack window's title, so its notifications can be cleared.
//!
//! Slack titles its window `<name> (<kind>) - <workspace> - … - Slack`,
//! e.g. `general (Channel) - Example Co - Slack`. Anything else (the
//! Activity view, search, a canvas) names no conversation.

use std::sync::LazyLock;

use regex::Regex;

use crate::{
  classify::{
    conversation_kind, parse_slack_launch, source_of, ConversationKind,
    Source,
  },
  model::RawNotification,
};

/// Longest window title looked at; Slack's are far shorter.
const MAX_TITLE_LEN: usize = 512;

/// Matches `<name> (<kind>)` at the start of a Slack window title. The
/// lazy name stops at the first parenthesis that is followed by the
/// rest of the title, so names with their own `(…)` still parse.
static WINDOW_TITLE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^[*!]?\s*(.+?) \(([^()]+)\)(?: - .+)? - Slack$")
    .expect("valid regex")
});

/// A conversation open in the Slack window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlackView {
  /// Channel name (without `#`) or the people's names.
  pub name: String,
  /// Whether it is a channel (else a direct or group message).
  pub channel: bool,
}

/// Parses the Slack window's title.
///
/// Returns `None` when the title names no conversation.
#[must_use]
pub fn parse_window_title(title: &str) -> Option<SlackView> {
  if title.len() > MAX_TITLE_LEN {
    return None;
  }

  let captures = WINDOW_TITLE.captures(title.trim())?;
  let name = captures.get(1)?.as_str().trim();
  let kind = captures.get(2)?.as_str().trim().to_lowercase();

  let channel = if kind.contains("channel") {
    true
  } else if kind == "dm"
    || kind.split_whitespace().any(|word| word == "dm")
    || kind.contains("direct message")
  {
    false
  } else {
    return None;
  };

  (!name.is_empty()).then(|| SlackView {
    name: name.to_string(),
    channel,
  })
}

/// Returns the IDs of the Slack notifications for the conversation in
/// `view`.
///
/// Thread replies are left alone: the window's title names the channel
/// even when the thread is not open. Returns nothing if the name fits
/// more than one conversation (e.g. the same channel name in two
/// workspaces), so the wrong one is never cleared.
#[must_use]
pub fn read_notifications(
  notifications: &[RawNotification],
  view: &SlackView,
) -> Vec<u32> {
  let wanted = normalize(&view.name);
  let mut conversation: Option<String> = None;
  let mut ids = Vec::new();

  for notification in notifications {
    if source_of(&notification.aumid) != Source::Slack {
      continue;
    }

    let title = notification.text(0).unwrap_or_default().trim();
    let link = notification.launch.as_deref().and_then(parse_slack_launch);
    let kind =
      conversation_kind(link.as_ref().map(|l| l.id.as_str()), title);

    let matches = if view.channel {
      kind == ConversationKind::Channel
        && title
          .strip_prefix('#')
          .is_some_and(|name| normalize(name) == wanted)
    } else {
      kind != ConversationKind::Channel && normalize(title) == wanted
    };
    if !matches {
      continue;
    }

    let key = link.as_ref().map_or_else(
      || format!("title:{}", normalize(title)),
      |link| format!("{}:{}", link.team.as_deref().unwrap_or(""), link.id),
    );
    match &conversation {
      Some(known) if *known != key => return Vec::new(),
      Some(_) => {}
      None => conversation = Some(key),
    }

    if link.as_ref().is_none_or(|link| link.thread_ts.is_none()) {
      ids.push(notification.id);
    }
  }

  ids
}

/// Lowercases and collapses whitespace, for comparing names.
fn normalize(name: &str) -> String {
  name
    .split_whitespace()
    .collect::<Vec<_>>()
    .join(" ")
    .to_lowercase()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::classify::SLACK_AUMID;

  fn view(name: &str, channel: bool) -> SlackView {
    SlackView {
      name: name.to_string(),
      channel,
    }
  }

  fn toast(id: u32, title: &str, launch: Option<&str>) -> RawNotification {
    RawNotification {
      id,
      aumid: SLACK_AUMID.to_string(),
      app_name: "Slack".to_string(),
      texts: vec![title.to_string(), "Sam Lee: hi".to_string()],
      created_ms: 0,
      launch: launch.map(ToString::to_string),
      image: None,
      header: None,
    }
  }

  fn link(id: &str, team: &str) -> String {
    format!("slack://channel?id={id}&team={team}&message=1.2")
  }

  #[test]
  fn parses_window_titles() {
    assert_eq!(
      parse_window_title("design-review (Channel) - Example Co - Slack"),
      Some(view("design-review", true))
    );
    assert_eq!(
      parse_window_title(
        "design (Private channel) - Example Co - 3 new items - Slack"
      ),
      Some(view("design", true))
    );
    assert_eq!(
      parse_window_title("Ann Example (DM) - Example Co - Slack"),
      Some(view("Ann Example", false))
    );
    assert_eq!(
      parse_window_title("Ann Example, Bo Sample (Group DM) - Ex - Slack"),
      Some(view("Ann Example, Bo Sample", false))
    );
    assert_eq!(
      parse_window_title("Ann (she/her) (DM) - Example Co - Slack"),
      Some(view("Ann (she/her)", false))
    );
    assert_eq!(
      parse_window_title("* general (Channel) - Example Co - Slack"),
      Some(view("general", true))
    );
  }

  #[test]
  fn ignores_titles_without_a_conversation() {
    for title in [
      "Activity - Example Co - Slack",
      "Slack",
      "general (Channel) - Example Co",
      "Notes (Canvas) - Example Co - Slack",
      " (DM) - Example Co - Slack",
      "",
    ] {
      assert_eq!(parse_window_title(title), None, "{title}");
    }
    let long = format!("{} (DM) - Example Co - Slack", "a".repeat(600));
    assert_eq!(parse_window_title(&long), None);
  }

  #[test]
  fn finds_a_channels_notifications() {
    let general = link("C1", "T1");
    let list = [
      toast(1, "#general", Some(&general)),
      toast(2, "#General", Some(&general)),
      toast(3, "#random", Some(&link("C2", "T1"))),
      toast(4, "general", Some(&link("D1", "T1"))),
    ];
    let channel = view("general", true);
    assert_eq!(read_notifications(&list, &channel), [1, 2]);
  }

  #[test]
  fn finds_direct_and_group_messages() {
    let list = [
      toast(1, "Ann Example", Some(&link("D1", "T1"))),
      toast(2, "Ann  example", Some(&link("D1", "T1"))),
      toast(3, "Ann Example, Bo Sample", Some(&link("C9", "T1"))),
      toast(4, "#ann example", Some(&link("C1", "T1"))),
    ];
    let dm = view("Ann Example", false);
    assert_eq!(read_notifications(&list, &dm), [1, 2]);

    let group = view("Ann Example, Bo Sample", false);
    assert_eq!(read_notifications(&list, &group), [3]);
  }

  #[test]
  fn skips_ambiguous_names_and_threads() {
    let list = [
      toast(1, "#general", Some(&link("C1", "T1"))),
      toast(2, "#general", Some(&link("C1", "T2"))),
    ];
    let channel = view("general", true);
    assert_eq!(read_notifications(&list, &channel), Vec::<u32>::new());

    let reply = "slack://channel?id=C1&team=T1&message=1.3&thread_ts=1.2";
    let list = [
      toast(1, "#general", Some(&link("C1", "T1"))),
      toast(2, "#general", Some(reply)),
    ];
    assert_eq!(read_notifications(&list, &channel), [1]);
  }

  #[test]
  fn ignores_other_apps() {
    let mut other = toast(1, "#general", None);
    other.aumid = "Some.Other.App".to_string();
    let channel = view("general", true);
    assert_eq!(read_notifications(&[other], &channel), Vec::<u32>::new());
  }
}
