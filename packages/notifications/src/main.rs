//! `glazewm-notifications`: a notifications viewer for `GlazeWM`, opened
//! as a scratchpad.
#![cfg_attr(not(windows), allow(dead_code))]
#![cfg_attr(windows, windows_subsystem = "windows")]

mod activator;
mod agenda;
mod badges;
mod classify;
mod demo;
mod icon_art;
mod images;
mod ipc;
mod mail;
mod mail_html;
mod model;
mod panel;
mod settings;
mod slack_read;
mod themes;
mod toast_xml;
mod view;
#[cfg(windows)]
mod win;

use clap::Parser;

/// Command-line arguments.
#[derive(Debug, Parser)]
#[command(
  name = "glazewm-notifications",
  about = "Notifications viewer for GlazeWM."
)]
pub struct Args {
  /// Theme to use instead of the saved one (ID or name, e.g. `nord`).
  #[arg(long)]
  pub theme: Option<String>,

  /// Show fake notifications instead of the system's.
  #[arg(long)]
  pub demo: bool,
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
  let filter = tracing_subscriber::EnvFilter::try_from_default_env()
    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

  // The exe has no console, so log to a file. Only the app's own steps
  // are logged, never notification text.
  match win::app::open_log_file() {
    Ok(file) => tracing_subscriber::fmt()
      .with_env_filter(filter)
      .with_ansi(false)
      .with_writer(std::sync::Mutex::new(file))
      .init(),
    Err(_) => tracing_subscriber::fmt().with_env_filter(filter).init(),
  }

  let result = win::app::run(&Args::parse());
  if let Err(err) = &result {
    tracing::error!("Exiting: {err:#}");
  }
  result
}

#[cfg(not(windows))]
fn main() {
  let _ = Args::parse();
  eprintln!("glazewm-notifications is only supported on Windows.");
  std::process::exit(1);
}
