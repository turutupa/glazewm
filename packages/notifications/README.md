# glazewm-notifications

A Windows notifications viewer for GlazeWM. GlazeWM draws no UI itself, so
this is a companion exe, installed next to `glazewm-watcher.exe` and opened
as a scratchpad (`alt+n`).

It lists the toasts in the Windows action center with one section per
app:

- **Slack**: one entry per conversation (DM, channel or group).
- **Outlook**: *Mail* by conversation (subject without `RE:`/`FW:`),
  *Reminders* by meeting.
- **Other apps**: one entry per app.
- **Low priority** (Defender, Dell updates, `Windows.SystemToast.*`): one
  collapsed section at the bottom.

Opening a notification (Enter, or a click on one message) does what
clicking the original toast does:

- a `launch` URI is opened (Slack: `slack://channel?id=…&message=…`, the
  exact message, in its thread when it is a reply);
- other `launch` arguments go to the app's toast activator, the COM class
  Windows calls on a toast click (Outlook: the exact mail);
- with neither, the app is brought to the front.

It then dismisses that conversation's notifications (`clear_on_open =
false` in `settings.toml` turns this off). "Clear all" on an app's header
dismisses all of its notifications.

### App plugins

How an app's messages are split and drawn comes from a plugin
(`assets/plugins.js`): Slack, Outlook and Teams are built in, every other
app uses the generic one.

- **Slack**: sender name in its own colour (and picture, see below),
  messages in a row from one person under one header, *thread* marks
  replies. Text keeps Slack's formatting: `*bold*`, `_italic_`, `~strike~`,
  `` `code` ``, code blocks, quotes and lists (a one-line "1. … 2. …" turns
  into a list), `@mentions`, `#channels`, `:emoji:` and links (opened in the
  browser). Hover a message to message its sender (`m`), copy it (`c`) or
  dismiss it.
- **Read in Slack** (menu, saved as `clear_read_in_slack`; on by
  default): a Slack conversation left open in the Slack window for 2 s is
  cleared, so the panel keeps only what still waits for you. Slack names
  the open conversation in its window title
  (`<name> (<kind>) - <workspace> - … - Slack`); the panel watches that
  title (window events, no polling) and matches it against channel and
  people names. A name that fits more than one conversation clears
  nothing, and thread replies stay (a thread can be closed while its
  channel is open).
- **Outlook**: a mail conversation shows the latest sender's picture with
  the others who wrote in it tucked in at the corner, then one card per
  mail with its sender. Mail toasts carry no conversation ID, so mails are
  grouped by subject. A card shows only the new text: signature lines
  ("Get Outlook for iOS") and the quoted history (from a `From:` header, a
  separator line or "On … wrote:") are left out. Reminders show the time,
  then the place, with a *Teams* chip for Teams meetings (the toast has no
  join link, so Open shows the meeting in Outlook). The new Outlook marks
  reminders in the toast (`notificationType=EventReminder`); the classic
  one is told by its texts.
- **Full emails from Outlook** (menu, saved as `outlook_full_mail`; off by
  default): toasts hold only the first ~255 characters of a mail, and
  Windows keeps at most 20 toasts per app, so a long mail is cut and a
  conversation shows only the mails that raised a toast. With this on, an
  open mail conversation is read from **classic Outlook** on this PC
  (its automation interface, no account or token): every mail in the
  conversation, the user's own replies included (marked *You*), in full,
  newest first, with each one's quoted history folded under *Quoted text*.
  The mail is found by the toast's subject, sender and time in the inbox
  and the folders under it; if Outlook has not synced it yet, it is looked
  for again for a minute. Needs classic Outlook installed with the same
  mailbox; works alongside the new Outlook. Mails written in HTML keep
  their headings, lists, bold text and link text (no colours, pictures or
  layout); plain-text mails, and HTML too deeply nested to read quickly,
  show their text with long links shortened.
- **Today** (a column to the right of the conversation when the window is
  at least 960 px wide): with **Today from Outlook** on (menu or the
  column's *Show my calendar*, saved as `outlook_today`; off by default)
  it lists today's and tomorrow's meetings from the classic Outlook
  calendar, recurring ones included and declined or cancelled ones left
  out: all-day ones on top, past ones dimmed, a line at the current time,
  the meeting under way and the next one marked with how long until they
  end or start, tentative ones striped and free time muted. Meetings with
  an online link (Teams, Zoom, Google Meet, Webex, Chime) get a *Join*
  button, highlighted from 15 minutes before. The calendar is read when
  the panel is shown (at most every 2 minutes) and again after midnight.
  Narrower windows show a strip under the bar with the meeting under way
  or the next one today. With the option off, the column lists Outlook's
  reminder toasts.
- **Your names** (menu, saved as `my_names`): mentions of them are
  highlighted, marked on the message and shown as `@` on the conversation.

Each section shows its app's own icon, as Windows has it for Start and
notifications (a letter tile when there is none). Sections are sorted
newest first. Pin one to the top (`p`, or the pin on its header) or drag
headers to reorder; click a header to fold the section down to its
header and count. Order, pins and folds are saved.

A Grouped / Timeline switch (`t`) is remembered. The layout follows the
window size: sidebar plus content when wide and tall, an accordion when
narrow, columns when wide and short.

| Key | Action |
| --- | --- |
| `j` / `k` | Move |
| `Enter` | Open in the app |
| `x` | Dismiss (the group, or the item in timeline view) |
| `c` | Copy the selected message |
| `m` | Message the sender (Slack) |
| `/` | Search |
| `t` | Grouped / timeline |
| `p` | Pin / unpin the selected app's section |
| `e` | Expand all conversations / back to previews (narrow and short layouts; remembered) |
| `Esc` | Hide (runs `toggle-scratchpad --name notifications` with the running GlazeWM's own CLI; minimizes itself if that fails or takes over 3 s) |

Badges count notifications that arrived since the panel was last shown
(since it last lost focus), not unread state.

## Setup

Scratchpads are needed (the scratchpads feature). Add to the GlazeWM config:

```yaml
keybindings:
  - commands: ['toggle-scratchpad --name notifications']
    bindings: ['alt+n']

scratchpads:
  - name: 'notifications'
    match:
      - window_process: { equals: 'glazewm-notifications' }
    launch: '"C:\Program Files\glzr.io\glazewm-notifications.exe"'
    position: 'center'
    width: '60%'
    height: '70%'
```

### Permissions

Reading notifications needs the user's consent. On first start the app
asks once (`UserNotificationListener.RequestAccessAsync`). If access was
denied, the panel says so; allow it in Settings > Privacy & security >
Notifications (notification access) and restart the app.

The exe is not packaged (no MSIX identity), so the `NotificationChanged`
event is not available to it: the app tries to subscribe, and when that
fails it reads the list every 2 seconds. The status line in the panel says
which one is in use.

## Themes

Pick a theme in the panel's theme menu, or start with `--theme <id or
name>` (overrides the saved one for that run). Built-in:

- `windows`: follows the system light/dark setting and accent colour, and
  updates when they change.
- `gruvbox`, `mocha` (Catppuccin Mocha), `nord`, `tokyo` (Tokyo Night),
  `sol-light` (Solarized light).

Every colour, scrollbars included, comes from CSS custom properties:

| Property | Used for |
| --- | --- |
| `--win` | Window background |
| `--side` | Sidebar, accordion and column background |
| `--surf`, `--surf2` | Cards, inputs, hover |
| `--card` | App section cards (default: `--surf`) |
| `--tx`, `--mu` | Text, muted text |
| `--ac`, `--acbg` | Accent, selection background |
| `--tiletx` | Text on app tiles and avatars |
| `--sb`, `--sbh` | Scrollbar thumb, hovered |
| `--p1` … `--p5` | Avatar and tile colours |

### User themes

Put a file in `~/.glzr/glazewm/notifications/themes/`; its file name
(without extension) is the theme's name. Unset properties keep the
Windows dark values.

CSS (`mine.css`), declarations only:

```css
--win: #101418;
--side: #0c1014;
--tx: #d8dee9;
--ac: #e0af68;
--acbg: rgba(224, 175, 104, .16);
--sb: #2a3038;
```

TOML (`mine.toml`):

```toml
win = "#101418"
tx = "#d8dee9"
ac = "#e0af68"
```

Selectors, at-rules, `url(…)` and quotes are rejected; an invalid file is
skipped (logged).

## Files and privacy

- Settings (theme, view, names, Slack photos) in
  `~/.glzr/glazewm/notifications/settings.toml`: the only file the app
  writes.
- WebView2 keeps its browser profile in
  `%LOCALAPPDATA%\glzr.io\glazewm-notifications\webview2`.
- Notifications are kept in memory only. Their text, and the Slack
  window's title, are never logged.
- The listener API gives only a toast's text, so the app also reads the
  Windows notification store
  (`%LOCALAPPDATA%\Microsoft\Windows\Notifications\wpndatabase.db`,
  read-only) for each toast's `launch` argument, header and sender picture.
  It is read again only when the notifications change.
- Senders' pictures: Outlook's are local files, served to the page only
  from the per-user app data and temp folders. Slack's are on Slack's
  servers, so they load only with **Slack photos** on (menu, saved as
  `slack_photos`; off by default): the one network request the app can
  make, allowed by its content security policy for Slack's image hosts
  only. Everything else is blocked; navigation away from the page and new
  windows are refused, and links open in the default browser.
- Full emails from Outlook: only when turned on, and only for the
  conversation on screen. Classic Outlook runs in the background (without
  a window) while they are in use and is let go after 10 idle minutes,
  when both Outlook options are off and when the app closes, so an
  Outlook the app started exits again. While it runs, classic Outlook
  may show its own new-mail alerts; turn those off in its options (Mail >
  Message arrival) if they double the new Outlook's. Mail text is kept in
  memory only (the last 12 conversations, and only while their
  notifications exist) and never logged.
- Today from Outlook: the same classic Outlook connection, kept while
  either option is on. Meetings' titles, places and join links are kept
  in memory only (today's and tomorrow's, at most 60) and never logged;
  the rest of a meeting's text is read only to find its join link.

## Limits

- Only the messages that raised a notification are known: not the rest of
  the conversation, nor (except Slack, from its window title) whether it
  was read in the app. Outlook mail is the exception when full emails are
  on.
- Reply boxes and action buttons are not shown: they cannot be used from
  outside the app.
- `Windows.SystemToast.*` apps cannot be opened.

## Development

`--demo` shows fake notifications (nothing is read from the system).
Grouping, parsing, badges, themes and settings are platform-independent
and unit-tested: `cargo test -p notifications`.
