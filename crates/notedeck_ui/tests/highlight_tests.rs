//! NIP-84 highlights (kind 9802) draw through `NoteView` as a quoted passage
//! with its context, the highlighter's comment, and a line naming the source,
//! rather than as a plain note body. A highlight's `e` tag names its source,
//! so it must not be labelled as a reply.

use std::time::{Duration, Instant};

use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use nostrdb::{Ndb, NoteBuilder, NoteKey, Transaction};
use notedeck::enostr::FullKeypair;
use notedeck::{KindRenderRequest, KindRenderResponse, KindRenderer, NoteContext, HIGHLIGHT_KIND};
use notedeck_testing::ui::{text_contains, tree_text, wait_for_text};
use notedeck_testing::TestHost;
use notedeck_ui::{NoteOptions, NoteView};

const ARTICLE_AUTHOR_HEX: &str = "1111111111111111111111111111111111111111111111111111111111111111";

struct HighlightState {
    host: TestHost,
    notes: Vec<NoteKey>,
}

/// One frame: every seeded note, top to bottom, as a timeline draws it.
fn frame(ui: &mut egui::Ui, state: &mut HighlightState) {
    notedeck::test_harness::full_window(ui, |ui| {
        if state.host.setup_once(ui.ctx()) {
            return;
        }
        let mut app_ctx = state.host.app_context();
        let txn = Transaction::new(app_ctx.ndb).expect("txn");
        let mut note_ctx = app_ctx.note_context();
        egui::CentralPanel::default().show(ui, |ui| {
            for key in &state.notes {
                let note = note_ctx.ndb.get_note_by_key(&txn, *key).expect("note");
                NoteView::new(&mut note_ctx, &note, NoteOptions::default()).show(ui);
            }
        });
    });
}

/// Sign and ingest `builder`, returning its key once nostrdb has it.
fn ingest(ndb: &Ndb, kp: &FullKeypair, builder: NoteBuilder<'_>) -> NoteKey {
    let note = builder
        .sign(&kp.secret_key.secret_bytes())
        .build()
        .expect("note");
    let id = *note.id();
    ndb.process_client_event(&note.json().expect("json"))
        .expect("ingest");

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let txn = Transaction::new(ndb).expect("txn");
        if let Ok(key) = ndb.get_notekey_by_id(&txn, &id) {
            return key;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("note never landed");
}

/// Draws a highlight as the columns app's kind renderer does: a `NoteView`
/// preview.
struct PreviewRenderer;

impl KindRenderer for PreviewRenderer {
    fn id(&self) -> &'static str {
        "test.highlight"
    }

    fn name(&self) -> &'static str {
        "Highlight"
    }

    fn kinds(&self) -> &'static [u32] {
        &[HIGHLIGHT_KIND]
    }

    fn render(
        &self,
        ui: &mut egui::Ui,
        note_context: &mut NoteContext,
        req: &KindRenderRequest,
    ) -> KindRenderResponse {
        let response = NoteView::new(note_context, req.note, NoteOptions::default())
            .preview_style()
            .show(ui)
            .response;
        KindRenderResponse::new(response)
    }
}

/// A highlight whose `a` tag resolves to itself draws itself once more as
/// its source's preview, and the preview stops there instead of nesting
/// until the stack runs out.
#[test]
fn a_highlight_naming_itself_as_its_source_stops_nesting() {
    let mut host = TestHost::new();
    host.notedeck()
        .register_kind_renderer(Box::new(PreviewRenderer));
    let kp = FullKeypair::generate();
    let address = format!("{HIGHLIGHT_KIND}:{}:self", kp.pubkey.hex());
    let notes = {
        let app_ctx = host.app_context();
        vec![ingest(
            app_ctx.ndb,
            &kp,
            NoteBuilder::new()
                .kind(HIGHLIGHT_KIND)
                .content("loops on itself")
                .start_tag()
                .tag_str("d")
                .tag_str("self")
                .start_tag()
                .tag_str("a")
                .tag_str(&address),
        )]
    };

    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(600.0, 400.0))
        .build_ui_state(frame, HighlightState { host, notes });
    wait_for_text(&mut harness, "loops on itself", Duration::from_secs(10));

    let shown = tree_text(&harness);
    assert_eq!(shown.matches("loops on itself").count(), 2, "{shown}");
}

/// A truncated note cuts a long passage and a long comment short, as it
/// does a long note body.
#[test]
fn a_truncated_highlight_cuts_a_long_passage_and_comment() {
    let mut host = TestHost::new();
    let kp = FullKeypair::generate();
    let long = |end: &str| format!("{} {end}", "word ".repeat(100));
    let notes = {
        let app_ctx = host.app_context();
        vec![ingest(
            app_ctx.ndb,
            &kp,
            NoteBuilder::new()
                .kind(HIGHLIGHT_KIND)
                .content(&long("PASSAGE-END"))
                .start_tag()
                .tag_str("comment")
                .tag_str(&long("COMMENT-END")),
        )]
    };

    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(600.0, 600.0))
        .build_ui_state(frame, HighlightState { host, notes });
    wait_for_text(&mut harness, "nostrich", Duration::from_secs(10));

    let shown = tree_text(&harness);
    assert!(text_contains(&shown, "word word"), "{shown}");
    for end in ["PASSAGE-END", "COMMENT-END"] {
        assert!(!text_contains(&shown, end), "{end} was drawn:\n{shown}");
    }
}

#[test]
fn highlights_draw_their_passage_comment_and_source() {
    let mut host = TestHost::new();
    let kp = FullKeypair::generate();
    let article = format!("30023:{ARTICLE_AUTHOR_HEX}:an-article");

    let notes = {
        let app_ctx = host.app_context();
        let ndb: &Ndb = app_ctx.ndb;

        let source = ingest(
            ndb,
            &kp,
            NoteBuilder::new()
                .kind(1)
                .content("the quoted source note")
                .created_at(100),
        );
        let source_id = *ndb
            .get_note_by_key(&Transaction::new(ndb).expect("txn"), source)
            .expect("source")
            .id();

        let from_web = ingest(
            ndb,
            &kp,
            NoteBuilder::new()
                .kind(HIGHLIGHT_KIND)
                .content("the passage")
                .created_at(300)
                .start_tag()
                .tag_str("context")
                .tag_str("text before the passage and after")
                .start_tag()
                .tag_str("comment")
                .tag_str("worth rereading")
                .start_tag()
                .tag_str("r")
                .tag_str("https://www.example.com/essay?ref=x"),
        );
        let from_note = ingest(
            ndb,
            &kp,
            NoteBuilder::new()
                .kind(HIGHLIGHT_KIND)
                .content("quoted source")
                .created_at(200)
                .start_tag()
                .tag_str("e")
                .tag_id(&source_id),
        );
        let from_article = ingest(
            ndb,
            &kp,
            NoteBuilder::new()
                .kind(HIGHLIGHT_KIND)
                .content("an article line")
                .created_at(150)
                .start_tag()
                .tag_str("a")
                .tag_str(&article),
        );
        vec![from_web, from_note, from_article]
    };

    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(600.0, 900.0))
        .build_ui_state(frame, HighlightState { host, notes });

    wait_for_text(&mut harness, "worth rereading", Duration::from_secs(10));
    let shown = tree_text(&harness);

    for needle in [
        // The passage, inside its muted context.
        "text before the passage and after",
        // A web source is named by its host.
        "example.com",
        // A note source is embedded as a preview.
        "the quoted source note",
        // An article that hasn't loaded is named generically.
        "Highlighted from an article",
    ] {
        assert!(
            text_contains(&shown, needle),
            "expected {needle:?} in the rendered highlights:\n{shown}"
        );
    }
    assert!(
        !text_contains(&shown, "replying to"),
        "a highlight's source tag is not a reply:\n{shown}"
    );
}

/// The URL the app was asked to open in the next few frames, if any.
fn opened_url(harness: &mut Harness<'static, HighlightState>) -> Option<String> {
    for _ in 0..4 {
        harness.step();
        let opened = harness
            .output()
            .platform_output
            .commands
            .iter()
            .find_map(|c| match c {
                egui::OutputCommand::OpenUrl(open) => Some(open.url.clone()),
                _ => None,
            });
        if opened.is_some() {
            return opened;
        }
    }
    None
}

/// Clicking a web highlight's quote opens its page in web Boris, on Boris's
/// own `/r/<encoded url>` route, when no native app claims `boris://`.
///
/// Skipped on a machine where the native Boris app is registered: the click
/// would launch it, and the web fallback this checks wouldn't be taken.
#[test]
fn clicking_a_web_highlight_opens_it_in_web_boris_without_the_app() {
    if notedeck_ui::native_url::has_native_handler("boris://r/x") {
        eprintln!("skipped: the native Boris app is registered for boris://");
        return;
    }
    let mut host = TestHost::new();
    let kp = FullKeypair::generate();
    let notes = {
        let app_ctx = host.app_context();
        vec![ingest(
            app_ctx.ndb,
            &kp,
            NoteBuilder::new()
                .kind(HIGHLIGHT_KIND)
                .content("click this passage")
                .start_tag()
                .tag_str("r")
                .tag_str("https://example.com/essay"),
        )]
    };

    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(600.0, 400.0))
        .build_ui_state(frame, HighlightState { host, notes });
    wait_for_text(&mut harness, "click this passage", Duration::from_secs(10));

    harness.get_by_label("click this passage").click();

    assert_eq!(
        opened_url(&mut harness).as_deref(),
        Some("https://read.withboris.com/r/https%3A%2F%2Fexample.com%2Fessay")
    );
}
