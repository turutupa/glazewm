//! Where and when the session is saved, and how it's read back.
//!
//! Saving never blocks the WM loop on disk I/O: a change only marks the
//! session as dirty (see `SaveSchedule`), the snapshot is taken on the
//! WM thread once the debounce delay has passed, and it's serialized and
//! written by a writer thread.

use std::{
  fs,
  io::Write,
  path::{Path, PathBuf},
  sync::mpsc,
  thread::JoinHandle,
  time::{Duration, Instant},
};

use serde::Deserialize;
use tracing::{info, warn};

use super::snapshot::{SessionSnapshot, SNAPSHOT_VERSION};
use crate::user_config::UserConfig;

/// Name of the session file, next to the config file.
pub const SESSION_FILE_NAME: &str = "session-state.json";

/// How long after a change the session is saved. Changes in the meantime
/// are saved along with it, so the file is written at most once per
/// this delay.
pub const SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

/// When the session is to be saved next.
///
/// The first change after a save schedules the next save `SAVE_DEBOUNCE`
/// later; changes until then don't move it. So a save is never more than
/// `SAVE_DEBOUNCE` behind the last change, even while changes keep
/// coming (e.g. during a drag).
#[derive(Debug, Default)]
pub struct SaveSchedule {
  deadline: Option<Instant>,
}

impl SaveSchedule {
  /// Records a change at `now`.
  pub fn mark_dirty(&mut self, now: Instant) {
    if self.deadline.is_none() {
      self.deadline = Some(now + SAVE_DEBOUNCE);
    }
  }

  /// Gets when the next save is due, if a change is pending.
  pub fn deadline(&self) -> Option<Instant> {
    self.deadline
  }

  /// Whether a save is due at `now`. If so, the pending change counts as
  /// saved.
  pub fn take_due(&mut self, now: Instant) -> bool {
    let is_due = self.deadline.is_some_and(|deadline| deadline <= now);

    if is_due {
      self.deadline = None;
    }

    is_due
  }

  /// Forgets the pending change, e.g. when it's saved right away.
  pub fn clear(&mut self) {
    self.deadline = None;
  }
}

/// Why a session file isn't restored.
#[derive(Debug, PartialEq)]
pub enum IgnoredReason {
  /// The file isn't valid JSON, or doesn't fit the snapshot format.
  Corrupt(String),

  /// The file has another version of the format.
  UnknownVersion(u32),

  /// The file is from another login session (e.g. before a reboot), so
  /// its window handles mean nothing now.
  OtherSession,
}

impl std::fmt::Display for IgnoredReason {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Corrupt(err) => write!(f, "it can't be read ({err})"),
      Self::UnknownVersion(version) => {
        write!(f, "it has version {version} instead of {SNAPSHOT_VERSION}")
      }
      Self::OtherSession => write!(f, "it's from another login session"),
    }
  }
}

/// Parses the contents of a session file, and checks that it can be
/// restored in the given login session.
pub fn parse_snapshot(
  contents: &str,
  session_key: &str,
) -> Result<SessionSnapshot, IgnoredReason> {
  /// Just the version, which is read before the rest so that a file of
  /// another version is reported as such rather than as corrupt.
  #[derive(Deserialize)]
  struct VersionProbe {
    version: u32,
  }

  let probe = serde_json::from_str::<VersionProbe>(contents)
    .map_err(|err| IgnoredReason::Corrupt(err.to_string()))?;

  if probe.version != SNAPSHOT_VERSION {
    return Err(IgnoredReason::UnknownVersion(probe.version));
  }

  let snapshot = serde_json::from_str::<SessionSnapshot>(contents)
    .map_err(|err| IgnoredReason::Corrupt(err.to_string()))?;

  if snapshot.session_key != session_key {
    return Err(IgnoredReason::OtherSession);
  }

  Ok(snapshot)
}

/// Writes a snapshot to the given path atomically: to a temporary file
/// next to it first, which then replaces it.
pub fn write_snapshot(
  path: &Path,
  snapshot: &SessionSnapshot,
) -> anyhow::Result<()> {
  let contents = serde_json::to_vec_pretty(snapshot)?;
  let temp_path = path.with_extension("json.tmp");

  {
    let mut file = fs::File::create(&temp_path)?;
    file.write_all(&contents)?;
    file.sync_all()?;
  }

  fs::rename(&temp_path, path)?;
  Ok(())
}

/// Saving and loading of the session (`general.restore_session`).
///
/// Disabled until `configure` enables it, and whenever the option is off
/// or the login session can't be identified.
#[derive(Debug, Default)]
pub struct SessionPersistence {
  enabled: Option<EnabledPersistence>,
  schedule: SaveSchedule,
}

/// State of an enabled `SessionPersistence`.
#[derive(Debug)]
struct EnabledPersistence {
  /// Path of the session file.
  path: PathBuf,

  /// ID of the current login session (see `login_session_id`).
  session_key: String,

  /// The last snapshot sent to the writer, to skip writing an equal one.
  last_saved: Option<SessionSnapshot>,

  /// Thread that writes snapshots to the file.
  writer: SnapshotWriter,
}

impl SessionPersistence {
  /// Enables or disables saving per the config.
  ///
  /// Turning it off deletes the session file, so that a later start
  /// doesn't restore an outdated session.
  pub fn configure(&mut self, config: &UserConfig) {
    let path = config
      .path
      .parent()
      .filter(|dir| !dir.as_os_str().is_empty())
      .map(|dir| dir.join(SESSION_FILE_NAME));

    if !config.value.general.restore_session {
      self.disable();

      if let Some(path) = path {
        remove_session_file(&path);
      }

      return;
    }

    let Some(path) = path else {
      self.disable();
      return;
    };

    if self
      .enabled
      .as_ref()
      .is_some_and(|enabled| enabled.path == path)
    {
      return;
    }

    self.disable();

    let session_key = match wm_platform::login_session_id() {
      Ok(session_key) => session_key,
      Err(err) => {
        info!(
          "Not saving the session, as the login session is unknown: {err}"
        );
        return;
      }
    };

    match SnapshotWriter::spawn(path.clone()) {
      Ok(writer) => {
        self.enabled = Some(EnabledPersistence {
          path,
          session_key,
          last_saved: None,
          writer,
        });
      }
      Err(err) => warn!("Failed to start the session writer: {err:?}"),
    }
  }

  /// Stops saving, after writing what's pending.
  fn disable(&mut self) {
    if let Some(mut enabled) = self.enabled.take() {
      enabled.writer.finish();
    }

    self.schedule.clear();
  }

  /// Whether the session is saved.
  #[cfg(test)]
  pub fn is_enabled(&self) -> bool {
    self.enabled.is_some()
  }

  /// Gets the ID of the current login session, if saving is enabled.
  pub fn session_key(&self) -> Option<&str> {
    self
      .enabled
      .as_ref()
      .map(|enabled| enabled.session_key.as_str())
  }

  /// Reads the saved session, if it can be restored now.
  ///
  /// Returns `None` (and logs why) if saving is disabled, there is no
  /// session file, or it can't be restored (see `IgnoredReason`).
  pub fn load(&self) -> Option<SessionSnapshot> {
    let enabled = self.enabled.as_ref()?;

    let contents = match fs::read_to_string(&enabled.path) {
      Ok(contents) => contents,
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
        info!("No saved session to restore.");
        return None;
      }
      Err(err) => {
        info!(
          "Not restoring the saved session, as it can't be read: {err}"
        );
        return None;
      }
    };

    match parse_snapshot(&contents, &enabled.session_key) {
      Ok(snapshot) => Some(snapshot),
      Err(reason) => {
        info!("Not restoring the saved session, as {reason}.");
        None
      }
    }
  }

  /// Records that the state changed. Does nothing if saving is disabled
  /// or a save is already pending, so it's cheap to call on every change.
  pub fn mark_dirty(&mut self) {
    if self.enabled.is_some() && self.schedule.deadline().is_none() {
      self.schedule.mark_dirty(Instant::now());
    }
  }

  /// Gets when the next save is due, if one is pending.
  pub fn deadline(&self) -> Option<Instant> {
    self.schedule.deadline()
  }

  /// Whether a save is due at `now` (see `SaveSchedule::take_due`).
  pub fn take_due(&mut self, now: Instant) -> bool {
    self.schedule.take_due(now)
  }

  /// Hands a snapshot to the writer thread, unless it equals the last
  /// one.
  pub fn save(&mut self, snapshot: SessionSnapshot) {
    self.schedule.clear();

    let Some(enabled) = self.enabled.as_mut() else {
      return;
    };

    if enabled.last_saved.as_ref() == Some(&snapshot) {
      return;
    }

    enabled.writer.send(snapshot.clone());
    enabled.last_saved = Some(snapshot);
  }

  /// Waits for the writer thread to write what it was given, and stops
  /// saving, e.g. on exit.
  pub fn finish(&mut self) {
    self.disable();
  }
}

/// Deletes the session file, if there is one.
fn remove_session_file(path: &Path) {
  match fs::remove_file(path) {
    Ok(()) => info!("Removed the saved session."),
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
    Err(err) => warn!("Failed to remove the saved session: {err}"),
  }
}

/// Thread that writes snapshots to the session file, so that the WM loop
/// never waits on the disk.
///
/// Snapshots that queue up while it writes are skipped for the newest.
#[derive(Debug)]
struct SnapshotWriter {
  sender: Option<mpsc::Sender<SessionSnapshot>>,
  thread: Option<JoinHandle<()>>,
}

impl SnapshotWriter {
  /// Starts a writer for the given file.
  fn spawn(path: PathBuf) -> anyhow::Result<Self> {
    let (sender, receiver) = mpsc::channel::<SessionSnapshot>();

    let thread = std::thread::Builder::new()
      .name("session-writer".to_string())
      .spawn(move || {
        while let Ok(mut snapshot) = receiver.recv() {
          // Only the newest of the queued snapshots matters.
          while let Ok(newer) = receiver.try_recv() {
            snapshot = newer;
          }

          if let Err(err) = write_snapshot(&path, &snapshot) {
            warn!("Failed to save the session: {err:?}");
          }
        }
      })?;

    Ok(Self {
      sender: Some(sender),
      thread: Some(thread),
    })
  }

  /// Queues a snapshot to write.
  fn send(&self, snapshot: SessionSnapshot) {
    if let Some(sender) = &self.sender {
      if sender.send(snapshot).is_err() {
        warn!("Session writer stopped. Not saving the session.");
      }
    }
  }

  /// Waits until the queued snapshots are written, and stops the thread.
  fn finish(&mut self) {
    self.sender = None;

    if let Some(thread) = self.thread.take() {
      if thread.join().is_err() {
        warn!("Session writer panicked.");
      }
    }
  }
}

impl Drop for SnapshotWriter {
  fn drop(&mut self) {
    self.finish();
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::session::snapshot::SavedScratchpads;

  /// Creates an empty snapshot for the given login session.
  fn snapshot(session_key: &str) -> SessionSnapshot {
    SessionSnapshot {
      version: SNAPSHOT_VERSION,
      session_key: session_key.to_string(),
      monitors: Vec::new(),
      focused_window_id: None,
      recent_workspace_name: Some("2".to_string()),
      scratchpads: SavedScratchpads::default(),
    }
  }

  /// Creates an empty directory for a test, under the system's temp
  /// directory.
  fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir()
      .join(format!("glazewm-session-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("temp dir");
    dir
  }

  #[test]
  fn schedule_saves_once_per_debounce() {
    let start = Instant::now();
    let mut schedule = SaveSchedule::default();

    assert_eq!(schedule.deadline(), None);
    assert!(!schedule.take_due(start + SAVE_DEBOUNCE));

    schedule.mark_dirty(start);

    // Later changes don't push the save back.
    schedule.mark_dirty(start + Duration::from_millis(300));
    assert_eq!(schedule.deadline(), Some(start + SAVE_DEBOUNCE));

    assert!(!schedule.take_due(start + Duration::from_millis(499)));
    assert!(schedule.take_due(start + SAVE_DEBOUNCE));

    // Saved: nothing pending until the next change.
    assert_eq!(schedule.deadline(), None);
    assert!(!schedule.take_due(start + SAVE_DEBOUNCE * 4));

    let later = start + Duration::from_secs(10);
    schedule.mark_dirty(later);
    assert_eq!(schedule.deadline(), Some(later + SAVE_DEBOUNCE));

    schedule.clear();
    assert_eq!(schedule.deadline(), None);
  }

  #[test]
  fn parses_snapshot_of_same_session() {
    let saved = snapshot("key-a");
    let contents = serde_json::to_string(&saved).expect("serialize");

    assert_eq!(parse_snapshot(&contents, "key-a"), Ok(saved));
  }

  #[test]
  fn ignores_snapshot_of_other_session() {
    let contents =
      serde_json::to_string(&snapshot("key-a")).expect("serialize");

    assert_eq!(
      parse_snapshot(&contents, "key-b"),
      Err(IgnoredReason::OtherSession)
    );
  }

  #[test]
  fn ignores_unknown_version() {
    let mut value =
      serde_json::to_value(snapshot("key-a")).expect("serialize");
    value["version"] = serde_json::json!(SNAPSHOT_VERSION + 1);

    // A newer version may change anything else too.
    value["monitors"] = serde_json::json!("changed");

    assert_eq!(
      parse_snapshot(&value.to_string(), "key-a"),
      Err(IgnoredReason::UnknownVersion(SNAPSHOT_VERSION + 1))
    );
  }

  #[test]
  fn ignores_corrupt_file() {
    for contents in ["", "{", "null", "{\"version\": 1}", "\u{0}garbage"] {
      assert!(
        matches!(
          parse_snapshot(contents, "key-a"),
          Err(IgnoredReason::Corrupt(_))
        ),
        "{contents:?} should be corrupt"
      );
    }

    // Cut off mid-write.
    let contents =
      serde_json::to_string(&snapshot("key-a")).expect("serialize");
    let truncated = &contents[..contents.len() / 2];

    assert!(matches!(
      parse_snapshot(truncated, "key-a"),
      Err(IgnoredReason::Corrupt(_))
    ));
  }

  #[test]
  fn writes_snapshot_atomically() -> anyhow::Result<()> {
    let dir = temp_dir();
    let path = dir.join(SESSION_FILE_NAME);

    write_snapshot(&path, &snapshot("key-a"))?;
    write_snapshot(&path, &snapshot("key-b"))?;

    let contents = fs::read_to_string(&path)?;
    let leftovers = fs::read_dir(&dir)?.count();
    fs::remove_dir_all(&dir)?;

    assert_eq!(parse_snapshot(&contents, "key-b"), Ok(snapshot("key-b")));
    assert_eq!(leftovers, 1, "No temporary file is left behind.");
    Ok(())
  }

  #[test]
  fn writer_writes_newest_snapshot() -> anyhow::Result<()> {
    let dir = temp_dir();
    let path = dir.join(SESSION_FILE_NAME);

    let mut writer = SnapshotWriter::spawn(path.clone())?;
    writer.send(snapshot("key-a"));
    writer.send(snapshot("key-b"));
    writer.finish();

    let contents = fs::read_to_string(&path)?;
    fs::remove_dir_all(&dir)?;

    assert_eq!(parse_snapshot(&contents, "key-b"), Ok(snapshot("key-b")));
    Ok(())
  }

  #[test]
  fn disabled_persistence_does_nothing() {
    let mut persistence = SessionPersistence::default();
    persistence.configure(&UserConfig::mock_from_yaml("{}"));

    // A config without a path (as in tests) has nowhere to save.
    assert!(!persistence.is_enabled());

    persistence.mark_dirty();
    assert_eq!(persistence.deadline(), None);
    assert_eq!(persistence.load(), None);
  }
}
