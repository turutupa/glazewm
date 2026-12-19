//! Platform-independent panel state: notifications, badges, settings
//! and themes, and how page messages change them.

use std::{collections::HashMap, path::PathBuf};

use url::Url;

use crate::{
  agenda::AgendaState,
  badges::BadgeTracker,
  classify::{
    is_outlook_reminder, launch_uri, outlook_sender, slack_user,
    slack_user_uri, source_of, Source,
  },
  ipc::{PageMessage, PageState, SystemColors},
  mail::{MailQuery, ThreadState},
  model::RawNotification,
  settings::Settings,
  slack_read::{read_notifications, SlackView},
  themes::{self, ThemeInfo, UserTheme},
  view::{build_groups, Arrangement, GroupView},
};

/// Something the platform layer must do after a page message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
  /// Send the current state to the page.
  Render,
  /// Open a notification in its app.
  Open {
    /// URI to open by protocol activation, if the toast has one.
    uri: Option<Url>,
    /// App to bring to the front otherwise.
    aumid: String,
    /// The toast's `launch` arguments when they are not a URI, passed
    /// to the app's toast activator as a click on the toast would.
    arguments: Option<String>,
  },
  /// Remove notifications from the system.
  Dismiss(Vec<u32>),
  /// Hide the panel.
  Hide,
  /// Paint the window and `WebView` behind the page in this colour, so
  /// a resize or slide never shows white or stale pixels.
  Background([u8; 3]),
  /// Read a mail's whole conversation from the mail app; the answer
  /// comes back through `Panel::set_thread`.
  LoadMail(MailQuery),
  /// Read the day's meetings from the calendar; the answer comes back
  /// through `Panel::set_agenda`.
  LoadAgenda,
  /// Let Outlook go (the options that read from it were turned off).
  ReleaseOutlook,
}

/// Most conversations kept in memory.
const MAX_THREADS: usize = 12;

/// How long the day's meetings are shown as read before showing the
/// panel reads them again, in milliseconds.
const AGENDA_FRESH_MS: i64 = 2 * 60 * 1000;

/// Returns a link from a message if it is a plain web link
/// (`http`/`https` with a host), the only kind the page may open.
#[must_use]
pub fn web_link(url: &str) -> Option<Url> {
  let url = Url::parse(url.trim()).ok()?;
  (matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
    .then_some(url)
}

/// Adds a render to `actions` unless they already end with one.
fn with_render(mut actions: Vec<Action>) -> Vec<Action> {
  if actions.last() != Some(&Action::Render) {
    actions.push(Action::Render);
  }
  actions
}

/// Parses a `#rrggbb` colour.
///
/// Returns `None` for any other form.
pub fn parse_hex_color(text: &str) -> Option<[u8; 3]> {
  let hex = text.trim().strip_prefix('#')?;
  if hex.len() != 6 || !hex.is_ascii() {
    return None;
  }

  let channel = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
  Some([channel(0)?, channel(2)?, channel(4)?])
}

/// The panel's state.
pub struct Panel {
  notifications: Vec<RawNotification>,
  badges: BadgeTracker,
  settings: Settings,
  settings_path: Option<PathBuf>,
  user_themes: Vec<UserTheme>,
  themes: Vec<ThemeInfo>,
  system: SystemColors,
  status: String,
  status_problem: bool,
  groups: Vec<GroupView>,
  default_names: Vec<String>,
  /// AUMIDs of the apps whose icon was read, in the order read; the
  /// index is the icon's ID.
  app_icons: Vec<String>,
  /// Whole conversations of Outlook mail notifications, by notification
  /// ID, least recently asked for first; kept in memory only.
  threads: Vec<(u32, ThreadState)>,
  /// The day's meetings as last read, while the Today panel is on.
  agenda: Option<AgendaState>,
  /// Whether the meetings are being read.
  agenda_loading: bool,
}

impl Panel {
  /// Creates the panel state.
  ///
  /// `theme_override` (from `--theme`) wins over the saved theme until
  /// the user picks another one. Settings are saved to `settings_path`
  /// when it is set.
  #[must_use]
  pub fn new(
    mut settings: Settings,
    settings_path: Option<PathBuf>,
    user_themes: Vec<UserTheme>,
    theme_override: Option<&str>,
  ) -> Self {
    let themes = themes::all_themes(&user_themes);

    let wanted = theme_override.unwrap_or(&settings.theme).to_string();
    settings.theme =
      themes::resolve(&wanted, &themes).unwrap_or_else(|| {
        tracing::warn!("Unknown theme `{wanted}`, using Windows.");
        "windows".to_string()
      });

    Self {
      notifications: Vec::new(),
      badges: BadgeTracker::new(),
      settings,
      settings_path,
      user_themes,
      themes,
      system: SystemColors::default(),
      status: String::new(),
      status_problem: false,
      groups: Vec::new(),
      default_names: Vec::new(),
      app_icons: Vec::new(),
      threads: Vec::new(),
      agenda: None,
      agenda_loading: false,
    }
  }

  /// Asks for the day's meetings when the Today panel is on and they
  /// were not read in the last `AGENDA_FRESH_MS` (or the last read
  /// failed); called when the panel is shown.
  pub fn refresh_agenda(&mut self, now_ms: i64) -> Vec<Action> {
    let fresh = matches!(
      &self.agenda,
      Some(AgendaState::Ready { read_ms, .. })
        if (0..AGENDA_FRESH_MS).contains(&(now_ms - read_ms))
    );
    if fresh {
      return Vec::new();
    }
    self.load_agenda()
  }

  /// Asks for the day's meetings unless they are being read or the
  /// Today panel is off.
  fn load_agenda(&mut self) -> Vec<Action> {
    if !self.settings.outlook_today || self.agenda_loading {
      return Vec::new();
    }
    self.agenda_loading = true;
    vec![Action::LoadAgenda, Action::Render]
  }

  /// Records what was read of the day's meetings; dropped when the
  /// Today panel was turned off meanwhile.
  pub fn set_agenda(&mut self, state: AgendaState) -> Vec<Action> {
    if !self.settings.outlook_today {
      return Vec::new();
    }
    self.agenda_loading = false;
    self.agenda = Some(state);
    vec![Action::Render]
  }

  /// Lets Outlook go once neither option reads from it.
  fn release_outlook(&self) -> Option<Action> {
    (!self.settings.outlook_full_mail && !self.settings.outlook_today)
      .then_some(Action::ReleaseOutlook)
  }

  /// Asks for the whole conversation of an Outlook mail notification,
  /// when full mails are on. A conversation already read or being read
  /// is not asked for again; a missing or failed one is.
  fn load_thread(&mut self, id: u32) -> Vec<Action> {
    if !self.settings.outlook_full_mail {
      return Vec::new();
    }

    let Some(notification) = self.notifications.iter().find(|n| {
      n.id == id
        && source_of(&n.aumid) == Source::Outlook
        && !is_outlook_reminder(n)
    }) else {
      return Vec::new();
    };

    let known = self.threads.iter().any(|(known, state)| {
      *known == id
        && matches!(
          state,
          ThreadState::Loading | ThreadState::Ready { .. }
        )
    });
    if known {
      return Vec::new();
    }

    let query = MailQuery {
      id,
      sender: outlook_sender(notification).unwrap_or_default().to_string(),
      subject: notification.text(1).unwrap_or_default().to_string(),
      time_ms: notification.created_ms,
    };
    self.put_thread(id, ThreadState::Loading);
    vec![Action::LoadMail(query), Action::Render]
  }

  /// Records what was read of a mail's conversation.
  ///
  /// Answers for notifications no longer asked about (gone, or full
  /// mails turned off) are dropped.
  pub fn set_thread(
    &mut self,
    id: u32,
    state: ThreadState,
  ) -> Vec<Action> {
    let asked = self.threads.iter().any(|(known, _)| *known == id);
    if !asked {
      return Vec::new();
    }
    self.put_thread(id, state);
    vec![Action::Render]
  }

  /// Stores a conversation as the most recent, keeping `MAX_THREADS`.
  fn put_thread(&mut self, id: u32, state: ThreadState) {
    self.threads.retain(|(known, _)| *known != id);
    self.threads.push((id, state));
    let extra = self.threads.len().saturating_sub(MAX_THREADS);
    self.threads.drain(..extra);
  }

  /// Records that an app's icon was read.
  ///
  /// Returns its ID, under which the page loads it (`/appicon/<id>`).
  pub fn add_app_icon(&mut self, aumid: &str) -> usize {
    let known = self.app_icons.iter().position(|known| known == aumid);
    let id = known.unwrap_or_else(|| {
      self.app_icons.push(aumid.to_string());
      self.app_icons.len() - 1
    });
    self.regroup();
    id
  }

  /// Replaces the notification list.
  pub fn set_notifications(
    &mut self,
    notifications: Vec<RawNotification>,
  ) {
    let ids: Vec<u32> = notifications.iter().map(|n| n.id).collect();
    self.badges.observe(&ids);
    self.threads.retain(|(id, _)| ids.contains(id));
    self.notifications = notifications;
    self.regroup();
  }

  /// Marks everything as seen; called when the panel is hidden.
  pub fn mark_shown(&mut self) {
    self.badges.mark_shown();
    self.regroup();
  }

  /// Sets the system colours used by the "Windows" theme.
  pub fn set_system_colors(&mut self, system: SystemColors) {
    self.system = system;
  }

  /// Sets the status line; `problem` marks one the user must see (the
  /// page shows it in full instead of as a quiet dot).
  pub fn set_status(&mut self, status: String, problem: bool) {
    self.status = status;
    self.status_problem = problem;
  }

  /// Sets the names used when the user has saved none (from the
  /// Windows account's display name).
  pub fn set_default_names(&mut self, names: Vec<String>) {
    self.default_names = names;
  }

  /// The user's names: the saved ones, else the defaults.
  fn my_names(&self) -> &[String] {
    if self.settings.my_names.is_empty() {
      &self.default_names
    } else {
      &self.settings.my_names
    }
  }

  /// Current settings.
  #[cfg(test)]
  #[must_use]
  pub fn settings(&self) -> &Settings {
    &self.settings
  }

  /// Opens a notification in its app: by its `launch` URI, else through
  /// the app's toast activator with its `launch` arguments, else by
  /// bringing the app to the front. Then dismisses what was dealt with
  /// (if "clear on open" is on) and hides the panel.
  fn open(&self, id: u32, clear: Vec<u32>) -> Vec<Action> {
    let Some(notification) =
      self.notifications.iter().find(|n| n.id == id)
    else {
      return Vec::new();
    };

    let uri = notification.launch.as_deref().and_then(launch_uri);
    let arguments = if uri.is_some() {
      None
    } else {
      notification.launch.clone()
    };
    let mut actions = vec![Action::Open {
      uri,
      aumid: notification.aumid.clone(),
      arguments,
    }];

    if self.settings.clear_on_open {
      let known = self.known_ids(clear.into_iter().chain([id]));
      actions.push(Action::Dismiss(known));
    }

    actions.push(Action::Hide);
    actions
  }

  /// Opens a direct message with a Slack notification's sender, whose
  /// IDs are in their picture's URL.
  fn message_sender(&self, id: u32) -> Vec<Action> {
    let Some(notification) = self
      .notifications
      .iter()
      .find(|n| n.id == id && source_of(&n.aumid) == Source::Slack)
    else {
      return Vec::new();
    };

    let uri = notification
      .image
      .as_deref()
      .and_then(slack_user)
      .and_then(|(team, user)| slack_user_uri(&team, &user));

    match uri {
      Some(uri) => vec![
        Action::Open {
          uri: Some(uri),
          aumid: notification.aumid.clone(),
          arguments: None,
        },
        Action::Hide,
      ],
      None => Vec::new(),
    }
  }

  /// Turns full Outlook mails on or off; off forgets the conversations
  /// read.
  fn set_full_mail(&mut self, on: bool) -> Vec<Action> {
    self.settings.outlook_full_mail = on;
    self.save();
    if !on {
      self.threads.clear();
    }
    with_render(self.release_outlook().into_iter().collect())
  }

  /// Turns the Today panel's meetings on (reading them) or off
  /// (forgetting them).
  fn set_today(&mut self, on: bool) -> Vec<Action> {
    self.settings.outlook_today = on;
    self.save();
    if on {
      return with_render(self.load_agenda());
    }
    self.agenda = None;
    self.agenda_loading = false;
    with_render(self.release_outlook().into_iter().collect())
  }

  /// Applies a page message and returns what the platform must do.
  pub fn handle(&mut self, message: PageMessage) -> Vec<Action> {
    match message {
      PageMessage::Ready => {
        let actions = if self.agenda.is_none() {
          self.load_agenda()
        } else {
          Vec::new()
        };
        with_render(actions)
      }
      PageMessage::Open { id, clear } => self.open(id, clear),
      PageMessage::MessageSender { id } => self.message_sender(id),
      PageMessage::OpenLink { url } => match web_link(&url) {
        Some(uri) => vec![
          Action::Open {
            uri: Some(uri),
            aumid: String::new(),
            arguments: None,
          },
          Action::Hide,
        ],
        None => Vec::new(),
      },
      PageMessage::SetSlackPhotos { on } => {
        self.settings.slack_photos = on;
        self.save();
        self.regroup();
        vec![Action::Render]
      }
      PageMessage::SetClearReadInSlack { on } => {
        self.settings.clear_read_in_slack = on;
        self.save();
        vec![Action::Render]
      }
      PageMessage::SetOutlookFullMail { on } => self.set_full_mail(on),
      PageMessage::LoadThread { id } => self.load_thread(id),
      PageMessage::SetOutlookToday { on } => self.set_today(on),
      PageMessage::LoadAgenda => self.load_agenda(),
      PageMessage::SetMyNames { names } => {
        self.settings.set_my_names(names);
        self.save();
        vec![Action::Render]
      }
      PageMessage::SetExpand { expand } => {
        self.settings.expand_all = expand;
        self.save();
        vec![Action::Render]
      }
      PageMessage::Dismiss { ids } => {
        let known = self.known_ids(ids);

        if known.is_empty() {
          return Vec::new();
        }

        vec![Action::Dismiss(known)]
      }
      PageMessage::Hide => vec![Action::Hide],
      PageMessage::SetBackground { color } => parse_hex_color(&color)
        .map(Action::Background)
        .into_iter()
        .collect(),
      PageMessage::SetView { view } => {
        self.settings.view = view;
        self.save();
        vec![Action::Render]
      }
      PageMessage::SetTheme { theme } => {
        if let Some(id) = themes::resolve(&theme, &self.themes) {
          self.settings.theme = id;
          self.save();
        } else {
          tracing::warn!("Ignoring unknown theme from page.");
        }
        vec![Action::Render]
      }
      PageMessage::TogglePin { section } => {
        self.settings.toggle_pin(&section);
        self.save();
        self.regroup();
        vec![Action::Render]
      }
      PageMessage::ToggleCollapse { section } => {
        self.settings.toggle_collapsed(&section);
        self.save();
        vec![Action::Render]
      }
      PageMessage::SetOrder { order } => {
        self.settings.set_order(order);
        self.save();
        self.regroup();
        vec![Action::Render]
      }
    }
  }

  /// Dismisses the notifications of a Slack conversation the user has
  /// been reading in Slack, if that setting is on.
  #[must_use]
  pub fn read_in_slack(&self, view: &SlackView) -> Vec<Action> {
    if !self.settings.clear_read_in_slack {
      return Vec::new();
    }

    let ids = read_notifications(&self.notifications, view);
    if ids.is_empty() {
      Vec::new()
    } else {
      vec![Action::Dismiss(ids)]
    }
  }

  /// Returns the script that renders the current state in the page.
  pub fn render_script(&self) -> anyhow::Result<String> {
    let user_css = self
      .user_themes
      .iter()
      .find(|theme| theme.info.id == self.settings.theme)
      .map(UserTheme::to_css);

    PageState {
      groups: &self.groups,
      view: self.settings.view,
      expand_all: self.settings.expand_all,
      theme: &self.settings.theme,
      themes: &self.themes,
      user_css,
      system: &self.system,
      status: &self.status,
      status_problem: self.status_problem,
      collapsed: &self.settings.collapsed,
      slack_photos: self.settings.slack_photos,
      clear_read_in_slack: self.settings.clear_read_in_slack,
      outlook_full_mail: self.settings.outlook_full_mail,
      threads: self
        .threads
        .iter()
        .map(|(id, state)| (*id, state))
        .collect(),
      outlook_today: self.settings.outlook_today,
      agenda: self.agenda.as_ref(),
      agenda_loading: self.agenda_loading,
      my_names: self.my_names(),
    }
    .to_script()
  }

  /// Returns the local picture files of the notifications by ID, for
  /// the page's `/img/<id>` requests.
  #[must_use]
  pub fn image_files(&self) -> HashMap<u32, PathBuf> {
    self
      .notifications
      .iter()
      .filter_map(|n| {
        let path = PathBuf::from(n.image.as_deref()?);
        path.is_absolute().then_some((n.id, path))
      })
      .collect()
  }

  /// Keeps the IDs of current notifications, without duplicates.
  fn known_ids(&self, ids: impl IntoIterator<Item = u32>) -> Vec<u32> {
    let mut known: Vec<u32> = Vec::new();
    for id in ids {
      if !known.contains(&id)
        && self.notifications.iter().any(|n| n.id == id)
      {
        known.push(id);
      }
    }
    known
  }

  /// Rebuilds the groups after notifications or badges change.
  fn regroup(&mut self) {
    self.groups = build_groups(
      &self.notifications,
      &self.badges,
      Arrangement {
        pinned: &self.settings.pinned,
        order: &self.settings.order,
        remote_images: self.settings.slack_photos,
        icons: &self.app_icons,
      },
    );
  }

  /// Saves settings, logging failures.
  fn save(&self) {
    if let Some(path) = &self.settings_path {
      if let Err(err) = self.settings.save(path) {
        tracing::warn!("Cannot save settings: {err:#}");
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::settings::ViewMode;

  #[test]
  fn parses_hex_colors() {
    assert_eq!(parse_hex_color("#141617"), Some([0x14, 0x16, 0x17]));
    assert_eq!(parse_hex_color(" #FBF1C7 "), Some([0xfb, 0xf1, 0xc7]));
    assert_eq!(parse_hex_color("141617"), None);
    assert_eq!(parse_hex_color("#1416"), None);
    assert_eq!(parse_hex_color("#14161g"), None);
    assert_eq!(parse_hex_color("#1é1617"), None);
  }

  #[test]
  fn background_message_becomes_an_action() {
    let mut panel = panel();
    assert_eq!(
      panel.handle(PageMessage::SetBackground {
        color: "#282828".to_string()
      }),
      vec![Action::Background([0x28, 0x28, 0x28])]
    );
    assert_eq!(
      panel.handle(PageMessage::SetBackground {
        color: "red".to_string()
      }),
      Vec::new()
    );
  }

  fn panel() -> Panel {
    let mut panel =
      Panel::new(Settings::default(), None, Vec::new(), None);
    panel.set_notifications(crate::demo::notifications(100_000_000));
    panel
  }

  #[test]
  fn open_uses_launch_uri_then_hides() {
    let mut panel = panel();
    let actions = panel.handle(PageMessage::Open {
      id: 1,
      clear: vec![2, 999],
    });
    match &actions[..] {
      [Action::Open { uri: Some(uri), .. }, Action::Dismiss(ids), Action::Hide] =>
      {
        assert_eq!(ids, &[2, 1]);
        assert_eq!(uri.scheme(), "slack");
      }
      other => panic!("unexpected {other:?}"),
    }

    let actions = panel.handle(PageMessage::Open {
      id: 7,
      clear: Vec::new(),
    });
    assert!(matches!(
      &actions[..],
      [Action::Open { uri: None, aumid, arguments: None }, Action::Dismiss(_), Action::Hide] if aumid.contains("OUTLOOK")
    ));

    assert_eq!(
      panel.handle(PageMessage::Open {
        id: 999,
        clear: Vec::new()
      }),
      []
    );
  }

  #[test]
  fn full_mails_are_opt_in_and_cached() {
    let mut panel = panel();
    assert_eq!(
      panel.handle(PageMessage::LoadThread { id: 14 }),
      [],
      "off"
    );

    panel.handle(PageMessage::SetOutlookFullMail { on: true });
    assert!(panel.settings().outlook_full_mail);
    match &panel.handle(PageMessage::LoadThread { id: 14 })[..] {
      [Action::LoadMail(query), Action::Render] => {
        assert_eq!(query.id, 14);
        assert_eq!(query.sender, "Tom Reyes");
        assert_eq!(query.subject, "RE: Offsite dates");
      }
      other => panic!("unexpected {other:?}"),
    }
    assert_eq!(
      panel.handle(PageMessage::LoadThread { id: 14 }),
      [],
      "loading"
    );
    assert_eq!(
      panel.handle(PageMessage::LoadThread { id: 15 }),
      [],
      "reminder"
    );
    assert_eq!(
      panel.handle(PageMessage::LoadThread { id: 1 }),
      [],
      "Slack"
    );

    assert_eq!(
      panel.set_thread(14, ThreadState::Missing),
      [Action::Render]
    );
    assert_eq!(panel.set_thread(8, ThreadState::Missing), [], "not asked");
    let script = panel.render_script().expect("script");
    assert!(script.contains("\"14\":{\"state\":\"missing\"}"));
    assert!(!script.contains("\"8\":"));
    assert_eq!(
      panel.handle(PageMessage::LoadThread { id: 14 }).len(),
      2,
      "retry"
    );

    assert_eq!(
      panel.handle(PageMessage::SetOutlookFullMail { on: false }),
      [Action::ReleaseOutlook, Action::Render]
    );
    assert_eq!(
      panel.set_thread(14, ThreadState::Missing),
      [],
      "dropped when off"
    );
  }

  #[test]
  fn the_agenda_is_opt_in_and_read_when_stale() {
    let mut panel = panel();
    let minute = 60_000;
    assert_eq!(panel.refresh_agenda(0), [], "off");
    assert_eq!(panel.handle(PageMessage::LoadAgenda), [], "off");

    assert_eq!(
      panel.handle(PageMessage::SetOutlookToday { on: true }),
      [Action::LoadAgenda, Action::Render]
    );
    assert!(panel.settings().outlook_today);
    assert_eq!(panel.refresh_agenda(0), [], "being read");
    assert!(panel
      .render_script()
      .expect("script")
      .contains("\"agenda\":null,\"agendaLoading\":true"));

    let ready = AgendaState::Ready {
      meetings: Vec::new(),
      read_ms: 10 * minute,
    };
    assert_eq!(panel.set_agenda(ready), [Action::Render]);
    assert_eq!(panel.refresh_agenda(11 * minute), [], "fresh");
    assert_eq!(
      panel.refresh_agenda(10 * minute + AGENDA_FRESH_MS),
      [Action::LoadAgenda, Action::Render],
      "stale"
    );
    panel.set_agenda(AgendaState::Failed {
      reason: "Closed".to_string(),
    });
    assert_eq!(panel.refresh_agenda(0).len(), 2, "failed reads retry");
    panel.set_agenda(AgendaState::Ready {
      meetings: Vec::new(),
      read_ms: 20 * minute,
    });
    assert_eq!(
      panel.refresh_agenda(19 * minute).len(),
      2,
      "a clock that went back reads again"
    );

    // Off: dropped, and a late answer is ignored.
    assert_eq!(
      panel.handle(PageMessage::SetOutlookToday { on: false }),
      [Action::ReleaseOutlook, Action::Render]
    );
    assert_eq!(
      panel.set_agenda(AgendaState::Failed {
        reason: "late".to_string()
      }),
      []
    );
    assert!(panel
      .render_script()
      .expect("script")
      .contains("\"agenda\":null,\"agendaLoading\":false"));
  }

  #[test]
  fn outlook_is_released_only_when_nothing_reads_from_it() {
    let mut panel = panel();
    panel.handle(PageMessage::SetOutlookFullMail { on: true });
    panel.handle(PageMessage::SetOutlookToday { on: true });

    assert_eq!(
      panel.handle(PageMessage::SetOutlookToday { on: false }),
      [Action::Render],
      "full mails still read"
    );
    panel.handle(PageMessage::SetOutlookToday { on: true });
    assert_eq!(
      panel.handle(PageMessage::SetOutlookFullMail { on: false }),
      [Action::Render],
      "the agenda still reads"
    );
    assert_eq!(
      panel.handle(PageMessage::SetOutlookToday { on: false }),
      [Action::ReleaseOutlook, Action::Render]
    );
  }

  #[test]
  fn threads_are_bounded_and_follow_notifications() {
    let mut panel = panel();
    for id in 0..u32::try_from(MAX_THREADS + 5).expect("small") {
      panel.put_thread(id, ThreadState::Missing);
    }
    assert_eq!(panel.threads.len(), MAX_THREADS);
    assert_eq!(
      panel.threads.first().map(|(id, _)| *id),
      Some(5),
      "oldest go"
    );

    panel.set_notifications(Vec::new());
    assert!(panel.threads.is_empty(), "gone with their notifications");
  }

  #[test]
  fn open_keeps_notifications_when_clear_on_open_is_off() {
    let settings = Settings {
      clear_on_open: false,
      ..Settings::default()
    };
    let mut panel = Panel::new(settings, None, Vec::new(), None);
    panel.set_notifications(crate::demo::notifications(100_000_000));

    let actions = panel.handle(PageMessage::Open {
      id: 1,
      clear: vec![2],
    });
    assert!(!actions.iter().any(|a| matches!(a, Action::Dismiss(_))));
  }

  #[test]
  fn expand_all_is_saved_and_rendered() {
    let mut panel = panel();
    panel.handle(PageMessage::SetExpand { expand: true });
    assert!(panel.settings().expand_all);
    let script = panel.render_script().expect("script");
    assert!(script.contains("\"expandAll\":true"));
  }

  #[test]
  fn dismiss_only_known_ids() {
    let mut panel = panel();
    assert_eq!(
      panel.handle(PageMessage::Dismiss { ids: vec![1, 999] }),
      [Action::Dismiss(vec![1])]
    );
    assert_eq!(panel.handle(PageMessage::Dismiss { ids: vec![999] }), []);
  }

  #[test]
  fn view_and_theme_changes() {
    let mut panel = panel();
    panel.handle(PageMessage::SetView {
      view: ViewMode::Timeline,
    });
    assert_eq!(panel.settings().view, ViewMode::Timeline);

    panel.handle(PageMessage::SetTheme {
      theme: "nord".to_string(),
    });
    assert_eq!(panel.settings().theme, "nord");

    panel.handle(PageMessage::SetTheme {
      theme: "nope".to_string(),
    });
    assert_eq!(panel.settings().theme, "nord");
  }

  #[test]
  fn theme_override_and_unknown_theme() {
    let panel =
      Panel::new(Settings::default(), None, Vec::new(), Some("Nord"));
    assert_eq!(panel.settings().theme, "nord");

    let settings = Settings {
      theme: "gone".to_string(),
      view: ViewMode::Grouped,
      ..Settings::default()
    };
    let panel = Panel::new(settings, None, Vec::new(), None);
    assert_eq!(panel.settings().theme, "windows");
  }

  #[test]
  fn saved_names_override_account_names() {
    let mut panel = panel();
    panel.set_default_names(vec!["Ann Example".into(), "Ann".into()]);
    assert_eq!(panel.my_names(), ["Ann Example", "Ann"]);

    panel.handle(PageMessage::SetMyNames {
      names: vec!["Sam Lee".into()],
    });
    assert_eq!(panel.my_names(), ["Sam Lee"]);

    panel.handle(PageMessage::SetMyNames { names: Vec::new() });
    assert_eq!(panel.my_names(), ["Ann Example", "Ann"]);
  }

  #[test]
  fn collapsed_sections_are_saved_and_rendered() {
    let mut panel = panel();
    panel.handle(PageMessage::ToggleCollapse {
      section: "outlook".to_string(),
    });
    assert_eq!(panel.settings().collapsed, ["outlook"]);
    let script = panel.render_script().expect("script");
    assert!(script.contains("\"collapsed\":[\"outlook\"]"));
  }

  #[test]
  fn app_icons_get_stable_ids() {
    let mut panel = panel();
    assert_eq!(panel.add_app_icon("Demo.Codex"), 0);
    assert_eq!(panel.add_app_icon("Demo.Terminal"), 1);
    assert_eq!(panel.add_app_icon("Demo.Codex"), 0);
    let codex = panel.groups.iter().find(|g| g.aumid == "Demo.Codex");
    assert_eq!(codex.and_then(|g| g.icon.as_deref()), Some("/appicon/0"));
  }

  #[test]
  fn badges_clear_when_shown() {
    let mut panel = panel();
    assert!(panel
      .render_script()
      .expect("script")
      .contains("\"new\":true"));
    panel.mark_shown();
    assert!(!panel
      .render_script()
      .expect("script")
      .contains("\"new\":true"));
  }
}

#[cfg(test)]
mod plugin_tests {
  use super::*;
  use crate::classify::SLACK_AUMID;

  fn toast(
    id: u32,
    aumid: &str,
    launch: Option<&str>,
    image: Option<&str>,
  ) -> RawNotification {
    RawNotification {
      id,
      aumid: aumid.to_string(),
      app_name: "App".to_string(),
      texts: vec!["#general".to_string(), "Ann Example: hi".to_string()],
      launch: launch.map(ToString::to_string),
      image: image.map(ToString::to_string),
      header: None,
      created_ms: 1,
    }
  }

  fn panel_with(list: Vec<RawNotification>) -> Panel {
    let mut panel =
      Panel::new(Settings::default(), None, Vec::new(), None);
    panel.set_notifications(list);
    panel
  }

  #[test]
  fn clears_conversations_read_in_slack() {
    let general = "slack://channel?id=C1&team=T1&message=1.2";
    let mut panel = panel_with(vec![
      toast(1, SLACK_AUMID, Some(general), None),
      toast(2, "Some.Other.App", None, None),
    ]);
    let view = SlackView {
      name: "general".to_string(),
      channel: true,
    };
    assert_eq!(panel.read_in_slack(&view), [Action::Dismiss(vec![1])]);

    panel.handle(PageMessage::SetClearReadInSlack { on: false });
    assert_eq!(panel.read_in_slack(&view), []);
  }

  #[test]
  fn non_uri_launch_goes_to_the_toast_activator() {
    let mail = "Contoso.Mail_abc123!App";
    let mut panel = panel_with(vec![toast(
      1,
      mail,
      Some("itemId=AAMk%3D&type=mail"),
      None,
    )]);
    match &panel.handle(PageMessage::Open {
      id: 1,
      clear: Vec::new(),
    })[..]
    {
      [Action::Open {
        uri: None,
        aumid,
        arguments: Some(arguments),
      }, ..] => {
        assert_eq!(aumid, mail);
        assert_eq!(arguments, "itemId=AAMk%3D&type=mail");
      }
      other => panic!("unexpected {other:?}"),
    }
  }

  #[test]
  fn messages_the_sender_from_the_avatar_url() {
    let avatar = "https://ca.slack-edge.com/T0TEST-U0TEST-abc-512";
    let mut panel = panel_with(vec![
      toast(1, SLACK_AUMID, None, Some(avatar)),
      toast(
        2,
        SLACK_AUMID,
        None,
        Some("https://avatars.slack-edge.com/x.png"),
      ),
      toast(3, "Other.App", None, Some(avatar)),
    ]);

    match &panel.handle(PageMessage::MessageSender { id: 1 })[..] {
      [Action::Open { uri: Some(uri), .. }, Action::Hide] => {
        assert_eq!(uri.as_str(), "slack://user?team=T0TEST&id=U0TEST");
      }
      other => panic!("unexpected {other:?}"),
    }
    assert_eq!(panel.handle(PageMessage::MessageSender { id: 2 }), []);
    assert_eq!(panel.handle(PageMessage::MessageSender { id: 3 }), []);
    assert_eq!(panel.handle(PageMessage::MessageSender { id: 9 }), []);
  }

  #[test]
  fn opens_only_web_links() {
    let mut panel = panel_with(Vec::new());
    assert!(matches!(
      &panel.handle(PageMessage::OpenLink {
        url: "https://example.com/a?b".into()
      })[..],
      [Action::Open { uri: Some(_), .. }, Action::Hide]
    ));
    for url in [
      "file:///C:/x.exe",
      "javascript:alert(1)",
      "slack://open",
      "https://",
      "nope",
    ] {
      assert_eq!(
        panel.handle(PageMessage::OpenLink { url: url.into() }),
        [],
        "{url}"
      );
    }
  }

  #[test]
  fn slack_photos_setting_controls_remote_images() {
    let avatar = "https://ca.slack-edge.com/T0TEST-U0TEST-abc-512";
    let mut panel = panel_with(vec![
      toast(1, SLACK_AUMID, None, Some(avatar)),
      toast(
        2,
        "Contoso.Mail_abc123!App",
        None,
        Some("C:\\Users\\x\\AppData\\Local\\pic"),
      ),
    ]);
    let image = |panel: &Panel, id: u32| {
      panel
        .groups
        .iter()
        .flat_map(|g| &g.items)
        .find(|i| i.id == id)
        .and_then(|i| i.image.clone())
    };

    assert_eq!(image(&panel, 1), None);
    assert_eq!(image(&panel, 2).as_deref(), Some("/img/2"));
    assert_eq!(panel.image_files().len(), 1);

    panel.handle(PageMessage::SetSlackPhotos { on: true });
    assert_eq!(image(&panel, 1).as_deref(), Some(avatar));
  }
}
