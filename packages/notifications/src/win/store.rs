//! Reads toasts' XML from the Windows notification store
//! (`%LOCALAPPDATA%\Microsoft\Windows\Notifications\wpndatabase.db`).
//!
//! `UserNotificationListener` exposes only a toast's text. The store,
//! which Windows keeps for the action center, also has its `launch`
//! argument (the deep link an app opens on click) and images. It is
//! opened read-only and nothing from it is written or logged.

use std::{path::PathBuf, time::Duration};

use anyhow::Context;
use rusqlite::{Connection, OpenFlags};

use crate::toast_xml::{self, StoredToast};

/// How long a read waits while Windows writes to the store.
const BUSY_TIMEOUT: Duration = Duration::from_millis(250);

/// Returns the path of the notification store.
fn store_path() -> anyhow::Result<PathBuf> {
  let local = std::env::var_os("LOCALAPPDATA")
    .context("LOCALAPPDATA is not set.")?;

  Ok(
    PathBuf::from(local)
      .join("Microsoft")
      .join("Windows")
      .join("Notifications")
      .join("wpndatabase.db"),
  )
}

/// Reads every toast in the store.
///
/// Toasts whose payload is not toast XML are skipped.
pub fn read_toasts() -> anyhow::Result<Vec<StoredToast>> {
  let connection = Connection::open_with_flags(
    store_path()?,
    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
  )
  .context("Cannot open the notification store.")?;
  connection.busy_timeout(BUSY_TIMEOUT)?;

  let mut statement = connection.prepare(
    "SELECT n.Id, h.PrimaryId, n.Payload \
     FROM Notification n \
     JOIN NotificationHandler h ON h.RecordId = n.HandlerId \
     WHERE n.Type = 'toast'",
  )?;

  let rows = statement.query_map([], |row| {
    Ok((
      row.get::<_, i64>(0)?,
      row.get::<_, String>(1)?,
      row.get::<_, Option<Vec<u8>>>(2)?,
    ))
  })?;

  let mut toasts = Vec::new();
  for row in rows {
    let (id, aumid, payload) = row?;
    let (Ok(id), Some(payload)) = (u32::try_from(id), payload) else {
      continue;
    };

    if let Some(extras) =
      toast_xml::parse(&String::from_utf8_lossy(&payload))
    {
      toasts.push(StoredToast { id, aumid, extras });
    }
  }

  Ok(toasts)
}
