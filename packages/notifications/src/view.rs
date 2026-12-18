//! View model sent to the page: notifications grouped for display.

use std::collections::HashMap;

use serde::Serialize;

use crate::{
  badges::BadgeTracker,
  classify::{
    conversation_kind, group_key, is_low_priority, is_outlook_reminder,
    is_time_line, outlook_sender, page_image, parse_slack_launch,
    section_key, slack_user, ConversationKind, Source,
  },
  mail::{new_text, thread_subject},
  model::RawNotification,
};

/// One notification as the page shows it.
///
/// Its flags are independent facts the page reads, not a state machine.
#[allow(clippy::struct_excessive_bools)]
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
  /// Address of the sender's picture, if it may be shown.
  pub image: Option<String>,
  /// Whether it is a reply in a Slack thread.
  pub thread: bool,
  /// Whether a direct message to the sender can be opened.
  pub can_message: bool,
  /// Sender of a mail, which the conversation's cards show.
  pub sender: Option<String>,
}

/// A group of notifications (a conversation, a sender, a meeting or an
/// app), listed under its app's section.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GroupView {
  /// Stable key of the group.
  pub key: String,
  /// Key of the app section (`slack`, `outlook` or `app:<AUMID>`).
  pub section: String,
  /// Name shown on the section header.
  pub section_name: String,
  /// Sub-heading within the section (`Mail` or `Reminders` for
  /// Outlook).
  pub sub: Option<String>,
  /// Whether the section is pinned to the top.
  pub pinned: bool,
  /// Source, which decides the section and how items are drawn.
  pub source: Source,
  /// AUMID of the app.
  pub aumid: String,
  /// App display name.
  pub app: String,
  /// Address of the app's own icon, when Windows has one.
  pub icon: Option<String>,
  /// Group title (conversation, mail subject, meeting or app name).
  pub title: String,
  /// Kind of a Slack conversation.
  pub kind: Option<ConversationKind>,
  /// People shown as avatars; for mail, everyone who wrote in the
  /// conversation, latest first.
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

/// How the user arranged the app sections, and what the page may load.
#[derive(Clone, Copy, Debug, Default)]
pub struct Arrangement<'a> {
  /// Sections pinned to the top.
  pub pinned: &'a [String],
  /// Sections in dragged order.
  pub order: &'a [String],
  /// Whether pictures hosted by Slack may be loaded.
  pub remote_images: bool,
  /// AUMIDs of the apps whose icon was read; an app's icon is served at
  /// `/appicon/<index>`.
  pub icons: &'a [String],
}

impl Arrangement<'_> {
  /// Sort key of a section: pinned first, then dragged order, then the
  /// rest.
  fn rank(&self, section: &str) -> (bool, usize) {
    let order = self
      .order
      .iter()
      .position(|key| key == section)
      .unwrap_or(usize::MAX);
    (!self.is_pinned(section), order)
  }

  /// Whether a section is pinned.
  fn is_pinned(&self, section: &str) -> bool {
    self.pinned.iter().any(|key| key == section)
  }
}

/// Builds the groups shown in the panel.
///
/// Sections (one per app) come pinned first, then in the dragged order,
/// then the rest newest first, with low-priority sections last. Within
/// a section, groups are sorted by sub-heading, then newest first.
#[must_use]
pub fn build_groups(
  notifications: &[RawNotification],
  badges: &BadgeTracker,
  arrangement: Arrangement<'_>,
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

    let reminder =
      source == Source::Outlook && is_outlook_reminder(notification);
    let item = item_view(
      notification,
      source,
      reminder,
      badges,
      arrangement.remote_images,
    );

    let index = *index_by_key.entry(key.clone()).or_insert_with(|| {
      groups.push(new_group(
        key,
        notification,
        source,
        reminder,
        low,
        arrangement,
      ));
      groups.len() - 1
    });

    let group = &mut groups[index];
    group.newest_ms = group.newest_ms.max(item.time_ms);
    group.badge += usize::from(item.new);
    if let Some(sender) = &item.sender {
      put_first(&mut group.people, sender);
    }
    group.items.push(item);
  }

  let mut section_newest: HashMap<String, i64> = HashMap::new();
  for group in &groups {
    let newest = section_newest
      .entry(group.section.clone())
      .or_insert(i64::MIN);
    *newest = (*newest).max(group.newest_ms);
  }

  let section_rank = |group: &GroupView| {
    (
      group.low,
      arrangement.rank(&group.section),
      std::cmp::Reverse(section_newest.get(&group.section).copied()),
      group.section.clone(),
    )
  };

  groups.sort_by(|a, b| {
    section_rank(a)
      .cmp(&section_rank(b))
      .then(a.sub.cmp(&b.sub))
      .then(b.newest_ms.cmp(&a.newest_ms))
      .then(a.key.cmp(&b.key))
  });

  groups
}

/// Moves `name` to the front of `people`, adding it if missing (names
/// compared without case).
fn put_first(people: &mut Vec<String>, name: &str) {
  people.retain(|person| !person.eq_ignore_ascii_case(name));
  people.insert(0, name.to_string());
}

/// Creates an empty group for the first notification of its key.
fn new_group(
  key: String,
  notification: &RawNotification,
  source: Source,
  reminder: bool,
  low: bool,
  arrangement: Arrangement<'_>,
) -> GroupView {
  let app = notification.app_name.clone();
  let section = section_key(notification);

  let (section_name, sub) = match source {
    Source::Slack => ("Slack".to_string(), None),
    Source::Outlook => (
      "Outlook".to_string(),
      Some(if reminder { "Reminders" } else { "Mail" }.to_string()),
    ),
    Source::App => (app.clone(), None),
  };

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
    Source::Outlook if reminder => (
      notification.text(0).unwrap_or("Reminder").to_string(),
      None,
      Vec::new(),
    ),
    // A mail conversation is named by its subject (by its sender when
    // it has none); its people are added as its mails are.
    Source::Outlook => {
      let subject = notification.text(1).map(thread_subject);
      let title = subject
        .filter(|subject| !subject.is_empty())
        .or_else(|| outlook_sender(notification).map(ToString::to_string))
        .unwrap_or_else(|| "Outlook".to_string());
      (title, None, Vec::new())
    }
    Source::App => (app.clone(), None, Vec::new()),
  };

  GroupView {
    key,
    pinned: arrangement.is_pinned(&section),
    section,
    section_name,
    sub,
    source,
    icon: arrangement
      .icons
      .iter()
      .position(|aumid| *aumid == notification.aumid)
      .map(|index| format!("/appicon/{index}")),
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
  reminder: bool,
  badges: &BadgeTracker,
  remote_images: bool,
) -> ItemView {
  // Outlook mail texts are sender, subject, preview: the item is the
  // subject and the new text, from its sender. Reminders put the time
  // before the place. Elsewhere the first text is the title and the
  // rest is the body.
  let mail = source == Source::Outlook && !reminder;
  let first = usize::from(mail);
  let title = notification.text(first).unwrap_or_default().to_string();
  let body = if mail {
    new_text(&notification.texts_from(2))
  } else if reminder {
    time_first(notification)
  } else {
    notification.texts_from(1)
  };
  let sender = if mail {
    outlook_sender(notification).map(ToString::to_string)
  } else {
    None
  };
  let image = notification.image.as_deref();

  ItemView {
    id: notification.id,
    title,
    body,
    time_ms: notification.created_ms,
    new: badges.is_new(notification.id),
    // A URI opens directly; other launch arguments go to the app's
    // toast activator, which opens the item as a click would.
    deep_link: notification.launch.is_some(),
    image: image
      .and_then(|image| page_image(notification.id, image, remote_images)),
    thread: source == Source::Slack
      && notification
        .launch
        .as_deref()
        .and_then(parse_slack_launch)
        .is_some_and(|link| link.thread_ts.is_some()),
    can_message: source == Source::Slack
      && image.and_then(slack_user).is_some(),
    sender,
  }
}

/// Returns a reminder's lines after its title, the meeting time first.
fn time_first(notification: &RawNotification) -> String {
  let lines: Vec<&str> = notification
    .texts
    .iter()
    .skip(1)
    .map(|text| text.trim())
    .filter(|text| !text.is_empty())
    .collect();
  let (times, rest): (Vec<&str>, Vec<&str>) =
    lines.into_iter().partition(|line| is_time_line(line));
  times.into_iter().chain(rest).collect::<Vec<_>>().join("\n")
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
      image: None,
      header: None,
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
    // Outlook pinned, Slack dragged above it: pins still win.
    let pinned = ["outlook".to_string()];
    let order = ["slack".to_string(), "outlook".to_string()];
    let arrangement = Arrangement {
      pinned: &pinned,
      order: &order,
      ..Arrangement::default()
    };
    let groups =
      build_groups(&sample(), &BadgeTracker::new(), arrangement);
    assert_eq!(groups[0].section, "outlook");
    assert!(groups[0].pinned && !groups[1].pinned);

    let arrangement = Arrangement {
      order: &order,
      ..Arrangement::default()
    };
    let groups =
      build_groups(&sample(), &BadgeTracker::new(), arrangement);
    let keys: Vec<&str> = groups.iter().map(|g| g.key.as_str()).collect();

    assert_eq!(
      keys,
      [
        "slack:T1:D1",
        "slack:T1:C1",
        "outlook-thread:subject",
        "app:Contoso.Modeller",
        "app:Windows.SystemToast.Example",
      ]
    );
    assert!(groups.iter().all(|g| !g.pinned), "dragging does not pin");
    assert_eq!(groups[2].section, "outlook");
    assert_eq!(groups[2].sub.as_deref(), Some("Mail"));
    assert_eq!(groups[3].section_name, "Modeller");

    let dm = &groups[0];
    assert_eq!(dm.kind, Some(ConversationKind::Dm));
    assert_eq!(dm.people, ["Ann Example"]);
    assert_eq!(dm.items.iter().map(|i| i.id).collect::<Vec<_>>(), [1, 2]);
    assert_eq!(dm.newest_ms, 20);
    assert!(dm.items[0].deep_link);

    assert_eq!(groups[1].kind, Some(ConversationKind::Channel));

    let mail = &groups[2];
    assert_eq!(mail.title, "Subject");
    assert_eq!(mail.people, ["Sample Sender"]);
    assert_eq!(mail.items[0].sender.as_deref(), Some("Sample Sender"));
    assert_eq!(mail.items[0].title, "Subject");
    assert_eq!(mail.items[0].body, "Preview");
    assert!(!mail.items[0].deep_link);

    assert!(groups[4].low);
    assert_eq!(groups[4].source, Source::App);
  }

  #[test]
  fn unordered_sections_sort_newest_first_low_last() {
    let groups = build_groups(
      &sample(),
      &BadgeTracker::new(),
      Arrangement::default(),
    );
    let sections: Vec<&str> =
      groups.iter().map(|g| g.section.as_str()).collect();
    assert_eq!(
      sections,
      [
        "app:Contoso.Modeller",
        "slack",
        "slack",
        "outlook",
        "app:Windows.SystemToast.Example",
      ]
    );

    // An ordered low-priority section still stays last.
    let order = ["app:Windows.SystemToast.Example".to_string()];
    let arrangement = Arrangement {
      pinned: &order,
      order: &order,
      ..Arrangement::default()
    };
    let groups =
      build_groups(&sample(), &BadgeTracker::new(), arrangement);
    assert!(groups[4].low);
  }

  #[test]
  fn outlook_reminders_group_by_meeting() {
    let outlook = "Microsoft.Office.OUTLOOK.EXE.15";
    let notifications = vec![
      toast(
        1,
        outlook,
        "Outlook",
        &["Design sync", "Room 4", "Wed 3:00 PM"],
        None,
        1,
      ),
      toast(
        2,
        outlook,
        "Outlook",
        &["Design sync", "Room 4", "In 5 minutes"],
        None,
        2,
      ),
      toast(
        3,
        outlook,
        "Outlook",
        &["Sample Sender", "Subject", "Preview"],
        None,
        3,
      ),
    ];
    let groups = build_groups(
      &notifications,
      &BadgeTracker::new(),
      Arrangement::default(),
    );
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].sub.as_deref(), Some("Mail"));
    assert_eq!(groups[1].sub.as_deref(), Some("Reminders"));
    assert_eq!(groups[1].title, "Design sync");
    assert_eq!(groups[1].items[0].title, "Design sync");
    assert_eq!(groups[1].items[0].body, "Wed 3:00 PM\nRoom 4");
    assert_eq!(groups[1].items[0].sender, None);
    assert_eq!(groups[1].people, Vec::<String>::new());
  }

  #[test]
  fn mail_groups_into_conversations() {
    let outlook = "Microsoft.Office.OUTLOOK.EXE.15";
    let notifications = vec![
      toast(
        1,
        outlook,
        "Outlook",
        &["Ann Example", "Plan", "v1"],
        None,
        1,
      ),
      toast(
        2,
        outlook,
        "Outlook",
        &[
          "Bo Sample",
          "RE: Plan",
          "Looks good\nGet Outlook for iOS\n________\nFrom: Ann Example",
        ],
        None,
        2,
      ),
      toast(
        3,
        outlook,
        "Outlook",
        &["Ann Example", "FW: plan", "v2"],
        None,
        3,
      ),
      toast(
        4,
        outlook,
        "Outlook",
        &["Ann Example", "Budget", "x"],
        None,
        4,
      ),
    ];
    let groups = build_groups(
      &notifications,
      &BadgeTracker::new(),
      Arrangement::default(),
    );
    assert_eq!(groups.len(), 2);

    let plan = &groups[1];
    assert_eq!(plan.title, "Plan");
    assert_eq!(plan.people, ["Ann Example", "Bo Sample"]);
    assert_eq!(
      plan.items.iter().map(|i| i.id).collect::<Vec<_>>(),
      [1, 2, 3]
    );
    assert_eq!(plan.items[1].body, "Looks good");
    assert_eq!(plan.items[1].sender.as_deref(), Some("Bo Sample"));
    assert_eq!(groups[0].title, "Budget");
  }

  #[test]
  fn groups_carry_their_apps_icon() {
    let icons = ["Contoso.Modeller".to_string()];
    let arrangement = Arrangement {
      icons: &icons,
      ..Arrangement::default()
    };
    let groups =
      build_groups(&sample(), &BadgeTracker::new(), arrangement);
    let icon = |aumid: &str| {
      groups
        .iter()
        .find(|g| g.aumid == aumid)
        .and_then(|g| g.icon.clone())
    };
    assert_eq!(icon("Contoso.Modeller").as_deref(), Some("/appicon/0"));
    assert_eq!(icon(SLACK_AUMID), None);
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

    let groups = build_groups(&more, &badges, Arrangement::default());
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
    let groups = build_groups(
      &notifications,
      &BadgeTracker::new(),
      Arrangement::default(),
    );
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].kind, Some(ConversationKind::Group));
    assert_eq!(groups[0].people, ["Ann Example", "Bo Sample"]);
  }
}
