//! Mail helpers: conversation subjects and the new text of a message.
//!
//! Mail toasts carry no conversation ID, so messages are put into a
//! conversation by subject, without reply and forward prefixes.

use std::{fmt, sync::LazyLock};

use regex::Regex;
use serde::Serialize;

use crate::mail_html::Block;

/// Matches the reply and forward prefixes mail apps put before a
/// subject, in several languages, and `[External]` tags; repeated
/// prefixes (`RE: FW: …`) match as one.
static PREFIXES: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(
    r"(?i)^(?:\s*(?:(?:re|fwd?|aw|wg|sv|vs|rv|tr|antw|res|enc)(?:\[\d{1,3}\])?\s*[:：]|\[external\]|external:))+\s*",
  )
  .expect("valid regex")
});

/// Lines from which the rest of a message is quoted history.
pub(crate) static QUOTE_START: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(
    r"(?i)^(?:_{8,}|-{2,}\s*original message\s*-{2,}|(?:from|de|von|da|van):\s+\S.*|on\s.{4,200}\swrote:)$",
  )
  .expect("valid regex")
});

/// Lines mail apps add as a signature.
pub(crate) static SIGNATURE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(
    r"(?i)^(?:get outlook for (?:ios|android|windows|mac)|sent from (?:my )?(?:iphone|ipad|android|phone|mobile|outlook|mail for windows)\b.*)$",
  )
  .expect("valid regex")
});

/// Returns a subject without reply and forward prefixes, with
/// whitespace collapsed.
///
/// # Example usage
///
/// ```ignore
/// assert_eq!(thread_subject("RE: FW:  Plan"), "Plan");
/// ```
#[must_use]
pub fn thread_subject(subject: &str) -> String {
  let stripped = PREFIXES.replace(subject.trim(), "");
  stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Returns the key messages of one conversation share: the subject
/// without prefixes, lowercased.
///
/// Returns `None` when nothing is left of the subject.
#[must_use]
pub fn thread_key(subject: &str) -> Option<String> {
  let subject = thread_subject(subject).to_lowercase();
  (!subject.is_empty()).then_some(subject)
}

/// Returns the new text of a mail preview: signature lines and the
/// quoted history (from a `From:` header, a separator line or "On …
/// wrote:") are left out.
///
/// Returns the trimmed original when nothing would be left.
#[must_use]
pub fn new_text(body: &str) -> String {
  split_body(body).0
}

/// Splits a mail body into its new text (without signature lines) and
/// the quoted history below it, each with at most one blank line
/// between paragraphs.
///
/// When nothing would be left of the new text, it is the whole body
/// and nothing is quoted.
#[must_use]
pub fn split_body(body: &str) -> (String, String) {
  let mut new: Vec<&str> = Vec::new();
  let mut quoted: Vec<&str> = Vec::new();

  for line in body.lines() {
    let trimmed = line.trim();
    let in_quote = !quoted.is_empty() || QUOTE_START.is_match(trimmed);
    let lines = if in_quote { &mut quoted } else { &mut new };

    if !in_quote && SIGNATURE.is_match(trimmed) {
      continue;
    }
    // One blank line at most between paragraphs.
    if trimmed.is_empty()
      && lines.last().is_none_or(|last: &&str| last.is_empty())
    {
      continue;
    }
    lines.push(if in_quote { line.trim_end() } else { trimmed });
  }

  let join = |mut lines: Vec<&str>| {
    while lines.last().is_some_and(|last| last.trim().is_empty()) {
      lines.pop();
    }
    lines.join("\n")
  };

  let new = join(new);
  if new.is_empty() {
    (body.trim().to_string(), String::new())
  } else {
    (new, join(quoted))
  }
}

/// Longest body kept per message, in characters.
pub const MAX_BODY_CHARS: usize = 20_000;

/// Most messages kept per conversation (the newest).
pub const MAX_THREAD_MESSAGES: usize = 30;

/// One message of a mail conversation, read from the mail app.
///
/// Its `Debug` form leaves the sender and text out, so it is safe to
/// log.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailMessage {
  /// Sender's display name.
  pub sender: String,
  /// Whether the user sent it.
  pub from_me: bool,
  /// When it was received (or sent), in milliseconds since the Unix
  /// epoch.
  pub time_ms: i64,
  /// Its new text.
  pub body: String,
  /// The history it quotes, shown on request.
  pub quoted: String,
  /// Whether the mail server marked it as from outside the
  /// organization (its warning line is left out of the text).
  pub external: bool,
  /// Its new text with its structure (headings, lists, links), when it
  /// has an HTML form; the page shows this over `body`.
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub blocks: Vec<Block>,
  /// The quoted history with its structure.
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub quoted_blocks: Vec<Block>,
}

impl MailMessage {
  /// Builds a message from a full plain-text body, cut to
  /// `MAX_BODY_CHARS`, with safe-link redirects unwrapped and warning
  /// lines taken out, split into new text and quoted history.
  #[must_use]
  pub fn new(
    sender: String,
    from_me: bool,
    time_ms: i64,
    body: &str,
  ) -> Self {
    let body = match body.char_indices().nth(MAX_BODY_CHARS) {
      Some((end, _)) => &body[..end],
      None => body,
    };
    let body = unwrap_safe_links(body);
    let (body, external) = strip_banners(&body);
    let (body, quoted) = split_body(&body);
    Self {
      sender,
      from_me,
      time_ms,
      body,
      quoted,
      external,
      blocks: Vec::new(),
      quoted_blocks: Vec::new(),
    }
  }

  /// Adds the structure of the mail's HTML form, when it has readable
  /// text.
  #[must_use]
  pub fn with_html(mut self, html: &str) -> Self {
    if let Some(rich) = crate::mail_html::convert(html) {
      self.external |= rich.external;
      self.blocks = rich.blocks;
      self.quoted_blocks = rich.quoted;
    }
    self
  }
}

/// Matches Microsoft Defender "safe links": redirects that wrap every
/// link of a mail.
static SAFE_LINK: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(
    r"(?i)https?://[a-z0-9-]+(?:\.[a-z0-9-]+)*\.safelinks\.protection\.outlook\.com/?\?[^\s<>]*",
  )
  .expect("valid regex")
});

/// Replaces safe-link redirects with the links they wrap; a redirect
/// that wraps no web link is kept.
#[must_use]
pub fn unwrap_safe_links(text: &str) -> String {
  SAFE_LINK
    .replace_all(text, |caps: &regex::Captures<'_>| {
      let link = &caps[0];
      let query = link.split_once('?').map_or("", |(_, query)| query);
      url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == "url")
        .map(|(_, target)| target.into_owned())
        .filter(|target| {
          url::Url::parse(target)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
        })
        .unwrap_or_else(|| link.to_string())
    })
    .into_owned()
}

/// Longest warning line mail servers put at the top of outside mail.
const MAX_BANNER_CHARS: usize = 250;

/// Tells whether `line` is a warning line mail servers put at the top
/// of a mail: "External email: Use caution opening links or
/// attachments" (and the like) for mail from outside the organization,
/// or Outlook's "You don't often get email from …" tip.
///
/// Returns `Some(true)` for an outside-mail warning, `Some(false)` for
/// the tip, `None` for anything else.
#[must_use]
pub fn is_banner(line: &str) -> Option<bool> {
  let line = line.trim();
  if line.chars().count() > MAX_BANNER_CHARS {
    return None;
  }

  let lower = line.to_lowercase();
  if lower.starts_with("you don't often get email from")
    || lower.starts_with("you don’t often get email from")
  {
    return Some(false);
  }

  let opener = ["external", "[external]", "caution", "[caution]"]
    .iter()
    .any(|start| lower.starts_with(start));
  let external = opener
    && (lower.contains("caution")
      || lower.contains("originated outside")
      || lower.contains("outside of the organization")
      || lower.contains("outside your organization"));
  external.then_some(true)
}

/// Takes out the warning lines at the top of a mail (see `is_banner`).
///
/// Returns the rest of the body and whether one was an outside-mail
/// warning.
#[must_use]
pub fn strip_banners(body: &str) -> (String, bool) {
  let mut lines: Vec<&str> = body.lines().collect();
  let mut external = false;
  while let Some(first) =
    lines.iter().position(|line| !line.trim().is_empty())
  {
    let Some(outside) = is_banner(lines[first]) else {
      break;
    };
    external |= outside;
    lines.drain(..=first);
  }
  (lines.join("\n"), external)
}

/// Puts a conversation's messages in order, oldest first, without
/// copies (the same message filed in two folders), keeping the newest
/// `MAX_THREAD_MESSAGES`.
#[must_use]
pub fn order_thread(mut messages: Vec<MailMessage>) -> Vec<MailMessage> {
  messages.sort_by_key(|message| message.time_ms);
  messages.dedup_by(|later, earlier| later == earlier);
  let extra = messages.len().saturating_sub(MAX_THREAD_MESSAGES);
  messages.drain(..extra);
  messages
}

/// What is known of a mail's whole conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum ThreadState {
  /// Being read from the mail app.
  Loading,
  /// Read: the messages, oldest first.
  Ready {
    /// Messages, oldest first.
    messages: Vec<MailMessage>,
  },
  /// The mail is not in the mail app's store (yet).
  Missing,
  /// The mail app cannot be read.
  Failed {
    /// Why, for the user.
    reason: String,
  },
}

impl fmt::Debug for MailMessage {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("MailMessage")
      .field("from_me", &self.from_me)
      .field("time_ms", &self.time_ms)
      .field("body_chars", &self.body.chars().count())
      .field("quoted_chars", &self.quoted.chars().count())
      .finish_non_exhaustive()
  }
}

/// A mail toast to look up in the mail app.
///
/// Its `Debug` form leaves the sender and subject out, so it is safe to
/// log.
#[derive(Clone, PartialEq, Eq)]
pub struct MailQuery {
  /// Notification ID.
  pub id: u32,
  /// Sender's display name, as the toast shows it.
  pub sender: String,
  /// Subject, as the toast shows it.
  pub subject: String,
  /// When the toast arrived, in milliseconds since the Unix epoch.
  pub time_ms: i64,
}

impl fmt::Debug for MailQuery {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("MailQuery")
      .field("id", &self.id)
      .field("time_ms", &self.time_ms)
      .finish_non_exhaustive()
  }
}

/// Furthest a mail's time may be from its toast's to be its mail.
const MATCH_WINDOW_MS: i64 = 36 * 60 * 60 * 1000;

/// Picks the mail a toast is about among mails with its subject, given
/// as `(sender, received time)`: within 36 hours, the same sender (case
/// ignored) first, then the closest in time.
///
/// A mail from another name still counts (a delegate or a list may send
/// it under a different name): with the same subject and time, it is in
/// the same conversation.
///
/// Returns its index.
#[must_use]
pub fn best_match(
  candidates: &[(String, i64)],
  query: &MailQuery,
) -> Option<usize> {
  candidates
    .iter()
    .enumerate()
    .filter(|(_, (_, time))| {
      (time - query.time_ms).abs() <= MATCH_WINDOW_MS
    })
    .min_by_key(|(_, (sender, time))| {
      let other_sender =
        !sender.trim().eq_ignore_ascii_case(query.sender.trim());
      (other_sender, (time - query.time_ms).abs())
    })
    .map(|(index, _)| index)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn strips_reply_and_forward_prefixes() {
    assert_eq!(thread_subject("RE: Plan"), "Plan");
    assert_eq!(thread_subject("Re: FW:  Fwd: the   plan "), "the plan");
    assert_eq!(thread_subject("[External] RE: Plan"), "Plan");
    assert_eq!(thread_subject("AW: WG: Plan"), "Plan");
    assert_eq!(thread_subject("Re[2]: Plan"), "Plan");
    assert_eq!(thread_subject("Plan: next steps"), "Plan: next steps");
    assert_eq!(thread_subject("Release notes"), "Release notes");
    assert_eq!(thread_subject("Revised plan"), "Revised plan");
  }

  #[test]
  fn thread_keys_match_across_replies() {
    assert_eq!(
      thread_key("Offsite dates"),
      thread_key("RE: offsite  DATES")
    );
    assert_ne!(thread_key("Offsite dates"), thread_key("Offsite plan"));
    assert_eq!(thread_key("RE: "), None);
    assert_eq!(thread_key(""), None);
  }

  #[test]
  fn keeps_only_the_new_text() {
    let body = "Sounds good, see you there!\nGet Outlook for iOS\n\
                ________________________________\n\
                From: Sam Lee <sam@example.com>\nSent: Friday\nTo: Ann";
    assert_eq!(new_text(body), "Sounds good, see you there!");

    let body =
      "Thanks!\n\nOn Tue, 3 Mar 2026 at 10:00, Sam Lee wrote:\n> hi";
    assert_eq!(new_text(body), "Thanks!");

    let body = "One\n\n\n\nTwo\nSent from my iPhone\n";
    assert_eq!(new_text(body), "One\n\nTwo");

    let body = "-----Original Message-----\nFrom: Sam Lee";
    assert_eq!(new_text(body), body);
  }

  #[test]
  fn quoted_headers_must_start_a_line() {
    let body = "Notes from: the offsite\nFrom: Sam Lee";
    assert_eq!(new_text(body), "Notes from: the offsite");
    assert_eq!(
      new_text("The From: field is wrong"),
      "The From: field is wrong"
    );
  }

  #[test]
  fn splits_full_bodies() {
    let body = "Thanks, both!\r\n\r\nSam\r\n\
                ________________________________\r\n\
                From: Ann Example\r\nSent: Monday\r\n\r\n\r\n> earlier\r\n";
    let (new, quoted) = split_body(body);
    assert_eq!(new, "Thanks, both!\n\nSam");
    assert_eq!(
      quoted,
      "________________________________\nFrom: Ann Example\nSent: Monday\n\n> earlier"
    );

    assert_eq!(
      split_body("Just this"),
      ("Just this".into(), String::new())
    );
  }

  #[test]
  fn messages_are_cut_and_split() {
    let long = "a".repeat(MAX_BODY_CHARS + 10);
    let message = MailMessage::new("Ann Example".into(), false, 5, &long);
    assert_eq!(message.body.chars().count(), MAX_BODY_CHARS);

    let message = MailMessage::new(
      "Ann Example".into(),
      true,
      5,
      "Hi\nFrom: Bo Sample",
    );
    assert_eq!(
      (message.body.as_str(), message.quoted.as_str()),
      ("Hi", "From: Bo Sample")
    );
  }

  #[test]
  fn unwraps_safe_links() {
    let wrapped = "See the portal (portal.example.com \
      <https://nam11.safelinks.protection.outlook.com/?url=https%3A%2F%2Fportal.example.com%2Fa%3Fb%3D1&data=05%7C02&reserved=0> )";
    assert_eq!(
      unwrap_safe_links(wrapped),
      "See the portal (portal.example.com <https://portal.example.com/a?b=1> )"
    );

    let not_web = "https://eur01.safelinks.protection.outlook.com/?url=javascript%3Aalert(1)&data=1";
    assert_eq!(unwrap_safe_links(not_web), not_web, "only web links");
    assert_eq!(
      unwrap_safe_links("https://example.com/?url=x"),
      "https://example.com/?url=x"
    );
  }

  #[test]
  fn takes_out_external_warnings() {
    let body = "\r\nExternal email: Use caution opening links or attachments\r\n\r\nHello Sam,";
    assert_eq!(strip_banners(body), ("\nHello Sam,".to_string(), true));

    let message = MailMessage::new("Ann Example".into(), false, 1, body);
    assert!(message.external);
    assert_eq!(message.body, "Hello Sam,");

    let caution =
      "CAUTION: This email originated outside of the organization.\nHi";
    assert_eq!(strip_banners(caution), ("Hi".to_string(), true));

    let normal =
      "We have an external caution sign to order.\nThat is all.";
    assert!(!strip_banners(normal).1, "a sentence about it");
    assert!(
      !strip_banners("Hello\nExternal email: use caution").1,
      "not first"
    );

    let both = "You don't often get email from a@example.com. Learn why this \
                is important <https://aka.ms/x>\nExternal email: Use caution\nHi";
    assert_eq!(strip_banners(both), ("Hi".to_string(), true));
    let tip_only = "You don't often get email from a@example.com.\nHi";
    assert_eq!(strip_banners(tip_only), ("Hi".to_string(), false));
  }

  #[test]
  fn debug_forms_leave_content_out() {
    let message =
      MailMessage::new("Ann Example".into(), false, 5, "Secret plan");
    let query = MailQuery {
      id: 3,
      sender: "Ann Example".into(),
      subject: "Secret plan".into(),
      time_ms: 5,
    };
    let state = ThreadState::Ready {
      messages: vec![message],
    };
    for text in [format!("{state:?}"), format!("{query:?}")] {
      assert!(!text.contains("Ann") && !text.contains("Secret"), "{text}");
    }
  }

  #[test]
  fn orders_threads_without_copies() {
    let message =
      |time| MailMessage::new("Ann Example".into(), false, time, "Hi");
    let ordered =
      order_thread(vec![message(3), message(1), message(3), message(2)]);
    let times: Vec<i64> =
      ordered.iter().map(|message| message.time_ms).collect();
    assert_eq!(times, [1, 2, 3]);

    let long = (0..40).map(message).collect();
    let kept = order_thread(long);
    assert_eq!(kept.len(), MAX_THREAD_MESSAGES);
    assert_eq!(
      kept.first().map(|message| message.time_ms),
      Some(10),
      "newest kept"
    );
  }

  #[test]
  fn matches_the_toasts_mail() {
    let hour = 60 * 60 * 1000;
    let query = MailQuery {
      id: 1,
      sender: "Ann Example".into(),
      subject: "Plan".into(),
      time_ms: 100 * hour,
    };
    let candidates = vec![
      ("Bo Sample".to_string(), 100 * hour),
      ("ann example".to_string(), 90 * hour),
      ("Ann Example".to_string(), 99 * hour),
      ("Ann Example".to_string(), 10 * hour),
    ];
    assert_eq!(best_match(&candidates, &query), Some(2));
    assert_eq!(
      best_match(&candidates[..1], &query),
      Some(0),
      "other name"
    );
    assert_eq!(best_match(&candidates[3..], &query), None, "too old");
    assert_eq!(best_match(&[], &query), None);
  }

  #[test]
  fn handles_big_previews_quickly() {
    let body =
      format!("{}\n{}", "a ".repeat(100_000), " ".repeat(100_000));
    let started = std::time::Instant::now();
    let _ = new_text(&body);
    let _ = thread_subject(&"re: ".repeat(50_000));
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
  }
}
