//! Messages between the page and the backend.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
  agenda::AgendaState, mail::ThreadState, settings::ViewMode,
  themes::ThemeInfo, view::GroupView,
};

/// A message posted by the page with `window.ipc.postMessage`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PageMessage {
  /// The page has loaded and wants the current state.
  Ready,
  /// Open a notification in its app.
  Open {
    /// Notification ID.
    id: u32,
    /// Notifications dealt with by opening it (its conversation), to
    /// dismiss when "clear on open" is on.
    #[serde(default)]
    clear: Vec<u32>,
  },
  /// Open a direct message with a notification's sender (Slack).
  MessageSender {
    /// Notification ID.
    id: u32,
  },
  /// Open a link shown in a message in the default browser.
  OpenLink {
    /// The link; only `http` and `https` are opened.
    url: String,
  },
  /// Allow or block pictures hosted by Slack.
  SetSlackPhotos {
    /// Whether to load them.
    on: bool,
  },
  /// Turn clearing conversations read in Slack on or off.
  SetClearReadInSlack {
    /// Whether to clear them.
    on: bool,
  },
  /// Turn full Outlook mails (read from classic Outlook) on or off.
  SetOutlookFullMail {
    /// Whether to read them.
    on: bool,
  },
  /// Read the whole conversation of an Outlook mail notification.
  LoadThread {
    /// Notification ID.
    id: u32,
  },
  /// Turn the Today panel's meetings (read from the classic Outlook
  /// calendar) on or off.
  SetOutlookToday {
    /// Whether to read them.
    on: bool,
  },
  /// Read the day's meetings again (after a failed read).
  LoadAgenda,
  /// Save the names the user goes by, highlighted when mentioned.
  SetMyNames {
    /// Names, e.g. a first name and a full name.
    names: Vec<String>,
  },
  /// Expand every conversation, or show previews.
  SetExpand {
    /// Whether to expand all.
    expand: bool,
  },
  /// Dismiss notifications.
  Dismiss {
    /// Notification IDs.
    ids: Vec<u32>,
  },
  /// Hide the panel.
  Hide,
  /// Switch between grouped and timeline view.
  SetView {
    /// New view.
    view: ViewMode,
  },
  /// Pick a theme.
  SetTheme {
    /// Theme ID.
    theme: String,
  },
  /// Pin an app section to the top, or unpin it.
  TogglePin {
    /// Section key.
    section: String,
  },
  /// Fold an app section down to its header, or unfold it.
  ToggleCollapse {
    /// Section key.
    section: String,
  },
  /// Set the order of app sections (after a drag).
  SetOrder {
    /// Section keys, top first.
    order: Vec<String>,
  },
  /// The page's background colour changed (theme switch); the window
  /// paints it behind the page.
  SetBackground {
    /// Colour as `#rrggbb`.
    color: String,
  },
}

impl PageMessage {
  /// Parses a message posted by the page.
  pub fn parse(text: &str) -> anyhow::Result<Self> {
    Ok(serde_json::from_str(text)?)
  }
}

/// The system's colours, used by the "Windows" theme.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SystemColors {
  /// Whether apps use dark mode.
  pub dark: bool,
  /// Accent colour as `#rrggbb`.
  pub accent: String,
}

impl Default for SystemColors {
  fn default() -> Self {
    Self {
      dark: true,
      accent: "#8fb3d9".to_string(),
    }
  }
}

/// The whole state the page renders.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(
  clippy::struct_excessive_bools,
  reason = "Independent flags the page reads, not a state machine."
)]
pub struct PageState<'a> {
  /// Notification groups.
  pub groups: &'a [GroupView],
  /// Current view.
  pub view: ViewMode,
  /// Whether every conversation is shown expanded.
  pub expand_all: bool,
  /// Current theme ID.
  pub theme: &'a str,
  /// Themes for the picker.
  pub themes: &'a [ThemeInfo],
  /// CSS rule for the current user theme, if one is picked.
  pub user_css: Option<String>,
  /// System colours for the "Windows" theme.
  pub system: &'a SystemColors,
  /// Short status line (e.g. how updates are received).
  pub status: &'a str,
  /// Whether the status is a problem the user should see (no access,
  /// cannot read), rather than routine information.
  pub status_problem: bool,
  /// App sections folded down to their header.
  pub collapsed: &'a [String],
  /// Whether pictures hosted by Slack are loaded.
  pub slack_photos: bool,
  /// Whether conversations read in Slack are cleared.
  pub clear_read_in_slack: bool,
  /// Whether Outlook mails are read in full from classic Outlook.
  pub outlook_full_mail: bool,
  /// Whole conversations read for Outlook mail notifications, by
  /// notification ID.
  pub threads: BTreeMap<u32, &'a ThreadState>,
  /// Whether the Today panel shows the day's meetings from Outlook.
  pub outlook_today: bool,
  /// The day's meetings as last read, if they were.
  pub agenda: Option<&'a AgendaState>,
  /// Whether the meetings are being read.
  pub agenda_loading: bool,
  /// Names the user goes by, highlighted when mentioned.
  pub my_names: &'a [String],
}

impl PageState<'_> {
  /// Returns the script that hands this state to the page.
  pub fn to_script(&self) -> anyhow::Result<String> {
    let json = serde_json::to_string(self)?;
    Ok(format!("window.glzn && window.glzn.update({json});"))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn parses_page_messages() {
    assert_eq!(
      PageMessage::parse(r#"{"type":"ready"}"#).expect("ready"),
      PageMessage::Ready
    );
    assert_eq!(
      PageMessage::parse(r#"{"type":"dismiss","ids":[1,2]}"#)
        .expect("dismiss"),
      PageMessage::Dismiss { ids: vec![1, 2] }
    );
    assert_eq!(
      PageMessage::parse(r#"{"type":"setView","view":"timeline"}"#)
        .expect("view"),
      PageMessage::SetView {
        view: ViewMode::Timeline
      }
    );
    assert_eq!(
      PageMessage::parse(r#"{"type":"toggleCollapse","section":"slack"}"#)
        .expect("collapse"),
      PageMessage::ToggleCollapse {
        section: "slack".to_string()
      }
    );
    assert_eq!(
      PageMessage::parse(r#"{"type":"loadThread","id":7}"#)
        .expect("thread"),
      PageMessage::LoadThread { id: 7 }
    );
    assert_eq!(
      PageMessage::parse(r#"{"type":"setOutlookToday","on":true}"#)
        .expect("today"),
      PageMessage::SetOutlookToday { on: true }
    );
    assert_eq!(
      PageMessage::parse(r#"{"type":"loadAgenda"}"#).expect("agenda"),
      PageMessage::LoadAgenda
    );
    assert!(PageMessage::parse(r#"{"type":"format","disk":"C"}"#).is_err());
  }

  #[test]
  fn state_script_is_a_single_call() {
    let system = SystemColors::default();
    let state = PageState {
      groups: &[],
      view: ViewMode::Grouped,
      expand_all: false,
      theme: "nord",
      themes: &[],
      user_css: None,
      system: &system,
      status: "ok",
      status_problem: false,
      collapsed: &[],
      slack_photos: false,
      clear_read_in_slack: true,
      outlook_full_mail: false,
      threads: BTreeMap::from([(7, &ThreadState::Loading)]),
      outlook_today: true,
      agenda: None,
      agenda_loading: true,
      my_names: &[],
    };
    let script = state.to_script().expect("script");
    assert!(script.starts_with("window.glzn && window.glzn.update({"));
    assert!(script.contains("\"view\":\"grouped\""));
    assert!(script.contains("\"threads\":{\"7\":{\"state\":\"loading\"}}"));
    assert!(script.contains("\"agenda\":null,\"agendaLoading\":true"));
    assert!(script.ends_with(");"));
  }
}
