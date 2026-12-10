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

  function sectionName(g) {
    if (g.source === "slack") { return "Slack"; }
    if (g.source === "outlook") { return "Outlook"; }
    return "Apps";
  }

  /** Adds section headers before groups in grouped view. */
  function withSections(groups, each) {
    var h = "", last = null;
    var lows = groups.filter(function (g) { return g.low; }).length;
    groups.forEach(function (g) {
      var sec = g.low ? "low" : sectionName(g);
      if (sec !== last) {
        if (g.low) {
          h += '<div class="sec toggle" data-low="1">Low priority &middot; ' + lows + " " + (lowOpen || query ? "&#9662;" : "&#9656;") + "</div>";
        } else {
          h += '<div class="sec">' + (sec === "Apps" ? "" : tile(sec)) + esc(sec) + "</div>";
        }
        last = sec;
      }
      if (!g.low || lowOpen || query) { h += each(g); }
    });
    return h;
  }

  function newestItem(g) { return g.items[g.items.length - 1]; }

  function sidebarRow(g, isSel) {
    var last = newestItem(g);
    return '<div class="row' + (isSel ? " sel" : "") + (g.low ? " low" : "") + '" data-key="g' + esc(g.key) + '">' +
      groupIcon(g) + '<div class="tx2"><span class="nm">' + esc(g.title) + '</span><div class="pv">' + esc(last.title === g.title ? last.body : last.title) + "</div></div>" +
      '<div class="tm">' + esc(when(g.newest_ms)) + "</div>" + badge(g.badge) + "</div>";
  }

  function timelineRow(e, isSel) {
    var title = e.g.source === "slack" && e.g.kind !== "dm" ? e.g.title : (e.g.source === "app" ? e.g.app : e.g.title);
    var pv = e.it.title === title ? e.it.body : e.it.title;
    return '<div class="row' + (isSel ? " sel" : "") + (e.g.low ? " low" : "") + '" data-key="i' + e.it.id + '">' +
      tile(e.g.app, true) + '<div class="tx2"><span class="nm">' + esc(title) + '</span><div class="pv">' + esc(pv) + "</div></div>" +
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
          '<div class="tx2"><div class="who">' + esc(who) + "<span>" + esc(when(it.time_ms)) + '</span><button class="x" data-dismiss="' + it.id + '" title="Dismiss">&times;</button></div><p>' + esc(it.body) + "</p></div></div>";
      });
    } else {
      g.items.slice().reverse().forEach(function (it) {
        var hl = it.id === hlId ? " hl" : "";
        h += '<div class="card' + hl + '" data-item="' + it.id + '"><div class="s"><span class="t">' + esc(it.title || g.app) + '</span><span class="tm">' + esc(when(it.time_ms)) +
          '</span><button class="x" data-dismiss="' + it.id + '" title="Dismiss">&times;</button></div>' + (it.body ? "<p>" + esc(it.body) + "</p>" : "") + "</div>";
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

  function renderAccordion(entries, idx) {
    var h;
    if (state.view === "timeline") {
      h = entries.map(function (e, i) {
        var open = i === idx;
        return '<div class="acc' + (open ? " sel" : "") + '">' + timelineRow(e, false).replace('class="row', 'class="ah') +
          (open ? '<div class="it">' + esc(e.it.body || e.it.title) + "</div>" + actions() : "") + "</div>";
      }).join("");
    } else {
      var cur = entries[idx];
      h = withSections(visibleGroups(), function (g) {
        var open = cur && cur.g.key === g.key;
        var its = open ? g.items.slice().reverse().map(function (it) {
          return '<div class="it"><span class="tm">' + esc(when(it.time_ms)) + "</span>" + esc(g.source === "app" || g.source === "outlook" ? [it.title, it.body].filter(Boolean).join("\n") : it.body) + "</div>";
        }).join("") + actions() : "";
        return '<div class="acc' + (open ? " sel" : "") + (g.low ? " low" : "") + '"><div class="ah" data-key="g' + esc(g.key) + '">' + groupIcon(g) +
          '<div class="nm">' + esc(g.title) + '</div><div class="tm">' + esc(when(g.newest_ms)) + "</div>" + badge(g.badge) + "</div>" + its + "</div>";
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
      var its = e.it ? [e.it] : g.items.slice().reverse();
      return '<div class="col' + (i === idx ? " sel" : "") + (g.low ? " low" : "") + '" data-key="' + esc(e.key) + '"><div class="ch">' + tile(g.app) +
        '<span class="nm">' + esc(g.title) + "</span>" + (e.it ? "" : badge(g.badge)) + '</div><div class="cis">' +
        its.map(function (it) {
          return '<div class="ci"><span class="tm">' + esc(when(it.time_ms)) + "</span>" + esc([it.title === g.title ? "" : it.title, it.body].filter(Boolean).join("\n")) + "</div>";
        }).join("") + "</div></div>";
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
  }

  function renderBar() {
    $("view-grouped").className = state.view === "grouped" ? "on" : "";
    $("view-timeline").className = state.view === "timeline" ? "on" : "";
    var sel = $("theme");
    sel.innerHTML = state.themes.map(function (t) {
      return '<option value="' + esc(t.id) + '"' + (t.id === state.theme ? " selected" : "") + ">" + esc(t.name) + "</option>";
    }).join("");
    $("status").textContent = state.status;
  }

  function draw() {
    applyTheme();
    renderBar();
    var entries = navEntries();
    ensureSelection(entries);
    var idx = selected(entries);
    var mode = layout();
    document.body.setAttribute("data-layout", mode);
    if (mode === "accordion") { renderAccordion(entries, idx); }
    else if (mode === "columns") { renderColumns(entries, idx); }
    else { renderSidebar(entries, idx); }
    var list = $("list"), sel = list && list.querySelector(".sel");
    if (sel && sel.scrollIntoView) { sel.scrollIntoView({ block: "nearest", inline: "nearest" }); }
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
    if (e) { post({ type: "open", id: (e.it || newestItem(e.g)).id }); }
  }

  function dismissCurrent() {
    var e = current();
    if (!e) { return; }
    var entries = navEntries(), idx = selected(entries);
    var next = entries[idx + 1] || entries[idx - 1];
    selKey = next ? next.key : null;
    post({ type: "dismiss", ids: e.it ? [e.it.id] : e.g.items.map(function (it) { return it.id; }) });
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
    if (ev.target && ev.target.tagName === "SELECT") { return; }
    switch (ev.key) {
      case "j": case "ArrowDown": move(1); break;
      case "k": case "ArrowUp": move(-1); break;
      case "Enter": openCurrent(); break;
      case "x": case "Delete": dismissCurrent(); break;
      case "/": search.focus(); search.select(); break;
      case "t": setView(state.view === "grouped" ? "timeline" : "grouped"); break;
      case "Escape": post({ type: "hide" }); break;
      default: return;
    }
    ev.preventDefault();
  });

  search.addEventListener("input", function () { query = search.value.trim().toLowerCase(); draw(); });
  $("view-grouped").addEventListener("click", function () { setView("grouped"); });
  $("view-timeline").addEventListener("click", function () { setView("timeline"); });
  $("theme").addEventListener("change", function () {
    state.theme = this.value;
    post({ type: "setTheme", theme: this.value });
  });

  main.addEventListener("click", function (ev) {
    var t = ev.target;
    var dismiss = t.closest("[data-dismiss]");
    if (dismiss) { post({ type: "dismiss", ids: [Number(dismiss.getAttribute("data-dismiss"))] }); return; }
    var act = t.closest("[data-act]");
    if (act) { if (act.getAttribute("data-act") === "open") { openCurrent(); } else { dismissCurrent(); } return; }
    if (t.closest("[data-low]")) { lowOpen = !lowOpen; draw(); return; }
    var keyed = t.closest("[data-key]");
    if (keyed) { selKey = keyed.getAttribute("data-key"); draw(); }
  });

  main.addEventListener("dblclick", function (ev) {
    if (ev.target.closest("[data-key]")) { openCurrent(); }
  });

  window.addEventListener("resize", draw);

  window.glzn = {
    /** Receives the full state from the backend. */
    update: function (next) {
      // The selection is kept by key; `draw` falls back to the first
      // entry if it no longer exists.
      state = next;
      draw();
    }
  };

  draw();
  post({ type: "ready" });
})();
