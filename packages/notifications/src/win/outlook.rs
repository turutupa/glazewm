//! Reads whole mail conversations and the day's meetings from classic
//! Outlook, through its automation object model, for the opt-in
//! full-mail view and Today panel.
//!
//! Runs on a thread of its own. Outlook is started (without a window)
//! on the first request and released after `IDLE` without requests, when
//! both options are turned off and when the app closes, so an Outlook
//! this worker started exits again. Mail and meeting content is never
//! logged.

use std::{
  sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
  thread,
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, Context};
use windows::{
  core::PCWSTR,
  Win32::{
    Foundation::SYSTEMTIME,
    Globalization::{GetDateFormatEx, DATE_SHORTDATE},
    System::{
      Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
        COINIT_DISABLE_OLE1DDE,
      },
      SystemInformation::GetLocalTime,
    },
  },
};

use super::dispatch::{local_time_to_unix_ms, Object, Value};
use crate::{
  agenda::{
    clean_location, clean_title, join_link, order_agenda, AgendaState,
    Date, Meeting, AGENDA_DAYS,
  },
  mail::{
    best_match, order_thread, thread_subject, MailMessage, MailQuery,
    ThreadState,
  },
};

/// How long Outlook is kept after the last request.
const IDLE: Duration = Duration::from_mins(10);

/// How often a mail Outlook does not have yet is looked for again; it
/// may still be syncing (a toast can come before Outlook has the mail).
const SYNC_RETRIES: u32 = 4;

/// Wait between those looks.
const SYNC_RETRY_DELAY: Duration = Duration::from_secs(15);

/// Most folders searched under the inbox.
const MAX_FOLDERS: usize = 100;

/// Most mails with the toast's subject considered per folder.
const MAX_CANDIDATES: usize = 500;

/// Most items of one conversation read.
const MAX_CONVERSATION_ITEMS: usize = 200;

/// `olFolderInbox`.
const FOLDER_INBOX: i32 = 6;

/// `olMailItem`, a folder's default item type for mail folders.
const MAIL_ITEM: i32 = 0;

/// `olUserItems`, a table's items (not hidden ones).
const USER_ITEMS: i32 = 0;

/// `olFolderCalendar`.
const FOLDER_CALENDAR: i32 = 9;

/// Most calendar items read for the agenda (recurring meetings come as
/// one item per occurrence).
const MAX_CALENDAR_ITEMS: usize = 150;

/// `olFree`, a meeting's busy status that leaves the user free.
const BUSY_FREE: i32 = 0;

/// `olTentative`, a tentative busy status.
const BUSY_TENTATIVE: i32 = 1;

/// `olResponseTentative`.
const RESPONSE_TENTATIVE: i32 = 2;

/// `olResponseDeclined`.
const RESPONSE_DECLINED: i32 = 4;

/// `olMeetingCanceled` and `olMeetingReceivedAndCanceled`.
const MEETING_CANCELED: [i32; 2] = [5, 7];

/// What the worker is asked to do.
enum Request {
  /// Read a mail's conversation.
  Load(MailQuery),
  /// Read today's and tomorrow's meetings.
  Agenda,
  /// Let Outlook go now (the options that use it were turned off).
  Release,
  /// Let Outlook go and end.
  Stop,
}

/// An answer from the worker.
pub enum OutlookEvent {
  /// A mail's conversation, by notification ID.
  Thread(u32, ThreadState),
  /// The day's meetings.
  Agenda(AgendaState),
}

/// The running worker.
pub struct OutlookReader {
  /// Requests to the worker.
  requests: Sender<Request>,
  /// Closes when the worker's thread ends.
  ended: Receiver<()>,
}

impl OutlookReader {
  /// Asks for a mail's conversation; the answer comes through the
  /// callback given to `spawn`.
  ///
  /// Returns `false` when the worker is gone.
  pub fn load(&self, query: MailQuery) -> bool {
    self.requests.send(Request::Load(query)).is_ok()
  }

  /// Asks for today's and tomorrow's meetings; the answer comes through
  /// the callback given to `spawn`.
  ///
  /// Returns `false` when the worker is gone.
  pub fn load_agenda(&self) -> bool {
    self.requests.send(Request::Agenda).is_ok()
  }

  /// Lets Outlook go now, so an Outlook the worker started exits; it is
  /// started again by the next lookup.
  pub fn release(&self) {
    let _ = self.requests.send(Request::Release);
  }

  /// Ends the worker, letting Outlook go, and waits for it up to
  /// `timeout`.
  ///
  /// Without this, an Outlook the worker started outlives the app until
  /// COM notices the app is gone (minutes).
  ///
  /// Returns whether the worker ended in time.
  pub fn stop(&self, timeout: Duration) -> bool {
    let _ = self.requests.send(Request::Stop);
    matches!(
      self.ended.recv_timeout(timeout),
      Err(RecvTimeoutError::Disconnected) | Ok(())
    )
  }
}

/// Starts the worker on a thread of its own.
///
/// Each request is answered once through `on_event`, on the worker's
/// thread. Returns `None` when the thread cannot start.
pub fn spawn(
  on_event: impl Fn(OutlookEvent) + Send + 'static,
) -> Option<OutlookReader> {
  let (requests, receiver) = mpsc::channel();
  let (ended_sender, ended) = mpsc::channel::<()>();

  let spawned =
    thread::Builder::new()
      .name("outlook".to_string())
      .spawn(move || {
        // Dropped when the thread ends, which `stop` waits for.
        let _ended = ended_sender;

        // SAFETY: Initializes COM on this new thread and uninitializes it
        // before the thread ends.
        let init = unsafe {
          CoInitializeEx(
            None,
            COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
          )
        };

        if init.is_ok() {
          Worker::new(&on_event).serve(&receiver);
          // SAFETY: Balances the successful `CoInitializeEx` above; every
          // COM object was dropped with the worker.
          unsafe { CoUninitialize() };
        } else {
          tracing::warn!("Cannot start COM for Outlook: {init:?}");
          let reason = || "Outlook cannot be reached.".to_string();
          while let Ok(request) = receiver.recv() {
            match request {
              Request::Load(query) => on_event(OutlookEvent::Thread(
                query.id,
                ThreadState::Failed { reason: reason() },
              )),
              Request::Agenda => {
                on_event(OutlookEvent::Agenda(AgendaState::Failed {
                  reason: reason(),
                }));
              }
              Request::Release => {}
              Request::Stop => break,
            }
          }
        }
      });

  match spawned {
    Ok(_) => Some(OutlookReader { requests, ended }),
    Err(err) => {
      tracing::warn!("Cannot start the Outlook reader: {err}");
      None
    }
  }
}

/// A lookup waiting for Outlook to sync.
struct Retry {
  /// The lookup.
  query: MailQuery,
  /// When to look again.
  due: Instant,
  /// Looks done so far.
  tries: u32,
}

/// The worker's state, on its thread.
struct Worker<'a> {
  /// Called with each answer.
  on_event: &'a dyn Fn(OutlookEvent),
  /// The open connection to Outlook, if any.
  session: Option<Session>,
  /// Lookups waiting for Outlook to sync.
  retries: Vec<Retry>,
  /// When the last lookup was done.
  last_used: Instant,
}

impl<'a> Worker<'a> {
  /// Creates an idle worker.
  fn new(on_event: &'a dyn Fn(OutlookEvent)) -> Self {
    Self {
      on_event,
      session: None,
      retries: Vec::new(),
      last_used: Instant::now(),
    }
  }

  /// Lets Outlook go and drops waiting lookups.
  fn release(&mut self, why: &str) {
    self.retries.clear();
    if self.session.take().is_some() {
      tracing::info!("Released Outlook ({why}).");
    }
  }

  /// Answers requests until asked to stop or the app is gone, then lets
  /// Outlook go.
  fn serve(&mut self, receiver: &Receiver<Request>) {
    loop {
      let now = Instant::now();
      let timeout = self
        .retries
        .iter()
        .map(|retry| retry.due.saturating_duration_since(now))
        .min()
        .unwrap_or(IDLE);

      match receiver.recv_timeout(timeout) {
        Ok(Request::Load(query)) => {
          self.retries.retain(|retry| retry.query.id != query.id);
          self.look_up(query, 0);
        }
        Ok(Request::Agenda) => self.read_agenda(),
        Ok(Request::Release) => self.release("no longer used"),
        Ok(Request::Stop) | Err(RecvTimeoutError::Disconnected) => {
          self.release("closing");
          break;
        }
        Err(RecvTimeoutError::Timeout) => {
          let now = Instant::now();
          let (due, waiting) = std::mem::take(&mut self.retries)
            .into_iter()
            .partition(|retry| retry.due <= now);
          self.retries = waiting;
          for retry in due {
            self.look_up(retry.query, retry.tries);
          }

          if self.retries.is_empty() && self.last_used.elapsed() >= IDLE {
            self.release("idle");
          }
        }
      }
    }
  }

  /// Looks a mail up and answers, or schedules another look when
  /// Outlook does not have it yet.
  fn look_up(&mut self, query: MailQuery, tries: u32) {
    self.last_used = Instant::now();
    let started = Instant::now();
    let state = self.load(&query);

    if state == ThreadState::Missing && tries < SYNC_RETRIES {
      tracing::info!(
        "Mail {} not in Outlook yet; looking again (try {}).",
        query.id,
        tries + 1
      );
      self.retries.push(Retry {
        query,
        due: Instant::now() + SYNC_RETRY_DELAY,
        tries: tries + 1,
      });
      return;
    }

    match &state {
      ThreadState::Ready { messages } => tracing::info!(
        "Read a conversation of {} messages for mail {} in {} ms.",
        messages.len(),
        query.id,
        started.elapsed().as_millis()
      ),
      ThreadState::Missing => {
        tracing::info!("Mail {} is not in Outlook.", query.id);
      }
      ThreadState::Failed { .. } | ThreadState::Loading => {}
    }
    (self.on_event)(OutlookEvent::Thread(query.id, state));
  }

  /// Reads the conversation of the toast's mail.
  fn load(&mut self, query: &MailQuery) -> ThreadState {
    match self.with_session(|session| session.conversation(query)) {
      Ok(Some(messages)) => ThreadState::Ready { messages },
      Ok(None) => ThreadState::Missing,
      Err(reason) => ThreadState::Failed { reason },
    }
  }

  /// Reads today's and tomorrow's meetings and answers.
  fn read_agenda(&mut self) {
    self.last_used = Instant::now();
    let started = Instant::now();

    let state = match self.with_session(Session::agenda) {
      Ok(meetings) => {
        tracing::info!(
          "Read {} meetings in {} ms.",
          meetings.len(),
          started.elapsed().as_millis()
        );
        AgendaState::Ready {
          meetings,
          read_ms: now_ms(),
        }
      }
      Err(reason) => AgendaState::Failed { reason },
    };
    (self.on_event)(OutlookEvent::Agenda(state));
  }

  /// Runs `read` on the connection to Outlook, opening one if needed.
  ///
  /// A connection Outlook dropped (the user closed it) fails once, so a
  /// failed read is tried again on a new connection. Returns the reason
  /// for the user when it fails.
  fn with_session<T>(
    &mut self,
    read: impl Fn(&Session) -> anyhow::Result<T>,
  ) -> Result<T, String> {
    let mut last_error = None;

    for _ in 0..2 {
      let session = match self.session.take() {
        Some(session) => session,
        None => match Session::open() {
          Ok(session) => session,
          Err(err) => {
            tracing::warn!("Cannot open Outlook: {err:#}");
            return Err(err.to_string());
          }
        },
      };

      match read(&session) {
        Ok(value) => {
          self.session = Some(session);
          return Ok(value);
        }
        Err(err) => {
          tracing::warn!("Cannot read from Outlook: {err:#}");
          last_error = Some(err);
        }
      }
    }

    Err(last_error.map_or_else(
      || "Outlook cannot be read.".to_string(),
      |err| format!("Outlook cannot be read: {err}"),
    ))
  }
}

/// Current time in milliseconds since the Unix epoch.
fn now_ms() -> i64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_or(0, |elapsed| {
      i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
    })
}

/// Today in local time.
fn local_today() -> Date {
  // SAFETY: Takes no arguments and returns the local time.
  let now = unsafe { GetLocalTime() };
  Date {
    year: i32::from(now.wYear),
    month: u32::from(now.wMonth),
    day: u32::from(now.wDay),
  }
}

/// A day as a `SYSTEMTIME` at midnight.
fn midnight(day: Date) -> anyhow::Result<SYSTEMTIME> {
  Ok(SYSTEMTIME {
    wYear: u16::try_from(day.year)?,
    wMonth: u16::try_from(day.month)?,
    wDay: u16::try_from(day.day)?,
    ..SYSTEMTIME::default()
  })
}

/// A day in the user's short date form ("18/12/2026", "12/18/2026"),
/// which Outlook's item filters read.
fn short_date(day: Date) -> anyhow::Result<String> {
  let time = midnight(day)?;
  let mut buffer = [0u16; 128];
  // SAFETY: Reads `time` and writes at most the buffer's length; the
  // null locale, format and calendar mean the user's defaults.
  let written = unsafe {
    GetDateFormatEx(
      PCWSTR::null(),
      DATE_SHORTDATE,
      Some(&raw const time),
      PCWSTR::null(),
      Some(&mut buffer),
      PCWSTR::null(),
    )
  };
  let length = usize::try_from(written)?;
  if length == 0 {
    bail!("Cannot format a date.");
  }
  Ok(String::from_utf16_lossy(&buffer[..length - 1]))
}

/// A day in the US form ("12/18/2026"), which Outlook also reads.
fn us_date(day: Date) -> String {
  format!("{}/{}/{}", day.month, day.day, day.year)
}

/// Builds an Outlook item filter (Jet) for items that overlap the days
/// from `from` up to `to` (dates written as Outlook reads them).
fn overlap_filter(from: &str, to: &str) -> String {
  let quote = |text: &str| text.replace('\'', "''");
  format!("[Start] < '{}' AND [End] > '{}'", quote(to), quote(from))
}

/// A connection to Outlook's mail store.
struct Session {
  /// The MAPI namespace.
  namespace: Object,
  /// The user's display name, which marks their own messages.
  me: String,
  /// The application, held so Outlook stays up while in use.
  _app: Object,
}

impl Session {
  /// Connects to Outlook, starting it if needed.
  fn open() -> anyhow::Result<Self> {
    let app = Object::create("Outlook.Application")
      .context("Classic Outlook is not available.")?;
    let namespace = app
      .call_object("GetNamespace", &[Value::text_arg("MAPI")])?
      .context("Outlook has no mail store.")?;
    let me = namespace
      .get_object("CurrentUser")
      .and_then(|user| user.get("Name")?.text())
      .unwrap_or_default();

    tracing::info!("Connected to Outlook.");
    Ok(Self {
      namespace,
      me,
      _app: app,
    })
  }

  /// Reads the conversation of the toast's mail, oldest first.
  ///
  /// Returns `None` when the mail is not in Outlook.
  fn conversation(
    &self,
    query: &MailQuery,
  ) -> anyhow::Result<Option<Vec<MailMessage>>> {
    let Some(mail) = self.find(query)? else {
      return Ok(None);
    };

    let mut messages = Vec::new();
    // Stores without conversations (some shared ones) have none.
    if let Ok(Some(conversation)) =
      mail.call_object("GetConversation", &[])
    {
      let roots = conversation
        .call_object("GetRootItems", &[])?
        .context("The conversation has no messages.")?;
      let mut budget = MAX_CONVERSATION_ITEMS;
      self.walk(&conversation, &roots, &mut budget, &mut messages)?;
    }

    if messages.is_empty() {
      messages.extend(self.message(&mail)?);
    }
    Ok(Some(order_thread(messages)))
  }

  /// Reads `items` and their replies, depth first, at most `budget` of
  /// them.
  fn walk(
    &self,
    conversation: &Object,
    items: &Object,
    budget: &mut usize,
    messages: &mut Vec<MailMessage>,
  ) -> anyhow::Result<()> {
    let count = items.get("Count")?.int()?;

    for index in 1..=count {
      if *budget == 0 {
        return Ok(());
      }
      *budget -= 1;

      let Some(item) =
        items.call_object("Item", &[Value::int_arg(index)])?
      else {
        continue;
      };

      match self.message(&item) {
        Ok(message) => messages.extend(message),
        Err(err) => tracing::info!("Skipped a conversation item: {err:#}"),
      }

      if let Some(children) = conversation
        .call_object("GetChildren", &[Value::object_arg(&item)])?
      {
        self.walk(conversation, &children, budget, messages)?;
      }
    }

    Ok(())
  }

  /// Reads a sent or received mail; `None` for other items (meeting
  /// requests, drafts).
  fn message(&self, item: &Object) -> anyhow::Result<Option<MailMessage>> {
    let class = item.get("MessageClass")?.text()?;
    if !class.to_ascii_lowercase().starts_with("ipm.note")
      || !item.get("Sent")?.bool()?
    {
      return Ok(None);
    }

    let sender = item.get("SenderName")?.text()?;
    let time_ms = item
      .get("ReceivedTime")
      .and_then(|time| time.local_time_ms())
      .or_else(|_| item.get("SentOn")?.local_time_ms())?;
    let body = item.get("Body")?.text()?;
    let from_me = !self.me.is_empty()
      && sender.trim().eq_ignore_ascii_case(self.me.trim());

    let message = MailMessage::new(sender, from_me, time_ms, &body);
    // Plain-text mails have no HTML form (empty).
    let html = item.get("HTMLBody").and_then(|html| html.text());
    Ok(Some(match html {
      Ok(html) if !html.trim().is_empty() => message.with_html(&html),
      _ => message,
    }))
  }

  /// Reads today's and tomorrow's meetings from the default calendar,
  /// recurring ones included, without declined or cancelled ones.
  fn agenda(&self) -> anyhow::Result<Vec<Meeting>> {
    let today = local_today();
    let after = today.add_days(AGENDA_DAYS);
    let from_ms = local_time_to_unix_ms(&midnight(today)?)?;
    let to_ms = local_time_to_unix_ms(&midnight(after)?)?;

    let items = self
      .namespace
      .call_object("GetDefaultFolder", &[Value::int_arg(FOLDER_CALENDAR)])?
      .context("Outlook has no calendar.")?
      .get_object("Items")?;
    // Recurring meetings come as one item per occurrence only when the
    // items are sorted by start first.
    items.call("Sort", &[Value::text_arg("[Start]")])?;
    items.set("IncludeRecurrences", Value::bool_arg(true))?;

    // Filters take dates in the user's short form; the US form is the
    // fallback for a short form Outlook does not read.
    let local = overlap_filter(&short_date(today)?, &short_date(after)?);
    let us = overlap_filter(&us_date(today), &us_date(after));
    let found =
      match items.call_object("Restrict", &[Value::text_arg(&local)]) {
        Ok(found) => found,
        Err(err) => {
          tracing::info!(
            "Calendar filter in the short date form failed: {err:#}"
          );
          items.call_object("Restrict", &[Value::text_arg(&us)])?
        }
      }
      .context("The calendar cannot be filtered.")?;

    let mut meetings = Vec::new();
    let mut next = found.call_object("GetFirst", &[])?;
    let mut read = 0;
    while let Some(item) = next {
      if read == MAX_CALENDAR_ITEMS {
        break;
      }
      read += 1;
      match meeting(&item) {
        Ok(meeting) => meetings.extend(meeting),
        Err(err) => tracing::info!("Skipped a calendar item: {err:#}"),
      }
      next = found.call_object("GetNext", &[])?;
    }

    // The filter's dates are read by Outlook; the times here are exact.
    Ok(order_agenda(meetings, from_ms, to_ms))
  }

  /// Finds the toast's mail: in the inbox, then in the folders under it;
  /// by exact subject, then by subject without reply prefixes.
  fn find(&self, query: &MailQuery) -> anyhow::Result<Option<Object>> {
    let inbox = self
      .namespace
      .call_object("GetDefaultFolder", &[Value::int_arg(FOLDER_INBOX)])?
      .context("Outlook has no inbox.")?;
    let mut subfolders = None;

    let topic = thread_subject(&query.subject);
    let mut filters =
      vec![dasl_equals("urn:schemas:httpmail:subject", &query.subject)];
    if !topic.is_empty() && topic != query.subject.trim() {
      filters
        .push(dasl_equals("urn:schemas:httpmail:thread-topic", &topic));
    }

    for filter in &filters {
      let mut candidates = Vec::new();
      candidates_in(&inbox, filter, &mut candidates)?;
      if let Some(found) = self.pick(&candidates, query)? {
        return Ok(Some(found));
      }

      let folders = match &subfolders {
        Some(folders) => folders,
        None => subfolders.insert(mail_folders_under(&inbox)),
      };
      for folder in folders {
        // A folder that cannot be searched (a search folder, a broken
        // shared one) is left out.
        if let Err(err) = candidates_in(folder, filter, &mut candidates) {
          tracing::info!("Skipped a folder: {err:#}");
        }
      }
      if let Some(found) = self.pick(&candidates, query)? {
        return Ok(Some(found));
      }
    }

    Ok(None)
  }

  /// Opens the candidate that best matches the toast.
  fn pick(
    &self,
    candidates: &[Candidate],
    query: &MailQuery,
  ) -> anyhow::Result<Option<Object>> {
    let keys: Vec<(String, i64)> = candidates
      .iter()
      .map(|candidate| (candidate.sender.clone(), candidate.time_ms))
      .collect();

    match best_match(&keys, query).and_then(|index| candidates.get(index))
    {
      Some(candidate) => self.namespace.call_object(
        "GetItemFromID",
        &[Value::text_arg(&candidate.entry_id)],
      ),
      None => Ok(None),
    }
  }
}

/// Reads a calendar item; `None` for a declined or cancelled meeting.
fn meeting(item: &Object) -> anyhow::Result<Option<Meeting>> {
  // Appointments without attendees have no meeting or response status.
  let number = |name: &str| item.get(name).and_then(|value| value.int());
  if number("MeetingStatus").is_ok_and(|s| MEETING_CANCELED.contains(&s)) {
    return Ok(None);
  }
  let response = number("ResponseStatus").unwrap_or(0);
  if response == RESPONSE_DECLINED {
    return Ok(None);
  }
  let busy = number("BusyStatus").unwrap_or(-1);

  let location = item.get("Location")?.text()?;
  // A meeting's text can be long; only its join link is kept.
  let body = item.get("Body").and_then(|body| body.text());
  let join_url = join_link(&location, body.as_deref().unwrap_or_default());

  Ok(Some(Meeting {
    title: clean_title(&item.get("Subject")?.text()?),
    start_ms: item.get("Start")?.local_time_ms()?,
    end_ms: item.get("End")?.local_time_ms()?,
    location: clean_location(&location),
    join_url,
    all_day: item.get("AllDayEvent")?.bool()?,
    tentative: response == RESPONSE_TENTATIVE || busy == BUSY_TENTATIVE,
    free: busy == BUSY_FREE,
  }))
}

/// A mail with the toast's subject.
struct Candidate {
  /// Outlook's ID of the mail.
  entry_id: String,
  /// Sender's display name.
  sender: String,
  /// When it was received, in milliseconds since the Unix epoch.
  time_ms: i64,
}

/// Adds the mails in `folder` that match `filter`.
fn candidates_in(
  folder: &Object,
  filter: &str,
  candidates: &mut Vec<Candidate>,
) -> anyhow::Result<()> {
  let table = folder
    .call_object(
      "GetTable",
      &[Value::text_arg(filter), Value::int_arg(USER_ITEMS)],
    )?
    .context("The folder has no table.")?;

  // Named this way, dates come back in local time.
  let columns = table.get_object("Columns")?;
  columns.call("Add", &[Value::text_arg("SenderName")])?;
  columns.call("Add", &[Value::text_arg("ReceivedTime")])?;

  let mut read = 0;
  while read < MAX_CANDIDATES && !table.get("EndOfTable")?.bool()? {
    read += 1;
    let Some(row) = table.call_object("GetNextRow", &[])? else {
      break;
    };
    let column = |name: &str| row.call("Item", &[Value::text_arg(name)]);

    // A mail without a received time (not delivered) is no candidate.
    let Ok(time_ms) = column("ReceivedTime")?.local_time_ms() else {
      continue;
    };
    candidates.push(Candidate {
      entry_id: column("EntryID")?.text()?,
      sender: column("SenderName")?.text()?,
      time_ms,
    });
  }

  Ok(())
}

/// Lists the mail folders under `root`, breadth first, at most
/// `MAX_FOLDERS`.
fn mail_folders_under(root: &Object) -> Vec<Object> {
  let mut found = Vec::new();
  let mut next = std::collections::VecDeque::from([root.clone()]);

  while let Some(parent) = next.pop_front() {
    let children = match child_folders(&parent) {
      Ok(children) => children,
      Err(err) => {
        tracing::info!("Cannot list folders: {err:#}");
        continue;
      }
    };

    for child in children {
      if found.len() >= MAX_FOLDERS {
        return found;
      }
      let is_mail = child
        .get("DefaultItemType")
        .and_then(|kind| kind.int())
        .is_ok_and(|kind| kind == MAIL_ITEM);
      if is_mail {
        next.push_back(child.clone());
        found.push(child);
      }
    }
  }

  found
}

/// Lists a folder's direct subfolders.
fn child_folders(folder: &Object) -> anyhow::Result<Vec<Object>> {
  let folders = folder.get_object("Folders")?;
  let count = folders.get("Count")?.int()?;
  let mut children = Vec::new();
  for index in 1..=count {
    if let Some(child) =
      folders.call_object("Item", &[Value::int_arg(index)])?
    {
      children.push(child);
    }
  }
  Ok(children)
}

/// Builds an Outlook search filter (DASL) matching items whose
/// `property` equals `value`.
fn dasl_equals(property: &str, value: &str) -> String {
  format!(
    "@SQL=\"{property}\" = '{}'",
    value.trim().replace('\'', "''")
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn builds_search_filters() {
    assert_eq!(
      dasl_equals("urn:schemas:httpmail:subject", " Sam's plan "),
      "@SQL=\"urn:schemas:httpmail:subject\" = 'Sam''s plan'"
    );
    let day = Date {
      year: 2026,
      month: 3,
      day: 9,
    };
    assert_eq!(
      overlap_filter(&us_date(day), &us_date(day.add_days(2))),
      "[Start] < '3/11/2026' AND [End] > '3/9/2026'"
    );
    assert_eq!(
      overlap_filter("a'b", "c"),
      "[Start] < 'c' AND [End] > 'a''b'"
    );
  }

  #[test]
  fn formats_dates_the_way_the_user_reads_them() {
    let date = short_date(Date {
      year: 2026,
      month: 3,
      day: 9,
    })
    .expect("date");
    assert!(date.contains("2026") || date.contains("26"), "{date}");
    assert!(date.contains('3') && date.contains('9'), "{date}");
    assert!(short_date(Date {
      year: -1,
      month: 1,
      day: 1
    })
    .is_err());
  }

  /// Hex length of a conversation index that starts a conversation; a
  /// reply adds 5 bytes to it.
  const FIRST_INDEX_HEX: usize = 44;

  /// Builds the lookup a toast would make for the newest inbox mail that
  /// is a reply (of the newest 50), else for the newest.
  fn newest_inbox_mail() -> anyhow::Result<MailQuery> {
    // SAFETY: Initializes COM on the test's thread and uninitializes it
    // after every COM object is dropped.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
    let query = (|| {
      let session = Session::open()?;
      let items = session
        .namespace
        .call_object("GetDefaultFolder", &[Value::int_arg(FOLDER_INBOX)])?
        .context("No inbox.")?
        .get_object("Items")?;
      items.call("Sort", &[Value::text_arg("[ReceivedTime]")])?;
      let newest =
        items.call_object("GetLast", &[])?.context("Empty inbox.")?;
      let mut mail = newest.clone();
      let mut candidate = Some(newest);
      for _ in 0..50 {
        let Some(item) = candidate else { break };
        let index = item.get("ConversationIndex").and_then(|v| v.text());
        if index.is_ok_and(|index| index.len() > FIRST_INDEX_HEX) {
          mail = item;
          break;
        }
        candidate = items.call_object("GetPrevious", &[])?;
      }
      anyhow::Ok(MailQuery {
        id: 1,
        sender: mail.get("SenderName")?.text()?,
        subject: mail.get("Subject")?.text()?,
        time_ms: mail.get("ReceivedTime")?.local_time_ms()?,
      })
    })();
    // SAFETY: Balances the successful `CoInitializeEx` above.
    unsafe { CoUninitialize() };
    query
  }

  /// Reads the newest inbox mail's conversation from the real classic
  /// Outlook, through the worker, as a toast for it would. Prints counts
  /// only.
  ///
  /// Needs classic Outlook with a mailbox: `cargo test -p notifications
  /// -- --ignored reads_a_conversation_from_outlook --nocapture`.
  #[test]
  #[ignore = "needs classic Outlook and a mailbox"]
  fn reads_a_conversation_from_outlook() {
    let query = newest_inbox_mail().expect("newest inbox mail");
    let (sender, receiver) = mpsc::channel();
    let worker = spawn(move |event| {
      let _ = sender.send(event);
    })
    .expect("worker");

    let started = Instant::now();
    assert!(worker.load(query), "worker running");
    let Ok(OutlookEvent::Thread(id, state)) =
      receiver.recv_timeout(Duration::from_secs(180))
    else {
      panic!("no conversation came back");
    };

    assert_eq!(id, 1);
    match state {
      ThreadState::Ready { messages } => {
        let longest =
          messages.iter().map(|m| m.body.chars().count()).max();
        println!(
          "{} messages ({} from me), longest new text {:?} chars, {} ms",
          messages.len(),
          messages.iter().filter(|m| m.from_me).count(),
          longest,
          started.elapsed().as_millis()
        );
        assert_ne!(messages, Vec::new());
      }
      other => panic!("unexpected {other:?}"),
    }

    assert!(worker.stop(Duration::from_secs(30)), "the worker ends");
  }

  /// Reads today's and tomorrow's meetings from the real classic
  /// Outlook, through the worker. Prints counts only.
  ///
  /// Needs classic Outlook with a calendar: `cargo test -p notifications
  /// -- --ignored reads_the_agenda_from_outlook --nocapture`.
  #[test]
  #[ignore = "needs classic Outlook and a calendar"]
  fn reads_the_agenda_from_outlook() {
    let (sender, receiver) = mpsc::channel();
    let worker = spawn(move |event| {
      let _ = sender.send(event);
    })
    .expect("worker");

    let started = Instant::now();
    assert!(worker.load_agenda(), "worker running");
    let Ok(OutlookEvent::Agenda(state)) =
      receiver.recv_timeout(Duration::from_secs(180))
    else {
      panic!("no agenda came back");
    };

    match state {
      AgendaState::Ready { meetings, .. } => {
        let today = local_today();
        let from = local_time_to_unix_ms(&midnight(today).expect("day"))
          .expect("ms");
        let to = local_time_to_unix_ms(
          &midnight(today.add_days(AGENDA_DAYS)).expect("day"),
        )
        .expect("ms");
        println!(
          "{} meetings ({} all day, {} with a join link, {} tentative), {} ms",
          meetings.len(),
          meetings.iter().filter(|m| m.all_day).count(),
          meetings.iter().filter(|m| m.join_url.is_some()).count(),
          meetings.iter().filter(|m| m.tentative).count(),
          started.elapsed().as_millis()
        );
        assert!(meetings.iter().all(
          |m| m.start_ms < to && (m.end_ms > from || m.start_ms >= from)
        ));
        assert!(meetings
          .windows(2)
          .all(|w| w[0].start_ms <= w[1].start_ms));
      }
      AgendaState::Failed { reason } => panic!("failed: {reason}"),
    }

    assert!(worker.stop(Duration::from_secs(30)), "the worker ends");
  }
}
