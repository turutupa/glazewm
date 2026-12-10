# glazewm-notifications

A Windows notifications viewer for GlazeWM. GlazeWM draws no UI itself, so
this is a companion exe, installed next to `glazewm-watcher.exe` and opened
as a scratchpad (`alt+n`).

It lists the toasts in the Windows action center with one section per
app:

- **Slack**: one entry per conversation (DM, channel or group).
- **Outlook**: *Mail* by sender, *Reminders* by meeting.
- **Other apps**: one entry per app.
- **Low priority** (Defender, Dell updates, `Windows.SystemToast.*`): one
  collapsed section at the bottom.

Opening a notification in its app (Enter) dismisses that conversation's
notifications (`clear_on_open = false` in `settings.toml` turns this off);
"Clear all" on an app's header dismisses all of its notifications.
Slack `:shortcode:` emoji are shown as emoji.

Sections are sorted newest first. Pin one to the top (`p`, or the pin on
its header) or drag headers to reorder; the order is saved.

A Grouped / Timeline switch (`t`) is remembered. The layout follows the
window size: sidebar plus content when wide and tall, an accordion when
narrow, columns when wide and short.

| Key | Action |
| --- | --- |
| `j` / `k` | Move |
| `Enter` | Open in the app |
| `x` | Dismiss (the group, or the item in timeline view) |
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

- Settings (theme, view) in `~/.glzr/glazewm/notifications/settings.toml`:
  the only file the app writes.
- WebView2 keeps its browser profile in
  `%LOCALAPPDATA%\glzr.io\glazewm-notifications\webview2`.
- Notifications are kept in memory only. Their text is never logged.
- No network code. The page is served from assets embedded in the exe,
  under a content security policy that blocks every network request;
  navigation away from the page and new windows are refused.

## Limits

- The listener API gives only the toast's text and app: no `launch`
  argument and no images. So:
  - Slack toasts are grouped by their title (the conversation name) rather
    than by conversation ID, and senders show as initials, not avatars.
  - "Open in app" brings the app to the front (`shell:AppsFolder\<AUMID>`)
    rather than jumping to the exact message. The code that opens a toast's
    `launch` URI (and parses Slack's `slack://` links) is in place for a
    source that provides it; demo mode exercises it.
- Reply boxes and action buttons are not shown: they cannot be used from
  outside the app.
- `Windows.SystemToast.*` apps cannot be opened.

## Development

`--demo` shows fake notifications (nothing is read from the system).
Grouping, parsing, badges, themes and settings are platform-independent
and unit-tested: `cargo test -p notifications`.
