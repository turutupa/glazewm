//! Mail helpers: conversation subjects and the new text of a message.
//!
//! Mail toasts carry no conversation ID, so messages are put into a
//! conversation by subject, without reply and forward prefixes.

use std::sync::LazyLock;

use regex::Regex;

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
static QUOTE_START: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(
    r"(?i)^(?:_{8,}|-{2,}\s*original message\s*-{2,}|(?:from|de|von|da|van):\s+\S.*|on\s.{4,200}\swrote:)$",
  )
  .expect("valid regex")
});

/// Lines mail apps add as a signature.
static SIGNATURE: LazyLock<Regex> = LazyLock::new(|| {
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
  let mut lines: Vec<&str> = Vec::new();

  for line in body.lines() {
    let trimmed = line.trim();
    if QUOTE_START.is_match(trimmed) {
      break;
    }
    if SIGNATURE.is_match(trimmed) {
      continue;
    }
    // One blank line at most between paragraphs.
    if trimmed.is_empty()
      && lines.last().is_none_or(|last| last.is_empty())
    {
      continue;
    }
    lines.push(trimmed);
  }

  while lines.last().is_some_and(|last| last.is_empty()) {
    lines.pop();
  }

  if lines.is_empty() {
    body.trim().to_string()
  } else {
    lines.join("\n")
  }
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
  fn handles_big_previews_quickly() {
    let body =
      format!("{}\n{}", "a ".repeat(100_000), " ".repeat(100_000));
    let started = std::time::Instant::now();
    let _ = new_text(&body);
    let _ = thread_subject(&"re: ".repeat(50_000));
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
  }
}
