//! How a message body reads: Pango markup for the timeline and plain
//! previews for quotes, notifications and the pinned list.
//!
//! XEP-0245 `/me` bodies read as "* Name action", in italics in the
//! timeline. The action keeps its clickable links; the body carries no
//! other markup the core exposes.

use gtk::glib::markup_escape_text;
use jid::BareJid;
use waddle_xmpp_core::xmpp_uri::bare_jid_of_xmpp_uri;

use crate::composer::{me_action, ME_PREFIX};
use crate::markup::{self, Span, Style};

/// The body as Pango markup, with its web links clickable.
pub fn body_markup(body: &str) -> String {
    let mut markup = String::with_capacity(body.len());
    let mut rest = body;
    while !rest.is_empty() {
        let word_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (word, after) = rest.split_at(word_end);
        let space_end = after
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(after.len());
        let (space, after) = after.split_at(space_end);
        // Trailing punctuation usually ends the sentence, not the link.
        let link_end = word
            .trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '\'', '"'])
            .len();
        let (link, trailing) = word.split_at(link_end);
        let is_link = (link.starts_with("https://") || link.starts_with("http://"))
            && url::Url::parse(link).is_ok();
        if is_link {
            let escaped = markup_escape_text(link);
            markup.push_str(&format!("<a href=\"{escaped}\">{escaped}</a>"));
            markup.push_str(&markup_escape_text(trailing));
        } else {
            markup.push_str(&markup_escape_text(word));
        }
        markup.push_str(&markup_escape_text(space));
        rest = after;
    }
    markup
}

/// A body as Pango markup: an XEP-0245 action as italic "* sender action",
/// anything else as written.
pub fn message_markup(sender: &str, body: &str) -> String {
    match me_action(body) {
        Some(action) => format!(
            "<i>* {} {}</i>",
            markup_escape_text(sender),
            body_markup(action)
        ),
        None => body_markup(body),
    }
}

/// A body as Pango markup with its XEP-0394 spans drawn: bold, italic,
/// strikethrough, monospace code, code blocks and quotes, and Waddle's
/// link spans, and mentions: a person's reads `@` and the display name
/// `name_of` gives for their JID (else the localpart), `@everyone` /
/// `@here` as written. Every piece of text is escaped; only the tags below
/// are ever emitted. Spans are clamped to the body, and without any this
/// is [`message_markup`].
pub fn styled_markup(
    sender: &str,
    body: &str,
    spans: &[Span],
    name_of: &dyn Fn(&BareJid) -> Option<String>,
) -> String {
    if spans.is_empty() {
        return message_markup(sender, body);
    }
    match me_action(body) {
        Some(action) => format!(
            "<i>* {} {}</i>",
            markup_escape_text(sender),
            render(action, &action_spans(body, spans), name_of)
        ),
        None => render(body, spans, name_of),
    }
}

/// An action body's spans, moved onto the action after the `/me ` prefix.
fn action_spans(body: &str, spans: &[Span]) -> Vec<Span> {
    let prefix = ME_PREFIX.chars().count();
    markup::without_fallback(
        spans.to_vec(),
        body.chars().count(),
        Some((0, u32::try_from(prefix).unwrap_or(0))),
    )
}

const BOLD: u8 = 1;
const ITALIC: u8 = 2;
const STRIKE: u8 = 4;
const CODE: u8 = 8;
const BLOCK: u8 = 16;
const QUOTE: u8 = 32;
const MENTION: u8 = 64;

/// A span's link target, only for web addresses.
fn web_link(uri: Option<&str>) -> Option<&str> {
    uri.filter(|uri| url::Url::parse(uri).is_ok_and(|url| matches!(url.scheme(), "http" | "https")))
}

/// How a mention of `jid` reads.
fn mention_label(jid: &BareJid, name_of: &dyn Fn(&BareJid) -> Option<String>) -> String {
    let name = name_of(jid).unwrap_or_else(|| {
        jid.node()
            .map_or_else(|| jid.to_string(), ToString::to_string)
    });
    format!("@{name}")
}

fn render(body: &str, spans: &[Span], name_of: &dyn Fn(&BareJid) -> Option<String>) -> String {
    let chars: Vec<char> = body.chars().collect();
    let mut flags = vec![0u8; chars.len()];
    // Text drawn in place of a mention's range, at its first character.
    let mut labels: Vec<Option<String>> = vec![None; chars.len()];
    let mut links: Vec<Option<&str>> = vec![None; chars.len()];
    let mut hidden = vec![false; chars.len()];
    let mut bars = vec![false; chars.len()];
    for span in spans {
        let end = span.end.min(chars.len());
        if span.start >= end {
            continue;
        }
        let range = span.start..end;
        let bit = match span.style {
            Style::Bold => BOLD,
            Style::Italic => ITALIC,
            Style::Strikethrough => STRIKE,
            Style::Code => CODE,
            Style::CodeBlock => CODE | BLOCK,
            Style::Blockquote => QUOTE,
            Style::Link => {
                if let Some(uri) = web_link(span.uri.as_deref()) {
                    for link in &mut links[range.clone()] {
                        link.get_or_insert(uri);
                    }
                }
                0
            }
            Style::Mention => {
                if let Some(jid) = span.uri.as_deref().and_then(bare_jid_of_xmpp_uri) {
                    labels[span.start] = Some(mention_label(&jid, name_of));
                    for hide in &mut hidden[span.start + 1..end] {
                        *hide = true;
                    }
                }
                MENTION
            }
        };
        for flag in &mut flags[range.clone()] {
            *flag |= bit;
        }
        if span.style == Style::Blockquote {
            // Receivers strip the `>` markers the sender left in the body.
            for at in range.clone() {
                if (at == span.start || chars[at - 1] == '\n') && chars[at] == '>' {
                    hidden[at] = true;
                    bars[at] = true;
                    if at + 1 < end && chars[at + 1] == ' ' {
                        hidden[at + 1] = true;
                    }
                }
            }
        }
    }
    let mut out = String::with_capacity(body.len());
    let mut run = String::new();
    let mut current = (0u8, None);
    for (at, &character) in chars.iter().enumerate() {
        if bars[at] {
            flush(&mut out, &mut run, current);
            out.push_str("<span alpha=\"50%\">\u{258e} </span>");
        }
        if hidden[at] {
            continue;
        }
        let key = (flags[at], links[at]);
        if key != current {
            flush(&mut out, &mut run, current);
            current = key;
        }
        match &labels[at] {
            Some(label) => run.push_str(label),
            None => run.push(character),
        }
    }
    flush(&mut out, &mut run, current);
    out
}

/// Close the pending run in the tags its flags name.
fn flush(out: &mut String, run: &mut String, (flags, link): (u8, Option<&str>)) {
    if run.is_empty() {
        return;
    }
    let text = std::mem::take(run);
    let mut open = String::new();
    let mut close = String::new();
    let mut wrap = |start: &str, end: &str| {
        open.push_str(start);
        close.insert_str(0, end);
    };
    if flags & QUOTE != 0 {
        wrap("<span alpha=\"80%\">", "</span>");
    }
    if flags & BLOCK != 0 {
        wrap("<span background=\"#808080\" bgalpha=\"20%\">", "</span>");
    }
    if flags & MENTION != 0 {
        wrap(
            "<span weight=\"bold\" background=\"#0f4376\" bgalpha=\"16%\">",
            "</span>",
        );
    }
    if flags & BOLD != 0 {
        wrap("<b>", "</b>");
    }
    if flags & ITALIC != 0 {
        wrap("<i>", "</i>");
    }
    if flags & STRIKE != 0 {
        wrap("<s>", "</s>");
    }
    if flags & CODE != 0 {
        wrap("<tt>", "</tt>");
    }
    let inner = match link {
        Some(uri) => format!(
            "<a href=\"{}\">{}</a>",
            markup_escape_text(uri),
            markup_escape_text(&text)
        ),
        None if flags & CODE != 0 => markup_escape_text(&text).to_string(),
        None => body_markup(&text),
    };
    out.push_str(&open);
    out.push_str(&inner);
    out.push_str(&close);
}

/// A body as plain text for a quote, notification or list: an action reads
/// "* sender action" rather than showing the `/me` command, and a mention
/// reads as in [`styled_markup`]. Other spans are not drawn.
pub fn preview(
    sender: &str,
    body: &str,
    spans: &[Span],
    name_of: &dyn Fn(&BareJid) -> Option<String>,
) -> String {
    match me_action(body) {
        Some(action) => format!(
            "* {sender} {}",
            plain(action, &action_spans(body, spans), name_of)
        ),
        None => plain(body, spans, name_of),
    }
}

/// `body` with each mention of a person drawn as its label.
fn plain(body: &str, spans: &[Span], name_of: &dyn Fn(&BareJid) -> Option<String>) -> String {
    let mentions: Vec<(usize, usize, BareJid)> = spans
        .iter()
        .filter(|span| span.style == Style::Mention)
        .filter_map(|span| {
            let jid = span.uri.as_deref().and_then(bare_jid_of_xmpp_uri)?;
            Some((span.start, span.end, jid))
        })
        .collect();
    let mut out = String::with_capacity(body.len());
    for (at, character) in body.chars().enumerate() {
        match mentions
            .iter()
            .find(|(start, end, _)| (*start..*end).contains(&at))
        {
            Some((start, _, jid)) if *start == at => out.push_str(&mention_label(jid, name_of)),
            Some(_) => {}
            None => out.push(character),
        }
    }
    out
}

/// A preview on one line, cut to `limit` characters.
pub fn one_line(text: &str, limit: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= limit {
        return flat;
    }
    let mut cut: String = flat.chars().take(limit).collect();
    cut.push('\u{2026}');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_read_as_italic_sender_and_action() {
        assert_eq!(
            message_markup("Ann", "/me waves at <everyone>"),
            "<i>* Ann waves at &lt;everyone&gt;</i>"
        );
    }

    #[test]
    fn actions_keep_their_links_clickable() {
        let markup = message_markup("Ann", "/me shares https://waddle.social/x.");
        assert_eq!(
            markup,
            "<i>* Ann shares <a href=\"https://waddle.social/x\">https://waddle.social/x</a>.</i>"
        );
    }

    #[test]
    fn the_sender_cannot_inject_markup() {
        assert_eq!(
            message_markup("<b>x</b>", "/me nods"),
            "<i>* &lt;b&gt;x&lt;/b&gt; nods</i>"
        );
    }

    #[test]
    fn ordinary_bodies_are_not_italic() {
        assert_eq!(message_markup("Ann", "hello & bye"), "hello &amp; bye");
        assert_eq!(message_markup("Ann", "/meshrugs"), "/meshrugs");
        assert_eq!(message_markup("Ann", "/ME waves"), "/ME waves");
    }

    fn nobody(_: &BareJid) -> Option<String> {
        None
    }

    fn span(style: Style, start: usize, end: usize) -> Span {
        Span {
            style,
            start,
            end,
            uri: None,
        }
    }

    #[test]
    fn spans_draw_as_tags_and_escape_every_character() {
        let spans = [span(Style::Bold, 0, 4), span(Style::Code, 8, 12)];
        assert_eq!(
            styled_markup("Ann", "<b>x & y <i>z", &spans, &nobody),
            "<b>&lt;b&gt;x</b> &amp; y<tt> &lt;i&gt;</tt>z"
        );
    }

    #[test]
    fn spans_past_the_body_are_clamped_and_empty_ones_ignored() {
        let spans = [span(Style::Italic, 1, 99), span(Style::Bold, 5, 5)];
        assert_eq!(styled_markup("Ann", "abc", &spans, &nobody), "a<i>bc</i>");
    }

    #[test]
    fn quotes_lose_their_markers_and_code_keeps_urls_inert() {
        let spans = [span(Style::Blockquote, 0, 11), span(Style::Code, 12, 32)];
        let markup = styled_markup(
            "Ann",
            "> one\n> two\nhttps://waddle.social",
            &spans,
            &nobody,
        );
        assert!(markup.starts_with("<span alpha=\"50%\">\u{258e} </span>"));
        assert!(!markup.contains("&gt;"), "{markup}");
        assert!(!markup.contains("<a "), "{markup}");
    }

    #[test]
    fn link_spans_link_only_web_addresses() {
        let link = |uri: &str| {
            [Span {
                uri: Some(uri.into()),
                ..span(Style::Link, 0, 2)
            }]
        };
        assert_eq!(
            styled_markup("Ann", "hi", &link("https://a.example/?q=1&r=2"), &nobody),
            "<a href=\"https://a.example/?q=1&amp;r=2\">hi</a>"
        );
        assert_eq!(
            styled_markup("Ann", "hi", &link("javascript:alert(1)"), &nobody),
            "hi"
        );
    }

    #[test]
    fn actions_keep_their_spans() {
        let spans = [span(Style::Bold, 4, 9)];
        assert_eq!(
            styled_markup("Ann", "/me waves hi", &spans, &nobody),
            "<i>* Ann <b>waves</b> hi</i>"
        );
    }

    #[test]
    fn mentions_read_as_display_names_and_broadcasts_as_written() {
        let ann = Span {
            uri: Some("xmpp:ann@x.test".into()),
            ..span(Style::Mention, 3, 7)
        };
        let named = |jid: &BareJid| (jid.as_str() == "ann@x.test").then(|| "Ann <Lee>".to_string());
        let mention = "<span weight=\"bold\" background=\"#0f4376\" bgalpha=\"16%\">";
        assert_eq!(
            styled_markup("Bo", "hi @ann!", std::slice::from_ref(&ann), &named),
            format!("hi {mention}@Ann &lt;Lee&gt;</span>!")
        );
        assert_eq!(
            styled_markup("Bo", "hi @ann!", &[ann], &nobody),
            format!("hi {mention}@ann</span>!"),
            "the localpart when no name is known"
        );
        assert_eq!(
            styled_markup("Bo", "@here now", &[span(Style::Mention, 0, 5)], &nobody),
            format!("{mention}@here</span> now")
        );
    }

    #[test]
    fn previews_drop_the_command() {
        assert_eq!(preview("Ann", "/me waves", &[], &nobody), "* Ann waves");
        assert_eq!(preview("Ann", "hi /me", &[], &nobody), "hi /me");
    }

    #[test]
    fn previews_name_mentions_without_markup() {
        let ann = |start, end| Span {
            uri: Some("xmpp:ann@x.test".into()),
            ..span(Style::Mention, start, end)
        };
        let named = |jid: &BareJid| (jid.as_str() == "ann@x.test").then(|| "Ann <Lee>".to_string());
        let spans = [ann(3, 7), span(Style::Bold, 0, 2)];
        assert_eq!(preview("Bo", "hi @ann!", &spans, &named), "hi @Ann <Lee>!");
        assert_eq!(
            preview("Bo", "hi @ann!", &spans, &nobody),
            "hi @ann!",
            "the localpart when no name is known"
        );
        assert_eq!(
            preview("Bo", "/me pokes @a", &[ann(10, 12)], &named),
            "* Bo pokes @Ann <Lee>"
        );
        assert_eq!(
            preview(
                "Bo",
                "@here @x",
                &[span(Style::Mention, 0, 5), ann(6, 20)],
                &named
            ),
            "@here @Ann <Lee>",
            "broadcasts as written, ranges clamped to the body"
        );
    }

    #[test]
    fn one_line_flattens_and_cuts() {
        assert_eq!(one_line("a\n  b", 10), "a b");
        assert_eq!(one_line("abcdef", 3), "abc\u{2026}");
    }
}
