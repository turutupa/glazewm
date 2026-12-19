//! Fake notifications for `--demo` mode. Nothing here is real data.

use crate::{
  classify::SLACK_AUMID,
  mail::{MailMessage, MailQuery, ThreadState},
  model::RawNotification,
};

/// Builds a fake notification.
fn fake(
  id: u32,
  aumid: &str,
  app: &str,
  texts: &[&str],
  launch: Option<&str>,
  minutes_ago: i64,
  now_ms: i64,
) -> RawNotification {
  RawNotification {
    id,
    aumid: aumid.to_string(),
    app_name: app.to_string(),
    texts: texts.iter().map(ToString::to_string).collect(),
    launch: launch.map(ToString::to_string),
    image: None,
    header: None,
    created_ms: now_ms - minutes_ago * 60_000,
  }
}

/// Returns the demo notifications, timed relative to `now_ms`.
// A plain data list; splitting it would not make it clearer.
#[allow(clippy::too_many_lines)]
#[must_use]
pub fn notifications(now_ms: i64) -> Vec<RawNotification> {
  let outlook = "Microsoft.Office.OUTLOOK.EXE.15";
  let dm = Some("slack://channel?id=D0DEMO1&team=T0DEMO&message=1.1");
  let channel = Some("slack://channel?id=C0DEMO2&team=T0DEMO&message=1.2");
  let group = Some("slack://channel?id=G0DEMO3&team=T0DEMO&message=1.3");

  vec![
    fake(
      1,
      SLACK_AUMID,
      "Slack",
      &["Maya Chen", "Lunch at 1?"],
      dm,
      9,
      now_ms,
    ),
    fake(
      2,
      SLACK_AUMID,
      "Slack",
      &["Maya Chen", "The new place by the park"],
      dm,
      8,
      now_ms,
    ),
    fake(
      3,
      SLACK_AUMID,
      "Slack",
      &["Maya Chen", "I can book for four"],
      dm,
      5,
      now_ms,
    ),
    fake(
      4,
      SLACK_AUMID,
      "Slack",
      &[
        "#design-review",
        "Leo Park: the sidebar spacing feels much calmer now",
      ],
      channel,
      45,
      now_ms,
    ),
    fake(
      5,
      SLACK_AUMID,
      "Slack",
      &[
        "#design-review",
        "Ines Ward: agreed, shipping the relaxed variant",
      ],
      channel,
      32,
      now_ms,
    ),
    fake(
      6,
      SLACK_AUMID,
      "Slack",
      &[
        "Leo Park, Ines Ward",
        "Can we move standup to 9:45 tomorrow?",
      ],
      group,
      57,
      now_ms,
    ),
    fake(
      7,
      outlook,
      "Outlook",
      &[
        "Priya Novak",
        "Quarterly planning notes",
        "Hi all, attached are the notes from Tuesday.",
      ],
      None,
      95,
      now_ms,
    ),
    fake(
      8,
      outlook,
      "Outlook",
      &[
        "Priya Novak",
        "Re: Offsite dates",
        "The second week of March works best.",
      ],
      None,
      2000,
      now_ms,
    ),
    fake(
      9,
      outlook,
      "Outlook",
      &[
        "Tom Reyes",
        "Badge photo reminder",
        "Please upload a photo before Friday.",
      ],
      None,
      1500,
      now_ms,
    ),
    fake(
      14,
      outlook,
      "Outlook",
      &[
        "Tom Reyes",
        "RE: Offsite dates",
        "March is great for me too.\nGet Outlook for iOS\n\
         ________________________________\n\
         From: Priya Novak\nSent: Monday",
      ],
      None,
      1900,
      now_ms,
    ),
    fake(
      15,
      outlook,
      "Outlook",
      &["Design sync", "Microsoft Teams Meeting", "In 5 minutes"],
      Some("notificationType=EventReminder&buttonId=Click&itemId=DEMO"),
      3,
      now_ms,
    ),
    fake(
      10,
      "Demo.Codex",
      "Codex",
      &[
        "Task finished",
        "Refactor workspace layout (3 files changed)",
      ],
      None,
      42,
      now_ms,
    ),
    fake(
      11,
      "Demo.Terminal",
      "Terminal",
      &["Command finished", "cargo build --release (exit 0)"],
      None,
      49,
      now_ms,
    ),
    fake(
      12,
      "Windows.SystemToast.SecurityAndMaintenance",
      "Security",
      &["Scan complete", "No threats found."],
      None,
      3000,
      now_ms,
    ),
    fake(
      13,
      "DellInc.DemoUpdate",
      "Updates",
      &["Updates will install tonight"],
      None,
      4000,
      now_ms,
    ),
  ]
}

/// Returns a made-up conversation for a demo mail: three earlier
/// messages (one from the user) and the toast's own, newest, with a long
/// body and quoted history.
#[must_use]
pub fn thread(query: &MailQuery) -> ThreadState {
  let hour = 60 * 60 * 1000;
  let at = |hours_before: i64| query.time_ms - hours_before * hour;
  let history = "\n\n________________________________\n\
                 From: Priya Novak\nSent: Monday\nSubject: Offsite dates\n\n\
                 Earlier text of the conversation.";
  let long = "Here is the full plan, which a toast could never show.\n\n\
              1. Travel on the Monday morning; the venue opens at ten.\n\
              2. Two working days with the whole team, one for planning \
              and one for demos.\n\
              3. A shared dinner on the Tuesday evening.\n\n\
              Let me know by Friday if any of this does not work for you, \
              so I can book the rooms in time.\n\nThanks,";
  // The newest mail also has an HTML form, so its headings and link
  // text show as Outlook would give them.
  let html = format!(
    "<div style=\"font-size:15px\">\
     <p style=\"font-size:28px;font-weight:bold\">Offsite plan</p>\
     <p>Here is the full plan, which a toast could never show.</p>\
     <h3>Schedule</h3>\
     <ul><li>Travel on the Monday morning; the venue opens at ten.</li>\
     <li>Two working days with the whole team, one for planning and one \
     for demos.</li>\
     <li>A shared dinner on the Tuesday evening.</li></ul>\
     <p><b>Where</b></p>\
     <p>The venue is on <a href=\"https://example.com/venue\">the map</a>. \
     Let me know by Friday if any of this does not work for you.</p>\
     <p>Thanks,<br>{}</p>\
     <div id=\"divRplyFwdMsg\"><p>From: Priya Novak</p></div>\
     <p>Earlier text of the conversation.</p></div>",
    query.sender
  );

  ThreadState::Ready {
    messages: vec![
      MailMessage::new(
        "Priya Novak".to_string(),
        false,
        at(30),
        "Which week works for the offsite? March or April?",
      ),
      MailMessage::new(
        "Sam Lee".to_string(),
        true,
        at(26),
        &format!("March works for me.{history}"),
      ),
      MailMessage::new(
        "Bo Sample".to_string(),
        false,
        at(5),
        &format!("Same here, the second week if possible.{history}"),
      ),
      MailMessage::new(
        query.sender.clone(),
        false,
        query.time_ms,
        &format!("{long}\n{}{history}", query.sender),
      )
      .with_html(&html),
    ],
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{
    badges::BadgeTracker,
    mail_html::BlockKind,
    view::{build_groups, Arrangement},
  };

  #[test]
  fn demo_data_groups_cleanly() {
    let groups = build_groups(
      &notifications(10_000_000),
      &BadgeTracker::new(),
      Arrangement::default(),
    );
    assert_eq!(groups.len(), 11);
    assert_eq!(groups.iter().filter(|g| g.low).count(), 2);

    let offsite = groups
      .iter()
      .find(|g| g.title == "Offsite dates")
      .expect("conversation");
    assert_eq!(offsite.people, ["Tom Reyes", "Priya Novak"]);
    assert!(groups.iter().any(|g| g.sub.as_deref() == Some("Reminders")));
  }

  #[test]
  fn demo_thread_has_a_formatted_mail() {
    let query = MailQuery {
      id: 1,
      sender: "Tom Reyes".to_string(),
      subject: "Offsite dates".to_string(),
      time_ms: 10_000_000,
    };
    let ThreadState::Ready { messages } = thread(&query) else {
      panic!("demo thread is ready");
    };
    let newest = messages.last().expect("messages");
    let kinds: Vec<_> = newest.blocks.iter().map(|b| b.kind).collect();
    assert_eq!(
      kinds,
      [
        BlockKind::H1,
        BlockKind::P,
        BlockKind::H2,
        BlockKind::Li,
        BlockKind::Li,
        BlockKind::Li,
        BlockKind::H2,
        BlockKind::P,
        BlockKind::P,
      ]
    );
    assert!(newest
      .quoted_blocks
      .iter()
      .any(|b| b.text().contains("Earlier text")));
  }
}
