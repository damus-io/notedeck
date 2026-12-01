use notedeck::test_harness::PressKey;
use std::time::{Duration, Instant};

use egui_kittest::Harness;
use egui_kittest::Node;
use egui_kittest::kittest::{NodeT, Queryable};
use nostrdb::{Filter, IngestMetadata, Ndb, NoteBuilder, Subscription, Transaction};
use nostrdb_net::{FullKeypair, Keypair, NoteId, Pubkey};
use notedeck::{App, AppContext, InlineChrome, Notedeck, ToolRegistry};
use notedeck_chrome::keymap::{KeyEngine, KeyTarget, KeyTools, Scopes, is_data_tool};
use notedeck_chrome::{
    HIDE_KEY_HINTS, JUMP_BACK, JUMP_FORWARD, JumpList, TOGGLE_KEY_HINTS, jump_tool_available,
    key_hints_tool_available,
};
use notedeck_headway::{Headway, event, store, views};
use notedeck_testing::ui::{get_by_text, query_all_by_text, strip_isolates, text_eq, tree_text};

/// The two-party suite's SNS helpers; here we reuse only its gift-wrap key-share
/// builder so the shared-board flows below don't hand-roll a kind-1059 envelope.
mod common;

struct HeadwayTestState {
    notedeck: Notedeck,
    /// The Headway the harness draws, unless [`chrome`](Self::chrome) is set:
    /// a chrome owns the Headway it runs, and this one then never runs.
    headway: Headway,
    /// Signing account injected on first frame so Headway can seed + edit its
    /// event-backed board.
    account: FullKeypair,
    _tmpdir: tempfile::TempDir,
    fonts_installed: bool,
    /// When set, the harness renders this note through `NoteView` instead of the
    /// Headway app — how the note-renderer inline-reference snapshot views a
    /// kind-1 note that mentions a card. Headway's `update` still runs each frame
    /// so its board cache (which the reference parser + issue renderer resolve
    /// against) stays live.
    ref_note: Option<NoteId>,
    /// When set, the harness renders this chrome global-history entry via
    /// [`App::render_nav`] (with this exact route token) instead of the plain
    /// [`App::render`] root — mirroring how the chrome draws the top nav entry, so
    /// a test can exercise the board↔card port's seeding both ways (a `Card` token
    /// shows the detail, a `Board`/`()` token returns to the grid).
    nav_token: Option<std::rc::Rc<dyn std::any::Any>>,
    /// When set, every frame first runs the host's background half
    /// ([`Notedeck::tick_headless`]), so the media cache delivers the
    /// textures it loads, as the chrome's frame does.
    tick_host: bool,
    /// Chrome's part of the keyboard: Headway reads no keys of its own.
    keys: ChromeKeys,
    /// When set, every frame is a real chrome frame running its own Headway
    /// ([`chrome_harness`]): the chrome's keymap, history, routing and
    /// `cleanup_nav` instead of [`ChromeKeys`] and [`nav_token`](Self::nav_token).
    chrome: Option<notedeck_chrome::Chrome>,
}

/// What the chrome does with Headway's keys, stood in for here: its key
/// engine, with the shipped keymap, resolves each frame's press against
/// Headway's key scopes and current card before Headway renders, and chrome's
/// key decision ([`KeyTools`]) says where the tool it's bound to runs; `?`
/// pins the which-key strip the chrome draws below the app. A binding marked
/// `jump` records Headway's location on its jump list first, which Ctrl-O /
/// Ctrl-I walk.
struct ChromeKeys {
    engine: KeyEngine,
    /// Whether `?` pinned the strip.
    pinned: bool,
    /// Headway's jump list, as the chrome keeps one per app.
    jumps: JumpList,
    /// Headway's data tools, as the host registers them, for which tools the
    /// keymap runs as data tools and to run them.
    tools: ToolRegistry,
}

/// Chrome's key decision's questions, answered for the harness's one
/// Headway: the strip's and the jump list's tools by chrome's own rules,
/// Headway's UI tools by Headway, its data tools from [`ChromeKeys::tools`].
#[derive(Clone, Copy)]
struct HarnessKeyTools<'a> {
    pinned: bool,
    jumps: &'a JumpList,
    tools: &'a ToolRegistry,
    headway: &'a Headway,
}

impl KeyTools for HarnessKeyTools<'_> {
    fn chrome_tool_available(&self, name: &str) -> Option<bool> {
        let has_scopes = !self.headway.key_scopes().is_empty();
        key_hints_tool_available(name, has_scopes, self.pinned)
            .or_else(|| jump_tool_available(name, Some(self.jumps)))
    }

    fn ui_tool_available(&self, name: &str) -> bool {
        self.headway.ui_tool_available(name)
    }

    fn is_data_tool(&self, name: &str) -> bool {
        is_data_tool(self.tools, name)
    }
}

impl ChromeKeys {
    /// The chrome's keys around `headway`, with its data tools registered.
    fn new(headway: &Headway) -> Self {
        let mut tools = ToolRegistry::default();
        for tool in headway.tools() {
            tools.register(tool);
        }
        Self {
            engine: KeyEngine::with_default_keymap(),
            pinned: false,
            jumps: JumpList::default(),
            tools,
        }
    }

    /// The scopes chrome resolves Headway's keys in, with its current card.
    fn scopes(headway: &Headway) -> Scopes<'_> {
        Scopes::new(headway.key_scopes()).with_current(headway.current_ref())
    }

    /// Resolve this frame's key press and run what it's bound to where
    /// chrome's key decision says: a UI tool in Headway, a data tool at
    /// once, the strip's and jump list's tools here.
    fn dispatch(&mut self, ctx: &egui::Context, app_ctx: &mut AppContext, headway: &mut Headway) {
        let tools = HarnessKeyTools {
            pinned: self.pinned,
            jumps: &self.jumps,
            tools: &self.tools,
            headway,
        };
        let target = match self
            .engine
            .resolve_target(ctx, Self::scopes(headway), &tools)
        {
            None | Some(KeyTarget::Macro(_)) => return,
            Some(target) => target,
        };
        if self.engine.fired_jump()
            && let Some(here) = headway.jump_location()
        {
            self.jumps.push(here);
        }
        match target {
            KeyTarget::Chrome(call) => match call.name.as_str() {
                TOGGLE_KEY_HINTS => self.pinned = !self.pinned,
                HIDE_KEY_HINTS => self.pinned = false,
                JUMP_BACK => {
                    if let Some(to) = self.jumps.back(headway.jump_location()) {
                        headway.restore_jump(app_ctx, &*to);
                    }
                }
                JUMP_FORWARD => {
                    if let Some(to) = self.jumps.forward() {
                        headway.restore_jump(app_ctx, &*to);
                    }
                }
                _ => {}
            },
            KeyTarget::Data(call) => {
                let outcome = self
                    .tools
                    .call(&mut app_ctx.tool_context(), &call.name, &call.args);
                if let notedeck::ToolOutcome::Error(err) = outcome {
                    tracing::warn!("keymap's {} {}: {err}", call.name, call.args);
                }
            }
            KeyTarget::Ui(call) => {
                if let notedeck::ToolOutcome::Error(err) =
                    headway.call_ui_tool(app_ctx, &call.name, &call.args)
                {
                    panic!("keymap's {} {}: {err}", call.name, call.args);
                }
            }
            KeyTarget::Macro(_) => {}
        }
    }

    /// The which-key strip floating along the bottom of `rect`, as the
    /// chrome draws it: a pending chord's continuations, else, pinned,
    /// Headway's keys.
    fn strip_ui(&self, ui: &egui::Ui, rect: egui::Rect, headway: &Headway) {
        let pending = self.engine.pending();
        let tools = HarnessKeyTools {
            pinned: self.pinned,
            jumps: &self.jumps,
            tools: &self.tools,
            headway,
        };
        let hints = (pending.is_some() || self.pinned).then(|| {
            self.engine
                .keymap()
                .hints(Self::scopes(headway), pending, move |name| {
                    tools.key_tool_available(name)
                })
                .map(|hint| (hint.keycap_iter(), hint.label))
        });
        let muted = notedeck::ColorTheme::current(ui.ctx()).text_muted;
        notedeck_ui::keybind_hint::key_hints_overlay(
            ui.ctx(),
            egui::Id::unique("chrome-key-hints"),
            rect,
            muted,
            hints,
        );
    }
}

fn render_headway(ui: &mut egui::Ui, state: &mut HeadwayTestState) {
    notedeck::test_harness::full_window(ui, |ui| {
        let ctx = &ui.ctx().clone();
        // Fonts/styles must be installed before the first real frame; do it once,
        // and take the same first frame to inject a signing account.
        if !state.fonts_installed {
            state.notedeck.setup(ctx);
            notedeck::test_harness::hold_still(ctx);

            let secret = state.account.secret_key.clone();
            let pubkey = state.account.pubkey;
            let app_ctx = &mut state.notedeck.app_context();
            if let Some(resp) = app_ctx.accounts.add_account(Keypair::from_secret(secret)) {
                let txn = Transaction::new(app_ctx.ndb).expect("txn");
                resp.unk_id_action
                    .process_action(app_ctx.unknown_ids, app_ctx.ndb, &txn);
            }
            app_ctx.select_account(&pubkey);

            // The production seed is card-less; seed demo cards here (before the app
            // auto-seeds) so the snapshots and flows have content to render against.
            seed_demo(
                app_ctx.ndb,
                &pubkey,
                &state.account.secret_key.secret_bytes(),
            );

            state.fonts_installed = true;
            return;
        }

        if let Some(chrome) = &mut state.chrome {
            notedeck_chrome::testing::chrome_frame(&mut state.notedeck, chrome, ui);
            return;
        }

        if state.tick_host {
            // No app is installed in the host, so this is only its
            // background half: media jobs land their textures.
            state.notedeck.tick_headless();
        }
        let mut app_ctx = state.notedeck.app_context();
        // Mirror production: chrome runs `update` (sync poll + fan-out + seed) for
        // every opened app each frame, then `render` for the foreground one.
        state.headway.update(&mut app_ctx);

        // The inline-reference snapshot views a kind-1 note through NoteView rather
        // than the Headway app; the board sync above keeps its cache live either way.
        if let Some(note_id) = state.ref_note {
            render_ref_note(ui, &mut app_ctx, note_id);
            return;
        }

        egui::CentralPanel::default().show(ui, |ui| {
            // Mirror the chrome: its keymap takes the frame's key before the
            // app renders, and its strip floats over the app's area after.
            state
                .keys
                .dispatch(ui.ctx(), &mut app_ctx, &mut state.headway);
            let app_rect = ui.available_rect_before_wrap();
            // Mirror the chrome, which zeroes the horizontal item gap for every app
            // (`notedeck_chrome/src/chrome/frame.rs`, `Chrome::show`): a Headway that
            // stops owning its spacing then shows up glued here, as it would live.
            ui.spacing_mut().item_spacing.x = 0.0;
            // Mirror the chrome: when a global-history entry is set, draw it through
            // `render_nav` with its route token (the chrome always reaches an app this
            // way); otherwise the plain `render` root.
            match &state.nav_token {
                Some(token) => {
                    state.headway.render_nav(&mut app_ctx, ui, token);
                }
                None => {
                    state.headway.render(&mut app_ctx, ui);
                }
            }
            state.keys.strip_ui(ui, app_rect, &state.headway);
        });
    });
}

/// Render `note_id` (a kind-1 note) through `NoteView`, the surface the
/// note-renderer inline-reference feature lights up: a `headway:board/word-word-word` in
/// the note's content resolves to the card's live status chip via the registered
/// reference parser + issue renderer, with no note→headway dependency.
fn render_ref_note(ui: &mut egui::Ui, app_ctx: &mut AppContext, note_id: NoteId) {
    egui::CentralPanel::default().show(ui, |ui| {
        ui.add_space(16.0);
        let mut note_context = app_ctx.note_context();
        let txn = Transaction::new(note_context.ndb).expect("txn");
        // `ndb` is a shared `&` on NoteContext, so the note borrow doesn't pin the
        // context we hand to NoteView.
        let Ok(note) = note_context.ndb.get_note_by_id(&txn, note_id.bytes()) else {
            ui.label("(waiting for note to ingest)");
            return;
        };
        notedeck_ui::NoteView::new(
            &mut note_context,
            &note,
            notedeck_ui::NoteOptions::default(),
        )
        .show(ui);
    });
}

/// A note [`ingest_kind1`] sent to the db, and the subscription that fires once
/// the async writer has committed it.
struct Ingested {
    id: NoteId,
    sub: Subscription,
}

/// Sign and ingest a kind-1 note (subscribe *before* ingesting, then
/// `wait_for_notes` on the returned subscription — never a sleep). Pins
/// `created_at` to the frozen clock so the note's id is stable across runs.
fn ingest_kind1(ndb: &Ndb, content: &str, secret: &[u8; 32]) -> Ingested {
    let note = NoteBuilder::new()
        .content(content)
        .kind(1)
        .created_at(SEED_AT)
        .sign(secret)
        .build()
        .expect("note builds");
    let id = NoteId::new(*note.id());
    let sub = ndb
        .subscribe(&[Filter::new().ids([id.bytes()]).build()])
        .expect("subscribe");
    let json = nostrdb_net::ClientMessage::event(&note)
        .expect("client msg")
        .to_json()
        .expect("json");
    ndb.process_event_with(&json, IngestMetadata::new().client(true))
        .expect("ingest");
    Ingested { id, sub }
}

/// The instant the demo board is seeded at, and what the frozen clock reads.
/// Pinning both (plus the signing key) makes every seeded event — and so the
/// word-ids and relative times the UI renders — identical run to run.
const SEED_AT: u64 = 1_700_000_000;

/// A fixed signing key, so seeded event ids don't vary with a random keypair.
fn test_keypair() -> FullKeypair {
    fixed_keypair(7)
}

/// A deterministic keypair from a single fill byte — the account plus every
/// stand-in co-member (see the shared-board flows) use fixed keys so coordinates,
/// switcher ordering, and snapshots reproduce run to run.
fn fixed_keypair(fill: u8) -> FullKeypair {
    let secret = nostrdb_net::SecretKey::from_slice(&[fill; 32]).expect("valid test secret");
    let kp = Keypair::from_secret(secret);
    FullKeypair::new(kp.pubkey, kp.secret_key.expect("has secret"))
}

/// Build a fully-initialised [`HeadwayTestState`] (fonts pending, account keyed,
/// demo board seeded on the first frame). Shared by both harness constructors —
/// the pixel-snapshot [`headway_harness`] adds the wgpu software renderer, the
/// behavioural [`behavioral_harness`] omits it so it needs no GPU.
fn headway_state() -> HeadwayTestState {
    let mut state = bare_state();
    // Chrome registers every app's inline-reference contributions at startup
    // (`setup_app_registries`); mirror that here, off *this* Headway instance,
    // so the parser and renderers share its board cache and a
    // `headway:board/word-word-word` reference in a card description resolves.
    for renderer in state.headway.kind_renderers() {
        state.notedeck.register_kind_renderer(renderer);
    }
    for parser in state.headway.reference_parsers() {
        state.notedeck.register_reference_parser(parser);
    }
    state
}

/// A [`HeadwayTestState`] whose frames are real chrome frames ([`chrome_frame`](notedeck_chrome::testing::chrome_frame)):
/// a headless chrome running a Headway of its own in front, then `others`,
/// with nav settled so a push and a back land under a debug build. The
/// chrome registers its Headway's reference parser and renderers itself.
fn chrome_state(
    others: impl IntoIterator<Item = notedeck_chrome::NotedeckApp>,
) -> HeadwayTestState {
    use notedeck_chrome::{Chrome, NotedeckApp};

    let mut state = bare_state();
    let apps = std::iter::once(NotedeckApp::Headway(Box::new(Headway::new()))).chain(others);
    let mut chrome = Chrome::new_headless_with_apps(&mut state.notedeck, apps);
    chrome.settle_nav(true);
    state.notedeck.app_context().settings.complete_welcome();
    state.chrome = Some(chrome);
    state
}

/// The parts of [`headway_state`] and [`chrome_state`] both share: the host,
/// its frozen clocks, the account to inject, and nothing registered.
fn bare_state() -> HeadwayTestState {
    let tmpdir = tempfile::TempDir::new().unwrap();
    let ctx = egui::Context::default();
    let args: Vec<String> = vec!["notedeck-test".into(), "--testrunner".into()];
    // `--testrunner` hands a fresh account an empty bootstrap relay set, so
    // selecting it never opens a relay websocket and the outbox has nothing to
    // flush on `AppContext` drop — no Tokio runtime required.
    let mut notedeck = Notedeck::init(&ctx, tmpdir.path(), &args);

    // The harness renders on this same thread, so the frozen clock covers
    // every relative time the app draws (e.g. the card detail's "created").
    headway::fmt::freeze_now(SEED_AT);
    // NoteView's header times go through the host's relative-time cache, not
    // headway's formatter, so pin that clock too — otherwise the note snapshot
    // records how long ago SEED_AT was on the day it ran.
    notedeck.app_context().time_cache.freeze_now(SEED_AT);

    let headway = Headway::new();
    HeadwayTestState {
        notedeck,
        keys: ChromeKeys::new(&headway),
        headway,
        account: test_keypair(),
        _tmpdir: tmpdir,
        fonts_installed: false,
        ref_note: None,
        nav_token: None,
        tick_host: false,
        chrome: None,
    }
}

/// The shared [`Harness::builder`] both constructors use, minus the renderer:
/// `size` and a raised `max_steps`. `wake()` schedules an 8-frame
/// `request_repaint_after` burst to poll for async ndb ingests; the harness's
/// simulated clock elapses each delay immediately, so a single `run()` can take
/// ~8 steps. Lift the default cap of 4 above that burst so the wait loops don't
/// spuriously panic.
fn harness_builder(size: egui::Vec2) -> egui_kittest::HarnessBuilder<HeadwayTestState> {
    Harness::builder().with_size(size).with_max_steps(16)
}

/// Build a harness at `size` with fonts installed, a signing account injected,
/// and the default board seeded + materialised. Renders through the wgpu software
/// renderer, so `snapshot()` works but a CPU Vulkan adapter (lavapipe) is
/// required — these tests are `#[ignore]`d and run via `scripts/snapshot-test`.
fn headway_harness(size: egui::Vec2) -> Harness<'static, HeadwayTestState> {
    let mut harness = harness_builder(size)
        .renderer(notedeck::software_renderer())
        .build_ui_state(render_headway, headway_state());

    wait_for_board(&mut harness);
    harness
}

/// Like [`headway_harness`] but with **no** wgpu renderer, so it builds and drives
/// `update()`/`render()` under plain `cargo test` — no CPU Vulkan adapter
/// (lavapipe) needed. Use it for behavioural flows that only assert on the
/// accesskit tree (via [`wait_for_label`]); it cannot `snapshot()` (that rasterises
/// through the renderer, which is exactly what needs lavapipe).
fn behavioral_harness(size: egui::Vec2) -> Harness<'static, HeadwayTestState> {
    let mut harness = harness_builder(size).build_ui_state(render_headway, headway_state());

    wait_for_board(&mut harness);
    harness
}

/// Like [`behavioral_harness`], with every frame a real chrome frame running
/// Headway alone ([`chrome_state`]).
fn chrome_harness() -> Harness<'static, HeadwayTestState> {
    chrome_harness_with([])
}

/// [`chrome_harness`] with `others` in the chrome's roster after Headway,
/// which starts in front.
fn chrome_harness_with(
    others: impl IntoIterator<Item = notedeck_chrome::NotedeckApp>,
) -> Harness<'static, HeadwayTestState> {
    let mut harness = harness_builder(egui::Vec2::new(1200.0, 800.0))
        .build_ui_state(render_headway, chrome_state(others));

    wait_for_board(&mut harness);
    harness
}

/// The board is seeded by ingesting events into nostrdb, which lands on an async
/// writer thread, and each card folds in across several events. Wait for the
/// header's full-count summary rather than just the first column, so every test
/// starts from a fully-materialised board instead of a half-ingested one.
fn wait_for_board(harness: &mut Harness<'static, HeadwayTestState>) {
    const SUMMARY: &str = "7 cards · 5 columns";
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        if harness.query_by_label(SUMMARY).is_some() {
            return;
        }
        if Instant::now() >= deadline {
            // Report the summary the header actually rendered: that one string
            // separates the two candidate failures — no summary at all means the
            // board never materialised, while "0 cards · 5 columns" means it
            // folded and the seed went missing (which is what
            // headway:notedeck/awesome-purpose-fossil turned out to be).
            //
            // Probed one exact label at a time rather than by substring, because
            // `query_all_by_label_contains` does not see these nodes: on a run
            // where `query_by_label(SUMMARY)` succeeds, a sibling
            // `query_all_by_label_contains(" columns")` still comes back empty,
            // and `query_all_by_role(Role::Label)` returns nothing even though
            // the summary node's own role *is* `Label`. So the substring probe
            // this replaces reported "no board summary rendered at all"
            // unconditionally — including when the header was plainly there —
            // and cost two sessions chasing a board that had in fact folded.
            let seen = (0..=DEMO_CARDS)
                .map(|n| {
                    format!(
                        "{n} card{} · {DEMO_COLUMNS} columns",
                        if n == 1 { "" } else { "s" }
                    )
                })
                .find(|label| harness.query_by_label(label).is_some());
            let seen = match seen {
                Some(label) => format!("header showed {label:?}"),
                None => format!(
                    "no board summary rendered at all (board switcher {}present)",
                    if harness.query_by_label(SWITCHER_LABEL).is_some() {
                        ""
                    } else {
                        "not "
                    }
                ),
            };
            panic!("timed out waiting for {SUMMARY:?}: {seen}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Seed the populated demo board for the snapshot/flow tests to render against,
/// and **block until it is visible to the app**.
///
/// The production seed is card-less; the fixture lives in
/// [`store::seed_demo_board`]. Writing it only queues the events on nostrdb's
/// ingest thread, so without this barrier the app's very next `update` can run
/// its `has_board` check against a snapshot that predates the commit. That check
/// is the only thing stopping the app from auto-seeding a default board of its
/// own — and the one it creates is a *sealed, self-shared team-of-one* at the
/// same coordinate, which puts the coordinate in the roster. From then on the
/// board folds the shared way, and the shared fold takes only team-sealed rumors
/// (`event::fold_shared_board`), so these plaintext demo cards are invisible to
/// it for the life of the process: the board renders its five default columns
/// with nothing in them, and `wait_for_board` burns its whole timeout
/// (headway:notedeck/awesome-purpose-fossil).
///
/// Losing that race needs the ingest to lag a frame, which is why it only ever
/// showed up on loaded CI runners.
fn seed_demo(ndb: &Ndb, pubkey: &Pubkey, secret: &[u8; 32]) {
    // Subscribed before the first write, so the drain below cannot miss an
    // event that commits while the seed is still running.
    let sub = ndb
        .subscribe(&[Filter::new().authors([pubkey.bytes()]).build()])
        .expect("subscribe");

    let expected = store::seed_demo_board(
        ndb,
        pubkey,
        secret,
        store::BOARD_ID,
        SEED_AT,
        &mut store::NoPublish,
    );

    // Wait for *every* event the seed wrote, which is what `seed_demo_board`
    // returns a count of — not merely for enough of them to make the board look
    // right. The two differ: a card's issue event carries the title it was
    // created with, and the seed then amends some of them (the event-model card
    // is born "Nostr event model" and renamed to "Define nostr event model for
    // boards"), so a barrier that stops at "seven cards have folded" can hand
    // back a board whose cards still answer to their pre-amendment titles — and
    // the tests address cards by their final title (`demo_card_id`,
    // `get_by_label`). Counting the seed's own events covers the amendments,
    // the placements and the relations without this barrier having to know what
    // any of them are.
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    let mut seen = 0usize;
    while seen < expected {
        seen += ndb.poll_for_notes(sub, 256).len();
        assert!(
            Instant::now() < deadline,
            "demo seed never committed: {seen} of {expected} events ingested"
        );
        if seen < expected {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    // (the subscription is left to the harness's temporary ndb, which is
    // dropped with the test — `unsubscribe` needs `&mut Ndb` and the fixture
    // only ever holds `&Ndb`.)

    // Every seeded event is committed, so one fold now sees the finished board.
    let txn = Transaction::new(ndb).expect("txn");
    let view = event::load_board(ndb, &txn, pubkey, store::BOARD_ID).expect("demo board folds");
    let cards: usize = view.columns.iter().map(|c| c.cards.len()).sum();
    assert_eq!(
        cards, DEMO_CARDS,
        "demo board folded {cards} cards from a fully-ingested seed"
    );
}

/// The focused text input — the field a just-opened composer or rename editor
/// grabs. A bare `TextInput` role query is ambiguous now that the board header
/// carries an always-visible filter field; the flows only ever type into the
/// input that took focus, so focus picks the right one.
fn focused_text_input<'h>(harness: &'h Harness<'static, HeadwayTestState>) -> Node<'h> {
    harness
        .get_all_by_role(egui::accesskit::Role::TextInput)
        .find(|n| n.is_focused())
        .expect("a focused text input")
}

/// Ceiling for the frame-pumping barriers below.
///
/// These wait on asynchronous nostrdb ingest, so the bound has to cover a loaded
/// CI runner rather than a quiet laptop: four of these tests timed out together
/// on one Linux run at the old five seconds, all on the same seed barrier, while
/// passing everywhere else. Matches `common::CONVERGE_TIMEOUT`, whose comment
/// already settles the tradeoff for this crate — long enough for a slow runner,
/// short enough that a genuinely stuck fold still fails rather than hangs.
///
/// Raising it costs nothing when things are healthy: every loop returns as soon
/// as its condition holds, so only a run that was going to fail waits longer.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);

/// How many cards [`store::seed_demo_board`] puts on the demo board. The seed
/// barrier in [`seed_demo`] waits for exactly this many, and it's the count
/// `wait_for_board`'s summary asserts.
const DEMO_CARDS: usize = 7;

/// How many columns the demo board has — the other half of the summary
/// [`wait_for_board`] waits for, and the fixed column count its timeout probes
/// card counts against.
const DEMO_COLUMNS: usize = 5;

/// Open the issue list from the demo board with `g i`, then widen it from
/// that board to every board with the header's scope chip
/// (headway:headway/arm-monster-liquid), for a test about rows across boards.
fn open_list_all_boards(harness: &mut Harness<'static, HeadwayTestState>) {
    press_board_keys(harness, &[egui::Key::G, egui::Key::I]);
    wait_for_label(harness, "Headway ▾");
    harness.get_by_label("Headway ▾").click();
    wait_for_label(harness, "All boards");
    harness.get_by_label("All boards").click();
    wait_for_label(harness, "All boards ▾");
}

/// Group the open issue list by status through its Display menu, as a person
/// would: the list starts ungrouped (headway:headway/join-drum-margin), and
/// the tests that exercise headers, folds and in-group moves need groups.
/// The menu's rows go Grouping, Sub-grouping, Ordering, then Display
/// properties, so the first "Status" chip is the grouping's.
fn group_list_by_status(harness: &mut Harness<'static, HeadwayTestState>) {
    harness.get_by_label("☰ Display").click();
    wait_for_label(harness, "Grouping");
    harness
        .query_all_by_label("Status")
        .next()
        .expect("the Grouping menu's Status chip")
        .click();
    harness.run_ok();
    harness.press_key(egui::Key::Escape);
    wait_for_absent(harness, "Sub-grouping");
}

/// Pump frames (with small sleeps, since ndb ingest is async) until a widget
/// with `label` appears, or panic after a deadline.
fn wait_for_label(harness: &mut Harness<'static, HeadwayTestState>, label: &str) {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        if harness.query_by_label(label).is_some() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {label:?}; on screen:\n{}",
            tree_text(harness)
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Pump frames until no widget with `label` is present, or panic after a deadline.
fn wait_for_absent(harness: &mut Harness<'static, HeadwayTestState>, label: &str) {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        if harness.query_by_label(label).is_none() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {label:?} to vanish; on screen:\n{}",
            tree_text(harness)
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Responsive breakpoints to snapshot.
const SIZES: &[(&str, f32, f32)] = &[
    ("headway_mobile", 400.0, 900.0),
    ("headway_tablet", 800.0, 600.0),
    ("headway_desktop", 1200.0, 800.0),
];

#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));

    for &(name, w, h) in SIZES {
        harness.set_size(egui::Vec2::new(w, h));
        harness.run_steps(3);
        harness.snapshot(name);
    }
}

/// The header's narrowed state: hiding sub-issues via the "View" menu drops the
/// two sub-issue cards from the grid, tints the "View" trigger, and swaps the
/// muted size summary for the prominent "Filtered" pill.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_filtered() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));

    harness.get_by_label("☰ View").click();
    harness.run_ok();
    harness.get_by_label("Hide sub-issues").click();
    harness.run_steps(3);
    harness.snapshot("headway_filtered");
}

/// Open a card's detail view and snapshot it on both a wide and a narrow
/// viewport to exercise the full-pane detail screen (which replaces the board
/// while a card is open).
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_detail() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));

    // `click()` would dispatch an accesskit action to the (non-interactive)
    // title label and do nothing; `simulate_click()` issues a real pointer
    // click at that position, which lands on the drag-source card surface
    // underneath and opens the detail view.
    harness
        .get_by_label("Define nostr event model for boards")
        .click();
    harness.run_ok();

    for &(name, w, h) in &[
        ("headway_detail_desktop", 1200.0, 800.0),
        ("headway_detail_mobile", 400.0, 900.0),
    ] {
        harness.set_size(egui::Vec2::new(w, h));
        harness.run_steps(3);
        harness.snapshot(name);
    }
}

/// A subissue's detail carries a "↳ subissue of" breadcrumb above the title —
/// the demo board parents the sync card under the event-model card.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_subissue_detail() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));

    harness.get_by_label("Sync cards across relays").click();
    harness.run_steps(3);
    harness.snapshot("headway_subissue_detail");
}

/// The dependency-graph view with a node hovered: the hovered card's incident
/// edges brighten to the accent colour while the rest recede, and the node itself
/// takes its hover border. Doubles as a rasterising regression guard for the
/// graph's edge rendering (an open bezier fill panics the tessellator — see the
/// shared `draw_edge` fix in `notedeck_ui`), which the non-rendering behavioural
/// tests can't catch.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_graph_hover() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));

    // Open the epic's detail, then its dependency graph from the detail action.
    harness
        .get_by_label("Define nostr event model for boards")
        .click();
    harness.run_steps(3);
    harness.get_by_label("☍ View dependency graph").click();
    harness.run_steps(3);

    // Hover the sync card's node so its incident edges highlight. The node lives
    // inside an `egui::Scene`, so accesskit reports its box in scene-local space;
    // map the box centre to global through the scene layer's `to_global` transform
    // before moving the pointer there (the edge highlight is a geometric hit-test in
    // scene space, so this positions it deterministically).
    let bb = harness
        .get_by_label("Sync cards across relays")
        .accesskit_node()
        .bounding_box()
        .expect("the graph node has an on-screen box");
    let local = egui::pos2((bb.x0 + bb.x1) as f32 / 2.0, (bb.y0 + bb.y1) as f32 / 2.0);
    let to_global = harness
        .ctx
        .memory(|m| {
            m.to_global
                .values()
                .find(|t| **t != egui::emath::TSTransform::IDENTITY)
                .copied()
        })
        .unwrap_or(egui::emath::TSTransform::IDENTITY);
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(to_global * local));
    harness.run_steps(3);
    harness.snapshot("headway_graph_hover");
}

/// The dependency-graph view in its resting state: the demo epic's laid-out
/// nodes and every blocking arrow between them, with nothing hovered. Locks in
/// the layered auto-layout ([`notedeck_ui::graph::layout::layered_layout`]) and
/// the node/edge drawing — the epic ("Define nostr event model for boards") owns
/// the sync and scaffold sub-issues, and the seed's dependency chain pulls the
/// epic itself in as an upstream *ghost* blocker of the sync card plus the
/// card-detail card as a downstream ghost, so the frame exercises primary and
/// ghost nodes, cleared (done) and open edges, and multiple ranks at once. The
/// companion [`snapshot_headway_graph_hover`] captures the hover state (incident-
/// edge highlight + connection handles) on top of this baseline.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_graph() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));

    // Open the epic's detail, then its dependency graph from the detail action —
    // the same entry point the hover snapshot uses, minus the pointer move.
    harness
        .get_by_label("Define nostr event model for boards")
        .click();
    harness.run_steps(3);
    harness.get_by_label("☍ View dependency graph").click();
    harness.run_steps(3);
    harness.snapshot("headway_graph");
}

/// The same epic's graph switched to **Work order** in the top bar: its direct
/// sub-issues joined in the order `nd headway next` walks them, one per rank, top
/// to bottom, with no ghosts and no blocking arrows. Pins the switch's selected
/// chip, the "· work order" breadcrumb, and the chain layout beside
/// [`snapshot_headway_graph`]'s blocking view of the same cards.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_graph_work_order() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));

    harness
        .get_by_label("Define nostr event model for boards")
        .click();
    harness.run_steps(3);
    harness.get_by_label("☍ View dependency graph").click();
    harness.run_steps(3);
    harness.get_by_label("Work order").click();
    harness.run_steps(3);
    harness.get_by_label("· work order");
    harness.snapshot("headway_graph_work_order");
}

/// The dependency-graph node variants in one column: a plain in-progress node, a
/// blocked node (leading ⊘), a done node, an off-board ghost, a *collapsed* node
/// that stands in for a whole sub-tree — showing the right-aligned done/total
/// progress pill that marks it expandable (a click drills the graph into it) —
/// and a collapsed node whose sub-tree is *fully* done. Locks the node chrome
/// the collapse feature added without needing a nested-epic board fixture.
///
/// It also pins the finished-work fade, which is the whole reason three of these
/// six are here: a done node and a cleared branch sink their box (fill, border
/// and content) toward the pane, a ghost keeps a card's weight on the recessed
/// secondary surface, and the two unfinished nodes are the only bright boxes
/// left. The cleared branch fades on its progress alone — its own column is the
/// middle one, same as the expandable node above it.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_graph_nodes() {
    use notedeck_headway::{GRAPH_NODE_SIZE, GraphNodeView, graph_node_ui};

    let tmpdir = tempfile::TempDir::new().unwrap();
    let ctx = egui::Context::default();
    let args: Vec<String> = vec!["notedeck-test".into(), "--testrunner".into()];
    let notedeck = Notedeck::init(&ctx, tmpdir.path(), &args);

    let three = |idx: usize| {
        Some(headway::event::ColumnPos {
            index: idx,
            count: 3,
        })
    };
    let nodes = [
        GraphNodeView {
            title: "Plain in-progress node",
            column: three(1),
            blocked: false,
            ghost: false,
            progress: None,
        },
        GraphNodeView {
            title: "Blocked node",
            column: three(0),
            blocked: true,
            ghost: false,
            progress: None,
        },
        GraphNodeView {
            title: "Done node recedes",
            column: three(2),
            blocked: false,
            ghost: false,
            progress: None,
        },
        GraphNodeView {
            title: "Off-board ghost node",
            column: None,
            blocked: false,
            ghost: true,
            progress: None,
        },
        GraphNodeView {
            title: "Collapsed branch (expandable)",
            column: three(1),
            blocked: false,
            ghost: false,
            progress: Some(headway::graph::SubtreeProgress { done: 2, total: 5 }),
        },
        GraphNodeView {
            title: "Cleared branch recedes",
            column: three(1),
            blocked: false,
            ghost: false,
            progress: Some(headway::graph::SubtreeProgress { done: 4, total: 4 }),
        },
    ];

    let pad = 12.0;
    let width = GRAPH_NODE_SIZE.x + pad * 2.0;
    let height = pad + (GRAPH_NODE_SIZE.y + pad) * nodes.len() as f32;

    let mut installed = false;
    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(width, height))
        .renderer(notedeck::software_renderer())
        .build_ui(move |ui| {
            if !installed {
                notedeck.setup(ui.ctx());
                notedeck::test_harness::hold_still(ui.ctx());
                installed = true;
            }
            let theme = notedeck::ColorTheme::current(ui.ctx());
            let origin = ui.min_rect().min;
            for (i, node) in nodes.iter().enumerate() {
                let min = egui::pos2(
                    origin.x + pad,
                    origin.y + pad + (GRAPH_NODE_SIZE.y + pad) * i as f32,
                );
                graph_node_ui(
                    ui,
                    &theme,
                    egui::Rect::from_min_size(min, GRAPH_NODE_SIZE),
                    node,
                );
            }
        });

    harness.run_ok();
    harness.snapshot("headway_graph_nodes");
}

/// A blocked card's detail shows its dependency edges: the demo seed blocks the
/// sync card on the event-model card (open) and the scaffold card (in Done, so a
/// *cleared*, struck-through blocker), so its detail carries a "Blocked by" list
/// spanning both states plus a "Blocks" list (it holds back the card-detail
/// card). The board listing behind it marks blocked cards with a dim ⊘.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_blocked_detail() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));

    harness.get_by_label("Sync cards across relays").click();
    harness.run_steps(3);
    harness.snapshot("headway_blocked_detail");
}

/// The id of the demo card titled `title`. Folded fresh off the db rather than
/// hard-coded: the ids are stable (fixed key + frozen clock), but deriving them
/// keeps the test honest if the demo fixture changes.
fn demo_card_id(ndb: &Ndb, author: &Pubkey, title: &str) -> NoteId {
    let txn = Transaction::new(ndb).expect("txn");
    let reducer = headway::event::fold_board(ndb, &txn, author).expect("demo board folded");
    let boards = reducer.finalize();
    let view = headway::event::find_board(&boards, author, store::BOARD_ID).expect("demo board");
    view.columns
        .iter()
        .flat_map(|c| c.cards.iter())
        .find(|c| c.title == title)
        .unwrap_or_else(|| panic!("no demo card titled {title:?}"))
        .id
}

/// The canonical `headway:<board>/<word-word-word>` reference for `card` — the
/// same string the detail pane shows in its topbar and the CLI prints.
fn card_ref(card: NoteId) -> String {
    headway::wordid::card_ref(store::BOARD_ID, card.bytes())
}

/// A card description that mentions another card by word-id renders it as a live
/// status chip, in headway's own detail pane — the surface where cross-references
/// are densest. Guards both the wiring (the description goes through the ref-aware
/// markdown path) and the re-entrancy: the parser and the issue renderer both
/// borrow the board cache the app is rendering out of.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_detail_inline_ref() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));

    // Point the event-model card's description at the sync card. Scoped so the
    // `AppContext` (and its harness borrow) is dropped before we pump frames
    // again.
    let description = {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let secret = state.account.secret_key.secret_bytes();
        let app_ctx = &mut state.notedeck.app_context();

        let target_ref = card_ref(demo_card_id(
            app_ctx.ndb,
            &author,
            "Sync cards across relays",
        ));
        let host = demo_card_id(app_ctx.ndb, &author, "Define nostr event model for boards");
        let description = format!("Blocked on {target_ref} until the model lands.");

        let txn = Transaction::new(app_ctx.ndb).expect("txn");
        let reducer = headway::event::fold_board(app_ctx.ndb, &txn, &author).expect("folded");
        let boards = reducer.finalize();
        let view =
            headway::event::find_board(&boards, &author, store::BOARD_ID).expect("demo board");
        store::apply(
            app_ctx.ndb,
            store::BOARD_ID,
            view,
            &author,
            &store::Signer::new(&secret, None),
            store::BoardAction::EditDescription {
                card: host,
                description: description.clone(),
                attachments: Vec::new(),
            },
            &mut store::NoPublish,
        );
        description
    };

    // The edit lands through an async ndb ingest, and the detail pane seeds its
    // edit buffer *once* when the card opens — so wait for the board card (which
    // renders the raw description under its title) to carry the new text before
    // opening it, or the pane renders the pre-edit description all run.
    wait_for_label(&mut harness, &description);
    harness
        .get_by_label("Define nostr event model for boards")
        .click();
    harness.run_steps(3);
    harness.snapshot("headway_detail_inline_ref");
}

/// A card's detail pane must fold in edits that arrive *while it stays open* — a
/// `headway` CLI move or a relay peer's edit. Its title and description render
/// from edit buffers that historically seeded only once on open, so a remote
/// edit went stale until the pane was closed and reopened (comments/labels/status
/// updated live because they render straight from the fresh board). Open the card
/// first, then edit it through the store the way an external writer would, and
/// assert the new text shows without leaving the pane.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn detail_pane_live_updates_open_card() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));

    // Open the card first: this seeds the title/description edit buffers from the
    // board as it stands now.
    harness
        .get_by_label("Define nostr event model for boards")
        .click();
    harness.run_ok();

    // Now edit the open card the way a `headway` CLI run or a relay peer would —
    // straight into the store, not through the pane's own editor. Scoped so the
    // `AppContext` (and its harness borrow) drops before we pump frames again.
    let new_title = "Define nostr event model for boards (edited live)";
    let new_desc = "Edited while the detail pane was open.";
    {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let secret = state.account.secret_key.secret_bytes();
        let app_ctx = &mut state.notedeck.app_context();
        let card = demo_card_id(app_ctx.ndb, &author, "Define nostr event model for boards");
        let signer = store::Signer::new(&secret, None);

        // Re-fold before each edit so the second action builds on the first.
        for action in [
            store::BoardAction::EditTitle {
                card,
                title: new_title.to_string(),
            },
            store::BoardAction::EditDescription {
                card,
                description: new_desc.to_string(),
                attachments: Vec::new(),
            },
        ] {
            let txn = Transaction::new(app_ctx.ndb).expect("txn");
            let reducer = headway::event::fold_board(app_ctx.ndb, &txn, &author).expect("folded");
            let boards = reducer.finalize();
            let view =
                headway::event::find_board(&boards, &author, store::BOARD_ID).expect("demo board");
            store::apply(
                app_ctx.ndb,
                store::BOARD_ID,
                view,
                &author,
                &signer,
                action,
                &mut store::NoPublish,
            );
        }
    }

    // Without closing the pane, the new title and description must appear as the
    // async ingest lands — the regression rendered the pre-edit text until reopen.
    wait_for_label(&mut harness, new_title);
    wait_for_label(&mut harness, new_desc);
}

/// Give each demo card named in `dues` its due date, through the store the way
/// `nd headway due` would. The frozen clock makes "today" SEED_AT's UTC day,
/// 2023-11-14.
fn set_demo_dues(harness: &mut Harness<'static, HeadwayTestState>, dues: &[(&str, &str)]) {
    let state = harness.state_mut();
    let author = state.account.pubkey;
    let secret = state.account.secret_key.secret_bytes();
    let app_ctx = &mut state.notedeck.app_context();
    let signer = store::Signer::new(&secret, None);
    for &(title, due) in dues {
        let card = demo_card_id(app_ctx.ndb, &author, title);
        let txn = Transaction::new(app_ctx.ndb).expect("txn");
        let reducer = headway::event::fold_board(app_ctx.ndb, &txn, &author).expect("folded");
        let boards = reducer.finalize();
        let view =
            headway::event::find_board(&boards, &author, store::BOARD_ID).expect("demo board");
        store::apply(
            app_ctx.ndb,
            store::BOARD_ID,
            view,
            &author,
            &signer,
            store::BoardAction::SetDue {
                card,
                due: event::Date::parse(due),
            },
            &mut store::NoPublish,
        );
    }
}

/// Due dates on the board and in a card's detail. With "today" frozen at
/// 2023-11-14, the demo cards carry one of each tone: an overdue date (red), one
/// due tomorrow (amber), one weeks out (muted), one next year (muted, with its
/// year), and a past date on a card in Done (muted: a finished card isn't
/// overdue). The overdue card's detail then shows its sidebar Due row in red.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_due_dates() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    set_demo_dues(
        &mut harness,
        &[
            ("Card detail / comments view", "2023-11-10"),
            ("Inline card creation", "2023-11-15"),
            ("Column reordering", "2023-12-06"),
            ("Define nostr event model for boards", "2024-01-15"),
            ("Scaffold the Headway app crate", "2023-11-01"),
        ],
    );
    wait_for_label(&mut harness, "Due Nov 10");
    wait_for_label(&mut harness, "Due Jan 15, 2024");
    harness.run_steps(3);
    harness.snapshot("headway_due_dates");

    harness.get_by_label("Card detail / comments view").click();
    harness.run_ok();
    wait_for_label(&mut harness, "Due Nov 10 · 4 days overdue");
    harness.run_steps(3);
    harness.snapshot("headway_detail_due");
}

/// The detail sidebar's Due row sets and clears a card's due date: an undated
/// card reads "No due date", its menu's Tomorrow sets the day after the frozen
/// today, and Clear due date takes it off again.
///
/// Field edits are stamped in whole seconds and one author's same-second tie
/// keeps whichever folded first, so the clear waits for the next wall-clock
/// second (see `docs/hindsight/edits-order-within-a-second.md`).
#[test]
fn detail_due_row_sets_and_clears_the_due_date() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));

    harness.get_by_label("Column reordering").click();
    harness.run_ok();
    wait_for_label(&mut harness, "No due date");

    harness.get_by_label("No due date").click();
    harness.run_ok();
    harness.get_by_label("Tomorrow").click();
    wait_for_label(&mut harness, "Due Nov 15 · due tomorrow");

    next_wall_second();
    harness.get_by_label("Due Nov 15 · due tomorrow").click();
    harness.run_ok();
    harness.get_by_label("Clear due date").click();
    wait_for_label(&mut harness, "No due date");
}

/// Wait until the wall clock's unix second turns over, so the next field edit
/// is stamped after the last one rather than tying with it.
fn next_wall_second() {
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after 1970")
            .as_secs()
    };
    let second = now();
    while now() == second {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A plain kind-1 nostr note that mentions a card by its `headway:board/word-word-word`
/// id renders that reference as the card's live status chip in NoteView — the
/// note-renderer counterpart to the detail-pane test above. Proves the browser's
/// reference parser fires on note *content* (nostrdb shatters `#`-anchored ids
/// across Text/Hashtag blocks, so the note renderer reconstructs the run before
/// scanning) with no notedeck_ui→headway dependency.
#[tokio::test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
async fn snapshot_note_inline_ref() {
    let mut harness = headway_harness(egui::Vec2::new(560.0, 160.0));

    // Post a note referencing a seeded card, then flip the harness to view it
    // through NoteView. Scoped so the `AppContext` borrow is dropped before we
    // pump frames.
    let card_title = "Sync cards across relays";
    let (ndb, sub) = {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let secret = state.account.secret_key.secret_bytes();
        let app_ctx = &mut state.notedeck.app_context();

        let target = card_ref(demo_card_id(app_ctx.ndb, &author, card_title));
        let content = format!("picking up {target} next week");
        let ingested = ingest_kind1(app_ctx.ndb, &content, &secret);
        state.ref_note = Some(ingested.id);
        (app_ctx.ndb.clone(), ingested.sub)
    };

    // Await the async ndb write, then let the UI settle. `wait_for_label` on the
    // referenced card's title proves the reference resolved to its live chip
    // (drawn as a `Label`), not just that the note ingested.
    ndb.wait_for_notes(sub, 1).await.expect("note ingested");
    wait_for_label(&mut harness, card_title);
    harness.run_steps(3);
    harness.snapshot("note_inline_ref");
}

/// The detail pane's subissue checklist and its inline composer: the demo
/// board's event-model card starts at 1/2 done (the scaffold child is in Done),
/// and adding a subissue creates a card in Backlog already parented to it.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn add_subissue_flow() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));

    harness
        .get_by_label("Define nostr event model for boards")
        .click();
    harness.run_ok();

    // The fixture rollup: one of the two children sits in Done.
    harness.get_by_label("1/2");

    // The composer is collapsed behind "+ Add sub-issue" (Linear-style);
    // opening it focuses the field, so typing can start immediately.
    harness.get_by_label("+ Add sub-issue").click();
    harness.run_ok();
    focused_text_input(&harness).focus();
    focused_text_input(&harness).type_text("Write a relay conformance suite");
    harness.run_ok();
    focused_text_input(&harness).focus();
    harness.key_press(egui::Key::Enter);

    // The new child lands in the checklist (in Backlog, so not done).
    wait_for_label(&mut harness, "1/3");
    wait_for_label(&mut harness, "Write a relay conformance suite");
}

/// The header's "View" menu hides sub-issue cards from the grid, and the
/// "Filtered" pill then reports the narrowed count — so a board narrowed by a
/// view option (or a search) never passes for the whole board, the affordance
/// gap the card `injury-enlist-swarm` flagged. Behavioural (accesskit only), so
/// it runs without lavapipe.
#[test]
fn hide_subissues_view_option() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));

    // Precondition: the demo board's two sub-issue cards sit on the grid and the
    // header states the full, unnarrowed size.
    harness.get_by_label("Sync cards across relays");
    harness.get_by_label("Scaffold the Headway app crate");
    harness.get_by_label("7 cards · 5 columns");

    // Open the View menu and toggle "Hide sub-issues".
    harness.get_by_label("☰ View").click();
    harness.run_ok();
    harness.get_by_label("Hide sub-issues").click();
    harness.run_ok();

    // Both sub-issue cards leave the grid, and the muted size summary gives way
    // to the prominent "Filtered" pill reporting 5 of the 7 cards showing.
    wait_for_absent(&mut harness, "Sync cards across relays");
    wait_for_absent(&mut harness, "Scaffold the Headway app crate");
    harness.get_by_label("Filtered · 5 of 7 shown");
}

/// A card on a second board, "Side", for the issue list to find beside the
/// demo board's.
const SIDE_CARD: &str = "Side quest card";

/// Seed a second plaintext board, "Side", holding [`SIDE_CARD`] in its Todo
/// column, and wait for the card to fold in: the issue list reads every board,
/// and the demo seed makes only one.
fn seed_side_board(harness: &mut Harness<'static, HeadwayTestState>) {
    let state = harness.state_mut();
    let author = state.account.pubkey;
    let secret = state.account.secret_key.secret_bytes();
    let app_ctx = state.notedeck.app_context();
    store::seed_board(
        app_ctx.ndb,
        &author,
        &secret,
        "side",
        "Side",
        &mut store::NoPublish,
    );
    wait_own_board(app_ctx.ndb, &author, "side");
    // The card is written at a fixed instant, as the demo board's are, so its
    // id (and the word-id a list row prints) and its age are the same on
    // every run.
    let created = SEED_AT - 3 * 86_400;
    let addr = event::board_address(&author, "side");
    let id = store::ingest(
        app_ctx.ndb,
        event::build_issue(&addr, SIDE_CARD, "").created_at(created),
        &secret,
        &mut store::NoPublish,
    )
    .expect("side card");
    let rank = event::rank_between(None, None);
    let placement = event::build_placement("side", &addr, &id, "todo", &rank);
    store::ingest(
        app_ctx.ndb,
        placement.created_at(created),
        &secret,
        &mut store::NoPublish,
    );
    store::ingest(
        app_ctx.ndb,
        event::build_labels(&id, &["quest"]).created_at(created),
        &secret,
        &mut store::NoPublish,
    );
    // Wait for all three notes, not just the card: a card with no placement
    // folds into Backlog, so returning on the card alone let the list draw it
    // under Backlog on the runs where the placement landed a frame late.
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        let txn = Transaction::new(app_ctx.ndb).expect("txn");
        let settled = event::load_board(app_ctx.ndb, &txn, &author, "side").is_some_and(|v| {
            v.columns.iter().any(|c| {
                c.id == "todo"
                    && c.cards
                        .iter()
                        .any(|card| card.id == id && card.labels.iter().any(|l| l == "quest"))
            })
        });
        if settled {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "side card never folded into Todo"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The issue list (headway:headway/match-belt-quit): `g i` opens it from the
/// grid as one global-nav entry, it lists the open cards of the board it was
/// opened from until its scope chip widens it to every board
/// (headway:headway/arm-monster-liquid), All adds the done ones, a query
/// narrows it live, and a row on another board opens that card's detail
/// there, with the list still beneath it. ("All" is the All issues tab now,
/// headway:headway/brave-project-parade.) `g i` from that other board then
/// lists only its card. Behavioural (accesskit only), so it runs without lavapipe.
#[test]
fn issue_list_spans_boards_filters_and_opens_cards() {
    use notedeck::NavRequest;
    use notedeck_headway::HeadwayRoute;

    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    seed_side_board(&mut harness);
    // Drop what booting enqueued, so the push below is the only request.
    harness.state_mut().notedeck.app_context().navigator.take();

    // `v` was the old key (headway:headway/must-wash-special); it opens nothing now.
    press_board_keys(&mut harness, &[egui::Key::V]);
    assert!(
        harness.query_by_label("Issues").is_none(),
        "`v` opened the list"
    );

    press_board_keys(&mut harness, &[egui::Key::G, egui::Key::I]);
    wait_for_label(&mut harness, "Issues");
    let pushed: Vec<bool> = harness
        .state_mut()
        .notedeck
        .app_context()
        .navigator
        .take()
        .iter()
        .filter_map(|req| match req {
            NavRequest::Push(token) => token.downcast_ref::<HeadwayRoute>(),
            _ => None,
        })
        .map(HeadwayRoute::is_list)
        .collect();
    assert_eq!(pushed, vec![true], "opening the list pushes one List entry");

    // Scoped to the demo board it was opened from: its open cards only.
    wait_for_label(&mut harness, "Headway ▾");
    harness.get_by_label("Define nostr event model for boards");
    harness.get_by_label("6 issues");
    assert!(
        harness.query_by_label(SIDE_CARD).is_none(),
        "the Side board's card shows in the demo board's list"
    );

    // All boards, from the chip: both boards' open cards.
    harness.get_by_label("Headway ▾").click();
    wait_for_label(&mut harness, "All boards");
    harness.get_by_label("All boards").click();
    wait_for_label(&mut harness, SIDE_CARD);
    harness.get_by_label("Define nostr event model for boards");
    harness.get_by_label("7 issues");
    harness.get_by_label("All boards ▾");
    assert!(
        harness
            .query_by_label("Scaffold the Headway app crate")
            .is_none(),
        "Active hides a card in a terminal column"
    );

    // All: the done card too.
    harness.get_by_label("All issues").click();
    wait_for_label(&mut harness, "Scaffold the Headway app crate");
    harness.get_by_label("8 issues");

    // A query narrows the rows as it's typed: a label term here.
    harness
        .get_by_role(egui::accesskit::Role::TextInput)
        .focus();
    harness
        .get_by_role(egui::accesskit::Role::TextInput)
        .type_text("label:quest");
    wait_for_label(&mut harness, "1 issue");
    assert!(
        harness
            .query_by_label("Define nostr event model for boards")
            .is_none()
    );

    // The row is on the Side board, not the one showing: opening it switches
    // boards and shows its detail.
    harness.get_by_label(SIDE_CARD).click();
    wait_for_label(&mut harness, "← Back");
    harness.get_by_label(SIDE_CARD);

    // Leaving the card lands on the list again, as it was left.
    harness.get_by_label("← Back").click();
    wait_for_label(&mut harness, "1 issue");

    // And Esc leaves the list for the grid, now the Side board's.
    harness.press_key(egui::Key::Escape);
    wait_for_absent(&mut harness, "Issues");
    wait_for_label(&mut harness, "1 card · 5 columns");

    // `g i` from the Side board scopes the list to it, though the list was
    // left reading every board. The Active tab clears the `label:quest`
    // query, so only the scope keeps the demo board's cards out.
    press_board_keys(&mut harness, &[egui::Key::G, egui::Key::I]);
    wait_for_label(&mut harness, "Side ▾");
    harness.get_by_label("Active").click();
    wait_for_label(&mut harness, SIDE_CARD);
    harness.get_by_label("1 issue");
    assert!(
        harness
            .query_by_label("Define nostr event model for boards")
            .is_none(),
        "a demo board card shows in the Side board's list"
    );
}

/// Universal search (headway:notedeck/tuition-raw-benefit): `side` finds the
/// Side board by its title and the Side board's card by its own, each marked
/// with what it is and the card placed by board and column. The card's hit
/// opens it the way the chrome opens any hit: its reference resolves through
/// the registered parsers and the note routes to Headway, which switches to
/// the Side board and shows the card. Keyed terms narrow like the issue list's
/// (`label:quest`), and an archived card waits for `is:archived`.
/// Behavioural (accesskit only), so it runs without lavapipe.
#[test]
fn search_finds_boards_and_cards_and_opens_a_card_on_its_board() {
    use notedeck::{SearchHit, SearchHits, SearchQuery};
    use notedeck_headway::HeadwayRoute;

    fn search(harness: &mut Harness<'static, HeadwayTestState>, text: &str) -> Vec<SearchHit> {
        let state = harness.state_mut();
        let mut app_ctx = state.notedeck.app_context();
        let mut out = SearchHits::new(notedeck::search::HITS_PER_PROVIDER);
        state
            .headway
            .search(&mut app_ctx, &SearchQuery::new(text), &mut out);
        out.hits().to_vec()
    }
    fn titles(hits: &[SearchHit]) -> Vec<&str> {
        hits.iter().map(|h| h.title.as_str()).collect()
    }

    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    seed_side_board(&mut harness);

    let hits = search(&mut harness, "side");
    let board = hits
        .iter()
        .find(|h| h.title == "Side")
        .unwrap_or_else(|| panic!("no Side board in {:?}", titles(&hits)));
    assert_eq!(board.kind.as_deref(), Some("Board"));
    assert_eq!(board.subtitle.as_deref(), Some("side"));
    assert_eq!(board.preview, None, "a board draws as text");
    let card = hits
        .iter()
        .find(|h| h.title == SIDE_CARD)
        .unwrap_or_else(|| panic!("no Side card in {:?}", titles(&hits)))
        .clone();
    assert_eq!(card.kind.as_deref(), Some("Card"));
    // Its board and column. Which column races the seed's placement event
    // (`seed_side_board` waits only for the card), so just the board here.
    assert!(
        card.subtitle
            .as_deref()
            .is_some_and(|s| s.starts_with("Side · ")),
        "placed by board and column: {:?}",
        card.subtitle
    );

    // Keyed terms narrow as in the issue list; no free text, so no board.
    assert_eq!(titles(&search(&mut harness, "label:quest")), [SIDE_CARD]);
    assert!(search(&mut harness, "label:nope side").is_empty());
    assert!(
        search(&mut harness, "is:archived side").is_empty(),
        "nothing is archived yet, and a board is no archived card"
    );

    // An archived card waits for `is:archived`, and says where it went.
    const SHELVED: &str = "Column reordering";
    let shelved = {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        demo_card_id(state.notedeck.app_context().ndb, &author, SHELVED)
    };
    assert_eq!(titles(&search(&mut harness, "reordering")), [SHELVED]);
    archive_demo_cards(&mut harness, &[shelved]);
    wait_for_label(&mut harness, "View archived (1)");
    assert!(search(&mut harness, "reordering").is_empty());
    let archived = search(&mut harness, "is:archived reordering");
    assert_eq!(titles(&archived), [SHELVED]);
    assert_eq!(archived[0].subtitle.as_deref(), Some("Headway · archived"));

    // Open it as the chrome would: resolve its reference, route the note.
    let token = {
        let state = harness.state_mut();
        let mut app_ctx = state.notedeck.app_context();
        let txn = Transaction::new(app_ctx.ndb).expect("txn");
        let resolve_ctx = notedeck::ReferenceResolveCtx {
            ndb: app_ctx.ndb,
            txn: &txn,
            selected_account: Some(state.account.pubkey),
        };
        let note_id = app_ctx
            .registries
            .reference_parsers
            .resolve_exact(&card.uri.reference, &resolve_ctx)
            .expect("the card's hit resolves")
            .note_id;
        drop(txn);
        // The bar draws the hit as the card's chip: the note it stands for is
        // the one its reference opens.
        assert_eq!(card.preview, Some(notedeck::HitPreview::Note(note_id)));
        state
            .headway
            .open_note_route(&mut app_ctx, note_id)
            .expect("a card routes to Headway")
    };
    assert!(
        token
            .downcast_ref::<HeadwayRoute>()
            .is_some_and(|route| matches!(route, HeadwayRoute::Card { .. })),
        "the hit opens the card's detail"
    );
    harness.state_mut().nav_token = Some(token);
    wait_for_label(&mut harness, "← Back");
    harness.get_by_label(SIDE_CARD);

    // Under the detail is the Side board, not the demo board it came from.
    harness.state_mut().nav_token = Some(std::rc::Rc::new(HeadwayRoute::Board));
    wait_for_label(&mut harness, "1 card · 5 columns");
}

/// A card key on a list row acts on the row's board, not the one showing
/// (headway:notedeck/exile-finger-birth): `j` walks the cursor onto the Side
/// board's card while the demo board shows, its current card is the row's
/// own `headway:side/<word-id>`, and `a` archives it there through chrome's
/// data tool, so the row leaves Active and the demo board keeps its cards.
/// Behavioural (accesskit only), so it runs without lavapipe.
#[test]
fn issue_list_card_keys_act_on_another_boards_row() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 1000.0));
    seed_side_board(&mut harness);
    open_list_all_boards(&mut harness);
    wait_for_label(&mut harness, SIDE_CARD);
    harness.get_by_label("7 issues");

    let on_side = |h: &Harness<'static, HeadwayTestState>| {
        h.state()
            .headway
            .current_ref()
            .is_some_and(|r| r.starts_with("headway:side/"))
    };
    for _ in 0..20 {
        if on_side(&harness) {
            break;
        }
        press_board_keys(&mut harness, &[egui::Key::J]);
    }
    assert!(on_side(&harness), "j never reached the Side row");

    press_board_keys(&mut harness, &[egui::Key::A]);
    wait_for_absent(&mut harness, SIDE_CARD);
    wait_for_label(&mut harness, "6 issues");
    assert!(
        harness.query_by_label("Issues").is_some(),
        "the list stays open"
    );
}

/// The issue list's Display menu turns a row property off and on
/// (headway:headway/end-kick-draft): with Labels on, the side card's `quest`
/// chip shows; flipping it off in the menu hides every label chip, and Reset
/// brings them back. Behavioural (accesskit only), so it runs without
/// lavapipe.
#[test]
fn issue_list_display_menu_toggles_a_property() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    seed_side_board(&mut harness);

    open_list_all_boards(&mut harness);
    wait_for_label(&mut harness, SIDE_CARD);
    harness.get_by_label("quest");

    harness.get_by_label("☰ Display").click();
    wait_for_label(&mut harness, "Display properties");
    harness.get_by_label("Labels").click();
    wait_for_absent(&mut harness, "quest");
    // The row is still there; only its labels went.
    harness.get_by_label(SIDE_CARD);

    harness.get_by_label("Reset to default").click();
    wait_for_label(&mut harness, "quest");
}

/// The issue list's view tabs (headway:headway/brave-project-parade): the
/// built-in Active, Backlog and All issues tabs each switch what the list
/// holds; "+ View" saves what it shows as a tab of its own, persisted for the
/// account; narrowing that tab's query offers Save; and its context menu
/// deletes it. Behavioural (accesskit only), so it runs without lavapipe.
#[test]
fn issue_list_view_tabs_switch_and_save() {
    const VIEW: &str = "UI everything";
    let mut harness = behavioral_harness(egui::Vec2::new(1400.0, 800.0));
    seed_side_board(&mut harness);
    let author = harness.state_mut().account.pubkey;

    open_list_all_boards(&mut harness);
    wait_for_label(&mut harness, SIDE_CARD);
    harness.get_by_label("7 issues");

    // Backlog: the demo board's three backlog cards, not the side card in
    // Todo. All issues: the done card too.
    // The tab, drawn before the Backlog group's header.
    harness
        .query_all_by_label("Backlog")
        .next()
        .expect("the Backlog tab")
        .click();
    wait_for_label(&mut harness, "3 issues");
    assert!(harness.query_by_label(SIDE_CARD).is_none());
    harness.get_by_label("All issues").click();
    wait_for_label(&mut harness, "8 issues");

    // Narrow it and save that as a view: its tab appears and shows.
    harness
        .get_by_role(egui::accesskit::Role::TextInput)
        .focus();
    harness
        .get_by_role(egui::accesskit::Role::TextInput)
        .type_text("label:ui");
    wait_for_label(&mut harness, "2 issues");
    harness.get_by_label("+ View").click();
    harness.run_ok();
    focused_text_input(&harness).type_text(VIEW);
    harness.key_press(egui::Key::Enter);
    wait_for_label(&mut harness, VIEW);
    harness.get_by_label("2 issues");

    // It's the account's now, its query the tab's and the field's together.
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        let saved = {
            let state = harness.state_mut();
            views::load_views(state.notedeck.app_context().ndb, &author)
        };
        if let [view] = saved.as_slice() {
            assert_eq!(view.spec.name, VIEW);
            assert_eq!(view.spec.query, "is:any label:ui");
            break;
        }
        assert!(Instant::now() < deadline, "the view never persisted");
        std::thread::sleep(Duration::from_millis(25));
    }

    // Away and back: Active forgets the narrowing, the saved tab restores it.
    harness.get_by_label("Active").click();
    wait_for_label(&mut harness, "7 issues");
    assert!(
        harness.query_by_label("Save").is_none(),
        "a built-in has no Save"
    );
    harness.get_by_label(VIEW).click();
    wait_for_label(&mut harness, "2 issues");
    assert!(
        harness.query_by_label("Save").is_none(),
        "unchanged: no Save"
    );

    // Narrowing the saved tab further offers Save.
    harness
        .get_by_role(egui::accesskit::Role::TextInput)
        .focus();
    harness
        .get_by_role(egui::accesskit::Role::TextInput)
        .type_text("inline");
    wait_for_label(&mut harness, "1 issue");
    wait_for_label(&mut harness, "Save");

    // Its context menu deletes it, back to Active.
    harness.get_by_label(VIEW).click_secondary();
    wait_for_label(&mut harness, "Delete view");
    harness.get_by_label("Delete view").click();
    wait_for_absent(&mut harness, VIEW);
    wait_for_label(&mut harness, "7 issues");
}

/// The labels of the issue list's group headers, top to bottom: each
/// header's fold control, `Collapse <group>` or `Expand <group>`.
fn group_headers(harness: &Harness<'static, HeadwayTestState>) -> Vec<String> {
    harness
        .query_all(egui_kittest::kittest::By::new().role(egui::accesskit::Role::Button))
        .filter_map(|n| n.accesskit_node().label())
        .filter(|l| l.starts_with("Collapse ") || l.starts_with("Expand "))
        .collect()
}

/// The issue list groups its rows (headway:headway/office-flower-churn): by
/// status once the Display menu says so, a header folds its rows away and back, a header's `+`
/// adds a card that lands in that group, and grouping by priority gives the
/// card added under a priority's header that priority. Behavioural
/// (accesskit only), so it runs without lavapipe.
#[test]
fn issue_list_groups_rows_folds_and_adds_to_a_group() {
    const NEW_TODO: &str = "Card added under Todo";
    const NEW_URGENT: &str = "Card added under the top priority";
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 1000.0));
    seed_side_board(&mut harness);

    open_list_all_boards(&mut harness);
    wait_for_label(&mut harness, SIDE_CARD);
    group_list_by_status(&mut harness);
    // Grouped by status: the side board's Todo and the demo board's are one
    // group, and the rows drop the status circle the header already says.
    let headers = group_headers(&harness);
    assert!(
        headers.contains(&"Collapse Todo".to_string()),
        "{headers:?}"
    );

    // Folding Todo hides the side card, a Todo card; unfolding brings it back.
    harness.get_by_label("Collapse Todo").click();
    wait_for_absent(&mut harness, SIDE_CARD);
    harness.get_by_label("Expand Todo").click();
    wait_for_label(&mut harness, SIDE_CARD);

    // Todo's `+` opens a composer for the group; Enter adds the card, and it
    // lands under Todo (folding Todo hides it).
    let todo = headers
        .iter()
        .position(|h| h == "Collapse Todo")
        .expect("a Todo header");
    harness
        .query_all_by_label("+")
        .nth(todo)
        .expect("Todo's +")
        .click();
    wait_for_label(&mut harness, "New issue in");
    focused_text_input(&harness).type_text(NEW_TODO);
    harness.key_press(egui::Key::Enter);
    wait_for_label(&mut harness, NEW_TODO);
    harness.press_key(egui::Key::Escape);
    wait_for_absent(&mut harness, "New issue in");
    harness.get_by_label("Issues");
    harness.get_by_label("Collapse Todo").click();
    wait_for_absent(&mut harness, NEW_TODO);
    harness.get_by_label("Expand Todo").click();

    // Grouped by priority, the first header is the most urgent level any
    // card has; a card added there gets that priority, and so lands there.
    harness.get_by_label("☰ Display").click();
    wait_for_label(&mut harness, "Grouping");
    harness
        .query_all_by_label("Priority")
        .next()
        .expect("the Grouping menu's Priority chip")
        .click();
    harness.run_ok();
    harness.press_key(egui::Key::Escape);
    wait_for_absent(&mut harness, "Sub-grouping");
    let headers = group_headers(&harness);
    assert_eq!(
        headers.last().map(String::as_str),
        Some("Collapse No priority")
    );
    let top = headers[0].trim_start_matches("Collapse ").to_string();
    harness
        .query_all_by_label("+")
        .next()
        .expect("the top priority's +")
        .click();
    wait_for_label(&mut harness, "New issue in");
    focused_text_input(&harness).type_text(NEW_URGENT);
    harness.key_press(egui::Key::Enter);
    wait_for_label(&mut harness, NEW_URGENT);
    harness.press_key(egui::Key::Escape);
    // The priority rides on the add itself; give the ingest frames to fold.
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.get_by_label(&format!("Collapse {top}")).click();
        harness.run_ok();
        if harness.query_by_label(NEW_URGENT).is_none() {
            break;
        }
        harness.get_by_label(&format!("Expand {top}")).click();
        harness.run_ok();
        assert!(Instant::now() < deadline, "the new card never took {top}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The issue list's fold keys (headway:notedeck/ice-basket-taxi), through
/// chrome's keymap over the list grouped by status: `j` lands on the first
/// header and then its first row, `za` folds that row's group, `j` from its
/// header skips the folded rows onto the next header, Enter there folds it as
/// a click does, and `zR` opens every group again. Behavioural (accesskit
/// only), so it runs without lavapipe.
#[test]
fn issue_list_fold_keys_fold_groups_and_skip_their_rows() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 1000.0));
    seed_side_board(&mut harness);
    open_list_all_boards(&mut harness);
    wait_for_label(&mut harness, SIDE_CARD);
    group_list_by_status(&mut harness);
    let headers = group_headers(&harness);
    assert!(headers.len() >= 2, "{headers:?}");
    assert!(
        headers.iter().all(|h| h.starts_with("Collapse ")),
        "{headers:?}"
    );
    let name = |header: &str| header.trim_start_matches("Collapse ").to_string();
    let (first, second) = (name(&headers[0]), name(&headers[1]));

    press_board_keys(&mut harness, &[egui::Key::J, egui::Key::J]);
    press_board_keys(&mut harness, &[egui::Key::Z, egui::Key::A]);
    wait_for_label(&mut harness, &format!("Expand {first}"));
    press_board_keys(&mut harness, &[egui::Key::J, egui::Key::Enter]);
    wait_for_label(&mut harness, &format!("Expand {second}"));
    assert!(
        harness.query_by_label("Issues").is_some(),
        "Enter on a header folds it rather than opening a card"
    );

    harness.press_key(egui::Key::Z);
    harness.run_ok();
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    harness.run_ok();
    wait_for_label(&mut harness, &format!("Collapse {first}"));
    assert_eq!(group_headers(&harness), headers, "zR opens every group");
}

/// Snapshot: the issue list's keyboard cursor resting on a group header
/// (headway:notedeck/ice-basket-taxi), the second one, `]g` from the first,
/// tinted and ringed as a cursor row is.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_list_group_cursor() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    seed_side_board(&mut harness);
    open_issue_list(&mut harness);
    group_list_by_status(&mut harness);
    press_board_keys(&mut harness, &[egui::Key::J]);
    press_board_keys(&mut harness, &[egui::Key::CloseBracket, egui::Key::G]);
    harness.run_steps(3);
    harness.snapshot("headway_list_group_cursor");
}

/// Snapshot: the issue list with `?` pinning its key strip, the view keys
/// (`gt`/`gT`, `go`, `gs`; headway:notedeck/mercy-unique-foil) among its
/// fold and navigation keys, and with the cursor on a row the card keys
/// after them (headway:notedeck/exile-finger-birth). Ordered by work order,
/// so `J`/`K` reorder among the list's own keys
/// (headway:notedeck/until-object-oak).
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_list_key_hints() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    seed_side_board(&mut harness);
    open_issue_list(&mut harness);
    group_list_by_status(&mut harness);
    harness.get_by_label("☰ Display").click();
    wait_for_label(&mut harness, "Ordering");
    harness.get_by_label("Work order").click();
    harness.run_ok();
    harness.press_key(egui::Key::Escape);
    wait_for_absent(&mut harness, "Ordering");
    // Todo's first row: In Progress leads the groups, and its one card has
    // nowhere to move, so `J`/`K` aren't offered on it.
    press_board_keys(
        &mut harness,
        &[egui::Key::J, egui::Key::J, egui::Key::J, egui::Key::J],
    );
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::Questionmark);
    wait_for_label(&mut harness, "save view");
    wait_for_label(&mut harness, "reorder");
    harness.run_steps(3);
    harness.snapshot("headway_list_key_hints");
}

/// Drag the list row labelled `from` onto the upper half of the row
/// labelled `onto` and let go there, a frame per pointer move, the way a
/// hand drags (egui's drag-and-drop starts only once the pointer has moved).
fn drag_row_above(harness: &mut Harness<'static, HeadwayTestState>, from: &str, onto: &str) {
    let rect = |harness: &Harness<'static, HeadwayTestState>, label: &str| {
        harness
            .get_by_label(label)
            .accesskit_node()
            .bounding_box()
            .expect("laid out")
    };
    let (a, b) = (rect(harness, from), rect(harness, onto));
    let start = egui::pos2(((a.x0 + a.x1) / 2.0) as f32, ((a.y0 + a.y1) / 2.0) as f32);
    let end = egui::pos2(start.x, (b.y0 + 1.0) as f32);
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    harness.event(egui::Event::PointerMoved(start));
    harness.step();
    harness.event(button(start, true));
    harness.step();
    for step in 1..=8 {
        let pos = start + (end - start) * (step as f32 / 8.0);
        harness.event(egui::Event::PointerMoved(pos));
        harness.step();
    }
    harness.event(button(end, false));
    harness.run_ok();
}

/// The demo board's work order as titles, folded fresh from the database.
fn demo_work_order(harness: &mut Harness<'static, HeadwayTestState>) -> Vec<String> {
    let state = harness.state_mut();
    let author = state.account.pubkey;
    let app_ctx = state.notedeck.app_context();
    let txn = Transaction::new(app_ctx.ndb).expect("txn");
    let boards = event::fold_board(app_ctx.ndb, &txn, &author)
        .expect("folded")
        .finalize();
    let view = event::find_board(&boards, &author, store::BOARD_ID).expect("demo board");
    let root = event::Container::BoardRoot(view.id.clone());
    headway::traversal::work_order(view, &root)
        .iter()
        .map(|c| c.title.clone())
        .collect()
}

/// The issue list orders its rows (headway:headway/battle-stock-expire): by
/// priority by default, so Todo's low-priority card leads its unprioritised
/// one; Manual puts them back in board order; and ordered by work order a
/// row drags to a new place in the board's work order, written as sequence
/// ranks the board's own walk then follows. Behavioural (accesskit only), so
/// it runs without lavapipe.
#[test]
fn issue_list_orders_rows_and_drags_in_work_order() {
    const INLINE: &str = "Inline card creation";
    const LOW: &str = "Column reordering";
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 1000.0));
    let row_top = |harness: &Harness<'static, HeadwayTestState>, title: &str| {
        label_top(harness, title).expect("the row is on screen")
    };

    press_board_keys(&mut harness, &[egui::Key::G, egui::Key::I]);
    wait_for_label(&mut harness, INLINE);
    assert!(
        row_top(&harness, LOW) < row_top(&harness, INLINE),
        "by priority, low leads none"
    );

    harness.get_by_label("☰ Display").click();
    wait_for_label(&mut harness, "Ordering");
    harness.get_by_label("Manual").click();
    harness.run_ok();
    assert!(
        row_top(&harness, INLINE) < row_top(&harness, LOW),
        "manual is board order"
    );

    harness.get_by_label("Work order").click();
    harness.run_ok();
    harness.press_key(egui::Key::Escape);
    wait_for_absent(&mut harness, "Ordering");

    // The two Todo cards, both top-level, in whichever order the walk has
    // them (they were made in the same second); drag the later one above
    // the earlier.
    let walk = demo_work_order(&mut harness);
    let at = |title: &str| walk.iter().position(|t| t == title).expect("in the walk");
    let (first, second) = if at(INLINE) < at(LOW) {
        (INLINE, LOW)
    } else {
        (LOW, INLINE)
    };
    assert!(row_top(&harness, first) < row_top(&harness, second));
    drag_row_above(&mut harness, second, first);

    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        let walk = demo_work_order(&mut harness);
        let at = |title: &str| walk.iter().position(|t| t == title);
        if at(second) < at(first) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the drop never reordered the work order: {walk:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    // And the list, still in work order, follows it.
    harness.run_ok();
    assert!(row_top(&harness, second) < row_top(&harness, first));
}

/// The `headway:<board>/<word-id>` of the demo board's card titled `title`,
/// folded fresh from the database.
fn demo_card_ref(harness: &mut Harness<'static, HeadwayTestState>, title: &str) -> String {
    let state = harness.state_mut();
    let author = state.account.pubkey;
    let app_ctx = state.notedeck.app_context();
    let txn = Transaction::new(app_ctx.ndb).expect("txn");
    let boards = event::fold_board(app_ctx.ndb, &txn, &author)
        .expect("folded")
        .finalize();
    let view = event::find_board(&boards, &author, store::BOARD_ID).expect("demo board");
    let card = view
        .columns
        .iter()
        .flat_map(|c| c.cards.iter())
        .find(|c| c.title == title)
        .expect("the card");
    headway::wordid::card_ref(&view.id, card.id.bytes())
}

/// `J` in the issue list, grouped by status and ordered by work order
/// (headway:notedeck/until-object-oak): with the cursor on the earlier of
/// Todo's two cards, it moves that card past the later one, written as the
/// same sequence edit a drag makes, so the board's own walk follows; the
/// rows follow it and the cursor stays on the card. Behavioural (accesskit
/// only), so it runs without lavapipe.
#[test]
fn issue_list_shift_j_reorders_in_work_order() {
    const INLINE: &str = "Inline card creation";
    const LOW: &str = "Column reordering";
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 1000.0));
    let row_top = |harness: &Harness<'static, HeadwayTestState>, title: &str| {
        label_top(harness, title).expect("the row is on screen")
    };

    press_board_keys(&mut harness, &[egui::Key::G, egui::Key::I]);
    wait_for_label(&mut harness, INLINE);
    group_list_by_status(&mut harness);
    harness.get_by_label("☰ Display").click();
    wait_for_label(&mut harness, "Ordering");
    harness.get_by_label("Work order").click();
    harness.run_ok();
    harness.press_key(egui::Key::Escape);
    wait_for_absent(&mut harness, "Ordering");

    let walk = demo_work_order(&mut harness);
    let at = |title: &str| walk.iter().position(|t| t == title).expect("in the walk");
    let (first, second) = if at(INLINE) < at(LOW) {
        (INLINE, LOW)
    } else {
        (LOW, INLINE)
    };
    let first_ref = demo_card_ref(&mut harness, first);
    let on_first = |h: &Harness<'static, HeadwayTestState>| {
        h.state().headway.current_ref() == Some(first_ref.as_str())
    };
    for _ in 0..30 {
        if on_first(&harness) {
            break;
        }
        press_board_keys(&mut harness, &[egui::Key::J]);
    }
    assert!(on_first(&harness), "j never reached {first:?}");

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::J);
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        let walk = demo_work_order(&mut harness);
        let at = |title: &str| walk.iter().position(|t| t == title);
        if at(second) < at(first) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "J never reordered the work order: {walk:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    harness.run_ok();
    assert!(row_top(&harness, second) < row_top(&harness, first));
    assert!(on_first(&harness), "the cursor stays on the card it moved");
}

/// Archived cards are as reachable as live ones
/// (headway:headway/album-trouble-treat): `is:archived` in the board filter
/// opens the archived sheet with the query's other terms narrowing it, a title
/// there opens the card's detail, archived, with Restore, and the issue list's
/// `is:archived` lists them and opens the same detail. Behavioural (accesskit
/// only), so it runs without lavapipe.
#[test]
fn archived_cards_are_searchable_and_open_their_detail() {
    const SHELVED: &str = "Column reordering";
    const DROPPED: &str = "Sync cards across relays";
    const BANNER: &str = "This card is archived.";
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let ids = {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let app_ctx = state.notedeck.app_context();
        [
            demo_card_id(app_ctx.ndb, &author, SHELVED),
            demo_card_id(app_ctx.ndb, &author, DROPPED),
        ]
    };
    archive_demo_cards(&mut harness, &ids);
    wait_for_label(&mut harness, "View archived (2)");

    // The board filter hands an `is:archived` query to the archived sheet,
    // focused on its own field with the rest of the terms.
    type_key(&mut harness, egui::Key::Slash, "/");
    focused_text_input(&harness).type_text("is:archived reorder");
    wait_for_label(&mut harness, SHELVED);
    wait_for_absent(&mut harness, DROPPED);
    assert_eq!(
        focused_text_input(&harness).value().as_deref(),
        Some("reorder"),
        "the sheet's field holds the other terms"
    );

    // A title there opens the card's detail, archived, Restore one click away.
    harness.get_by_label(SHELVED).click();
    wait_for_label(&mut harness, BANNER);
    assert!(harness.query_all_by_label("Restore").next().is_some());
    harness.get_by_label("← Back").click();
    wait_for_absent(&mut harness, BANNER);

    // The issue list lists archived cards for `is:archived`, and only then.
    press_board_keys(&mut harness, &[egui::Key::G, egui::Key::I]);
    wait_for_label(&mut harness, "Issues");
    harness
        .get_by_role(egui::accesskit::Role::TextInput)
        .focus();
    harness
        .get_by_role(egui::accesskit::Role::TextInput)
        .type_text("is:archived");
    wait_for_label(&mut harness, "2 issues");
    harness.get_by_label(DROPPED).click();
    wait_for_label(&mut harness, BANNER);

    // Restore puts it back on the board, the detail still open on it. The
    // banner's comes first; the sidebar has another.
    harness
        .query_all_by_label("Restore")
        .next()
        .expect("the banner's Restore")
        .click();
    wait_for_absent(&mut harness, BANNER);
    harness.get_by_label(DROPPED);
}

/// The issue list across the demo board and a second one, on All issues so
/// the done card shows too, in the default layout: one ungrouped list, most
/// recently updated first (headway:headway/join-drum-margin).
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_list() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    seed_side_board(&mut harness);

    open_issue_list(&mut harness);
    harness.get_by_label("All issues").click();
    wait_for_label(&mut harness, "8 issues");
    harness.run_steps(3);
    harness.snapshot("headway_list");
}

/// The issue list with the pointer resting on the side board's row
/// (headway:headway/choose-plunge-once): the hovered row lifts faintly off
/// the panel, quieter than the group header bands, so it never reads as a
/// header.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_list_hover() {
    list_hover_snapshot(egui::ThemePreference::Dark, "headway_list_hover");
}

/// [`snapshot_headway_list_hover`] in the light theme, where the header band
/// is barely off white and the hover has to sit between them.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_list_hover_light() {
    list_hover_snapshot(egui::ThemePreference::Light, "headway_list_hover_light");
}

/// Open the issue list in `theme`, rest the pointer on the side board's
/// row, and snapshot it as `name`.
fn list_hover_snapshot(theme: egui::ThemePreference, name: &str) {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    harness.ctx.options_mut(|o| o.theme_preference = theme);
    seed_side_board(&mut harness);
    open_issue_list(&mut harness);
    // Grouped, so the header bands the hover must stay quieter than show.
    group_list_by_status(&mut harness);
    harness.get_by_label(SIDE_CARD).hover();
    harness.run_steps(3);
    harness.snapshot(name);
}

/// Open the issue list from the View menu, widen it to every board with the
/// scope chip, and wait for the side board's card, so both boards' rows have
/// folded in.
fn open_issue_list(harness: &mut Harness<'static, HeadwayTestState>) {
    harness.get_by_label("☰ View").click();
    harness.run_ok();
    harness.get_by_label("Issue list").click();
    wait_for_label(harness, "Headway ▾");
    harness.get_by_label("Headway ▾").click();
    wait_for_label(harness, "All boards");
    harness.get_by_label("All boards").click();
    wait_for_label(harness, SIDE_CARD);
}

/// The issue list opened from the demo board, scoped to it
/// (headway:headway/arm-monster-liquid): the header's chip names the board,
/// and its menu, open here, offers "All boards" and then each board.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_list_scope() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    seed_side_board(&mut harness);
    harness.get_by_label("☰ View").click();
    harness.run_ok();
    harness.get_by_label("Issue list").click();
    wait_for_label(&mut harness, "6 issues");
    harness.get_by_label("Headway ▾").click();
    wait_for_label(&mut harness, "All boards");
    harness.run_steps(3);
    harness.snapshot("headway_list_scope");
}

/// The issue list's Display menu open over the list
/// (headway:headway/end-kick-draft, headway:headway/office-flower-churn,
/// headway:headway/battle-stock-expire): grouping and sub-grouping chips,
/// "Show empty groups", the ordering chips with their direction toggle and
/// "Order completed by recency", then the display-property chips.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_list_display_menu() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    seed_side_board(&mut harness);
    open_issue_list(&mut harness);
    harness.get_by_label("☰ Display").click();
    wait_for_label(&mut harness, "Order completed by recency");
    harness.run_steps(3);
    harness.snapshot("headway_list_display_menu");
}

/// The issue list grouped by priority and sub-grouped by status
/// (headway:headway/office-flower-churn), on All issues so the done card shows:
/// Urgent to No priority, each split into its columns under indented
/// headers, the rows dropping the priority and status their headers say.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_list_grouped() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 1000.0));
    seed_side_board(&mut harness);
    open_issue_list(&mut harness);
    harness.get_by_label("All issues").click();
    wait_for_label(&mut harness, "8 issues");
    harness.get_by_label("☰ Display").click();
    wait_for_label(&mut harness, "Sub-grouping");
    // The chip rows go Grouping, Sub-grouping, then Display properties, so a
    // name's first chip is the grouping's and its second the sub-grouping's.
    harness
        .query_all_by_label("Priority")
        .next()
        .expect("the Grouping menu's Priority chip")
        .click();
    harness.run_ok();
    harness
        .query_all_by_label("Status")
        .nth(1)
        .expect("the Sub-grouping menu's Status chip")
        .click();
    harness.run_ok();
    harness.press_key(egui::Key::Escape);
    wait_for_absent(&mut harness, "Sub-grouping");
    harness.run_steps(3);
    harness.snapshot("headway_list_grouped");
}

/// The issue list in work order (headway:headway/battle-stock-expire),
/// caught mid-drag: the cards `nd headway next --ready` would hand out wear the
/// accent bar, and the row being dragged up shows the insertion line on the
/// row it would land above.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_list_work_order() {
    const INLINE: &str = "Inline card creation";
    const LOW: &str = "Column reordering";
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    seed_side_board(&mut harness);
    open_issue_list(&mut harness);
    harness.get_by_label("☰ Display").click();
    wait_for_label(&mut harness, "Ordering");
    harness.get_by_label("Work order").click();
    harness.run_ok();
    harness.press_key(egui::Key::Escape);
    wait_for_absent(&mut harness, "Ordering");

    // Whichever of the two Todo cards sits lower, drag it toward the upper
    // one's top edge and hold it there.
    let top = |harness: &Harness<'static, HeadwayTestState>, label: &str| {
        label_top(harness, label).expect("the row is on screen")
    };
    let (upper, lower) = if top(&harness, INLINE) < top(&harness, LOW) {
        (INLINE, LOW)
    } else {
        (LOW, INLINE)
    };
    let rect = |harness: &Harness<'static, HeadwayTestState>, label: &str| {
        harness
            .get_by_label(label)
            .accesskit_node()
            .bounding_box()
            .expect("laid out")
    };
    let (a, b) = (rect(&harness, lower), rect(&harness, upper));
    let start = egui::pos2(((a.x0 + a.x1) / 2.0) as f32, ((a.y0 + a.y1) / 2.0) as f32);
    let end = egui::pos2(start.x, (b.y0 + 1.0) as f32);
    harness.event(egui::Event::PointerMoved(start));
    harness.step();
    harness.event(egui::Event::PointerButton {
        pos: start,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    harness.step();
    for step in 1..=8 {
        let pos = start + (end - start) * (step as f32 / 8.0);
        harness.event(egui::Event::PointerMoved(pos));
        harness.step();
    }
    harness.run_steps(2);
    harness.snapshot("headway_list_work_order");
}

/// The issue list's `is:archived` (headway:headway/album-trouble-treat): two
/// archived demo cards, listed with the archived status, and nothing live;
/// then one of them opened, its detail under the archived banner.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_list_archived() {
    const SHELVED: &str = "Column reordering";
    const DROPPED: &str = "Sync cards across relays";
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 600.0));
    let ids = {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let app_ctx = state.notedeck.app_context();
        [
            demo_card_id(app_ctx.ndb, &author, SHELVED),
            demo_card_id(app_ctx.ndb, &author, DROPPED),
        ]
    };
    archive_demo_cards(&mut harness, &ids);
    wait_for_label(&mut harness, "View archived (2)");
    harness.get_by_label("☰ View").click();
    harness.run_ok();
    harness.get_by_label("Issue list").click();
    wait_for_label(&mut harness, "Issues");
    harness
        .get_by_role(egui::accesskit::Role::TextInput)
        .focus();
    harness
        .get_by_role(egui::accesskit::Role::TextInput)
        .type_text("is:archived");
    wait_for_label(&mut harness, "2 issues");
    harness.run_steps(3);
    harness.snapshot("headway_list_archived");

    // A row there opens the card's detail, archived: the banner, Restore.
    harness.get_by_label(SHELVED).click();
    wait_for_label(&mut harness, "This card is archived.");
    harness.run_steps(3);
    harness.snapshot("headway_archived_detail");
}

/// The inline card widget must render its content left-aligned even though the
/// notebook lays node content out centered (egui's `Ui::put` →
/// `centered_and_justified`). Reproduce that centered context and snapshot the
/// card, guarding against a regression to centered content.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_inline_card() {
    inline_card_snapshot(
        "inline_card",
        "Update headway-cli to use negentropy for sync",
        "headway",
    );
}

/// A card whose title and label carry colour emoji, drawn from notedeck's
/// bundled Noto COLRv1 font rather than as monochrome outlines.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_inline_card_colour_emoji() {
    inline_card_snapshot(
        "inline_card_colour_emoji",
        "🚀 Ship colour emoji 🎉 in notes",
        "🐛 bug",
    );
}

/// Render one inline card with `title` and a single `label`, centered the way
/// the notebook lays out node content, and snapshot it as `name`.
fn inline_card_snapshot(name: &str, title: &str, label: &str) {
    use notedeck_headway::{card_inline_ui, event::CardView};

    let tmpdir = tempfile::TempDir::new().unwrap();
    let ctx = egui::Context::default();
    let args: Vec<String> = vec!["notedeck-test".into(), "--testrunner".into()];
    let notedeck = Notedeck::init(&ctx, tmpdir.path(), &args);

    let card = CardView {
        id: nostrdb_net::NoteId::new([1u8; 32]),
        author: [0u8; 32],
        title: title.to_string(),
        description: String::new(),
        description_attachments: Vec::new(),
        labels: vec![label.to_string()],
        priority: headway::event::Priority::None,
        rank: String::new(),
        placed_at: 0,
        created_at: 0,
        updated_at: 0,
        comments: vec![],
        reviews: vec![],
        activity: vec![],
        parent: None,
        subissues: vec![],
        blocked_by: vec![],
        blocks: vec![],
        related: vec![],
        due: None,
        estimate: None,
        seq: None,
    };

    let mut installed = false;
    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(420.0, 160.0))
        .renderer(notedeck::software_renderer())
        .build_ui(move |ui| {
            if !installed {
                notedeck.setup(ui.ctx());
                notedeck::test_harness::hold_still(ui.ctx());
                installed = true;
            }
            let theme = notedeck::ColorTheme::current(ui.ctx());
            // Mimic the notebook's centered node layout.
            let rect = ui.available_rect_before_wrap();
            ui.put(rect, |ui: &mut egui::Ui| card_inline_ui(ui, &theme, &card));
        });

    harness.run_ok();
    harness.snapshot(name);
}

/// How a chip behaves when it meets the edge of a row — the three cases, top to
/// bottom in one 560px column:
///
/// 1. **Fits.** Drawn inline after the text, title in full.
/// 2. **Doesn't fit.** Breaks to a fresh row and draws in full there, the way a
///    word too long for the line would. egui does that for text on its own, but a
///    widget is placed at the cursor and has to fit into what remains, so the
///    chip measures itself first ([`notedeck_ui::inline_chip`]). Without it the
///    pill ellipsized away to nothing against the right edge with an empty row
///    waiting below.
/// 3. **Wider than a whole row.** Breaking can't help, so it truncates — one
///    line, never a second.
///
/// The whole pass runs under `style.wrap_mode = Some(Wrap)`, which is what Dave
/// used to force over its chat. A style override reaches inside every descendant
/// widget, so that folded a chip's title into a tall column of text; the label
/// now names its own wrap mode and can't be overridden from outside.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_inline_chip_row_wrapping() {
    use headway::event::ColumnPos;
    use notedeck_headway::{ChipStatus, card_chip_ui};

    let tmpdir = tempfile::TempDir::new().unwrap();
    let ctx = egui::Context::default();
    let args: Vec<String> = vec!["notedeck-test".into(), "--testrunner".into()];
    let notedeck = Notedeck::init(&ctx, tmpdir.path(), &args);

    let short = "cache the parse";
    let long = "notedeck_ui: cache per-frame markdown parse + reference scan";
    let column = ChipStatus::Column(ColumnPos { index: 1, count: 5 });

    let mut installed = false;
    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(560.0, 260.0))
        .renderer(notedeck::software_renderer())
        .build_ui(move |ui| {
            if !installed {
                notedeck.setup(ui.ctx());
                notedeck::test_harness::hold_still(ui.ctx());
                installed = true;
            }
            let theme = notedeck::ColorTheme::current(ui.ctx());
            // What Dave used to do to its whole chat pass.
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);

            let paragraph = |ui: &mut egui::Ui, lead: &str, title: &str| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.label(lead);
                    card_chip_ui(ui, &theme, title, column, InlineChrome::Pill);
                    ui.label("last.");
                });
                ui.add_space(12.0);
            };

            // 1. Room on the row: inline, in full.
            paragraph(ui, "Flagged by", short);
            // 2. Not enough room: breaks to its own row, still in full.
            paragraph(ui, "Scanning every block each frame is the cost flagged by", long);
            // 3. Longer than any row: truncates rather than growing a second line.
            paragraph(
                ui,
                "Blocked on",
                "notedeck_ui: resolve inline references in note content blocks, gated behind a NoteOptions bit",
            );
        });

    harness.run_ok();
    harness.snapshot("inline_chip_row_wrapping");
}

/// The compact chip shape ([`notedeck::RenderContext::Inline`]) previewed within
/// a run of flowing text — the Linear/GitHub target look, with the different
/// column-derived status icons.
///
/// NOTE: this lays the chips into a `horizontal_wrapped` paragraph directly to
/// show the *intended* within-line flow. The current `render_markdown_with_refs`
/// splice path still places a reference on its own row *between* markdown blocks
/// (md-stream wraps elements in `ui.vertical`), so wiring the chip to flow truly
/// inline — as a ref inline-element inside a paragraph — is separate scanner /
/// md-stream work (the epic's whisper-crop-merge + Dave demo steps).
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_inline_chip() {
    use headway::event::ColumnPos;
    use notedeck_headway::{ChipStatus, card_chip_ui};

    let tmpdir = tempfile::TempDir::new().unwrap();
    let ctx = egui::Context::default();
    let args: Vec<String> = vec!["notedeck-test".into(), "--testrunner".into()];
    let notedeck = Notedeck::init(&ctx, tmpdir.path(), &args);

    let mut installed = false;
    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(560.0, 200.0))
        .renderer(notedeck::software_renderer())
        .build_ui(move |ui| {
            if !installed {
                notedeck.setup(ui.ctx());
                notedeck::test_harness::hold_still(ui.ctx());
                installed = true;
            }
            let theme = notedeck::ColorTheme::current(ui.ctx());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label("Landed the fix in");
                // A board of 5 columns: index 2 → a "started" icon.
                card_chip_ui(
                    ui,
                    &theme,
                    "Render inline references as chips",
                    ChipStatus::Column(ColumnPos { index: 2, count: 5 }),
                    InlineChrome::Pill,
                );
                ui.label("which unblocks");
                // index 0 → the backlog icon.
                card_chip_ui(
                    ui,
                    &theme,
                    "Thread AppContext through Dave",
                    ChipStatus::Column(ColumnPos { index: 0, count: 5 }),
                    InlineChrome::Pill,
                );
                ui.label("and closes out the epic — superseding");
                // Archived (no live column) → the archive box.
                card_chip_ui(
                    ui,
                    &theme,
                    "The earlier sketch",
                    ChipStatus::Archived,
                    InlineChrome::Pill,
                );
                ui.label("entirely.");
            });
        });

    harness.run_ok();
    harness.snapshot("inline_chip");
}

/// Open the first column's "⋯" overflow menu (there's one per column, so query
/// all and take the leftmost) and run a frame so the popup is present.
fn open_first_column_menu(harness: &mut Harness<'static, HeadwayTestState>) {
    harness
        .get_all_by_label("⋯")
        .next()
        .expect("at least one column menu")
        .click();
    harness.run_ok();
}

/// Drive the add-column flow through the real UI: open the composer, type a
/// title, commit, and confirm a column was added and the composer closed.
/// This exercises the full button → BoardAction → event ingest → reload path.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn add_column_flow() {
    // Wide enough that all five seeded columns plus the "+ Add column"
    // affordance are on-screen, so the simulated clicks land on them. Five
    // 280px columns plus the add-column frame and gaps overflow 1600px, which
    // would clip the affordance off the scroll area and make the click miss.
    let mut harness = headway_harness(egui::Vec2::new(2000.0, 800.0));

    // Precondition: the seeded board has five columns.
    harness.get_by_label("7 cards · 5 columns");

    // Open the add-column composer.
    harness.get_by_label("+ Add column").click();
    harness.run_ok();

    // Type into the (auto-focused) composer field, then commit via "Add". The
    // field has no label, so target it by focus.
    focused_text_input(&harness).focus();
    focused_text_input(&harness).type_text("Ideas");
    harness.run_ok();
    harness.get_by_label("Add").click();

    // A sixth column now exists (asserted via the always-visible board summary,
    // since the new column itself renders off-screen to the right). The ingest
    // is async, so wait for the reload.
    wait_for_label(&mut harness, "7 cards · 6 columns");
    assert!(
        harness.query_by_label("Add").is_none(),
        "composer should close after adding a column"
    );
}

/// Rename a column via its "⋯" menu: open menu → Rename → replace the inline
/// field's text → commit with Enter, and confirm the new title replaced the old.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn rename_column_flow() {
    let mut harness = headway_harness(egui::Vec2::new(1600.0, 800.0));

    harness.get_by_label("Backlog"); // precondition

    open_first_column_menu(&mut harness);
    harness.get_by_label("Rename").click();
    harness.run_ok();

    // The header is now an inline field seeded with "Backlog". Select all
    // (Command+A maps to egui's select-all), replace it, and commit with Enter.
    focused_text_input(&harness).focus();
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    harness.run_ok();
    focused_text_input(&harness).focus();
    focused_text_input(&harness).type_text("Inbox");
    harness.run_ok();
    focused_text_input(&harness).focus();
    harness.key_press(egui::Key::Enter);

    wait_for_label(&mut harness, "Inbox");
    wait_for_absent(&mut harness, "Backlog");
}

/// Reorder a column via its "⋯" menu: Move right shifts Backlog past Todo.
/// Asserted by comparing the columns' on-screen x positions.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn reorder_column_flow() {
    let mut harness = headway_harness(egui::Vec2::new(1600.0, 800.0));

    let backlog_x = harness
        .get_by_label("Backlog")
        .accesskit_node()
        .bounding_box()
        .unwrap()
        .x0;
    let todo_x = harness
        .get_by_label("Todo")
        .accesskit_node()
        .bounding_box()
        .unwrap()
        .x0;
    assert!(backlog_x < todo_x, "precondition: Backlog is left of Todo");

    open_first_column_menu(&mut harness);
    harness.get_by_label("Move right").click();

    // Wait for the reordered board to materialise (Backlog moves right of Todo).
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        let backlog_x = harness
            .get_by_label("Backlog")
            .accesskit_node()
            .bounding_box()
            .unwrap()
            .x0;
        let todo_x = harness
            .get_by_label("Todo")
            .accesskit_node()
            .bounding_box()
            .unwrap()
            .x0;
        if backlog_x > todo_x {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Backlog never moved right of Todo"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Delete a column via its "⋯" menu. Unlike the old in-memory model, deleting a
/// column doesn't destroy its cards: they're separate events and fall back to
/// the first column, so the board keeps all seven cards but drops to four
/// columns.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn delete_column_flow() {
    let mut harness = headway_harness(egui::Vec2::new(1600.0, 800.0));

    harness.get_by_label("7 cards · 5 columns"); // precondition

    open_first_column_menu(&mut harness);
    harness.get_by_label("Delete column").click();

    wait_for_absent(&mut harness, "Backlog");
    // Cards survive the column removal (they reflow into the first column).
    harness.get_by_label("7 cards · 4 columns");
}

/// Drive the add-card flow: open a column's composer, type a title, commit with
/// Enter, and confirm the new card shows up in that column. Then — without
/// re-opening the composer — type a second title and commit again, exercising
/// the rapid-entry path where the composer stays open and focused after an add.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn add_card_flow() {
    let mut harness = headway_harness(egui::Vec2::new(1600.0, 800.0));

    harness.get_by_label("7 cards · 5 columns"); // precondition

    // The first "+ Add card" affordance belongs to the leftmost column (Backlog).
    harness
        .get_all_by_label("+ Add card")
        .next()
        .expect("an add-card affordance")
        .click();
    harness.run_ok();

    // Enter (not the "Add" button) must commit the card — the composer is a
    // multiline field, which swallows Enter into a newline, so this is the path
    // that used to silently do nothing.
    harness
        // The card composer is multiline, so it has the MultilineTextInput role.
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .focus();
    harness
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .type_text("Write integration tests");
    harness.run_ok();
    harness
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .focus();
    harness.key_press(egui::Key::Enter);

    wait_for_label(&mut harness, "Write integration tests");
    harness.get_by_label("8 cards · 5 columns");

    // Rapid entry: the composer is still open and focused, so a second title can
    // go straight in without clicking "+ Add card" again.
    harness
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .focus();
    harness
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .type_text("Ship the feature");
    harness.run_ok();
    harness
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .focus();
    harness.key_press(egui::Key::Enter);

    wait_for_label(&mut harness, "Ship the feature");
    harness.get_by_label("9 cards · 5 columns");
}

/// Regression: when a column's cards overflow its height you must still be able
/// to scroll all the way down to the "+ Add card" button. `column_ui` sized the
/// column frame's min-height to the *pre-margin* available height, so the frame
/// plus its inner margin overflowed the viewport and clipped the bottom of the
/// card list beneath the board — worse the more the UI was zoomed in.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn add_card_reachable_when_column_overflows() {
    // Narrow enough that the columns overflow horizontally (so the board shows a
    // horizontal scrollbar along the bottom) and short enough that the Backlog
    // column's three cards overflow vertically.
    let mut harness = headway_harness(egui::Vec2::new(700.0, 300.0));

    // Hover the first (Backlog) column and wheel it to the bottom.
    let col = harness
        .get_by_label("Backlog")
        .accesskit_node()
        .bounding_box()
        .unwrap();
    let pos = egui::pos2(col.x0 as f32 + 20.0, col.y0 as f32 + 90.0);
    for _ in 0..40 {
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(pos));
        harness.input_mut().events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -120.0),
            // A discrete wheel notch, as egui-winit reports a mouse wheel.
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::default(),
        });
        harness.run_ok();
    }

    // The add-card button, fully scrolled, must land inside the board's padded
    // content area with the column's own bottom margin intact below it — not
    // flush against (or past) the board edge. The board frame reserves SPACING_LG
    // (16pt) of bottom padding and each column reserves SPACING_SM (8pt); the
    // button's bottom must clear both. Before the fix the column overflowed its
    // slot and the button sat exactly on the board edge (failing this bound).
    let limit = harness.ctx.content_rect().max.y - 16.0 - 8.0;
    let btn = harness
        .get_all_by_label("+ Add card")
        .next()
        .expect("an add-card affordance")
        .accesskit_node()
        .bounding_box()
        .unwrap();
    assert!(
        btn.y1 as f32 <= limit,
        "add-card button bottom {} should sit within the padded board area \
         (limit {limit}); the column is overflowing its slot",
        btn.y1,
    );
}

// ---------------------------------------------------------------------------
// Coordinate-aware board addressing, end to end (headway:headway/visa-water-sniff)
//
// These drive the *wired* experience the parent card's unit/integration tests
// couldn't reach: the real egui render loop routing an owner's own shared board
// through the multi-writer fold, the switcher keeping same-slug boards distinct,
// and the saved selection surviving a restart by coordinate.
// ---------------------------------------------------------------------------

/// The active board's switcher button label — its title plus the dropdown caret,
/// exactly as `board_switcher` composes it (`"{title}  ▾"`, two spaces). The demo
/// board is titled "Headway".
const SWITCHER_LABEL: &str = "Headway  ▾";

/// Poll the shared board at `board_addr` (async ingest) until its sealed
/// definition has folded in, returning the folded view. Sleeps between reads
/// rather than pumping frames — the caller holds an `AppContext` borrow — so it
/// waits on the ndb writer thread, not the render loop. Panics past a deadline.
fn wait_shared_board(ndb: &Ndb, board_addr: &str, team_pubkey: &Pubkey) -> event::BoardView {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        {
            let txn = Transaction::new(ndb).expect("txn");
            if let Some(view) =
                event::load_shared_board(ndb, &txn, board_addr, std::slice::from_ref(team_pubkey))
            {
                return view;
            }
        }
        assert!(
            Instant::now() < deadline,
            "shared board {board_addr:?} definition never folded"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Poll `author`'s own board `slug` (async ingest) until it has folded in,
/// returning the folded view. The own-board analogue of [`wait_shared_board`].
fn wait_own_board(ndb: &Ndb, author: &Pubkey, slug: &str) -> event::BoardView {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        {
            let txn = Transaction::new(ndb).expect("txn");
            if let Some(view) = event::load_board(ndb, &txn, author, slug) {
                return view;
            }
        }
        assert!(Instant::now() < deadline, "own board {slug:?} never folded");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Pump frames until `author`'s persisted board preference (kind-30623, read back
/// through the app's own nostrdb) resolves to `slug`, or panic past a deadline.
/// Used to fence a restart against racing an un-committed preference save.
fn wait_for_saved_slug(
    harness: &mut Harness<'static, HeadwayTestState>,
    author: &Pubkey,
    slug: &str,
) {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        let saved = {
            let state = harness.state_mut();
            let app_ctx = &mut state.notedeck.app_context();
            event::load_board_pref(app_ctx.ndb, author)
        };
        if saved.as_ref().map(|c| c.slug.as_str()) == Some(slug) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "board preference never persisted {slug:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Ingest a self-addressed kind-1082 key-share naming `board_addr`, derived from a
/// fresh deterministic root (`root_fill`) — the db half of the account joining
/// that board's channel. The app's live key-share poll then reconstructs the
/// roster and lists the board in the switcher; a shared board with no sealed
/// definition simply falls back to its slug for a title.
fn ingest_keyshare(
    ndb: &Ndb,
    sender: &FullKeypair,
    recipient: &Pubkey,
    root_fill: u8,
    board_addr: &str,
) {
    let root = [root_fill; 32];
    // TEMPORARY, with the phase markers in `snapshot_switcher_same_slug_boards`
    // (headway:notedeck/man-eight-damp). Those narrowed the SIGILL to this
    // function; these two split it again, because the crypto here runs in two
    // different places. `gift_wrapped_keyshare` seals in Rust on this thread;
    // `process_event` hands the wrap to nostrdb's ingester thread, which
    // unwraps it in C. Which marker is last says which. Remove with them.
    eprintln!("PHASE keyshare {root_fill:#x}: sealing");
    let giftwrap = common::gift_wrapped_keyshare(sender, recipient, &root, Some(board_addr), None);
    eprintln!("PHASE keyshare {root_fill:#x}: sealed, submitting");
    ndb.process_event(&format!("[\"EVENT\",\"kg\",{giftwrap}]"))
        .expect("ingest keyshare giftwrap");
    eprintln!("PHASE keyshare {root_fill:#x}: submitted");
}

/// Deliverable 1 (behavioural, no lavapipe): a board you OWN and shared routes
/// through the multi-writer shared fold in the real render loop, so a co-member's
/// card — authored by a *second* keypair, sealed under the team key, anchored at
/// your coordinate — shows in YOUR UI. Before the coordinate-addressing fix the
/// owner's own shared board folded author-scoped, so this card was invisible.
///
/// Mirrors `shared_board_folds_via_cache`'s SNS setup but proves it through
/// `update()` + `render()` rather than the cache in isolation.
#[test]
fn own_shared_board_folds_teammate_card_in_render() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let account = test_keypair();

    // A distinct second member authors the card that must surface in the owner's
    // fold — the whole point of the fix.
    let teammate = fixed_keypair(0x2b);
    const TEAMMATE_CARD: &str = "co-member sealed card";

    // A fixed team_root (distinctive bytes) → deterministic channel keys.
    let mut root = [0u8; 32];
    root[0] = 0x53;
    root[31] = 0x11;
    let channel = store::SnsChannel {
        keys: nostrdb_net::sns::derive_sns_keys(&root).expect("derive sns keys"),
    };
    let team_pubkey = channel.keys.team_keypair.pubkey;

    // The active board defaults to the account's own `headway` coordinate; the
    // self-share names exactly that coordinate, so once the roster reconstructs it
    // the active board routes through the shared fold with no explicit switch.
    let board_addr = event::board_address(&account.pubkey, store::BOARD_ID);

    {
        let state = harness.state_mut();
        let app_ctx = &mut state.notedeck.app_context();
        let ndb: &Ndb = app_ctx.ndb;

        // Register the channel root so nostrdb unwraps its kind-1081 envelopes on
        // ingest (the app re-registers idempotently once it sees the 1082).
        assert!(ndb.add_team_root(&root), "team root registers");

        // Self-share: gift-wrap a kind-1082 key-share to the account naming the
        // coordinate, so `teams_from_ndb` reconstructs the roster (a team-of-one)
        // and the app's live key-share poll flips the active board to shared. This
        // share must name our fixed `root` (the channel we seal into below), so
        // build it explicitly rather than through `ingest_keyshare`'s fresh root.
        let giftwrap = common::gift_wrapped_keyshare(
            &account,
            &account.pubkey,
            &root,
            Some(&board_addr),
            None,
        );
        ndb.process_event(&format!("[\"EVENT\",\"kg\",{giftwrap}]"))
            .expect("ingest keyshare");

        // Seal the board definition into the channel (owner-authored). A shared
        // board has no plaintext leg, so the definition itself must travel sealed
        // for `fold_shared_board` to resolve the board at all.
        let cols = vec![
            event::ColumnDef::new("backlog", "Backlog"),
            event::ColumnDef::new("todo", "Todo"),
            event::ColumnDef::new("done", "Done"),
        ];
        store::ingest_signed(
            ndb,
            event::build_board(store::BOARD_ID, "Shared board", "", &cols),
            &store::Signer::shared(&account.secret_key.secret_bytes(), &channel),
            &mut store::NoPublish,
        );

        // Wait for the sealed definition to fold in (async ingest), then seal a
        // card AUTHORED BY THE TEAMMATE off that shared view — `store::apply`
        // anchors it at the OWNER's coordinate (carried by `view.author`), the
        // coordinate the owner's own fold now gathers.
        let view = wait_shared_board(ndb, &board_addr, &team_pubkey);
        store::apply(
            ndb,
            store::BOARD_ID,
            &view,
            &teammate.pubkey,
            &store::Signer::shared(&teammate.secret_key.secret_bytes(), &channel),
            store::BoardAction::AddCard(store::NewCard {
                col: 0,
                title: TEAMMATE_CARD.to_string(),
                ..store::NewCard::default()
            }),
            &mut store::NoPublish,
        );
    }

    // Drive update()+render() until the teammate's card appears in the owner's UI:
    // proof the *active own* board routed through the shared fold and gathered a
    // co-member's coordinate-anchored, team-sealed card.
    wait_for_label(&mut harness, TEAMMATE_CARD);
}

/// Runtime click-through (behavioural, no lavapipe): drilling from the board into
/// a card enqueues exactly one chrome global-history push carrying that card's
/// route token, so the browser back chevron returns to the board. Drives a real
/// pointer click through `render()` and inspects the [`Navigator`] queue the
/// chrome would drain — the app-side half of the board↔card global-nav port.
#[test]
fn opening_a_card_pushes_a_global_nav_entry() {
    use notedeck::NavRequest;
    use notedeck_headway::HeadwayRoute;

    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));

    const CARD: &str = "Define nostr event model for boards";
    // A card title is a non-interactive label; a real pointer click lands on the
    // drag-source card surface beneath it and opens the detail (the same trick the
    // detail snapshots use). Then wait for the detail's "← Back" back affordance
    // so the board↔card diff has run and enqueued the push.
    harness.get_by_label(CARD).click();
    wait_for_label(&mut harness, "← Back");

    let state = harness.state_mut();
    let author = state.account.pubkey;
    let app_ctx = state.notedeck.app_context();
    let card = demo_card_id(app_ctx.ndb, &author, CARD);

    // Nothing drains the Navigator in this chrome-less harness, so every request
    // the app enqueued since boot is still here: opening one card must be exactly
    // one self-owned push carrying a `Card` route for the clicked card, its title
    // snapshotted for the history dropdown.
    let requests = app_ctx.navigator.take();
    let pushed: Vec<&HeadwayRoute> = requests
        .iter()
        .filter_map(|req| match req {
            NavRequest::Push(token) => token.downcast_ref::<HeadwayRoute>(),
            _ => None,
        })
        .collect();

    assert_eq!(
        pushed.len(),
        1,
        "opening a card pushes exactly one global-nav entry"
    );
    assert_eq!(
        pushed[0].selected_card(),
        Some(card),
        "push targets the clicked card"
    );
    assert_eq!(
        pushed[0].title(),
        Some(CARD),
        "the entry snapshots the card title for the history dropdown"
    );
}

/// Runtime round-trip (behavioural, no lavapipe): the chrome draws a global-history
/// entry via `render_nav` with its route token, so a `Card` token opens the detail
/// and — the browser back result — a `Board` token returns to the grid, regardless
/// of any stale selection. Proves `render_nav` seeds the open card from the nav
/// stack rather than lingering view-state, the app half of chrome-back.
#[test]
fn render_nav_seeds_board_and_card_from_the_route_token() {
    use notedeck_headway::HeadwayRoute;

    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));

    const CARD: &str = "Define nostr event model for boards";
    let card = {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let app_ctx = state.notedeck.app_context();
        demo_card_id(app_ctx.ndb, &author, CARD)
    };

    // Chrome pushes a Card entry: render_nav seeds that card, so its detail opens
    // (the "← Back" back affordance is only in the detail top bar).
    harness.state_mut().nav_token = Some(std::rc::Rc::new(HeadwayRoute::card(
        card,
        Some(CARD.into()),
    )));
    wait_for_label(&mut harness, "← Back");

    // Chrome-back pops to the board's root entry (a `Board` token): render_nav
    // reseeds no open card, so the grid returns even though the detail was just up.
    harness.state_mut().nav_token = Some(std::rc::Rc::new(HeadwayRoute::Board));
    wait_for_absent(&mut harness, "← Back");
    wait_for_label(&mut harness, "7 cards · 5 columns");
}

/// Run `git -C <dir> <args>` for the review fixture repo, panicking with git's
/// stderr on failure; returns stdout, trimmed.
fn fixture_git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Pump frames until at least one widget carries `label`. Unlike
/// [`wait_for_label`] this tolerates several (a diff's file path is both a
/// summary row and a file header).
fn wait_for_any_label(harness: &mut Harness<'static, HeadwayTestState>, label: &str) {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        if harness.query_all_by_label(label).next().is_some() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {label:?}; on screen:\n{}",
            tree_text(harness)
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Behavioural (no lavapipe): a card carrying a review record shows it in the
/// detail's Review section, and "Review diff" opens the review pane, which
/// resolves the commit off the UI thread and draws its diff. The record points
/// at a fixture repo on this host, so resolution is local — no fetch — and the
/// test waits on the diff's file path, the pane's terminal state. Opening the
/// pane also pushes exactly one `Review` global-nav entry for the card.
#[test]
fn review_diff_opens_the_review_pane_with_the_commit() {
    use notedeck::NavRequest;
    use notedeck_headway::HeadwayRoute;

    const CARD: &str = "Define nostr event model for boards";
    const FILE: &str = "src/reviewed.rs";

    // A one-commit repo touching FILE, on a named branch.
    let repo = tempfile::tempdir().expect("repo dir");
    let dir = repo.path();
    fixture_git(dir, &["init", "-q", "-b", "review-branch"]);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join(FILE), "fn reviewed() {}\n").unwrap();
    fixture_git(dir, &["add", "."]);
    fixture_git(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "reviewed: add the reviewed fn",
        ],
    );
    let sha = fixture_git(dir, &["rev-parse", "HEAD"]);

    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let card = {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let secret = state.account.secret_key.secret_bytes();
        let app_ctx = &mut state.notedeck.app_context();
        let card = demo_card_id(app_ctx.ndb, &author, CARD);

        let txn = Transaction::new(app_ctx.ndb).expect("txn");
        let reducer = headway::event::fold_board(app_ctx.ndb, &txn, &author).expect("folded");
        let boards = reducer.finalize();
        let view =
            headway::event::find_board(&boards, &author, store::BOARD_ID).expect("demo board");
        store::apply(
            app_ctx.ndb,
            store::BOARD_ID,
            view,
            &author,
            &store::Signer::new(&secret, None),
            store::BoardAction::AddReview {
                card,
                review: event::ReviewFields {
                    commit: Some(sha.clone()),
                    title: Some("reviewed: add the reviewed fn".to_string()),
                    branch: Some("review-branch".to_string()),
                    // Recorded on this host, so the resolver uses `path` itself.
                    host: headway::git::host_name(),
                    path: Some(dir.to_string_lossy().into_owned()),
                    ..Default::default()
                },
                sources: Vec::new(),
            },
            &mut store::NoPublish,
        );
        card
    };

    harness.get_by_label(CARD).click();
    // The record's short sha is the detail row's own button, once it folds in
    // (and the sidebar's too, as the newest record).
    wait_for_any_label(&mut harness, &sha[..12]);
    harness.get_by_label("± Review diff").click_accesskit();
    wait_for_any_label(&mut harness, FILE);

    let requests = harness.state_mut().notedeck.app_context().navigator.take();
    let reviews: Vec<&HeadwayRoute> = requests
        .iter()
        .filter_map(|req| match req {
            NavRequest::Push(token) => token.downcast_ref::<HeadwayRoute>(),
            _ => None,
        })
        .filter(|route| route.review_card().is_some())
        .collect();
    assert_eq!(reviews.len(), 1, "opening the review pushes one entry");
    assert_eq!(reviews[0].review_card(), Some(card));
    assert_eq!(reviews[0].selected_card(), Some(card));
    // "Review diff" opens on the newest record, which the route names as `None`.
    assert_eq!(reviews[0].review_target().map(|t| t.record), Some(None));

    // Escape closes the pane back to the card's detail.
    harness.press_key(egui::Key::Escape);
    wait_for_label(&mut harness, "± Review diff");
}

/// Commit `file` (containing `body`) in the fixture repo `dir` with subject
/// `subject`, returning the new commit's sha.
fn fixture_commit(dir: &std::path::Path, file: &str, body: &str, subject: &str) -> String {
    let path = dir.join(file);
    std::fs::create_dir_all(path.parent().expect("file has a parent")).unwrap();
    std::fs::write(path, body).unwrap();
    fixture_git(dir, &["add", "."]);
    fixture_git(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            subject,
        ],
    );
    fixture_git(dir, &["rev-parse", "HEAD"])
}

/// Behavioural (no lavapipe): a `Review` route carries which record the pane
/// shows. With two records on a card, an entry naming the one that isn't the
/// head opens the pane on it (its subject in the record summary, its commit's
/// file in the diff), and an entry naming no record opens the head — so
/// back/forward onto a review reproduces what it showed rather than reusing the
/// pane's last pick.
///
/// Both records land in the same second, so which is the head (newest first,
/// the id breaking the tie) is read back off the fold rather than assumed.
#[test]
fn review_route_opens_the_record_it_names() {
    use notedeck_headway::HeadwayRoute;

    const CARD: &str = "Define nostr event model for boards";
    // (file, subject) per fixture commit.
    const COMMITS: [(&str, &str); 2] = [
        ("src/first.rs", "first: one reviewed commit"),
        ("src/second.rs", "second: another reviewed commit"),
    ];

    let repo = tempfile::tempdir().expect("repo dir");
    let dir = repo.path();
    fixture_git(dir, &["init", "-q", "-b", "review-branch"]);
    let shas: Vec<String> = COMMITS
        .iter()
        .map(|(file, subject)| fixture_commit(dir, file, "fn reviewed() {}\n", subject))
        .collect();

    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let (card, author) = {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let secret = state.account.secret_key.secret_bytes();
        let app_ctx = &mut state.notedeck.app_context();
        let card = demo_card_id(app_ctx.ndb, &author, CARD);

        for (sha, (_, subject)) in shas.iter().zip(COMMITS) {
            let txn = Transaction::new(app_ctx.ndb).expect("txn");
            let reducer = headway::event::fold_board(app_ctx.ndb, &txn, &author).expect("folded");
            let boards = reducer.finalize();
            let view =
                headway::event::find_board(&boards, &author, store::BOARD_ID).expect("demo board");
            store::apply(
                app_ctx.ndb,
                store::BOARD_ID,
                view,
                &author,
                &store::Signer::new(&secret, None),
                store::BoardAction::AddReview {
                    card,
                    review: event::ReviewFields {
                        commit: Some(sha.clone()),
                        title: Some(subject.to_string()),
                        branch: Some("review-branch".to_string()),
                        host: headway::git::host_name(),
                        path: Some(dir.to_string_lossy().into_owned()),
                        ..Default::default()
                    },
                    sources: Vec::new(),
                },
                &mut store::NoPublish,
            );
        }
        (card, author)
    };

    // Both records fold in: each is a row in the card detail's Review section.
    harness.get_by_label(CARD).click();
    // (The newest is in the sidebar's Review block too.)
    for sha in &shas {
        wait_for_any_label(&mut harness, &sha[..12]);
    }
    // The head's commit, and the other record's id and commit.
    let (head, (other, other_commit)) = {
        let state = harness.state_mut();
        let app_ctx = state.notedeck.app_context();
        let txn = Transaction::new(app_ctx.ndb).expect("txn");
        let boards = headway::event::fold_board(app_ctx.ndb, &txn, &author)
            .expect("folded")
            .finalize();
        let view =
            headway::event::find_board(&boards, &author, store::BOARD_ID).expect("demo board");
        let reviews = &view.card(card).expect("card").reviews;
        assert_eq!(reviews.len(), 2, "both records folded");
        let commit_of = |i: usize| {
            let sha = reviews[i].fields.commit.as_deref();
            shas.iter()
                .position(|s| Some(s.as_str()) == sha)
                .expect("a fixture commit")
        };
        (commit_of(0), (reviews[1].id, commit_of(1)))
    };
    let (head_file, head_subject) = COMMITS[head];
    let (other_file, other_subject) = COMMITS[other_commit];

    // An entry naming the non-head record opens the pane on it.
    harness.state_mut().nav_token = Some(std::rc::Rc::new(HeadwayRoute::review(
        card,
        Some(other),
        Some(CARD.to_string()),
    )));
    wait_for_any_label(&mut harness, other_file);
    wait_for_label(&mut harness, other_subject);
    assert!(
        harness.query_by_label(head_subject).is_none(),
        "only the named record is summarised"
    );

    // Landing on the card's detail and then an entry naming no record opens
    // the head, not the record the pane last showed.
    harness.state_mut().nav_token = Some(std::rc::Rc::new(HeadwayRoute::card(card, None)));
    wait_for_label(&mut harness, "± Review diff");
    harness.state_mut().nav_token = Some(std::rc::Rc::new(HeadwayRoute::review(
        card,
        None,
        Some(CARD.to_string()),
    )));
    wait_for_any_label(&mut harness, head_file);
    wait_for_label(&mut harness, head_subject);
    assert!(harness.query_by_label(other_subject).is_none());
}

/// Fold the demo board fresh off the harness's db and apply `action` to it,
/// signed by the harness account.
fn apply_demo_action(harness: &mut Harness<'static, HeadwayTestState>, action: store::BoardAction) {
    let state = harness.state_mut();
    let author = state.account.pubkey;
    let secret = state.account.secret_key.secret_bytes();
    let app_ctx = state.notedeck.app_context();
    let txn = Transaction::new(app_ctx.ndb).expect("txn");
    let boards = headway::event::fold_board(app_ctx.ndb, &txn, &author)
        .expect("folded")
        .finalize();
    let view = headway::event::find_board(&boards, &author, store::BOARD_ID).expect("demo board");
    store::apply(
        app_ctx.ndb,
        store::BOARD_ID,
        view,
        &author,
        &store::Signer::new(&secret, None),
        action,
        &mut store::NoPublish,
    );
}

/// Move the demo card `card` to the end of the In Review column, and wait for
/// the move to fold in so the next one ranks after it.
fn move_to_in_review(harness: &mut Harness<'static, HeadwayTestState>, card: NoteId) {
    let to_row = {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let app_ctx = state.notedeck.app_context();
        let txn = Transaction::new(app_ctx.ndb).expect("txn");
        let boards = headway::event::fold_board(app_ctx.ndb, &txn, &author)
            .expect("folded")
            .finalize();
        let view =
            headway::event::find_board(&boards, &author, store::BOARD_ID).expect("demo board");
        view.columns[IN_REVIEW_COL].cards.len()
    };
    apply_demo_action(
        harness,
        store::BoardAction::MoveCard {
            card,
            to_col: IN_REVIEW_COL,
            to_row,
        },
    );
    wait_for_card_column(harness, card, "In Review");
}

/// The demo board's In Review column, by index.
const IN_REVIEW_COL: usize = 3;

/// What the app asked the global nav for since boot, as
/// [`queue_pushes_and_last_back`] counts it.
#[derive(Debug, PartialEq, Eq)]
struct QueueNav {
    /// Every [`HeadwayRoute::ReviewQueue`] push.
    pushes: usize,
    /// Whether the last request of all was a back.
    last_back: bool,
}

/// Every [`HeadwayRoute::ReviewQueue`] push the app has enqueued since boot
/// (nothing drains the Navigator in these harnesses), and whether the last
/// request of all was a back.
fn queue_pushes_and_last_back(harness: &mut Harness<'static, HeadwayTestState>) -> QueueNav {
    use notedeck::NavRequest;
    use notedeck_headway::HeadwayRoute;

    let requests = harness.state_mut().notedeck.app_context().navigator.take();
    let pushes = requests
        .iter()
        .filter_map(|req| match req {
            NavRequest::Push(token) => token.downcast_ref::<HeadwayRoute>(),
            _ => None,
        })
        .filter(|route| route.is_review_queue())
        .count();
    let last_back = matches!(requests.last(), Some(NavRequest::Back));
    QueueNav { pushes, last_back }
}

/// Move the demo cards titled `titles` into In Review, in order, each with a
/// review record naming a fresh commit touching the matching `files` entry in
/// a fixture repo at `dir` (on this host, so the pane resolves it with no
/// fetch). Returns the cards' ids.
fn seed_in_review(
    harness: &mut Harness<'static, HeadwayTestState>,
    dir: &std::path::Path,
    titles: &[&str],
    files: &[&str],
) -> Vec<NoteId> {
    seed_in_review_with(harness, dir, titles, files, |_| {
        "fn queued() {}\n".to_string()
    })
}

/// [`seed_in_review`], with card `n`'s commit writing `body(n)` to its file.
fn seed_in_review_with(
    harness: &mut Harness<'static, HeadwayTestState>,
    dir: &std::path::Path,
    titles: &[&str],
    files: &[&str],
    body: impl Fn(usize) -> String,
) -> Vec<NoteId> {
    fixture_git(dir, &["init", "-q", "-b", "review-branch"]);
    let ids: Vec<NoteId> = titles
        .iter()
        .map(|title| harness_card_id(harness, title))
        .collect();
    for (n, ((&card, title), file)) in ids.iter().zip(titles).zip(files).enumerate() {
        move_to_in_review(harness, card);
        let subject = format!("queue: {title}");
        let sha = fixture_commit(dir, file, &body(n), &subject);
        apply_demo_action(
            harness,
            store::BoardAction::AddReview {
                card,
                review: event::ReviewFields {
                    commit: Some(sha),
                    title: Some(subject),
                    branch: Some("review-branch".to_string()),
                    host: headway::git::host_name(),
                    path: Some(dir.to_string_lossy().into_owned()),
                    ..Default::default()
                },
                sources: Vec::new(),
            },
        );
    }
    ids
}

/// Behavioural (no lavapipe): `R` walks the board's In Review cards through the
/// review pane in column order. `n` steps forward (the position and the card's
/// title follow, and its record's commit diff loads), `p` steps back, and `q`
/// leaves for the grid with the cursor on the card last shown. The whole walk
/// is one global-nav entry, left with one back.
#[test]
fn review_queue_walks_the_in_review_column() {
    const CARDS: [&str; 3] = [
        "Inline card creation",
        "Column reordering",
        "Drag-and-drop between columns",
    ];
    const FILES: [&str; 3] = ["src/queue_one.rs", "src/queue_two.rs", "src/queue_three.rs"];

    let repo = tempfile::tempdir().expect("repo dir");
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let ids = seed_in_review(&mut harness, repo.path(), &CARDS, &FILES);

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    wait_for_label(&mut harness, "1 / 3");
    wait_for_label(&mut harness, CARDS[0]);
    wait_for_any_label(&mut harness, FILES[0]);
    assert!(
        harness.query_by_label(CARDS[1]).is_none(),
        "the next card is named on the ↓'s hover, not in the header"
    );

    press_board_keys(&mut harness, &[egui::Key::N, egui::Key::N]);
    wait_for_label(&mut harness, "3 / 3");
    wait_for_label(&mut harness, CARDS[2]);
    wait_for_any_label(&mut harness, FILES[2]);
    assert!(
        harness.query_by_label(CARDS[0]).is_none(),
        "the first card is behind us, not peeked"
    );

    press_board_keys(&mut harness, &[egui::Key::P]);
    wait_for_label(&mut harness, "2 / 3");
    wait_for_label(&mut harness, CARDS[1]);

    press_board_keys(&mut harness, &[egui::Key::Q]);
    wait_for_label(&mut harness, "7 cards · 5 columns");
    assert!(harness.query_by_label("← Back").is_none());
    assert_eq!(harness.state().headway.cursor(), Some(ids[1]));

    let QueueNav { pushes, last_back } = queue_pushes_and_last_back(&mut harness);
    assert_eq!(pushes, 1, "stepping the queue pushes nothing more");
    assert!(last_back, "leaving the queue is one back");
}

/// Behavioural (no lavapipe): each card's diff in the queue scrolls on its own.
/// Page down the first card's long diff and `D` it: the next card's diff opens
/// at its top, not at the offset the last one was left at (every card's diff
/// draws in the same place, so one shared scroll id carried it over). `p` back
/// to the first card returns to where it was left.
#[test]
fn review_queue_opens_each_diff_at_the_top() {
    const CARDS: [&str; 2] = ["Inline card creation", "Column reordering"];
    const FILES: [&str; 2] = ["src/queue_one.rs", "src/queue_two.rs"];
    const NAMES: [&str; 2] = ["one", "two"];
    // A diff line's label: its content, as the diff draws it.
    let line = |n: usize, i: usize| format!("fn {}_{i}() {{}}", NAMES[n]);

    let repo = tempfile::tempdir().expect("repo dir");
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let ids = seed_in_review_with(&mut harness, repo.path(), &CARDS, &FILES, |n| {
        (1..=300).map(|i| line(n, i) + "\n").collect()
    });

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    wait_for_label(&mut harness, "1 / 2");
    wait_for_label(&mut harness, &line(0, 1));

    press_board_keys(&mut harness, &[egui::Key::Space; 3]);
    wait_for_absent(&mut harness, &line(0, 1));

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::D);
    wait_for_card_column(&mut harness, ids[0], "Done");
    wait_for_label(&mut harness, "2 / 2");
    wait_for_any_label(&mut harness, FILES[1]);
    wait_for_label(&mut harness, &line(1, 1));

    press_board_keys(&mut harness, &[egui::Key::P]);
    wait_for_label(&mut harness, "1 / 2");
    wait_for_any_label(&mut harness, FILES[0]);
    harness.run_steps(2);
    assert!(
        harness.query_by_label(&line(0, 1)).is_none(),
        "back on the first card, its diff is still paged down"
    );
}

/// Every part of the review header's breadcrumb bar sits on one centre line,
/// left side and right: ← Back, the status, the card ref, the position pill and
/// ↓/↑. egui centres a row's item in the row's height as it stands when the
/// item is placed, so a row that grows mid-layout (the ↓/↑ are its tallest
/// parts, and draw after ← Back) walks each later part down a step.
#[test]
fn review_breadcrumb_parts_share_a_centre_line() {
    const CARDS: [&str; 2] = ["Inline card creation", "Column reordering"];
    const FILES: [&str; 2] = ["src/queue_one.rs", "src/queue_two.rs"];

    let repo = tempfile::tempdir().expect("repo dir");
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let ids = seed_in_review(&mut harness, repo.path(), &CARDS, &FILES);
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    wait_for_label(&mut harness, "1 / 2");
    wait_for_any_label(&mut harness, FILES[0]);
    harness.run_steps(2);

    let card_ref = headway::wordid::card_ref(store::BOARD_ID, ids[0].bytes());
    let parts = [
        "← Back",
        "In Review",
        card_ref.as_str(),
        "1 / 2",
        "Next card",
        "Previous card",
    ];
    let centre = |label: &str| {
        let bb = label_box(&harness, label);
        (bb.y0 + bb.y1) / 2.0
    };
    let back = centre(parts[0]);
    for part in parts {
        let y = centre(part);
        assert!(
            (y - back).abs() < 0.5,
            "{part:?} is centred at y={y}, ← Back at y={back}"
        );
    }
}

/// Behavioural (no lavapipe): the review header's breadcrumb bar shows the
/// current card's column, live rather than the queue's snapshot, gapped from
/// the card ref after it and above the title row. The queue opens on an In
/// Review card; `D` moves it to Done and steps on, and `p` back to it reads
/// Done, so a card already ruled on says so.
#[test]
fn review_header_shows_the_card_status() {
    const CARDS: [&str; 2] = ["Inline card creation", "Column reordering"];
    const FILES: [&str; 2] = ["src/queue_one.rs", "src/queue_two.rs"];

    let repo = tempfile::tempdir().expect("repo dir");
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let ids = seed_in_review(&mut harness, repo.path(), &CARDS, &FILES);

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    wait_for_label(&mut harness, "1 / 2");
    wait_for_label(&mut harness, "In Review");
    let card_ref = headway::wordid::card_ref(store::BOARD_ID, ids[0].bytes());
    assert_labels_gapped(&harness, "In Review", &card_ref);
    let bottom = |label: &str| {
        harness
            .get_by_label(label)
            .accesskit_node()
            .bounding_box()
            .expect("box")
            .y1
    };
    let top = |label: &str| {
        harness
            .get_by_label(label)
            .accesskit_node()
            .bounding_box()
            .expect("box")
            .y0
    };
    assert!(
        bottom("In Review") <= top(CARDS[0]),
        "the status sits in the bar above the title"
    );
    assert!(harness.query_by_label("Done").is_none());

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::D);
    wait_for_card_column(&mut harness, ids[0], "Done");
    wait_for_label(&mut harness, "2 / 2");
    wait_for_label(&mut harness, "In Review");

    press_board_keys(&mut harness, &[egui::Key::P]);
    wait_for_label(&mut harness, "1 / 2");
    wait_for_label(&mut harness, CARDS[0]);
    wait_for_label(&mut harness, "Done");
    assert!(harness.query_by_label("In Review").is_none());
}

/// Assert `right` starts a real gap after `left` ends on the same row. The
/// harness hands Headway the chrome's zero item gap (see [`render_headway`]),
/// so this fails if Headway stops owning its own spacing and the two labels
/// glue together as "In Reviewheadway:headway/…".
fn assert_labels_gapped(harness: &Harness<'static, HeadwayTestState>, left: &str, right: &str) {
    let left_box = harness
        .get_by_label(left)
        .accesskit_node()
        .bounding_box()
        .expect("left bounds");
    let right_box = harness
        .get_by_label(right)
        .accesskit_node()
        .bounding_box()
        .expect("right bounds");
    let gap = right_box.x0 - left_box.x1;
    assert!(
        gap >= f64::from(notedeck::tokens::SPACING_XS),
        "{left:?} and {right:?} are glued together (gap {gap})"
    );
}

/// Behavioural (no lavapipe): with nothing in In Review, `R` says so in the
/// header and opens nothing.
#[test]
fn review_queue_with_nothing_in_review_does_not_open() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    wait_for_label(&mut harness, "Nothing in review");
    assert!(harness.query_by_label("← Back").is_none());
    assert_eq!(queue_pushes_and_last_back(&mut harness).pushes, 0);
}

/// Where the review-queue snapshot's fixture repo lives. A fixed path, not a
/// tempdir, because the pane prints it (the source's hover, and the detail's
/// record rows) and a random path would change the pixels every run. Spelled `/tmp` rather than
/// `temp_dir()` for the same reason: nix shells point `TMPDIR` elsewhere.
/// Windows has no `/tmp`, and snapshots only render on Linux, so its
/// behavioural run takes the temp dir.
fn review_fixture_dir() -> String {
    if cfg!(unix) {
        "/tmp/headway-review-fixture/notedeck".to_string()
    } else {
        std::env::temp_dir()
            .join("headway-review-fixture")
            .join("notedeck")
            .to_string_lossy()
            .into_owned()
    }
}

/// The host the queue's records say they were made on: not this one, so the
/// pane has to find the commit in a checkout of the same repo, as it would a
/// commit made on another machine. Fixed, since the pane prints it.
const REVIEW_HOST: &str = "jex0";

/// The review queue fixture: where its repo is and the commit each In Review
/// card records.
struct ReviewFixture {
    /// The repo, at [`review_fixture_dir`].
    dir: String,
    /// Modifies `src/queue.rs` and adds `src/keys.rs` — the snapshot's diff.
    queue: String,
    /// Touches `src/keys.rs` again, for the queue's second card.
    verdicts: String,
    /// Changes the PNG `assets/shot.png` (added by the commit before it) and
    /// adds `assets/new.png`: the image diff.
    images: String,
    /// Recolours the 3D model `assets/cube.glb` (added by the commit before
    /// it): the model diff. The fixture's head.
    models: String,
    /// The root commit: the repo identity the records carry.
    root: String,
}

/// A `w`×`h` PNG of flat blocks: a dark ground, a card in `card` colour and,
/// when `bar` is set, a green bar across it — the "after" of an image diff.
/// Flat so it encodes small (and the same on every machine).
fn fixture_png(w: u32, h: u32, card: [u8; 3], bar: bool) -> Vec<u8> {
    let image = image::RgbaImage::from_fn(w, h, |x, y| {
        let in_card = (w / 8..w - w / 8).contains(&x) && (h / 5..h - h / 5).contains(&y);
        let in_bar = bar && in_card && (h / 2..h / 2 + h / 8).contains(&y);
        let [r, g, b] = if in_bar {
            [60, 200, 90]
        } else if in_card {
            card
        } else {
            [30, 32, 40]
        };
        image::Rgba([r, g, b, 255])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("encode fixture png");
    out.into_inner()
}

/// The model diff's two sides: `assets/cube.glb` orange, then blue.
fn fixture_glbs() -> [Vec<u8>; 2] {
    [
        renderbud::test_util::cube_glb([0.9, 0.35, 0.1, 1.0]),
        renderbud::test_util::cube_glb([0.15, 0.4, 0.9, 1.0]),
    ]
}

/// A model kit's files, as [`fixture_kit`] makes them.
struct Kit {
    /// `assets/kit/tower.glb`, whose texture isn't in it but beside it.
    tower: Vec<u8>,
    /// That texture, at `Textures/colormap.png`.
    colormap: Vec<u8>,
}

/// A model kit's layout: `assets/kit/tower.glb`, whose texture isn't in it
/// but beside it at `Textures/colormap.png`, and that texture.
fn fixture_kit() -> Kit {
    Kit {
        tower: renderbud::test_util::textured_cube_glb([1.0; 4], "Textures/colormap.png"),
        colormap: renderbud::test_util::checker_png(16, [230, 200, 60], [60, 140, 90]),
    }
}

/// [`ReviewFixture::queue`]'s message: a subject, a body hard-wrapped as git
/// bodies are — two prose paragraphs, a list — and trailers, so the pane has a
/// body to reflow and collapse.
const QUEUE_MESSAGE: &str = "headway: review queue over In Review cards (R, n/p)

R opens a queue over the board's In Review column and n/p step through
it, so a reviewer walks every finished card without going back to the
board between them.

The queue is a snapshot taken when it opens:
- a card that leaves In Review stays until the queue closes
- a card that arrives waits for the next R

Changelog-Added: Review queue over In Review cards
Headway: headway:headway/queue-over-review";

/// [`QUEUE_MESSAGE`]'s whole body, as the pane shows it.
const QUEUE_BODY_ALL: &str = "R opens a queue over the board's In Review column and n/p step \
     through it, so a reviewer walks every finished card without going back \
     to the board between them.\n\n\
     The queue is a snapshot taken when it opens:\n\
     - a card that leaves In Review stays until the queue closes\n\
     - a card that arrives waits for the next R";

/// [`QUEUE_MESSAGE`]'s trailers, as the pane shows them.
const QUEUE_TRAILERS: &str = "Changelog-Added: Review queue over In Review cards\n\
     Headway: headway:headway/queue-over-review";

/// [`QUEUE_MESSAGE`] as `m` shows it: everything under the subject as
/// written, hard wraps, list and trailers in place.
const QUEUE_RAW: &str = "R opens a queue over the board's In Review column and n/p step through
it, so a reviewer walks every finished card without going back to the
board between them.

The queue is a snapshot taken when it opens:
- a card that leaves In Review stays until the queue closes
- a card that arrives waits for the next R

Changelog-Added: Review queue over In Review cards
Headway: headway:headway/queue-over-review";

/// [`ReviewFixture::verdicts`]'s message: a subject and a one-paragraph body.
const VERDICTS_MESSAGE: &str = "headway: D and X verdicts in the review queue

D marks the card done and X sends it back with a note, both without
leaving the queue.";

/// [`VERDICTS_MESSAGE`]'s body as `m` shows it, its hard wrap kept.
const VERDICTS_RAW: &str = "D marks the card done and X sends it back with a note, both without
leaving the queue.";

/// The subject of [`ReviewFixture::models`].
const MODEL_SUBJECT: &str = "headway: recolour the queue cube, add a kit tower";

/// The image diff's three sides: `assets/shot.png` before and after, and the
/// added `assets/new.png`.
fn fixture_pngs() -> [Vec<u8>; 3] {
    [
        fixture_png(160, 100, [90, 110, 200], false),
        fixture_png(200, 100, [90, 110, 200], true),
        fixture_png(64, 64, [200, 120, 60], false),
    ]
}

/// Commit everything in `dir` with `message` (a subject, and maybe a body
/// under a blank line), dated `at` (unix seconds) for author and committer, by
/// a fixed author, and return the sha. Pinning all of it makes the sha, and the
/// byline the pane prints, the same on every machine.
///
/// The offset is deliberately not UTC: newer gits print a UTC strict-ISO date
/// as `Z` and older ones as `+00:00`, which would move the byline's pixels
/// with the git version.
fn dated_commit(dir: &std::path::Path, message: &str, at: u64) -> String {
    let date = format!("@{at} -0700");
    fixture_git(dir, &["add", "."]);
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Headway Tester",
            "-c",
            "user.email=tester@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            message,
        ])
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git commit: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    fixture_git(dir, &["rev-parse", "HEAD"])
}

/// Build the review fixture's three commits in a fresh repo at `dir`.
fn build_review_fixture(dir: &std::path::Path) -> ReviewFixture {
    let write = |file: &str, body: &str| {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().expect("file has a parent")).unwrap();
        std::fs::write(path, body).unwrap();
    };
    fixture_git(dir, &["init", "-q", "-b", "headway"]);

    write(
        "src/queue.rs",
        "/// The cards a review walks, in column order.\n\
         pub struct ReviewQueue {\n    \
             cards: Vec<NoteId>,\n    \
             index: usize,\n\
         }\n",
    );
    let root = dated_commit(dir, "headway: review queue skeleton", SEED_AT - 7200);

    write(
        "src/queue.rs",
        "/// The cards a review walks, in column order.\n\
         pub struct ReviewQueue {\n    \
             cards: Vec<NoteId>,\n    \
             index: usize,\n\
         }\n\
         \n\
         impl ReviewQueue {\n    \
             /// The card on show, if the queue has any.\n    \
             pub fn current(&self) -> Option<NoteId> {\n        \
                 self.cards.get(self.index).copied()\n    \
             }\n\
         \n    \
             /// Step one card forward, stopping at the last.\n    \
             pub fn next(&mut self) {\n        \
                 self.index = (self.index + 1).min(self.cards.len().saturating_sub(1));\n    \
             }\n\
         }\n",
    );
    write(
        "src/keys.rs",
        "/// What a key does in the review queue.\n\
         pub enum QueueKey {\n    \
             Next,\n    \
             Prev,\n    \
             Leave,\n\
         }\n\
         \n\
         /// Map a bare key to its queue action.\n\
         pub fn queue_key(key: char) -> Option<QueueKey> {\n    \
             match key {\n        \
                 'n' | ']' => Some(QueueKey::Next),\n        \
                 'p' | '[' => Some(QueueKey::Prev),\n        \
                 'q' => Some(QueueKey::Leave),\n        \
                 _ => None,\n    \
             }\n\
         }\n",
    );
    let queue = dated_commit(dir, QUEUE_MESSAGE, SEED_AT - 3600);

    write(
        "src/keys.rs",
        "/// What a key does in the review queue.\n\
         pub enum QueueKey {\n    \
             Next,\n    \
             Prev,\n    \
             Done,\n    \
             SendBack,\n    \
             Leave,\n\
         }\n",
    );
    let verdicts = dated_commit(dir, VERDICTS_MESSAGE, SEED_AT);

    let [before, after, added] = fixture_pngs();
    let write_bytes = |file: &str, body: &[u8]| {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().expect("file has a parent")).unwrap();
        std::fs::write(path, body).unwrap();
    };
    write_bytes("assets/shot.png", &before);
    dated_commit(dir, "headway: queue screenshot", SEED_AT - 1800);
    write_bytes("assets/shot.png", &after);
    write_bytes("assets/new.png", &added);
    let images = dated_commit(
        dir,
        "headway: refresh the queue screenshots",
        SEED_AT - 1200,
    );

    let [cube_before, cube_after] = fixture_glbs();
    write_bytes("assets/cube.glb", &cube_before);
    dated_commit(dir, "headway: queue cube model", SEED_AT - 900);
    write_bytes("assets/cube.glb", &cube_after);
    let Kit { tower, colormap } = fixture_kit();
    write_bytes("assets/kit/tower.glb", &tower);
    write_bytes("assets/kit/Textures/colormap.png", &colormap);
    let models = dated_commit(dir, MODEL_SUBJECT, SEED_AT - 600);

    ReviewFixture {
        dir: dir.to_string_lossy().into_owned(),
        queue,
        verdicts,
        images,
        models,
        root,
    }
}

/// The review fixture repo at [`review_fixture_dir`], built if it isn't there.
///
/// Every commit is fully pinned, so any build produces the same shas. That
/// lets concurrent runs (sibling worktrees share `/tmp`) settle on one repo
/// without a lock: each builds its own copy in a tempdir and renames it into
/// place, and a run that loses the rename keeps the winner's identical repo.
/// A repo left there by an older version of this fixture has a different head
/// and is replaced: renamed aside into this run's tempdir (atomic, so a
/// concurrent run never finds it half deleted) and this run's copy renamed in.
/// Every test in a run finds the same stale repo at once, so whichever loses a
/// rename looks again until the path holds this version's head.
fn review_fixture() -> ReviewFixture {
    let dir = review_fixture_dir();
    let fixed = std::path::Path::new(&dir);
    let parent = fixed.parent().expect("fixture has a parent");
    std::fs::create_dir_all(parent).unwrap();
    let build = tempfile::tempdir_in(parent).expect("build dir");
    let built = build.path().join("notedeck");
    std::fs::create_dir(&built).unwrap();
    let fixture = ReviewFixture {
        dir: dir.clone(),
        ..build_review_fixture(&built)
    };

    let head = |dir: &std::path::Path| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let stale = build.path().join("stale");
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        if head(fixed).as_deref() == Some(fixture.models.as_str()) {
            return fixture;
        }
        // Either rename fails when another run got there first; look again.
        let _ = std::fs::rename(fixed, &stale);
        if std::fs::rename(&built, fixed).is_ok() {
            return fixture;
        }
        assert!(
            Instant::now() < deadline,
            "a concurrent run keeps a different review fixture at {dir}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The review queue's two cards, in queue order.
const QUEUE_CARDS: [&str; 2] = ["Inline card creation", "Column reordering"];

/// The explainer the first queue card's record links.
const QUEUE_EXPLAINER: &str = "https://claude.ai/artifact/review-queue-explainer";

/// The agentic session the first queue card's record names.
const QUEUE_SESSION: &str = "agentium:power-baby-metal";

/// Seed the review queue snapshot's board: [`QUEUE_CARDS`] moved into In
/// Review, each with a record from [`REVIEW_HOST`] naming a fixture commit
/// (the first with an explainer and an agentium session, as an `autowork`
/// done step records), plus a record on the Done card saying this host has a
/// checkout of the repo at [`review_fixture_dir`] — which is how the pane finds
/// the other host's commits here without a fetch.
fn seed_review_queue(harness: &mut Harness<'static, HeadwayTestState>, fixture: &ReviewFixture) {
    record_local_checkout(harness, fixture);

    let records = [
        (
            &fixture.queue,
            "headway: review queue over In Review cards (R, n/p)",
            Some(QUEUE_SESSION),
            Some(QUEUE_EXPLAINER),
        ),
        (
            &fixture.verdicts,
            "headway: D and X verdicts in the review queue",
            None,
            None,
        ),
    ];
    for (title, (sha, subject, session, explainer)) in QUEUE_CARDS.iter().zip(records) {
        let card = harness_card_id(harness, title);
        move_to_in_review(harness, card);
        add_fixture_record(harness, card, sha, subject, session, explainer, fixture);
    }
}

/// A record on `card` from [`REVIEW_HOST`] naming fixture commit `sha`.
fn add_fixture_record(
    harness: &mut Harness<'static, HeadwayTestState>,
    card: NoteId,
    sha: &str,
    subject: &str,
    session: Option<&str>,
    explainer: Option<&str>,
    fixture: &ReviewFixture,
) {
    apply_demo_action(
        harness,
        store::BoardAction::AddReview {
            card,
            review: event::ReviewFields {
                commit: Some(sha.to_string()),
                title: Some(subject.to_string()),
                branch: Some("headway".to_string()),
                host: Some(REVIEW_HOST.to_string()),
                path: Some("/home/jb55/dev/notedeck".to_string()),
                repo: Some(fixture.root.clone()),
                agentium: session.map(str::to_string),
                explainer: explainer.map(str::to_string),
                ..Default::default()
            },
            sources: Vec::new(),
        },
    );
}

/// A record on the Done card saying this host has a checkout of the fixture
/// repo at [`review_fixture_dir`], which is how the pane finds
/// [`REVIEW_HOST`]'s commits here without a fetch.
fn record_local_checkout(
    harness: &mut Harness<'static, HeadwayTestState>,
    fixture: &ReviewFixture,
) {
    let local = headway::git::host_name().expect("this host has a name");
    let done = harness_card_id(harness, "Scaffold the Headway app crate");
    apply_demo_action(
        harness,
        store::BoardAction::AddReview {
            card: done,
            review: event::ReviewFields {
                commit: Some(fixture.root.clone()),
                title: Some("headway: review queue skeleton".to_string()),
                branch: Some("headway".to_string()),
                host: Some(local),
                path: Some(fixture.dir.clone()),
                repo: Some(fixture.root.clone()),
                ..Default::default()
            },
            sources: Vec::new(),
        },
    );
}

/// Open the review queue on the seeded board and wait for its first card's
/// diff: both files, found in the local checkout rather than fetched.
fn open_review_queue(harness: &mut Harness<'static, HeadwayTestState>) {
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    wait_for_label(harness, "1 / 2");
    wait_for_label(harness, QUEUE_CARDS[0]);
    wait_for_any_label(harness, "src/queue.rs");
    wait_for_any_label(harness, "src/keys.rs");
    wait_for_label(harness, "local checkout");
}

/// Seed one In Review card whose record names [`ReviewFixture::images`], and
/// open the review queue on it, waiting for both image files and their first
/// caption.
fn open_image_review(harness: &mut Harness<'static, HeadwayTestState>, fixture: &ReviewFixture) {
    record_local_checkout(harness, fixture);
    let card = harness_card_id(harness, QUEUE_CARDS[0]);
    move_to_in_review(harness, card);
    let subject = "headway: refresh the queue screenshots";
    add_fixture_record(harness, card, &fixture.images, subject, None, None, fixture);
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    wait_for_label(harness, "1 / 1");
    wait_for_any_label(harness, "assets/shot.png");
    wait_for_any_label(harness, "assets/new.png");
}

/// The captions the image diff shows, in order: the added `new.png`'s after
/// (git lists it first), then `shot.png` before and after. Built from the fixture's own PNG bytes,
/// all under 1 KB, so their size reads in bytes.
fn image_captions() -> [String; 3] {
    let [before, after, added] = fixture_pngs();
    for png in [&before, &after, &added] {
        assert!(png.len() < 1024, "fixture png is {} bytes", png.len());
    }
    [
        format!("after 64×64 · {} B", added.len()),
        format!("before 160×100 · {} B", before.len()),
        format!("after 200×100 · {} B", after.len()),
    ]
}

/// The labels of the images on screen, top to bottom then left to right,
/// without the bidi isolation marks Fluent wraps a caption's placeables in.
fn image_labels(harness: &Harness<'static, HeadwayTestState>) -> Vec<String> {
    let mut images: Vec<_> = harness
        .query_all(egui_kittest::kittest::By::new().role(egui::accesskit::Role::Image))
        .map(|node| {
            let at = node.accesskit_node().bounding_box().expect("laid out");
            let label = strip_isolates(&node.accesskit_node().label().unwrap_or_default());
            ((at.y0 as i64, at.x0 as i64), label)
        })
        .collect();
    images.sort();
    images.into_iter().map(|(_, label)| label).collect()
}

/// Pump frames until the image diff's three images are on screen.
fn wait_for_image_captions(harness: &mut Harness<'static, HeadwayTestState>) {
    wait_for_images(harness, 3);
}

/// Pump frames until `count` images (or models) are on screen.
fn wait_for_images(harness: &mut Harness<'static, HeadwayTestState>, count: usize) {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    while image_labels(harness).len() < count {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the image diff: {:?}",
            image_labels(harness)
        );
        harness.run_ok();
    }
}

/// Seed one In Review card whose record names [`ReviewFixture::models`], and
/// open the review queue on it, waiting for the model's file header.
fn open_model_review(harness: &mut Harness<'static, HeadwayTestState>, fixture: &ReviewFixture) {
    record_local_checkout(harness, fixture);
    let card = harness_card_id(harness, QUEUE_CARDS[0]);
    move_to_in_review(harness, card);
    add_fixture_record(
        harness,
        card,
        &fixture.models,
        MODEL_SUBJECT,
        None,
        None,
        fixture,
    );
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    wait_for_label(harness, "1 / 1");
    wait_for_any_label(harness, "assets/cube.glb");
}

/// The captions the model diff shows, top to bottom: the cube before and
/// after, the kit's texture (an added image), then the kit tower drawn with
/// it, each sized from the fixture's own bytes.
fn model_captions() -> [String; 4] {
    let [before, after] = fixture_glbs();
    let Kit { tower, colormap } = fixture_kit();
    let size = |bytes: &[u8]| match bytes.len() {
        n if n < 1024 => format!("{n} B"),
        n => format!("{:.0} KB", n as f64 / 1024.0),
    };
    [
        format!("before 3D model · 12 triangles · {}", size(&before)),
        format!("after 3D model · 12 triangles · {}", size(&after)),
        format!("after 16×16 · {}", size(&colormap)),
        format!("after 3D model · 12 triangles · {}", size(&tower)),
    ]
}

/// A harness like [`headway_harness`] whose host also has the shared 3D
/// renderer, on the same lavapipe device the snapshot samples textures from,
/// so the review pane can draw models.
fn model_harness(size: egui::Vec2) -> Harness<'static, HeadwayTestState> {
    let render_state = notedeck::software_render_state();
    let mut state = headway_state();
    state
        .notedeck
        .set_renderer3d(notedeck::Renderer3d::new(render_state.clone()));
    let mut harness = harness_builder(size)
        .renderer(egui_kittest::wgpu::WgpuTestRenderer::from_render_state(
            render_state,
        ))
        .build_ui_state(render_headway, state);
    wait_for_board(&mut harness);
    harness
}

/// With no 3D renderer (headless, or a window without wgpu) a changed `.glb`
/// keeps "Binary file not shown" rather than failing the load.
#[test]
fn review_diff_without_a_renderer_leaves_models_binary() {
    let fixture = review_fixture();
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 900.0));
    open_model_review(&mut harness, &fixture);
    wait_for_any_label(&mut harness, "Binary file not shown");
    assert_eq!(
        harness.query_all_by_label("Binary file not shown").count(),
        2
    );
    assert!(
        !image_labels(&harness)
            .iter()
            .any(|l| l.contains("3D model"))
    );
}

/// Snapshot: the review pane's model diff. A commit that recolours a `.glb`
/// shows the cube before (orange) and after (blue) side by side, each
/// captioned with its triangles and size; the added kit tower draws with
/// the checkered texture beside it in `Textures/`, read from the same
/// commit. Dragging the cube's after turns it, and only it.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_model_diff() {
    let fixture = review_fixture();
    let mut harness = model_harness(egui::Vec2::new(1200.0, 1300.0));
    open_model_review(&mut harness, &fixture);
    wait_for_images(&mut harness, 4);
    assert_eq!(image_labels(&harness), model_captions());
    assert!(harness.query_by_label("Binary file not shown").is_none());
    harness.run_steps(3);
    harness.snapshot("headway_review_model_diff");

    // The caption, less the bidi marks Fluent wraps its placeables in.
    let after_caption = &model_captions()[1];
    let after = harness
        .query_all(egui_kittest::kittest::By::new().role(egui::accesskit::Role::Image))
        .find(|n| {
            text_eq(
                &n.accesskit_node().label().unwrap_or_default(),
                after_caption,
            )
        })
        .expect("after model drawn")
        .rect();
    let before_drag = harness.render().expect("render");
    let at = after.center();
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Default::default(),
    };
    harness.event(egui::Event::PointerMoved(at));
    harness.event(button(true));
    harness.step();
    for step in 1..=6 {
        harness.event(egui::Event::PointerMoved(
            at + egui::vec2(20.0 * step as f32, 0.0),
        ));
        harness.step();
    }
    harness.event(button(false));
    harness.run_steps(3);
    let after_drag = harness.render().expect("render");
    let region = |img: &image::RgbaImage, r: egui::Rect| {
        let ppp = img.width() as f32 / 1200.0;
        image::imageops::crop_imm(
            img,
            (r.min.x * ppp) as u32,
            (r.min.y * ppp) as u32,
            (r.width() * ppp) as u32,
            (r.height() * ppp) as u32,
        )
        .to_image()
    };
    assert_ne!(
        region(&before_drag, after),
        region(&after_drag, after),
        "dragging the after model turns it"
    );
    harness.snapshot("headway_review_model_diff_orbited");
}

/// A commit that changes a PNG shows it before and after in the review
/// pane's diff, each captioned with its pixel and file size, in place of
/// "Binary file not shown"; an added PNG shows only its after.
#[test]
fn review_diff_shows_changed_images_before_and_after() {
    let fixture = review_fixture();
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 1100.0));
    open_image_review(&mut harness, &fixture);
    wait_for_image_captions(&mut harness);

    // new.png's after alone (an added file has no before), then shot.png's
    // two sides.
    assert_eq!(image_labels(&harness), image_captions());
    assert!(harness.query_by_label("Binary file not shown").is_none());
}

/// Behavioural twin of [`snapshot_headway_review_queue`] (no lavapipe): the
/// same fixture, checked for what the snapshot shows. The queue opens on the
/// first In Review card with its record's commit diff (a modified and an added
/// file), found in this host's checkout though the record came from another
/// host; the title row carries the record's actions as icons (copy the ref,
/// open the session, review in it, the explainer), the byline its session
/// chip, and the breadcrumb bar ↓/↑ for the queue; and `?` pins the queue's
/// key strip.
#[test]
fn review_queue_shows_the_recorded_commit_diff() {
    let fixture = review_fixture();
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    open_review_queue(&mut harness);

    for icon in HEADER_ICONS {
        wait_for_label(&mut harness, icon);
    }
    wait_for_label(&mut harness, QUEUE_SESSION);
    // The record's host:path is in the source label's hover since
    // 293d50f7b1da; the label itself says where this host found the commit.
    wait_for_label(&mut harness, "local checkout");
    wait_for_label(&mut harness, "Next card");
    wait_for_label(&mut harness, "Previous card");
    wait_for_label(&mut harness, "Headway Tester · 1h ago");
    assert!(harness.query_by_label("send back").is_none());

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::Questionmark);
    wait_for_label(&mut harness, "send back");
    wait_for_label(&mut harness, "next/prev file");
    assert_queue_hints_fit(&harness, 1200.0);
}

/// The queue's first commit has a body. The pane shows all of it, its
/// paragraphs reflowed and its list kept, with the trailers under it, and no
/// fold to open first.
#[test]
fn review_pane_shows_the_commit_body() {
    let fixture = review_fixture();
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    open_review_queue(&mut harness);

    wait_for_label(&mut harness, QUEUE_BODY_ALL);
    wait_for_label(&mut harness, QUEUE_TRAILERS);
    assert!(harness.query_by_label("Show more").is_none());
}

/// `m` flips the commit body to the message as written — hard wraps and
/// trailers in one label — and back. The choice is the pane's, so `n` onto
/// the next card keeps it.
#[test]
fn review_pane_m_shows_the_message_as_written() {
    let fixture = review_fixture();
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    open_review_queue(&mut harness);
    wait_for_label(&mut harness, QUEUE_BODY_ALL);

    harness.press_key(egui::Key::M);
    wait_for_label(&mut harness, QUEUE_RAW);
    wait_for_absent(&mut harness, QUEUE_BODY_ALL);
    assert!(harness.query_by_label(QUEUE_TRAILERS).is_none());

    harness.press_key(egui::Key::M);
    wait_for_label(&mut harness, QUEUE_BODY_ALL);
    wait_for_label(&mut harness, QUEUE_TRAILERS);
    wait_for_absent(&mut harness, QUEUE_RAW);

    harness.press_key(egui::Key::M);
    wait_for_label(&mut harness, QUEUE_RAW);
    harness.press_key(egui::Key::N);
    wait_for_label(&mut harness, "2 / 2");
    wait_for_label(&mut harness, VERDICTS_RAW);
}

/// The review header's title-row icons' accessible names, left to right, for
/// a record with a session and an explainer.
const HEADER_ICONS: [&str; 4] = [
    "Copy card ref",
    "Open session",
    "Review in session",
    "Explainer",
];

/// A real-length title for the current queue card, about as long as an
/// `autowork` card's (~70 chars): the length the one-row header used to elide.
const LONG_QUEUE_TITLE: &str =
    "headway: review header — title first, peek takes the leftover of the row";

/// [`seed_review_queue`], then retitle its first card to `title` and open the
/// queue on it.
fn open_retitled_queue(harness: &mut Harness<'static, HeadwayTestState>, title: &str) {
    let fixture = review_fixture();
    seed_review_queue(harness, &fixture);
    let card = harness_card_id(harness, QUEUE_CARDS[0]);
    apply_demo_action(
        harness,
        store::BoardAction::EditTitle {
            card,
            title: title.to_string(),
        },
    );
    wait_for_label(harness, title);
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    wait_for_label(harness, "1 / 2");
    wait_for_any_label(harness, "src/queue.rs");
    wait_for_label(harness, "local checkout");
    harness.run_steps(2);
}

/// The width `text` lays out at on one line in `style`'s font, as the review
/// header draws it.
fn text_width(
    harness: &Harness<'static, HeadwayTestState>,
    text: &str,
    style: egui::TextStyle,
) -> f64 {
    let font = style.resolve(&harness.ctx.global_style());
    let width = harness.ctx.fonts_mut(|f| {
        f.layout_no_wrap(text.to_owned(), font, egui::Color32::WHITE)
            .size()
            .x
    });
    f64::from(width)
}

/// The box of the node labelled `label`.
fn label_box(harness: &Harness<'static, HeadwayTestState>, label: &str) -> egui::accesskit::Rect {
    harness
        .get_by_label(label)
        .accesskit_node()
        .bounding_box()
        .unwrap_or_else(|| panic!("{label:?} has a box"))
}

/// Assert the header's icons all sit inside a `width`-wide screen, right of
/// `title`'s box and within its first line's height, so none overlaps it.
fn assert_icons_beside(
    harness: &Harness<'static, HeadwayTestState>,
    title: egui::accesskit::Rect,
    width: f64,
) {
    for icon in HEADER_ICONS {
        let bb = label_box(harness, icon);
        assert!(bb.x1 <= width, "{icon:?} ends at {} past {width}px", bb.x1);
        assert!(
            bb.x0 >= title.x1,
            "{icon:?} at x={} overlaps the title ending at {}",
            bb.x0,
            title.x1
        );
        assert!(
            bb.y0 >= title.y0 - 1.0 && bb.y0 < title.y1,
            "{icon:?} is on the title's row"
        );
    }
}

/// The title row gives a real-length title its whole natural width at 1200px,
/// with no ellipsis, and wraps it onto more lines at 700px rather than eliding
/// it. Either way the icons sit right of it, inside the screen.
#[test]
fn review_header_title_wraps_beside_its_icons() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    open_retitled_queue(&mut harness, LONG_QUEUE_TITLE);
    let natural = text_width(&harness, LONG_QUEUE_TITLE, egui::TextStyle::Heading);
    let title = label_box(&harness, LONG_QUEUE_TITLE);
    assert!(
        title.width() + 1.0 >= natural,
        "the title drew {}px of its {natural}px",
        title.width()
    );
    let line = title.height();
    assert_icons_beside(&harness, title, 1200.0);

    harness.set_size(egui::Vec2::new(700.0, 800.0));
    harness.run_steps(3);
    let title = label_box(&harness, LONG_QUEUE_TITLE);
    assert!(
        title.height() > 1.5 * line,
        "at 700px the title wraps ({}px tall, one line is {line}px)",
        title.height()
    );
    assert!(
        title.x1 <= 700.0,
        "the wrapped title stays inside the screen"
    );
    assert_icons_beside(&harness, title, 700.0);
}

/// The breadcrumb bar's ↓ and ↑ step the queue as `n` and `p` do.
#[test]
fn review_header_arrows_step_the_queue() {
    let fixture = review_fixture();
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    open_review_queue(&mut harness);

    harness.get_by_label("Next card").click_accesskit();
    wait_for_label(&mut harness, "2 / 2");
    wait_for_label(&mut harness, QUEUE_CARDS[1]);
    wait_for_any_label(&mut harness, "src/keys.rs");

    harness.get_by_label("Previous card").click_accesskit();
    wait_for_label(&mut harness, "1 / 2");
    wait_for_label(&mut harness, QUEUE_CARDS[0]);
}

/// The URL the app was asked to open in the next few frames, if any.
fn opened_url(harness: &mut Harness<'static, HeadwayTestState>) -> Option<String> {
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

/// The title row's session and explainer icons raise what `s` and `e` do: the
/// same `AppAction::Open` of the record's session, and the same explainer URL.
/// (`S` and the review-in-session icon are
/// [`shift_s_in_the_queue_opens_the_session_asking_for_a_review`]'s.)
#[test]
fn review_header_icons_are_their_keys() {
    let fixture = review_fixture();
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    open_review_queue(&mut harness);
    wait_for_label(&mut harness, "Open session");
    raised_opens(&mut harness);

    harness.press_key(egui::Key::S);
    harness.run_ok();
    let keyed = raised_opens(&mut harness);
    assert_eq!(keyed, vec![notedeck::OpenUri::new(QUEUE_SESSION)]);
    harness.get_by_label("Open session").click_accesskit();
    harness.run_ok();
    assert_eq!(raised_opens(&mut harness), keyed, "the icon is s");

    harness.press_key(egui::Key::E);
    let keyed = opened_url(&mut harness);
    assert_eq!(keyed.as_deref(), Some(QUEUE_EXPLAINER));
    harness.get_by_label("Explainer").click_accesskit();
    assert_eq!(opened_url(&mut harness), keyed, "the icon is e");
}

/// The queue's key-strip labels, in strip order: what [`assert_queue_hints_fit`]
/// checks for.
const QUEUE_HINT_LABELS: [&str; 13] = [
    "open",
    "explainer",
    "session/review",
    "review diff",
    "send back",
    "comment",
    "next/prev card",
    "scroll",
    "half page",
    "top/bottom",
    "next/prev file",
    "comment (picked lines or commit)",
    "leave",
];

/// Assert every queue hint label ends inside a `width`-wide screen, so no
/// group ran past the right edge into the clip, and return how many rows the
/// strip took.
fn assert_queue_hints_fit(harness: &Harness<'static, HeadwayTestState>, width: f64) -> usize {
    let mut rows: Vec<f64> = Vec::new();
    for label in QUEUE_HINT_LABELS {
        let bb = harness
            .get_by_label(label)
            .accesskit_node()
            .bounding_box()
            .expect("a hint label has a box");
        assert!(
            bb.x1 <= width,
            "hint {label:?} ends at x={} past the {width}px screen",
            bb.x1
        );
        if !rows.iter().any(|y| (y - bb.y0).abs() < 1.0) {
            rows.push(bb.y0);
        }
    }
    rows.len()
}

/// On a 600px screen the queue's key strip wraps whole groups onto several
/// rows: every label, through `leave`, ends inside the screen instead of
/// running off it.
#[test]
fn review_queue_key_hints_wrap_on_a_narrow_pane() {
    let fixture = review_fixture();
    let mut harness = behavioral_harness(egui::Vec2::new(600.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    open_review_queue(&mut harness);
    wait_for_label(&mut harness, "Explainer");

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::Questionmark);
    wait_for_label(&mut harness, "leave");
    let rows = assert_queue_hints_fit(&harness, 600.0);
    assert!(rows >= 2, "the strip wrapped onto {rows} row(s)");
}

/// The top of the highest node labelled `label`, or `None` when none is laid
/// out (scrolled out of a `show_rows` area, say).
fn label_top(harness: &Harness<'static, HeadwayTestState>, label: &str) -> Option<f64> {
    harness
        .query_all_by_label(label)
        .filter_map(|node| node.accesskit_node().bounding_box())
        .map(|bb| bb.y0)
        .reduce(f64::min)
}

/// The agentium sessions the app was asked to open since the last call.
fn raised_opens(harness: &mut Harness<'static, HeadwayTestState>) -> Vec<notedeck::OpenUri> {
    let app_ctx = harness.state_mut().notedeck.app_context();
    app_ctx
        .app_actions
        .take()
        .into_iter()
        .filter_map(|action| match action {
            notedeck::AppAction::Open(open) => Some(open),
            _ => None,
        })
        .collect()
}

/// The comment posted on the queue card's record before the pane opens, in
/// [`review_comments_draft_then_send_to_the_session`] and its snapshot.
const POSTED_COMMENT: &str = "current() and next() could share an index guard";

/// Post [`POSTED_COMMENT`] on new lines 8-10 of `src/queue.rs` (the
/// `current` fn) in the first queue card's record, as `C` would have sent it.
fn post_queue_comment(harness: &mut Harness<'static, HeadwayTestState>, fixture: &ReviewFixture) {
    let card = harness_card_id(harness, QUEUE_CARDS[0]);
    // The seeded record lands on the async writer thread like any edit, so
    // wait for it to fold rather than reading the board once.
    let record = std::cell::Cell::new(None);
    wait_for_demo(harness, "the queue card's review record", |view| {
        record.set(
            view.card(card)
                .and_then(|c| c.reviews.first())
                .map(|r| r.id),
        );
        record.get().is_some()
    });
    let record = record.get().expect("folded record");
    apply_demo_action(
        harness,
        store::BoardAction::AddReviewComments {
            card,
            record,
            comments: vec![store::NewReviewComment {
                location: Some(event::ReviewLocation {
                    path: "src/queue.rs".to_string(),
                    commit: fixture.queue.clone(),
                    start: 8,
                    end: 10,
                    side: event::LineSide::New,
                }),
                body: POSTED_COMMENT.to_string(),
                reply_to: None,
            }],
        },
    );
}

/// The `src/keys.rs` hunk header's button in the queue card's diff (a new
/// 16-line file), which picks the whole hunk.
fn keys_hunk<'h>(harness: &'h Harness<'static, HeadwayTestState>) -> Node<'h> {
    harness.get(
        egui_kittest::kittest::By::new()
            .role(egui::accesskit::Role::Button)
            .label("@@ -0,0 +1,16 @@"),
    )
}

/// Pick the keys.rs hunk, write `body` in the composer (`c` gives it the
/// keyboard) and file it with Ctrl+Enter.
fn draft_on_keys_hunk(harness: &mut Harness<'static, HeadwayTestState>, body: &str) {
    keys_hunk(harness).click_accesskit();
    wait_for_label(harness, "src/keys.rs:1-16");
    harness.press_key(egui::Key::C);
    harness.run_ok();
    harness
        .input_mut()
        .events
        .push(egui::Event::Text(body.to_string()));
    harness.run_ok();
    harness.press_key_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
    wait_for_label(harness, "Send 1 comment");
}

/// Inline review comments, as a reviewer writes them in the queue: a comment
/// already posted on the record shows under its lines; a click on a hunk's
/// header picks it and opens the
/// composer, where `c` puts the keyboard; Ctrl+Enter files a draft, drawn under
/// its lines and counted on the header's "Send 1 comment"; a click on a line's
/// numbers then a shift-click picks a run; and `C`, with a draft queued, posts
/// the draft on the record and sends it to the record's session in one message quoting its
/// lines, after which it comes back from the fold as a posted comment.
#[test]
fn review_comments_draft_then_send_to_the_session() {
    let fixture = review_fixture();
    // Tall enough that both files' lines are all laid out under the body.
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 1700.0));
    seed_review_queue(&mut harness, &fixture);
    post_queue_comment(&mut harness, &fixture);
    open_review_queue(&mut harness);
    wait_for_label(&mut harness, POSTED_COMMENT);
    raised_opens(&mut harness);

    draft_on_keys_hunk(&mut harness, "keys want a test");
    wait_for_label(&mut harness, "Draft: keys want a test");
    assert!(
        harness.query_by_label("src/keys.rs:1-16").is_some(),
        "draft row"
    );

    // New line 17 is only in queue.rs; the shift-click on its context line 5
    // stretches the pick up over the added block.
    harness.get_by_label("       17").click_accesskit();
    wait_for_label(&mut harness, "src/queue.rs:17");
    // Modifiers are input state, set by events since egui 0.36.
    harness
        .input_mut()
        .events
        .push(egui::Event::ModifiersChanged(egui::Modifiers::SHIFT));
    harness.get_by_label("   5    5").click_accesskit();
    harness.run_ok();
    harness
        .input_mut()
        .events
        .push(egui::Event::ModifiersChanged(egui::Modifiers::NONE));
    wait_for_label(&mut harness, "src/queue.rs:5-17");

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::C);
    wait_for_absent(&mut harness, "Send 1 comment");
    let opens = raised_opens(&mut harness);
    assert_eq!(opens.len(), 1, "one open for the batch: {opens:?}");
    assert_eq!(opens[0].reference, QUEUE_SESSION);
    let msg = opens[0].msg.as_deref().expect("a message");
    assert!(msg.starts_with("Review comments on commit "), "{msg}");
    assert!(msg.contains("src/keys.rs:1-16\n```diff\n+/// What a key does in the review queue."));
    assert!(
        msg.contains("```\nkeys want a test\n\nReply with `nd headway comment "),
        "{msg}"
    );

    // Posted: it folds back onto the record and draws as a posted comment,
    // by the note renderer, so it says who wrote it (this account has no
    // profile, so the renderer's placeholder name).
    wait_for_label(&mut harness, "keys want a test");
    assert!(harness.query_by_label("Draft: keys want a test").is_none());
    assert_eq!(
        harness.query_all_by_label("nostrich").count(),
        2,
        "both posted comments carry their author"
    );
}

/// A comment on the commit as a whole, as a reviewer writes it in the queue
/// with no lines picked: `c` opens the composer on "this commit", Ctrl+Enter
/// files it as a draft listed over the diff, and `C`, with it queued, posts it
/// on the record
/// with no location and sends it to the record's session as just what it
/// says, after which it folds back and draws over the diff, author and all.
#[test]
fn review_comment_on_the_whole_commit() {
    const BODY: &str = "split this commit in two";
    let fixture = review_fixture();
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 1400.0));
    seed_review_queue(&mut harness, &fixture);
    open_review_queue(&mut harness);
    raised_opens(&mut harness);

    harness.press_key(egui::Key::C);
    wait_for_label(&mut harness, "this commit");
    harness.run_ok();
    harness
        .input_mut()
        .events
        .push(egui::Event::Text(BODY.to_string()));
    harness.run_ok();
    harness.press_key_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
    wait_for_label(&mut harness, "Send 1 comment");
    assert!(harness.query_by_label(BODY).is_some(), "draft row");

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::C);
    wait_for_absent(&mut harness, "Send 1 comment");
    let opens = raised_opens(&mut harness);
    assert_eq!(opens.len(), 1, "one open: {opens:?}");
    assert_eq!(opens[0].reference, QUEUE_SESSION);
    let msg = opens[0].msg.as_deref().expect("a message");
    assert!(msg.starts_with("Review comments on commit "), "{msg}");
    assert!(
        msg.contains(&format!("):\n\n{BODY}\n\nReply with `nd headway comment ")),
        "{msg}"
    );

    // Posted: it folds back onto the record and draws over the diff by the
    // note renderer, which carries its author and puts the text in a label's
    // value rather than its name.
    wait_for_label(&mut harness, "nostrich");
    get_by_text(&harness, BODY);

    // It scrolls with the diff rather than sticking over it: `]` brings the
    // first file's header to the top and takes the comment off it, and `[`
    // from there goes back to the top, where it is again.
    harness.press_key(egui::Key::CloseBracket);
    wait_for_absent(&mut harness, "nostrich");
    assert_eq!(query_all_by_text(&harness, BODY).count(), 0, "scrolled off");
    harness.press_key(egui::Key::OpenBracket);
    wait_for_label(&mut harness, "nostrich");
    get_by_text(&harness, BODY);

    // The composer stays over the diff, so `c` with it scrolled still has
    // the composer in view.
    harness.press_key(egui::Key::CloseBracket);
    wait_for_absent(&mut harness, "nostrich");
    harness.press_key(egui::Key::C);
    wait_for_label(&mut harness, "this commit");
    assert!(
        harness.query_by_label("nostrich").is_none(),
        "still scrolled"
    );
}

/// Snapshot: the review queue with nothing picked, a draft on the commit as
/// a whole listed over the diff as "this commit" (counted on the header's
/// "Send 1 comment"), and `c` pressed again so the composer is open on the
/// commit.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_comment_on_commit() {
    let fixture = review_fixture();
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    open_review_queue(&mut harness);
    harness.press_key(egui::Key::C);
    wait_for_label(&mut harness, "this commit");
    harness.run_ok();
    harness
        .input_mut()
        .events
        .push(egui::Event::Text("split this commit in two".to_string()));
    harness.run_ok();
    harness.press_key_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
    wait_for_label(&mut harness, "Send 1 comment");
    harness.press_key(egui::Key::C);
    wait_for_label(&mut harness, "Comment on");
    harness.run_steps(3);
    harness.snapshot("headway_review_comment_on_commit");
}

/// Snapshot: the review queue scrolled to its first file with a draft on the
/// commit as a whole and `c` pressed: the composer and the draft stay over
/// the diff, while the byline and the commit body have scrolled away with it.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_comment_scrolled() {
    let fixture = review_fixture();
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    open_review_queue(&mut harness);
    harness.press_key(egui::Key::C);
    wait_for_label(&mut harness, "this commit");
    harness.run_ok();
    harness
        .input_mut()
        .events
        .push(egui::Event::Text("split this commit in two".to_string()));
    harness.run_ok();
    harness.press_key_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
    wait_for_label(&mut harness, "Send 1 comment");
    harness.press_key(egui::Key::CloseBracket);
    wait_for_absent(&mut harness, QUEUE_BODY_ALL);
    harness.press_key(egui::Key::C);
    wait_for_label(&mut harness, "Comment on");
    harness.run_steps(3);
    harness.snapshot("headway_review_comment_scrolled");
}

/// Snapshot: the review queue's diff with a comment posted on `src/queue.rs`
/// drawn under its lines, a draft on the whole `src/keys.rs` hunk marked the
/// same way in the warning colour (and listed above the diff, counted on the
/// header's "Send 1 comment"), and the keys.rs hunk picked again with the
/// composer open over it.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_comments() {
    let fixture = review_fixture();
    // Tall enough for both files, so the posted comment shows too.
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 1400.0));
    seed_review_queue(&mut harness, &fixture);
    post_queue_comment(&mut harness, &fixture);
    open_review_queue(&mut harness);
    wait_for_label(&mut harness, POSTED_COMMENT);
    draft_on_keys_hunk(&mut harness, "keys want a test");
    keys_hunk(&harness).click_accesskit();
    // The composer, over the pick (its place reads as the draft's does).
    wait_for_label(&mut harness, "Comment on");
    harness.run_steps(3);
    harness.snapshot("headway_review_comments");
}

/// The queue card's explainer source: front matter for the header, then
/// Markdown with an explain fence that renders as code for now.
const QUEUE_EXPLAINER_SOURCE: &str = "\
---
title: A queue you can walk
src: notedeck · src/queue.rs
facts:
  - 2 keys
  - 1 queue
---

The review queue walks In Review cards one at a time.

## Why a queue

Reviewing card by card from the board loses your place.

```wrong
Nothing here was verified on a phone.
```
";

/// The queue card's code walk, each note after its fence: an opening, a note
/// on `src/queue.rs` cited by a header a rebase moved (found again by its
/// `match:`), one on the lone `src/keys.rs` hunk, and one under a fence citing
/// a file the diff hasn't got.
const QUEUE_WALK_SOURCE: &str = "\
Start with the queue.

```hunk src/queue.rs @@ -1,3 +1,15 @@
match: self.index = (self.index + 1)
```

The step stops at the last card.

```hunk src/keys.rs
```

Keys come next.

That is the whole change.

```hunk src/gone.rs @@ -1 +1 @@
```

A file that was dropped.
";

/// Record [`QUEUE_EXPLAINER_SOURCE`] and [`QUEUE_WALK_SOURCE`] on the queue
/// card's review record.
fn add_queue_sources(harness: &mut Harness<'static, HeadwayTestState>) {
    add_queue_sources_with(harness, QUEUE_EXPLAINER_SOURCE);
}

/// Record `explainer` and [`QUEUE_WALK_SOURCE`] on the queue card's review
/// record.
fn add_queue_sources_with(harness: &mut Harness<'static, HeadwayTestState>, explainer: &str) {
    let card = harness_card_id(harness, QUEUE_CARDS[0]);
    let record = std::cell::Cell::new(None);
    wait_for_demo(harness, "the queue card's review record", |view| {
        record.set(
            view.card(card)
                .and_then(|c| c.reviews.first())
                .map(|r| r.id),
        );
        record.get().is_some()
    });
    let record = record.get().expect("folded record");
    let source = |role, name: &str, text: &str| event::ReviewSource {
        role,
        name: name.to_string(),
        text: text.to_string(),
    };
    apply_demo_action(
        harness,
        store::BoardAction::AddReviewSources {
            card,
            record,
            sources: vec![
                source(event::ReviewSourceRole::Explainer, "queue.md", explainer),
                source(
                    event::ReviewSourceRole::Code,
                    "queue.code.md",
                    QUEUE_WALK_SOURCE,
                ),
            ],
        },
    );
}

/// A record's code walk threads into its diff: the prose after each fence
/// sits just above the hunk the fence cites (the queue.rs one found by its
/// `match:` though its header is stale), the opening before the first fence
/// sits at the top, and a fence citing a hunk the diff hasn't got puts its
/// note there too, saying so. The fences' own text never shows. A wide pane
/// renders the explainer source beside the commit message, over the diff
/// and with no tabs: the front matter's title as a header, the rest as
/// Markdown.
#[test]
fn review_sources_thread_the_walk_and_render_the_explainer() {
    let fixture = review_fixture();
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 1400.0));
    seed_review_queue(&mut harness, &fixture);
    add_queue_sources(&mut harness);
    open_review_queue(&mut harness);
    wait_for_label(&mut harness, "Keys come next.");

    for top in [
        "Start with the queue.",
        "A file that was dropped.",
        "hunk not found: src/gone.rs @@ -1 +1 @@",
    ] {
        assert!(harness.query_by_label(top).is_some(), "{top}");
    }
    assert!(harness.query_by_label_contains("match:").is_none());

    // Each threaded note is just above its hunk's header: under the walk
    // card's bottom margin and a row of slack (a note takes whole rows).
    const NOTE_GAP: f32 = 48.0;
    let rect = |harness: &Harness<'static, HeadwayTestState>, label: &str| {
        harness.get_by_label(label).rect()
    };
    // Both of the keys.rs fence's paragraphs are its note.
    assert!(
        harness
            .query_by_label("That is the whole change.")
            .is_some()
    );
    let keys_note = rect(&harness, "That is the whole change.");
    let keys_header = keys_hunk(&harness).rect();
    assert!(
        keys_note.bottom() <= keys_header.top(),
        "{keys_note:?} {keys_header:?}"
    );
    assert!(
        keys_header.top() - keys_note.bottom() < NOTE_GAP,
        "{keys_note:?} {keys_header:?}"
    );
    let queue_note = rect(&harness, "The step stops at the last card.");
    let queue_header = harness
        .get(
            egui_kittest::kittest::By::new()
                .role(egui::accesskit::Role::Button)
                .label_contains("@@ -3,3 +3,15 @@"),
        )
        .rect();
    assert!(queue_note.bottom() <= queue_header.top());
    assert!(
        queue_header.top() - queue_note.bottom() < NOTE_GAP,
        "{queue_note:?} {queue_header:?}"
    );
    // The intro is above the whole diff.
    let intro = rect(&harness, "Start with the queue.");
    assert!(intro.bottom() < keys_note.top(), "{intro:?} {keys_note:?}");

    for shown in [
        "A queue you can walk",
        "Why a queue",
        "The review queue walks In Review cards one at a time.",
    ] {
        assert!(harness.query_by_label(shown).is_some(), "{shown}");
    }
    // The wide split's explainer column heads itself with the title alone
    // (293d50f7b1da); the src line and fact pills are the narrow pane's
    // Explainer tab's.
    for left_out in ["notedeck · src/queue.rs", "2 keys"] {
        assert!(harness.query_by_label(left_out).is_none(), "{left_out}");
    }
    assert!(harness.query_by_label("Explainer source").is_none());
    assert!(harness.query_by_label("Diff").is_none());
    // Beside the message, the two above the walk's intro. The commit column
    // heads itself (its label, subject and byline) before the message, so the
    // message starts below the explainer's title rather than level with it.
    let title = rect(&harness, "A queue you can walk");
    let body = rect(&harness, QUEUE_BODY_ALL);
    assert!(title.right() < body.left(), "{title:?} {body:?}");
    assert!(body.bottom() < intro.top(), "{body:?} {intro:?}");
    // It fits the peek, so there's nothing to expand.
    assert!(harness.query_by_label(SHOW_WHOLE).is_none());
}

/// A narrow pane keeps the explainer as a tab beside the diff: the explainer
/// source fills the pane in place of the diff, and Diff brings it back.
#[test]
fn a_narrow_review_pane_keeps_the_explainer_tab() {
    let fixture = review_fixture();
    let mut harness = behavioral_harness(egui::Vec2::new(420.0, 1400.0));
    seed_review_queue(&mut harness, &fixture);
    add_queue_sources(&mut harness);
    open_review_queue(&mut harness);
    wait_for_label(&mut harness, "Keys come next.");
    assert!(harness.query_by_label("A queue you can walk").is_none());

    harness.get_by_label("Explainer source").click_accesskit();
    wait_for_label(&mut harness, "A queue you can walk");
    assert!(harness.query_by_label("Keys come next.").is_none());
    assert!(harness.query_by_label("git note").is_none());

    harness.get_by_label("Diff").click_accesskit();
    wait_for_label(&mut harness, "Keys come next.");
}

/// The peek's button on a wide pane: shows the explainer and message whole.
const SHOW_WHOLE: &str = "Show the whole explainer and message";

/// A wide pane clamps an explainer taller than its peek: its end is cut
/// off above the diff, under a button that shows it whole, as `E` does. Shown
/// whole, the diff starts under its end, and "Show less" clamps it again.
#[test]
fn a_long_explainer_peeks_until_e_shows_it_whole() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 1400.0));
    open_figures_explainer(&mut harness);
    let rect = |harness: &Harness<'static, HeadwayTestState>, label: &str| {
        harness.get_by_label(label).rect()
    };
    let title = rect(&harness, "Figures that draw");
    let intro = rect(&harness, "Start with the queue.");
    let end = rect(&harness, "The end.");
    assert!(intro.top() < end.top(), "clamped: {intro:?} {end:?}");
    assert!(intro.top() - title.top() < 520.0, "{title:?} {intro:?}");
    assert!(harness.query_by_label("Show less").is_none());

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::E);
    wait_for_label(&mut harness, "Show less");
    assert!(harness.query_by_label(SHOW_WHOLE).is_none());
    let end = rect(&harness, "The end.");
    let intro = rect(&harness, "Start with the queue.");
    assert!(end.bottom() < intro.top(), "whole: {end:?} {intro:?}");

    harness.get_by_label("Show less").click_accesskit();
    wait_for_label(&mut harness, SHOW_WHOLE);
    harness.get_by_label(SHOW_WHOLE).click_accesskit();
    wait_for_label(&mut harness, "Show less");
}

/// Snapshot: the review queue's diff with the record's code walk threaded
/// in — its intro, closing words and a not-found note at the top, and each
/// hunk's note just above its header.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_code_walk() {
    let fixture = review_fixture();
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 1000.0));
    seed_review_queue(&mut harness, &fixture);
    add_queue_sources(&mut harness);
    open_review_queue(&mut harness);
    wait_for_label(&mut harness, "Keys come next.");
    harness.run_steps(3);
    harness.snapshot("headway_review_code_walk");
}

/// Behavioural (no lavapipe): `)` steps the review queue's diff through
/// its code walk, each note landing at the same place, the first row under
/// the pinned file header: src/keys.rs's note, then src/queue.rs's. Past
/// the last a notice says so and the view stays. `(` goes back the same way,
/// then from the first note to the top, where the walk's intro is, and there
/// says it has nowhere to go.
#[test]
fn parens_step_the_review_diff_through_its_walk_notes() {
    const KEYS_NOTE: &str = "Keys come next.";
    const QUEUE_NOTE: &str = "The step stops at the last card.";
    const INTRO: &str = "Start with the queue.";
    let fixture = review_fixture();
    // Opened tall, so the queue's waits see both files in the summary.
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 1000.0));
    seed_review_queue(&mut harness, &fixture);
    add_queue_sources(&mut harness);
    open_review_queue(&mut harness);
    wait_for_label(&mut harness, KEYS_NOTE);
    harness.set_size(egui::Vec2::new(1200.0, 520.0));
    harness.run_steps(3);
    // `)` and `(`, as a US layout delivers them: Shift with 0 and 9.
    let step = |harness: &mut Harness<'static, HeadwayTestState>, key: egui::Key| {
        harness.press_key_modifiers(egui::Modifiers::SHIFT, key);
        harness.run_steps(3);
    };
    let top = |harness: &Harness<'static, HeadwayTestState>, label: &str| {
        harness.get_by_label(label).rect().top()
    };

    step(&mut harness, egui::Key::Num0);
    assert!(
        harness.query_by_label(INTRO).is_none(),
        "scrolled off the top"
    );
    let landed = top(&harness, KEYS_NOTE);
    step(&mut harness, egui::Key::Num0);
    assert!(harness.query_by_label(KEYS_NOTE).is_none(), "past keys.rs");
    assert_eq!(top(&harness, QUEUE_NOTE), landed, "lands as keys.rs's did");
    step(&mut harness, egui::Key::Num0);
    wait_for_label(&mut harness, "No later walk note");
    assert_eq!(top(&harness, QUEUE_NOTE), landed, "stays put");

    step(&mut harness, egui::Key::Num9);
    assert_eq!(top(&harness, KEYS_NOTE), landed, "back to keys.rs's");
    assert!(harness.query_by_label(QUEUE_NOTE).is_none());
    step(&mut harness, egui::Key::Num9);
    assert!(harness.query_by_label(INTRO).is_some(), "back to the top");
    step(&mut harness, egui::Key::Num9);
    wait_for_label(&mut harness, "No earlier walk note");
}

/// Snapshot: the review queue's code walk in a short window, jumped to
/// `src/queue.rs` and paged down once, so the top of the view is inside its
/// hunk: its walk note stays pinned under the file's pinned header, over the
/// code it explains.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_code_walk_pinned() {
    let fixture = review_fixture();
    // Opened tall, so the queue's waits see both files in the summary.
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 1000.0));
    seed_review_queue(&mut harness, &fixture);
    add_queue_sources(&mut harness);
    open_review_queue(&mut harness);
    wait_for_label(&mut harness, "Keys come next.");
    harness.set_size(egui::Vec2::new(1200.0, 520.0));
    harness.run_steps(3);
    // `]` twice: src/keys.rs's header, then src/queue.rs's.
    press_board_keys(&mut harness, &[egui::Key::CloseBracket; 2]);
    harness.run_steps(3);
    press_board_keys(&mut harness, &[egui::Key::Space]);
    harness.run_steps(3);
    assert!(
        harness
            .query_by_label("The step stops at the last card.")
            .is_some(),
        "queue.rs's walk note is pinned"
    );
    harness.snapshot("headway_review_code_walk_pinned");
}

/// Snapshot: a narrow review queue's Explainer tab, the record's explainer
/// source rendered with its front matter as a header. (A wide pane draws it
/// beside the commit message: [`snapshot_headway_review_code_walk`].)
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer() {
    let fixture = review_fixture();
    let mut harness = headway_harness(egui::Vec2::new(420.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    add_queue_sources(&mut harness);
    open_review_queue(&mut harness);
    wait_for_label(&mut harness, "Keys come next.");
    harness.get_by_label("Explainer source").click_accesskit();
    wait_for_label(&mut harness, "A queue you can walk");
    harness.run_steps(3);
    harness.snapshot("headway_review_explainer");
}

/// Snapshot: a wide pane's explainer taller than its peek, clamped beside
/// the commit message and fading out under the button that shows it whole,
/// the diff starting under it.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_peek() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 1000.0));
    open_figures_explainer(&mut harness);
    harness.run_steps(3);
    harness.snapshot("headway_review_explainer_peek");
}

/// An explainer source with figures: a hand-drawn SVG in a figure fence (a
/// blank line between its groups, explain's theme vars for its colours and
/// font, a caption), a raw `<svg>` outside any fence, a screenshot from a
/// `data:` URI with its title as the caption, and one from a path no host
/// has, drawn as a placeholder naming it.
fn figures_explainer_source() -> String {
    use base64::Engine;
    let shot = image::RgbaImage::from_fn(160, 60, |x, y| {
        image::Rgba([(x * 255 / 160) as u8, 120, (y * 255 / 60) as u8, 255])
    });
    let mut png = std::io::Cursor::new(Vec::new());
    shot.write_to(&mut png, image::ImageFormat::Png)
        .expect("encode png");
    let data = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
    format!(
        "\
---
title: Figures that draw
src: notedeck · review_figures.rs
---

The drawing below is drawn by hand.

```figure
<svg viewBox=\"0 0 360 132\" aria-label=\"A bracket spanning the whole block\">
  <g font-family=\"var(--mono)\" font-size=\"12\" fill=\"var(--ink-2)\">
    <text x=\"0\" y=\"18\">&lt;svg viewBox=…&gt;</text>
    <text x=\"0\" y=\"62\" fill=\"var(--ink-3)\">(blank line)</text>
    <text x=\"0\" y=\"110\">&lt;/svg&gt;</text>
  </g>

  <g font-family=\"JetBrains Mono, monospace\" font-size=\"12\">
    <path d=\"M200,6 L210,6 L210,114 L200,114\" fill=\"none\" stroke=\"var(--moss)\" stroke-width=\"1.6\"/>
    <text x=\"218\" y=\"58\" fill=\"var(--moss-ink)\">one HTML block</text>
    <path d=\"M140,58 L190,58\" fill=\"none\" stroke=\"var(--alert)\" stroke-width=\"1.3\" stroke-dasharray=\"4 3\"/>
    <text x=\"146\" y=\"50\" fill=\"var(--alert-ink)\" font-size=\"11\">ended here</text>
  </g>
</svg>
---
The dashed line is where CommonMark ends the block.
```

<svg viewBox=\"0 0 200 24\" aria-label=\"A raw drawing\">
  <rect x=\"0\" y=\"4\" width=\"200\" height=\"16\" rx=\"8\" fill=\"var(--brass-soft)\" stroke=\"var(--t)\"/>

  <text x=\"100\" y=\"16\" text-anchor=\"middle\" font-family=\"var(--body)\" font-size=\"10\" fill=\"var(--brass-ink)\">raw svg, fenced</text>
</svg>

![A gradient screenshot](data:image/png;base64,{data} \"A screenshot from a data URI.\")

![A screenshot on another host](/nowhere/explainers/book-stuck.jpg \"Recorded elsewhere.\")

The end.
"
    )
}

/// Open the queue card's review on [`figures_explainer_source`], its
/// explainer beside the commit message on a wide pane, and wait until both
/// drawings and the data: screenshot have landed.
fn open_figures_explainer(harness: &mut Harness<'static, HeadwayTestState>) {
    let fixture = review_fixture();
    seed_review_queue(harness, &fixture);
    add_queue_sources_with(harness, &figures_explainer_source());
    open_review_queue(harness);
    wait_for_label(harness, "Keys come next.");
    wait_for_label(harness, "Figures that draw");
    for drawn in [
        "A bracket spanning the whole block",
        "A raw drawing",
        "A gradient screenshot",
    ] {
        wait_for_label(harness, drawn);
    }
}

/// The explainer draws its figures: the fenced and the raw SVG as
/// images with their captions, the data: screenshot with its title as the
/// caption, and the missing file as a placeholder naming its path and why.
#[test]
fn review_explainer_draws_its_figures() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 1400.0));
    open_figures_explainer(&mut harness);
    for shown in [
        "The dashed line is where CommonMark ends the block.",
        "A screenshot from a data URI.",
        "A screenshot on another host",
        "/nowhere/explainers/book-stuck.jpg",
        "not on this host",
        "Recorded elsewhere.",
        "The end.",
    ] {
        assert!(harness.query_by_label(shown).is_some(), "{shown}");
    }
    // Drawn, not shown as source.
    assert!(harness.query_by_label_contains("<svg").is_none());
    assert!(harness.query_by_label_contains("[Image:").is_none());
    // Never upscaled: the 160px screenshot is drawn 160 wide.
    let shot = harness.get_by_label("A gradient screenshot").rect();
    assert!((shot.width() - 160.0).abs() < 0.5, "{shot:?}");
}

/// Snapshot: the explainer's figures (a hand-drawn SVG, a raw one, a
/// data: screenshot and a missing file's placeholder) shown whole (`E`)
/// beside the commit message, in the light theme.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_figures() {
    review_explainer_figures_snapshot(
        egui::ThemePreference::Light,
        "headway_review_explainer_figures",
    );
}

/// Snapshot: [`snapshot_headway_review_explainer_figures`] in the dark
/// theme, the drawings' colours from explain's dark palette.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_figures_dark() {
    review_explainer_figures_snapshot(
        egui::ThemePreference::Dark,
        "headway_review_explainer_figures_dark",
    );
}

fn review_explainer_figures_snapshot(theme: egui::ThemePreference, name: &str) {
    let mut harness = headway_harness(egui::Vec2::new(1000.0, 1000.0));
    harness.ctx.options_mut(|o| o.theme_preference = theme);
    open_figures_explainer(&mut harness);
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::E);
    wait_for_label(&mut harness, "Show less");
    harness.run_steps(3);
    harness.snapshot(name);
}

/// Where an explainer's uploaded screenshot claims to live: https, so the
/// pane draws it as a figure through the media cache; port 9 (discard), so
/// the cache's mime probe fails at once and nothing leaves the machine.
const HOSTED_SHOT_URL: &str = "https://127.0.0.1:9/fame-original-dinner-shot.png";

/// The uploaded screenshot's size, narrower than a narrow pane's column so
/// a draw at it shows nothing upscaled.
const HOSTED_SHOT_SIZE: [usize; 2] = [180, 70];

/// The uploaded screenshot's alt text, the label its image carries.
const HOSTED_SHOT_ALT: &str = "An uploaded screenshot";

/// An explainer source whose screenshot is at an https URL, as the
/// visual-explainer skill now uploads one, its title the caption.
fn hosted_explainer_source() -> String {
    format!(
        "\
---
title: A screenshot uploaded
---

The shot below was uploaded with sharefile.

![{HOSTED_SHOT_ALT}]({HOSTED_SHOT_URL} \"Its caption, from the title.\")

The end.
"
    )
}

/// Open the queue card's review on [`hosted_explainer_source`], its
/// screenshot seeded into the host's disk cache under
/// [`HOSTED_SHOT_URL`] and the host's background half ticking so the media
/// cache delivers it.
fn open_hosted_explainer(harness: &mut Harness<'static, HeadwayTestState>) {
    {
        let state = harness.state_mut();
        state.tick_host = true;
        let app_ctx = state.notedeck.app_context();
        let [w, h] = HOSTED_SHOT_SIZE;
        let pixels = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                egui::Color32::from_rgb((x * 255 / w) as u8, 140, (y * 255 / h) as u8)
            })
            .collect();
        let image = egui::ColorImage::new(HOSTED_SHOT_SIZE, pixels);
        notedeck::MediaCache::write(
            &app_ctx.img_cache.static_imgs.cache_dir,
            HOSTED_SHOT_URL,
            image,
        )
        .expect("the screenshot goes in the disk cache");
    }
    let fixture = review_fixture();
    seed_review_queue(harness, &fixture);
    add_queue_sources_with(harness, &hosted_explainer_source());
    open_review_queue(harness);
    wait_for_label(harness, "Keys come next.");
}

/// Pump frames until the image labelled `alt` has drawn (not its link,
/// which carries the same text while it loads), returning its rect.
fn wait_for_image(harness: &mut Harness<'static, HeadwayTestState>, alt: &str) -> egui::Rect {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        let image = harness
            .query_all_by_label(alt)
            .find(|node| node.accesskit_node().role() == egui::accesskit::Role::Image)
            .map(|node| node.rect());
        if let Some(rect) = image {
            return rect;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the image {alt:?}; on screen:\n{}",
            tree_text(harness)
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// A screenshot at an https URL draws as the path and data: ones do: a
/// figure, the picture at its own size centred over its title as the
/// caption, in the wide
/// split beside the commit message and in a narrow pane's Explainer tab.
#[test]
fn review_explainer_draws_a_hosted_screenshot() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 1000.0));
    open_hosted_explainer(&mut harness);
    let shot = wait_for_image(&mut harness, HOSTED_SHOT_ALT);
    assert!(
        (shot.width() - HOSTED_SHOT_SIZE[0] as f32).abs() < 0.5,
        "drawn at its own width, not the column's: {shot:?}"
    );
    let caption = harness.get_by_label("Its caption, from the title.").rect();
    assert!(caption.top() >= shot.bottom(), "{caption:?} under {shot:?}");
    // A figure, centred over its caption, not the shared renderer's
    // inline image with both at the column's left.
    assert!(
        (shot.center().x - caption.center().x).abs() < 1.0,
        "{shot:?} centred over {caption:?}"
    );
    assert!(harness.query_by_label_contains("[Image:").is_none());

    let mut narrow = behavioral_harness(egui::Vec2::new(420.0, 1000.0));
    open_hosted_explainer(&mut narrow);
    narrow.get_by_label("Explainer source").click_accesskit();
    wait_for_label(&mut narrow, "A screenshot uploaded");
    let shot = wait_for_image(&mut narrow, HOSTED_SHOT_ALT);
    assert!(
        (shot.width() - HOSTED_SHOT_SIZE[0] as f32).abs() < 0.5,
        "{shot:?}"
    );
    assert!(
        narrow
            .query_by_label("Its caption, from the title.")
            .is_some()
    );
}

/// Snapshot: [`hosted_explainer_source`]'s https screenshot beside the
/// commit message, framed and captioned as a path one is.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_hosted_shot() {
    let mut harness = headway_harness(egui::Vec2::new(1000.0, 1000.0));
    open_hosted_explainer(&mut harness);
    wait_for_image(&mut harness, HOSTED_SHOT_ALT);
    harness.run_steps(3);
    harness.snapshot("headway_review_explainer_hosted_shot");
}

/// An explainer source with ba fences: a Before | After pair whose two
/// untoned panes take explain's alert and moss, and a `~~~ba` whose toned
/// panes hold code, captioned so it sits in a figure's frame.
const BA_EXPLAINER: &str = "\
---
title: Panes that compare
---

The pair below is drawn as panes.

```ba
### Before
`)` and `(` are **unbound**: reaching the next walk note means scrolling.
### After
`)` lands the next walk note under the pinned file header.
```

~~~ba
### Old {dim}
```rust
let step = 1;
```
### New {hot}
```rust
let step = walk.next();
```
---
Code in panes, in a frame for its caption.
~~~

The end.
";

/// The top-left corner of the first node labelled `label`.
fn label_corner(harness: &Harness<'static, HeadwayTestState>, label: &str) -> egui::Pos2 {
    let rect = harness.get_by_label(label).rect();
    rect.min
}

/// Open the queue card's review on [`BA_EXPLAINER`] and wait until its
/// panes are drawn.
fn open_ba_explainer(harness: &mut Harness<'static, HeadwayTestState>) {
    let fixture = review_fixture();
    seed_review_queue(harness, &fixture);
    add_queue_sources_with(harness, BA_EXPLAINER);
    open_review_queue(harness);
    wait_for_label(harness, "Keys come next.");
}

/// A wide pane draws a ba fence's panes side by side, titled, their
/// Markdown drawn rather than shown as the fence's source; a narrow one's
/// Explainer tab stacks them.
#[test]
fn review_explainer_draws_ba_panes() {
    let mut harness = behavioral_harness(egui::Vec2::new(1400.0, 1400.0));
    open_ba_explainer(&mut harness);
    wait_for_label(&mut harness, "Code in panes, in a frame for its caption.");
    assert!(harness.query_by_label_contains("### ").is_none());
    for (left, right) in [("Before", "After"), ("Old", "New")] {
        let (l, r) = (label_corner(&harness, left), label_corner(&harness, right));
        assert!((l.y - r.y).abs() < 0.5, "{left} {l:?} beside {right} {r:?}");
        assert!(l.x + 240.0 <= r.x, "{left} {l:?} left of {right} {r:?}");
    }
    assert!(harness.query_by_label_contains("unbound").is_some());

    let mut narrow = behavioral_harness(egui::Vec2::new(420.0, 1400.0));
    open_ba_explainer(&mut narrow);
    narrow.get_by_label("Explainer source").click_accesskit();
    wait_for_label(&mut narrow, "Panes that compare");
    narrow.run_steps(2);
    let (before, after) = (
        label_corner(&narrow, "Before"),
        label_corner(&narrow, "After"),
    );
    assert!(
        (before.x - after.x).abs() < 0.5,
        "{before:?} over {after:?}"
    );
    assert!(before.y < after.y, "{before:?} over {after:?}");
}

/// Snapshot: [`BA_EXPLAINER`] beside the commit message, short enough to
/// show whole:
/// the Before | After pair, then the toned code panes in a captioned frame.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_ba() {
    review_explainer_ba_snapshot(egui::ThemePreference::Light, "headway_review_explainer_ba");
}

/// Snapshot: [`snapshot_headway_review_explainer_ba`] in the dark theme, the
/// panes' tones from explain's dark palette.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_ba_dark() {
    review_explainer_ba_snapshot(
        egui::ThemePreference::Dark,
        "headway_review_explainer_ba_dark",
    );
}

fn review_explainer_ba_snapshot(theme: egui::ThemePreference, name: &str) {
    let mut harness = headway_harness(egui::Vec2::new(1400.0, 900.0));
    harness.ctx.options_mut(|o| o.theme_preference = theme);
    open_ba_explainer(&mut harness);
    wait_for_label(&mut harness, "Code in panes, in a frame for its caption.");
    harness.run_steps(3);
    harness.snapshot(name);
}

/// An explainer source with flow fences: a top-down pipeline (toned
/// nodes, labels, a same-rank pair joined by a labelled line, a dashed
/// back edge),
/// captioned, then a left-to-right row too wide for a narrow column, so
/// its top-down narrow layout swaps in there.
const FLOW_EXPLAINER: &str = "\
---
title: Flows that lay out
---

The pipeline below is laid out, not drawn by hand.

```flow label=\"The flow pipeline\"
src: Explainer Markdown | a flow fence {brass}
parse: parse_flow | nodes, edges, same
lay: layout | rank, order, place, route {slate}
check: crossings? | fewest wins {dim}
svg: draw | an SVG in explain's tokens
pane: flow_ui | wide, else narrow {moss}
src -> parse
parse -> lay
same: lay check
lay -- check: sweep
lay -> svg
svg -> pane
pane --> src: next page
---
From fence to pane, top down.
```

```flow dir=right label=\"A row of three\"
a: Ask
b: Lay out | rank, order, place and route
c: Draw {moss}
a -> b: rows
b -> c
```

The end.
";

/// Open the queue card's review on [`FLOW_EXPLAINER`].
fn open_flow_explainer(harness: &mut Harness<'static, HeadwayTestState>) {
    let fixture = review_fixture();
    seed_review_queue(harness, &fixture);
    add_queue_sources_with(harness, FLOW_EXPLAINER);
    open_review_queue(harness);
    wait_for_label(harness, "Keys come next.");
}

/// Wait until both of [`FLOW_EXPLAINER`]'s flows are drawn.
fn wait_for_flows(harness: &mut Harness<'static, HeadwayTestState>) {
    wait_for_label(harness, "The flow pipeline");
    wait_for_label(harness, "A row of three");
}

/// A wide pane draws a flow fence as a laid-out diagram, at 1:1 in its
/// asked-for direction; a narrow Explainer tab swaps in the narrower
/// top-down layout rather than scaling the wide one down.
#[test]
fn review_explainer_draws_flows() {
    let mut harness = behavioral_harness(egui::Vec2::new(1400.0, 1400.0));
    open_flow_explainer(&mut harness);
    wait_for_flows(&mut harness);
    assert!(
        harness.query_by_label_contains("parse_flow").is_none(),
        "drawn, not shown as source"
    );
    assert!(
        harness
            .query_by_label("From fence to pane, top down.")
            .is_some()
    );
    let row = harness.get_by_label("A row of three").rect();
    assert!(
        row.width() > 400.0 && row.height() < 120.0,
        "left to right: {row:?}"
    );

    let mut narrow = behavioral_harness(egui::Vec2::new(420.0, 1400.0));
    open_flow_explainer(&mut narrow);
    narrow.get_by_label("Explainer source").click_accesskit();
    wait_for_label(&mut narrow, "Flows that lay out");
    wait_for_flows(&mut narrow);
    narrow.run_steps(2);
    let stacked = narrow.get_by_label("A row of three").rect();
    assert!(
        stacked.width() <= 320.0 && stacked.height() > row.height(),
        "top down: {stacked:?}, was {row:?}"
    );
}

/// Snapshot: [`FLOW_EXPLAINER`] shown whole (`E`) beside the commit
/// message: the toned pipeline with its caption, then the left-to-right row.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_flow() {
    review_explainer_flow_snapshot(
        egui::ThemePreference::Light,
        "headway_review_explainer_flow",
    );
}

/// Snapshot: [`snapshot_headway_review_explainer_flow`] in the dark theme,
/// the nodes' tones from explain's dark palette and the labels on the
/// pane's black.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_flow_dark() {
    review_explainer_flow_snapshot(
        egui::ThemePreference::Dark,
        "headway_review_explainer_flow_dark",
    );
}

fn review_explainer_flow_snapshot(theme: egui::ThemePreference, name: &str) {
    let mut harness = headway_harness(egui::Vec2::new(1400.0, 1100.0));
    harness.ctx.options_mut(|o| o.theme_preference = theme);
    open_flow_explainer(&mut harness);
    wait_for_flows(&mut harness);
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::E);
    wait_for_label(&mut harness, "Show less");
    harness.run_steps(3);
    harness.snapshot(name);
}

/// An explainer source with a sequence fence: three lifelines (two
/// declared, one only used), a request whose label wraps, a message to
/// itself in slate, a dashed reply in moss, a note on one lifeline and one
/// across two, captioned. It is wider than a phone, so a narrow column
/// swaps in its squeezed drawing.
const SEQUENCE_EXPLAINER: &str = "\
---
title: Sequences that draw
---

The exchange below is drawn, not written out.

```sequence label=\"The review round trip\"
pane: Review pane
store: nostrdb
relay -> store: kind 30625, a review record for the card
store -> store: fold_review {slate}
store --> pane: ReviewRecord {ok}
note store: indexed by card
pane -> relay: a comment on the card
note pane,store: the pane reads only nostrdb, never the relay
---
One review, from the relay to the pane and back.
```

The end.
";

/// Open the queue card's review on [`SEQUENCE_EXPLAINER`].
fn open_sequence_explainer(harness: &mut Harness<'static, HeadwayTestState>) {
    let fixture = review_fixture();
    seed_review_queue(harness, &fixture);
    add_queue_sources_with(harness, SEQUENCE_EXPLAINER);
    open_review_queue(harness);
    wait_for_label(harness, "Keys come next.");
}

/// A wide pane draws a sequence fence as lifelines and messages at 1:1; a
/// narrow Explainer tab swaps in the drawing squeezed to a phone's width
/// rather than scaling the wide one down.
#[test]
fn review_explainer_draws_sequences() {
    let mut harness = behavioral_harness(egui::Vec2::new(1400.0, 1400.0));
    open_sequence_explainer(&mut harness);
    wait_for_label(&mut harness, "The review round trip");
    assert!(
        harness.query_by_label_contains("fold_review").is_none(),
        "drawn, not shown as source"
    );
    assert!(
        harness
            .query_by_label("One review, from the relay to the pane and back.")
            .is_some()
    );
    let wide = harness.get_by_label("The review round trip").rect();
    assert!(wide.width() > 400.0, "three lifelines: {wide:?}");

    let mut narrow = behavioral_harness(egui::Vec2::new(420.0, 1400.0));
    open_sequence_explainer(&mut narrow);
    narrow.get_by_label("Explainer source").click_accesskit();
    wait_for_label(&mut narrow, "Sequences that draw");
    wait_for_label(&mut narrow, "The review round trip");
    narrow.run_steps(2);
    let squeezed = narrow.get_by_label("The review round trip").rect();
    assert!(
        squeezed.width() <= 320.0 && squeezed.height() > wide.height(),
        "squeezed: {squeezed:?}, was {wide:?}"
    );
}

/// Snapshot: [`SEQUENCE_EXPLAINER`] shown whole (`E`) beside the commit
/// message: heads, dashed lifelines, toned messages and brass notes.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_sequence() {
    review_explainer_sequence_snapshot(
        egui::ThemePreference::Light,
        "headway_review_explainer_sequence",
    );
}

/// Snapshot: [`snapshot_headway_review_explainer_sequence`] in the dark
/// theme, its tones from explain's dark palette.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_sequence_dark() {
    review_explainer_sequence_snapshot(
        egui::ThemePreference::Dark,
        "headway_review_explainer_sequence_dark",
    );
}

fn review_explainer_sequence_snapshot(theme: egui::ThemePreference, name: &str) {
    let mut harness = headway_harness(egui::Vec2::new(1400.0, 1100.0));
    harness.ctx.options_mut(|o| o.theme_preference = theme);
    open_sequence_explainer(&mut harness);
    wait_for_label(&mut harness, "The review round trip");
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::E);
    wait_for_label(&mut harness, "Show less");
    harness.run_steps(3);
    harness.snapshot(name);
}

/// An explainer source with a wrong fence: its `###` title, a list of what
/// can go wrong with code and emphasis in it, and a closing line.
const WRONG_EXPLAINER: &str = "\
---
title: Where it goes wrong
---

The change, in a sentence.

```wrong
### How this can go wrong, and what was not verified
- **The prefix test is loose.** Any lowercase word and colon counts, so `note: slow down` is sent verbatim.
- **The monitor path isn't exercised on its own.** No test makes it the one that rejects.

The full `runTests.sh` wasn't run.
```

The end.
";

/// Open the queue card's review on [`WRONG_EXPLAINER`].
fn open_wrong_explainer(harness: &mut Harness<'static, HeadwayTestState>) {
    let fixture = review_fixture();
    seed_review_queue(harness, &fixture);
    add_queue_sources_with(harness, WRONG_EXPLAINER);
    open_review_queue(harness);
    wait_for_label(harness, "Keys come next.");
}

/// A wrong fence draws its Markdown, its title a heading rather than a
/// `###` line in a code block.
#[test]
fn review_explainer_draws_wrong_block() {
    let mut harness = behavioral_harness(egui::Vec2::new(1400.0, 1400.0));
    open_wrong_explainer(&mut harness);
    let title = "How this can go wrong, and what was not verified";
    wait_for_label(&mut harness, title);
    assert!(harness.query_by_label_contains("### ").is_none());
    assert!(harness.query_by_label_contains("```").is_none());
    assert!(
        harness
            .query_by_label_contains("is sent verbatim")
            .is_some()
    );
    let heading = harness.get_by_label(title).rect();
    let last = harness.get_by_label_contains("wasn't run").rect();
    assert!(heading.bottom() < last.top(), "{heading:?} over {last:?}");
}

/// Snapshot: [`WRONG_EXPLAINER`] beside the commit message: the block on
/// explain's alert-soft fill in its alert rule, the title in alert.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_wrong() {
    review_explainer_wrong_snapshot(
        egui::ThemePreference::Light,
        "headway_review_explainer_wrong",
    );
}

/// Snapshot: [`snapshot_headway_review_explainer_wrong`] in the dark theme,
/// its fill and rule from explain's dark palette.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_wrong_dark() {
    review_explainer_wrong_snapshot(
        egui::ThemePreference::Dark,
        "headway_review_explainer_wrong_dark",
    );
}

fn review_explainer_wrong_snapshot(theme: egui::ThemePreference, name: &str) {
    let mut harness = headway_harness(egui::Vec2::new(1400.0, 900.0));
    harness.ctx.options_mut(|o| o.theme_preference = theme);
    open_wrong_explainer(&mut harness);
    wait_for_label(
        &mut harness,
        "How this can go wrong, and what was not verified",
    );
    harness.run_steps(3);
    harness.snapshot(name);
}

/// An explainer source with two hunk fences: one citing `src/queue.rs` by a
/// header a rebase has moved, found by its `match:` line, with a caption;
/// one citing a file the commit never touched.
const HUNK_EXPLAINER: &str = "\
---
title: Pulled from the diff
---

The step stops at the last card.

```hunk src/queue.rs @@ -1,3 +1,15 @@
match: self.index = (self.index + 1)
---
The queue's step, from the commit itself.
```

```hunk src/gone.rs @@ -1 +1 @@
```

The end.
";

/// Open the queue card's review on [`HUNK_EXPLAINER`].
fn open_hunk_explainer(harness: &mut Harness<'static, HeadwayTestState>) {
    let fixture = review_fixture();
    seed_review_queue(harness, &fixture);
    add_queue_sources_with(harness, HUNK_EXPLAINER);
    open_review_queue(harness);
    wait_for_label(harness, "Keys come next.");
}

/// A hunk fence draws the hunk the commit's own diff has for it, under its
/// path, its lines in place of the fence's text; one the diff hasn't got is
/// its header and a note saying so. A narrow pane's Explainer tab draws
/// the same from the diff it loaded.
#[test]
fn review_explainer_draws_hunks_from_the_diff() {
    let mut harness = behavioral_harness(egui::Vec2::new(1400.0, 1400.0));
    open_hunk_explainer(&mut harness);
    wait_for_label(&mut harness, "The queue's step, from the commit itself.");
    // The block is one label, its header first; the diff under the
    // explainer has its own rows for the same lines.
    let block = "@@ -3,3 +3,15 @@ pub struct ReviewQueue {\n     cards: Vec<NoteId>,";
    let step = "\n+        self.index = (self.index + 1)";
    let drawn = |harness: &Harness<'static, HeadwayTestState>| {
        harness.query_all_by_label_contains(block).any(|n| {
            let node = n.accesskit_node();
            [node.label(), node.value()]
                .into_iter()
                .flatten()
                .any(|text| text.contains(step))
        })
    };
    assert!(drawn(&harness));
    assert!(harness.query_by_label("SRC/QUEUE.RS").is_some());
    assert!(harness.query_by_label_contains("match:").is_none());
    assert!(harness.query_by_label_contains("```").is_none());
    assert!(harness.query_by_label("@@ -1 +1 @@").is_some());
    assert!(
        harness
            .query_by_label("hunk not found in the diff")
            .is_some()
    );

    let mut narrow = behavioral_harness(egui::Vec2::new(420.0, 1400.0));
    open_hunk_explainer(&mut narrow);
    narrow.get_by_label("Explainer source").click_accesskit();
    wait_for_label(&mut narrow, "The queue's step, from the commit itself.");
    assert!(drawn(&narrow));
}

/// Snapshot: [`HUNK_EXPLAINER`] beside the commit message, shown whole: the
/// queue.rs hunk under its path, added lines on moss, the header in slate,
/// then the missing hunk's citation and note.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_hunk() {
    review_explainer_hunk_snapshot(
        egui::ThemePreference::Light,
        "headway_review_explainer_hunk",
    );
}

/// Snapshot: [`snapshot_headway_review_explainer_hunk`] in the dark theme,
/// its fills from explain's dark palette.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_hunk_dark() {
    review_explainer_hunk_snapshot(
        egui::ThemePreference::Dark,
        "headway_review_explainer_hunk_dark",
    );
}

fn review_explainer_hunk_snapshot(theme: egui::ThemePreference, name: &str) {
    let mut harness = headway_harness(egui::Vec2::new(1400.0, 900.0));
    harness.ctx.options_mut(|o| o.theme_preference = theme);
    open_hunk_explainer(&mut harness);
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::E);
    wait_for_label(&mut harness, "Show less");
    harness.run_steps(3);
    harness.snapshot(name);
}

/// `n` numbered lines, `prefix 1` to `prefix n`, one per line.
fn numbered_lines(prefix: &str, n: usize) -> String {
    (1..=n).map(|i| format!("{prefix} {i}\n")).collect()
}

/// An explainer source with a short diff fence, then three 40-line fences:
/// one plain, which folds; one diff marked `full`, which doesn't; and one in
/// a ba pane, which never does.
fn code_explainer() -> String {
    format!(
        "\
---
title: Code that folds
---

The step's diff.

```diff
@@ -1,2 +1,2 @@ impl ReviewQueue {{
-    self.index += 1;
+    self.index = (self.index + 1).min(self.cards.len() - 1);
 }}
```

```text
{plain}```

```diff full
{whole}```

~~~ba
### Before
```text
{pane}```
### After
Nothing.
~~~

The end.
",
        plain = numbered_lines("plain", 40),
        whole = numbered_lines("+whole", 40),
        pane = numbered_lines("pane", 40),
    )
}

/// Open the queue card's review on [`code_explainer`], shown whole.
fn open_code_explainer(harness: &mut Harness<'static, HeadwayTestState>) {
    let fixture = review_fixture();
    seed_review_queue(harness, &fixture);
    add_queue_sources_with(harness, &code_explainer());
    open_review_queue(harness);
    wait_for_label(harness, "Keys come next.");
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::E);
    wait_for_label(harness, "Show less");
}

/// Whether a node's label holds `text`.
fn labelled_with(harness: &Harness<'static, HeadwayTestState>, text: &str) -> bool {
    harness.query_by_label_contains(text).is_some()
}

/// A code block past 30 lines shows its first 20 over a "Show all N lines"
/// button, which shows the rest; one marked `full`, or in a ba pane, shows
/// whole. A diff fence draws its lines rather than its source.
#[test]
fn review_explainer_folds_long_code_blocks() {
    let mut harness = behavioral_harness(egui::Vec2::new(1400.0, 2400.0));
    open_code_explainer(&mut harness);
    wait_for_label(&mut harness, "The end.");
    assert!(labelled_with(
        &harness,
        "+    self.index = (self.index + 1)"
    ));
    assert!(labelled_with(&harness, "plain 20"));
    assert!(!labelled_with(&harness, "plain 21"));
    assert!(labelled_with(&harness, "+whole 40"));
    assert!(labelled_with(&harness, "pane 40"));
    assert!(!labelled_with(&harness, "```"));
    assert_eq!(
        harness
            .query_all_by_label_contains("Show all")
            .map(|n| n.accesskit_node().label().unwrap_or_default().to_owned())
            .collect::<Vec<_>>(),
        ["Show all 40 lines"],
    );

    harness.get_by_label("Show all 40 lines").click_accesskit();
    harness.run_steps(2);
    assert!(labelled_with(&harness, "plain 40"));
    assert!(!labelled_with(&harness, "Show all"));
}

/// Snapshot: [`code_explainer`] beside the commit message, shown whole: the
/// diff fence's lines on moss and alert under a slate header, then the
/// plain block's first 20 lines fading out over its button.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_code() {
    review_explainer_code_snapshot(
        egui::ThemePreference::Light,
        "headway_review_explainer_code",
    );
}

/// Snapshot: [`snapshot_headway_review_explainer_code`] in the dark theme.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_code_dark() {
    review_explainer_code_snapshot(
        egui::ThemePreference::Dark,
        "headway_review_explainer_code_dark",
    );
}

fn review_explainer_code_snapshot(theme: egui::ThemePreference, name: &str) {
    let mut harness = headway_harness(egui::Vec2::new(1400.0, 900.0));
    harness.ctx.options_mut(|o| o.theme_preference = theme);
    open_code_explainer(&mut harness);
    harness.run_steps(3);
    harness.snapshot(name);
}

/// An explainer source with a table whose cells are marked: two `{ok}`, a
/// `{bad}`, a `{hot}` header and row cell, a `{dim}` note, and a mark in
/// code that stays text.
const TABLE_EXPLAINER: &str = "\
---
title: Marked cells
---

What each frame allocates.

| path {hot} | before | after | note |
|---|---|---|---|
| timeline | 991 | 885 {ok} | spacing_mut clones {dim} |
| thread | 412 | 430 {bad} | `{bad}` stays |
| profile {hot} | 210 | 198 {ok} | |

The end.
";

/// Open the queue card's review on [`TABLE_EXPLAINER`], shown whole.
fn open_table_explainer(harness: &mut Harness<'static, HeadwayTestState>) {
    let fixture = review_fixture();
    seed_review_queue(harness, &fixture);
    add_queue_sources_with(harness, TABLE_EXPLAINER);
    open_review_queue(harness);
    wait_for_label(harness, "Keys come next.");
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::E);
    wait_for_label(harness, "The end.");
}

/// A table cell's trailing `{ok}`, `{bad}`, `{hot}` or `{dim}` marks it and
/// isn't drawn; one in code is code.
#[test]
fn review_explainer_marks_table_cells() {
    let mut harness = behavioral_harness(egui::Vec2::new(1400.0, 2400.0));
    open_table_explainer(&mut harness);
    for text in ["885", "430", "profile", "spacing_mut clones", "path"] {
        let label = harness
            .get_by_label_contains(text)
            .accesskit_node()
            .label()
            .unwrap_or_default()
            .to_owned();
        assert!(!label.contains('{'), "{text}: {label:?}");
    }
    assert!(labelled_with(&harness, "{bad}"));
}

/// Snapshot: [`TABLE_EXPLAINER`] beside the commit message: the ok cells
/// in moss ink, the bad one in alert ink, the hot ones on brass-soft out to
/// their column's edges, the note in the third ink.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_table() {
    review_explainer_table_snapshot(
        egui::ThemePreference::Light,
        "headway_review_explainer_table",
    );
}

/// Snapshot: [`snapshot_headway_review_explainer_table`] in the dark theme.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_table_dark() {
    review_explainer_table_snapshot(
        egui::ThemePreference::Dark,
        "headway_review_explainer_table_dark",
    );
}

fn review_explainer_table_snapshot(theme: egui::ThemePreference, name: &str) {
    let mut harness = headway_harness(egui::Vec2::new(1400.0, 900.0));
    harness.ctx.options_mut(|o| o.theme_preference = theme);
    open_table_explainer(&mut harness);
    harness.run_steps(3);
    harness.snapshot(name);
}

/// An explainer source whose blocks take explain's shared fence options:
/// a figure with a `src=` and an `id=`, captioned; a ba block framed by
/// its `id=` alone; and a `wide` flow, drawn as any other since every
/// figure already spans the pane's column.
const OPTIONS_EXPLAINER: &str = "\
---
title: Shared fence options
---

Every block takes the same options.

```figure src=\"src/relay.rs\" id=limits
The relay **rejects** a REQ past its limit.
---
A figure with a src, captioned.
```

```ba id=swap
### Before
One reply.
### After
Two replies.
```

```flow wide label=\"A wide flow\"
a: Ask
b: Answer {moss}
a -> b
```

The end.
";

/// Open the queue card's review on [`OPTIONS_EXPLAINER`], shown whole.
fn open_options_explainer(harness: &mut Harness<'static, HeadwayTestState>) {
    let fixture = review_fixture();
    seed_review_queue(harness, &fixture);
    add_queue_sources_with(harness, OPTIONS_EXPLAINER);
    open_review_queue(harness);
    wait_for_label(harness, "Keys come next.");
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::E);
    wait_for_label(harness, "The end.");
}

/// A fence's `src=` draws as the file's upper-cased name over the figure,
/// and its `id=` nowhere.
#[test]
fn review_explainer_draws_fence_options() {
    let mut harness = behavioral_harness(egui::Vec2::new(1400.0, 2400.0));
    open_options_explainer(&mut harness);
    wait_for_label(&mut harness, "A figure with a src, captioned.");
    assert!(harness.query_by_label("SRC/RELAY.RS").is_some());
    for hidden in ["src/relay.rs", "limits", "swap", "id="] {
        assert!(!labelled_with(&harness, hidden), "{hidden} is drawn");
    }
}

/// Snapshot: [`OPTIONS_EXPLAINER`] beside the commit message: the srcname
/// over the captioned figure, the ba block in a frame for its id, and the
/// wide flow spanning the column as any figure does.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_explainer_options() {
    let mut harness = headway_harness(egui::Vec2::new(1400.0, 900.0));
    open_options_explainer(&mut harness);
    harness.run_steps(3);
    harness.snapshot("headway_review_explainer_options");
}

/// A review pane opened from a card's detail ("Review diff"), not the queue,
/// reads with the queue's keys: `G` scrolls the diff, `?` pins a strip that
/// says `q` goes back to the card, `n` steps to the next In Review card's
/// review, and `q` backs out to that card's detail.
#[test]
fn a_plain_review_pane_reads_with_the_queue_keys() {
    let fixture = review_fixture();
    // Short, so the two-file diff overflows and has somewhere to scroll.
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 420.0));
    seed_review_queue(&mut harness, &fixture);
    harness.get_by_label(QUEUE_CARDS[0]).click();
    wait_for_label(&mut harness, "± Review diff");
    harness.get_by_label("± Review diff").click_accesskit();
    // The byline opens the diff's scroll, so it moves when the diff does.
    wait_for_label(&mut harness, "local checkout");
    harness.run_steps(3);

    let before = label_top(&harness, "local checkout");
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::G);
    harness.run_steps(3);
    let after = label_top(&harness, "local checkout");
    assert!(
        after.is_none_or(|y| Some(y) < before),
        "G scrolls the diff: the byline went from {before:?} to {after:?}"
    );

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::Questionmark);
    wait_for_label(&mut harness, "back to card");
    wait_for_label(&mut harness, "next/prev file");

    press_board_keys(&mut harness, &[egui::Key::N]);
    wait_for_label(&mut harness, QUEUE_CARDS[1]);
    wait_for_any_label(&mut harness, "src/keys.rs");

    press_board_keys(&mut harness, &[egui::Key::Q]);
    wait_for_label(&mut harness, "± Review diff");
    wait_for_label(&mut harness, QUEUE_CARDS[1]);
}

/// Behavioural (no lavapipe): `}` steps a plain review pane to its card's
/// next (older) commit and `{` back to the newer, the byline showing each
/// commit's subject; at either end a notice says there's nothing further
/// rather than wrapping. The chip row ends in the keys' hint.
#[test]
fn braces_step_the_review_pane_through_its_commits() {
    let fixture = review_fixture();
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 900.0));
    record_local_checkout(&mut harness, &fixture);
    let card = harness_card_id(&mut harness, QUEUE_CARDS[0]);
    // Oldest first, each added once the last has folded so it stamps past
    // it; the subjects are the fixture commits' own, as the byline draws.
    let commits = [
        (&fixture.queue, QUEUE_MESSAGE.lines().next().unwrap()),
        (&fixture.images, "headway: refresh the queue screenshots"),
        (&fixture.verdicts, VERDICTS_MESSAGE.lines().next().unwrap()),
    ];
    harness.get_by_label(QUEUE_CARDS[0]).click();
    for (n, (sha, subject)) in commits.iter().enumerate() {
        add_fixture_record(&mut harness, card, sha, subject, None, None, &fixture);
        wait_for_any_label(&mut harness, &sha[..12]);
        if n > 0 {
            wait_for_label(&mut harness, &format!("All {} records ›", n + 1));
        }
    }
    let subject = |i: usize| commits[i].1;
    harness.get_by_label("± Review diff").click_accesskit();
    wait_for_any_label(&mut harness, subject(2));
    assert!(
        harness.query_by_label("commits").is_some(),
        "the {{ }} hint"
    );

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::OpenBracket);
    wait_for_label(&mut harness, "No newer commit on this card");
    assert!(harness.query_by_label(subject(2)).is_some());

    for i in (0..2).rev() {
        harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::CloseBracket);
        wait_for_any_label(&mut harness, subject(i));
    }
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::CloseBracket);
    wait_for_label(&mut harness, "No older commit on this card");
    assert!(harness.query_by_label(subject(0)).is_some(), "no wrap");

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::OpenBracket);
    wait_for_any_label(&mut harness, subject(1));
}

/// Behavioural (no lavapipe): a `}` typed into the review pane's comment
/// composer is text: it lands in the field, and the pane stays on its
/// commit (the composer, open on that commit alone, is still there).
#[test]
fn a_brace_typed_in_the_review_composer_stays_text() {
    let fixture = review_fixture();
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    let card = harness_card_id(&mut harness, QUEUE_CARDS[0]);
    let subject = "headway: D and X verdicts in the review queue";
    add_fixture_record(
        &mut harness,
        card,
        &fixture.verdicts,
        subject,
        None,
        None,
        &fixture,
    );
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    wait_for_label(&mut harness, "commits");
    wait_for_label(&mut harness, "local checkout");

    harness.press_key(egui::Key::C);
    wait_for_label(&mut harness, "this commit");
    harness
        .input_mut()
        .events
        .push(egui::Event::Text("}".to_owned()));
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::CloseBracket);
    harness.run_steps(3);

    let composer = harness
        .get_all_by_role(egui::accesskit::Role::MultilineTextInput)
        .find(|n| n.is_focused())
        .expect("the composer keeps the keyboard");
    assert_eq!(composer.value().as_deref(), Some("}"));
    assert!(
        harness.query_by_label("this commit").is_some(),
        "same commit"
    );
    assert!(
        harness
            .query_by_label("No older commit on this card")
            .is_none()
    );
}

/// The card detail takes the card actions: `s` opens its record's agentium
/// session, `n` steps to the next card in its column, `D` moves that card to
/// Done. An `s` typed into the comment composer stays text.
#[test]
fn the_detail_takes_the_card_actions() {
    const FIRST: &str = "Define nostr event model for boards";
    const SECOND: &str = "Sync cards across relays";
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let first = harness_card_id(&mut harness, FIRST);
    let second = harness_card_id(&mut harness, SECOND);
    let sha = "4e5f60718293a4b5c6d7e8f9012345678ab9c0d1";
    apply_demo_action(
        &mut harness,
        store::BoardAction::AddReview {
            card: first,
            review: event::ReviewFields {
                commit: Some(sha.to_string()),
                agentium: Some(QUEUE_SESSION.to_string()),
                ..Default::default()
            },
            sources: Vec::new(),
        },
    );
    harness.get_by_label(FIRST).click();
    wait_for_any_label(&mut harness, &sha[..12]);
    raised_opens(&mut harness);

    press_board_keys(&mut harness, &[egui::Key::S]);
    assert_eq!(
        raised_opens(&mut harness),
        vec![notedeck::OpenUri::new(QUEUE_SESSION)]
    );

    press_board_keys(&mut harness, &[egui::Key::N]);
    wait_for_label(&mut harness, SECOND);

    // `D` lands on the card `n` stepped to, not the one it stepped from.
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::D);
    wait_for_card_column(&mut harness, second, "Done");

    // Focused through AccessKit rather than clicked: the move's fold can still
    // add rows above the composer after the column changes, and a click (a
    // press frame then a release frame since egui 0.36) aimed at where the
    // field was then lands on whatever moved into its place.
    harness
        .get_all_by_role(egui::accesskit::Role::MultilineTextInput)
        .last()
        .expect("the comment composer")
        .focus();
    harness.run_ok();
    type_key(&mut harness, egui::Key::S, "s");
    assert_eq!(raised_opens(&mut harness), vec![], "s typed, not a session");
    let composer = harness
        .get_all_by_role(egui::accesskit::Role::MultilineTextInput)
        .find(|n| n.is_focused())
        .expect("the focused comment composer");
    assert_eq!(composer.value().as_deref(), Some("s"));
}

/// An `X` composer closes with the detail it was opened in. Before, it
/// stayed open over the next card's detail and took the Enter typed into that
/// card's comment box, posting the reason on the first card and sending it
/// back. Now the Enter is the comment box's newline, and the first card keeps
/// its column and its thread.
#[test]
fn the_reason_composer_does_not_follow_you_to_another_card() {
    const FIRST: &str = "Define nostr event model for boards";
    const SECOND: &str = "Sync cards across relays";
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let first = harness_card_id(&mut harness, FIRST);
    let (column, comments) = {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let app_ctx = state.notedeck.app_context();
        (
            demo_card_column(app_ctx.ndb, &author, first),
            demo_card_comments(app_ctx.ndb, &author, first),
        )
    };

    harness.get_by_label(FIRST).click();
    wait_for_label(&mut harness, "← Back");
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::X);
    wait_for_label(&mut harness, "Send back");
    harness
        .input_mut()
        .events
        .push(egui::Event::Text("flaky".to_string()));
    harness.run_ok();

    harness.get_by_label("← Back").click_accesskit();
    harness.run_ok();
    harness.get_by_label(SECOND).click();
    wait_for_label(&mut harness, "← Back");
    harness
        .get_all_by_role(egui::accesskit::Role::MultilineTextInput)
        .last()
        .expect("the comment composer")
        .click();
    harness.run_ok();
    type_key(&mut harness, egui::Key::H, "hi");
    harness.press_key(egui::Key::Enter);
    harness.run_ok();

    let composer = harness
        .get_all_by_role(egui::accesskit::Role::MultilineTextInput)
        .find(|n| n.is_focused())
        .expect("the focused comment composer");
    assert_eq!(
        composer.value().as_deref(),
        Some("hi\n"),
        "Enter is its own"
    );
    assert!(
        harness.query_by_label("Send back").is_none(),
        "composer closed"
    );
    // A send-back lands through the async writer: give it the time it would
    // take before checking it never came.
    let settle = Instant::now() + Duration::from_millis(500);
    while Instant::now() < settle {
        harness.run_ok();
        std::thread::sleep(Duration::from_millis(25));
    }
    let state = harness.state_mut();
    let author = state.account.pubkey;
    let app_ctx = state.notedeck.app_context();
    assert_eq!(
        demo_card_column(app_ctx.ndb, &author, first),
        column,
        "not sent back"
    );
    assert_eq!(
        demo_card_comments(app_ctx.ndb, &author, first),
        comments,
        "no review: comment"
    );
}

/// A grid `X` shows its composer on the frame of the press, focused and
/// without the X typed into it: the grid's keys run before the bar draws.
#[test]
fn a_grid_x_shows_its_composer_at_once() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    // One pass a frame, so a discard's second pass can't draw the bar late
    // and hide the order this checks.
    harness
        .ctx
        .options_mut(|o| o.max_passes = std::num::NonZeroUsize::MIN);
    press_board_keys(&mut harness, &[egui::Key::J]);
    // The key-down and its character straight into the input: `press_key*`
    // queues a release too, and `step` would run a frame for each.
    harness.input_mut().events.extend([
        egui::Event::Key {
            key: egui::Key::X,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::SHIFT,
        },
        egui::Event::Text("X".to_string()),
    ]);
    harness.step();
    assert!(
        harness.query_by_label("Send back").is_some(),
        "the bar draws on the press's frame"
    );
    harness.run_ok();
    assert_eq!(focused_text_input(&harness).value().as_deref(), Some(""));
}

/// The detail's sidebar keeps the newest review in reach under the thread:
/// its sha, its session and "Explainer ↗", with no "Review in session" link
/// (that stays the review pane's). "All 4 records ›" opens the review pane,
/// as `r` does.
#[test]
fn the_detail_sidebar_review_block_opens_the_pane() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 900.0));
    seed_detail_reviews(&mut harness);
    harness.get_by_label(DETAIL_REVIEW_CARD).click();
    let newest = DETAIL_RECORDS[3].0;
    wait_for_label(&mut harness, "All 4 records ›");
    // The newest record, its session and its explainer are in the body's
    // Review section and the sidebar; one older shown row has an explainer.
    assert_eq!(harness.get_all_by_label(&newest[..12]).count(), 2);
    assert_eq!(harness.get_all_by_label(QUEUE_SESSION).count(), 2);
    assert_eq!(harness.get_all_by_label("Explainer ↗").count(), 3);
    assert!(harness.query_by_label("Review in session").is_none());

    harness.get_by_label("All 4 records ›").click_accesskit();
    wait_for_absent(&mut harness, "± Review diff");
    assert!(harness.query_by_label("All 4 records ›").is_none());
}

/// Snapshot: the review queue open on the first of two In Review cards — the
/// breadcrumb bar with the card's status, its position and ↓/↑, the title row
/// with the record's icons, where the commit was found with its agentium
/// session in the byline, and its two-file diff. Then the same with `?`
/// pinning the queue's key strip.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_queue() {
    let fixture = review_fixture();
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    open_review_queue(&mut harness);
    harness.run_steps(3);
    harness.snapshot("headway_review_queue");

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::Questionmark);
    wait_for_label(&mut harness, "send back");
    harness.run_steps(3);
    harness.snapshot("headway_review_queue_key_hints");
}

/// Snapshot: the review pane's image diff (see
/// [`review_diff_shows_changed_images_before_and_after`]): `shot.png` before
/// and after side by side, the added `new.png` with only its after.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_image_diff() {
    let fixture = review_fixture();
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 1000.0));
    open_image_review(&mut harness, &fixture);
    wait_for_image_captions(&mut harness);
    harness.run_steps(3);
    harness.snapshot("headway_review_image_diff");
}

/// Snapshot: the review queue with a real-length current title (see
/// [`review_header_title_wraps_beside_its_icons`]): at 1200px it draws in
/// full on the title row, no ellipsis, beside the record's icons.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_queue_long_titles() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    open_retitled_queue(&mut harness, LONG_QUEUE_TITLE);
    harness.run_steps(3);
    harness.snapshot("headway_review_queue_long_titles");
}

/// Snapshot: an epic's review queue. Both queue cards are made subissues of
/// the demo epic, whose detail then offers "Review 2" in its Sub-issues
/// header; clicking it opens the queue over them, its header naming the epic
/// (`in <word-id>`) beside the position.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_queue_epic() {
    let fixture = review_fixture();
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    let epic = parent_under_demo_epic(&mut harness, &QUEUE_CARDS);
    harness.get_by_label(DEMO_EPIC).click();
    wait_for_label(&mut harness, "Review 2");
    harness.run_steps(3);
    harness.snapshot("headway_detail_epic_review");

    harness.get_by_label("Review 2").click_accesskit();
    wait_for_label(&mut harness, "1 / 2");
    wait_for_label(
        &mut harness,
        &format!("in {}", headway::wordid::encode(epic.bytes())),
    );
    wait_for_any_label(&mut harness, "src/queue.rs");
    wait_for_label(&mut harness, "local checkout");
    harness.run_steps(3);
    harness.snapshot("headway_review_queue_epic");
}

/// Snapshot: the review queue with `m` pressed: the commit body as written,
/// monospace, its hard wraps, list and trailers in place.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_raw_message() {
    let fixture = review_fixture();
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    open_review_queue(&mut harness);
    harness.press_key(egui::Key::M);
    wait_for_label(&mut harness, QUEUE_RAW);
    harness.run_steps(3);
    harness.snapshot("headway_review_raw_message");
}

/// Snapshot: a plain review pane (opened from a card's "Review diff") with `?`
/// pinning its key strip: the queue's strip, bar `q` going back to the card.
/// Its card has two records, so the sha chips end in the `{ }` hint.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_pane_key_hints() {
    let fixture = review_fixture();
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    harness.get_by_label(QUEUE_CARDS[0]).click();
    wait_for_label(&mut harness, "± Review diff");
    // A second, newer record, so the pane draws its sha chips and their
    // `{ }` hint. Added once the first has folded, so it stamps past it.
    let card = harness_card_id(&mut harness, QUEUE_CARDS[0]);
    let subject = "headway: D and X verdicts in the review queue";
    add_fixture_record(
        &mut harness,
        card,
        &fixture.verdicts,
        subject,
        None,
        None,
        &fixture,
    );
    wait_for_label(&mut harness, "All 2 records ›");
    harness.get_by_label("± Review diff").click_accesskit();
    wait_for_label(&mut harness, subject);
    wait_for_label(&mut harness, "local checkout");
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::Questionmark);
    wait_for_label(&mut harness, "back to card");
    harness.run_steps(3);
    harness.snapshot("headway_review_pane_key_hints");
}

/// Snapshot: a card's detail with `?` pinning its key strip: the card actions
/// and the detail's scrolling.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_detail_key_hints() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    harness
        .get_by_label("Define nostr event model for boards")
        .click();
    wait_for_label(&mut harness, "← Back");
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::Questionmark);
    wait_for_label(&mut harness, "session/review");
    harness.run_steps(3);
    harness.snapshot("headway_detail_key_hints");
}

/// Snapshot: the review queue on a phone-width screen, where the breadcrumb
/// bar drops the card ref and the column's name, and the title wraps beside
/// its icons.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_review_queue_narrow() {
    let fixture = review_fixture();
    let mut harness = headway_harness(egui::Vec2::new(420.0, 800.0));
    seed_review_queue(&mut harness, &fixture);
    open_review_queue(&mut harness);
    harness.run_steps(3);
    harness.snapshot("headway_review_queue_narrow");
}

/// The card the detail Review section tests seed their records on.
const DETAIL_REVIEW_CARD: &str = "Column reordering";

/// The detail Review section's four records, oldest first: `(sha, subject,
/// session, explainer)`. Not resolved (the section never loads a diff), so the
/// shas needn't exist; fixed, so the snapshot is too. The newest names a
/// session and an explainer, as an `autowork` done step records.
const DETAIL_RECORDS: [(&str, &str, Option<&str>, Option<&str>); 4] = [
    (
        "0a1b2c3d4e5f60718293a4b5c6d7e8f901234567",
        "headway: drag columns by their header",
        None,
        None,
    ),
    (
        "1b2c3d4e5f60718293a4b5c6d7e8f9012345678a",
        "headway: persist the column order as ranks",
        None,
        None,
    ),
    (
        "2c3d4e5f60718293a4b5c6d7e8f9012345678ab9",
        "headway: animate a column sliding into its new slot",
        None,
        Some(DETAIL_OLDER_EXPLAINER),
    ),
    (
        "3d4e5f60718293a4b5c6d7e8f9012345678ab9c0",
        "headway: keyboard column reordering with a long subject that has to elide",
        Some(QUEUE_SESSION),
        Some(QUEUE_EXPLAINER),
    ),
];

/// The explainer of [`DETAIL_RECORDS`]' second-newest record: not the
/// newest's, so a click on it can be told from `e`, which opens the newest's.
const DETAIL_OLDER_EXPLAINER: &str = "https://claude.ai/artifact/column-slide-explainer";

/// Record [`DETAIL_RECORDS`] on [`DETAIL_REVIEW_CARD`] ([`seed_records`]).
fn seed_detail_reviews(harness: &mut Harness<'static, HeadwayTestState>) {
    seed_records(harness, &DETAIL_RECORDS);
}

/// Record `records` (shaped as [`DETAIL_RECORDS`]) on [`DETAIL_REVIEW_CARD`],
/// oldest first, each from [`REVIEW_HOST`] with a deep checkout path. Waits
/// for each to fold before adding the next, so `AddReview` stamps it past the
/// last and the order is the listed one.
fn seed_records(
    harness: &mut Harness<'static, HeadwayTestState>,
    records: &[(&str, &str, Option<&str>, Option<&str>)],
) {
    let card = harness_card_id(harness, DETAIL_REVIEW_CARD);
    for (i, (sha, subject, session, explainer)) in records.iter().enumerate() {
        apply_demo_action(
            harness,
            store::BoardAction::AddReview {
                card,
                review: event::ReviewFields {
                    commit: Some(sha.to_string()),
                    title: Some(subject.to_string()),
                    branch: Some("headway".to_string()),
                    host: Some(REVIEW_HOST.to_string()),
                    path: Some("/home/jb55/dev/github/damus-io/notedeck-headway".to_string()),
                    agentium: session.map(str::to_string),
                    explainer: explainer.map(str::to_string),
                    ..Default::default()
                },
                sources: Vec::new(),
            },
        );
        let deadline = Instant::now() + SETTLE_TIMEOUT;
        loop {
            let folded = {
                let state = harness.state_mut();
                let author = state.account.pubkey;
                let app_ctx = state.notedeck.app_context();
                let txn = Transaction::new(app_ctx.ndb).expect("txn");
                let boards = headway::event::fold_board(app_ctx.ndb, &txn, &author)
                    .expect("folded")
                    .finalize();
                headway::event::find_board(&boards, &author, store::BOARD_ID)
                    .and_then(|view| view.card(card))
                    .map_or(0, |c| c.reviews.len())
            };
            if folded > i {
                break;
            }
            assert!(Instant::now() < deadline, "record {i} never folded");
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

/// Behavioural (no lavapipe): the detail's Review section lists a card's
/// records newest first, but only the newest three until "Show all 4" is
/// clicked; "Show fewer" folds it back.
#[test]
fn detail_review_section_shows_the_newest_three_until_show_all() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    seed_detail_reviews(&mut harness);
    harness.get_by_label(DETAIL_REVIEW_CARD).click();

    let short = |i: usize| &DETAIL_RECORDS[i].0[..12];
    // The newest is in the sidebar's Review block too.
    for i in 1..4 {
        wait_for_any_label(&mut harness, short(i));
    }
    assert!(
        harness.query_by_label(short(0)).is_none(),
        "the oldest record waits behind Show all"
    );

    harness.get_by_label("Show all 4").click_accesskit();
    wait_for_label(&mut harness, short(0));
    harness.get_by_label("Show fewer").click_accesskit();
    wait_for_absent(&mut harness, short(0));
}

/// Behavioural (no lavapipe): a row in the detail's Review section acts on its
/// own record, not the newest `r` and `e` act on. Clicking the second row's
/// sha pushes a `Review` entry naming that record, and clicking its explainer
/// opens that record's explainer — both through the card-action path the keys
/// and the sidebar take.
#[test]
fn a_detail_review_row_click_acts_on_its_own_record() {
    use notedeck::NavRequest;
    use notedeck_headway::HeadwayRoute;

    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 900.0));
    seed_detail_reviews(&mut harness);
    let card = harness_card_id(&mut harness, DETAIL_REVIEW_CARD);
    // The second row's record, newest first.
    let second = {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let app_ctx = state.notedeck.app_context();
        let txn = Transaction::new(app_ctx.ndb).expect("txn");
        let boards = headway::event::fold_board(app_ctx.ndb, &txn, &author)
            .expect("folded")
            .finalize();
        let view =
            headway::event::find_board(&boards, &author, store::BOARD_ID).expect("demo board");
        let record = &view.card(card).expect("card").reviews[1];
        assert_eq!(record.fields.commit.as_deref(), Some(DETAIL_RECORDS[2].0));
        record.id
    };
    harness.get_by_label(DETAIL_REVIEW_CARD).click();
    let second_sha = &DETAIL_RECORDS[2].0[..12];
    wait_for_label(&mut harness, second_sha);
    wait_for_label(&mut harness, "All 4 records ›");

    // Its explainer: the body's link on the line under its sha (the sidebar's
    // is right of the body, in the column of "All 4 records ›").
    let sha_top = label_top(&harness, second_sha).expect("second row's sha");
    let sidebar_left = harness
        .get_by_label("All 4 records ›")
        .accesskit_node()
        .bounding_box()
        .expect("sidebar records line")
        .x0;
    harness
        .get_all_by_label("Explainer ↗")
        .filter(|node| {
            node.accesskit_node()
                .bounding_box()
                .is_some_and(|bb| bb.x1 < sidebar_left && bb.y0 > sha_top)
        })
        .min_by(|a, b| {
            let top = |n: &Node<'_>| {
                n.accesskit_node()
                    .bounding_box()
                    .map_or(f64::MAX, |bb| bb.y0)
            };
            top(a).total_cmp(&top(b))
        })
        .expect("the second row's explainer")
        .click_accesskit();
    let mut opened = None;
    for _ in 0..4 {
        harness.step();
        opened = harness
            .output()
            .platform_output
            .commands
            .iter()
            .find_map(|c| match c {
                egui::OutputCommand::OpenUrl(open) => Some(open.url.clone()),
                _ => None,
            });
        if opened.is_some() {
            break;
        }
    }
    assert_eq!(opened.as_deref(), Some(DETAIL_OLDER_EXPLAINER));

    harness.state_mut().notedeck.app_context().navigator.take();
    harness.get_by_label(second_sha).click_accesskit();
    wait_for_absent(&mut harness, "± Review diff");
    let requests = harness.state_mut().notedeck.app_context().navigator.take();
    let reviews: Vec<&HeadwayRoute> = requests
        .iter()
        .filter_map(|req| match req {
            NavRequest::Push(token) => token.downcast_ref::<HeadwayRoute>(),
            _ => None,
        })
        .filter(|route| route.review_card().is_some())
        .collect();
    assert_eq!(reviews.len(), 1, "the click pushes one review entry");
    assert_eq!(reviews[0].review_card(), Some(card));
    assert_eq!(
        reviews[0].review_target().map(|t| t.record),
        Some(Some(second)),
        "the pane opens on the clicked record, not the newest"
    );
}

/// Where [`a_review_records_deploy_links_open_the_live_build`]'s record says
/// its commit's build is live.
const DEPLOY_URL: &str = "https://example.com/builds/3d4e5f607182/";

/// Behavioural (no lavapipe): a record's `deploy` URL is a click away wherever
/// its explainer is — the detail's Review row and sidebar ("Deployed ↗") and
/// the review pane's title row ("Deployed build") each open the live build.
#[test]
fn a_review_records_deploy_links_open_the_live_build() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 900.0));
    let card = harness_card_id(&mut harness, DETAIL_REVIEW_CARD);
    let sha = "3d4e5f60718293a4b5c6d7e8f9012345678ab9c0";
    apply_demo_action(
        &mut harness,
        store::BoardAction::AddReview {
            card,
            review: event::ReviewFields {
                commit: Some(sha.to_string()),
                title: Some("polyadvent: deploy the web build".to_string()),
                host: Some(REVIEW_HOST.to_string()),
                deploy: Some(DEPLOY_URL.to_string()),
                ..Default::default()
            },
            sources: Vec::new(),
        },
    );
    harness.get_by_label(DETAIL_REVIEW_CARD).click();
    wait_for_any_label(&mut harness, "Deployed ↗");

    // The body's Review row and the sidebar's block.
    let links = harness.get_all_by_label("Deployed ↗").count();
    assert_eq!(links, 2, "the row and the sidebar each link the build");
    for i in 0..links {
        harness
            .get_all_by_label("Deployed ↗")
            .nth(i)
            .expect("a deploy link")
            .click_accesskit();
        assert_eq!(opened_url(&mut harness).as_deref(), Some(DEPLOY_URL));
    }

    // The review pane's title row.
    harness.press_key(egui::Key::R);
    wait_for_label(&mut harness, "Deployed build");
    harness.get_by_label("Deployed build").click_accesskit();
    assert_eq!(opened_url(&mut harness).as_deref(), Some(DEPLOY_URL));
}

/// Stands in for Dave's `agentium:` reference parser, which the harness
/// doesn't load: each session it knows resolves to its kind-1 note, drawn by
/// [`StubSessionRenderer`].
struct StubSessionParser {
    sessions: Vec<(&'static str, NoteId)>,
}

impl notedeck::ReferenceParser for StubSessionParser {
    fn id(&self) -> &'static str {
        "agentium"
    }

    fn find(&self, text: &str) -> Option<std::ops::Range<usize>> {
        let start = text.find("agentium:")?;
        let len = text[start..]
            .find(char::is_whitespace)
            .unwrap_or(text.len() - start);
        Some(start..start + len)
    }

    fn resolve(
        &self,
        matched: &str,
        _ctx: &notedeck::ReferenceResolveCtx,
    ) -> Option<notedeck::ResolvedRef> {
        self.sessions
            .iter()
            .find(|(session, _)| *session == matched)
            .map(|(_, note)| notedeck::ResolvedRef::note(*note))
    }
}

/// Stands in for Dave's session chip: the note's content as a label that, on
/// a click, raises what Dave's does ([`notedeck::open_on_click`]).
struct StubSessionRenderer;

impl notedeck::KindRenderer for StubSessionRenderer {
    fn id(&self) -> &'static str {
        "test.session"
    }

    fn name(&self) -> &'static str {
        "Test session"
    }

    fn kinds(&self) -> &'static [u32] {
        &[1]
    }

    fn render(
        &self,
        ui: &mut egui::Ui,
        _note_context: &mut notedeck::NoteContext,
        req: &notedeck::KindRenderRequest,
    ) -> notedeck::KindRenderResponse {
        let response = ui.label(req.note.content());
        notedeck::open_on_click(ui, response, req)
    }
}

/// Behavioural (no lavapipe): a session chip in the detail's Review section
/// opens its own record's session the way `s` does, as one
/// `AppAction::Open` of it and not also the chip renderer's own open. The
/// second row's chip opens the older record's session, not the newest's
/// that `s` would; the sidebar's opens the newest's.
#[test]
fn a_detail_session_chip_click_opens_its_records_session() {
    const OLDER_SESSION: &str = "agentium:older-session-chip";
    const OLDER_CHIP: &str = "Older session chip";
    const NEWEST_CHIP: &str = "Newest session chip";
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 900.0));
    {
        let state = harness.state_mut();
        let secret = state.account.secret_key.secret_bytes();
        let ndb = state.notedeck.app_context().ndb.clone();
        let older = ingest_kind1(&ndb, OLDER_CHIP, &secret).id;
        let newest = ingest_kind1(&ndb, NEWEST_CHIP, &secret).id;
        state
            .notedeck
            .register_kind_renderer(Box::new(StubSessionRenderer));
        state
            .notedeck
            .register_reference_parser(Box::new(StubSessionParser {
                sessions: vec![(OLDER_SESSION, older), (QUEUE_SESSION, newest)],
            }));
    }
    let mut records = DETAIL_RECORDS;
    records[2].2 = Some(OLDER_SESSION);
    seed_records(&mut harness, &records);

    harness.get_by_label(DETAIL_REVIEW_CARD).click();
    wait_for_label(&mut harness, OLDER_CHIP);
    wait_for_label(&mut harness, "All 4 records ›");
    harness
        .state_mut()
        .notedeck
        .app_context()
        .app_actions
        .take();

    let raised = |harness: &mut Harness<'static, HeadwayTestState>| {
        harness.run_ok();
        let actions = harness
            .state_mut()
            .notedeck
            .app_context()
            .app_actions
            .take();
        actions
            .into_iter()
            .map(|action| match action {
                notedeck::AppAction::Open(open) => Ok(open),
                notedeck::AppAction::Note(_) => Err("AppAction::Note"),
                notedeck::AppAction::ToggleChrome => Err("AppAction::ToggleChrome"),
                notedeck::AppAction::CallTool(_) => Err("AppAction::CallTool"),
                notedeck::AppAction::RecordJump(_) => Err("AppAction::RecordJump"),
            })
            .collect::<Vec<_>>()
    };
    harness.get_by_label(OLDER_CHIP).click_accesskit();
    assert_eq!(
        raised(&mut harness),
        vec![Ok(notedeck::OpenUri::new(OLDER_SESSION))],
        "the row's chip opens its record's session, once"
    );

    let sidebar_left = harness
        .get_by_label("All 4 records ›")
        .accesskit_node()
        .bounding_box()
        .expect("sidebar records line")
        .x0;
    harness
        .get_all_by_label(NEWEST_CHIP)
        .find(|node| {
            node.accesskit_node()
                .bounding_box()
                .is_some_and(|bb| bb.x0 >= sidebar_left)
        })
        .expect("the sidebar's chip")
        .click_accesskit();
    assert_eq!(
        raised(&mut harness),
        vec![Ok(notedeck::OpenUri::new(QUEUE_SESSION))],
        "the sidebar's chip opens the newest record's session, once"
    );
}

/// Behavioural (no lavapipe): a description edit survives a sidebar Review
/// click in the frame that commits it. egui drops the editor's focus on the
/// press and fires the click on the release, so a quick click (here, press and
/// release in one frame) makes one detail pass carry both the edit and the
/// sidebar's `CardAction::Review`, which returns no board edit and used to
/// overwrite the edit with nothing.
///
/// The sidebar, not a body Review row: the body's rows sit under the editor,
/// whose collapse renumbers their widget ids in that frame, so egui drops a
/// row's click before the detail ever sees it.
#[test]
fn a_detail_review_click_keeps_a_same_frame_description_edit() {
    const EDITED: &str = "Drag a column header to reorder.";
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 900.0));
    seed_detail_reviews(&mut harness);
    let card = harness_card_id(&mut harness, DETAIL_REVIEW_CARD);
    harness.get_by_label(DETAIL_REVIEW_CARD).click();
    wait_for_label(&mut harness, "All 4 records ›");

    harness.get_by_label("Add description…").click_accesskit();
    harness.run_ok();
    harness
        .get_all_by_role(egui::accesskit::Role::MultilineTextInput)
        .find(|n| n.is_focused())
        .expect("the focused description editor")
        .type_text(EDITED);
    harness.run_ok();

    // One frame takes the press and the release: the editor commits on the
    // press and the sidebar's click fires on the release. Raw input, since
    // kittest's own click runs a frame per event.
    let link = harness
        .get_by_label("All 4 records ›")
        .accesskit_node()
        .bounding_box()
        .expect("the sidebar records line");
    let pos = egui::pos2(
        ((link.x0 + link.x1) / 2.0) as f32,
        ((link.y0 + link.y1) / 2.0) as f32,
    );
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(pos));
    harness.step();
    for pressed in [true, false] {
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    harness.run_ok();

    // The click still took: the review pane replaced the detail.
    assert!(harness.query_by_label("± Review diff").is_none());
    assert!(harness.query_by_label("All 4 records ›").is_none());

    // And the edit was published: the folded card carries it.
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        let description = {
            let state = harness.state_mut();
            let author = state.account.pubkey;
            let app_ctx = state.notedeck.app_context();
            let txn = Transaction::new(app_ctx.ndb).expect("txn");
            let boards = headway::event::fold_board(app_ctx.ndb, &txn, &author)
                .expect("folded")
                .finalize();
            headway::event::find_board(&boards, &author, store::BOARD_ID)
                .and_then(|view| view.card(card))
                .map(|c| c.description.clone())
        };
        if description.as_deref() == Some(EDITED) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the description edit was dropped: {description:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Snapshot: a card detail's Review section with four records — the newest
/// three as two-line rows (sha pill and subject; then where it was made, the
/// session and the explainer) and the "Show all 4" toggle — above the
/// "Review diff" button. Then on a phone-width screen, where each record's
/// second line wraps under its subject.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_detail_review() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 900.0));
    seed_detail_reviews(&mut harness);
    harness.get_by_label(DETAIL_REVIEW_CARD).click();
    // The newest sha shows twice (the section and the sidebar); this is once.
    wait_for_label(&mut harness, "All 4 records ›");
    for &(name, w, h) in &[
        ("headway_detail_review", 1200.0, 900.0),
        ("headway_detail_review_mobile", 400.0, 900.0),
    ] {
        harness.set_size(egui::Vec2::new(w, h));
        harness.run_steps(3);
        harness.snapshot(name);
    }
}

/// Snapshot: a card detail with four review records and a long comment
/// thread scrolled to its end, where the fixed sidebar still shows the newest
/// review under Properties: the sha pill and subject, the session chip, "Review
/// in session", "Explainer ↗" and "All 4 records ›".
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_detail_review_sidebar() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 700.0));
    seed_detail_reviews(&mut harness);
    let card = harness_card_id(&mut harness, DETAIL_REVIEW_CARD);
    // One comment, since comments added in the same second would order by id
    // and so differ from run to run. It's stamped in the oldest record's
    // second: the records are stamped one past another (T, T+1, …, running
    // ahead of the clock), and a same-second tie draws the activity row
    // first, so the thread is always the oldest record, the comment, then the
    // other three. T is the frozen clock (`headway::fmt::now`) the board
    // renders against, so every time drawn here is the same on every run.
    {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let secret = state.account.secret_key.secret_bytes();
        let app_ctx = state.notedeck.app_context();
        let txn = Transaction::new(app_ctx.ndb).expect("txn");
        let boards = headway::event::fold_board(app_ctx.ndb, &txn, &author)
            .expect("folded")
            .finalize();
        let c = headway::event::find_board(&boards, &author, store::BOARD_ID)
            .and_then(|view| view.card(card))
            .expect("the review card");
        let oldest = c.reviews.last().expect("the seeded records").created_at;
        store::ingest_signed(
            app_ctx.ndb,
            event::build_comment(&card, &Pubkey::new(c.author), None, SIDEBAR_THREAD, &[])
                .created_at(oldest),
            &store::Signer::new(&secret, None),
            &mut store::NoPublish,
        );
    }
    wait_for_card_comments(&mut harness, card, 1);
    harness.get_by_label(DETAIL_REVIEW_CARD).click();
    wait_for_label(&mut harness, "All 4 records ›");
    harness.run_steps(3);
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::G);
    harness.run_steps(3);
    harness.snapshot("headway_detail_review_sidebar");
}

/// Behavioural (no lavapipe): the detail's scroll keys move what's drawn, not
/// just the request they leave. On a short window a long comment thread
/// pushes the comment composer below the fold; `G` brings it up into view and
/// `gg` puts it back where it was.
#[test]
fn g_and_gg_scroll_the_detail() {
    const CARD: &str = "Define nostr event model for boards";
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 400.0));
    let card = harness_card_id(&mut harness, CARD);
    apply_demo_action(
        &mut harness,
        store::BoardAction::AddComment {
            card,
            body: SIDEBAR_THREAD.to_string(),
            reply_to: None,
            attachments: Vec::new(),
        },
    );
    wait_for_card_comments(&mut harness, card, 1);
    harness.get_by_label(CARD).click();
    wait_for_label(&mut harness, "← Back");
    harness.run_steps(3);

    let composer_top = |harness: &Harness<'static, HeadwayTestState>| {
        harness
            .get_all_by_role(egui::accesskit::Role::MultilineTextInput)
            .last()
            .and_then(|node| node.accesskit_node().bounding_box())
            .map(|bb| bb.y0)
            .expect("the comment composer")
    };
    let window = 400.0;
    let before = composer_top(&harness);
    assert!(
        before > window,
        "the composer starts below the fold: {before}"
    );

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::G);
    harness.run_steps(3);
    let bottom = composer_top(&harness);
    assert!(
        bottom < window,
        "G scrolls the composer into view: {before} -> {bottom}"
    );

    press_board_keys(&mut harness, &[egui::Key::G, egui::Key::G]);
    harness.run_steps(3);
    let top = composer_top(&harness);
    assert!(
        (top - before).abs() < 1.0,
        "gg scrolls back to the top: {before} -> {bottom} -> {top}"
    );
}

/// Behavioural (no lavapipe): Esc in the detail's title editor only leaves
/// the editor, which commits the edit; the detail stays open, and the next
/// Esc backs out to the grid.
#[test]
fn esc_in_the_title_editor_commits_and_keeps_the_detail() {
    const CARD: &str = "Define nostr event model for boards";
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let card = harness_card_id(&mut harness, CARD);
    harness.get_by_label(CARD).click();
    wait_for_label(&mut harness, "← Back");

    harness.get_by_label(CARD).click();
    harness.run_ok();
    harness
        .get_by_role(egui::accesskit::Role::TextInput)
        .type_text(" v2");
    harness.run_ok();
    press_board_keys(&mut harness, &[egui::Key::Escape]);

    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let title = demo_card_title(state.notedeck.app_context().ndb, &author, card);
        if title != CARD {
            assert!(title.contains("v2"), "the typed edit landed: {title:?}");
            break;
        }
        assert!(Instant::now() < deadline, "the title edit never committed");
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        harness.query_by_label("← Back").is_some(),
        "the first Esc kept the detail open"
    );

    press_board_keys(&mut harness, &[egui::Key::Escape]);
    wait_for_label(&mut harness, "7 cards · 5 columns");
}

/// A comment long enough to scroll the detail's main column past its Review
/// section, for [`snapshot_headway_detail_review_sidebar`] and
/// [`g_and_gg_scroll_the_detail`].
const SIDEBAR_THREAD: &str = "Picked this up: the reorder keys go on the column header.

First pass drags fine but loses the order on reload.

Ranks now persist; the column slides into its slot.

The slide overshoots on a narrow window, looking at it.

Fixed the overshoot, and the keys wrap at the ends now.

The header hit area was a bit small on touch.

Grew the hit area to the whole header row.

Ready for another look.";

/// Behavioural (no lavapipe): clicking a card also puts the board's keyboard
/// cursor on it, and the cursor survives the detail closing, so backing out
/// lands with the ring on the card you came from. The cursor is deliberately
/// separate from the open detail, which closing clears.
#[test]
fn clicking_a_card_leaves_the_cursor_on_it_after_back() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    assert_eq!(harness.state().headway.cursor(), None, "no cursor at boot");

    const CARD: &str = "Define nostr event model for boards";
    let card = {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let app_ctx = state.notedeck.app_context();
        demo_card_id(app_ctx.ndb, &author, CARD)
    };

    harness.get_by_label(CARD).click();
    wait_for_label(&mut harness, "← Back");
    harness.get_by_label("← Back").click_accesskit();
    wait_for_absent(&mut harness, "← Back");

    assert_eq!(harness.state().headway.cursor(), Some(card));
}

/// Press each of `keys` bare on the board, settling after each, the way
/// someone types them.
fn press_board_keys(harness: &mut Harness<'static, HeadwayTestState>, keys: &[egui::Key]) {
    for &key in keys {
        harness.press_key(key);
        harness.run_ok();
    }
}

/// Type `key` the way a real keyboard delivers it: the key press together with
/// the character it types. The board keymap has to swallow the character when it
/// acts on the key, or a field it focuses would receive it.
fn type_key(harness: &mut Harness<'static, HeadwayTestState>, key: egui::Key, text: &str) {
    harness
        .input_mut()
        .events
        .push(egui::Event::Text(text.to_owned()));
    harness.press_key(key);
    harness.run_ok();
}

/// A board [`open_card_by_keys`] opened a card on.
struct OpenedByKeys {
    harness: Harness<'static, HeadwayTestState>,
    /// The one card the app pushed a global-nav entry for.
    opened: NoteId,
}

/// Drive `keys` then Enter from a freshly booted board, wait for the detail to
/// open, and return the one card the app pushed a global-nav entry for.
fn open_card_by_keys(keys: &[egui::Key]) -> OpenedByKeys {
    use notedeck::NavRequest;
    use notedeck_headway::HeadwayRoute;

    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    press_board_keys(&mut harness, keys);
    press_board_keys(&mut harness, &[egui::Key::Enter]);
    wait_for_label(&mut harness, "← Back");

    // As in `opening_a_card_pushes_a_global_nav_entry`: nothing drains the
    // Navigator here, so this is every request since boot.
    let requests = harness.state_mut().notedeck.app_context().navigator.take();
    let pushed: Vec<NoteId> = requests
        .iter()
        .filter_map(|req| match req {
            NavRequest::Push(token) => token.downcast_ref::<HeadwayRoute>(),
            _ => None,
        })
        .filter_map(HeadwayRoute::selected_card)
        .collect();
    assert_eq!(
        pushed.len(),
        1,
        "opening a card by key pushes exactly one global-nav entry"
    );
    OpenedByKeys {
        harness,
        opened: pushed[0],
    }
}

/// The id of the demo card titled `title`, from the harness's own store.
fn harness_card_id(harness: &mut Harness<'static, HeadwayTestState>, title: &str) -> NoteId {
    let state = harness.state_mut();
    let author = state.account.pubkey;
    demo_card_id(state.notedeck.app_context().ndb, &author, title)
}

/// Behavioural (no lavapipe): `j` puts the cursor on the first card of the first
/// column and Enter opens it, through the same single global-nav push a click
/// makes.
#[test]
fn j_then_enter_opens_the_first_card() {
    let OpenedByKeys {
        mut harness,
        opened,
    } = open_card_by_keys(&[egui::Key::J]);
    let first = harness_card_id(&mut harness, "Define nostr event model for boards");
    assert_eq!(opened, first);
}

/// Behavioural (no lavapipe): `j j` walks down Backlog to its second card, and
/// `k` walks back up.
#[test]
fn j_and_k_walk_the_first_column() {
    use egui::Key::{J, K};

    let OpenedByKeys {
        mut harness,
        opened,
    } = open_card_by_keys(&[J, J]);
    let second = harness_card_id(&mut harness, "Sync cards across relays");
    assert_eq!(opened, second, "j j lands on the second card");

    let OpenedByKeys {
        mut harness,
        opened,
    } = open_card_by_keys(&[J, J, K]);
    let first = harness_card_id(&mut harness, "Define nostr event model for boards");
    assert_eq!(opened, first, "j j k lands back on the first");
}

/// Behavioural (no lavapipe): `g g` is a jump, so Ctrl-O puts the grid's
/// cursor back on the card it left from, and Ctrl-I takes it to the first
/// card again.
#[test]
fn ctrl_o_and_ctrl_i_walk_the_grid_cursor_across_g_g() {
    use egui::Key::{G, I, J, O};

    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let first = harness_card_id(&mut harness, "Define nostr event model for boards");
    let second = harness_card_id(&mut harness, "Sync cards across relays");
    press_board_keys(&mut harness, &[J, J]);
    assert_eq!(harness.state().headway.cursor(), Some(second));

    press_board_keys(&mut harness, &[G, G]);
    assert_eq!(harness.state().headway.cursor(), Some(first), "g g");

    harness.press_key_modifiers(egui::Modifiers::CTRL, O);
    harness.run_ok();
    assert_eq!(
        harness.state().headway.cursor(),
        Some(second),
        "Ctrl-O back to where g g left from"
    );

    harness.press_key_modifiers(egui::Modifiers::CTRL, I);
    harness.run_ok();
    assert_eq!(
        harness.state().headway.cursor(),
        Some(first),
        "Ctrl-I forward to the first card"
    );
}

/// The name of the column `card` sits in on the demo board, folded fresh off
/// the db (so it reflects ingested moves, not the rendered frame).
fn demo_card_column(ndb: &Ndb, author: &Pubkey, card: NoteId) -> String {
    let txn = Transaction::new(ndb).expect("txn");
    let reducer = headway::event::fold_board(ndb, &txn, author).expect("demo board folded");
    let boards = reducer.finalize();
    let view = headway::event::find_board(&boards, author, store::BOARD_ID).expect("demo board");
    view.columns
        .iter()
        .find(|c| c.cards.iter().any(|c| c.id == card))
        .unwrap_or_else(|| panic!("card {card:?} is on no column"))
        .name
        .clone()
}

/// How many comments the demo board's `card` has.
fn demo_card_comments(ndb: &Ndb, author: &Pubkey, card: NoteId) -> usize {
    let txn = Transaction::new(ndb).expect("txn");
    let reducer = headway::event::fold_board(ndb, &txn, author).expect("demo board folded");
    let boards = reducer.finalize();
    let view = headway::event::find_board(&boards, author, store::BOARD_ID).expect("demo board");
    view.card(card).expect("the card").comments.len()
}

/// The demo board's `card`, folded fresh off the db.
fn demo_card_title(ndb: &Ndb, author: &Pubkey, card: NoteId) -> String {
    let txn = Transaction::new(ndb).expect("txn");
    let reducer = headway::event::fold_board(ndb, &txn, author).expect("demo board folded");
    let boards = reducer.finalize();
    let view = headway::event::find_board(&boards, author, store::BOARD_ID).expect("demo board");
    view.card(card).expect("the card").title.clone()
}

/// Pump frames until the demo board's `card` has folded in `count` comments,
/// or panic after a deadline. Comments land on the async writer thread.
fn wait_for_card_comments(
    harness: &mut Harness<'static, HeadwayTestState>,
    card: NoteId,
    count: usize,
) {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        let state = harness.state_mut();
        let author = state.account.pubkey;
        if demo_card_comments(state.notedeck.app_context().ndb, &author, card) >= count {
            return;
        }
        assert!(Instant::now() < deadline, "the comments never folded");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Pump frames until `card` has been ingested into the column named `column`,
/// or panic after a deadline. Card moves land on the async writer thread.
fn wait_for_card_column(
    harness: &mut Harness<'static, HeadwayTestState>,
    card: NoteId,
    column: &str,
) {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let now_in = demo_card_column(state.notedeck.app_context().ndb, &author, card);
        if now_in == column {
            // The db has the move; the app's view folds it in on its next
            // pass. Take that pass, so a click aimed off the layout that
            // follows hits the card where it now is, not where it was.
            harness.run_ok();
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the card to reach {column:?}; it's in {now_in:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Behavioural (no lavapipe): Shift+L moves the cursor card into the next
/// column and Shift+H brings it back. The cursor follows the card by id, so the
/// second key acts on it in its new column.
#[test]
fn shift_l_and_shift_h_move_the_cursor_card_across_columns() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let card = harness_card_id(&mut harness, "Define nostr event model for boards");

    press_board_keys(&mut harness, &[egui::Key::J]);
    assert_eq!(harness.state().headway.cursor(), Some(card));

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::L);
    wait_for_card_column(&mut harness, card, "Todo");
    assert_eq!(
        harness.state().headway.cursor(),
        Some(card),
        "cursor follows"
    );

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::H);
    wait_for_card_column(&mut harness, card, "Backlog");
    assert_eq!(
        harness.state().headway.cursor(),
        Some(card),
        "cursor follows"
    );
}

/// Behavioural (no lavapipe): `/` focuses the filter field without typing the
/// slash into it.
#[test]
fn slash_focuses_an_empty_filter() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    type_key(&mut harness, egui::Key::Slash, "/");
    harness.run_ok();

    let field = focused_text_input(&harness);
    assert_eq!(field.value().as_deref(), Some(""), "the / was not typed");
}

/// Behavioural (no lavapipe): `c` opens the add-card composer, focused and
/// empty — the `c` itself isn't typed into it.
#[test]
fn c_opens_an_empty_add_card_composer() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    type_key(&mut harness, egui::Key::C, "c");
    harness.run_ok();

    // The card composer is multiline, so it's the one MultilineTextInput.
    let composer = harness
        .get_all_by_role(egui::accesskit::Role::MultilineTextInput)
        .find(|n| n.is_focused())
        .expect("a focused add-card composer");
    assert_eq!(composer.value().as_deref(), Some(""), "the c was not typed");
}

/// Behavioural (no lavapipe): keys typed into the filter field stay text — `j`
/// types a j rather than moving the cursor, and Enter doesn't open a card.
#[test]
fn typing_in_the_filter_never_navigates() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    harness
        .get_by_role(egui::accesskit::Role::TextInput)
        .click();
    harness.run_ok();

    type_key(&mut harness, egui::Key::J, "j");
    assert_eq!(
        focused_text_input(&harness).value().as_deref(),
        Some("j"),
        "j typed into the filter"
    );
    assert_eq!(harness.state().headway.cursor(), None, "j didn't move");

    press_board_keys(&mut harness, &[egui::Key::Enter]);
    for _ in 0..3 {
        harness.run_ok();
    }
    assert!(
        harness.query_by_label("← Back").is_none(),
        "Enter in the filter doesn't open a card"
    );
}

/// Snapshot: the board after `j l`, the cursor ring on Todo's first card.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_board_cursor() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    press_board_keys(&mut harness, &[egui::Key::J, egui::Key::L]);
    harness.run_steps(3);
    harness.snapshot("headway_board_cursor");
}

/// `?` pins chrome's which-key strip of board keys and a second
/// `?` puts it away; a pending `g` shows just its continuation meanwhile.
#[test]
fn question_mark_toggles_the_key_hint_strip() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    assert!(harness.query_by_label("columns").is_none());

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::Questionmark);
    wait_for_label(&mut harness, "columns");

    press_board_keys(&mut harness, &[egui::Key::G]);
    wait_for_label(&mut harness, "first/last");
    assert!(harness.query_by_label("columns").is_none());
    press_board_keys(&mut harness, &[egui::Key::G]);
    wait_for_label(&mut harness, "columns");

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::Questionmark);
    wait_for_absent(&mut harness, "columns");
}

/// The board keys (headway:notedeck/next-various-calm): `]b` steps to the
/// Side board and `[b` back, through chrome's keymap; `gb` opens the picker,
/// whose focused filter narrows to Side as "side" is typed, and Enter
/// switches to it. Behavioural (accesskit only), so it runs without lavapipe.
#[test]
fn board_keys_step_and_pick_boards() {
    const SIDE_SWITCHER: &str = "Side  ▾";
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    seed_side_board(&mut harness);
    wait_for_board_in_switcher(&mut harness, "Side");

    press_board_keys(&mut harness, &[egui::Key::CloseBracket, egui::Key::B]);
    wait_for_label(&mut harness, SIDE_SWITCHER);
    press_board_keys(&mut harness, &[egui::Key::OpenBracket, egui::Key::B]);
    wait_for_label(&mut harness, SWITCHER_LABEL);

    press_board_keys(&mut harness, &[egui::Key::G, egui::Key::B]);
    wait_for_label(&mut harness, "headway");
    harness.get_by_label("side");
    focused_text_input(&harness).type_text("side");
    wait_for_absent(&mut harness, "headway");
    harness.get_by_label("side");
    press_board_keys(&mut harness, &[egui::Key::Enter]);
    wait_for_label(&mut harness, SIDE_SWITCHER);
    assert!(
        harness.query_by_label("Switch to board…").is_none(),
        "Enter closes the picker"
    );
}

/// Pump frames until the board switcher lists a board titled `title`: a
/// seeded board reaches the switcher a fold after it reaches nostrdb.
fn wait_for_board_in_switcher(harness: &mut Harness<'static, HeadwayTestState>, title: &str) {
    harness.get_by_label(SWITCHER_LABEL).click();
    wait_for_label(harness, title);
    press_board_keys(harness, &[egui::Key::Escape]);
    wait_for_absent(harness, title);
}

/// Snapshot: the `gb` board picker over the grid, the open board ticked and
/// the highlight moved down onto Side.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_board_picker() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    seed_side_board(&mut harness);
    wait_for_board_in_switcher(&mut harness, "Side");
    press_board_keys(&mut harness, &[egui::Key::G, egui::Key::B]);
    wait_for_label(&mut harness, "side");
    press_board_keys(&mut harness, &[egui::Key::ArrowDown]);
    harness.run_steps(3);
    harness.snapshot("headway_board_picker");
}

/// The switcher's "Set emoji…" opens a field over the board's emoji; Enter
/// sets what was typed, and the header then names the board by it. Opening it
/// again shows the emoji, and an emptied field clears it. Behavioural
/// (accesskit only), so it runs without lavapipe.
#[test]
fn switcher_sets_and_clears_the_board_emoji() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let open_field = |harness: &mut Harness<'static, HeadwayTestState>, switcher: &str| {
        harness.get_by_label(switcher).click();
        harness.run_ok();
        harness.get_by_label("Set emoji…").click();
        harness.run_ok();
        focused_text_input(harness).focus();
    };

    open_field(&mut harness, SWITCHER_LABEL);
    focused_text_input(&harness).type_text("🚀");
    harness.run_ok();
    focused_text_input(&harness).focus();
    harness.key_press(egui::Key::Enter);
    wait_for_label(&mut harness, "🚀 Headway  ▾");

    open_field(&mut harness, "🚀 Headway  ▾");
    assert_eq!(
        focused_text_input(&harness).value().as_deref(),
        Some("🚀"),
        "the field opens over the current emoji"
    );
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    harness.key_press(egui::Key::Backspace);
    harness.run_ok();
    focused_text_input(&harness).focus();
    harness.key_press(egui::Key::Enter);
    wait_for_label(&mut harness, SWITCHER_LABEL);
}

/// Give the account's own board `slug` the emoji `emoji`, as `nd headway emoji`
/// would, and wait for the switcher to name it by it.
fn set_board_emoji(harness: &mut Harness<'static, HeadwayTestState>, slug: &str, emoji: &str) {
    let state = harness.state_mut();
    let author = state.account.pubkey;
    let secret = state.account.secret_key.secret_bytes();
    let app_ctx = &mut state.notedeck.app_context();
    let txn = Transaction::new(app_ctx.ndb).expect("txn");
    let reducer = headway::event::fold_board(app_ctx.ndb, &txn, &author).expect("folded");
    let boards = reducer.finalize();
    let view = headway::event::find_board(&boards, &author, slug).expect("own board");
    store::apply(
        app_ctx.ndb,
        slug,
        view,
        &author,
        &store::Signer::new(&secret, None),
        store::BoardAction::SetBoardEmoji {
            emoji: Some(emoji.to_owned()),
        },
        &mut store::NoPublish,
    );
}

/// Snapshot: boards named by their emoji (headway:headway/maze-exclude-edit).
/// The open board's header reads "🚀 Headway", and the `gb` picker lists it
/// and the Side board each after its emoji, with colour emoji from notedeck's
/// bundled Noto font.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_board_emoji() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    seed_side_board(&mut harness);
    set_board_emoji(&mut harness, store::BOARD_ID, "🚀");
    set_board_emoji(&mut harness, "side", "🧪");
    wait_for_label(&mut harness, "🚀 Headway  ▾");
    press_board_keys(&mut harness, &[egui::Key::G, egui::Key::B]);
    wait_for_label(&mut harness, "🧪 Side");
    harness.run_steps(3);
    harness.snapshot("headway_board_emoji");
}

/// Snapshot: the board with the which-key strip pinned open under the columns,
/// the cursor on Backlog's first card.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_board_key_hints() {
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    press_board_keys(&mut harness, &[egui::Key::J]);
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::Questionmark);
    harness.run_steps(3);
    harness.snapshot("headway_board_key_hints");
}

/// Regression (behavioural, no lavapipe): a `Card` route whose card isn't on the
/// board *yet* must not back out of its own history entry.
///
/// `board_ui` used to drop any selection `find_card` missed, so the post-render
/// nav diff read Card→Board and emitted a `Back` that pops a real global-history
/// entry. On a cross-app deep link — where the chrome pushes the routed entry
/// before Headway has necessarily folded that card in — the card would open and
/// immediately snap back to the board. The selection is now held until the detail
/// has actually rendered it once (`detail_for`), which is what separates a card
/// that *went away* from one that hasn't arrived.
#[test]
fn a_card_that_has_not_folded_in_keeps_its_route_entry() {
    use notedeck::NavRequest;
    use notedeck_headway::HeadwayRoute;

    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));

    // Nothing drains the Navigator in this chrome-less harness, so clear out
    // whatever boot and the board's first frames enqueued; what we read back
    // below is then only what the unresolved route produced.
    harness.state_mut().notedeck.app_context().navigator.take();

    // A card id on no board here — the shape a deep link takes while its card is
    // still in flight (or, today, a remote card that lands late).
    let absent = NoteId::new([0xab; 32]);
    harness.state_mut().nav_token = Some(std::rc::Rc::new(HeadwayRoute::card(absent, None)));

    // The diff runs once per render pass; a single frame reproduces the bug, and
    // the rest prove the entry isn't backed out of on some later frame either.
    for _ in 0..5 {
        harness.run_ok();
    }

    let requests = harness.state_mut().notedeck.app_context().navigator.take();
    let backs = requests
        .iter()
        .filter(|req| matches!(req, NavRequest::Back))
        .count();
    assert_eq!(
        backs, 0,
        "a route whose card hasn't folded in must keep its own history entry"
    );
    // Nor is it pruned: a card never on the board hasn't left it.
    assert!(
        !requests
            .iter()
            .any(|req| matches!(req, NavRequest::Remove(_))),
        "a card that hasn't folded in yet isn't pruned from the history"
    );
}

/// The over-suppression guard for the test above: holding an unresolved selection
/// must not swallow the *real* dismissal. With a card's detail genuinely open,
/// deleting it still steps the global history back to the board — `resolve_detail_outcome`
/// clears the selection itself in the same frame, so the Card→Board diff still fires.
#[test]
fn deleting_the_open_card_still_backs_out_to_the_board() {
    use notedeck::NavRequest;
    use notedeck_headway::HeadwayRoute;

    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));

    const CARD: &str = "Define nostr event model for boards";
    let card = {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let app_ctx = state.notedeck.app_context();
        demo_card_id(app_ctx.ndb, &author, CARD)
    };

    harness.state_mut().nav_token = Some(std::rc::Rc::new(HeadwayRoute::card(
        card,
        Some(CARD.into()),
    )));
    wait_for_label(&mut harness, "← Back");
    // Drop the push the open itself enqueued, so the only requests left are the
    // delete's.
    harness.state_mut().notedeck.app_context().navigator.take();

    harness.get_by_label("Delete card").click_accesskit();
    // The frame that takes the click. Not `run_ok`: once the delete folds in,
    // the card is gone and the detail asks for Back again every frame until
    // the chrome lands the first one, which this harness never does.
    harness.step();

    let backs = harness
        .state_mut()
        .notedeck
        .app_context()
        .navigator
        .take()
        .iter()
        .filter(|req| matches!(req, NavRequest::Back))
        .count();
    assert_eq!(
        backs, 1,
        "deleting the open card backs the global history out to the board"
    );
}

/// The history the chrome keeps for its app in front.
type ChromeStack = notedeck::NavStack<std::rc::Rc<dyn std::any::Any>>;

/// The chrome of a [`chrome_harness`].
fn chrome_of<'h>(harness: &'h Harness<'static, HeadwayTestState>) -> &'h notedeck_chrome::Chrome {
    harness.state().chrome.as_ref().expect("a chrome harness")
}

/// The history the chrome of a [`chrome_harness`] keeps for its app in front.
fn history<'h>(harness: &'h Harness<'static, HeadwayTestState>) -> &'h ChromeStack {
    chrome_of(harness).history().expect("an app in front")
}

/// The Headway route on top of a [`chrome_harness`]'s history, if it is one.
fn top_route<'h>(
    harness: &'h Harness<'static, HeadwayTestState>,
) -> Option<&'h notedeck_headway::HeadwayRoute> {
    history(harness)
        .top()
        .downcast_ref::<notedeck_headway::HeadwayRoute>()
}

/// Run chrome frames until `done` holds of the chrome's history, or panic
/// naming `what` after a deadline. Checks before each frame, so it runs none
/// when `done` already holds. For a push or a back that lands once its
/// frame runs, or a change that lands through async ndb ingest, such as an
/// archive folding in.
fn frames_until(
    harness: &mut Harness<'static, HeadwayTestState>,
    what: &str,
    done: impl Fn(&ChromeStack) -> bool,
) {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    while !done(history(harness)) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}; on screen:\n{}",
            tree_text(harness)
        );
        harness.run_ok();
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The chrome's back, Alt-←, and the frames after it.
fn chrome_back(harness: &mut Harness<'static, HeadwayTestState>) {
    harness.press_key_modifiers(egui::Modifiers::ALT, egui::Key::ArrowLeft);
    harness.run_ok();
}

/// The chrome's forward, Alt-→, and the frames after it.
fn chrome_forward(harness: &mut Harness<'static, HeadwayTestState>) {
    harness.press_key_modifiers(egui::Modifiers::ALT, egui::Key::ArrowRight);
    harness.run_ok();
}

/// Raise `action` as an app does mid-render, for the chrome to route after
/// the next frame's app pass, and run that frame alone.
fn act(harness: &mut Harness<'static, HeadwayTestState>, action: notedeck::AppAction) {
    harness
        .state_mut()
        .notedeck
        .app_context()
        .app_actions
        .push(action);
    harness.step();
}

/// Push `routes` onto the chrome's history in one frame, as Headway's own
/// pushes go: queued on the navigator and applied by the chrome after the
/// app's pass, so no entry but the last is drawn.
fn push_routes(
    harness: &mut Harness<'static, HeadwayTestState>,
    routes: impl IntoIterator<Item = notedeck_headway::HeadwayRoute>,
) {
    {
        let app_ctx = harness.state_mut().notedeck.app_context();
        for route in routes {
            app_ctx.navigator.push_route(route);
        }
    }
    harness.run_ok();
}

/// Pump frames until the demo board, folded fresh off the db, passes `done`,
/// or panic after a deadline naming `what`. Board edits land on the async
/// writer thread, so a helper that applies one waits here before returning:
/// a caller then waits on its UI only when that's what it's testing.
fn wait_for_demo(
    harness: &mut Harness<'static, HeadwayTestState>,
    what: &str,
    done: impl Fn(&headway::event::BoardView) -> bool,
) {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let app_ctx = state.notedeck.app_context();
        let txn = Transaction::new(app_ctx.ndb).expect("txn");
        let boards = headway::event::fold_board(app_ctx.ndb, &txn, &author)
            .expect("folded")
            .finalize();
        let view =
            headway::event::find_board(&boards, &author, store::BOARD_ID).expect("demo board");
        if done(view) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Full chrome round-trip (behavioural, no lavapipe): Headway inside the real
/// chrome, whose history takes the app's pushes and whose back pops them.
/// A real card click grows the history, drilling into a subissue pushes
/// rather than collapsing it, and two chrome backs walk the trail to the
/// board.
#[test]
fn chrome_nav_loop_card_open_then_back_returns_to_board() {
    use notedeck_headway::HeadwayRoute;

    let mut harness = chrome_harness();

    // The board root shows the grid; no card entry yet.
    assert_eq!(
        history(&harness).len(),
        1,
        "board root only until a card is opened"
    );
    assert!(
        harness.query_by_label("7 cards · 5 columns").is_some(),
        "the board grid renders at the root"
    );

    // Click a card: the click lands on the next frame, whose self-push the
    // chrome applies.
    const CARD: &str = "Define nostr event model for boards";
    let card = harness_card_id(&mut harness, CARD);
    harness.get_by_label(CARD).click();
    frames_until(&mut harness, "the card's entry", |s| s.len() == 2);

    // The click pushed a Card entry onto the global stack (so the back chevron is now
    // live), carrying the clicked card's route.
    assert_eq!(
        top_route(&harness).and_then(HeadwayRoute::selected_card),
        Some(card),
        "the pushed entry is the clicked card"
    );
    wait_for_label(&mut harness, "← Back");

    // Drill from the card into one of its subissues. This is the case that was
    // broken: a card→card jump used to `replace` the top, which collapses the whole
    // history (`ReplacementType::All`) — dropping the board root so a global-back had
    // nowhere to return. It must PUSH instead, growing the stack to three.
    const SUBISSUE: &str = "Sync cards across relays";
    let subissue = harness_card_id(&mut harness, SUBISSUE);
    // The subissue title shows up in more than one place in the parent detail (the
    // checklist and a dependency list); either row navigates to it via `OpenCard`,
    // so click the first match.
    harness
        .get_all_by_label(SUBISSUE)
        .next()
        .expect("subissue row present in the parent detail")
        .click();
    frames_until(
        &mut harness,
        "the subissue's entry (a push, not a collapse)",
        |s| s.len() == 3,
    );
    assert_eq!(
        top_route(&harness).and_then(HeadwayRoute::selected_card),
        Some(subissue),
        "the pushed entry is the subissue"
    );
    wait_for_label(&mut harness, "← Back");

    // Back from the subissue returns to its parent card (not straight to the
    // board), and a second back returns to the board grid — a walkable trail.
    chrome_back(&mut harness);
    assert_eq!(
        top_route(&harness).and_then(HeadwayRoute::selected_card),
        Some(card),
        "back from the subissue returns to the parent card"
    );

    chrome_back(&mut harness);
    assert_eq!(
        history(&harness).len(),
        1,
        "a second back pops to the board root"
    );
    wait_for_absent(&mut harness, "← Back");
    assert!(
        harness.query_by_label("7 cards · 5 columns").is_some(),
        "back returns to the board grid"
    );
}

/// Full chrome round-trip for the graph view (behavioural, no lavapipe): as
/// [`chrome_nav_loop_card_open_then_back_returns_to_board`], but exercising
/// the graph leg — opening an epic's card, then its dependency graph from the
/// detail's "View dependency graph" action, pushes a `Graph` entry one level
/// deeper than the card, and a chrome back off the graph returns to the
/// epic's detail (not straight to the board).
#[test]
fn chrome_nav_loop_graph_open_then_back_returns_to_epic_detail() {
    use notedeck_headway::HeadwayRoute;

    let mut harness = chrome_harness();

    // Open the epic's card — it carries sub-issues, so its detail offers the graph.
    const EPIC: &str = "Define nostr event model for boards";
    let epic = harness_card_id(&mut harness, EPIC);
    harness.get_by_label(EPIC).click();
    frames_until(&mut harness, "the epic card's entry", |s| s.len() == 2);
    wait_for_label(&mut harness, "☍ View dependency graph");

    // Click the graph entry point. It sets local graph mode, which the app diffs
    // into a pushed `Graph` route — the stack grows to three, one deeper than the
    // card, carrying the epic id.
    harness.get_by_label("☍ View dependency graph").click();
    frames_until(
        &mut harness,
        "the graph's entry, deeper than the epic card",
        |s| s.len() == 3,
    );
    assert_eq!(
        top_route(&harness).and_then(HeadwayRoute::graph_epic),
        Some(epic),
        "the pushed entry is the epic's graph"
    );

    // The graph view's breadcrumb ("· dependency graph") only exists in the
    // graph top bar, so its presence proves the graph is up.
    wait_for_label(&mut harness, "· dependency graph");

    // Back from the graph returns to the epic's card (not the board): the
    // popped entry is the `Card` route the graph was entered from.
    chrome_back(&mut harness);
    assert_eq!(
        top_route(&harness).and_then(HeadwayRoute::selected_card),
        Some(epic),
        "back from the graph returns to the epic card"
    );
    // The graph is gone and the epic's detail (with its graph entry point) is back.
    wait_for_absent(&mut harness, "· dependency graph");
    wait_for_label(&mut harness, "☍ View dependency graph");

    // A second back pops to the board root.
    chrome_back(&mut harness);
    assert_eq!(
        history(&harness).len(),
        1,
        "a second back pops to the board root"
    );
    wait_for_absent(&mut harness, "← Back");
    assert!(
        harness.query_by_label("7 cards · 5 columns").is_some(),
        "back returns to the board grid"
    );
}

/// Full chrome round-trip for the review queue: `R` pushes one entry, stepping
/// through the queue pushes none, a chrome back returns to the board grid, and
/// a forward onto the queue's entry reopens it on the card it was left at.
#[test]
fn chrome_nav_loop_review_queue_is_one_entry() {
    use notedeck_headway::HeadwayRoute;

    const CARDS: [&str; 2] = ["Inline card creation", "Column reordering"];
    let repo = tempfile::tempdir().expect("repo dir");
    let mut harness = chrome_harness();
    seed_in_review(
        &mut harness,
        repo.path(),
        &CARDS,
        &["src/queue_one.rs", "src/queue_two.rs"],
    );

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    frames_until(&mut harness, "the queue's entry", |s| s.len() == 2);
    assert!(top_route(&harness).is_some_and(HeadwayRoute::is_review_queue));
    wait_for_label(&mut harness, "1 / 2");

    harness.press_key(egui::Key::N);
    wait_for_label(&mut harness, "2 / 2");
    wait_for_label(&mut harness, CARDS[1]);
    assert_eq!(
        history(&harness).len(),
        2,
        "stepping the queue pushes nothing"
    );

    chrome_back(&mut harness);
    wait_for_label(&mut harness, "7 cards · 5 columns");
    assert!(harness.query_by_label("← Back").is_none());

    chrome_forward(&mut harness);
    wait_for_label(&mut harness, "2 / 2");
    wait_for_label(&mut harness, CARDS[1]);
    assert_eq!(
        history(&harness).len(),
        2,
        "reopening the queue pushes nothing"
    );
}

/// The demo board's epic: "Sync cards across relays" and "Scaffold the
/// Headway app crate" are its subissues.
const DEMO_EPIC: &str = "Define nostr event model for boards";

/// Make each of the demo cards titled `children` a subissue of [`DEMO_EPIC`],
/// and wait for every relation to fold in. Returns the epic's id.
fn parent_under_demo_epic(
    harness: &mut Harness<'static, HeadwayTestState>,
    children: &[&str],
) -> NoteId {
    let epic = harness_card_id(harness, DEMO_EPIC);
    let cards: Vec<NoteId> = children
        .iter()
        .map(|child| harness_card_id(harness, child))
        .collect();
    for &card in &cards {
        apply_demo_action(
            harness,
            store::BoardAction::SetParent {
                card,
                parent: Some(epic),
            },
        );
    }
    wait_for_demo(harness, "the subissues to fold under the epic", |view| {
        cards
            .iter()
            .all(|&card| view.card(card).is_some_and(|c| c.parent == Some(epic)))
    });
    epic
}

/// Full chrome round-trip for an epic's review queue (behavioural, no
/// lavapipe): `R` on the epic's detail pushes one queue entry that seeds the
/// epic underneath and walks only its In Review descendants ("Inline card
/// creation", also In Review, is outside it, so the queue is `1 / 2`, not
/// `1 / 3`), naming the epic in its header. A chrome back lands on the epic's
/// detail, a forward reopens the same epic's queue where it was left, and `q`
/// leaves it for the epic's detail as one back.
#[test]
fn chrome_nav_loop_epic_review_queue() {
    use notedeck_headway::HeadwayRoute;

    const CARDS: [&str; 3] = [
        "Inline card creation",
        "Sync cards across relays",
        "Column reordering",
    ];
    let repo = tempfile::tempdir().expect("repo dir");
    let mut harness = chrome_harness();
    seed_in_review(
        &mut harness,
        repo.path(),
        &CARDS,
        &["src/one.rs", "src/two.rs", "src/three.rs"],
    );
    let epic = parent_under_demo_epic(&mut harness, &[CARDS[2]]);
    let scope_label = format!("in {}", headway::wordid::encode(epic.bytes()));

    harness.get_by_label(DEMO_EPIC).click();
    frames_until(&mut harness, "the epic's entry", |s| s.len() == 2);
    wait_for_label(&mut harness, "Review 2");

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    frames_until(&mut harness, "the epic's queue entry", |s| s.len() == 3);
    let route = top_route(&harness);
    assert!(route.is_some_and(HeadwayRoute::is_review_queue));
    assert_eq!(route.and_then(|r| r.selected_card()), Some(epic));
    assert_eq!(
        route.and_then(|r| r.title()),
        Some(format!("Review queue: {DEMO_EPIC}").as_str())
    );
    wait_for_label(&mut harness, "1 / 2");
    wait_for_label(&mut harness, &scope_label);

    harness.press_key(egui::Key::N);
    wait_for_label(&mut harness, "2 / 2");
    harness.press_key(egui::Key::N);
    wait_for_label(&mut harness, "2 / 2");
    assert!(
        harness.query_by_label(CARDS[0]).is_none(),
        "the In Review card outside the epic isn't in its queue"
    );
    assert_eq!(
        history(&harness).len(),
        3,
        "stepping the queue pushes nothing"
    );

    // Back lands on the epic's detail, not the grid.
    chrome_back(&mut harness);
    wait_for_label(&mut harness, "Review 2");
    wait_for_absent(&mut harness, "2 / 2");
    assert!(harness.query_by_label("7 cards · 5 columns").is_none());

    // Forward reopens the epic's queue where it was left.
    chrome_forward(&mut harness);
    wait_for_label(&mut harness, "2 / 2");
    wait_for_label(&mut harness, &scope_label);
    assert_eq!(
        history(&harness).len(),
        3,
        "reopening the queue pushes nothing"
    );

    // `q` leaves it for the epic's detail, as one back: the queue's entry
    // goes onto the forward stack rather than being replaced.
    harness.press_key(egui::Key::Q);
    frames_until(&mut harness, "q's back", |s| s.len() == 2);
    let route = top_route(&harness);
    assert!(
        route.is_some_and(|r| r.selected_card() == Some(epic) && r.review_card().is_none()),
        "the back lands on the epic's detail"
    );
    assert!(
        history(&harness).can_go_forward(),
        "q is a back, no new entry"
    );
    wait_for_label(&mut harness, "Review 2");
}

/// Archive the demo cards `cards` off the board, and wait for every archive
/// to fold in.
fn archive_demo_cards(harness: &mut Harness<'static, HeadwayTestState>, cards: &[NoteId]) {
    for &card in cards {
        apply_demo_action(harness, store::BoardAction::ArchiveCard { card });
    }
    wait_for_demo(harness, "the archived cards to leave the board", |view| {
        cards.iter().all(|&card| view.card(card).is_none())
    });
}

/// A back onto a queue entry of another scope than the one the queue holds
/// retakes its snapshot from the board (the board's queue after an epic's,
/// and the reverse), and one with nothing left in review backs off onto the
/// grid saying so. Before, the notice went up and was wiped in the same
/// frame, so the entry backed off with no message.
#[test]
fn chrome_nav_loop_queue_back_off_keeps_its_notice() {
    use notedeck_headway::HeadwayRoute;

    const CARDS: [&str; 3] = [
        "Inline card creation",
        "Sync cards across relays",
        "Column reordering",
    ];
    let repo = tempfile::tempdir().expect("repo dir");
    let mut harness = chrome_harness();
    let ids = seed_in_review(
        &mut harness,
        repo.path(),
        &CARDS,
        &["src/one.rs", "src/two.rs", "src/three.rs"],
    );
    let epic = parent_under_demo_epic(&mut harness, &[CARDS[2]]);

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    wait_for_label(&mut harness, "1 / 3");

    // The epic's detail and its queue over the board's queue, as a history
    // walk leaves them. The demo epic already holds "Sync cards across
    // relays", so its queue walks two.
    push_routes(
        &mut harness,
        [
            HeadwayRoute::card(epic, None),
            HeadwayRoute::review_queue(Some(epic), None),
        ],
    );
    wait_for_label(&mut harness, "1 / 2");

    chrome_back(&mut harness);
    chrome_back(&mut harness);
    wait_for_label(&mut harness, "1 / 3");
    chrome_forward(&mut harness);
    chrome_forward(&mut harness);
    wait_for_label(&mut harness, "1 / 2");

    // The queue's card goes last. Its archive steps the queue on as a
    // verdict does, onto the epic's other card, which has to be gone by
    // then: still in review, its own archive would be a verdict on the last
    // card and close the queue. Archived together, the two fold in one
    // frame or two as the ingester pleases.
    assert!(
        harness.query_by_label(CARDS[1]).is_some() && harness.query_by_label(CARDS[2]).is_none(),
        "the epic's queue opens on {:?}",
        CARDS[1]
    );
    archive_demo_cards(&mut harness, &[ids[0], ids[2]]);
    archive_demo_cards(&mut harness, &[ids[1]]);
    wait_for_label(&mut harness, "This card is no longer on the board.");

    chrome_back(&mut harness);
    chrome_back(&mut harness);
    frames_until(
        &mut harness,
        "the empty queue backing off onto the board",
        |s| s.len() == 1,
    );
    // The notice first: it's up for NOTICE_SECS of egui time, which the
    // harness's steps advance, so waiting on anything else first could let
    // it lapse. The archives have folded, so the grid's count is already
    // drawn beside it.
    wait_for_label(&mut harness, "Nothing in review");
    assert!(
        harness.query_by_label("4 cards · 5 columns").is_some(),
        "the notice is on the grid"
    );
}

/// An epic archived while its review queue is open, with the queue's one
/// card: the queue, left with nothing, closes onto the epic's detail, whose
/// entry stays since an archived card's detail still opens, showing it
/// archived. Leaving that is an ordinary back onto the board. Before an
/// archived card's detail opened, `q` selected the gone epic, the same frame
/// dropped it and forgot it had shown, and the grid drew under the epic's
/// detail entry for good. The queue is opened with the detail's "Review 1"
/// button, the click `R` stands in for elsewhere.
#[test]
fn chrome_nav_loop_epic_queue_whose_epic_was_archived_lands_on_its_detail() {
    const CARDS: [&str; 1] = ["Column reordering"];
    let repo = tempfile::tempdir().expect("repo dir");
    let mut harness = chrome_harness();
    let ids = seed_in_review(&mut harness, repo.path(), &CARDS, &["src/one.rs"]);
    let epic = parent_under_demo_epic(&mut harness, &CARDS);

    harness.get_by_label(DEMO_EPIC).click();
    wait_for_label(&mut harness, "Review 1");
    harness.get_by_label("Review 1").click_accesskit();
    frames_until(&mut harness, "the button's queue entry", |s| s.len() == 3);
    // The epic's, not the board's: both would read "1 / 1" here.
    assert!(top_route(&harness).is_some_and(|r| r.is_review_queue()));
    assert_eq!(
        top_route(&harness).and_then(|r| r.selected_card()),
        Some(epic),
        "the queue is scoped to the epic"
    );
    wait_for_label(&mut harness, "1 / 1");

    archive_demo_cards(&mut harness, &[epic, ids[0]]);
    frames_until(&mut harness, "the epic's detail", |s| {
        s.len() == 2
            && s.top()
                .downcast_ref::<notedeck_headway::HeadwayRoute>()
                .is_some_and(|r| r.selected_card() == Some(epic))
    });
    wait_for_label(&mut harness, "This card is archived.");

    harness.press_key(egui::Key::Escape);
    frames_until(&mut harness, "the board root", |s| s.len() == 1);
    wait_for_label(&mut harness, "5 cards · 5 columns");
    assert!(harness.query_by_label("← Back").is_none());
}

/// As [`chrome_nav_loop_epic_queue_whose_epic_was_archived_lands_on_its_detail`],
/// with the epic's queue reached by a history walk, so the epic's detail
/// never drew. The queue's card stays, so `q` is what closes it, onto the
/// epic's detail entry, which stayed with the epic archived and draws it so.
/// A back from there reaches the board. Before an archived card's detail
/// opened, that entry was pruned; had it stayed, the back would have landed
/// on it, and it would have held the selection
/// as a card not folded in yet and never back on to the board.
#[test]
fn chrome_nav_loop_archived_epics_queue_backs_onto_its_undrawn_detail() {
    use notedeck_headway::HeadwayRoute;

    const CARDS: [&str; 1] = ["Column reordering"];
    let repo = tempfile::tempdir().expect("repo dir");
    let mut harness = chrome_harness();
    seed_in_review(&mut harness, repo.path(), &CARDS, &["src/one.rs"]);
    let epic = parent_under_demo_epic(&mut harness, &CARDS);

    push_routes(
        &mut harness,
        [
            HeadwayRoute::card(epic, None),
            HeadwayRoute::review_queue(Some(epic), None),
        ],
    );
    wait_for_label(&mut harness, "1 / 1");
    wait_for_label(&mut harness, CARDS[0]);

    archive_demo_cards(&mut harness, &[epic]);

    harness.press_key(egui::Key::Q);
    frames_until(&mut harness, "the epic's detail", |s| {
        s.len() == 2
            && s.top()
                .downcast_ref::<HeadwayRoute>()
                .is_some_and(|r| r.selected_card() == Some(epic))
    });
    wait_for_label(&mut harness, "This card is archived.");

    harness.press_key(egui::Key::Escape);
    frames_until(&mut harness, "the board root", |s| s.len() == 1);
    wait_for_label(&mut harness, "6 cards · 5 columns");
    assert!(harness.query_by_label("← Back").is_none());
}

/// Behavioural (no lavapipe): `R` on a card's detail with nothing in review
/// under it says so and opens nothing, even with In Review cards elsewhere.
#[test]
fn epic_review_queue_with_nothing_under_the_card_does_not_open() {
    let repo = tempfile::tempdir().expect("repo dir");
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    seed_in_review(
        &mut harness,
        repo.path(),
        &["Inline card creation"],
        &["src/one.rs"],
    );
    harness.get_by_label(DEMO_EPIC).click();
    wait_for_label(&mut harness, "← Back");
    assert!(harness.query_by_label("Review 1").is_none());
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    wait_for_label(&mut harness, "Nothing in review under this card");
    assert_eq!(queue_pushes_and_last_back(&mut harness).pushes, 0);
}

/// `S` in the review queue leaves for the record's agentium session: the app
/// raises an `AppAction::Open` naming the session, with a `/code-review`
/// message that names the commit and the card, and Headway itself pushes no
/// history entry, so the chrome's switch to Dave is the only one and back
/// returns to the queue. This chrome runs no Dave, so the open never
/// resolves: the chrome holds it ([`Chrome::pending_open`](notedeck_chrome::Chrome::pending_open)),
/// which is where it's read. (The chrome's leg — Dave takes the open as one
/// history entry, and back returns — is notedeck_chrome's
/// `open_lands_an_agentium_session_in_dave_and_back_returns`.) The header's
/// "Review in session" icon raises the same open.
#[test]
fn shift_s_in_the_queue_opens_the_session_asking_for_a_review() {
    let fixture = review_fixture();
    let mut harness = chrome_harness();
    seed_review_queue(&mut harness, &fixture);

    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::R);
    wait_for_label(&mut harness, "1 / 2");
    wait_for_label(&mut harness, QUEUE_SESSION);
    wait_for_label(&mut harness, "Review in session");
    assert_eq!(history(&harness).len(), 2, "the queue is one entry");

    // The open each input raised, read off the frame that took it, then let
    // lapse so the next one's can't be mistaken for it.
    let held = |harness: &mut Harness<'static, HeadwayTestState>| -> notedeck::OpenUri {
        let open = chrome_of(harness)
            .pending_open()
            .cloned()
            .expect("the input raised an open");
        let deadline = Instant::now() + SETTLE_TIMEOUT;
        while chrome_of(harness).pending_open().is_some() {
            assert!(Instant::now() < deadline, "the held open never lapsed");
            harness.run_ok();
        }
        open
    };

    // The frame that sees Shift-S down is the one that raises the open.
    harness.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::S);
    let raised = held(&mut harness);
    assert_eq!(raised.reference, QUEUE_SESSION);
    let msg = raised.msg.as_deref().expect("S sends a message");
    assert!(msg.starts_with("launch a /code-review"), "{msg}");
    assert!(
        msg.contains(&format!("commit {}", &fixture.queue[..12])),
        "{msg}"
    );
    assert!(msg.contains("card headway:"), "{msg}");
    assert_eq!(
        history(&harness).len(),
        2,
        "Headway pushes nothing for the open"
    );
    wait_for_label(&mut harness, "1 / 2");

    // The header icon does the same.
    harness.get_by_label("Review in session").click_accesskit();
    harness.step();
    assert_eq!(held(&mut harness), raised, "the icon is S");

    // `s` opens the session with no message.
    harness.press_key(egui::Key::S);
    harness.step();
    assert_eq!(held(&mut harness), notedeck::OpenUri::new(QUEUE_SESSION));
}

/// Title of the one card [`seed_roadmap_board`] puts on its board. It exists on no
/// other board, so seeing it rendered proves the `roadmap` board is the active one.
const ROADMAP_CARD: &str = "roadmap-only card";

/// Seed a second own board, `roadmap`, carrying a single [`ROADMAP_CARD`], and wait
/// for that card to fold in, returning its id. The demo board stays active: this
/// only writes events, so the tests that use it get a board the app is *not* on.
fn seed_roadmap_board(harness: &mut Harness<'static, HeadwayTestState>) -> NoteId {
    let state = harness.state_mut();
    let author = state.account.pubkey;
    let secret = state.account.secret_key.secret_bytes();
    let app_ctx = &mut state.notedeck.app_context();
    let ndb: &Ndb = app_ctx.ndb;
    store::seed_board(
        ndb,
        &author,
        &secret,
        "roadmap",
        "Roadmap",
        &mut store::NoPublish,
    );
    let view = wait_own_board(ndb, &author, "roadmap");
    store::apply(
        ndb,
        "roadmap",
        &view,
        &author,
        &store::Signer::plain(&secret),
        store::BoardAction::AddCard(store::NewCard {
            col: 0,
            title: ROADMAP_CARD.to_string(),
            ..store::NewCard::default()
        }),
        &mut store::NoPublish,
    );

    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        let card = {
            let txn = Transaction::new(ndb).expect("txn");
            event::load_board(ndb, &txn, &author, "roadmap").and_then(|view| {
                view.columns
                    .iter()
                    .flat_map(|c| c.cards.iter())
                    .find(|c| c.title == ROADMAP_CARD)
                    .map(|c| c.id)
            })
        };
        if let Some(card) = card {
            return card;
        }
        assert!(
            Instant::now() < deadline,
            "{ROADMAP_CARD:?} never folded onto the roadmap board"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Right-click the node labelled `label`, as a mouse does: move onto its
/// centre, then press and release the secondary button there.
fn secondary_click(harness: &mut Harness<'static, HeadwayTestState>, label: &str) {
    let bounds = harness
        .get_by_label(label)
        .accesskit_node()
        .bounding_box()
        .expect("the node's bounds");
    let pos = egui::pos2(
        ((bounds.x0 + bounds.x1) / 2.0) as f32,
        ((bounds.y0 + bounds.y1) / 2.0) as f32,
    );
    let events = &mut harness.input_mut().events;
    events.push(egui::Event::PointerMoved(pos));
    for pressed in [true, false] {
        events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    harness.run_ok();
}

/// Behavioural (no lavapipe): a card's context-menu "Move to board" lands.
/// The grid raises it as a `BoardEffect::CardMove` that only the app's
/// `drain_effects` acts on, and the keys harness drops it, so this is
/// the one test that drives the whole way: the card leaves the demo board and
/// folds onto the one picked.
#[test]
fn move_to_board_from_the_card_menu_lands() {
    const CARD: &str = "Inline card creation";
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    seed_roadmap_board(&mut harness);
    let card = harness_card_id(&mut harness, CARD);

    secondary_click(&mut harness, CARD);
    harness.get_by_label("Move to board").hover();
    harness.run_ok();
    harness.get_by_label("Roadmap").click_accesskit();
    harness.run_ok();

    wait_for_label(&mut harness, "6 cards · 5 columns");
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let app_ctx = state.notedeck.app_context();
        let txn = Transaction::new(app_ctx.ndb).expect("txn");
        let on_roadmap = event::load_board(app_ctx.ndb, &txn, &author, "roadmap")
            .is_some_and(|view| view.card(card).is_some());
        if on_roadmap {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{CARD:?} never folded onto the roadmap board"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The note id of `author`'s own board definition (kind 30619) for `slug` — what
/// an inline board reference in another app carries, so what a cross-app open of
/// the board itself is handed.
fn own_board_note_id(ndb: &Ndb, author: &Pubkey, slug: &str) -> NoteId {
    let txn = Transaction::new(ndb).expect("txn");
    let filter = Filter::new()
        .kinds([event::KIND_BOARD as u64])
        .authors([author.bytes()])
        .build();
    ndb.query(&txn, &[filter], 64)
        .expect("query boards")
        .into_iter()
        .find(|r| matches!(event::parse(&r.note), Some(event::HeadwayEvent::Board(b)) if b.id == slug))
        .map(|r| NoteId::new(*r.note.id()))
        .unwrap_or_else(|| panic!("no board note for {slug:?}"))
}

/// headway:headway/glow-lock-soda: a back onto a card's entry lands on that
/// card's board, whichever board is active. The issue list opens a card on
/// another board; a chip from another app then opens a card on the first
/// board, switching back to it; `q` backs onto the list's card. Its route
/// names the card by id alone, so Headway used to look for it on the chip's
/// board, hold the selection forever over a grid, and send every key to a
/// detail that never drew: `g i` did nothing.
#[test]
fn chrome_nav_loop_back_onto_a_card_on_another_board_switches_to_it() {
    use notedeck::{AppAction, NoteAction};
    use notedeck_headway::HeadwayRoute;

    let mut harness = chrome_harness();
    seed_side_board(&mut harness);

    // The list, over every board, then the Side board's card from it.
    open_list_all_boards(&mut harness);
    wait_for_label(&mut harness, SIDE_CARD);
    harness.get_by_label(SIDE_CARD).click();
    wait_for_label(&mut harness, "← Back");
    assert_eq!(
        top_route(&harness).and_then(HeadwayRoute::title),
        Some(SIDE_CARD),
        "a card opened on another board is titled off the list's row"
    );

    // A chip opens a demo-board card, routed by the chrome as a click on it
    // is: the active board switches back to the demo board.
    let demo = harness_card_id(&mut harness, DEMO_EPIC);
    act(&mut harness, AppAction::Note(NoteAction::note(demo)));
    wait_for_label(&mut harness, DEMO_EPIC);

    // `q` backs onto the Side card's entry: its detail shows, on its board.
    harness.press_key(egui::Key::Q);
    wait_for_label(&mut harness, SIDE_CARD);
    wait_for_label(&mut harness, "← Back");

    // And the keys still work: `q` again lands on the list.
    harness.press_key(egui::Key::Q);
    wait_for_label(&mut harness, "Issues");
    assert!(
        top_route(&harness).is_some_and(HeadwayRoute::is_list),
        "the second back lands on the list's entry"
    );
}

/// An app with nothing to draw, in front of Headway in a [`chrome_harness_with`]
/// as the app a cross-app open comes from.
struct Opener;

impl App for Opener {
    fn render(&mut self, _ctx: &mut AppContext<'_>, _ui: &mut egui::Ui) -> notedeck::AppResponse {
        notedeck::AppResponse::none()
    }
}

/// The headline cross-app deep-link invariant (behavioural, no lavapipe): opening a
/// Headway card from *another* app lands exactly **one** entry on Headway's stack,
/// which the chrome's opener return pops to land back in the app the click came
/// from.
///
/// The open is the chrome's `AppAction::Note` path, raised while another app
/// is in front: Headway's `open_note_route` mints the route, and the chrome
/// pushes it — its one push. The card lives on a board that is *not* active, so
/// its detail can only render once the open has switched boards, and its title
/// can only come off the issue event: the route is minted before that board's
/// view has folded.
///
/// Before the hook existed the chrome pushed an untyped app-switch entry and the
/// app's own post-render diff pushed the card on top of it — two entries, and the
/// first back landed on the Headway board rather than the source app.
#[test]
fn chrome_nav_loop_cross_app_open_pushes_one_entry() {
    use notedeck::{AppAction, NoteAction};
    use notedeck_chrome::NotedeckApp;

    const HEADWAY: usize = 0;
    const OPENER: usize = 1;
    let mut harness =
        chrome_harness_with([NotedeckApp::Other("opener".to_owned(), Box::new(Opener))]);
    let card = seed_roadmap_board(&mut harness);
    harness
        .state_mut()
        .chrome
        .as_mut()
        .expect("a chrome harness")
        .set_active(OPENER as i32);
    harness.run_ok();

    act(&mut harness, AppAction::Note(NoteAction::note(card)));
    assert_eq!(
        chrome_of(&harness).active_app(),
        HEADWAY,
        "the open lands in Headway"
    );
    assert_eq!(
        history(&harness).len(),
        2,
        "a cross-app open is one history entry"
    );
    let route = top_route(&harness).expect("the entry carries a Headway route");
    assert_eq!(route.selected_card(), Some(card), "the route is the card");
    assert_eq!(
        route.title(),
        Some(ROADMAP_CARD),
        "the title comes off the issue event, no folded view needed"
    );

    // The detail comes up once the roadmap board is active and folded. The card is
    // on no other board, so this also proves the open switched boards.
    wait_for_label(&mut harness, "← Back");

    // Keep driving the loop: the fold landing must not push a second entry
    // (reconcile sees Card→same Card) or pop this one (the not-yet-folded
    // selection is held, not dropped).
    for _ in 0..5 {
        harness.run_ok();
    }
    assert_eq!(
        history(&harness).len(),
        2,
        "no spurious push or pop once the card has opened"
    );
    assert!(harness.query_by_label("← Back").is_some());

    // One chrome back is the opener return: it pops the one entry and lands
    // back in the app the open came from, leaving Headway on its root.
    chrome_back(&mut harness);
    assert_eq!(
        chrome_of(&harness).active_app(),
        OPENER,
        "back returns to the opener"
    );
    harness
        .state_mut()
        .chrome
        .as_mut()
        .expect("a chrome harness")
        .set_active(HEADWAY as i32);
    assert_eq!(
        history(&harness).len(),
        1,
        "the return popped the card's entry"
    );
}

/// An open *by reference string* — `AppAction::Open` with a
/// `headway:<board>/<word-id>?msg=…` [`notedeck::OpenUri`] — lands exactly where a
/// click on the card's inline chip does: one global-history entry for the card
/// (behavioural, no lavapipe).
///
/// The chrome's `AppAction::Open` arm resolves the reference through the
/// *registered* parsers relative to the selected account, then opens the note
/// the way the click path does. The card is on a board that isn't active. The
/// `msg` is carried but not consumed, so it must not change where the open
/// lands.
#[test]
fn open_uri_for_a_card_ref_lands_one_history_entry() {
    use notedeck::{AppAction, OpenUri, ReferenceResolveCtx};
    use notedeck_headway::HeadwayRoute;

    let mut harness = chrome_harness();
    let card = seed_roadmap_board(&mut harness);

    let uri = format!(
        "{}?msg=%22review%20this%22",
        headway::wordid::card_ref("roadmap", card.bytes())
    );
    let open = OpenUri::parse(&uri).expect("a card ref parses");
    assert_eq!(open.msg.as_deref(), Some("review this"));
    let reference = open.reference.clone();

    act(&mut harness, AppAction::Open(open));
    frames_until(&mut harness, "the open to land", |s| s.len() == 2);
    wait_for_label(&mut harness, "← Back");
    for _ in 0..5 {
        harness.run_ok();
    }
    assert!(chrome_of(&harness).pending_open().is_none(), "nothing held");
    assert_eq!(
        history(&harness).len(),
        2,
        "an open by URI is one history entry"
    );
    assert_eq!(
        top_route(&harness).and_then(HeadwayRoute::selected_card),
        Some(card),
        "the route is the card"
    );

    // Prose around the reference is not a reference: nothing resolves.
    let state = harness.state_mut();
    let app_ctx = state.notedeck.app_context();
    let txn = Transaction::new(app_ctx.ndb).expect("txn");
    let resolve_ctx = ReferenceResolveCtx {
        ndb: app_ctx.ndb,
        txn: &txn,
        selected_account: Some(*app_ctx.accounts.selected_account_pubkey()),
    };
    let prose = format!("see {reference}");
    assert!(
        app_ctx
            .registries
            .reference_parsers
            .resolve_exact(&prose, &resolve_ctx)
            .is_none()
    );
}

/// A cross-app open of a *board* reference mints the board-root route and makes
/// that board the active one — the switch is the whole job, so no card is selected
/// (behavioural, no lavapipe).
#[test]
fn open_note_route_for_a_board_note_returns_the_board_route() {
    use notedeck_headway::HeadwayRoute;

    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    seed_roadmap_board(&mut harness);
    assert!(
        harness.query_by_label(ROADMAP_CARD).is_none(),
        "the demo board is active to start with"
    );

    let token = {
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let mut app_ctx = state.notedeck.app_context();
        let board = own_board_note_id(app_ctx.ndb, &author, "roadmap");
        state
            .headway
            .open_note_route(&mut app_ctx, board)
            .expect("a board note mints a route")
    };
    let route = token
        .downcast_ref::<HeadwayRoute>()
        .expect("the token is a Headway route");
    assert!(
        matches!(route, HeadwayRoute::Board),
        "a board note routes to the board root"
    );
    assert_eq!(route.selected_card(), None, "no card is selected");

    // Draw the minted route: it's the roadmap board's grid, not the demo board's.
    harness.state_mut().nav_token = Some(token);
    wait_for_label(&mut harness, ROADMAP_CARD);
    assert!(
        harness.query_by_label("← Back").is_none(),
        "the board root shows the grid, not a detail"
    );
}

/// Deliverable 3 (behavioural, no lavapipe): the selected board survives a restart
/// keyed by COORDINATE. Switch to a second own board through the real switcher,
/// drop + rebuild `Headway` against the same ndb + account (a cold boot), and it
/// reopens on the saved coordinate — the kind-30623 preference round-trips —
/// instead of falling back to the default `headway` board.
#[test]
fn restart_reopens_saved_board_coordinate() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let account = test_keypair();

    // Seed a distinct second own board carrying a card only it has, so which board
    // is active after the restart is unambiguous from what renders.
    seed_roadmap_board(&mut harness);

    // Switch to the roadmap board through the real switcher menu.
    harness.get_by_label(SWITCHER_LABEL).click();
    // The entry appears once the roadmap board folds into the switcher list.
    wait_for_label(&mut harness, "Roadmap");
    harness.get_by_label("Roadmap").click();

    // The switch persists a kind-30623 preference. Wait until both the roadmap-only
    // card renders (active board is now roadmap) and the preference has committed,
    // so the restart below can't race an un-saved preference.
    wait_for_label(&mut harness, ROADMAP_CARD);
    wait_for_saved_slug(&mut harness, &account.pubkey, "roadmap");

    // Simulate a restart: rebuild `Headway` against the SAME ndb + account. A cold
    // boot doesn't know the selection until the first `update` reloads the pref.
    {
        let state = harness.state_mut();
        state.headway = Headway::new();
    }

    // It reopens on the coordinate-keyed selection — the roadmap-only card is back
    // with no manual switch — and did NOT fall back to the default demo board.
    wait_for_label(&mut harness, ROADMAP_CARD);
    assert!(
        harness.query_by_label("7 cards · 5 columns").is_none(),
        "restart fell back to the default board instead of the saved coordinate"
    );
}

/// A joined shared board whose sealed definition never arrives must not strand the
/// app. Join a co-member's board, deliver no definition for it, switch onto it
/// through the real switcher, and the board still draws its chrome: it says it's
/// loading, but the switcher comes with it, so switching back off works.
///
/// Regression for the full-pane "Loading shared board…" dead-end, which replaced
/// the whole view — switcher included — and so left no way off a board whose fold
/// stayed empty. Seeding a board into a channel the app can't resolve made Headway
/// unusable until the selection was edited out of band.
#[test]
fn unfolded_shared_board_keeps_the_switcher_reachable() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let account = test_keypair();
    let alice = fixed_keypair(0xa1);

    // Join alice's `ghost` board — a key-share and nothing else, so the shared fold
    // has no definition to resolve and stays empty for the rest of the test.
    {
        let state = harness.state_mut();
        let app_ctx = &mut state.notedeck.app_context();
        ingest_keyshare(
            app_ctx.ndb,
            &alice,
            &account.pubkey,
            0xa5,
            &event::board_address(&alice.pubkey, "ghost"),
        );
    }

    // Switch onto it through the real switcher. With no definition to title it, the
    // roster lists it (and the switcher button then names it) by slug.
    harness.get_by_label(SWITCHER_LABEL).click();
    wait_for_label(&mut harness, "ghost");
    harness.get_by_label("ghost").click();
    wait_for_label(&mut harness, "Loading shared board…");

    // The escape hatch: the switcher is still on screen, so the demo board is one
    // switch away — the whole point of not dead-ending on a full-pane message.
    harness.get_by_label("ghost  ▾").click();
    wait_for_label(&mut harness, "Headway");
    harness.get_by_label("Headway").click();
    wait_for_board(&mut harness);
}

/// Deleting a board through the switcher: "Delete board…" asks for confirmation
/// by name, the confirmed delete lands on another board, and the deleted one
/// leaves the switcher while its definition folds as a tombstone (so
/// `nd headway restore-board` can bring it back).
#[test]
fn switcher_deletes_the_active_board_and_lands_on_another() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let account = test_keypair();
    {
        let state = harness.state_mut();
        let app_ctx = &mut state.notedeck.app_context();
        store::seed_board(
            app_ctx.ndb,
            &account.pubkey,
            &account.secret_key.secret_bytes(),
            "scratch",
            "Scratch",
            &mut store::NoPublish,
        );
        wait_own_board(app_ctx.ndb, &account.pubkey, "scratch");
    }

    harness.get_by_label(SWITCHER_LABEL).click();
    wait_for_label(&mut harness, "Scratch");
    harness.get_by_label("Scratch").click();
    wait_for_label(&mut harness, "Scratch  ▾");

    harness.get_by_label("Scratch  ▾").click();
    wait_for_label(&mut harness, "Delete board…");
    harness.get_by_label("Delete board…").click();
    wait_for_label(&mut harness, "Delete \u{201c}Scratch\u{201d}?");
    harness.get_by_label("Delete").click();

    // Landed back on the demo board, which draws in full.
    wait_for_label(&mut harness, SWITCHER_LABEL);
    wait_for_board(&mut harness);

    // The definition is a tombstone, not gone: it still folds, marked deleted.
    {
        let state = harness.state_mut();
        let app_ctx = &mut state.notedeck.app_context();
        let ndb: &Ndb = app_ctx.ndb;
        let deadline = Instant::now() + SETTLE_TIMEOUT;
        while !wait_own_board(ndb, &account.pubkey, "scratch").deleted {
            assert!(Instant::now() < deadline, "the delete never folded");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    // And it's no longer a board to switch to. The demo board is now the only
    // one, so there's nothing to land on and no delete is offered either.
    harness.get_by_label(SWITCHER_LABEL).click();
    wait_for_label(&mut harness, "+ New board");
    assert!(harness.query_by_label("Scratch").is_none());
    assert!(harness.query_by_label("Delete board…").is_none());
}

/// Deliverable 2 (pixel snapshot, needs lavapipe): the switcher keeps two joined
/// boards that share a slug but differ in owner as two distinct entries (breakage
/// #3), and lists a board you own AND shared only once (coordinate dedup). Run via
/// `scripts/snapshot-test`; `sharefile` the PNG for review.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_switcher_same_slug_boards() {
    // TEMPORARY phase markers for headway:notedeck/man-eight-damp. This test is
    // the one the snapshot suite dies in with SIGILL on CI's x86_64 lavapipe,
    // established by serialising the suite (ebef5dcf4f06): 18 tests pass and
    // this one prints its name and never returns. It never reproduces locally
    // (100+ runs on aarch64 lavapipe), so the phase has to be read off CI.
    //
    // Unbuffered via eprintln! — libtest block-buffers stdout into cargo's pipe,
    // so a SIGILL loses whatever is still sitting in it, which is how the crash
    // stayed unattributed for so long. Remove once the phase is known.
    macro_rules! phase {
        ($p:expr) => {
            eprintln!("PHASE switcher: {}", $p)
        };
    }
    phase!("start");
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 800.0));
    phase!("harness built");
    let account = test_keypair();

    // Two co-members whose boards collide on the slug `notes` but not on owner.
    let alice = fixed_keypair(0xa1);
    let bob = fixed_keypair(0xb0);

    {
        let state = harness.state_mut();
        let app_ctx = &mut state.notedeck.app_context();
        let ndb: &Ndb = app_ctx.ndb;
        let secret = account.secret_key.secret_bytes();

        // An own board `roadmap` the account ALSO shares (self-share): it must
        // appear once, not twice, despite being both an own and a joined board.
        // Sealed from its first note, as every board is born: a self-share of
        // a plaintext board would name a channel its definition was never
        // sealed into, so it would never fold its title.
        assert!(store::create_shared_board(
            ndb,
            &account.pubkey,
            &secret,
            "roadmap",
            "Roadmap",
            &[0x30; 32],
            &mut store::NoPublish,
        ));
        phase!("own board seeded and self-shared");

        // Two joined boards, same slug `notes`, different owners → two entries.
        ingest_keyshare(
            ndb,
            &alice,
            &account.pubkey,
            0xa5,
            &event::board_address(&alice.pubkey, "notes"),
        );
        ingest_keyshare(
            ndb,
            &bob,
            &account.pubkey,
            0xb5,
            &event::board_address(&bob.pubkey, "notes"),
        );
        phase!("both joined boards ingested");
    }

    // Open the switcher and wait until every joined board has been picked up and
    // listed: the own+shared `roadmap` once, and both same-slug `notes` boards.
    phase!("switcher clicked");
    harness.get_by_label(SWITCHER_LABEL).click();
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        // `query_all_*` (unlike `get_all_*`) yields an empty iterator instead of
        // panicking while the shares are still being picked up.
        let both_notes = harness.query_all_by_label("notes").count() >= 2;
        if both_notes && harness.query_by_label("Roadmap").is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "switcher never listed both joined same-slug boards"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    phase!("boards listed");
    harness.run_steps(3);
    phase!("stepped, about to rasterise");
    harness.snapshot("headway_switcher_same_slug");
    phase!("done");
}

/// Call Headway's UI tool `name` with `args` the way chrome's keymap and
/// macros do, through [`App::call_ui_tool`].
fn call_ui_tool(
    harness: &mut Harness<'static, HeadwayTestState>,
    name: &str,
    args: serde_json::Value,
) -> notedeck::ToolOutcome {
    let state = harness.state_mut();
    let app_ctx = &mut state.notedeck.app_context();
    state.headway.call_ui_tool(app_ctx, name, &args)
}

/// Behavioural (no lavapipe): Headway's UI tools, called by name through
/// [`App::call_ui_tool`] as chrome calls them, drive the real board: a cursor
/// move lands the cursor, `headway_open_card` opens its detail and
/// `headway_back` leaves it. Each is available only where it acts, bad
/// arguments come back as an error rather than a queued call, and none is
/// lost in the tool registry to a data tool of the same name.
#[test]
fn ui_tools_drive_the_board_through_call_ui_tool() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 800.0));
    let headway = &harness.state().headway;
    let specs = headway.ui_tools();
    assert!(specs.iter().all(|s| s.kind() == notedeck::ToolKind::Ui));
    assert!(specs.iter().any(|s| s.name() == "headway_open_explainer"));

    // Registered as chrome registers them, data tools first, every UI tool
    // keeps an owner: none is dropped as a duplicate of a data tool's name.
    let mut registry = notedeck::ToolRegistry::default();
    for tool in headway.tools() {
        registry.register(tool);
    }
    for spec in specs {
        let name = spec.name();
        registry.register_ui(notedeck::UiToolEntry::new(spec, notedeck::AppId(0)));
        assert!(
            registry.ui_owner(name).is_some(),
            "UI tool {name} lost its name to a data tool"
        );
    }
    assert!(headway.ui_tool_available("headway_cursor_move"));
    assert!(!headway.ui_tool_available("headway_open_card"));
    assert!(!headway.ui_tool_available("headway_back"));

    let bad = call_ui_tool(
        &mut harness,
        "headway_cursor_move",
        serde_json::json!({ "to": "sideways" }),
    );
    assert!(matches!(bad, notedeck::ToolOutcome::Error(_)));

    let moved = call_ui_tool(
        &mut harness,
        "headway_cursor_move",
        serde_json::json!({ "to": "down" }),
    );
    assert!(matches!(
        moved,
        notedeck::ToolOutcome::Data(serde_json::Value::Null)
    ));
    harness.run_ok();
    assert!(harness.state().headway.cursor().is_some());
    assert!(
        harness
            .state()
            .headway
            .ui_tool_available("headway_open_card")
    );

    call_ui_tool(&mut harness, "headway_open_card", serde_json::Value::Null);
    wait_for_label(&mut harness, "← Back");
    assert!(harness.state().headway.ui_tool_available("headway_back"));
    assert!(
        !harness
            .state()
            .headway
            .ui_tool_available("headway_open_card")
    );

    call_ui_tool(&mut harness, "headway_back", serde_json::Value::Null);
    wait_for_absent(&mut harness, "← Back");
    wait_for_label(&mut harness, "7 cards · 5 columns");
}

// --- Screenshots pasted and dropped into the detail ---------------------------

/// The Blossom server the attachment tests' account lists in its kind 10063.
/// Nothing is ever sent there: the tests' uploader is a stub, and the
/// snapshot's screenshots are in the disk cache. `.invalid` never resolves,
/// so a miss fails fast instead of reaching the network, and the URL has no
/// port, which nostrdb's content parser would split off the link.
const BLOSSOM_TEST_SERVER: &str = "https://blossom.invalid";

/// The card the attachment tests open.
const ATTACH_CARD: &str = "Define nostr event model for boards";

/// A file dropped on the window in a test: its path and the bytes it reads as.
#[derive(Debug)]
struct TestDrop {
    path: std::path::PathBuf,
    bytes: Vec<u8>,
}

impl egui::DroppedFile for TestDrop {
    fn path(&self) -> &std::path::Path {
        &self.path
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        Ok(self.bytes.clone())
    }
}

/// One upload the stub uploader took: the promise's sender, held so the test
/// decides when (and whether) the server answers, and what it was sent.
struct StubUpload {
    sender: poll_promise::Sender<
        Result<notedeck::media::blossom::BlobDescriptor, notedeck::media::blossom::BlossomError>,
    >,
    server: String,
    sha256: String,
    size: u64,
}

/// The uploads the stub took, oldest first.
type StubUploads = std::rc::Rc<std::cell::RefCell<Vec<StubUpload>>>;

/// Swap the harness Headway's uploader for a stub that answers nothing until
/// the test sends it a descriptor ([`answer_upload`]).
fn stub_uploader(harness: &mut Harness<'static, HeadwayTestState>) -> StubUploads {
    let uploads = StubUploads::default();
    let taken = uploads.clone();
    harness
        .state_mut()
        .headway
        .set_blob_uploader(Box::new(move |_seckey, server, blob| {
            let (sender, promise) = poll_promise::Promise::new();
            taken.borrow_mut().push(StubUpload {
                sender,
                server: server.to_owned(),
                sha256: notedeck::media::blossom::sha256_hex(&blob.bytes),
                size: blob.bytes.len() as u64,
            });
            promise
        }));
    uploads
}

/// Answer the oldest pending stub upload the way a Blossom server would:
/// stored, at `<server>/<sha256>`. Returns that URL.
fn answer_upload(uploads: &StubUploads) -> String {
    let upload = uploads.borrow_mut().remove(0);
    let url = format!("{}/{}", upload.server, upload.sha256);
    upload
        .sender
        .send(Ok(notedeck::media::blossom::BlobDescriptor {
            url: url.clone(),
            sha256: upload.sha256,
            size: upload.size,
            mime_type: Some("application/octet-stream".to_owned()),
        }));
    url
}

/// Publish a kind-10063 Blossom server list for the harness account, naming
/// [`BLOSSOM_TEST_SERVER`], and wait until nostrdb answers it.
fn seed_blossom_list(harness: &mut Harness<'static, HeadwayTestState>) {
    let state = harness.state_mut();
    let pubkey = *state.account.pubkey.bytes();
    let secret = state.account.secret_key.secret_bytes();
    let ndb = state.notedeck.app_context().ndb.clone();
    store::ingest_signed(
        &ndb,
        NoteBuilder::new()
            .kind(notedeck::media::blossom::SERVER_LIST_KIND)
            .content("")
            .start_tag()
            .tag_str("server")
            .tag_str(BLOSSOM_TEST_SERVER),
        &store::Signer::new(&secret, None),
        &mut store::NoPublish,
    );
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        let txn = Transaction::new(&ndb).expect("txn");
        if notedeck::media::blossom::server_list(&ndb, &txn, &pubkey).is_some() {
            return;
        }
        assert!(Instant::now() < deadline, "the server list never landed");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// A small PNG, `w` by `h`, as a screenshot file's bytes.
fn png_bytes(w: u32, h: u32) -> Vec<u8> {
    let image = image::RgbaImage::from_fn(w, h, |x, y| {
        image::Rgba([(x * 255 / w) as u8, 140, (y * 255 / h) as u8, 255])
    });
    let mut bytes = Vec::new();
    image
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .expect("png");
    bytes
}

/// The comment composer's text, read off the accesskit tree.
fn composer_text(harness: &Harness<'static, HeadwayTestState>) -> String {
    harness
        .get_all_by_role(egui::accesskit::Role::MultilineTextInput)
        .last()
        .and_then(|node| node.accesskit_node().value())
        .unwrap_or_default()
}

/// Pump frames until `stub` has taken `count` uploads: the drop's file has
/// been read and sealed on the job pool.
fn wait_for_uploads(
    harness: &mut Harness<'static, HeadwayTestState>,
    stub: &StubUploads,
    count: usize,
) {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    while stub.borrow().len() < count {
        assert!(Instant::now() < deadline, "the upload never started");
        harness.run_ok();
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Behavioural (no lavapipe): a screenshot dropped on the detail, with the
/// description shown rendered, goes to the comment composer. Its chip spins
/// while the upload runs; once the server answers, the URL lands in the draft
/// on its own line and the chip goes; posting the comment carries the
/// encrypted attachment whose key opens what was uploaded.
#[test]
fn a_dropped_screenshot_uploads_into_the_comment() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 900.0));
    seed_blossom_list(&mut harness);
    let stub = stub_uploader(&mut harness);
    let card = harness_card_id(&mut harness, ATTACH_CARD);
    harness.get_by_label(ATTACH_CARD).click();
    wait_for_label(&mut harness, "← Back");

    // Some text first, so the URL has to go on a line of its own.
    harness
        .get_all_by_role(egui::accesskit::Role::MultilineTextInput)
        .last()
        .expect("the comment composer")
        .click();
    harness.run_steps(2);
    harness.event(egui::Event::Text("Broken here:".to_owned()));
    harness.run_steps(2);

    let plaintext = png_bytes(24, 12);
    harness
        .input_mut()
        .dropped_files
        .push(std::sync::Arc::new(TestDrop {
            path: "/tmp/broken-layout.png".into(),
            bytes: plaintext.clone(),
        }));
    wait_for_label(&mut harness, "Uploading broken-layout.png…");
    wait_for_uploads(&mut harness, &stub, 1);
    assert!(
        harness
            .query_by_label("Uploading broken-layout.png…")
            .is_some(),
        "the chip stays while the server hasn't answered"
    );

    let url = answer_upload(&stub);
    harness.run_steps(3);
    assert!(
        harness
            .query_by_label("Uploading broken-layout.png…")
            .is_none(),
        "the chip goes once the upload lands"
    );
    assert_eq!(composer_text(&harness), format!("Broken here:\n{url}"));

    harness.get_by_label("↑").click();
    wait_for_card_comments(&mut harness, card, 1);

    let state = harness.state_mut();
    let author = state.account.pubkey;
    let ndb = state.notedeck.app_context().ndb.clone();
    let txn = Transaction::new(&ndb).expect("txn");
    let boards = headway::event::fold_board(&ndb, &txn, &author)
        .expect("folded")
        .finalize();
    let view = headway::event::find_board(&boards, &author, store::BOARD_ID).expect("board");
    let comment = &view.card(card).expect("the card").comments[0];
    assert_eq!(comment.body, format!("Broken here:\n{url}"));
    let [attachment] = comment.attachments.as_slice() else {
        panic!("one attachment: {:?}", comment.attachments);
    };
    assert_eq!(attachment.url, url);
    assert_eq!(attachment.mime, "image/png");
    assert_eq!(
        attachment.dims,
        Some(headway::event::Dims {
            width: 24,
            height: 12
        })
    );
    // The key opens what went to the server: the ciphertext's hash is the
    // one the URL names, and the plaintext's is the dropped file's.
    assert_eq!(hex::encode(attachment.x), url.rsplit('/').next().unwrap());
    assert_eq!(
        attachment.ox.map(hex::encode),
        Some(notedeck::media::blossom::sha256_hex(&plaintext))
    );
}

/// Behavioural (no lavapipe): pasting a screenshot into the focused comment
/// composer, on an account with no kind-10063 server list, uploads nothing
/// and says what's missing under the composer.
#[test]
fn a_pasted_screenshot_without_a_server_list_says_so() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 900.0));
    let stub = stub_uploader(&mut harness);
    harness.get_by_label(ATTACH_CARD).click();
    wait_for_label(&mut harness, "← Back");
    harness
        .get_all_by_role(egui::accesskit::Role::MultilineTextInput)
        .last()
        .expect("the comment composer")
        .click();
    harness.run_steps(2);

    let image = egui::ColorImage::new([4, 4], vec![egui::Color32::RED; 16]);
    harness.event(egui::Event::PasteImage(std::sync::Arc::new(image)));
    wait_for_label(
        &mut harness,
        "Add a Blossom server (kind 10063) to attach images",
    );
    assert!(stub.borrow().is_empty(), "nothing was uploaded");
    assert!(
        harness.query_by_label_contains("Uploading").is_none(),
        "no chip for an upload that never started"
    );
}

/// Behavioural (no lavapipe): with the description editor open, a dropped
/// screenshot goes to the description as a markdown image on a paragraph of
/// its own, and leaving the editor commits it with the attachment beside the
/// card's text.
#[test]
fn a_dropped_screenshot_uploads_into_the_open_description() {
    let mut harness = behavioral_harness(egui::Vec2::new(1200.0, 900.0));
    seed_blossom_list(&mut harness);
    let stub = stub_uploader(&mut harness);
    let card = harness_card_id(&mut harness, ATTACH_CARD);
    harness.get_by_label(ATTACH_CARD).click();
    wait_for_label(&mut harness, "← Back");
    harness.get_by_label("✎").click();
    harness.run_steps(3);

    harness
        .input_mut()
        .dropped_files
        .push(std::sync::Arc::new(TestDrop {
            path: "/tmp/shot.png".into(),
            bytes: png_bytes(8, 8),
        }));
    wait_for_uploads(&mut harness, &stub, 1);
    let url = answer_upload(&stub);
    harness.run_steps(3);
    let editor = harness
        .get_all_by_role(egui::accesskit::Role::MultilineTextInput)
        .next()
        .and_then(|node| node.accesskit_node().value())
        .expect("the description editor");
    assert!(
        editor.ends_with(&format!("\n\n![image]({url})")),
        "the image is a paragraph of its own: {editor:?}"
    );

    press_board_keys(&mut harness, &[egui::Key::Escape]);
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        harness.run_ok();
        let state = harness.state_mut();
        let author = state.account.pubkey;
        let ndb = state.notedeck.app_context().ndb.clone();
        let txn = Transaction::new(&ndb).expect("txn");
        let boards = headway::event::fold_board(&ndb, &txn, &author)
            .expect("folded")
            .finalize();
        let view = headway::event::find_board(&boards, &author, store::BOARD_ID).expect("board");
        let c = view.card(card).expect("the card");
        if c.description.contains(&url) {
            let urls: Vec<&str> = c
                .description_attachments
                .iter()
                .map(|a| a.url.as_str())
                .collect();
            assert_eq!(urls, [url.as_str()]);
            break;
        }
        assert!(Instant::now() < deadline, "the description never committed");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Seed the [`ATTACH_CARD`]'s description and one comment with a screenshot
/// each, as the detail's paste would have written them: an encrypted imeta
/// attachment, and a markdown image (description) or bare URL (comment)
/// pointing at it. The plaintexts go straight into the host's disk cache
/// under their URLs, so nothing is fetched.
fn seed_attachment_card(harness: &mut Harness<'static, HeadwayTestState>) -> NoteId {
    let card = harness_card_id(harness, ATTACH_CARD);
    let state = harness.state_mut();
    state.tick_host = true;
    let author = state.account.pubkey;
    let secret = state.account.secret_key.secret_bytes();
    let app_ctx = state.notedeck.app_context();
    let ndb = app_ctx.ndb.clone();

    let screenshot = |size: [usize; 2], tint: u8| {
        let [w, h] = size;
        let pixels = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                egui::Color32::from_rgb((x * 255 / w) as u8, tint, (y * 255 / h) as u8)
            })
            .collect();
        let image = egui::ColorImage::new(size, pixels);
        let blob =
            notedeck::media::encrypted::encrypt(&png_bytes(w as u32, h as u32)).expect("encrypt");
        let url = format!("{BLOSSOM_TEST_SERVER}/{}", hex::encode(blob.x));
        notedeck::MediaCache::write(&app_ctx.img_cache.static_imgs.cache_dir, &url, image)
            .expect("the screenshot goes in the disk cache");
        headway::event::Attachment {
            url,
            mime: "image/png".to_owned(),
            dims: Some(headway::event::Dims {
                width: w as u32,
                height: h as u32,
            }),
            x: blob.x,
            ox: Some(blob.ox),
            key: blob.key,
            nonce: match blob.nonce {
                notedeck::media::encrypted::BlobNonce::Gcm96(n) => {
                    headway::event::AttachmentNonce::Gcm96(n)
                }
                notedeck::media::encrypted::BlobNonce::Gcm128(n) => {
                    headway::event::AttachmentNonce::Gcm128(n)
                }
            },
        }
    };
    let desc_shot = screenshot([240, 90], 140);
    let comment_shot = screenshot([200, 80], 60);
    drop(app_ctx);

    let description = format!(
        "The column header overlaps the first card:\n\n![image]({})\n\nSeen on a narrow pane.",
        desc_shot.url
    );
    apply_demo_action(
        harness,
        store::BoardAction::EditDescription {
            card,
            description,
            attachments: vec![desc_shot],
        },
    );
    let txn = Transaction::new(&ndb).expect("txn");
    let boards = headway::event::fold_board(&ndb, &txn, &author)
        .expect("folded")
        .finalize();
    let issue_author = headway::event::find_board(&boards, &author, store::BOARD_ID)
        .and_then(|view| view.card(card))
        .expect("the card")
        .author;
    // One read transaction per thread: the waits below open their own.
    drop(txn);
    let body = format!("Still there after the fix:\n{}", comment_shot.url);
    store::ingest_signed(
        &ndb,
        event::build_comment(
            &card,
            &Pubkey::new(issue_author),
            None,
            &body,
            &[comment_shot],
        )
        // On the frozen clock, so the note renderer's relative time holds.
        .created_at(SEED_AT),
        &store::Signer::new(&secret, None),
        &mut store::NoPublish,
    );
    wait_for_card_comments(harness, card, 1);
    card
}

/// Snapshot: a card whose description and comment each carry an encrypted
/// screenshot, drawn inline: the description's as a markdown image between its
/// paragraphs, the comment's as the note renderer's media, sharp (trusted)
/// rather than blurred.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_headway_detail_attachment() {
    // Tall enough for the comment's screenshot under the activity rows.
    let mut harness = headway_harness(egui::Vec2::new(1200.0, 1200.0));
    seed_attachment_card(&mut harness);
    harness.get_by_label(ATTACH_CARD).click();
    wait_for_label(&mut harness, "Seen on a narrow pane.");
    wait_for_image(&mut harness, "image");
    wait_for_images(&mut harness, 2);
    harness.run_steps(3);
    harness.snapshot("headway_detail_attachment");
}
