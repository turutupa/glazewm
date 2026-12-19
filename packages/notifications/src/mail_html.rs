//! Turns a mail's HTML into a few simple blocks (headings, paragraphs,
//! list items, quotes) of styled text and links, for the full-mail
//! view.
//!
//! Only the structure is kept: no colours, fonts, images, tables or
//! layout. Hidden text (preheaders) is left out, links keep their text
//! and their real target, and the quoted history of a reply is split
//! off. Headings are heading elements, or text clearly larger than the
//! mail's own body text.

use std::collections::HashMap;

use kuchikiki::{iter::NodeEdge, traits::TendrilSink, NodeRef};
use serde::Serialize;

use crate::mail::{is_banner, unwrap_safe_links, QUOTE_START, SIGNATURE};

/// Most blocks kept of one mail.
const MAX_BLOCKS: usize = 600;

/// Most characters of text kept of one mail.
const MAX_CHARS: usize = 20_000;

/// Longest block taken as a heading when it is all bold.
const MAX_BOLD_HEADING_CHARS: usize = 60;

/// Longest block taken as a heading.
const MAX_HEADING_CHARS: usize = 200;

/// Body text size when a mail sets none, in pixels.
const DEFAULT_PX: f32 = 16.0;

/// Size, relative to the body text, from which text is a main heading.
const H1_RATIO: f32 = 1.55;

/// Size, relative to the body text, from which text is a smaller
/// heading.
const H2_RATIO: f32 = 1.2;

/// What a block is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BlockKind {
  /// A main heading.
  H1,
  /// A smaller heading.
  H2,
  /// A paragraph.
  P,
  /// A list item.
  Li,
  /// A quoted passage.
  Quote,
}

/// A run of text with one style.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Span {
  /// The text; `\n` is a line break.
  pub text: String,
  /// Whether it is bold.
  #[serde(skip_serializing_if = "std::ops::Not::not")]
  pub bold: bool,
  /// Whether it is italic.
  #[serde(skip_serializing_if = "std::ops::Not::not")]
  pub italic: bool,
  /// The web link it is, if any.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub href: Option<String>,
}

/// A block of a mail.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Block {
  /// What it is.
  pub kind: BlockKind,
  /// Its text.
  pub spans: Vec<Span>,
}

impl Block {
  /// The block's plain text.
  #[must_use]
  pub fn text(&self) -> String {
    self.spans.iter().map(|span| span.text.as_str()).collect()
  }
}

/// A mail's HTML as blocks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RichBody {
  /// The new text.
  pub blocks: Vec<Block>,
  /// The quoted history.
  pub quoted: Vec<Block>,
  /// Whether a warning line about outside mail was taken out.
  pub external: bool,
}

/// The container a block sits in; a list item wins over a quote.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Container {
  /// The mail's body.
  #[default]
  Body,
  /// A quote (`blockquote`).
  Quote,
  /// A list item (`li`).
  Item,
}

/// The style in effect at a point of the document.
#[derive(Clone, Debug, Default)]
struct Style {
  bold: bool,
  italic: bool,
  href: Option<String>,
  /// Font size in pixels, when the mail sets one.
  px: Option<f32>,
  /// 0: none, 1: `h1`/`h2`, 2: `h3`…`h6`.
  tag_heading: u8,
  container: Container,
}

/// A span with what decides whether its block is a heading.
#[derive(Clone, Debug)]
struct RawSpan {
  span: Span,
  px: Option<f32>,
  tag_heading: u8,
}

/// A block before its kind is decided.
#[derive(Debug)]
struct RawBlock {
  spans: Vec<RawSpan>,
  container: Container,
}

/// Collects blocks while the document is walked.
#[derive(Default)]
struct Builder {
  spans: Vec<RawSpan>,
  blocks: Vec<RawBlock>,
  quoted: Vec<RawBlock>,
  in_history: bool,
  chars: usize,
}

impl Builder {
  /// Adds text in `style`, with whitespace collapsed as HTML does.
  fn text(&mut self, text: &str, style: &Style) {
    if self.chars >= MAX_CHARS {
      return;
    }

    let mut collapsed = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
      if c.is_whitespace() {
        space = true;
      } else {
        if space {
          collapsed.push(' ');
        }
        space = false;
        collapsed.push(c);
      }
    }
    if space {
      collapsed.push(' ');
    }
    if collapsed.is_empty() {
      return;
    }

    self.chars += collapsed.chars().count();
    self.push(RawSpan {
      span: Span {
        text: collapsed,
        bold: style.bold,
        italic: style.italic,
        href: style.href.clone(),
      },
      px: style.px,
      tag_heading: style.tag_heading,
    });
  }

  /// Adds a line break.
  fn line_break(&mut self, style: &Style) {
    if !self.spans.is_empty() {
      self.push(RawSpan {
        span: Span {
          text: "\n".to_string(),
          ..Span::default()
        },
        px: style.px,
        tag_heading: style.tag_heading,
      });
    }
  }

  /// Appends a span, merged into the last one when they look alike.
  fn push(&mut self, raw: RawSpan) {
    if let Some(last) = self.spans.last_mut() {
      let same = last.span.bold == raw.span.bold
        && last.span.italic == raw.span.italic
        && last.span.href == raw.span.href
        && last.px == raw.px
        && last.tag_heading == raw.tag_heading;
      if same {
        last.span.text.push_str(&raw.span.text);
        return;
      }
    }
    self.spans.push(raw);
  }

  /// Ends the current block; `style` is that of the element it belongs
  /// to.
  fn flush(&mut self, style: &Style) {
    let spans = trim_spans(std::mem::take(&mut self.spans));
    if spans.is_empty()
      || self.blocks.len() + self.quoted.len() >= MAX_BLOCKS
    {
      return;
    }

    let text: String =
      spans.iter().map(|raw| raw.span.text.as_str()).collect();
    let first_line = text.lines().next().unwrap_or_default().trim();
    if !self.in_history && QUOTE_START.is_match(first_line) {
      self.in_history = true;
    }

    let block = RawBlock {
      spans,
      container: style.container,
    };
    if self.in_history {
      self.quoted.push(block);
    } else if !SIGNATURE.is_match(text.trim()) {
      self.blocks.push(block);
    }
  }
}

/// Trims a block's spans: blank spans at its ends are dropped, its ends
/// and the spaces around line breaks are trimmed.
fn trim_spans(mut spans: Vec<RawSpan>) -> Vec<RawSpan> {
  let blank = |raw: &RawSpan| raw.span.text.trim().is_empty();
  let start = spans
    .iter()
    .position(|raw| !blank(raw))
    .unwrap_or(spans.len());
  spans.drain(..start);
  while spans.last().is_some_and(blank) {
    spans.pop();
  }

  if let Some(first) = spans.first_mut() {
    first.span.text = first.span.text.trim_start().to_string();
  }
  if let Some(last) = spans.last_mut() {
    last.span.text = last.span.text.trim_end().to_string();
  }
  for raw in &mut spans {
    raw.span.text =
      raw.span.text.replace(" \n", "\n").replace("\n ", "\n");
  }
  spans
}

/// The mail's body text size: the size most of its text has.
fn body_px(blocks: &[RawBlock]) -> f32 {
  let mut chars_by_size: HashMap<u32, usize> = HashMap::new();
  for raw in blocks.iter().flat_map(|block| &block.spans) {
    if let Some(px) = raw.px {
      // Sizes are compared in tenths of a pixel.
      #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "Sizes are small and positive."
      )]
      let key = (px * 10.0).round() as u32;
      *chars_by_size.entry(key).or_default() +=
        raw.span.text.chars().count();
    }
  }
  let unsized_chars: usize = blocks
    .iter()
    .flat_map(|block| &block.spans)
    .filter(|raw| raw.px.is_none())
    .map(|raw| raw.span.text.chars().count())
    .sum();

  match chars_by_size.into_iter().max_by_key(|(_, chars)| *chars) {
    #[allow(clippy::cast_precision_loss, reason = "Sizes are small.")]
    Some((key, chars)) if chars >= unsized_chars => key as f32 / 10.0,
    _ => DEFAULT_PX,
  }
}

/// Decides a block's kind and drops what only served to decide it.
fn finish_block(block: RawBlock, body_px: f32) -> Block {
  let text: String = block
    .spans
    .iter()
    .map(|raw| raw.span.text.as_str())
    .collect();
  let chars = text.chars().count();
  let visible: Vec<&RawSpan> = block
    .spans
    .iter()
    .filter(|raw| !raw.span.text.trim().is_empty())
    .collect();

  // The weakest part decides: a block is a heading only if all of it is.
  let tag = visible.iter().map(|raw| raw.tag_heading).max().unwrap_or(0);
  let tag = if visible.iter().any(|raw| raw.tag_heading == 0) {
    0
  } else {
    tag
  };
  let smallest = visible
    .iter()
    .map(|raw| raw.px.unwrap_or(body_px))
    .fold(f32::INFINITY, f32::min);
  let by_size = if smallest >= body_px * H1_RATIO {
    1
  } else if smallest >= body_px * H2_RATIO {
    2
  } else {
    0
  };
  let all_bold = visible.iter().all(|raw| raw.span.bold);
  let ends_sentence = text.trim_end().ends_with(['.', ',', ';', '!', '?']);
  let one_line = !text.contains('\n');

  let level = match (tag, by_size) {
    (0, level) | (level, 0) => level,
    (tag, size) => tag.min(size),
  };
  let kind = if block.container == Container::Item {
    BlockKind::Li
  } else if block.container == Container::Quote {
    BlockKind::Quote
  } else if level > 0 && chars <= MAX_HEADING_CHARS && one_line {
    if level == 1 {
      BlockKind::H1
    } else {
      BlockKind::H2
    }
  } else if all_bold
    && chars <= MAX_BOLD_HEADING_CHARS
    && !ends_sentence
    && one_line
  {
    BlockKind::H2
  } else {
    BlockKind::P
  };

  // Headings carry their weight in their kind.
  let heading = matches!(kind, BlockKind::H1 | BlockKind::H2);
  Block {
    kind,
    spans: block
      .spans
      .into_iter()
      .map(|raw| Span {
        bold: raw.span.bold && !heading,
        ..raw.span
      })
      .collect(),
  }
}

/// Elements that start and end a block.
const BLOCK_TAGS: &[&str] = &[
  "p",
  "div",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "li",
  "ul",
  "ol",
  "tr",
  "td",
  "th",
  "table",
  "blockquote",
  "section",
  "article",
  "header",
  "footer",
  "center",
  "hr",
  "pre",
  "dd",
  "dt",
  "dl",
  "address",
  "main",
  "nav",
  "aside",
  "figure",
  "figcaption",
];

/// Elements whose content is never shown.
const SKIPPED_TAGS: &[&str] = &[
  "head", "style", "script", "title", "meta", "link", "img", "noscript",
  "svg", "object", "iframe", "template", "button", "input", "select",
  "textarea",
];

/// Element IDs and classes Outlook and Gmail put around a reply's
/// quoted history.
const HISTORY_MARKERS: &[&str] = &[
  "divrplyfwdmsg",
  "appendonsend",
  "gmail_quote",
  "mail-editor-reference-message-container",
];

/// Longest HTML read, in bytes; the rest is left out.
const MAX_HTML_BYTES: usize = 512 * 1024;

/// Deepest element nesting read; the parser slows down with depth, and
/// real mails stay far below this.
const MAX_NESTING: usize = 400;

/// Elements that never close, or whose closing tag may be left out;
/// they are not counted by `nesting`.
const UNCOUNTED_TAGS: &[&str] = &[
  "area", "base", "br", "col", "embed", "hr", "img", "input", "link",
  "meta", "source", "track", "wbr", "p", "li", "td", "th", "tr", "dt",
  "dd", "option", "tbody", "thead", "tfoot", "colgroup",
];

/// Estimates how deeply `html`'s elements nest: opening tags count up,
/// closing tags down, leaving out `UNCOUNTED_TAGS`.
fn nesting(html: &str) -> usize {
  let (mut depth, mut deepest) = (0usize, 0usize);
  for (index, _) in html.match_indices('<') {
    let rest = &html[index + 1..];
    let (closing, rest) = match rest.strip_prefix('/') {
      Some(rest) => (true, rest),
      None => (false, rest),
    };
    let name_len = rest
      .find(|c: char| !(c.is_ascii_alphanumeric() || c == ':' || c == '-'))
      .unwrap_or(rest.len());
    let name = &rest[..name_len];
    if !name.starts_with(|c: char| c.is_ascii_alphabetic())
      || UNCOUNTED_TAGS
        .iter()
        .any(|tag| tag.eq_ignore_ascii_case(name))
    {
      continue;
    }

    if closing {
      depth = depth.saturating_sub(1);
    } else {
      depth += 1;
      deepest = deepest.max(depth);
    }
  }
  deepest
}

/// Whether an element starts the quoted history of earlier mails (a
/// mail program's reply marker, or a cited `blockquote`).
fn starts_history(name: &str, attributes: &kuchikiki::Attributes) -> bool {
  [attributes.get("id"), attributes.get("class")]
    .into_iter()
    .flatten()
    .any(|value| {
      let value = value.to_ascii_lowercase();
      HISTORY_MARKERS.iter().any(|marker| value.contains(marker))
    })
    || (name == "blockquote" && attributes.get("type") == Some("cite"))
}

/// Converts a mail's HTML to blocks.
///
/// Returns `None` when nothing readable is left, or the HTML nests too
/// deeply to read quickly (the plain text is shown then).
#[must_use]
pub fn convert(html: &str) -> Option<RichBody> {
  let mut end = html.len().min(MAX_HTML_BYTES);
  while !html.is_char_boundary(end) {
    end -= 1;
  }
  let html = &html[..end];
  if nesting(html) > MAX_NESTING {
    return None;
  }

  let document = kuchikiki::parse_html().one(html).document_node;
  let mut builder = Builder::default();
  let mut styles = vec![Style::default()];
  let mut skipping: Option<NodeRef> = None;

  for edge in document.traverse() {
    match edge {
      NodeEdge::Start(node) => {
        if skipping.is_some() {
          continue;
        }
        let style = styles.last().cloned().unwrap_or_default();

        if let Some(text) = node.as_text() {
          builder.text(&text.borrow(), &style);
          continue;
        }
        let Some(element) = node.as_element() else {
          continue;
        };

        let name = element.name.local.to_string().to_ascii_lowercase();
        let attributes = element.attributes.borrow();
        let css = attributes
          .get("style")
          .unwrap_or_default()
          .to_ascii_lowercase();
        if SKIPPED_TAGS.contains(&name.as_str()) || is_hidden(&css) {
          skipping = Some(node.clone());
          continue;
        }

        let marker = starts_history(&name, &attributes);
        if BLOCK_TAGS.contains(&name.as_str()) || marker {
          builder.flush(&style);
        }
        if marker {
          builder.in_history = true;
        }
        if name == "br" {
          builder.line_break(&style);
        }

        styles.push(child_style(
          &style,
          &name,
          &css,
          attributes.get("href"),
        ));
      }
      NodeEdge::End(node) => {
        if let Some(skipped) = &skipping {
          if *skipped == node {
            skipping = None;
          }
          continue;
        }
        let Some(element) = node.as_element() else {
          continue;
        };
        let style = styles.pop().unwrap_or_default();
        let name = element.name.local.to_string().to_ascii_lowercase();
        if BLOCK_TAGS.contains(&name.as_str()) {
          builder.flush(&style);
        }
      }
    }
  }
  builder.flush(&Style::default());

  let px = body_px(&builder.blocks);
  let mut body = RichBody {
    blocks: builder
      .blocks
      .into_iter()
      .map(|block| finish_block(block, px))
      .collect(),
    quoted: builder
      .quoted
      .into_iter()
      .map(|block| finish_block(block, px))
      .collect(),
    external: false,
  };

  // Warning lines mail servers put on top.
  while let Some(first) = body.blocks.first() {
    match is_banner(&first.text()) {
      Some(external) => {
        body.external |= external;
        body.blocks.remove(0);
      }
      None => break,
    }
  }

  (!body.blocks.is_empty() || !body.quoted.is_empty()).then_some(body)
}

/// The style inside an element.
fn child_style(
  parent: &Style,
  name: &str,
  css: &str,
  href: Option<&str>,
) -> Style {
  let mut style = parent.clone();
  match name {
    "b" | "strong" => style.bold = true,
    "i" | "em" | "cite" => style.italic = true,
    "h1" | "h2" => style.tag_heading = 1,
    "h3" | "h4" | "h5" | "h6" if style.tag_heading != 1 => {
      style.tag_heading = 2;
    }
    "li" => style.container = Container::Item,
    "blockquote" if style.container != Container::Item => {
      style.container = Container::Quote;
    }
    "a" => {
      style.href =
        href
          .map(|href| unwrap_safe_links(href.trim()))
          .filter(|href| {
            href.starts_with("https://") || href.starts_with("http://")
          });
    }
    _ => {}
  }

  if let Some(weight) = css_value(css, "font-weight") {
    style.bold = weight == "bold"
      || weight == "bolder"
      || weight.parse::<u32>().is_ok_and(|weight| weight >= 600);
  }
  if css_value(css, "font-style").is_some_and(|value| value == "italic") {
    style.italic = true;
  }
  if let Some(px) = css_value(css, "font-size").and_then(font_px) {
    style.px = Some(px);
  }
  style
}

/// Reads a CSS declaration's value from an inline style.
fn css_value<'a>(css: &'a str, property: &str) -> Option<&'a str> {
  css.split(';').find_map(|declaration| {
    let (name, value) = declaration.split_once(':')?;
    (name.trim() == property)
      .then(|| value.trim().trim_end_matches("!important").trim())
  })
}

/// A CSS font size in pixels; relative sizes count against 16px.
fn font_px(value: &str) -> Option<f32> {
  let number =
    |suffix: &str| value.strip_suffix(suffix)?.trim().parse::<f32>().ok();
  let px = number("px")
    .or_else(|| number("pt").map(|pt| pt * 4.0 / 3.0))
    .or_else(|| number("rem").map(|em| em * DEFAULT_PX))
    .or_else(|| number("em").map(|em| em * DEFAULT_PX))
    .or_else(|| number("%").map(|percent| percent * DEFAULT_PX / 100.0))
    .or(match value {
      "xx-large" => Some(32.0),
      "x-large" => Some(24.0),
      "large" => Some(18.0),
      "medium" => Some(16.0),
      "small" => Some(13.0),
      _ => None,
    })?;
  (px.is_finite() && px > 0.0).then_some(px)
}

/// Whether an inline style hides the element (mails hide a preview
/// line, "preheader", this way).
fn is_hidden(css: &str) -> bool {
  let squashed: String =
    css.chars().filter(|c| !c.is_whitespace()).collect();
  let zero = |property: &str| {
    css_value(&squashed, property).is_some_and(|value| {
      value
        .trim_end_matches("px")
        .trim_end_matches("pt")
        .parse::<f32>()
        .is_ok_and(|number| number == 0.0)
    })
  };
  css_value(&squashed, "display") == Some("none")
    || css_value(&squashed, "visibility") == Some("hidden")
    || css_value(&squashed, "mso-hide") == Some("all")
    || zero("max-height")
    || zero("font-size")
    || zero("opacity")
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The blocks' kinds and texts.
  fn shape(blocks: &[Block]) -> Vec<(BlockKind, String)> {
    blocks
      .iter()
      .map(|block| (block.kind, block.text()))
      .collect()
  }

  #[test]
  fn keeps_structure_without_decoration() {
    let html = r#"<html><head><style>p{color:red}</style><title>T</title></head><body>
      <div style="display:none">Preview text</div>
      <table><tr><td><img src="logo.png" alt="Example Co"></td></tr>
      <tr><td style="font-size:28px;color:#76b900">Product update: server retirement</td></tr>
      <tr><td style="font-size:16px"><p>Dear user,</p>
      <p>We retire the server on <b>December 31</b>. Check the
         <a href="https://eur01.safelinks.protection.outlook.com/?url=https%3A%2F%2Fdocs.example.com%2Fguide&amp;data=1">migration guide</a>
         first.</p>
      <h3>Steps</h3>
      <ul><li>Log in</li><li>Move <i>your</i> data</li></ul>
      <p>Thanks,<br>The team</p></td></tr></table></body></html>"#;

    let body = convert(html).expect("blocks");
    assert_eq!(
      shape(&body.blocks),
      [
        (BlockKind::H1, "Product update: server retirement".into()),
        (BlockKind::P, "Dear user,".into()),
        (
          BlockKind::P,
          "We retire the server on December 31. Check the migration guide first."
            .into()
        ),
        (BlockKind::H2, "Steps".into()),
        (BlockKind::Li, "Log in".into()),
        (BlockKind::Li, "Move your data".into()),
        (BlockKind::P, "Thanks,\nThe team".into()),
      ]
    );

    let link = body.blocks[2]
      .spans
      .iter()
      .find(|span| span.href.is_some())
      .expect("link");
    assert_eq!(link.text, "migration guide");
    assert_eq!(
      link.href.as_deref(),
      Some("https://docs.example.com/guide")
    );
    assert!(body.blocks[2]
      .spans
      .iter()
      .any(|span| span.bold && span.text == "December 31"));
    assert_eq!(body.quoted, Vec::new());
  }

  #[test]
  fn headings_are_judged_against_the_body_size() {
    // Big body text: only clearly bigger text is a heading.
    let html = "<div style='font-size:18px'><p>One short line.</p>\
      <p>Another line of text</p><p>And a third, longer line of body text here.</p></div>\
      <div style='font-size:30px'>Real heading</div>";
    let body = convert(html).expect("blocks");
    let kinds: Vec<BlockKind> =
      body.blocks.iter().map(|block| block.kind).collect();
    assert_eq!(
      kinds,
      [BlockKind::P, BlockKind::P, BlockKind::P, BlockKind::H1]
    );
  }

  #[test]
  fn splits_off_the_quoted_history() {
    let html = r#"<div>Sounds good.</div><div>Sam</div>
      <div id="appendonsend"></div><hr>
      <div id="divRplyFwdMsg"><b>From:</b> Ann Example<br><b>Sent:</b> Monday</div>
      <div>Earlier text</div>"#;
    let body = convert(html).expect("blocks");
    assert_eq!(
      shape(&body.blocks),
      [
        (BlockKind::P, "Sounds good.".into()),
        (BlockKind::P, "Sam".into())
      ]
    );
    assert_eq!(body.quoted.len(), 2);

    let plain_history = "<p>Yes.</p><p>From: Ann Example</p><p>Old</p>";
    let body = convert(plain_history).expect("blocks");
    assert_eq!(shape(&body.blocks), [(BlockKind::P, "Yes.".into())]);
    assert_eq!(body.quoted.len(), 2);
  }

  #[test]
  fn takes_out_warning_lines() {
    let html = "<table><tr><td>You don't often get email from a@example.com. \
      <a href=\"https://aka.ms/x\">Learn why this is important</a></td></tr></table>\
      <p>External email: Use caution opening links or attachments</p><p>Hello</p>";
    let body = convert(html).expect("blocks");
    assert_eq!(shape(&body.blocks), [(BlockKind::P, "Hello".into())]);
    assert!(body.external);
  }

  #[test]
  fn refuses_unsafe_links_and_bold_sentences_stay_paragraphs() {
    let html = "<p><a href=\"javascript:alert(1)\">click</a></p>\
      <p><b>This whole sentence is bold.</b></p><p><b>Next steps</b></p>";
    let body = convert(html).expect("blocks");
    assert_eq!(body.blocks[0].spans[0].href, None);
    assert_eq!(body.blocks[1].kind, BlockKind::P);
    assert_eq!(body.blocks[2].kind, BlockKind::H2);
  }

  #[test]
  fn empty_or_hidden_mails_have_no_blocks() {
    assert_eq!(convert(""), None);
    assert_eq!(
      convert("<div style='display: none'>Hidden</div><img src=x>"),
      None
    );
    assert_eq!(convert("<span style='font-size:0px'>Hidden</span>"), None);
  }

  #[test]
  fn big_and_deep_mails_are_bounded() {
    let deep =
      format!("{}text{}", "<div>".repeat(20_000), "</div>".repeat(20_000));
    let wide = "<p>word word word</p>".repeat(50_000);
    let started = std::time::Instant::now();
    assert_eq!(convert(&deep), None, "too deep: plain text instead");
    let body = convert(&wide).expect("blocks");
    assert!(body.blocks.len() <= MAX_BLOCKS);
    let chars: usize = body
      .blocks
      .iter()
      .map(|block| block.text().chars().count())
      .sum();
    assert!(chars <= MAX_CHARS + 100);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
  }

  #[test]
  fn estimates_nesting() {
    assert_eq!(
      nesting("<div><div><br><img src=x><p>a<p>b</div></div>"),
      2
    );
    assert_eq!(
      nesting("<table><tr><td><table><tr><td>x</td></tr></table>"),
      2
    );
    assert_eq!(nesting("a < b and <3 </>"), 0);
    let lines = "<br>".repeat(5_000);
    assert!(
      convert(&format!("<div>{lines}text</div>")).is_some(),
      "many breaks"
    );
    let deep_enough =
      format!("{}x{}", "<div>".repeat(300), "</div>".repeat(300));
    assert!(convert(&deep_enough).is_some());
  }

  #[test]
  fn reads_font_sizes() {
    assert_eq!(font_px("24px"), Some(24.0));
    assert_eq!(font_px("15pt"), Some(20.0));
    assert_eq!(font_px("1.5em"), Some(24.0));
    assert_eq!(font_px("x-large"), Some(24.0));
    assert_eq!(font_px("-3px"), None);
    assert_eq!(font_px("calc(1px)"), None);
    assert_eq!(
      css_value("color:red; font-size : 20px !important", "font-size"),
      Some("20px")
    );
  }
}
