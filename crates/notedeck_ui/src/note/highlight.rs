//! The body of a NIP-84 highlight (kind 9802) note: the highlighter's comment,
//! the highlighted passage set in a quote block (with the text around it when
//! tagged), and a line naming where it came from.
//!
//! The data comes from [`notedeck::Highlight`], a zero-copy view over the
//! note's content and tags; this module only lays it out.

use std::borrow::Cow;

use egui::text::{LayoutJob, TextFormat};
use egui::{Label, Margin, RichText, Sense};
use nostrdb::{Filter, Note, NoteKey, Transaction};
use notedeck::{
    tr, ColorTheme, Highlight, HighlightAddress, HighlightSource, InlineChrome, Interaction,
    KindRenderRequest, NoteContext, NotedeckTextStyle, RenderContext,
};

use super::contents::{render_note_preview, rot13};
use crate::note::{NoteAction, NoteOptions, NoteResponse};

/// Width of the accent bar down the left of the quote block.
const BAR_WIDTH: f32 = 3.0;

/// Space between the accent bar and the quoted text.
const BAR_GAP: i8 = 10;

/// How much surrounding context a truncated note shows on each side of the
/// passage, in bytes (rounded to a char boundary).
const TRUNCATED_CONTEXT_BYTES: usize = 140;

/// How much of the passage, and of the comment, a truncated note shows, in
/// bytes: the budget a truncated note body gets.
const TRUNCATED_BODY_BYTES: usize = 280;

/// How long a resolved article source is trusted before the db is asked
/// again for a newer revision, in seconds.
const SOURCE_REFRESH_SECS: f64 = 10.0;

/// How strongly the accent color marks the passage, like a highlighter pen.
const MARKER_TINT: f32 = 0.38;

/// Draw `highlight` (read from `note`) as a note body.
#[profiling::function]
pub fn highlight_ui(
    ui: &mut egui::Ui,
    note_context: &mut NoteContext,
    txn: &Transaction,
    note: &Note,
    highlight: &Highlight,
    options: NoteOptions,
) -> NoteResponse {
    let theme = ColorTheme::current(ui.ctx());

    if !options.contains(NoteOptions::IsPreview) {
        // Take the column's full width, as a plain note body does, so the
        // whole row is the note's click target.
        let _ = ui.allocate_at_least(egui::vec2(ui.available_width(), 0.0), Sense::click());
    }

    let response = ui
        .vertical(|ui| {
            if let Some(comment) = highlight.comment {
                comment_ui(ui, comment, options);
                ui.add_space(4.0);
            }
            let quote = quote_ui(ui, &theme, highlight, options);
            open_in_boris_on_click(ui, note_context, note, quote.rect, highlight);
        })
        .response;

    let Some(source) = highlight.source else {
        return NoteResponse::new(response);
    };

    ui.add_space(4.0);
    let action = source_ui(ui, note_context, txn, note, highlight, source, options);
    NoteResponse::new(response).with_action(action)
}

/// The highlighter's own words on the passage (a quote highlight).
fn comment_ui(ui: &mut egui::Ui, comment: &str, options: NoteOptions) {
    let comment = body(comment, options);
    let mut text = scrambled(comment.text, options).into_owned();
    if comment.cut {
        text.push('…');
    }
    let text = RichText::new(text).text_style(NotedeckTextStyle::NoteBody.text_style());
    ui.add(Label::new(text).wrap().selectable(selectable(options)));
}

/// Make `rect` (the quote block) open the highlight's source in Boris on a
/// click, when Boris can open it. Hovering shows a pointer and says where
/// the click goes; the link itself is only built on the click.
fn open_in_boris_on_click(
    ui: &mut egui::Ui,
    note_context: &mut NoteContext,
    note: &Note,
    rect: egui::Rect,
    highlight: &Highlight,
) {
    if !highlight.opens_in_boris() {
        return;
    }
    // Keyed on the note, so every highlight on screen gets its own target.
    let id = egui::Id::unique(("highlight-open-in-boris", note.key(), ui.scope_id()));
    let response = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(open_in_boris_label(note_context));
    if response.clicked() {
        open_in_boris(ui, note, highlight);
    }
}

/// Open the highlight's source in Boris: the native app when one is
/// installed and claims `boris://`, otherwise web Boris in a new browser tab.
fn open_in_boris(ui: &egui::Ui, note: &Note, highlight: &Highlight) {
    let native = highlight.boris_native_url(note.id());
    if native.is_some_and(|url| crate::native_url::open_in_native_app(&url)) {
        return;
    }
    if let Some(url) = highlight.boris_url() {
        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
    }
}

fn open_in_boris_label(note_context: &mut NoteContext) -> String {
    tr!(
        note_context.i18n,
        "Open in Boris",
        "Hover text on a highlight that opens its source in the Boris reader"
    )
}

/// The passage in a block with an accent bar down its left side, marked with
/// the accent color like a highlighter pen. When the note tags the
/// surrounding context, it is drawn muted around the passage. Returns the
/// block's response.
fn quote_ui(
    ui: &mut egui::Ui,
    theme: &ColorTheme,
    highlight: &Highlight,
    options: NoteOptions,
) -> egui::Response {
    let font_id = NotedeckTextStyle::NoteBody.get_font_id(ui.ctx());
    let passage = TextFormat {
        font_id: font_id.clone(),
        color: theme.text_primary,
        // Each wrapped row paints its own background, and the rows abut, so
        // the marker must not reach past them: overlapping rows double the
        // translucent tint into a bright band that reads as an underline.
        background: theme.accent.gamma_multiply(MARKER_TINT),
        expand_bg: 0.0,
        ..Default::default()
    };

    let truncate = options.contains(NoteOptions::Truncate);
    let surrounding = TextFormat {
        font_id,
        color: theme.text_muted,
        ..Default::default()
    };
    let text = body(highlight.text, options);
    let span = highlight.context_span();
    let before = span.map(|span| match truncate {
        true => tail(span.before, TRUNCATED_CONTEXT_BYTES),
        false => Trimmed::whole(span.before),
    });
    // A cut passage ends the quote: the context after it would not follow on.
    let after = span.filter(|_| !text.cut).map(|span| match truncate {
        true => head(span.after, TRUNCATED_CONTEXT_BYTES),
        false => Trimmed::whole(span.after),
    });

    let mut job = LayoutJob::default();
    let mut append = |text: &str, format: &TextFormat| {
        job.append(&scrambled(text, options), 0.0, format.clone());
    };
    if let Some(before) = &before {
        if before.cut {
            append("…", &surrounding);
        }
        append(before.text, &surrounding);
    }
    append(text.text, &passage);
    if let Some(after) = &after {
        append(after.text, &surrounding);
    }
    if text.cut || after.is_some_and(|after| after.cut) {
        append("…", &surrounding);
    }

    let frame = egui::Frame::new()
        .inner_margin(Margin {
            left: BAR_GAP + BAR_WIDTH as i8,
            right: 0,
            top: 2,
            bottom: 2,
        })
        .show(ui, |ui| {
            ui.add(Label::new(job).wrap().selectable(selectable(options)));
        });

    let rect = frame.response.rect;
    let bar = egui::Rect::from_min_max(
        rect.left_top(),
        egui::pos2(rect.left() + BAR_WIDTH, rect.bottom()),
    );
    ui.painter().rect_filled(bar, BAR_WIDTH / 2.0, theme.accent);
    frame.response
}

/// The line under the quote naming where the passage came from.
fn source_ui(
    ui: &mut egui::Ui,
    note_context: &mut NoteContext,
    txn: &Transaction,
    note: &Note,
    highlight: &Highlight,
    source: HighlightSource,
    options: NoteOptions,
) -> Option<NoteAction> {
    match source {
        HighlightSource::Url(url) => {
            url_source_ui(ui, note_context, note, highlight, url);
            None
        }
        HighlightSource::Event(id) => event_source_ui(ui, note_context, txn, note, id, options),
        HighlightSource::Address(address) => {
            address_source_ui(ui, note_context, txn, note, highlight, address, options);
            None
        }
    }
}

/// A web source: a link labelled with the page's host that opens the page in
/// Boris, like a click on the quote. Hovering shows the page's full URL.
fn url_source_ui(
    ui: &mut egui::Ui,
    note_context: &mut NoteContext,
    note: &Note,
    highlight: &Highlight,
    url: &str,
) {
    let label = RichText::new(url_host(url))
        .small()
        .color(ui.visuals().hyperlink_color);
    let response = ui
        .add(Label::new(label).sense(Sense::click()))
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_ui(|ui| {
            ui.label(open_in_boris_label(note_context));
            ui.weak(url);
        });
    if response.clicked() {
        open_in_boris(ui, note, highlight);
    }
}

/// A nostr note source, drawn as the embedded preview a quoted note gets.
/// Inside a preview it is named instead, so highlights of highlights don't
/// nest previews without end.
fn event_source_ui(
    ui: &mut egui::Ui,
    note_context: &mut NoteContext,
    txn: &Transaction,
    note: &Note,
    id: &[u8; 32],
    options: NoteOptions,
) -> Option<NoteAction> {
    let parent = note.key()?;
    if options.contains(NoteOptions::IsPreview) || !options.contains(NoteOptions::HasNotePreviews) {
        source_label(
            ui,
            tr!(
                note_context.i18n,
                "Highlighted from a note",
                "Source line under a highlight whose source is a nostr note"
            ),
        );
        return None;
    }

    render_note_preview(ui, note_context, txn, id, parent, options)
        .action
        .map(|action| match action {
            NoteAction::Note { note_id, .. } => NoteAction::Note {
                note_id,
                preview: true,
                scroll_offset: 0.0,
            },
            other => other,
        })
}

/// An addressable source, usually a long-form article. Drawn through the
/// kind renderer registered for its kind when the article is in the db and
/// something renders its kind; otherwise named by its title, or generically
/// while it hasn't arrived. A click opens it in Boris when Boris can open
/// it, and otherwise does what its renderer does.
///
/// Inside a preview it is only named: an address can resolve to a highlight
/// (this one, or one whose source leads back here), and drawing each inside
/// the other would never end.
fn address_source_ui(
    ui: &mut egui::Ui,
    note_context: &mut NoteContext,
    txn: &Transaction,
    note: &Note,
    highlight: &Highlight,
    address: HighlightAddress,
    options: NoteOptions,
) {
    let source = note
        .key()
        .filter(|_| !options.contains(NoteOptions::IsPreview))
        .and_then(|key| resolve_address(ui, note_context, txn, key, &address))
        .and_then(|key| note_context.ndb.get_note_by_key(txn, key).ok());

    let Some(source) = source else {
        article_label(ui, note_context, note, highlight, None);
        return;
    };

    let registries = note_context.registries;
    if let Some(renderer) = registries.kind_renderers.default_for(source.kind(), None) {
        let in_boris = highlight.opens_in_boris();
        let req = KindRenderRequest {
            txn,
            note: &source,
            context: RenderContext::Inline,
            chrome: InlineChrome::Pill,
            interaction: if in_boris {
                Interaction::Inert
            } else {
                Interaction::Open
            },
        };
        let rendered = renderer.render(ui, note_context, &req);
        if in_boris {
            open_in_boris_on_click(ui, note_context, note, rendered.response.rect, highlight);
        } else if let Some(action) = rendered.action {
            note_context.app_actions.push(action);
        }
        return;
    }

    article_label(ui, note_context, note, highlight, tag_str(&source, "title"));
}

/// The source line for an article: its `title`, or a generic line when it
/// has none or hasn't loaded. Opens the article in Boris on click, when
/// Boris can open it.
fn article_label(
    ui: &mut egui::Ui,
    note_context: &mut NoteContext,
    note: &Note,
    highlight: &Highlight,
    title: Option<&str>,
) {
    let response = match title {
        Some(title) => source_label(ui, title),
        None => source_label(
            ui,
            tr!(
                note_context.i18n,
                "Highlighted from an article",
                "Source line under a highlight whose source article hasn't loaded"
            ),
        ),
    };
    if !highlight.opens_in_boris() {
        return;
    }
    let response = response
        .interact(Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(open_in_boris_label(note_context));
    if response.clicked() {
        open_in_boris(ui, note, highlight);
    }
}

/// The newest event at `address`, remembered per highlight in egui's temp
/// memory so the db is asked only while it is missing, and every
/// [`SOURCE_REFRESH_SECS`] after that in case a newer revision arrived.
fn resolve_address(
    ui: &mut egui::Ui,
    note_context: &NoteContext,
    txn: &Transaction,
    highlight_key: NoteKey,
    address: &HighlightAddress,
) -> Option<NoteKey> {
    let memo_id = egui::Id::unique(("highlight-source", highlight_key));
    let now = ui.input(|i| i.time);
    let memo = ui.data(|d| d.get_temp::<ResolvedSource>(memo_id));
    if let Some(memo) = memo.filter(|memo| now - memo.at < SOURCE_REFRESH_SECS) {
        return Some(memo.key);
    }

    let author = address.author()?;
    let filter = Filter::new()
        .authors([&author])
        .kinds([address.kind])
        .tags([address.identifier], 'd')
        .limit(1)
        .build();
    let key = note_context
        .ndb
        .query(txn, std::slice::from_ref(&filter), 1)
        .ok()?
        .first()
        .map(|result| result.note_key)?;

    ui.data_mut(|d| d.insert_temp(memo_id, ResolvedSource { key, at: now }));
    Some(key)
}

/// An article source found in the db, and when (egui time, seconds).
#[derive(Clone, Copy)]
struct ResolvedSource {
    key: NoteKey,
    at: f64,
}

/// A small muted line of text under the quote.
fn source_label(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
    let theme = ColorTheme::current(ui.ctx());
    ui.add(
        Label::new(RichText::new(text).small().color(theme.text_muted))
            .wrap()
            .sense(Sense::hover()),
    )
}

/// The value of `note`'s first `name` tag, if it has a non-empty one.
fn tag_str<'a>(note: &Note<'a>, name: &str) -> Option<&'a str> {
    note.tags()
        .into_iter()
        .find(|tag| tag.count() >= 2 && tag.get_str(0) == Some(name))
        .and_then(|tag| tag.get_str(1))
        .filter(|value| !value.trim().is_empty())
}

fn selectable(options: NoteOptions) -> bool {
    options.contains(NoteOptions::SelectableText)
}

/// `text` as shown: rot13 under [`NoteOptions::ScrambleText`], like a note
/// body.
fn scrambled(text: &str, options: NoteOptions) -> Cow<'_, str> {
    if options.contains(NoteOptions::ScrambleText) {
        Cow::Owned(rot13(text))
    } else {
        Cow::Borrowed(text)
    }
}

/// The passage or the comment, cut to [`TRUNCATED_BODY_BYTES`] on a
/// truncated note.
fn body(text: &str, options: NoteOptions) -> Trimmed<'_> {
    if options.contains(NoteOptions::Truncate) {
        head(text, TRUNCATED_BODY_BYTES)
    } else {
        Trimmed::whole(text)
    }
}

/// A URL's host (`https://www.example.com/a/b` → `example.com`), or the whole
/// string when it doesn't look like one.
fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let host = host.strip_prefix("www.").unwrap_or(host);
    if host.is_empty() {
        url
    } else {
        host
    }
}

/// A slice of context text, and whether text was cut from it.
#[derive(Debug, PartialEq, Eq)]
struct Trimmed<'a> {
    text: &'a str,
    cut: bool,
}

impl<'a> Trimmed<'a> {
    fn whole(text: &'a str) -> Self {
        Self { text, cut: false }
    }
}

/// The last `max` bytes of `text` (on a char boundary).
fn tail(text: &str, max: usize) -> Trimmed<'_> {
    if text.len() <= max {
        return Trimmed::whole(text);
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    Trimmed {
        text: &text[start..],
        cut: true,
    }
}

/// The first `max` bytes of `text` (on a char boundary).
fn head(text: &str, max: usize) -> Trimmed<'_> {
    if text.len() <= max {
        return Trimmed::whole(text);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Trimmed {
        text: &text[..end],
        cut: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_host_strips_scheme_path_credentials_and_www() {
        assert_eq!(url_host("https://www.example.com/a/b?c#d"), "example.com");
        assert_eq!(url_host("http://user@blog.example.org"), "blog.example.org");
        assert_eq!(url_host("example.net/path"), "example.net");
        assert_eq!(url_host("https://"), "https://");
    }

    #[test]
    fn head_and_tail_cut_on_char_boundaries() {
        assert_eq!(head("short", 10), Trimmed::whole("short"));
        assert_eq!(tail("short", 10), Trimmed::whole("short"));

        // 'é' is two bytes; a cut through it moves to the boundary.
        assert_eq!(
            head("aé b", 2),
            Trimmed {
                text: "a",
                cut: true
            }
        );
        assert_eq!(
            tail("a éb", 2),
            Trimmed {
                text: "b",
                cut: true
            }
        );
    }
}
