//! Parses a toast's XML payload for what the listener API does not
//! expose: its `launch` argument, header and images.

use quick_xml::{escape::unescape, events::Event, Reader, XmlVersion};

use crate::model::RawNotification;

/// What a toast's XML adds to the listener's text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToastExtras {
  /// The toast's `launch` argument (a URI or app-defined arguments).
  pub launch: Option<String>,
  /// The header's title, which apps use to name a conversation.
  pub header: Option<String>,
  /// Source of the app logo override (usually the sender's picture):
  /// an `https:` URL or a local file path.
  pub image: Option<String>,
  /// Text elements of the generic binding, in order.
  pub texts: Vec<String>,
}

/// A toast read from the system's notification store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredToast {
  /// Notification ID in the store.
  pub id: u32,
  /// AUMID of the app that raised it.
  pub aumid: String,
  /// What its XML adds.
  pub extras: ToastExtras,
}

/// Fills in the `launch`, `image` and `header` of notifications from
/// the stored toasts.
///
/// A stored toast matches a notification with the same ID and app or,
/// failing that, the same app and texts.
///
/// Returns how many notifications were matched.
pub fn apply(
  notifications: &mut [RawNotification],
  stored: &[StoredToast],
) -> usize {
  let mut matched = 0;

  for notification in notifications.iter_mut() {
    let same_app = |toast: &&StoredToast| {
      toast.aumid.eq_ignore_ascii_case(&notification.aumid)
    };
    let texts = clean_texts(&notification.texts);

    let found = stored
      .iter()
      .filter(same_app)
      .find(|toast| toast.id == notification.id)
      .or_else(|| {
        stored
          .iter()
          .filter(same_app)
          .find(|toast| clean_texts(&toast.extras.texts) == texts)
      });

    if let Some(toast) = found {
      matched += 1;
      notification.launch.clone_from(&toast.extras.launch);
      notification.image.clone_from(&toast.extras.image);
      notification.header.clone_from(&toast.extras.header);
    }
  }

  matched
}

/// Returns the trimmed, non-empty texts.
fn clean_texts(texts: &[String]) -> Vec<&str> {
  texts
    .iter()
    .map(|text| text.trim())
    .filter(|text| !text.is_empty())
    .collect()
}

/// Most bytes of payload parsed; toasts are a few KB at most.
const MAX_PAYLOAD: usize = 256 * 1024;

/// Parses a toast payload.
///
/// Returns `None` if it is not toast XML or is malformed.
#[must_use]
pub fn parse(payload: &str) -> Option<ToastExtras> {
  if payload.len() > MAX_PAYLOAD {
    return None;
  }

  let mut reader = Reader::from_str(payload);
  let mut extras = ToastExtras::default();
  let mut is_toast = false;
  let mut in_text = false;
  let mut text = String::new();
  let mut binding_depth = 0usize;
  let mut generic = false;

  loop {
    let event = reader.read_event().ok()?;
    let is_empty = matches!(event, Event::Empty(_));
    match event {
      Event::Start(element) | Event::Empty(element) => {
        let name = element.local_name();
        let attr = |key: &str| {
          element
            .attributes()
            .flatten()
            .find(|a| a.key.local_name().as_ref() == key)
            .and_then(|a| a.normalized_value(XmlVersion::Implicit1_0).ok())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        };

        match name.as_ref() {
          "toast" => {
            is_toast = true;
            extras.launch = attr("launch");
          }
          "binding" if !is_empty => {
            binding_depth += 1;
            generic = attr("template")
              .is_some_and(|t| t.eq_ignore_ascii_case("ToastGeneric"));
          }
          "header" => extras.header = attr("title"),
          "image" if generic && extras.image.is_none() => {
            let logo = attr("placement").is_some_and(|placement| {
              placement.eq_ignore_ascii_case("appLogoOverride")
            });
            if logo {
              extras.image = attr("src");
            }
          }
          // An empty `<text/>` has no end tag and adds nothing.
          "text" if generic && binding_depth > 0 && !is_empty => {
            in_text = true;
            text.clear();
          }
          _ => {}
        }
      }
      Event::Text(content) if in_text => {
        text.push_str(&content.xml10_content());
      }
      Event::GeneralRef(reference) if in_text => {
        let name = reference.as_ref().to_string();
        if let Ok(value) = unescape(&format!("&{name};")) {
          text.push_str(&value);
        }
      }
      Event::CData(content) if in_text => {
        text.push_str(content.as_ref());
      }
      Event::End(element) => match element.local_name().as_ref() {
        "text" if in_text => {
          extras.texts.push(std::mem::take(&mut text));
          in_text = false;
        }
        "binding" => {
          binding_depth = binding_depth.saturating_sub(1);
          generic = false;
        }
        _ => {}
      },
      Event::Eof => break,
      _ => {}
    }
  }

  is_toast.then_some(extras)
}

#[cfg(test)]
mod tests {
  use super::*;

  const SLACK: &str = r##"<toast launch="slack://channel?id=C0TEST&amp;message=1700000000.000100&amp;team=T0TEST&amp;origin=notification"><visual><binding template="ToastGeneric"><text hint-maxLines="2">#general</text><text>Ann Example: hi &amp; bye &#x1F44B;</text><image placement="appLogoOverride" hint-crop="circle" src="https://example.com/T0TEST-U0TEST-abc-512"/></binding></visual><header id="h1" title="#general" arguments="x"/></toast>"##;

  #[test]
  fn parses_slack_toast() {
    let extras = parse(SLACK).expect("toast");
    assert_eq!(
      extras.launch.as_deref(),
      Some("slack://channel?id=C0TEST&message=1700000000.000100&team=T0TEST&origin=notification")
    );
    assert_eq!(extras.header.as_deref(), Some("#general"));
    assert_eq!(
      extras.image.as_deref(),
      Some("https://example.com/T0TEST-U0TEST-abc-512")
    );
    assert_eq!(extras.texts, ["#general", "Ann Example: hi & bye 👋"]);
  }

  #[test]
  fn ignores_non_logo_images_and_other_bindings() {
    let xml = r#"<toast><visual><binding template="ToastText02"><text>old</text></binding><binding template="ToastGeneric"><text>a</text><text/><image src="C:\x\hero.png" placement="hero"/></binding></visual></toast>"#;
    let extras = parse(xml).expect("toast");
    assert_eq!(extras.image, None);
    assert_eq!(extras.launch, None);
    assert_eq!(extras.texts, ["a"]);
  }

  #[test]
  fn rejects_non_toast_and_malformed() {
    assert_eq!(parse("<tile><visual/></tile>"), None);
    assert_eq!(parse("<toast><visual></toast>"), None);
    assert_eq!(parse(""), None);
  }

  fn raw(id: u32, aumid: &str, texts: &[&str]) -> RawNotification {
    RawNotification {
      id,
      aumid: aumid.to_string(),
      app_name: String::new(),
      texts: texts.iter().map(ToString::to_string).collect(),
      launch: None,
      image: None,
      header: None,
      created_ms: 0,
    }
  }

  fn stored(
    id: u32,
    aumid: &str,
    texts: &[&str],
    launch: &str,
  ) -> StoredToast {
    StoredToast {
      id,
      aumid: aumid.to_string(),
      extras: ToastExtras {
        launch: Some(launch.to_string()),
        header: None,
        image: Some("https://example.com/a".to_string()),
        texts: texts.iter().map(ToString::to_string).collect(),
      },
    }
  }

  #[test]
  fn applies_by_id_then_by_texts() {
    let mut list = vec![
      raw(1, "App.A", &["x"]),
      raw(2, "App.A", &[" y ", ""]),
      raw(3, "App.B", &["z"]),
    ];
    let store = vec![
      stored(1, "app.a", &["other"], "a:1"),
      stored(9, "App.A", &["y"], "a:2"),
      // Same ID, other app: no match.
      stored(3, "App.C", &["z"], "c:3"),
    ];

    assert_eq!(apply(&mut list, &store), 2);
    assert_eq!(list[0].launch.as_deref(), Some("a:1"));
    assert_eq!(list[1].launch.as_deref(), Some("a:2"));
    assert_eq!(list[1].image.as_deref(), Some("https://example.com/a"));
    assert_eq!(list[2].launch, None);
  }

  #[test]
  fn rejects_huge_payloads() {
    let huge = format!("<toast>{}</toast>", "a".repeat(MAX_PAYLOAD));
    assert_eq!(parse(&huge), None);
  }
}
