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

  /** Escapes message text and turns known `:shortcode:` emoji into
   *  emoji. */
  function rich(s) {
    return esc(s).replace(/:([a-z0-9_+-]{1,40}):/g, function (m, code) {
      return Object.prototype.hasOwnProperty.call(EMOJI, code) ? EMOJI[code] : m;
    });
  }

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

  function avatar(name) {
    return '<div class="av c' + (hash(name) % 5 + 1) + '">' + esc(initials(name)) + "</div>";
  }

  function tile(app, big) {
    return '<span class="tile c' + (hash(app) % 5 + 1) + (big ? " big" : "") + '">' +
      esc(app.charAt(0).toUpperCase()) + "</span>";
  }

  function groupIcon(g) {
    if (g.kind === "channel") { return '<div class="av ch">#</div>'; }
    if (g.people.length > 1) { return '<div class="avs">' + avatar(g.people[0]) + avatar(g.people[1]) + "</div>"; }
    if (g.people.length === 1) { return avatar(g.people[0]); }
    // In grouped view the card header already shows the app's tile.
    if (state.view === "grouped" && !g.low) { return ""; }
    return tile(g.app, true);
  }

  function badge(n) {
    return '<div class="bd">' + (n ? "<span>" + n + "</span>" : "") + "</div>";
  }

  /** Formats a time: clock today, "Yesterday", weekday this week, else date. */
  function when(ms) {
    var d = new Date(ms), now = new Date();
    var day = function (x) { return new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime(); };
    var days = Math.round((day(now) - day(d)) / 86400000);
    if (days <= 0) { return d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }); }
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
    return groups.filter(function (g) { return !g.low || lowOpen || query; })
      .map(function (g) { return { key: "g" + g.key, g: g, it: null }; });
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

  /** Wraps each app section in a card: a header (draggable, with a
   *  pin), Outlook's Mail / Reminders sub-headings, then its groups. Low
   *  priority apps share one collapsed card at the bottom. */
  function withSections(groups, each) {
    var h = "", lastSec = null, lastSub = null, open = false;
    var lows = groups.filter(function (g) { return g.low; }).length;
    groups.forEach(function (g) {
      var sec = g.low ? "\u0000low" : g.section;
      if (sec !== lastSec) {
        if (open) { h += "</section>"; }
        if (g.low) {
          h += '<section class="appcard low-card"><div class="sec toggle" data-low="1">Low priority &middot; ' + lows + " " + (lowOpen || query ? "&#9662;" : "&#9656;") + "</div>";
        } else {
          h += '<section class="appcard"><div class="sec app" draggable="true" data-section="' + esc(g.section) + '">' + tile(g.section_name) +
            '<span class="sn">' + esc(g.section_name) + "</span>" +
            '<button class="pin' + (g.pinned ? " on" : "") + '" data-pin="' + esc(g.section) + '" title="' + (g.pinned ? "Unpin" : "Pin to top") + ' (p)">&#128204;</button><button class="clr" data-clear="' + esc(g.section) + '" title="Dismiss all from this app">Clear all</button></div>';
        }
        open = true;
        lastSec = sec;
        lastSub = null;
      }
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

  function sidebarRow(g, isSel) {
    var last = newestItem(g), title = rowTitle(g);
    return '<div class="row' + (isSel ? " sel" : "") + (g.low ? " low" : "") + '" data-key="g' + esc(g.key) + '">' +
      groupIcon(g) + '<div class="tx2"><span class="nm">' + esc(title) + '</span><div class="pv">' + rich(last.title === title ? last.body : last.title) + "</div></div>" +
      '<div class="tm">' + esc(when(g.newest_ms)) + "</div>" + badge(g.badge) + "</div>";
  }

  function timelineRow(e, isSel) {
    var title = e.g.source === "slack" && e.g.kind !== "dm" ? e.g.title : (e.g.source === "app" ? e.g.app : e.g.title);
    var pv = e.it.title === title ? e.it.body : e.it.title;
    return '<div class="row' + (isSel ? " sel" : "") + (e.g.low ? " low" : "") + '" data-key="i' + e.it.id + '">' +
      tile(e.g.app, true) + '<div class="tx2"><span class="nm">' + esc(title) + '</span><div class="pv">' + rich(pv) + "</div></div>" +
      '<div class="tm">' + esc(when(e.it.time_ms)) + "</div>" + (e.it.new ? '<div class="dot"></div>' : "") + "</div>";
  }

  /** Content of a group: chat messages for Slack, cards otherwise. */
  function groupBody(g, hlId) {
    var h = "";
    if (g.source === "slack") {
      g.items.forEach(function (it) {
        var hl = it.id === hlId ? " hl" : "";
        // The listener exposes no per-message sender; the toast title is
        // the conversation (the sender, for DMs).
        var who = g.title;
        h += '<div class="msg' + hl + '" data-item="' + it.id + '">' + (g.kind === "channel" ? '<div class="av ch">#</div>' : avatar(who)) +
          '<div class="tx2"><div class="who">' + esc(who) + "<span>" + esc(when(it.time_ms)) + '</span><button class="x" data-dismiss="' + it.id + '" title="Dismiss">&times;</button></div><p>' + rich(it.body) + "</p></div></div>";
      });
    } else {
      g.items.slice().reverse().forEach(function (it) {
        var hl = it.id === hlId ? " hl" : "";
        h += '<div class="card' + hl + '" data-item="' + it.id + '"><div class="s"><span class="t">' + esc(it.title || g.app) + '</span><span class="tm">' + esc(when(it.time_ms)) +
          '</span><button class="x" data-dismiss="' + it.id + '" title="Dismiss">&times;</button></div>' + (it.body ? "<p>" + rich(it.body) + "</p>" : "") + "</div>";
      });
    }
    return h;
  }

  function openLabel(g) { return "Open in " + g.app; }

  function renderSidebar(entries, idx) {
    var cur = entries[idx];
    var side = "";
    if (state.view === "timeline") {
      side = entries.map(function (e, i) { return timelineRow(e, i === idx); }).join("");
    } else {
      side = withSections(visibleGroups(), function (g) { return sidebarRow(g, cur && cur.g.key === g.key); });
    }
    var stage = '<div class="empty">No notifications</div>';
    if (cur) {
      var g = cur.g;
      stage = '<div class="hd"><h2>' + esc(g.title) + '</h2><button class="btn" data-act="dismiss">Dismiss</button>' +
        '<button class="btn pri" data-act="open">' + esc(openLabel(g)) + "</button></div>" +
        (g.source === "slack" ? '<div class="note">Only messages that notified you</div>' : "") +
        '<div class="body" id="stage-body">' + groupBody(g, cur.it ? cur.it.id : -1) + "</div>";
    }
    main.innerHTML = '<nav class="side" id="list">' + side + '</nav><section class="stage">' + stage + "</section>";
    var body = $("stage-body"), hl = body && body.querySelector(".hl");
    if (hl) { body.scrollTop = Math.max(0, hl.offsetTop - body.offsetTop - 40); }
    else if (body && g && g.source === "slack") { body.scrollTop = body.scrollHeight; }
  }

  /** Text of an item as shown in lists: for Slack the message, else
   *  its title and body (minus what the row already shows). */
  function itemText(g, it, shownTitle) {
    if (g.source === "slack") { return it.body || it.title; }
    return [it.title === shownTitle ? "" : it.title, it.body].filter(Boolean).join("\n");
  }

  /** Items of a group, newest first. The time is left out for a single
   *  item, since the row already shows it. */
  function itemList(g, shownTitle) {
    var items = g.items.slice().reverse(), prev = null;
    // With several items, clicking one opens it, and each has its own
    // Dismiss on hover.
    var acts = function (it) {
      return items.length < 2 ? "" : '<span class="iacts">' +
        '<button class="ib" data-dismiss="' + it.id + '" title="Dismiss this one"><svg viewBox="0 0 16 16"><path d="M4 4l8 8M12 4l-8 8"/></svg></button></span>';
    };
    return items.map(function (it) {
      var text = itemText(g, it, shownTitle), m = senderOf(g, it, text);
      var one = items.length > 1;
      var cls = "it" + (one ? " one" : "");
      var attrs = one ? ' data-iopen="' + it.id + '"' : "";
      if (!m.who) {
        prev = null;
        return '<div class="' + cls + '"' + attrs + ">" + acts(it) + (items.length > 1 ? '<span class="tm">' + esc(when(it.time_ms)) + "</span>" : "") + richer(m.text) + "</div>";
      }
      // Messages in a row from one person share one header, like a chat.
      var same = prev === m.who;
      prev = m.who;
      var head = same ? "" : '<div class="mh">' + avatar(m.who).replace('class="av', 'class="av xs') +
        '<b class="who" style="--h:' + (hash(m.who) % 360) + '">' + esc(m.who) + "</b>" +
        '<span class="mt">' + esc(when(it.time_ms)) + "</span></div>";
      return '<div class="' + cls + " chat" + (same ? " cont" : "") + '"' + attrs + ">" + acts(it) + head + '<div class="mb">' + richer(m.text) + "</div></div>";
    }).join("");
  }

  /** `rich`, plus highlighted @mentions and links. */
  function richer(s) {
    return rich(s)
      .replace(/(^|[\s(])(@[\w.\-]+(?: [A-Z][\w\-]+)?)/g, '$1<span class="men">$2</span>')
      .replace(/(^|[\s(])((?:https?:\/\/)?[\w-]+(?:\.[\w-]+)+\.(?:com|net|org|io|ai|dev)(?:\/[^\s<]*)?)/g, '$1<span class="lnk">$2</span>');
  }

  /**
   * Splits the sender off a Slack message. Channels and group chats put
   * it in front of the text ("Name: text"); a direct message comes from
   * the person the conversation is with. Returns `{ who, text }`, with no
   * `who` when the sender isn't known or the group has a single person.
   */
  function senderOf(g, it, text) {
    if (g.source !== "slack") { return { who: "", text: text }; }
    var m = /^([^:\n]{1,60}):[ \t]+/.exec(text);
    if (m && /\S/.test(text.slice(m[0].length))) { return { who: m[1].trim(), text: text.slice(m[0].length) }; }
    return { who: "", text: text };
  }

  function renderAccordion(entries, idx) {
    var h;
    if (state.view === "timeline") {
      h = entries.map(function (e, i) {
        var open = i === idx;
        var body = '<div class="' + (open || state.expandAll ? "it" : "it pv2") + '">' + rich(itemText(e.g, e.it, "")) + "</div>";
        return '<div class="acc' + (open ? " sel" : "") + '">' + timelineRow(e, false).replace('class="row', 'class="ah') +
          body + (open ? actions() : "") + "</div>";
      }).join("");
    } else {
      var cur = entries[idx];
      h = withSections(visibleGroups(), function (g) {
        var open = cur && cur.g.key === g.key, title = rowTitle(g);
        // Collapsed: a preview of the newest message; open or "expand
        // all": every item.
        var content = open || state.expandAll
          ? itemList(g, title)
          : '<div class="it pv2">' + rich(itemText(g, newestItem(g), title)) + "</div>";
        return '<div class="acc' + (open ? " sel" : "") + (g.low ? " low" : "") + '" data-key="g' + esc(g.key) + '"><div class="ah">' + groupIcon(g) +
          '<div class="nm">' + esc(title) + '</div><div class="tm">' + esc(when(g.newest_ms)) + "</div>" + badge(g.badge) + "</div>" +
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
      return '<div class="col' + (i === idx ? " sel" : "") + (g.low ? " low" : "") + '" data-key="' + esc(e.key) + '"><div class="ch">' + tile(g.app) +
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
    $("theme-menu").innerHTML = state.themes.map(function (t) {
      return '<button type="button" role="menuitem" data-theme-id="' + esc(t.id) + '"' + (t.id === state.theme ? ' class="on"' : "") + ">" + esc(t.name) + "</button>";
    }).join("");
    $("status").textContent = state.status;
    $("status").title = state.status;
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
    var sameMode = document.body.getAttribute("data-layout") === mode;
    document.body.setAttribute("data-layout", mode);
    if (mode === "accordion") { renderAccordion(entries, idx); }
    else if (mode === "columns") { renderColumns(entries, idx); }
    else { renderSidebar(entries, idx); }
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
    if (!item) { return; }
    state.theme = item.getAttribute("data-theme-id");
    setMenu(false);
    draw();
    post({ type: "setTheme", theme: state.theme });
  });
  document.addEventListener("click", function () { setMenu(false); });

  main.addEventListener("click", function (ev) {
    var t = ev.target;
    var dismiss = t.closest("[data-dismiss]");
    if (dismiss) { dismissIds([Number(dismiss.getAttribute("data-dismiss"))], dismiss.closest(".msg,.card,.ci,.it")); return; }
    // A message inside the open conversation opens on click; in a closed
    // tile the click just opens the tile.
    var iopen = t.closest(".acc.sel [data-iopen]");
    if (iopen) { var id = Number(iopen.getAttribute("data-iopen")); post({ type: "open", id: id, clear: [id] }); return; }
    var clr = t.closest("[data-clear]");
    if (clr) { clearSection(clr.getAttribute("data-clear")); return; }
    var pin = t.closest("[data-pin]");
    if (pin) { post({ type: "togglePin", section: pin.getAttribute("data-pin") }); return; }
    var act = t.closest("[data-act]");
    if (act) { if (act.getAttribute("data-act") === "open") { openCurrent(); } else { dismissCurrent(); } return; }
    if (t.closest("[data-low]")) { lowOpen = !lowOpen; draw(); return; }
    var keyed = t.closest("[data-key]");
    if (keyed && keyed.getAttribute("data-key") !== selKey) { selectAnimated(keyed.getAttribute("data-key")); }
  });

  main.addEventListener("dblclick", function (ev) {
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
