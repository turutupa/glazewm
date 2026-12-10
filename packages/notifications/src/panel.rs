//! Platform-independent panel state: notifications, badges, settings
//! and themes, and how page messages change them.

use std::path::PathBuf;

use url::Url;

use crate::{
  badges::BadgeTracker,
  classify::launch_uri,
  ipc::{PageMessage, PageState, SystemColors},
  model::RawNotification,
  settings::Settings,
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
  },
  /// Remove notifications from the system.
  Dismiss(Vec<u32>),
  /// Hide the panel.
  Hide,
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
  groups: Vec<GroupView>,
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
      groups: Vec::new(),
    }
  }

  /// Replaces the notification list.
  pub fn set_notifications(
    &mut self,
    notifications: Vec<RawNotification>,
  ) {
    let ids: Vec<u32> = notifications.iter().map(|n| n.id).collect();
    self.badges.observe(&ids);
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

  /// Sets the status line.
  pub fn set_status(&mut self, status: String) {
    self.status = status;
  }

  /// Current settings.
  #[cfg(test)]
  #[must_use]
  pub fn settings(&self) -> &Settings {
    &self.settings
  }

  /// Applies a page message and returns what the platform must do.
  pub fn handle(&mut self, message: PageMessage) -> Vec<Action> {
    match message {
      PageMessage::Ready => vec![Action::Render],
      PageMessage::Open { id } => {
        let Some(notification) =
          self.notifications.iter().find(|n| n.id == id)
        else {
          return Vec::new();
        };

        vec![
          Action::Open {
            uri: notification.launch.as_deref().and_then(launch_uri),
            aumid: notification.aumid.clone(),
          },
          Action::Hide,
        ]
      }
      PageMessage::Dismiss { ids } => {
        let known: Vec<u32> = ids
          .into_iter()
          .filter(|id| self.notifications.iter().any(|n| n.id == *id))
          .collect();

        if known.is_empty() {
          return Vec::new();
        }

        vec![Action::Dismiss(known)]
      }
      PageMessage::Hide => vec![Action::Hide],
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
      PageMessage::SetOrder { order } => {
        self.settings.set_order(order);
        self.save();
        self.regroup();
        vec![Action::Render]
      }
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
      theme: &self.settings.theme,
      themes: &self.themes,
      user_css,
      system: &self.system,
      status: &self.status,
    }
    .to_script()
  }

  /// Rebuilds the groups after notifications or badges change.
  fn regroup(&mut self) {
    self.groups = build_groups(
      &self.notifications,
      &self.badges,
      Arrangement {
        pinned: &self.settings.pinned,
        order: &self.settings.order,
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

  fn panel() -> Panel {
    let mut panel =
      Panel::new(Settings::default(), None, Vec::new(), None);
    panel.set_notifications(crate::demo::notifications(100_000_000));
    panel
  }

  #[test]
  fn open_uses_launch_uri_then_hides() {
    let mut panel = panel();
    let actions = panel.handle(PageMessage::Open { id: 1 });
    match &actions[..] {
      [Action::Open { uri: Some(uri), .. }, Action::Hide] => {
        assert_eq!(uri.scheme(), "slack");
      }
      other => panic!("unexpected {other:?}"),
    }

    let actions = panel.handle(PageMessage::Open { id: 7 });
    assert!(matches!(
      &actions[..],
      [Action::Open { uri: None, aumid }, Action::Hide] if aumid.contains("OUTLOOK")
    ));

    assert_eq!(panel.handle(PageMessage::Open { id: 999 }), []);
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
