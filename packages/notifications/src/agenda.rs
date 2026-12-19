//! The day's meetings for the Today panel, read from the user's calendar
//! (opt-in), and the date arithmetic the read needs.
//!
//! Meeting titles, places and links are never logged: the `Debug` forms
//! show times and counts only.

use std::{fmt, ops::Not, sync::LazyLock};

use regex::Regex;
use serde::Serialize;
use url::Url;

use crate::mail::unwrap_safe_links;

/// Days read from the calendar: today and tomorrow.
pub const AGENDA_DAYS: i64 = 2;

/// Most meetings kept.
pub const MAX_MEETINGS: usize = 60;

/// Longest title kept, in characters.
const MAX_TITLE_CHARS: usize = 200;

/// Longest place kept, in characters.
const MAX_LOCATION_CHARS: usize = 120;

/// How much of a meeting's text is searched for its join link, in bytes.
const MAX_SCAN_BYTES: usize = 64 * 1024;

/// A meeting (or other calendar entry) of the day.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Meeting {
  /// Its subject.
  pub title: String,
  /// When it starts, in milliseconds since the Unix epoch.
  pub start_ms: i64,
  /// When it ends, in milliseconds since the Unix epoch.
  pub end_ms: i64,
  /// Where it is held, as the invite says.
  #[serde(skip_serializing_if = "String::is_empty")]
  pub location: String,
  /// The link that joins it online (Teams, Zoom, Meet, Webex, Chime).
  #[serde(skip_serializing_if = "Option::is_none")]
  pub join_url: Option<String>,
  /// Whether it lasts whole days.
  #[serde(skip_serializing_if = "Not::not")]
  pub all_day: bool,
  /// Whether the user accepted it only tentatively.
  #[serde(skip_serializing_if = "Not::not")]
  pub tentative: bool,
  /// Whether it leaves the user free (shown as free time).
  #[serde(skip_serializing_if = "Not::not")]
  pub free: bool,
}

impl fmt::Debug for Meeting {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Meeting")
      .field("start_ms", &self.start_ms)
      .field("end_ms", &self.end_ms)
      .field("all_day", &self.all_day)
      .finish_non_exhaustive()
  }
}

/// What was read of the user's day.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum AgendaState {
  /// The calendar was read.
  #[serde(rename_all = "camelCase")]
  Ready {
    /// Today's and tomorrow's meetings, by start time.
    meetings: Vec<Meeting>,
    /// When it was read, in milliseconds since the Unix epoch.
    read_ms: i64,
  },
  /// The calendar cannot be read.
  Failed {
    /// Why, for the user.
    reason: String,
  },
}

impl fmt::Debug for AgendaState {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Ready { meetings, read_ms } => f
        .debug_struct("Ready")
        .field("meetings", &meetings.len())
        .field("read_ms", read_ms)
        .finish(),
      Self::Failed { .. } => f.write_str("Failed"),
    }
  }
}

/// A calendar day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Date {
  /// The year.
  pub year: i32,
  /// The month, 1 to 12.
  pub month: u32,
  /// The day of the month, 1 to 31.
  pub day: u32,
}

impl Date {
  /// The day `days` later (earlier when negative).
  #[must_use]
  pub fn add_days(self, days: i64) -> Self {
    civil_from_days(days_from_civil(self) + days)
  }
}

/// Days from 1970-01-01 to `day`, in the proleptic Gregorian calendar.
fn days_from_civil(day: Date) -> i64 {
  let month = i64::from(day.month);
  let year = i64::from(day.year) - i64::from(month <= 2);
  let era = year.div_euclid(400);
  let year_of_era = year - era * 400;
  let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2)
    / 5
    + i64::from(day.day)
    - 1;
  let day_of_era =
    year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
  era * 146_097 + day_of_era - 719_468
}

/// The day `days` after 1970-01-01, in the proleptic Gregorian calendar.
fn civil_from_days(days: i64) -> Date {
  let days = days + 719_468;
  let era = days.div_euclid(146_097);
  let day_of_era = days - era * 146_097;
  let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524
    - day_of_era / 146_096)
    / 365;
  let day_of_year =
    day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
  let shifted_month = (5 * day_of_year + 2) / 153;
  let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
  let month = if shifted_month < 10 {
    shifted_month + 3
  } else {
    shifted_month - 9
  };
  let year = year_of_era + era * 400 + i64::from(month <= 2);

  Date {
    year: i32::try_from(year).unwrap_or(i32::MAX),
    month: u32::try_from(month).unwrap_or(1),
    day: u32::try_from(day).unwrap_or(1),
  }
}

/// Puts meetings in order (start, then end, then title) without copies,
/// keeping those that overlap `from_ms..to_ms`, at most `MAX_MEETINGS`.
///
/// A meeting without length counts when it starts in the range.
#[must_use]
pub fn order_agenda(
  mut meetings: Vec<Meeting>,
  from_ms: i64,
  to_ms: i64,
) -> Vec<Meeting> {
  meetings.retain(|meeting| {
    meeting.start_ms < to_ms
      && (meeting.end_ms > from_ms
        || (meeting.end_ms <= meeting.start_ms
          && meeting.start_ms >= from_ms))
  });
  meetings.sort_by(|a, b| {
    (a.start_ms, a.end_ms, &a.title).cmp(&(b.start_ms, b.end_ms, &b.title))
  });
  meetings.dedup();
  meetings.truncate(MAX_MEETINGS);
  meetings
}

/// A meeting's title as shown: one line, at most `MAX_TITLE_CHARS`.
#[must_use]
pub fn clean_title(title: &str) -> String {
  clip(title, MAX_TITLE_CHARS)
}

/// A meeting's place as shown: one line, at most `MAX_LOCATION_CHARS`.
#[must_use]
pub fn clean_location(location: &str) -> String {
  clip(location, MAX_LOCATION_CHARS)
}

/// Collapses whitespace to single spaces and cuts the text at `max`
/// characters, marking the cut with "…".
fn clip(text: &str, max: usize) -> String {
  let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
  if line.chars().count() <= max {
    return line;
  }
  let mut cut: String = line.chars().take(max.saturating_sub(1)).collect();
  cut.push('…');
  cut
}

/// Matches web links in a meeting's text.
static WEB_LINK: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r#"(?i)https?://[^\s<>"'\[\]]+"#).expect("valid regex")
});

/// Finds the link that joins an online meeting: in its place first,
/// then in its text (only the first `MAX_SCAN_BYTES`). Safe-link
/// redirects are unwrapped.
#[must_use]
pub fn join_link(location: &str, body: &str) -> Option<String> {
  let mut end = body.len().min(MAX_SCAN_BYTES);
  while !body.is_char_boundary(end) {
    end -= 1;
  }

  [location, &body[..end]].into_iter().find_map(|text| {
    let text = unwrap_safe_links(text);
    WEB_LINK.find_iter(&text).find_map(|found| {
      let link = found
        .as_str()
        .trim_end_matches(['.', ',', ';', ':', ')', '!', '?']);
      let url = Url::parse(link).ok()?;
      is_join_link(&url).then(|| url.to_string())
    })
  })
}

/// Whether a link joins an online meeting of a known service.
fn is_join_link(url: &Url) -> bool {
  if !matches!(url.scheme(), "http" | "https") {
    return false;
  }
  let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
    return false;
  };
  let path = url.path().to_ascii_lowercase();
  let under =
    |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));

  match host.as_str() {
    "teams.microsoft.com" => {
      path.starts_with("/l/meetup-join/") || path.starts_with("/meet/")
    }
    "teams.live.com" => path.starts_with("/meet/"),
    "meet.google.com" => path.len() > 1,
    _ if under("zoom.us") => ["/j/", "/my/", "/w/", "/s/"]
      .iter()
      .any(|prefix| path.starts_with(prefix)),
    _ if under("webex.com") => {
      path.contains("/j.php")
        || path.starts_with("/meet/")
        || path.starts_with("/join/")
        || path.contains("/joinservice/")
    }
    _ if under("chime.aws") => path.len() > 1,
    _ => false,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn meeting(title: &str, start_ms: i64, end_ms: i64) -> Meeting {
    Meeting {
      title: title.to_string(),
      start_ms,
      end_ms,
      location: String::new(),
      join_url: None,
      all_day: false,
      tentative: false,
      free: false,
    }
  }

  #[test]
  fn counts_days_across_months_years_and_leap_days() {
    let day = |year, month, day| Date { year, month, day };
    assert_eq!(days_from_civil(day(1970, 1, 1)), 0);
    assert_eq!(civil_from_days(0), day(1970, 1, 1));
    assert_eq!(day(2026, 12, 31).add_days(1), day(2027, 1, 1));
    assert_eq!(day(2028, 2, 28).add_days(1), day(2028, 2, 29));
    assert_eq!(day(2027, 2, 28).add_days(1), day(2027, 3, 1));
    assert_eq!(day(2100, 2, 28).add_days(1), day(2100, 3, 1));
    assert_eq!(day(2000, 2, 28).add_days(1), day(2000, 2, 29));
    assert_eq!(day(2026, 3, 1).add_days(-1), day(2026, 2, 28));
    assert_eq!(day(1969, 12, 31).add_days(AGENDA_DAYS), day(1970, 1, 2));
    for days in -800_000..800_000 {
      assert_eq!(days_from_civil(civil_from_days(days)), days);
    }
  }

  #[test]
  fn orders_and_bounds_the_agenda() {
    let hour = 3_600_000;
    let from = 100 * hour;
    let to = from + 48 * hour;
    let list = vec![
      meeting("Late", from + 30 * hour, from + 31 * hour),
      meeting("Yesterday", from - 2 * hour, from - hour),
      meeting("Overnight", from - hour, from + hour),
      meeting("Standup", from + 9 * hour, from + 10 * hour),
      meeting("Standup", from + 9 * hour, from + 10 * hour),
      meeting("Day after", to, to + hour),
      meeting("Marker", from + 12 * hour, from + 12 * hour),
      meeting("Marker before", from - hour, from - hour),
    ];
    let titles: Vec<String> = order_agenda(list, from, to)
      .into_iter()
      .map(|m| m.title)
      .collect();
    assert_eq!(titles, ["Overnight", "Standup", "Marker", "Late"]);

    let many = (0..MAX_MEETINGS + 10)
      .map(|i| {
        let start = from + i64::try_from(i).expect("small") * 60_000;
        meeting("Slot", start, start + 60_000)
      })
      .collect();
    assert_eq!(order_agenda(many, from, to).len(), MAX_MEETINGS);
  }

  #[test]
  fn finds_join_links() {
    let teams = "https://teams.microsoft.com/l/meetup-join/19%3ameeting_abc%40thread.v2/0?context=%7b%7d";
    assert_eq!(
      join_link(
        "Microsoft Teams Meeting",
        &format!("Join the meeting now<{teams}>\nMeeting ID: 1")
      )
      .as_deref(),
      Some(teams)
    );
    assert_eq!(
      join_link("https://example.zoom.us/j/123456?pwd=x.", "").as_deref(),
      Some("https://example.zoom.us/j/123456?pwd=x")
    );
    assert_eq!(
      join_link("Room 4", "Join: https://meet.google.com/abc-defg-hij")
        .as_deref(),
      Some("https://meet.google.com/abc-defg-hij")
    );
    let wrapped = format!(
      "https://eur01.safelinks.protection.outlook.com/?url={}&data=1",
      url::form_urlencoded::byte_serialize(
        "https://example.webex.com/meet/sam".as_bytes()
      )
      .collect::<String>()
    );
    assert_eq!(
      join_link("", &format!("Webex <{wrapped}>")).as_deref(),
      Some("https://example.webex.com/meet/sam")
    );

    for text in [
      "https://teams.microsoft.com/l/channel/19%3a/General",
      "https://zoom.us/pricing",
      "https://notzoom.us/j/1",
      "https://example.com/meet/sam",
      "javascript:alert(1)",
      "ftp://meet.google.com/abc",
    ] {
      assert_eq!(join_link(text, text), None, "{text}");
    }
  }

  #[test]
  fn join_link_search_is_bounded() {
    let filler = "é".repeat(MAX_SCAN_BYTES);
    let body = format!("{filler} https://meet.google.com/abc-defg-hij");
    let started = std::time::Instant::now();
    assert_eq!(join_link("", &body), None, "past the scanned part");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
  }

  #[test]
  fn titles_and_places_are_one_short_line() {
    assert_eq!(clean_title("  Design\n  review \t"), "Design review");
    let long = "x".repeat(MAX_TITLE_CHARS + 5);
    let title = clean_title(&long);
    assert_eq!(title.chars().count(), MAX_TITLE_CHARS);
    assert!(title.ends_with('…'));
    assert_eq!(clean_location("Room 4;\nFloor 2"), "Room 4; Floor 2");
  }

  #[test]
  fn debug_forms_leave_content_out() {
    let mut secret = meeting("Secret plan", 1, 2);
    secret.location = "Secret room".to_string();
    let ready = AgendaState::Ready {
      meetings: vec![secret.clone()],
      read_ms: 5,
    };
    let failed = AgendaState::Failed {
      reason: "Secret".to_string(),
    };
    for text in [
      format!("{secret:?}"),
      format!("{ready:?}"),
      format!("{failed:?}"),
    ] {
      assert!(!text.contains("Secret"), "{text}");
    }
  }

  #[test]
  fn serializes_for_the_page() {
    let mut sync = meeting("Sync", 1, 2);
    sync.join_url = Some("https://meet.google.com/abc".to_string());
    sync.tentative = true;
    let json = serde_json::to_string(&AgendaState::Ready {
      meetings: vec![sync],
      read_ms: 3,
    })
    .expect("json");
    assert_eq!(
      json,
      r#"{"state":"ready","meetings":[{"title":"Sync","startMs":1,"endMs":2,"joinUrl":"https://meet.google.com/abc","tentative":true}],"readMs":3}"#
    );
  }
}
