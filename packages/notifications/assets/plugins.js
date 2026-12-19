// Per-app plugins: how an app's notifications are split into sender and
// text, formatted and acted on. `app.js` asks `GlznPlugins.for(group)`
// and falls back to the generic plugin. Every plugin returns HTML built
// from escaped text only.
//
// A plugin is `{ id, match(g), message(g, it), format(text, ctx),
// chat, note(g) }`:
// - `message` returns `{ who, text, subject }` for one item;
// - `format` turns message text into HTML (`ctx.esc` escapes,
//   `ctx.me` lists the user's names, `ctx.emoji` replaces shortcodes);
// - `chat` draws items as chat messages (else as cards);
// - `note` is an optional line under the conversation title.
(function () {
  "use strict";

  var plugins = [];

  /** Escapes regular expression characters. */
  function reEsc(s) { return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"); }

  /**
   * Applies `rules` (`[regex, replace(match) -> html]`) to `text` in one
   * pass, escaping everything between matches. Earlier rules win where
   * matches overlap.
   */
  function tokenize(text, rules, esc) {
    var out = "", i = 0;
    while (i < text.length) {
      var best = null;
      rules.forEach(function (rule) {
        rule[0].lastIndex = i;
        var m = rule[0].exec(text);
        if (m && m[0].length && (!best || m.index < best.m.index)) { best = { m: m, rule: rule }; }
      });
      if (!best) { out += esc(text.slice(i)); break; }
      out += esc(text.slice(i, best.m.index)) + best.rule[1](best.m);
      i = best.m.index + best.m[0].length;
    }
    return out;
  }

  /** Turns a line of the form "… 1. a 2. b 3. c" into a lead-in and
   *  list items, when the numbers run 1, 2, 3… Returns null otherwise. */
  function inlineList(line) {
    var parts = line.split(/(?:^|\s)(\d{1,2})[.)]\s+/);
    // `split` with a capture gives [lead, "1", a, "2", b, …].
    if (parts.length < 5) { return null; }
    for (var n = 1, k = 1; k < parts.length; k += 2, n++) {
      if (Number(parts[k]) !== n) { return null; }
    }
    var items = [];
    for (var j = 2; j < parts.length; j += 2) { items.push(parts[j].trim()); }
    return { lead: parts[0].trim(), items: items };
  }

  /** Splits text into blocks: code fences, quotes, lists and paragraphs. */
  function blocks(text) {
    var out = [], lines = text.split("\n"), i = 0;
    while (i < lines.length) {
      var line = lines[i];
      if (/^\s*```/.test(line)) {
        var code = [line.replace(/^\s*```/, "")];
        i++;
        while (i < lines.length && !/```\s*$/.test(lines[i])) { code.push(lines[i]); i++; }
        if (i < lines.length) { code.push(lines[i].replace(/```\s*$/, "")); i++; }
        out.push({ kind: "code", text: code.join("\n").replace(/^\n+|\n+$/g, "") });
        continue;
      }
      if (/^\s*(?:>|&gt;)\s?/.test(line)) {
        var q = [];
        while (i < lines.length && /^\s*(?:>|&gt;)\s?/.test(lines[i])) { q.push(lines[i].replace(/^\s*(?:>|&gt;)\s?/, "")); i++; }
        out.push({ kind: "quote", text: q.join("\n") });
        continue;
      }
      if (/^\s*(?:[-*•◦]|\d{1,2}[.)])\s+/.test(line)) {
        var items = [], ordered = /^\s*\d/.test(line);
        while (i < lines.length && /^\s*(?:[-*•◦]|\d{1,2}[.)])\s+/.test(lines[i])) {
          items.push(lines[i].replace(/^\s*(?:[-*•◦]|\d{1,2}[.)])\s+/, ""));
          i++;
        }
        out.push({ kind: ordered ? "ol" : "ul", items: items });
        continue;
      }
      var list = inlineList(line);
      if (list) {
        if (list.lead) { out.push({ kind: "p", text: list.lead }); }
        out.push({ kind: "ol", items: list.items });
      } else if (line.trim()) {
        out.push({ kind: "p", text: line });
      }
      i++;
    }
    return out;
  }

  /** Renders blocks with `inline` for their text. */
  function renderBlocks(text, inline, esc) {
    return blocks(text).map(function (b) {
      if (b.kind === "code") { return '<pre class="code">' + esc(b.text) + "</pre>"; }
      if (b.kind === "quote") { return '<blockquote>' + inline(b.text).replace(/\n/g, "<br>") + "</blockquote>"; }
      if (b.kind === "ol" || b.kind === "ul") {
        return "<" + b.kind + ">" + b.items.map(function (t) { return "<li>" + inline(t) + "</li>"; }).join("") + "</" + b.kind + ">";
      }
      return '<p class="ln">' + inline(b.text) + "</p>";
    }).join("");
  }

  /** Rules shared by chat apps: code, links, mentions, channels and
   *  Slack-style emphasis. */
  function chatRules(ctx) {
    var me = (ctx.me || []).filter(Boolean);
    var meRe = me.length ? new RegExp("^@?(?:" + me.map(reEsc).join("|") + ")$", "i") : null;
    var mentionHtml = function (name) {
      var mine = meRe && meRe.test(name.replace(/^@/, ""));
      return '<span class="men' + (mine ? " me" : "") + '">' + ctx.esc(name) + "</span>";
    };
    var rules = [
      [/`([^`\n]+)`/g, function (m) { return "<code>" + ctx.esc(m[1]) + "</code>"; }],
      [/\bhttps?:\/\/[^\s<>()]+[^\s<>().,;:!?'"]/g, function (m) {
        return '<a class="lnk" href="#" data-url="' + ctx.esc(m[0]) + '" title="' + ctx.esc(m[0]) + '">' + ctx.esc(m[0].replace(/^https?:\/\/(www\.)?/, "")) + "</a>";
      }],
      [/@(?:here|channel|everyone)\b/g, function (m) { return '<span class="men all">' + ctx.esc(m[0]) + "</span>"; }],
      // "@First Last" (up to three capitalised words) or "@handle".
      [/@(?:[A-Z][\w'’-]*(?: [A-Z][\w'’-]*){0,2}|[\w.-]{2,40}\w)/g, function (m) { return mentionHtml(m[0]); }],
      [/(^|[\s(])#([a-z0-9][a-z0-9._-]{1,79})/g, function (m) {
        return m[1] + '<span class="chn">#' + ctx.esc(m[2]) + "</span>";
      }],
      [/(^|[\s(])\*([^*\n]+)\*(?=[\s).,;:!?]|$)/g, function (m) { return m[1] + "<b>" + ctx.esc(m[2]) + "</b>"; }],
      [/(^|[\s(])_([^_\n]+)_(?=[\s).,;:!?]|$)/g, function (m) { return m[1] + "<i>" + ctx.esc(m[2]) + "</i>"; }],
      [/(^|[\s(])~([^~\n]+)~(?=[\s).,;:!?]|$)/g, function (m) { return m[1] + "<s>" + ctx.esc(m[2]) + "</s>"; }]
    ];
    // Plain mentions of the user's names (no @) are highlighted too.
    if (me.length) {
      rules.push([new RegExp("\\b(?:" + me.map(reEsc).join("|") + ")\\b", "gi"), function (m) {
        return '<span class="men me">' + ctx.esc(m[0]) + "</span>";
      }]);
    }
    return rules;
  }

  /** Formats chat text: blocks, then the inline rules, then emoji. */
  function formatChat(text, ctx) {
    var rules = chatRules(ctx);
    var inline = function (t) { return ctx.emoji(tokenize(t, rules, ctx.esc)); };
    return renderBlocks(text, inline, ctx.esc);
  }

  /** Whether `text` mentions one of the user's names. */
  function mentionsMe(text, me) {
    me = (me || []).filter(Boolean);
    if (!me.length || !text) { return false; }
    return new RegExp("(?:^|[^\\w])@?(?:" + me.map(reEsc).join("|") + ")\\b", "i").test(text);
  }

  var GENERIC = {
    id: "generic",
    chat: false,
    match: function () { return true; },
    message: function (g, it) { return { who: "", subject: it.title, text: it.body }; },
    format: function (text, ctx) {
      return renderBlocks(text, function (t) {
        return ctx.emoji(tokenize(t, chatRules({ esc: ctx.esc, me: ctx.me, emoji: ctx.emoji }).slice(0, 2), ctx.esc));
      }, ctx.esc);
    }
  };

  /** Slack: "Name: text" in channels and group chats, the person in a
   *  DM; Slack's formatting, mentions and channels. */
  var SLACK = {
    id: "slack",
    chat: true,
    match: function (g) { return g.source === "slack"; },
    message: function (g, it) {
      var text = it.body || it.title;
      var m = /^([^:\n]{1,60}):[ \t]+/.exec(text);
      if (m && /\S/.test(text.slice(m[0].length))) { return { who: m[1].trim(), text: text.slice(m[0].length) }; }
      if (g.kind === "dm") { return { who: g.title, text: text }; }
      return { who: "", text: text };
    },
    format: formatChat,
    note: function () { return "Only messages that notified you"; }
  };

  /** Longest link text shown before it is shortened with "…". */
  var LINK_CHARS = 48;

  /** A link's text: no scheme or "www.", shortened when long. */
  function linkLabel(url) {
    var s = url.replace(/^https?:\/\/(www\.)?/, "").replace(/\/$/, "");
    return s.length > LINK_CHARS ? s.slice(0, LINK_CHARS - 1) + "…" : s;
  }

  /** A link's site, for the chip Outlook's "text <link>" becomes. */
  function linkHost(url) {
    var m = /^https?:\/\/(?:www\.)?([^\/?#:]+)/i.exec(url);
    return m ? m[1] : linkLabel(url);
  }

  /** A link the page opens in the browser. */
  function linkHtml(url, label, cls, esc) {
    return '<a class="lnk' + (cls ? " " + cls : "") + '" href="#" data-url="' + esc(url) + '" title="' + esc(url) + '">' + esc(label) + "</a>";
  }

  /**
   * Formats the plain text of a full email (Outlook's text form of a
   * mail): a linked text's `<link>` becomes a small chip with the link's
   * site, an address's `<mailto:…>` is dropped, long links are
   * shortened, and capitalised labels ("IMPORTANT:") and headings are
   * bold.
   */
  function formatMail(text, ctx) {
    var me = (ctx.me || []).filter(Boolean);
    var rules = [
      // "site.com <https://site.com/…>": the site's name becomes the link.
      [/([\w-]+(?:\.[\w-]+)+)\s*<(https?:\/\/[^\s<>]+)>/g, function (m) {
        var host = linkHost(m[2]).toLowerCase(), word = m[1].toLowerCase();
        if (host === word || host.endsWith("." + word) || word.endsWith("." + host)) { return linkHtml(m[2], m[1], "", ctx.esc); }
        return ctx.esc(m[1]) + " " + linkHtml(m[2], linkHost(m[2]) + " ↗", "chiplink", ctx.esc);
      }],
      [/\s*<(https?:\/\/[^\s<>]+)>/g, function (m) { return " " + linkHtml(m[1], linkHost(m[1]) + " ↗", "chiplink", ctx.esc); }],
      [/\s*<mailto:[^\s<>]+>/g, function () { return ""; }],
      [/\bhttps?:\/\/[^\s<>()]+[^\s<>().,;:!?'"]/g, function (m) { return linkHtml(m[0], linkLabel(m[0]), "", ctx.esc); }],
      [/^[A-Z][A-Z0-9 &\/'’-]{1,60}[A-Z0-9]$/g, function (m) { return '<b class="mhead">' + ctx.esc(m[0]) + "</b>"; }],
      [/^[A-Z][A-Z0-9 &\/'’-]{1,40}:/g, function (m) { return "<b>" + ctx.esc(m[0]) + "</b>"; }],
      [/(^|[\s(])\*([^*\n]+)\*(?=[\s).,;:!?]|$)/g, function (m) { return m[1] + "<b>" + ctx.esc(m[2]) + "</b>"; }]
    ];
    if (me.length) {
      rules.push([new RegExp("\\b(?:" + me.map(reEsc).join("|") + ")\\b", "gi"), function (m) {
        return '<span class="men me">' + ctx.esc(m[0]) + "</span>";
      }]);
    }
    return renderBlocks(text, function (t) { return tokenize(t, rules, ctx.esc); }, ctx.esc);
  }

  /** Escapes text and marks the user's own names in it. */
  function markMe(text, ctx) {
    var me = (ctx.me || []).filter(Boolean);
    if (!me.length) { return ctx.esc(text); }
    return tokenize(text, [[new RegExp("\\b(?:" + me.map(reEsc).join("|") + ")\\b", "gi"), function (m) {
      return '<span class="men me">' + ctx.esc(m[0]) + "</span>";
    }]], ctx.esc);
  }

  /** One span of a mail block: its text, bold or italic, or a link. */
  function spanHtml(s, ctx) {
    var html;
    if (s.href) {
      var label = /^\s*(https?:\/\/|www\.)/i.test(s.text) ? linkLabel(s.text.trim()) : s.text;
      html = linkHtml(s.href, label, "", ctx.esc);
    } else {
      html = markMe(s.text, ctx).replace(/\n/g, "<br>");
    }
    if (s.bold) { html = "<b>" + html + "</b>"; }
    if (s.italic) { html = "<i>" + html + "</i>"; }
    return html;
  }

  /**
   * Renders a full email's blocks (from its HTML form): headings,
   * paragraphs, lists and quotes, with real link text and no other
   * decoration.
   */
  function formatMailBlocks(blocks, ctx) {
    var out = "", list = false;
    blocks.forEach(function (b) {
      var inner = b.spans.map(function (s) { return spanHtml(s, ctx); }).join("");
      if (b.kind === "li") {
        if (!list) { out += "<ul>"; list = true; }
        out += "<li>" + inner + "</li>";
        return;
      }
      if (list) { out += "</ul>"; list = false; }
      if (b.kind === "h1" || b.kind === "h2") {
        out += '<div class="m' + b.kind + '">' + inner + "</div>";
      } else if (b.kind === "quote") {
        out += "<blockquote>" + inner + "</blockquote>";
      } else {
        out += '<p class="ln">' + inner + "</p>";
      }
    });
    return list ? out + "</ul>" : out;
  }

  /** Outlook: a mail conversation (one subject) is a card per mail
   *  with its sender; reminders are a meeting, its time and place. */
  var OUTLOOK = {
    id: "outlook",
    chat: false,
    match: function (g) { return g.source === "outlook"; },
    message: function (g, it) {
      if (it.sender) { return { who: it.sender, subject: "", text: it.body }; }
      return { who: "", subject: it.title, text: it.body };
    },
    format: function (text, ctx) { return GENERIC.format(text, ctx); },
    note: function (g) {
      if (g.sub !== "Mail" || g.items.length < 2) { return ""; }
      return g.items.length + " emails from " + g.people.join(", ");
    }
  };

  /** Microsoft Teams: like Slack, sender first. */
  var TEAMS = {
    id: "teams",
    chat: true,
    match: function (g) { return /teams/i.test(g.aumid) || /^microsoft teams/i.test(g.app); },
    message: function (g, it) { return { who: it.title, text: it.body }; },
    format: formatChat
  };

  plugins.push(SLACK, OUTLOOK, TEAMS);

  window.GlznPlugins = {
    /** Adds a plugin; later ones are tried first. */
    register: function (plugin) { plugins.unshift(plugin); },
    /** Returns the plugin for a group. */
    for: function (g) {
      for (var i = 0; i < plugins.length; i++) { if (plugins[i].match(g)) { return plugins[i]; } }
      return GENERIC;
    },
    mentionsMe: mentionsMe,
    // For tests.
    _blocks: blocks,
    _inlineList: inlineList,
    _tokenize: tokenize,
    formatMail: formatMail,
    formatMailBlocks: formatMailBlocks
  };
})();
