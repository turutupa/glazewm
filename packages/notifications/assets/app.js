// Notifications panel. The backend sends the whole state with
// `window.glzn.update(state)`; the page sends actions with
// `window.ipc.postMessage(json)`. All text is escaped before display.
(function () {
  "use strict";

  var state = {
    groups: [], view: "grouped", theme: "windows", themes: [],
    system: { dark: true, accent: "#8fb3d9" }, status: "", userCss: null
  };
  var selKey = null;   // Selected group key (grouped) or item id (timeline).
  var query = "";
  var lowOpen = false;

  var $ = function (id) { return document.getElementById(id); };
  var main = $("main"), search = $("search");

  /** Sends a message to the backend. */
  function post(msg) {
    if (window.ipc) { window.ipc.postMessage(JSON.stringify(msg)); }
  }

  /** Escapes text for HTML. */
  function esc(s) {
    return String(s == null ? "" : s).replace(/[&<>"']/g, function (c) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c];
    });
  }

  // Common Slack-style `:shortcode:` emoji. Unknown codes stay as text.
  var EMOJI = {
    "+1": "👍", "thumbsup": "👍", "-1": "👎", "thumbsdown": "👎", "smile": "😄", "smiley": "😃",
    "grinning": "😀", "laughing": "😆", "joy": "😂", "rolling_on_the_floor_laughing": "🤣", "rofl": "🤣",
    "slightly_smiling_face": "🙂", "upside_down_face": "🙃", "wink": "😉", "blush": "😊", "heart_eyes": "😍",
    "thinking_face": "🤔", "thinking": "🤔", "neutral_face": "😐", "expressionless": "😑", "sweat_smile": "😅",
    "sob": "😭", "cry": "😢", "scream": "😱", "sunglasses": "😎", "nerd_face": "🤓", "face_palm": "🤦",
    "facepalm": "🤦", "shrug": "🤷", "pray": "🙏", "clap": "👏", "raised_hands": "🙌", "wave": "👋",
    "ok_hand": "👌", "muscle": "💪", "eyes": "👀", "point_up": "☝️", "point_right": "👉", "heart": "❤️",
    "fire": "🔥", "tada": "🎉", "rocket": "🚀", "star": "⭐", "sparkles": "✨", "100": "💯", "boom": "💥",
    "white_check_mark": "✅", "heavy_check_mark": "✔️", "x": "❌", "warning": "⚠️", "bell": "🔔",
    "question": "❓", "exclamation": "❗", "bulb": "💡", "memo": "📝", "calendar": "📅", "coffee": "☕",
    "beers": "🍻", "pizza": "🍕", "party_popper": "🎉", "partying_face": "🥳", "skull": "💀", "see_no_evil": "🙈",
    "hugging_face": "🤗", "melting_face": "🫠", "saluting_face": "🫡", "handshake": "🤝", "zap": "⚡",
    "bug": "🐛", "hourglass": "⌛", "lock": "🔒", "link": "🔗", "pushpin": "📌", "speech_balloon": "💬"
  };

  /** Turns known `:shortcode:` emoji in escaped text into emoji. */
  function emojify(html) {
    return html.replace(/:([a-z0-9_+-]{1,40}):/g, function (m, code) {
      return Object.prototype.hasOwnProperty.call(EMOJI, code) ? EMOJI[code] : m;
    });
  }

  /** Escapes text for a one-line preview, with emoji. */
  function rich(s) { return emojify(esc(s)); }

  /** What plugins get to format text with. */
  function fmtCtx() { return { esc: esc, emoji: emojify, me: state.myNames || [] }; }

  /** Stable small hash for picking a colour. */
  function hash(s) {
    var h = 0;
    for (var i = 0; i < s.length; i++) { h = (h * 31 + s.charCodeAt(i)) | 0; }
    return Math.abs(h);
  }

  function initials(name) {
    return name.split(/\s+/).filter(function (w) { return /\w/.test(w); })
      .map(function (w) { return w.charAt(0); }).join("").slice(0, 2).toUpperCase();
  }

  /** A person's picture when known, else their initials. `cls` adds a
   *  size class. A picture that fails to load falls back to initials. */
  function avatar(name, image, cls) {
    var c = "c" + (hash(name) % 5 + 1), extra = cls ? " " + cls : "";
    if (image) {
      return '<img class="av photo' + extra + '" src="' + esc(image) + '" alt="" data-fallback="' + esc(initials(name)) + '" data-c="' + c + '">';
    }
    return '<div class="av ' + c + extra + '">' + esc(initials(name)) + "</div>";
  }

  /** Picture of a group's newest item that has one. */
  function groupImage(g) {
    for (var i = g.items.length - 1; i >= 0; i--) { if (g.items[i].image) { return g.items[i].image; } }
    return null;
  }

  /** Whether any item of a group mentions the user. */
  function groupMentionsMe(g) {
    var me = state.myNames || [];
    return me.length > 0 && g.items.some(function (it) { return GlznPlugins.mentionsMe(it.body + "\n" + it.title, me); });
  }

  /** Marker shown on rows whose messages mention the user. */
  function meMark(g) { return groupMentionsMe(g) ? '<span class="atme" title="Mentions you">@</span>' : ""; }

  /** An app's tile: its own icon when Windows has one, else its first
   *  letter. An icon that fails to load becomes the letter. */
  function tile(app, big, icon) {
    if (icon) {
      return '<img class="tile img' + (big ? " big" : "") + '" src="' + esc(icon) + '" alt="" data-tile="' + esc(app) + '">';
    }
    return '<span class="tile c' + (hash(app) % 5 + 1) + (big ? " big" : "") + '">' +
      esc(app.charAt(0).toUpperCase()) + "</span>";
  }

  /** Newest picture of `name` in a mail conversation. */
  function personImage(g, name) {
    for (var i = g.items.length - 1; i >= 0; i--) {
      if (g.items[i].sender === name && g.items[i].image) { return g.items[i].image; }
    }
    return null;
  }

  /** A mail conversation's icon: the latest sender, with the others who
   *  wrote in it tucked in small at the corner. */
  function mailIcon(g) {
    var main = avatar(g.people[0], personImage(g, g.people[0]));
    if (g.people.length < 2) { return main; }
    return '<div class="pile">' + main + '<div class="minis">' +
      g.people.slice(1, 3).map(function (p) { return avatar(p, personImage(g, p), "mini"); }).join("") + "</div></div>";
  }

  function groupIcon(g) {
    if (g.source === "outlook" && g.sub === "Mail" && g.people.length) { return mailIcon(g); }
    if (g.kind === "channel") { return '<div class="av ch">#</div>'; }
    if (g.people.length > 1) { return '<div class="avs">' + avatar(g.people[0]) + avatar(g.people[1]) + "</div>"; }
    if (g.people.length === 1) { return avatar(g.people[0], groupImage(g)); }
    // In grouped view the card header already shows the app's tile.
    if (state.view === "grouped" && !g.low) { return ""; }
    return tile(g.app, true, g.icon);
  }

  function badge(n) {
    return '<div class="bd">' + (n ? "<span>" + n + "</span>" : "") + "</div>";
  }

  /** Formats a time: clock today, "Yesterday", weekday this week, else date. */
  function when(ms) {
    var d = new Date(ms), now = new Date();
    var day = function (x) { return new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime(); };
    var days = Math.round((day(now) - day(d)) / 86400000);
    if (days <= 0) { return d.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" }); }
    if (days === 1) { return "Yesterday"; }
    if (days < 7) { return d.toLocaleDateString([], { weekday: "short" }); }
    return d.toLocaleDateString([], { month: "short", day: "numeric" });
  }

  function matches(text) { return text.toLowerCase().indexOf(query) !== -1; }

  /** Groups filtered by the search; items too unless the group name matches. */
  function visibleGroups() {
    if (!query) { return state.groups; }
    var out = [];
    state.groups.forEach(function (g) {
      if (matches(g.title) || matches(g.app)) { out.push(g); return; }
      var items = g.items.filter(function (it) { return matches(it.title) || matches(it.body); });
      if (items.length) { out.push(Object.assign({}, g, { items: items })); }
    });
    return out;
  }

  /** Items of all visible groups, newest first, each with its group. */
  function timelineItems(groups) {
    var out = [];
    groups.forEach(function (g) { g.items.forEach(function (it) { out.push({ g: g, it: it }); }); });
    out.sort(function (a, b) { return b.it.time_ms - a.it.time_ms || b.it.id - a.it.id; });
    return out;
  }

  /** Entries j/k move through, in display order. */
  function navEntries() {
    var groups = visibleGroups();
    if (state.view === "timeline") {
      return timelineItems(groups).map(function (e) { return { key: "i" + e.it.id, g: e.g, it: e.it }; });
    }
    return groups.filter(function (g) { return g.low ? lowOpen || query : !isCollapsed(g.section) || query; })
      .map(function (g) { return { key: "g" + g.key, g: g, it: null }; });
  }

  /** Whether an app section is folded down to its header. */
  function isCollapsed(section) { return (state.collapsed || []).indexOf(section) !== -1; }

  /** Folds an app section down to its header, or unfolds it (saved). */
  function toggleCollapse(section) {
    var list = (state.collapsed || []).slice(), at = list.indexOf(section);
    if (at === -1) { list.push(section); } else { list.splice(at, 1); }
    state.collapsed = list;
    draw();
    post({ type: "toggleCollapse", section: section });
  }

  function selected(entries) {
    for (var i = 0; i < entries.length; i++) { if (entries[i].key === selKey) { return i; } }
    return -1;
  }

  function ensureSelection(entries) {
    if (selected(entries) === -1) { selKey = entries.length ? entries[0].key : null; }
  }

  function layout() {
    var w = window.innerWidth, h = window.innerHeight;
    if (w < 640) { return "accordion"; }
    if (h < 380) { return "columns"; }
    return "sidebar";
  }

  // ---- Rendering ----------------------------------------------------

  /** Keys of the non-low-priority app sections, in display order. */
  function sectionOrder() {
    var out = [];
    state.groups.forEach(function (g) {
      if (!g.low && out.indexOf(g.section) === -1) { out.push(g.section); }
    });
    return out;
  }

  /** Expands every conversation, or goes back to previews (saved). */
  function setExpand(expand) {
    state.expandAll = expand;
    draw();
    post({ type: "setExpand", expand: expand });
  }

  /** Dismisses every notification of an app section. */
  function clearSection(section) {
    var ids = [];
    state.groups.forEach(function (g) {
      if (g.section === section) { g.items.forEach(function (it) { ids.push(it.id); }); }
    });
    var card = $("list") && $("list").querySelector('[data-section="' + CSS.escape(section) + '"]');
    dismissIds(ids, card && card.closest(".appcard"));
  }

  /** Pins or unpins the selected entry's app section. */
  function pinCurrent() {
    var e = current();
    if (e && !e.g.low) { post({ type: "togglePin", section: e.g.section }); }
  }

  /** Number of notifications and of new ones per app section. */
  function sectionCounts(groups) {
    var out = {};
    groups.forEach(function (g) {
      var c = out[g.section] || (out[g.section] = { items: 0, badge: 0 });
      c.items += g.items.length;
      c.badge += g.badge;
    });
    return out;
  }

  /** Header of an app section: chevron, icon and name (click folds it,
   *  drag moves it), then its count when folded, pin and "Clear all". */
  function sectionHeader(g, counts) {
    var folded = isCollapsed(g.section) && !query, c = counts[g.section];
    var count = folded ? '<span class="cnt' + (c.badge ? " new" : "") + '">' + (c.badge || c.items) + "</span>" : "";
    return '<div class="sec app' + (folded ? " folded" : "") + '" draggable="true" data-section="' + esc(g.section) + '" title="' + (folded ? "Show" : "Fold") + ' this app">' +
      '<svg class="chev" viewBox="0 0 16 16"><path d="M4 6l4 4 4-4"/></svg>' + tile(g.section_name, false, g.icon) +
      '<span class="sn">' + esc(g.section_name) + "</span>" + count +
      '<button class="pin' + (g.pinned ? " on" : "") + '" data-pin="' + esc(g.section) + '" title="' + (g.pinned ? "Unpin" : "Pin to top") + ' (p)">&#128204;</button><button class="clr" data-clear="' + esc(g.section) + '" title="Dismiss all from this app">Clear all</button></div>';
  }

  /** Wraps each app section in a card: a header (folds on click, drags,
   *  pins), Outlook's Mail / Reminders sub-headings, then its groups.
   *  Low priority apps share one collapsed card at the bottom. */
  function withSections(groups, each) {
    var h = "", lastSec = null, lastSub = null, open = false;
    var lows = groups.filter(function (g) { return g.low; }).length;
    var counts = sectionCounts(groups);
    groups.forEach(function (g) {
      var sec = g.low ? "\u0000low" : g.section;
      if (sec !== lastSec) {
        if (open) { h += "</section>"; }
        if (g.low) {
          h += '<section class="appcard low-card"><div class="sec toggle" data-low="1">Low priority &middot; ' + lows + " " + (lowOpen || query ? "&#9662;" : "&#9656;") + "</div>";
        } else {
          h += '<section class="appcard">' + sectionHeader(g, counts);
        }
        open = true;
        lastSec = sec;
        lastSub = null;
      }
      if (!g.low && isCollapsed(g.section) && !query) { return; }
      if (!g.low && g.sub && g.sub !== lastSub) {
        h += '<div class="sub">' + esc(g.sub) + "</div>";
        lastSub = g.sub;
      }
      if (!g.low || lowOpen || query) { h += each(g); }
    });
    if (open) { h += "</section>"; }
    return h;
  }

  function newestItem(g) { return g.items[g.items.length - 1]; }

  /** Row title: the group's title, or for plain apps (the section header
   *  already names the app) the newest notification's title. */
  function rowTitle(g) {
    if (g.source === "app" && !g.low) { return newestItem(g).title || g.app; }
    return g.title;
  }

  var TEAMS_MEETING = /microsoft teams meeting/ig;

  /** One-line preview of an item under a row titled `shownTitle`, as
   *  HTML: a mail's sender and new text; a reminder's time and place,
   *  with a Teams chip for Teams meetings; else what the title leaves
   *  out. */
  function previewHtml(g, it, shownTitle) {
    if (it.sender) { return '<span class="pvwho">' + esc(it.sender) + ":</span> " + rich(it.body || it.title); }
    if (g.sub === "Reminders") {
      var teams = TEAMS_MEETING.test(it.body);
      TEAMS_MEETING.lastIndex = 0;
      var text = it.body.replace(TEAMS_MEETING, "").split("\n").map(function (s) { return s.trim(); }).filter(Boolean).join(" · ");
      return (teams ? '<span class="chip teams">Teams</span> ' : "") + rich(text);
    }
    return rich(it.title === shownTitle ? it.body : it.title);
  }

  /** A list row: icon, then the title with its time on the first line
   *  and the preview with `extra` (badge or dot) on the second. */
  function rowHtml(cls, key, icon, title, time, preview, extra) {
    return '<div class="row' + cls + '" data-key="' + esc(key) + '">' + icon +
      '<div class="tx2"><div class="l1"><span class="nm">' + title + '</span><span class="tm">' + esc(time) + "</span></div>" +
      '<div class="l2"><span class="pv">' + preview + "</span>" + extra + "</div></div></div>";
  }

  function sidebarRow(g, isSel) {
    var title = rowTitle(g);
    return rowHtml((isSel ? " sel" : "") + (g.low ? " low" : ""), "g" + g.key, groupIcon(g),
      esc(title) + meMark(g), when(g.newest_ms), previewHtml(g, newestItem(g), title), g.badge ? badge(g.badge) : "");
  }

  function timelineRow(e, isSel) {
    var title = e.g.source === "slack" && e.g.kind !== "dm" ? e.g.title : (e.g.source === "app" ? e.g.app : e.g.title);
    return rowHtml((isSel ? " sel" : "") + (e.g.low ? " low" : ""), "i" + e.it.id, tile(e.g.app, true, e.g.icon),
      esc(title), when(e.it.time_ms), previewHtml(e.g, e.it, title), e.it.new ? '<div class="dot"></div>' : "");
  }

  var ICONS = {
    x: '<svg viewBox="0 0 16 16"><path d="M4 4l8 8M12 4l-8 8"/></svg>',
    copy: '<svg viewBox="0 0 16 16"><rect x="5.5" y="5.5" width="8" height="8" rx="1.5"/><path d="M10.5 5.5V4a1.5 1.5 0 0 0-1.5-1.5H4A1.5 1.5 0 0 0 2.5 4v5A1.5 1.5 0 0 0 4 10.5h1.5"/></svg>',
    msg: '<svg viewBox="0 0 16 16"><path d="M3 3.5h10a1 1 0 0 1 1 1v6a1 1 0 0 1-1 1H8l-3 2.5V11.5H3a1 1 0 0 1-1-1v-6a1 1 0 0 1 1-1z"/></svg>'
  };

  /** Hover actions of one message: message the sender, copy, dismiss. */
  function itemActions(it, who) {
    return '<span class="iacts">' +
      (it.can_message ? '<button class="ib" data-msg="' + it.id + '" title="Message ' + esc(who || "sender") + ' (m)">' + ICONS.msg + "</button>" : "") +
      '<button class="ib" data-copy="' + it.id + '" title="Copy (c)">' + ICONS.copy + "</button>" +
      '<button class="ib" data-dismiss="' + it.id + '" title="Dismiss this one">' + ICONS.x + "</button></span>";
  }

  /**
   * Renders `items` of a group through its app's plugin: chat messages
   * (sender with picture and colour, consecutive messages from one person
   * under one header) or cards (subject, then text). Each message opens
   * on click and has its own hover actions.
   *
   * `o.shownTitle` is left out of cards (the row shows it); `o.hlId`
   * highlights one item; `o.single` drops the per-item time and actions
   * when the row already shows them.
   */
  function messagesHtml(g, items, o) {
    var p = GlznPlugins.for(g), ctx = fmtCtx(), prev = null;
    return items.map(function (it) {
      var m = p.message(g, it);
      var cls = "it one" + (it.id === o.hlId ? " hl" : "") + (GlznPlugins.mentionsMe(it.body + "\n" + it.title, ctx.me) ? " me" : "");
      var acts = o.single ? "" : itemActions(it, m.who);
      var thread = it.thread ? '<span class="chip" title="Reply in a thread">thread</span>' : "";
      var time = o.single ? "" : '<span class="mt">' + esc(when(it.time_ms)) + "</span>";
      if (p.chat) {
        if (!m.who) {
          prev = null;
          return '<div class="' + cls + '" data-iopen="' + it.id + '">' + acts + (time || thread ? '<div class="mh solo">' + thread + time + "</div>" : "") +
            '<div class="mb">' + p.format(m.text, ctx) + "</div></div>";
        }
        var same = prev === m.who;
        prev = m.who;
        var head = same ? "" : '<div class="mh">' + avatar(m.who, it.image, "xs") +
          '<b class="who" style="--h:' + (hash(m.who) % 360) + '">' + esc(m.who) + "</b>" + thread +
          '<span class="mt">' + esc(when(it.time_ms)) + "</span></div>";
        return '<div class="' + cls + " chat" + (same ? " cont" : "") + '" data-iopen="' + it.id + '">' + acts + head +
          '<div class="mb">' + p.format(m.text, ctx) + "</div></div>";
      }
      prev = null;
      // Cards: the sender (mail) or the subject, then the time.
      var subject = m.subject && m.subject !== o.shownTitle ? '<b class="subj">' + rich(m.subject) + "</b>" : "";
      var sender = m.who ? avatar(m.who, it.image, "xs") + '<b class="sender">' + esc(m.who) + "</b>" : "";
      var top = sender || subject || time ? '<div class="mh solo">' + sender + subject + time + "</div>" : "";
      return '<div class="' + cls + " cardish" + '" data-iopen="' + it.id + '">' + acts + top +
        (m.text ? '<div class="mb">' + p.format(m.text, ctx) + "</div>" : "") + "</div>";
    }).join("");
  }

  function openLabel(g) { return "Open in " + g.app; }

  // Full mails (opt-in): the whole conversation of an Outlook mail, read
  // from classic Outlook by the backend. `askedThreads` holds the
  // notification IDs already asked about; `openQuotes` the quoted
  // histories the user unfolded, so a re-render keeps them open.
  var askedThreads = {}, openQuotes = {};

  /** Whether `g` is an Outlook mail conversation. */
  function isMail(g) { return g.source === "outlook" && g.sub === "Mail"; }

  /** Whether full mails apply to group `g`. */
  function fullMail(g) { return !!state.outlookFullMail && isMail(g); }

  /** While full mails are off, a mail conversation offers them: toasts
   *  keep only the start of a mail. */
  function fullMailOffer(g) {
    if (state.outlookFullMail || !isMail(g)) { return ""; }
    return '<div class="tnote">Windows keeps only the start of each email. ' +
      '<button class="linkbtn" data-full-mail>Show full emails from Outlook</button></div>';
  }

  /** Turns full mails on or off (also from the menu). */
  function setFullMail(on) {
    state.outlookFullMail = on;
    askedThreads = {};
    post({ type: "setOutlookFullMail", on: on });
    draw();
  }

  /** The conversation of mail group `g` (asked for the first time it is
   *  shown), or null when full mails do not apply. */
  function mailThread(g) {
    if (!fullMail(g)) { return null; }
    var id = newestItem(g).id, t = (state.threads || {})[id];
    if (!t && !askedThreads[id]) {
      askedThreads[id] = true;
      post({ type: "loadThread", id: id });
    }
    return t || { state: "loading" };
  }

  /** Asks again for a conversation Outlook did not have or could not
   *  read. */
  function retryThread(id) {
    askedThreads[id] = true;
    post({ type: "loadThread", id: id });
  }

  var THREAD_NOTES = {
    loading: "Loading the whole conversation from Outlook…",
    missing: "This mail is not in classic Outlook yet; it may still be syncing."
  };

  /** Note under a mail conversation's header: how many messages and from
   *  whom, once read. */
  function threadNote(t) {
    if (!t || t.state !== "ready" || t.messages.length < 2) { return ""; }
    var people = [];
    t.messages.slice().reverse().forEach(function (m) {
      var who = m.fromMe ? "you" : m.sender;
      if (people.indexOf(who) === -1) { people.push(who); }
    });
    return t.messages.length + " messages from " + people.join(", ");
  }

  /**
   * Renders a mail conversation read from Outlook, newest first: one card
   * per message with its sender, time and full text, and its quoted
   * history folded away. While it loads, or when Outlook does not have
   * it, a note sits above the toasts' own cards (`fallback`).
   */
  function threadHtml(g, t, fallback) {
    if (t.state !== "ready" || !t.messages.length) {
      var text = THREAD_NOTES[t.state] || t.reason || "Outlook cannot be read.";
      var retry = t.state === "missing" || t.state === "failed"
        ? ' <button class="linkbtn" data-retry-thread="' + newestItem(g).id + '">Try again</button>' : "";
      return '<div class="tnote ' + esc(t.state) + '">' + esc(text) + retry + "</div>" + fallback;
    }
    var p = GlznPlugins.for(g), ctx = fmtCtx(), key = newestItem(g).id;
    var count = t.messages.length;
    return t.messages.slice().reverse().map(function (m, i) {
      var qkey = key + ":" + (count - 1 - i);
      var who = m.fromMe ? "You" : m.sender;
      // The HTML form's blocks keep headings and link text; the plain
      // text is the fallback.
      var body = m.blocks ? GlznPlugins.formatMailBlocks(m.blocks, ctx) : GlznPlugins.formatMail(m.body, ctx);
      var quotedHtml = m.quotedBlocks ? GlznPlugins.formatMailBlocks(m.quotedBlocks, ctx)
        : m.quoted ? GlznPlugins.formatMail(m.quoted, ctx) : "";
      var quoted = quotedHtml
        ? '<details class="quoted" data-quote="' + esc(qkey) + '"' + (openQuotes[qkey] ? " open" : "") + "><summary>Quoted text</summary>" +
          '<div class="mb">' + quotedHtml + "</div></details>"
        : "";
      return '<div class="mail' + (m.fromMe ? " mine" : "") + (GlznPlugins.mentionsMe(m.body, ctx.me) ? " me" : "") + '">' +
        '<div class="mh solo">' + avatar(m.sender, personImage(g, m.sender), "xs") + '<b class="sender">' + esc(who) + "</b>" + (m.external ? '<span class="chip ext" title="From outside your organization: take care with its links and attachments">External</span>' : "") +
        '<span class="mt">' + esc(when(m.timeMs)) + "</span></div>" +
        '<div class="mb">' + body + "</div>" + quoted + "</div>";
    }).join("");
  }

  // ---- Today panel ----------------------------------------------------
  // A column beside the conversation (wide windows) with the day's
  // meetings, read from the Outlook calendar when that is on (else
  // Outlook's reminder toasts); narrower windows get a one-line strip
  // with the meeting under way or the next one.

  /** Narrowest window that shows the Today column. */
  var TODAY_MIN_WIDTH = 960;

  /** How soon before a meeting its Join button stands out. */
  var JOIN_SOON_MS = 15 * 60000;

  /** Whether the window shows the Today column. */
  function todayColumn() { return layout() === "sidebar" && window.innerWidth >= TODAY_MIN_WIDTH; }

  /** A time of day, e.g. "14:30" or "2:30 PM" as the system writes it. */
  function clock(ms) { return new Date(ms).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" }); }

  /** Local midnight `days` days after the day of `ms`. */
  function midnightOf(ms, days) {
    var d = new Date(ms);
    return new Date(d.getFullYear(), d.getMonth(), d.getDate() + (days || 0)).getTime();
  }

  /** Time until `ms`, e.g. "25 min" or "2 h 5 min". */
  function until(ms, now) {
    var min = Math.max(1, Math.round((ms - now) / 60000));
    if (min < 60) { return min + " min"; }
    return Math.floor(min / 60) + " h" + (min % 60 ? " " + (min % 60) + " min" : "");
  }

  /** The meetings read from the calendar, or null. */
  function agendaMeetings() {
    var a = state.agenda;
    return state.outlookToday && a && a.state === "ready" ? a.meetings : null;
  }

  /** A day's meetings (those overlapping `from`..`to`): all-day ones and
   *  timed ones, by start. */
  function dayOf(meetings, from, to) {
    var inDay = meetings.filter(function (m) {
      return m.startMs < to && (m.endMs > from || (m.endMs <= m.startMs && m.startMs >= from));
    });
    return {
      allDay: inDay.filter(function (m) { return m.allDay; }),
      timed: inDay.filter(function (m) { return !m.allDay; })
    };
  }

  /** Today's meeting under way (latest started first) and the next one,
   *  leaving out time marked free. */
  function nowAndNext(meetings, now) {
    var today = dayOf(meetings, midnightOf(now), midnightOf(now, 1)).timed.filter(function (m) { return !m.free; });
    var live = today.filter(function (m) { return m.startMs <= now && now < m.endMs; }).reverse();
    var next = today.filter(function (m) { return m.startMs > now; })[0] || null;
    return { live: live[0] || null, next: next };
  }

  /** A meeting's Join button, standing out when it is about to start. */
  function joinButton(m, strong) {
    if (!m.joinUrl) { return ""; }
    return '<button class="join' + (strong ? " pri" : "") + '" data-url="' + esc(m.joinUrl) + '" title="Join online">Join</button>';
  }

  /** Places that only name the meeting app say nothing the button doesn't. */
  var APP_PLACE = /^(microsoft teams meeting|zoom meeting|google meet|webex meeting)$/i;

  /** One meeting: its times, title, place and Join button; past ones are
   *  dimmed, the one under way and the next one stand out. */
  function eventHtml(m, now, next) {
    var past = m.endMs <= now, live = m.startMs <= now && now < m.endMs, isNext = m === next;
    var meta = [];
    if (live) { meta.push('<span class="rel">Now · ends in ' + until(m.endMs, now) + "</span>"); }
    else if (isNext && m.startMs - now < 3 * 3600000) { meta.push('<span class="rel">in ' + until(m.startMs, now) + "</span>"); }
    if (m.location && !APP_PLACE.test(m.location)) { meta.push(esc(m.location)); }
    if (m.tentative) { meta.push("Tentative"); }
    if (m.free) { meta.push("Free"); }
    var cls = "ev" + (past ? " past" : "") + (live ? " live" : "") + (isNext ? " next" : "") +
      (m.tentative ? " tent" : "") + (m.free ? " free" : "");
    return '<div class="' + cls + '"><div class="evt"><span>' + esc(clock(m.startMs)) + "</span><small>" + esc(clock(m.endMs)) + "</small></div>" +
      '<div class="evb"><div class="evn">' + esc(m.title || "Busy") + "</div>" +
      (meta.length ? '<div class="evm">' + meta.join(" · ") + "</div>" : "") + "</div>" +
      (past ? "" : joinButton(m, live || m.startMs - now <= JOIN_SOON_MS)) + "</div>";
  }

  /** The line that marks the current time. */
  function nowLine(now) { return '<div class="nowline"><span>' + esc(clock(now)) + "</span></div>"; }

  /** A day's meetings: all-day ones as chips, then the timed ones; today
   *  has the current time marked among them. */
  function dayHtml(day, now, next, isToday) {
    var h = day.allDay.map(function (m) {
      return '<div class="allday" title="All day">' + esc(m.title || "Busy") + "</div>";
    }).join("");
    var marked = !isToday;
    day.timed.forEach(function (m) {
      if (!marked && m.startMs > now) { h += nowLine(now); marked = true; }
      h += eventHtml(m, now, next);
    });
    if (!marked) {
      h += nowLine(now);
      if (day.timed.length) { h += '<div class="evnone">Nothing else today</div>'; }
    }
    if (!day.timed.length && !day.allDay.length) { h += '<div class="evnone">' + (isToday ? "No meetings today" : "No meetings") + "</div>"; }
    return h;
  }

  /** Outlook's reminder toasts, the fallback while the calendar is off. */
  function remindersHtml() {
    var groups = state.groups.filter(function (g) { return g.source === "outlook" && g.sub === "Reminders"; });
    if (!groups.length) { return ""; }
    return '<div class="tsub">Reminders</div>' + groups.map(function (g) {
      return '<div class="ev rem" data-key="g' + esc(g.key) + '"><div class="evb"><div class="evn">' + esc(g.title) + "</div>" +
        '<div class="evm">' + previewHtml(g, newestItem(g), g.title) + "</div></div></div>";
    }).join("");
  }

  /** The Today column's content. */
  function todayHtml() {
    var now = Date.now();
    var head = '<div class="tdh"><b>Today</b><span>' + esc(new Date(now).toLocaleDateString([], { weekday: "short", month: "short", day: "numeric" })) + "</span>" +
      (state.agendaLoading && agendaMeetings() ? '<span class="tdl" title="Updating from Outlook"></span>' : "") + "</div>";
    if (!state.outlookToday) {
      return head + remindersHtml() + '<div class="tnote">See your whole day here, from your Outlook calendar. ' +
        '<button class="linkbtn" data-today-on>Show my calendar</button></div>';
    }
    var a = state.agenda, meetings = agendaMeetings();
    if (!meetings) {
      if (a && a.state === "failed" && !state.agendaLoading) {
        return head + '<div class="tnote failed">' + esc(a.reason) + ' <button class="linkbtn" data-agenda-retry>Try again</button></div>';
      }
      return head + '<div class="tnote loading">Reading your calendar from Outlook…</div>';
    }
    var next = nowAndNext(meetings, now).next;
    var tomorrow = dayOf(meetings, midnightOf(now, 1), midnightOf(now, 2));
    var tomorrowName = new Date(midnightOf(now, 1)).toLocaleDateString([], { weekday: "short" });
    return head + '<div class="evs">' + dayHtml(dayOf(meetings, midnightOf(now), midnightOf(now, 1)), now, next, true) + "</div>" +
      (tomorrow.timed.length || tomorrow.allDay.length
        ? '<div class="tsub">Tomorrow <span>' + esc(tomorrowName) + '</span></div><div class="evs tmr">' + dayHtml(tomorrow, now, null, false) + "</div>"
        : "");
  }

  /** The strip narrow windows show: the meeting under way, else the next
   *  one today. */
  function nextBarHtml() {
    var meetings = agendaMeetings();
    if (!meetings) { return ""; }
    var now = Date.now(), found = nowAndNext(meetings, now), m = found.live || found.next;
    if (!m) { return ""; }
    var live = m === found.live;
    return '<span class="nbl">' + (live ? "Now" : "Next") + '</span><span class="nbt">' + esc(clock(m.startMs)) + "</span>" +
      '<span class="nbn">' + esc(m.title || "Busy") + '</span><span class="rel">' + (live ? "ends in " + until(m.endMs, now) : "in " + until(m.startMs, now)) + "</span>" +
      joinButton(m, live || m.startMs - now <= JOIN_SOON_MS);
  }

  /** The day the meetings were last asked for again after midnight. */
  var agendaDayAsked = 0;

  /** Once the day has changed, the meetings read are yesterday's: read
   *  them again (once a day). */
  function checkAgendaDay() {
    var a = state.agenda;
    if (!state.outlookToday || !a || a.state !== "ready" || state.agendaLoading) { return; }
    var today = midnightOf(Date.now());
    if (midnightOf(a.readMs) < today && agendaDayAsked !== today) {
      agendaDayAsked = today;
      post({ type: "loadAgenda" });
    }
  }

  /** Renders the Today column or the strip, keeping the column's scroll
   *  position. */
  function drawToday() {
    var col = $("today"), bar = $("nextbar");
    if (col) {
      var top = col.scrollTop;
      col.innerHTML = todayHtml();
      col.scrollTop = top;
    }
    var strip = col ? "" : nextBarHtml();
    bar.innerHTML = strip;
    bar.hidden = !strip;
    checkAgendaDay();
  }

  /** Turns the Today panel's calendar on or off (also from the menu). */
  function setToday(on) {
    state.outlookToday = on;
    state.agendaLoading = on;
    if (!on) { state.agenda = null; }
    post({ type: "setOutlookToday", on: on });
    draw();
  }

  function renderSidebar(entries, idx) {
    var cur = entries[idx];
    var side = "";
    if (state.view === "timeline") {
      side = entries.map(function (e, i) { return timelineRow(e, i === idx); }).join("");
    } else {
      side = withSections(visibleGroups(), function (g) { return sidebarRow(g, cur && cur.g.key === g.key); });
    }
    var stage = '<div class="empty">No notifications</div>', stageKey = "";
    if (cur) {
      var g = cur.g, p = GlznPlugins.for(g), thread = mailThread(g);
      var note = threadNote(thread) || (p.note ? p.note(g) : "");
      stageKey = cur.key;
      // Chats read oldest to newest, like the app; cards newest first.
      var items = p.chat ? g.items : g.items.slice().reverse();
      var cards = messagesHtml(g, items, { hlId: cur.it ? cur.it.id : -1, shownTitle: "" });
      stage = '<div class="hd">' + groupIcon(g) + "<h2>" + esc(g.title) + meMark(g) + '</h2><button class="btn" data-act="dismiss">Dismiss</button>' +
        '<button class="btn pri" data-act="open">' + esc(openLabel(g)) + "</button></div>" +
        (note ? '<div class="note">' + esc(note) + "</div>" : "") +
        '<div class="body ' + (p.chat ? "chatlog" : "cards") + '" id="stage-body">' +
        (thread ? threadHtml(g, thread, cards) : fullMailOffer(g) + cards) + "</div>";
    }
    // A re-render of the same conversation (a new notification, a thread
    // read) keeps the reader's place in it.
    var old = $("stage-body"), keep = old && main.getAttribute("data-stage") === stageKey ? old.scrollTop : null;
    main.innerHTML = '<nav class="side" id="list">' + side + '</nav><section class="stage">' + stage + "</section>" +
      (todayColumn() ? '<aside class="today" id="today"></aside>' : "");
    main.setAttribute("data-stage", stageKey);
    var body = $("stage-body"), hl = body && body.querySelector(".hl");
    if (keep !== null && body) { body.scrollTop = keep; }
    else if (hl) { body.scrollTop = Math.max(0, hl.offsetTop - body.offsetTop - 40); }
    else if (body && p && p.chat) { body.scrollTop = body.scrollHeight; }
  }

  /** Text of an item as shown in lists: for Slack the message, else
   *  its title and body (minus what the row already shows). */
  function itemText(g, it, shownTitle) {
    if (g.source === "slack") { return it.body || it.title; }
    if (it.sender) { return it.sender + ": " + (it.body || it.title); }
    return [it.title === shownTitle ? "" : it.title, it.body].filter(Boolean).join("\n");
  }

  /** Items of a group in a list tile, newest first. A single item drops
   *  its time and actions, which the row already shows. */
  function itemList(g, shownTitle) {
    var items = g.items.slice().reverse();
    return messagesHtml(g, items, { shownTitle: shownTitle, single: items.length < 2 });
  }

  function renderAccordion(entries, idx) {
    var h;
    if (state.view === "timeline") {
      h = entries.map(function (e, i) {
        var open = i === idx;
        var body = open || state.expandAll
          ? messagesHtml(e.g, [e.it], { single: true, shownTitle: "" })
          : '<div class="it pv2">' + rich(itemText(e.g, e.it, "")) + "</div>";
        return '<div class="acc' + (open ? " sel" : "") + '">' + timelineRow(e, false).replace('class="row', 'class="ah') +
          body + (open ? actions() : "") + "</div>";
      }).join("");
    } else {
      var cur = entries[idx];
      h = withSections(visibleGroups(), function (g) {
        var open = cur && cur.g.key === g.key, title = rowTitle(g);
        // Collapsed: a preview of the newest message; open or "expand
        // all": every item.
        // An open mail shows its whole conversation when full mails
        // are on.
        var thread = open ? mailThread(g) : null, note = threadNote(thread);
        var content = open || state.expandAll
          ? (thread ? (note ? '<div class="note">' + esc(note) + "</div>" : "") + '<div class="mails">' + threadHtml(g, thread, itemList(g, title)) + "</div>"
            : (open && fullMailOffer(g) ? '<div class="mails">' + fullMailOffer(g) + "</div>" : "") + itemList(g, title))
          : '<div class="it pv2">' + previewHtml(g, newestItem(g), title) + "</div>";
        return '<div class="acc' + (open ? " sel" : "") + (g.low ? " low" : "") + '" data-key="g' + esc(g.key) + '"><div class="ah">' + groupIcon(g) +
          '<div class="nm">' + esc(title) + meMark(g) + '</div><div class="tm">' + esc(when(g.newest_ms)) + "</div>" + badge(g.badge) + "</div>" +
          content + (open ? actions() : "") + "</div>";
      });
    }
    main.innerHTML = '<div class="acc-list" id="list">' + (h || '<div class="empty">No notifications</div>') + "</div>";
  }

  function actions() {
    return '<div class="acts"><button class="btn" data-act="dismiss">Dismiss</button><button class="btn pri" data-act="open">Open</button></div>';
  }

  function renderColumns(entries, idx) {
    var h = entries.map(function (e, i) {
      var g = e.g;
      var newest = g.items.slice().reverse();
      // Collapsed columns show the newest item; selected or "expand
      // all" shows them all.
      var its = e.it ? [e.it] : (i === idx || state.expandAll ? newest : newest.slice(0, 1));
      var more = e.it ? 0 : newest.length - its.length;
      return '<div class="col' + (i === idx ? " sel" : "") + (g.low ? " low" : "") + '" data-key="' + esc(e.key) + '"><div class="ch">' + tile(g.app, false, g.icon) +
        '<span class="nm">' + esc(e.it ? g.title : g.section_name + " · " + rowTitle(g)) + "</span>" + (e.it ? "" : badge(g.badge)) + '</div><div class="cis">' +
        its.map(function (it) {
          return '<div class="ci"><span class="tm">' + esc(when(it.time_ms)) + "</span>" + rich(itemText(g, it, g.title)) + "</div>";
        }).join("") + (more ? '<div class="more">+' + more + " more</div>" : "") + "</div></div>";
    }).join("");
    main.innerHTML = '<div class="cols" id="list">' + (h || '<div class="empty">No notifications</div>') + "</div>";
  }

  function applyTheme() {
    var root = document.documentElement, theme = state.theme;
    var id = theme === "windows" ? (state.system.dark ? "win-dark" : "win-light") : (theme.indexOf("user:") === 0 ? "user" : theme);
    root.setAttribute("data-theme", id);
    if (theme === "windows") { root.style.setProperty("--sys-ac", state.system.accent); }
    else { root.style.removeProperty("--sys-ac"); }
    $("user-theme").textContent = state.userCss || "";
    reportBackground();
  }

  var lastBackground = "";

  /** Tells the backend the page's background colour, so the window
   *  behind the page matches it during resizes and slides. */
  function reportBackground() {
    var m = /rgba?\((\d+),\s*(\d+),\s*(\d+)/.exec(getComputedStyle(document.body).backgroundColor);
    if (!m) { return; }
    var hex = "#" + [m[1], m[2], m[3]].map(function (n) { return ("0" + Number(n).toString(16)).slice(-2); }).join("");
    if (hex !== lastBackground) {
      lastBackground = hex;
      post({ type: "setBackground", color: hex });
    }
  }

  function renderBar() {
    $("view-grouped").className = state.view === "grouped" ? "on" : "";
    $("view-timeline").className = state.view === "timeline" ? "on" : "";
    $("expand-lbl").textContent = state.expandAll ? "Collapse" : "Expand all";
    $("expand-path").setAttribute("d", state.expandAll ? "M4 10l4-4 4 4" : "M4 6l4 4 4-4");
    var current = state.themes.filter(function (t) { return t.id === state.theme; })[0];
    $("theme-name").textContent = current ? current.name : "Theme";
    $("theme-btn").title = "Theme: " + (current ? current.name : "");
    $("theme-list").innerHTML = state.themes.map(function (t) {
      return '<button type="button" role="menuitem" data-theme-id="' + esc(t.id) + '"' + (t.id === state.theme ? ' class="on"' : "") + ">" + esc(t.name) + "</button>";
    }).join("");
    $("opt-photos").checked = !!state.slackPhotos;
    $("opt-slackread").checked = !!state.clearReadInSlack;
    $("opt-outlook").checked = !!state.outlookFullMail;
    $("opt-today").checked = !!state.outlookToday;
    var names = $("opt-names");
    if (document.activeElement !== names) { names.value = (state.myNames || []).join(", "); }
    // Routine status is a quiet dot with a tooltip; a problem is spelled
    // out.
    var status = $("status");
    status.className = state.statusProblem ? "status warn" : "status dot";
    status.textContent = state.statusProblem ? state.status : "";
    status.title = state.status;
    // The bar drops its labels when the window is narrow.
    document.body.setAttribute("data-bar", window.innerWidth < 760 ? "compact" : "full");
  }

  /**
   * Renders the page. The list keeps its scroll position across renders;
   * with `noScroll` the selection is not scrolled into view (the caller
   * manages the scroll itself).
   */
  function draw(noScroll) {
    applyTheme();
    renderBar();
    var entries = navEntries();
    ensureSelection(entries);
    var idx = selected(entries);
    var mode = layout();
    var old = $("list"), top = old ? old.scrollTop : 0, left = old ? old.scrollLeft : 0;
    var oldToday = $("today"), todayTop = oldToday ? oldToday.scrollTop : 0;
    var sameMode = document.body.getAttribute("data-layout") === mode;
    document.body.setAttribute("data-layout", mode);
    if (mode === "accordion") { renderAccordion(entries, idx); }
    else if (mode === "columns") { renderColumns(entries, idx); }
    else { renderSidebar(entries, idx); }
    drawToday();
    if ($("today")) { $("today").scrollTop = todayTop; }
    var list = $("list"), sel = list && list.querySelector(".sel");
    if (list && sameMode) { list.scrollTop = top; list.scrollLeft = left; }
    if (!noScroll && sel && sel.scrollIntoView) { sel.scrollIntoView({ block: "nearest", inline: "nearest" }); }
  }

  var MOTION_MS = 220;
  var reduceMotion = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;

  /**
   * Selects `key` with an animated expand: the clicked tile stays where it
   * is on screen, tiles whose height changes grow or shrink smoothly, and
   * the new content fades in.
   */
  function selectAnimated(key) {
    var list = $("list");
    if (reduceMotion || layout() !== "accordion" || !list) { selKey = key; draw(); return; }
    var before = {};
    Array.prototype.forEach.call(list.querySelectorAll(".acc"), function (el, i) {
      before[el.getAttribute("data-key") || "i" + i] = el.getBoundingClientRect().height;
    });
    var anchorOf = function () { return list.querySelector('[data-key="' + CSS.escape(key) + '"]'); };
    var a = anchorOf(), anchorTop = a ? a.getBoundingClientRect().top : 0;
    selKey = key;
    draw(true);
    list = $("list");
    var tiles = list.querySelectorAll(".acc");
    // Start every changed tile at its old height, then let it ease to
    // the new one.
    Array.prototype.forEach.call(tiles, function (el, i) {
      var from = before[el.getAttribute("data-key") || "i" + i];
      var to = el.getBoundingClientRect().height;
      if (from === undefined || Math.abs(from - to) < 1) { return; }
      el.style.height = from + "px";
      el.style.overflow = "hidden";
      el.getBoundingClientRect();
      el.style.transition = "height " + MOTION_MS + "ms cubic-bezier(.2,.8,.2,1), background .12s";
      el.style.height = to + "px";
      var done = function () {
        el.style.height = ""; el.style.overflow = ""; el.style.transition = "";
        el.removeEventListener("transitionend", done);
      };
      el.addEventListener("transitionend", done);
      setTimeout(done, MOTION_MS + 80);
    });
    var sel = list.querySelector(".acc.sel");
    if (sel) { sel.classList.add("reveal"); }
    // Hold the clicked tile still while the tiles above it resize.
    var end = performance.now() + MOTION_MS + 60;
    (function pin() {
      var el = anchorOf();
      if (el) { list.scrollTop += el.getBoundingClientRect().top - anchorTop; }
      if (performance.now() < end) { requestAnimationFrame(pin); }
      else if (el) { ensureVisible(list, el); }
    })();
  }

  /** Scrolls `list` smoothly just enough to show `el` whole. */
  function ensureVisible(list, el) {
    var r = el.getBoundingClientRect(), l = list.getBoundingClientRect(), delta = 0;
    if (r.bottom > l.bottom) { delta = Math.min(r.bottom - l.bottom + 8, r.top - l.top - 8); }
    else if (r.top < l.top) { delta = r.top - l.top - 8; }
    if (Math.abs(delta) > 1) { list.scrollBy({ top: delta, behavior: "smooth" }); }
  }

  // ---- Actions ------------------------------------------------------

  function current() {
    var entries = navEntries(), idx = selected(entries);
    return idx === -1 ? null : entries[idx];
  }

  function move(delta) {
    var entries = navEntries();
    if (!entries.length) { return; }
    var idx = Math.min(entries.length - 1, Math.max(0, selected(entries) + delta));
    selKey = entries[idx].key;
    draw();
  }

  function openCurrent() {
    var e = current();
    // Opening deals with the whole conversation in grouped view, or the
    // one item in timeline view (cleared if "clear on open" is on).
    if (e) {
      post({
        type: "open",
        id: (e.it || newestItem(e.g)).id,
        clear: e.it ? [e.it.id] : e.g.items.map(function (it) { return it.id; })
      });
    }
  }

  function dismissCurrent() {
    var e = current();
    if (!e) { return; }
    var entries = navEntries(), idx = selected(entries);
    var next = entries[idx + 1] || entries[idx - 1];
    var list = $("list"), el = list && list.querySelector('[data-key="' + CSS.escape(e.key) + '"]');
    if (el && !el.classList.contains("acc") && el.closest(".acc")) { el = el.closest(".acc"); }
    selKey = next ? next.key : null;
    dismissIds(e.it ? [e.it.id] : e.g.items.map(function (it) { return it.id; }), el);
  }

  // Ids dismissed here, mapped to when they may show again. Windows can
  // take a poll or two to drop them; until then they stay hidden.
  var dismissed = {};
  var DISMISS_HOLD_MS = 15000;
  var animating = false;

  /** Drops dismissed items, and groups left empty, from `groups`. */
  function withoutDismissed(groups) {
    var now = Date.now();
    Object.keys(dismissed).forEach(function (id) { if (dismissed[id] < now) { delete dismissed[id]; } });
    var out = [];
    (groups || []).forEach(function (g) {
      var items = g.items.filter(function (it) { return !dismissed[it.id]; });
      if (items.length === g.items.length) { out.push(g); }
      else if (items.length) { out.push(Object.assign({}, g, { items: items })); }
    });
    return out;
  }

  /**
   * Dismisses `ids` at once: they leave the list right away (sliding
   * `el` out when given) and the backend removes them from Windows.
   */
  function dismissIds(ids, el) {
    if (!ids.length) { return; }
    var until = Date.now() + DISMISS_HOLD_MS;
    ids.forEach(function (id) { dismissed[id] = until; });
    post({ type: "dismiss", ids: ids });
    var finish = function () { animating = false; state.groups = withoutDismissed(state.groups); draw(true); };
    if (!el || reduceMotion) { finish(); return; }
    // Slide out to the side, then close the gap.
    animating = true;
    var h = el.getBoundingClientRect().height;
    el.style.height = h + "px";
    el.style.overflow = "hidden";
    el.style.transition = "transform 180ms ease-in, opacity 180ms ease-in";
    el.style.transform = "translateX(40%)";
    el.style.opacity = "0";
    setTimeout(function () {
      el.style.transition = "height 160ms ease-out, margin 160ms ease-out, padding 160ms ease-out";
      el.style.height = "0px"; el.style.marginTop = "0px"; el.style.marginBottom = "0px";
      el.style.paddingTop = "0px"; el.style.paddingBottom = "0px";
      setTimeout(finish, 170);
    }, 180);
  }

  function setView(view) {
    if (view === state.view) { return; }
    var e = current();
    state.view = view;
    // Keep the same notification selected across views.
    if (e) { selKey = view === "timeline" ? "i" + (e.it || newestItem(e.g)).id : "g" + e.g.key; }
    draw();
    post({ type: "setView", view: view });
  }

  document.addEventListener("keydown", function (ev) {
    if (ev.ctrlKey || ev.altKey || ev.metaKey) { return; }
    if (ev.target === search) {
      if (ev.key === "Escape") {
        ev.preventDefault();
        if (search.value) { search.value = ""; query = ""; draw(); }
        search.blur();
      } else if (ev.key === "Enter" || ev.key === "ArrowDown") {
        ev.preventDefault();
        search.blur();
      }
      return;
    }
    if (!themeMenu.hidden) {
      if (ev.key === "Escape") { setMenu(false); ev.preventDefault(); }
      return;
    }
    switch (ev.key) {
      case "j": case "ArrowDown": move(1); break;
      case "k": case "ArrowUp": move(-1); break;
      case "Enter": openCurrent(); break;
      case "x": case "Delete": dismissCurrent(); break;
      case "/": search.focus(); search.select(); break;
      case "t": setView(state.view === "grouped" ? "timeline" : "grouped"); break;
      case "p": pinCurrent(); break;
      case "e": setExpand(!state.expandAll); break;
      case "c": var ci = currentItem(); if (ci) { copyItem(ci.id); } break;
      case "m": var mi = currentItem(); if (mi && mi.can_message) { post({ type: "messageSender", id: mi.id }); } break;
      case "Escape": post({ type: "hide" }); break;
      default: return;
    }
    ev.preventDefault();
  });

  search.addEventListener("input", function () { query = search.value.trim().toLowerCase(); draw(); });
  $("view-grouped").addEventListener("click", function () { setView("grouped"); });
  $("view-timeline").addEventListener("click", function () { setView("timeline"); });
  $("expand").addEventListener("click", function () { setExpand(!state.expandAll); });
  // Theme menu: the palette button opens it; a click outside or Esc
  // closes it.
  var themeMenu = $("theme-menu");
  function setMenu(open) { themeMenu.hidden = !open; }
  $("theme-btn").addEventListener("click", function (ev) {
    ev.stopPropagation();
    setMenu(themeMenu.hidden);
  });
  themeMenu.addEventListener("click", function (ev) {
    var item = ev.target.closest("[data-theme-id]");
    // Clicks on the options keep the menu open.
    if (!item) { ev.stopPropagation(); return; }
    state.theme = item.getAttribute("data-theme-id");
    setMenu(false);
    draw();
    post({ type: "setTheme", theme: state.theme });
  });
  document.addEventListener("click", function () { setMenu(false); });
  $("opt-photos").addEventListener("change", function (ev) {
    state.slackPhotos = ev.target.checked;
    post({ type: "setSlackPhotos", on: state.slackPhotos });
  });
  $("opt-slackread").addEventListener("change", function (ev) {
    state.clearReadInSlack = ev.target.checked;
    post({ type: "setClearReadInSlack", on: state.clearReadInSlack });
  });
  $("opt-outlook").addEventListener("change", function (ev) {
    setFullMail(ev.target.checked);
  });
  $("opt-today").addEventListener("change", function (ev) {
    setToday(ev.target.checked);
  });
  // The strip's Join button.
  $("nextbar").addEventListener("click", function (ev) {
    var link = ev.target.closest("[data-url]");
    if (link) { post({ type: "openLink", url: link.getAttribute("data-url") }); }
  });
  // Times and "in N min" move on while the window stays open.
  setInterval(drawToday, 30000);
  /** Saves the names typed in the menu (comma separated). */
  function saveNames() {
    var names = $("opt-names").value.split(",").map(function (s) { return s.trim(); }).filter(Boolean);
    state.myNames = names;
    draw();
    post({ type: "setMyNames", names: names });
  }
  $("opt-names").addEventListener("change", saveNames);
  $("opt-names").addEventListener("keydown", function (ev) {
    ev.stopPropagation();
    if (ev.key === "Enter") { ev.preventDefault(); ev.target.blur(); }
    if (ev.key === "Escape") { ev.preventDefault(); ev.target.blur(); setMenu(false); }
  });

  // A picture that fails to load (offline, removed) becomes initials.
  document.addEventListener("error", function (ev) {
    var img = ev.target;
    if (img && img.tagName === "IMG" && img.hasAttribute("data-tile")) {
      img.outerHTML = tile(img.getAttribute("data-tile"), img.classList.contains("big"));
      return;
    }
    if (!img || img.tagName !== "IMG" || !img.hasAttribute("data-fallback")) { return; }
    var div = document.createElement("div");
    div.className = img.className.replace("photo", img.getAttribute("data-c"));
    div.textContent = img.getAttribute("data-fallback");
    img.replaceWith(div);
  }, true);

  /** Finds an item and its group by id. */
  function findItem(id) {
    for (var i = 0; i < state.groups.length; i++) {
      var g = state.groups[i];
      for (var j = 0; j < g.items.length; j++) { if (g.items[j].id === id) { return { g: g, it: g.items[j] }; } }
    }
    return null;
  }

  /** Copies an item's text (sender and message) to the clipboard. */
  function copyItem(id) {
    var f = findItem(id);
    if (!f) { return; }
    var m = GlznPlugins.for(f.g).message(f.g, f.it);
    var text = [m.who ? m.who + ":" : "", m.subject || "", m.text || ""].filter(Boolean).join(m.who ? " " : "\n");
    var done = function () { toast("Copied"); };
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(done, function () { copyFallback(text); done(); });
    } else { copyFallback(text); done(); }
  }

  function copyFallback(text) {
    var ta = document.createElement("textarea");
    ta.value = text;
    document.body.appendChild(ta);
    ta.select();
    try { document.execCommand("copy"); } catch (e) { /* Nothing else to try. */ }
    ta.remove();
  }

  var toastTimer = null;
  /** Shows a short message at the bottom of the window. */
  function toast(text) {
    var el = $("toast");
    if (!el) { el = document.createElement("div"); el.id = "toast"; document.body.appendChild(el); }
    el.textContent = text;
    el.className = "show";
    clearTimeout(toastTimer);
    toastTimer = setTimeout(function () { el.className = ""; }, 1200);
  }

  /** The item the keyboard acts on: the selected timeline item, or the
   *  newest of the selected conversation. */
  function currentItem() {
    var e = current();
    return e ? (e.it || newestItem(e.g)) : null;
  }

  main.addEventListener("click", function (ev) {
    var t = ev.target;
    var dismiss = t.closest("[data-dismiss]");
    if (dismiss) { dismissIds([Number(dismiss.getAttribute("data-dismiss"))], dismiss.closest(".msg,.card,.ci,.it")); return; }
    var link = t.closest("[data-url]");
    if (link) { ev.preventDefault(); post({ type: "openLink", url: link.getAttribute("data-url") }); return; }
    var copy = t.closest("[data-copy]");
    if (copy) { copyItem(Number(copy.getAttribute("data-copy"))); return; }
    var msg = t.closest("[data-msg]");
    if (msg) { post({ type: "messageSender", id: Number(msg.getAttribute("data-msg")) }); return; }
    var retry = t.closest("[data-retry-thread]");
    if (retry) { retryThread(Number(retry.getAttribute("data-retry-thread"))); return; }
    if (t.closest("[data-full-mail]")) { setFullMail(true); return; }
    if (t.closest("[data-today-on]")) { setToday(true); return; }
    if (t.closest("[data-agenda-retry]")) { state.agendaLoading = true; drawToday(); post({ type: "loadAgenda" }); return; }
    // A full mail is for reading: clicks in it neither open nor select.
    if (t.closest(".acc.sel .mail, .stage .mail")) { return; }
    // Don't open a message when the click ends a text selection.
    if (window.getSelection && String(window.getSelection()).length) { return; }
    // A message inside the open conversation opens on click; in a closed
    // tile the click just opens the tile.
    var iopen = t.closest(".acc.sel [data-iopen], .stage [data-iopen]");
    if (iopen) { var id = Number(iopen.getAttribute("data-iopen")); post({ type: "open", id: id, clear: [id] }); return; }
    var clr = t.closest("[data-clear]");
    if (clr) { clearSection(clr.getAttribute("data-clear")); return; }
    var pin = t.closest("[data-pin]");
    if (pin) { post({ type: "togglePin", section: pin.getAttribute("data-pin") }); return; }
    var act = t.closest("[data-act]");
    if (act) { if (act.getAttribute("data-act") === "open") { openCurrent(); } else { dismissCurrent(); } return; }
    if (t.closest("[data-low]")) { lowOpen = !lowOpen; draw(); return; }
    var head = t.closest(".sec.app[data-section]");
    if (head) { toggleCollapse(head.getAttribute("data-section")); return; }
    var keyed = t.closest("[data-key]");
    if (keyed && keyed.getAttribute("data-key") !== selKey) { selectAnimated(keyed.getAttribute("data-key")); }
  });

  // Remembers unfolded quoted text across re-renders (`toggle` does not
  // bubble, so it is caught on the way down).
  main.addEventListener("toggle", function (ev) {
    var key = ev.target.getAttribute && ev.target.getAttribute("data-quote");
    if (key) { if (ev.target.open) { openQuotes[key] = true; } else { delete openQuotes[key]; } }
  }, true);

  main.addEventListener("dblclick", function (ev) {
    if (ev.target.closest(".mail")) { return; }
    if (ev.target.closest("[data-key]")) { openCurrent(); }
  });

  // Drag an app section's header onto another to move it there.
  var dragged = null;
  main.addEventListener("dragstart", function (ev) {
    var sec = ev.target.closest && ev.target.closest("[data-section]");
    if (!sec) { return; }
    dragged = sec.getAttribute("data-section");
    ev.dataTransfer.effectAllowed = "move";
    ev.dataTransfer.setData("text/plain", dragged);
    sec.classList.add("dragging");
  });
  main.addEventListener("dragover", function (ev) {
    var sec = dragged && ev.target.closest("[data-section]");
    if (!sec) { return; }
    ev.preventDefault();
    Array.prototype.forEach.call(main.querySelectorAll(".drop"), function (el) { el.classList.remove("drop"); });
    if (sec.getAttribute("data-section") !== dragged) { sec.classList.add("drop"); }
  });
  main.addEventListener("dragend", function () {
    dragged = null;
    Array.prototype.forEach.call(main.querySelectorAll(".drop, .dragging"), function (el) { el.classList.remove("drop", "dragging"); });
  });
  main.addEventListener("drop", function (ev) {
    var sec = dragged && ev.target.closest("[data-section]");
    if (!sec) { return; }
    ev.preventDefault();
    var target = sec.getAttribute("data-section");
    if (target !== dragged) {
      var order = sectionOrder().filter(function (k) { return k !== dragged; });
      order.splice(order.indexOf(target), 0, dragged);
      post({ type: "setOrder", order: order });
    }
    dragged = null;
  });

  window.addEventListener("resize", function () { draw(); });

  window.glzn = {
    /** Receives the full state from the backend. */
    update: function (next) {
      // The selection is kept by key; `draw` falls back to the first
      // entry if it no longer exists. Notifications dismissed here but
      // not yet gone from Windows stay hidden.
      next.groups = withoutDismissed(next.groups);
      state = next;
      if (!animating) { draw(); }
    }
  };

  draw();
  post({ type: "ready" });
})();
