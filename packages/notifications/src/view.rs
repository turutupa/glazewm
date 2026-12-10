//! View model sent to the page: notifications grouped for display.

use std::collections::HashMap;

use serde::Serialize;

use crate::{
  badges::BadgeTracker,
  classify::{
    conversation_kind, group_key, is_low_priority, outlook_sender,
    parse_slack_launch, ConversationKind, Source,
  },
  model::RawNotification,
};

/// One notification as the page shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ItemView {
  /// Platform notification ID.
  pub id: u32,
  /// Main line (message author, mail subject or toast title).
  pub title: String,
  /// Remaining text.
  pub body: String,
  /// Creation time in milliseconds since the Unix epoch.
  pub time_ms: i64,
  /// Whether it arrived since the panel was last shown.
  pub new: bool,
  /// Whether "open in app" can jump to this exact item.
  pub deep_link: bool,
}

/// A group of notifications (a conversation, a sender or an app).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GroupView {
  /// Stable key of the group.
  pub key: String,
  /// Source, which decides the section and how items are drawn.
  pub source: Source,
  /// AUMID of the app.
  pub aumid: String,
  /// App display name.
  pub app: String,
  /// Group title (conversation, sender or app name).
  pub title: String,
  /// Kind of a Slack conversation.
  pub kind: Option<ConversationKind>,
  /// People shown as avatars (initials).
  pub people: Vec<String>,
  /// Whether the group is low priority (collapsed by default).
  pub low: bool,
  /// Number of new items.
  pub badge: usize,
  /// Newest item's creation time.
  pub newest_ms: i64,
  /// Items, oldest first.
  pub items: Vec<ItemView>,
}

/// Builds the groups shown in the panel.
///
/// Groups are sorted by section (Slack, Outlook, other apps, low
/// priority) and then newest first.
#[must_use]
pub fn build_groups(
  notifications: &[RawNotification],
  badges: &BadgeTracker,
) -> Vec<GroupView> {
  let mut groups: Vec<GroupView> = Vec::new();
  let mut index_by_key: HashMap<String, usize> = HashMap::new();

  let mut sorted: Vec<&RawNotification> = notifications.iter().collect();
  sorted.sort_by_key(|notification| {
    (notification.created_ms, notification.id)
  });

  for notification in sorted {
    let key = group_key(notification);
    let low = is_low_priority(&notification.aumid);
    let source = if low {
      Source::App
    } else {
      crate::classify::source_of(&notification.aumid)
    };

    let item = item_view(notification, source, badges);

    let index = *index_by_key.entry(key.clone()).or_insert_with(|| {
      groups.push(new_group(key, notification, source, low));
      groups.len() - 1
    });

    let group = &mut groups[index];
    group.newest_ms = group.newest_ms.max(item.time_ms);
    group.badge += usize::from(item.new);
    group.items.push(item);
  }

  groups.sort_by(|a, b| {
    section_rank(a)
      .cmp(&section_rank(b))
      .then(b.newest_ms.cmp(&a.newest_ms))
      .then(a.key.cmp(&b.key))
  });

  groups
}

/// Sort rank of a group's section.
fn section_rank(group: &GroupView) -> u8 {
  match (group.low, group.source) {
    (true, _) => 3,
    (false, Source::Slack) => 0,
    (false, Source::Outlook) => 1,
    (false, Source::App) => 2,
  }
}

/// Creates an empty group for the first notification of its key.
fn new_group(
  key: String,
  notification: &RawNotification,
  source: Source,
  low: bool,
) -> GroupView {
  let app = notification.app_name.clone();

  let (title, kind, people) = match source {
    Source::Slack => {
      let title = notification.text(0).unwrap_or("Slack").to_string();
      let link =
        notification.launch.as_deref().and_then(parse_slack_launch);
      let kind = conversation_kind(
        link.as_ref().map(|link| link.id.as_str()),
        &title,
      );

      let people = match kind {
        ConversationKind::Dm => vec![title.clone()],
        ConversationKind::Group => {
          title.split(", ").map(ToString::to_string).collect()
        }
        ConversationKind::Channel => Vec::new(),
      };

      (title, Some(kind), people)
    }
    Source::Outlook => {
      let sender = outlook_sender(notification)
        .unwrap_or("Outlook")
        .to_string();
      (sender.clone(), None, vec![sender])
    }
    Source::App => (app.clone(), None, Vec::new()),
  };

  GroupView {
    key,
    source,
    aumid: notification.aumid.clone(),
    app,
    title,
    kind,
    people,
    low,
    badge: 0,
    newest_ms: notification.created_ms,
    items: Vec::new(),
  }
}

/// Builds the item for one notification.
fn item_view(
  notification: &RawNotification,
  source: Source,
  badges: &BadgeTracker,
) -> ItemView {
  // Outlook texts are sender, subject, preview; the sender is the
  // group. Elsewhere the first text is the title (for Slack, the
  // conversation) and the rest is the message.
  let first = usize::from(source == Source::Outlook);
  let title = notification.text(first).unwrap_or_default().to_string();
  let body = notification.texts_from(first + 1);

  ItemView {
    id: notification.id,
    title,
    body,
    time_ms: notification.created_ms,
    new: badges.is_new(notification.id),
    deep_link: notification
      .launch
      .as_deref()
      .and_then(crate::classify::launch_uri)
      .is_some(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::classify::SLACK_AUMID;

  fn toast(
    id: u32,
    aumid: &str,
    app: &str,
    texts: &[&str],
    launch: Option<&str>,
    created_ms: i64,
  ) -> RawNotification {
    RawNotification {
      id,
      aumid: aumid.to_string(),
      app_name: app.to_string(),
      texts: texts.iter().map(ToString::to_string).collect(),
      launch: launch.map(ToString::to_string),
      created_ms,
    }
  }

  fn sample() -> Vec<RawNotification> {
    vec![
      toast(
        1,
        SLACK_AUMID,
        "Slack",
        &["Ann Example", "first"],
        Some("slack://channel?id=D1&team=T1"),
        10,
      ),
      toast(
        2,
        SLACK_AUMID,
        "Slack",
        &["Ann Example", "second"],
        Some("slack://channel?id=D1&team=T1"),
        20,
      ),
      toast(
        3,
        SLACK_AUMID,
        "Slack",
        &["#general", "hello"],
        Some("slack://channel?id=C1&team=T1"),
        15,
      ),
      toast(
        4,
        "Microsoft.Office.OUTLOOK.EXE.15",
        "Outlook",
        &["Sample Sender", "Subject", "Preview"],
        None,
        5,
      ),
      toast(
        5,
        "Contoso.Modeller",
        "Modeller",
        &["Render done"],
        None,
        30,
      ),
      toast(
        6,
        "Windows.SystemToast.Example",
        "System",
        &["Scan complete"],
        None,
        40,
      ),
    ]
  }

  #[test]
  fn groups_by_source_rules_and_orders_sections() {
    let groups = build_groups(&sample(), &BadgeTracker::new());
    let keys: Vec<&str> = groups.iter().map(|g| g.key.as_str()).collect();

    assert_eq!(
      keys,
      [
        "slack:T1:D1",
        "slack:T1:C1",
        "outlook:sample sender",
        "app:Contoso.Modeller",
        "app:Windows.SystemToast.Example",
      ]
    );

    let dm = &groups[0];
    assert_eq!(dm.kind, Some(ConversationKind::Dm));
    assert_eq!(dm.people, ["Ann Example"]);
    assert_eq!(dm.items.iter().map(|i| i.id).collect::<Vec<_>>(), [1, 2]);
    assert_eq!(dm.newest_ms, 20);
    assert!(dm.items[0].deep_link);

    assert_eq!(groups[1].kind, Some(ConversationKind::Channel));

    let mail = &groups[2];
    assert_eq!(mail.title, "Sample Sender");
    assert_eq!(mail.items[0].title, "Subject");
    assert_eq!(mail.items[0].body, "Preview");
    assert!(!mail.items[0].deep_link);

    assert!(groups[4].low);
    assert_eq!(groups[4].source, Source::App);
  }

  #[test]
  fn badges_count_new_items_per_group() {
    let notifications = sample();
    let mut badges = BadgeTracker::new();
    let ids: Vec<u32> = notifications.iter().map(|n| n.id).collect();
    badges.observe(&ids);
    badges.mark_shown();

    let mut more = notifications.clone();
    more.push(toast(
      7,
      SLACK_AUMID,
      "Slack",
      &["Ann Example", "third"],
      Some("slack://channel?id=D1&team=T1"),
      50,
    ));
    let ids: Vec<u32> = more.iter().map(|n| n.id).collect();
    badges.observe(&ids);

    let groups = build_groups(&more, &badges);
    assert_eq!(groups[0].badge, 1);
    assert!(groups[0].items[2].new);
    assert!(groups.iter().skip(1).all(|g| g.badge == 0));
  }

  #[test]
  fn slack_without_launch_groups_by_title() {
    let notifications = vec![
      toast(
        1,
        SLACK_AUMID,
        "Slack",
        &["Ann Example, Bo Sample", "a"],
        None,
        1,
      ),
      toast(
        2,
        SLACK_AUMID,
        "Slack",
        &["Ann Example, Bo Sample", "b"],
        None,
        2,
      ),
    ];
    let groups = build_groups(&notifications, &BadgeTracker::new());
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].kind, Some(ConversationKind::Group));
    assert_eq!(groups[0].people, ["Ann Example", "Bo Sample"]);
  }
}
