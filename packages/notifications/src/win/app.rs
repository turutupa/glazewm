//! The window: a `tao` window hosting a `WebView2` page through `wry`.

use std::{
  borrow::Cow,
  collections::HashMap,
  path::PathBuf,
  sync::{mpsc::Sender, Arc, Mutex},
  time::Duration,
};

use anyhow::Context;
use tao::{
  dpi::LogicalSize,
  event::{Event, WindowEvent},
  event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
  window::WindowBuilder,
};
use wry::{
  http::{header::CONTENT_TYPE, Request, Response, StatusCode},
  NewWindowResponse, WebContext, WebView, WebViewBuilder,
};

use super::{
  listener::{self, Command, ListenerEvent},
  outlook, slack_window, system,
};
use crate::{
  agenda::AgendaState,
  images,
  ipc::{PageMessage, SystemColors},
  mail::ThreadState,
  panel::{Action, Panel},
  settings::{app_dir, names_from_display, Settings},
  slack_read::SlackView,
  themes::load_user_themes,
  Args,
};

/// Custom protocol the page is served from.
const PROTOCOL: &str = "glzn";

/// Page origin; `WebView2` maps custom protocols to `http://<name>.localhost`.
const ORIGIN: &str = "http://glzn.localhost";

/// Background painted before the page reports its theme's colour (the
/// dark themes' window colour), so the first frames aren't white.
const INITIAL_BACKGROUND: (u8, u8, u8, u8) = (0x1f, 0x1f, 0x23, 255);

/// Content security policy: only the embedded assets, no network.
const CSP: &str = "default-src 'none'; script-src 'self'; \
  style-src 'self' 'unsafe-inline'; \
  img-src 'self' data: https://ca.slack-edge.com https://avatars.slack-edge.com; \
  font-src 'self'; connect-src 'none'; base-uri 'none'; \
  form-action 'none'; frame-ancestors 'none'";

/// Embedded page assets as `(path, content type, bytes)`.
const ASSETS: [(&str, &str, &[u8]); 4] = [
  (
    "/index.html",
    "text/html; charset=utf-8",
    include_bytes!("../../assets/index.html"),
  ),
  (
    "/app.css",
    "text/css; charset=utf-8",
    include_bytes!("../../assets/app.css"),
  ),
  (
    "/app.js",
    "text/javascript; charset=utf-8",
    include_bytes!("../../assets/app.js"),
  ),
  (
    "/plugins.js",
    "text/javascript; charset=utf-8",
    include_bytes!("../../assets/plugins.js"),
  ),
];

/// Events delivered to the UI thread.
#[derive(Debug)]
enum UserEvent {
  /// From the notification listener.
  Listener(ListenerEvent),
  /// From the page.
  Page(PageMessage),
  /// System colours changed.
  Colors(SystemColors),
  /// `GlazeWM` could not hide the panel; minimize it instead.
  HideFallback,
  /// A conversation was read in the Slack window.
  SlackRead(SlackView),
  /// A mail's whole conversation was read (or not) from Outlook.
  MailThread(u32, ThreadState),
  /// The day's meetings were read (or not) from Outlook.
  Agenda(AgendaState),
}

/// Where notifications come from.
enum Feed {
  /// The system's notifications.
  Live {
    /// The notification listener.
    listener: Sender<Command>,
    /// The classic Outlook reader, if its thread started.
    outlook: Option<outlook::OutlookReader>,
  },
  /// Fake data (`--demo`).
  Demo,
}

/// Opens (truncating) the log file, next to the `WebView2` profile.
pub fn open_log_file() -> anyhow::Result<std::fs::File> {
  let dir = webview_data_dir()?
    .parent()
    .context("No log folder.")?
    .to_path_buf();
  std::fs::create_dir_all(&dir)?;
  Ok(std::fs::File::create(dir.join("notifications.log"))?)
}

/// Builds the `Panel` from the saved settings and user themes.
fn load_panel(args: &Args) -> anyhow::Result<Panel> {
  let dir = app_dir()?;
  let settings_path = dir.join("settings.toml");
  let user_themes = load_user_themes(&dir.join("themes"));

  let mut panel = Panel::new(
    Settings::load(&settings_path),
    Some(settings_path),
    user_themes,
    args.theme.as_deref(),
  );

  // The account's own name marks mentions of the user until they save
  // names of their own. Demo data uses made-up people, so it skips this.
  if !args.demo {
    if let Some(display) = system::account_display_name() {
      panel.set_default_names(names_from_display(&display));
    }
  }

  Ok(panel)
}

/// Starts the notification feed: fake data in demo mode, else the
/// system's notifications and the Slack window watcher.
fn start_feed(
  args: &Args,
  panel: &mut Panel,
  images: &Images,
  proxy: &EventLoopProxy<UserEvent>,
) -> Feed {
  if args.demo {
    panel.set_status("Demo data".to_string(), false);
    panel.set_notifications(crate::demo::notifications(now_ms()));
    share_images(images, panel);
    return Feed::Demo;
  }

  let listener_proxy = proxy.clone();
  let listener = listener::spawn(move |event| {
    let _ = listener_proxy.send_event(UserEvent::Listener(event));
  });

  let slack_proxy = proxy.clone();
  slack_window::spawn(move |view| {
    let _ = slack_proxy.send_event(UserEvent::SlackRead(view));
  });

  // Idle until full mails or the Today panel are turned on.
  let outlook_proxy = proxy.clone();
  let outlook = outlook::spawn(move |event| {
    let _ = outlook_proxy.send_event(match event {
      outlook::OutlookEvent::Thread(id, state) => {
        UserEvent::MailThread(id, state)
      }
      outlook::OutlookEvent::Agenda(state) => UserEvent::Agenda(state),
    });
  });

  Feed::Live { listener, outlook }
}

/// Runs the viewer until its window is closed.
pub fn run(args: &Args) -> anyhow::Result<()> {
  tracing::info!("Starting (demo: {}).", args.demo);
  let mut panel = load_panel(args)?;

  let event_loop =
    EventLoopBuilder::<UserEvent>::with_user_event().build();
  let proxy = event_loop.create_proxy();

  let window = build_window(&event_loop)?;
  tracing::info!("Window created.");

  let mut web_context = WebContext::new(Some(webview_data_dir()?));
  let images: Images = Arc::default();
  let app_icons: AppIcons = Arc::default();
  let webview = build_webview(
    &window,
    &mut web_context,
    proxy.clone(),
    Served {
      images: images.clone(),
      app_icons: app_icons.clone(),
    },
  )?;
  tracing::info!("WebView created.");

  let colors = color_watcher(&proxy);
  tracing::info!("Colour watcher started.");
  if let Some(watcher) = &colors {
    match watcher.current() {
      Ok(current) => panel.set_system_colors(current),
      Err(err) => tracing::warn!("Cannot read system colours: {err:#}"),
    }
  }

  let feed = start_feed(args, &mut panel, &images, &proxy);
  let shared = Served { images, app_icons };
  let mut focused = false;
  tracing::info!("Event loop starting.");

  event_loop.run(move |event, _, control_flow| {
    *control_flow = ControlFlow::Wait;

    // Keep these alive for the life of the loop.
    let _ = (&web_context, &colors);
    log_event(&event);

    match event {
      Event::WindowEvent { event, .. } => match event {
        WindowEvent::CloseRequested => *control_flow = ControlFlow::Exit,
        WindowEvent::Focused(now_focused) => {
          // Losing focus is when the panel is hidden or left: what was
          // on screen counts as seen from then on.
          if focused && !now_focused {
            panel.mark_shown();
            render(&webview, &panel);
          }
          // Shown (or come back to): the day's meetings may have moved.
          if !focused && now_focused {
            for action in panel.refresh_agenda(now_ms()) {
              perform(action, &window, &webview, &panel, &feed, &proxy);
            }
          }
          focused = now_focused;
        }
        _ => {}
      },
      Event::UserEvent(UserEvent::HideFallback) => {
        window.set_minimized(true);
      }
      Event::UserEvent(event) => {
        for action in apply(event, &mut panel, &shared) {
          perform(action, &window, &webview, &panel, &feed, &proxy);
        }
      }
      // Lets go of Outlook before the process ends, so an Outlook the
      // reader started exits now rather than minutes later.
      Event::LoopDestroyed => {
        if let Feed::Live {
          outlook: Some(outlook),
          ..
        } = &feed
        {
          if !outlook.stop(OUTLOOK_STOP_WAIT) {
            tracing::warn!("The Outlook reader did not stop in time.");
          }
        }
      }
      _ => {}
    }
  })
}

/// Applies an event from the listener, the page or a reader to the
/// panel and returns what the platform must do (`HideFallback` is the
/// window's own).
fn apply(
  event: UserEvent,
  panel: &mut Panel,
  served: &Served,
) -> Vec<Action> {
  match event {
    UserEvent::Listener(ListenerEvent::Snapshot(notifications)) => {
      panel.set_notifications(notifications);
      share_images(&served.images, panel);
      vec![Action::Render]
    }
    UserEvent::Listener(ListenerEvent::Status { text, problem }) => {
      panel.set_status(text, problem);
      vec![Action::Render]
    }
    UserEvent::Listener(ListenerEvent::AppIcon { aumid, bytes }) => {
      let id = panel.add_app_icon(&aumid);
      if let Ok(mut icons) = served.app_icons.lock() {
        icons.insert(id, bytes);
      }
      vec![Action::Render]
    }
    UserEvent::Colors(colors) => {
      panel.set_system_colors(colors);
      vec![Action::Render]
    }
    UserEvent::HideFallback => Vec::new(),
    UserEvent::SlackRead(view) => panel.read_in_slack(&view),
    UserEvent::MailThread(id, state) => panel.set_thread(id, state),
    UserEvent::Agenda(state) => panel.set_agenda(state),
    UserEvent::Page(message) => panel.handle(message),
  }
}

/// Longest wait for the Outlook reader to let go of Outlook on exit.
const OUTLOOK_STOP_WAIT: Duration = Duration::from_secs(3);

/// Logs an event, without notification text, conversation names or
/// image bytes.
fn log_event(event: &Event<UserEvent>) {
  match event {
    Event::UserEvent(UserEvent::Listener(ListenerEvent::Snapshot(
      list,
    ))) => {
      tracing::info!("Event: snapshot of {} notifications.", list.len());
    }
    Event::UserEvent(UserEvent::Page(message)) => {
      tracing::info!("Event: page {message:?}.");
    }
    Event::UserEvent(UserEvent::SlackRead(_)) => {
      tracing::info!("Event: conversation read in Slack.");
    }
    // `ThreadState`'s `Debug` form leaves names and text out.
    Event::UserEvent(UserEvent::MailThread(id, state)) => {
      tracing::info!("Event: mail thread {id}: {state:?}.");
    }
    // `AgendaState`'s `Debug` form shows counts only.
    Event::UserEvent(UserEvent::Agenda(state)) => {
      tracing::info!("Event: agenda {state:?}.");
    }
    Event::UserEvent(UserEvent::Listener(ListenerEvent::AppIcon {
      ..
    })) => tracing::info!("Event: app icon."),
    Event::UserEvent(other) => tracing::info!("Event: {other:?}."),
    Event::WindowEvent {
      event: WindowEvent::Focused(now),
      ..
    } => tracing::info!("Event: focused {now}."),
    _ => {}
  }
}

/// Carries out an action requested by the panel state.
fn perform(
  action: Action,
  window: &tao::window::Window,
  webview: &WebView,
  panel: &Panel,
  feed: &Feed,
  proxy: &EventLoopProxy<UserEvent>,
) {
  tracing::info!("Action: {action:?}.");
  match action {
    Action::Render => render(webview, panel),
    // `ShellExecuteW` can block (it may wait on the target app), so it
    // runs off the UI thread.
    Action::Open {
      uri,
      aumid,
      arguments,
    } => system::run_off_ui_thread(move || {
      let result = match (&uri, &arguments) {
        (Some(uri), _) => system::open_uri(uri),
        // Replays the toast click; the app opens the exact item.
        (None, Some(arguments)) => {
          system::activate_toast(&aumid, arguments).or_else(|err| {
            tracing::info!(
              "Toast activation failed ({err:#}); opening app."
            );
            system::activate_app(&aumid)
          })
        }
        (None, None) => system::activate_app(&aumid),
      };

      match result {
        Ok(()) => tracing::info!("Opened app."),
        Err(err) => {
          tracing::warn!("Cannot open notification's app: {err:#}");
        }
      }
    }),
    Action::Dismiss(ids) => match feed {
      Feed::Live { listener, .. } => {
        let _ = listener.send(Command::Dismiss(ids));
      }
      Feed::Demo => tracing::info!("Demo mode: dismiss ignored."),
    },
    Action::LoadMail(query) => {
      let id = query.id;
      let failed = match feed {
        Feed::Live {
          outlook: Some(outlook),
          ..
        } => !outlook.load(query),
        Feed::Live { outlook: None, .. } => true,
        Feed::Demo => {
          let state = crate::demo::thread(&query);
          let _ = proxy.send_event(UserEvent::MailThread(id, state));
          false
        }
      };
      if failed {
        let state = ThreadState::Failed {
          reason: "The Outlook reader is not running.".to_string(),
        };
        let _ = proxy.send_event(UserEvent::MailThread(id, state));
      }
    }
    Action::LoadAgenda => {
      let sent = match feed {
        Feed::Live {
          outlook: Some(outlook),
          ..
        } => outlook.load_agenda(),
        Feed::Live { outlook: None, .. } => false,
        Feed::Demo => {
          let state = crate::demo::agenda(now_ms());
          let _ = proxy.send_event(UserEvent::Agenda(state));
          true
        }
      };
      if !sent {
        let state = AgendaState::Failed {
          reason: "The Outlook reader is not running.".to_string(),
        };
        let _ = proxy.send_event(UserEvent::Agenda(state));
      }
    }
    Action::ReleaseOutlook => {
      if let Feed::Live {
        outlook: Some(outlook),
        ..
      } = feed
      {
        outlook.release();
      }
    }
    Action::Background([r, g, b]) => {
      window.set_background_color(Some((r, g, b, 255)));
      if let Err(err) = webview.set_background_color((r, g, b, 255)) {
        tracing::warn!("Cannot set WebView background: {err}");
      }
    }
    Action::Hide => {
      let proxy = proxy.clone();
      system::hide_via_glazewm(move || {
        let _ = proxy.send_event(UserEvent::HideFallback);
      });
    }
  }
}

/// Sends the panel state to the page.
fn render(webview: &WebView, panel: &Panel) {
  let script = match panel.render_script() {
    Ok(script) => script,
    Err(err) => {
      tracing::error!("Cannot encode panel state: {err:#}");
      return;
    }
  };

  if let Err(err) = webview.evaluate_script(&script) {
    tracing::warn!("Cannot update page: {err}");
  }
}

/// Builds the `WebView` serving the embedded page.
fn build_webview(
  window: &tao::window::Window,
  web_context: &mut WebContext,
  proxy: EventLoopProxy<UserEvent>,
  served: Served,
) -> anyhow::Result<WebView> {
  WebViewBuilder::new_with_web_context(web_context)
    .with_custom_protocol(PROTOCOL.to_string(), move |_, request| {
      let path = request.uri().path();
      if let Some(id) = path.strip_prefix("/img/") {
        serve_image(id, &served.images)
      } else if let Some(id) = path.strip_prefix("/appicon/") {
        serve_app_icon(id, &served.app_icons)
      } else {
        serve(&request)
      }
    })
    .with_url(format!("{ORIGIN}/index.html"))
    .with_navigation_handler(|url| url.starts_with(ORIGIN))
    .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
    .with_background_color(INITIAL_BACKGROUND)
    .with_devtools(cfg!(debug_assertions))
    .with_ipc_handler(move |request: Request<String>| {
      match PageMessage::parse(request.body()) {
        Ok(message) => {
          let _ = proxy.send_event(UserEvent::Page(message));
        }
        Err(err) => tracing::warn!("Ignoring page message: {err}"),
      }
    })
    .build(window)
    .context("Cannot create WebView2. Is the WebView2 runtime installed?")
}

/// Creates the viewer's window, painted in the dark themes' colour until
/// the page reports its own.
fn build_window(
  event_loop: &tao::event_loop::EventLoop<UserEvent>,
) -> anyhow::Result<tao::window::Window> {
  WindowBuilder::new()
    .with_title("Notifications")
    .with_window_icon(window_icon())
    .with_inner_size(LogicalSize::new(1000.0, 640.0))
    .with_min_inner_size(LogicalSize::new(280.0, 160.0))
    .with_background_color(INITIAL_BACKGROUND)
    .build(event_loop)
    .context("Cannot create window.")
}

/// Size of the window icon; Windows scales it for the title bar and
/// taskbar.
const WINDOW_ICON_SIZE: u32 = 64;

/// Returns the logo as the window icon.
fn window_icon() -> Option<tao::window::Icon> {
  let rgba = crate::icon_art::render(WINDOW_ICON_SIZE);
  tao::window::Icon::from_rgba(rgba, WINDOW_ICON_SIZE, WINDOW_ICON_SIZE)
    .inspect_err(|err| {
      tracing::warn!("Cannot make the window icon: {err}");
    })
    .ok()
}

/// Local picture files of the current notifications by ID, shared with
/// the page's request handler.
type Images = Arc<Mutex<HashMap<u32, PathBuf>>>;

/// Apps' icons by ID, as read from Windows.
type AppIcons = Arc<Mutex<HashMap<usize, Vec<u8>>>>;

/// What the page's request handler serves besides the embedded assets.
struct Served {
  /// Notifications' local pictures.
  images: Images,
  /// Apps' icons.
  app_icons: AppIcons,
}

/// Serves an app's icon (`/appicon/<id>`).
fn serve_app_icon(
  id: &str,
  icons: &AppIcons,
) -> Response<Cow<'static, [u8]>> {
  let bytes = id
    .parse::<usize>()
    .ok()
    .and_then(|id| icons.lock().ok()?.get(&id).cloned());

  let response = match bytes {
    Some(bytes) => match images::sniff(&bytes) {
      Some(content_type) => Response::builder()
        .header(CONTENT_TYPE, content_type)
        .header("X-Content-Type-Options", "nosniff")
        .header("Cache-Control", "max-age=3600")
        .body(Cow::Owned(bytes)),
      None => not_found_response(),
    },
    None => not_found_response(),
  };

  response.unwrap_or_else(|_| Response::new(Cow::Borrowed(&[][..])))
}

/// An empty 404 response.
fn not_found_response(
) -> Result<Response<Cow<'static, [u8]>>, wry::http::Error> {
  Response::builder()
    .status(StatusCode::NOT_FOUND)
    .body(Cow::Borrowed(&[][..]))
}

/// Shares the current notifications' picture files with the page.
fn share_images(images: &Images, panel: &Panel) {
  if let Ok(mut map) = images.lock() {
    *map = panel.image_files();
  }
}

/// Serves a notification's local picture (`/img/<id>`).
///
/// Only image files inside the per-user app data and temp folders are
/// served, so a toast cannot point the page at any other file.
fn serve_image(id: &str, images: &Images) -> Response<Cow<'static, [u8]>> {
  let not_found = || {
    Response::builder()
      .status(StatusCode::NOT_FOUND)
      .body(Cow::Borrowed(&[][..]))
      .unwrap_or_else(|_| Response::new(Cow::Borrowed(&[][..])))
  };

  let path = id
    .parse::<u32>()
    .ok()
    .and_then(|id| images.lock().ok()?.get(&id).cloned());
  let Some(path) = path else {
    return not_found();
  };

  let roots: Vec<PathBuf> = ["LOCALAPPDATA", "TEMP"]
    .iter()
    .filter_map(|name| std::env::var_os(name).map(PathBuf::from))
    .collect();

  let small = std::fs::metadata(&path).is_ok_and(|meta| {
    meta.is_file() && meta.len() <= images::MAX_IMAGE_BYTES
  });
  if !small || !images::is_allowed(&path, &roots) {
    return not_found();
  }

  let Ok(bytes) = std::fs::read(&path) else {
    return not_found();
  };
  let Some(content_type) = images::sniff(&bytes) else {
    return not_found();
  };

  Response::builder()
    .header(CONTENT_TYPE, content_type)
    .header("X-Content-Type-Options", "nosniff")
    .header("Cache-Control", "no-store")
    .body(Cow::Owned(bytes))
    .unwrap_or_else(|_| not_found())
}

/// Serves an embedded asset.
fn serve(request: &Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
  let path = match request.uri().path() {
    "/" => "/index.html",
    path => path,
  };

  let asset = ASSETS.iter().find(|(asset_path, _, _)| *asset_path == path);

  let response = match asset {
    Some((_, content_type, bytes)) => Response::builder()
      .header(CONTENT_TYPE, *content_type)
      .header("Content-Security-Policy", CSP)
      .header("X-Content-Type-Options", "nosniff")
      .body(Cow::Borrowed(*bytes)),
    None => Response::builder()
      .status(StatusCode::NOT_FOUND)
      .body(Cow::Borrowed(&[][..])),
  };

  response.unwrap_or_else(|_| Response::new(Cow::Borrowed(&[][..])))
}

/// Starts watching the system colours, if possible.
fn color_watcher(
  proxy: &EventLoopProxy<UserEvent>,
) -> Option<system::ColorWatcher> {
  let proxy = proxy.clone();
  match system::ColorWatcher::new(move |colors| {
    let _ = proxy.send_event(UserEvent::Colors(colors));
  }) {
    Ok(watcher) => Some(watcher),
    Err(err) => {
      tracing::warn!("Cannot watch system colours: {err:#}");
      None
    }
  }
}

/// The `WebView2` profile folder, under `%LOCALAPPDATA%`.
///
/// The default (next to the exe) is not writable under Program Files.
fn webview_data_dir() -> anyhow::Result<PathBuf> {
  let local =
    std::env::var_os("LOCALAPPDATA").context("No LOCALAPPDATA.")?;
  Ok(
    PathBuf::from(local)
      .join("glzr.io")
      .join("glazewm-notifications")
      .join("webview2"),
  )
}

/// Current time in milliseconds since the Unix epoch.
fn now_ms() -> i64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map_or(0, |elapsed| {
      i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
    })
}
