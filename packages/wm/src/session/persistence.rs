//! Where and when the session is saved, and how it's read back.
//!
//! Saving never blocks the WM loop on disk I/O: a change only marks the
//! session as dirty (see `SaveSchedule`), the snapshot is taken on the
//! WM thread once the debounce delay has passed, and it's serialized and
//! written by a writer thread.

use std::{
  collections::HashMap,
  fs,
  io::Write,
  path::{Path, PathBuf},
  rc::Rc,
  sync::mpsc::{self, RecvTimeoutError},
  thread::JoinHandle,
  time::{Duration, Instant},
};

use serde::Deserialize;
use tracing::{info, warn};
use uuid::Uuid;

use super::snapshot::{
  RuleFingerprints, SessionSnapshot, SNAPSHOT_VERSION,
};
use crate::user_config::UserConfig;

/// Name of the session file, next to the config file.
pub const SESSION_FILE_NAME: &str = "session-state.json";

/// How long after a change the session is saved. Changes in the meantime
/// are saved along with it, so the file is written at most once per
/// this delay.
pub const SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

/// How long the writer waits before it tries again to write a snapshot
/// that it failed to write (e.g. because the file was locked).
pub const WRITE_RETRY_DELAY: Duration = Duration::from_secs(2);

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
///
/// The temporary file is flushed to disk (`sync_all`) before the rename.
/// Without it, a power loss shortly after the rename can leave an empty
/// file behind on some file systems, which would lose the session. The
/// cost is small, since the session is only written after it changed,
/// at most once per `SAVE_DEBOUNCE`, and on the writer thread.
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

  /// Fingerprints of the config's window rules, computed once per
  /// config.
  rules: Rc<RuleFingerprints>,

  /// Process IDs of the windows in the last snapshot, by window ID. A
  /// window's process never changes, so it's only read once per window.
  process_ids: HashMap<Uuid, u32>,

  /// Scratchpad revision when changes were last noted (see
  /// `note_changes`).
  noted_scratchpad_revision: Option<u64>,
}

/// State of an enabled `SessionPersistence`.
#[derive(Debug)]
struct EnabledPersistence {
  /// Path of the session file.
  path: PathBuf,

  /// ID of the current login session (see `login_session_id`).
  session_key: String,

  /// The last snapshot sent to the writer, to skip writing an equal one.
  /// The writer retries a snapshot until it's written, so one that was
  /// sent counts as saved.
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
    self.rules =
      Rc::new(RuleFingerprints::new(&config.all_window_rules()));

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

    match SnapshotWriter::spawn(path.clone(), WRITE_RETRY_DELAY) {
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

  /// Gets the fingerprints of the config's window rules.
  pub fn rules(&self) -> Rc<RuleFingerprints> {
    self.rules.clone()
  }

  /// Takes the cached process IDs of windows (see `set_process_ids`).
  pub fn take_process_ids(&mut self) -> HashMap<Uuid, u32> {
    std::mem::take(&mut self.process_ids)
  }

  /// Caches the process IDs of the windows of the last snapshot, so that
  /// the next snapshot doesn't read them again.
  pub fn set_process_ids(&mut self, process_ids: HashMap<Uuid, u32>) {
    self.process_ids = process_ids;
  }

  /// Records that the state changed. Does nothing if saving is disabled
  /// or a save is already pending, so it's cheap to call on every change.
  pub fn mark_dirty(&mut self) {
    if self.enabled.is_some() && self.schedule.deadline().is_none() {
      self.schedule.mark_dirty(Instant::now());
    }
  }

  /// Records a change if there is one that's saved with the session:
  /// `has_layout_changes` if containers were redrawn (which every change
  /// to the tree or to a window's state queues), or a change of the
  /// scratchpads (see `Scratchpads::revision`).
  ///
  /// Changes of focus alone aren't recorded. The focused window is still
  /// saved with the next change.
  pub fn note_changes(
    &mut self,
    has_layout_changes: bool,
    scratchpad_revision: u64,
  ) {
    let has_scratchpad_changes =
      self.noted_scratchpad_revision.replace(scratchpad_revision)
        != Some(scratchpad_revision);

    if has_layout_changes || has_scratchpad_changes {
      self.mark_dirty();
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
  /// one and `force` is `false`. Forcing it (e.g. on exit) writes the
  /// file even if it was changed or deleted behind the WM's back.
  pub fn save(&mut self, snapshot: SessionSnapshot, force: bool) {
    self.schedule.clear();

    let Some(enabled) = self.enabled.as_mut() else {
      return;
    };

    if !force && enabled.last_saved.as_ref() == Some(&snapshot) {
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
/// Snapshots that queue up while it writes are skipped for the newest. A
/// snapshot that fails to be written is tried again every `retry_delay`
/// until it's written or a newer one replaces it, and once more when the
/// writer stops.
#[derive(Debug)]
struct SnapshotWriter {
  sender: Option<mpsc::Sender<SessionSnapshot>>,
  thread: Option<JoinHandle<()>>,
}

impl SnapshotWriter {
  /// Starts a writer for the given file.
  fn spawn(path: PathBuf, retry_delay: Duration) -> anyhow::Result<Self> {
    let (sender, receiver) = mpsc::channel::<SessionSnapshot>();

    let thread = std::thread::Builder::new()
      .name("session-writer".to_string())
      .spawn(move || Self::run(&path, &receiver, retry_delay))?;

    Ok(Self {
      sender: Some(sender),
      thread: Some(thread),
    })
  }

  /// Loop of the writer thread. Returns once the sender is dropped.
  fn run(
    path: &Path,
    receiver: &mpsc::Receiver<SessionSnapshot>,
    retry_delay: Duration,
  ) {
    // Snapshot that still has to be written, and whether writing it
    // failed before (to log a failure once rather than on every retry).
    let mut pending = None::<SessionSnapshot>;
    let mut is_failing = false;

    loop {
      let next_snapshot = if pending.is_some() {
        receiver.recv_timeout(retry_delay)
      } else {
        receiver.recv().map_err(|_| RecvTimeoutError::Disconnected)
      };

      match next_snapshot {
        Ok(snapshot) => pending = Some(snapshot),
        Err(RecvTimeoutError::Timeout) => {}
        Err(RecvTimeoutError::Disconnected) => {
          // Last attempt for a snapshot that failed so far.
          if let Some(snapshot) = pending {
            if let Err(err) = write_snapshot(path, &snapshot) {
              warn!("Failed to save the session on exit: {err:?}");
            }
          }

          return;
        }
      }

      // Only the newest of the queued snapshots matters.
      while let Ok(newer) = receiver.try_recv() {
        pending = Some(newer);
      }

      let Some(snapshot) = &pending else {
        continue;
      };

      match write_snapshot(path, snapshot) {
        Ok(()) => {
          if is_failing {
            info!("Saved the session again.");
          }

          is_failing = false;
          pending = None;
        }
        Err(err) => {
          if !is_failing {
            warn!(
              "Failed to save the session, retrying every {}s: {err:?}",
              retry_delay.as_secs_f32()
            );
          }

          is_failing = true;
        }
      }
    }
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
      manage_rules: Some(Vec::new()),
    }
  }

  /// Waits up to 10 seconds for a file to exist.
  fn wait_for_file(path: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);

    while Instant::now() < deadline {
      if path.exists() {
        return true;
      }

      std::thread::sleep(Duration::from_millis(10));
    }

    path.exists()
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

    let mut writer =
      SnapshotWriter::spawn(path.clone(), WRITE_RETRY_DELAY)?;
    writer.send(snapshot("key-a"));
    writer.send(snapshot("key-b"));
    writer.finish();

    let contents = fs::read_to_string(&path)?;
    fs::remove_dir_all(&dir)?;

    assert_eq!(parse_snapshot(&contents, "key-b"), Ok(snapshot("key-b")));
    Ok(())
  }

  #[test]
  fn writer_retries_failed_write() -> anyhow::Result<()> {
    let dir = temp_dir();
    let missing_dir = dir.join("missing");
    let path = missing_dir.join(SESSION_FILE_NAME);

    let mut writer =
      SnapshotWriter::spawn(path.clone(), Duration::from_millis(10))?;
    writer.send(snapshot("key-a"));

    // The write fails until the directory exists.
    std::thread::sleep(Duration::from_millis(50));
    assert!(!path.exists());

    fs::create_dir_all(&missing_dir)?;
    let is_written = wait_for_file(&path);
    writer.finish();

    let contents = fs::read_to_string(&path)?;
    fs::remove_dir_all(&dir)?;

    assert!(is_written, "The failed write is retried.");
    assert_eq!(parse_snapshot(&contents, "key-a"), Ok(snapshot("key-a")));
    Ok(())
  }

  #[test]
  fn writer_retries_failed_write_on_finish() -> anyhow::Result<()> {
    let dir = temp_dir();
    let missing_dir = dir.join("missing");
    let path = missing_dir.join(SESSION_FILE_NAME);

    // Too long a delay to retry before `finish`.
    let mut writer =
      SnapshotWriter::spawn(path.clone(), Duration::from_secs(3600))?;
    writer.send(snapshot("key-a"));
    std::thread::sleep(Duration::from_millis(50));

    fs::create_dir_all(&missing_dir)?;
    writer.finish();

    let contents = fs::read_to_string(&path)?;
    fs::remove_dir_all(&dir)?;

    assert_eq!(parse_snapshot(&contents, "key-a"), Ok(snapshot("key-a")));
    Ok(())
  }

  #[test]
  fn disabled_persistence_does_nothing() {
    let mut persistence = SessionPersistence::default();
    persistence.configure(&UserConfig::mock_from_yaml("{}"));

    // A config without a path (as in tests) has nowhere to save.
    assert!(!persistence.is_enabled());

    persistence.mark_dirty();
    persistence.note_changes(true, 1);
    assert_eq!(persistence.deadline(), None);
    assert_eq!(persistence.load(), None);
  }

  #[test]
  fn notes_only_saved_changes() -> anyhow::Result<()> {
    let dir = temp_dir();
    let mut persistence = SessionPersistence::default();
    let mut config = UserConfig::mock_from_yaml("{}");
    config.path = dir.join("config.yaml");
    persistence.configure(&config);

    let is_enabled = persistence.is_enabled();
    let mut deadlines = Vec::new();

    // The first note records the scratchpads' revision.
    persistence.note_changes(false, 7);
    deadlines.push(persistence.deadline().is_some());
    persistence.schedule.clear();

    // Nothing changed, e.g. only the focus.
    persistence.note_changes(false, 7);
    deadlines.push(persistence.deadline().is_some());

    // The scratchpads changed.
    persistence.note_changes(false, 8);
    deadlines.push(persistence.deadline().is_some());
    persistence.schedule.clear();

    // Containers were redrawn.
    persistence.note_changes(true, 8);
    deadlines.push(persistence.deadline().is_some());

    persistence.finish();
    fs::remove_dir_all(&dir)?;

    // The login session can always be identified on Windows. Elsewhere,
    // saving stays disabled without it.
    #[cfg(target_os = "windows")]
    assert!(is_enabled);

    if is_enabled {
      assert_eq!(deadlines, [true, false, true, true]);
    }

    Ok(())
  }
}
