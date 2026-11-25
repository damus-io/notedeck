use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use notedeck::{App, Notedeck};
use notedeck_columns::Damus;

/// State bundle for harness tests that need both Notedeck context and a Damus app.
/// Separate fields enable split borrows: `app_context()` borrows `&mut notedeck`
/// while `render()` borrows `&mut damus` — no conflict.
struct TestState {
    notedeck: Notedeck,
    damus: Damus,
    // hold tmpdir so it doesn't get cleaned up while tests run
    _tmpdir: tempfile::TempDir,
    // egui defers set_fonts — definitions aren't available until the next
    // ctx.run(). We set up fonts on the first frame and skip rendering;
    // subsequent frames have fonts loaded and render normally.
    fonts_installed: bool,
}

/// Create a Notedeck + Damus pair initialized in a fresh tmpdir.
/// Note: fonts/theme setup is NOT done here — the harness creates its own
/// egui::Context, so setup() must be called inside the harness closure
/// (which runs during construction). See `render_damus_frame`.
fn make_test_state(egui_ctx: &egui::Context) -> TestState {
    let tmpdir = tempfile::TempDir::new().unwrap();
    let args: Vec<String> = vec![
        "notedeck-test".into(), // argv[0]: consumed by init as program name
        "--testrunner".into(),
    ];
    let mut notedeck = Notedeck::init(egui_ctx, tmpdir.path(), &args);
    let mut app_ctx = notedeck.app_context();
    let damus = Damus::new(&mut app_ctx, &args);
    app_ctx.remote.flush();
    drop(app_ctx);
    TestState {
        notedeck,
        damus,
        _tmpdir: tmpdir,
        fonts_installed: false,
    }
}

/// Render one frame of Damus inside a CentralPanel.
///
/// On the first call, installs notedeck fonts/theme on the harness's egui
/// context and skips rendering — `set_fonts` is deferred in egui, so fonts
/// aren't usable until the next `ctx.run()`. The harness's `run_ok()` loop
/// (called during construction) will invoke this again with fonts loaded.
fn render_damus_frame(ui: &mut egui::Ui, state: &mut TestState) {
    notedeck::test_harness::full_window(ui, |ui| {
        let ctx = &ui.ctx().clone();
        if !state.fonts_installed {
            state.notedeck.setup(ctx);
            state.fonts_installed = true;
            return;
        }
        let mut app_ctx = state.notedeck.app_context();
        egui::CentralPanel::default().show(ui, |ui| {
            state.damus.render(&mut app_ctx, ui);
        });
        app_ctx.remote.flush();
    });
}

#[tokio::test]
async fn test_damus_renders() {
    let ctx = egui::Context::default();
    let state = make_test_state(&ctx);

    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(800.0, 600.0))
        .build_ui_state(render_damus_frame, state);

    harness.run();
}

#[tokio::test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
async fn snapshot_damus_columns() {
    let ctx = egui::Context::default();
    let state = make_test_state(&ctx);

    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(800.0, 600.0))
        .renderer(notedeck::software_renderer())
        .build_ui_state(render_damus_frame, state);

    harness.run();

    harness.snapshot("damus_columns");
}

// ---------------------------------------------------------------------------
// Viewport size regression snapshots
// ---------------------------------------------------------------------------

fn snapshot_at_size(width: f32, height: f32, name: &str) {
    let ctx = egui::Context::default();
    let state = make_test_state(&ctx);

    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(width, height))
        .renderer(notedeck::software_renderer())
        .build_ui_state(render_damus_frame, state);

    harness.run();
    harness.snapshot(name);
}

#[tokio::test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
async fn snapshot_mobile() {
    snapshot_at_size(375.0, 667.0, "damus_mobile");
}

#[tokio::test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
async fn snapshot_tablet() {
    snapshot_at_size(1024.0, 768.0, "damus_tablet");
}

#[tokio::test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
async fn snapshot_desktop_wide() {
    snapshot_at_size(1400.0, 900.0, "damus_desktop_wide");
}

// ---------------------------------------------------------------------------
// Light mode snapshot
// ---------------------------------------------------------------------------

/// Same as render_damus_frame but switches to light theme after font setup.
fn render_damus_frame_light(ui: &mut egui::Ui, state: &mut TestState) {
    notedeck::test_harness::full_window(ui, |ui| {
        let ctx = &ui.ctx().clone();
        if !state.fonts_installed {
            state.notedeck.setup(ctx);
            ctx.options_mut(|o| o.theme_preference = egui::ThemePreference::Light);
            state.fonts_installed = true;
            return;
        }
        let mut app_ctx = state.notedeck.app_context();
        egui::CentralPanel::default().show(ui, |ui| {
            state.damus.render(&mut app_ctx, ui);
        });
        app_ctx.remote.flush();
    });
}

#[tokio::test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
async fn snapshot_light_mode() {
    let ctx = egui::Context::default();
    let state = make_test_state(&ctx);

    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(800.0, 600.0))
        .renderer(notedeck::software_renderer())
        .build_ui_state(render_damus_frame_light, state);

    harness.run();
    harness.snapshot("damus_light_mode");
}

// ---------------------------------------------------------------------------
// Welcome → Login navigation regression test
// ---------------------------------------------------------------------------

/// Like render_damus_frame but also calls update() so that the Welcome
/// route gets pushed during initialization. Disables animations for
/// deterministic snapshots.
fn render_damus_frame_with_update(ui: &mut egui::Ui, state: &mut TestState) {
    notedeck::test_harness::full_window(ui, |ui| {
        let ctx = &ui.ctx().clone();
        if !state.fonts_installed {
            state.notedeck.setup(ctx);
            ctx.global_style_mut(|s| s.animation_time = 0.0);
            state.fonts_installed = true;
            return;
        }
        let mut app_ctx = state.notedeck.app_context();
        app_ctx.settings.get_settings_mut().animate_nav_transitions = false;
        state.damus.update(&mut app_ctx);
        egui::CentralPanel::default().show(ui, |ui| {
            state.damus.render(&mut app_ctx, ui);
        });
        app_ctx.remote.flush();
    });
}

/// Regression test: clicking "I have a Nostr key" on the welcome screen must
/// navigate to the AddAccount (login) view and stay there — not bounce back
/// to Welcome. Snapshot verifies the login screen is visible after the click.
#[tokio::test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
async fn snapshot_welcome_login_navigation() {
    let ctx = egui::Context::default();
    let state = make_test_state(&ctx);

    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(800.0, 600.0))
        .renderer(notedeck::software_renderer())
        .build_ui_state(render_damus_frame_with_update, state);

    // The welcome screen should be showing
    assert!(
        harness.query_by_label("I have a Nostr key").is_some(),
        "Welcome screen should be visible before click"
    );

    // Click "I have a Nostr key"
    harness.get_by_label("I have a Nostr key").click_accesskit();
    harness.run();

    // After clicking, we should be on the login screen, not back on Welcome
    assert!(
        harness.query_by_label("I have a Nostr key").is_none(),
        "Welcome screen should no longer be visible after clicking login"
    );

    // Snapshot should show the login/AddAccount screen, not the Welcome screen
    harness.snapshot("welcome_login_navigation");
}

// ---------------------------------------------------------------------------
// Auto-update sidebar snapshot
// ---------------------------------------------------------------------------

/// State for tick()-based tests — Chrome is set on Notedeck via set_app,
/// so tick() handles all rendering through the real code path.
#[cfg(all(feature = "auto-update", feature = "snapshot-testing"))]
struct TickTestState {
    notedeck: Notedeck,
    _tmpdir: tempfile::TempDir,
    fonts_installed: bool,
}

/// Render via Notedeck::tick(), which runs the full app loop
/// including the Chrome sidebar with update item.
#[cfg(all(feature = "auto-update", feature = "snapshot-testing"))]
fn render_notedeck_tick(ui: &mut egui::Ui, state: &mut TickTestState) {
    notedeck::test_harness::full_window(ui, |ui| {
        let ctx = &ui.ctx().clone();
        if !state.fonts_installed {
            state.notedeck.setup(ctx);
            ctx.global_style_mut(|s| s.animation_time = 0.0);
            state.fonts_installed = true;
            return;
        }
        state.notedeck.tick(ui);
    });
}

#[cfg(all(feature = "auto-update", feature = "snapshot-testing"))]
#[tokio::test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
async fn snapshot_update_bar() {
    snapshot_update_item(UpdateItemState::Ready, "update_bar").await;
}

/// The muted "Update can't install" item that replaces the update button when
/// the staged update can't install over this copy.
#[cfg(all(feature = "auto-update", feature = "snapshot-testing"))]
#[tokio::test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
async fn snapshot_update_install_problem() {
    snapshot_update_item(UpdateItemState::InstallProblem, "update_install_problem").await;
}

/// Which update item [`snapshot_update_item`] forces the updater to show.
#[cfg(all(feature = "auto-update", feature = "snapshot-testing"))]
enum UpdateItemState {
    Ready,
    InstallProblem,
}

/// Render the chrome with its drawer open and the updater forced into
/// `state`, then snapshot it as `name`.
#[cfg(all(feature = "auto-update", feature = "snapshot-testing"))]
async fn snapshot_update_item(state: UpdateItemState, name: &str) {
    use notedeck::updater::nostr::test_helpers;
    use notedeck_chrome::Chrome;

    let ctx = egui::Context::default();
    let tmpdir = tempfile::TempDir::new().unwrap();
    let args: Vec<String> = vec!["notedeck-test".into(), "--testrunner".into()];
    let mut notedeck = Notedeck::init(&ctx, tmpdir.path(), &args);

    // Create Chrome with updater, pointing at our test signing key
    let mut chrome = {
        let mut app_ctx = notedeck.app_context();
        let chrome = Chrome::new_test(&mut app_ctx, &args);
        app_ctx.remote.flush();
        chrome
    };

    {
        let app_ctx = &mut notedeck.app_context();
        chrome.set_release_pubkey(app_ctx.ndb, test_helpers::TEST_PUBKEY);
    }

    // Ingest properly signed NIP-82 events (kind 3063 asset + kind 30063 release)
    let test_helpers::SignedAssetEvent {
        event: asset_ev,
        id: asset_id,
    } = test_helpers::build_signed_asset_event(
        &test_helpers::TEST_SECRET_KEY,
        "99.0.0",
        notedeck::updater::nostr::target_platform_tag(),
        notedeck::updater::nostr::target_asset_name(),
        "https://example.com/download/notedeck.tar.gz",
        "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
    );
    let release_ev = test_helpers::build_signed_release_event(
        &test_helpers::TEST_SECRET_KEY,
        "99.0.0",
        "main",
        &[asset_id],
    );
    {
        let app_ctx = notedeck.app_context();
        app_ctx
            .ndb
            .process_event_with(&asset_ev, nostrdb::IngestMetadata::new())
            .unwrap();
        app_ctx
            .ndb
            .process_event_with(&release_ev, nostrdb::IngestMetadata::new())
            .unwrap();
    }

    // Force the updater's state (the event was ingested and would be
    // discovered by tick(), but the download would fail in tests since the
    // URL is fake, so we skip straight to the state under test)
    match state {
        UpdateItemState::Ready => chrome.force_update_ready("99.0.0".to_string()),
        UpdateItemState::InstallProblem => chrome.force_update_install_problem(
            "Can't install updates: '/Applications' isn't writable".to_string(),
        ),
    }

    // Open the drawer so the update item is visible in the snapshot
    chrome.toggle();

    notedeck.set_app(chrome);

    let tick_state = TickTestState {
        notedeck,
        _tmpdir: tmpdir,
        fonts_installed: false,
    };

    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(800.0, 600.0))
        .renderer(notedeck::software_renderer())
        .build_ui_state(render_notedeck_tick, tick_state);

    harness.snapshot(name);
}

// ---------------------------------------------------------------------------
// Global-nav header controls snapshot
// ---------------------------------------------------------------------------

/// A do-nothing app used only to populate extra chrome tabs so the global-nav
/// header has more than one entry to switch between in the snapshot.
#[cfg(all(feature = "auto-update", feature = "snapshot-testing"))]
struct DummyApp;

#[cfg(all(feature = "auto-update", feature = "snapshot-testing"))]
impl notedeck::App for DummyApp {
    fn render(
        &mut self,
        _ctx: &mut notedeck::AppContext,
        ui: &mut egui::Ui,
    ) -> notedeck::AppResponse {
        ui.label("dummy app");
        notedeck::AppResponse::none()
    }
}

/// Snapshot the global-nav header: the history clock dropdown and the
/// back/forward chevrons in the chrome tab strip. Two other apps have been
/// switched to, but since 79fab1324e70 an app switch is not a nav entry (see
/// `chrome/nav.rs`), so both chevrons are greyed: the enabled back state has
/// no snapshot here.
#[cfg(all(feature = "auto-update", feature = "snapshot-testing"))]
#[tokio::test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
async fn snapshot_global_nav_header() {
    use notedeck_chrome::{Chrome, NotedeckApp};

    let ctx = egui::Context::default();
    let tmpdir = tempfile::TempDir::new().unwrap();
    let args: Vec<String> = vec!["notedeck-test".into(), "--testrunner".into()];
    let mut notedeck = Notedeck::init(&ctx, tmpdir.path(), &args);

    let mut chrome = {
        let mut app_ctx = notedeck.app_context();
        Chrome::new_test(&mut app_ctx, &args)
    };

    // Two extra tabs so switching between apps builds real global history.
    chrome.add_app(NotedeckApp::Other("Notebook".into(), Box::new(DummyApp)));
    chrome.add_app(NotedeckApp::Other("Headway".into(), Box::new(DummyApp)));

    // Visit app 1 then app 2. Each lands on its own empty stack, so there is
    // nothing to go back to.
    chrome.set_active(1);
    chrome.set_active(2);

    notedeck.set_app(chrome);

    let state = TickTestState {
        notedeck,
        _tmpdir: tmpdir,
        fonts_installed: false,
    };

    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(800.0, 600.0))
        .renderer(notedeck::software_renderer())
        .build_ui_state(render_notedeck_tick_no_anim, state);

    // Settle without run()'s fixed max_steps: chrome self-schedules repaint
    // bursts that trip run()'s step budget (kittest-run-repaint-burst-flake).
    let _ = harness.run_ok();

    harness.snapshot("global_nav_header");
}

/// Like [`render_notedeck_tick`] but pins animations off so the tab strip and
/// nav transitions render deterministically for the snapshot.
#[cfg(all(feature = "auto-update", feature = "snapshot-testing"))]
fn render_notedeck_tick_no_anim(ui: &mut egui::Ui, state: &mut TickTestState) {
    notedeck::test_harness::full_window(ui, |ui| {
        let ctx = &ui.ctx().clone();
        if !state.fonts_installed {
            state.notedeck.setup(ctx);
            ctx.global_style_mut(|s| s.animation_time = 0.0);
            {
                let app_ctx = state.notedeck.app_context();
                // Completing welcome is what gates the desktop tab strip / header.
                app_ctx.settings.complete_welcome();
                app_ctx.settings.get_settings_mut().animate_nav_transitions = false;
            }
            state.fonts_installed = true;
            return;
        }
        state.notedeck.tick(ui);
    });
}

#[cfg(all(feature = "auto-update", feature = "snapshot-testing"))]
#[tokio::test]
/// A pointer click on Add account must not also activate the column's Back button.
async fn mobile_chrome_add_account_stays_open() {
    use notedeck_chrome::Chrome;

    let ctx = egui::Context::default();
    let tmpdir = tempfile::TempDir::new().unwrap();
    let args: Vec<String> = vec!["notedeck-test".into(), "--testrunner".into()];
    let mut notedeck = Notedeck::init(&ctx, tmpdir.path(), &args);
    let mut chrome = {
        let mut app_ctx = notedeck.app_context();
        app_ctx.settings.complete_welcome();
        app_ctx.settings.get_settings_mut().animate_nav_transitions = false;
        Chrome::new_test(&mut app_ctx, &args)
    };
    chrome.toggle();
    notedeck.set_app(chrome);

    let state = TickTestState {
        notedeck,
        _tmpdir: tmpdir,
        fonts_installed: false,
    };
    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(375.0, 667.0))
        .with_max_steps(100)
        .build_ui_state(render_notedeck_tick_no_anim, state);

    let _ = harness.run_ok();
    harness.get_by_label("Accounts").click();
    let _ = harness.run_ok();
    harness.get_by_label("Add account").click();
    let _ = harness.run_ok();

    assert!(harness.query_by_label("Login").is_some());
    let _ = harness.run_ok();
    assert!(
        harness.query_by_label("Login").is_some(),
        "the Add account route must not be popped on the following frame"
    );
}

// ---------------------------------------------------------------------------
// Colour emoji
// ---------------------------------------------------------------------------

/// The body of the seeded note [`snapshot_colour_emoji_note_body`] renders.
///
/// Emoji from several blocks, a flag (a regional-indicator pair) and a
/// variation-selector heart, between plain words so the snapshot also shows
/// how colour glyphs sit on the text baseline.
///
/// The heart renders monochrome, from DejaVuSans: epaint picks a font per
/// character and ignores the U+FE0F emoji-presentation selector, and DejaVuSans
/// comes before the emoji font (so text-style symbols like ✓ stay text). If it
/// turns red, upstream started honouring the selector.
const EMOJI_NOTE: &str = "colour emoji 🎉🔥👍 😀 ❤️ 🇨🇦 in a note";

/// A Columns note whose body is colour emoji, drawn from the bundled Noto
/// COLRv1 font.
///
/// A real device (account, contact list, seeded note) so it is the timeline's
/// own note renderer, not a stand-in. The snapshot is cropped to the note body:
/// the header's relative time ("3s") is measured from the wall clock, which no
/// Columns test can pin, so a whole-frame image would never be the same twice.
#[test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
fn snapshot_colour_emoji_note_body() {
    use nostrdb::{NoteBuildOptions, NoteBuilder};
    use nostrdb_net::FullKeypair;
    use notedeck_testing::{
        device::{build_device_in_tmpdir_with_builder, device_harness_builder},
        fixtures::seed_local_notes_in_data_dir,
        stepping::wait_for_device_condition,
    };
    use std::time::Duration;

    let alice = FullKeypair::generate();
    let bob = FullKeypair::generate();
    let json = |note: nostrdb::Note<'_>| note.json().expect("note json");

    // Alice follows bob, so her contacts column shows bob's note. Seeded on
    // disk before boot: the device connects to no relay.
    let contacts = NoteBuilder::new()
        .kind(3)
        .content("")
        .options(NoteBuildOptions::default())
        .start_tag()
        .tag_str("p")
        .tag_str(&bob.pubkey.hex())
        .sign(&alice.secret_key.secret_bytes())
        .build()
        .expect("contact list");
    let note = NoteBuilder::new()
        .kind(1)
        .content(EMOJI_NOTE)
        .sign(&bob.secret_key.secret_bytes())
        .build()
        .expect("emoji note");
    let tmpdir = tempfile::TempDir::new().unwrap();
    seed_local_notes_in_data_dir(tmpdir.path(), &[json(contacts), json(note)], &[1, 3]);

    let builder = device_harness_builder()
        .with_size(egui::Vec2::new(500.0, 400.0))
        .renderer(notedeck::software_renderer());
    let mut device = build_device_in_tmpdir_with_builder(
        builder,
        &[],
        &alice,
        tmpdir,
        Box::new(|notedeck, _ctx| {
            let args = vec!["--column".to_string(), "contacts".to_string()];
            let mut app_ctx = notedeck.app_context();
            app_ctx.settings.complete_welcome();
            let damus = Damus::new(&mut app_ctx, &args);
            drop(app_ctx);
            notedeck.set_app(damus);
        }),
    );

    let body = wait_for_device_condition(
        &mut device,
        Duration::from_secs(30),
        "the contacts timeline to render the emoji note",
        |device| {
            device
                .query_all_by_label(EMOJI_NOTE)
                .map(|node| node.rect())
                .next()
                .ok_or_else(|| "emoji note not rendered yet".to_owned())
        },
    );

    let frame = device.render().expect("render");
    let ppp = device.ctx.pixels_per_point();
    // Vertical margin only: to the left sits the author's avatar.
    let body = body.expand2(egui::vec2(0.0, 3.0)) * ppp;
    let cropped = image::imageops::crop_imm(
        &frame,
        body.min.x.max(0.0) as u32,
        body.min.y.max(0.0) as u32,
        body.width() as u32,
        body.height() as u32,
    )
    .to_image();
    egui_kittest::image_snapshot(&cropped, "colour_emoji_note_body");
}

/// A chrome the test keeps hold of, driven through the host's own frame
/// ([`notedeck_chrome::testing::chrome_frame`]), so a test can read the
/// chrome's state between frames.
struct TabStripState {
    notedeck: Notedeck,
    chrome: notedeck_chrome::Chrome,
    _tmpdir: tempfile::TempDir,
    fonts_installed: bool,
}

/// An app that draws nothing but a line, standing in for a real app's tab.
struct StandInApp;

impl App for StandInApp {
    fn render(
        &mut self,
        _ctx: &mut notedeck::AppContext,
        ui: &mut egui::Ui,
    ) -> notedeck::AppResponse {
        ui.label("stand-in app");
        notedeck::AppResponse::none()
    }
}

/// The stand-in tabs' names, in slot order.
const TABS: [&str; 3] = ["Alpha", "Beta", "Gamma"];

/// The inactive tab the tests hover and close.
const HOVERED: usize = 1;

/// The active tab.
const ACTIVE: usize = 2;

/// A chrome with [`TABS`] open on [`ACTIVE`], past the welcome screen so the
/// desktop tab strip shows.
fn three_tab_state() -> TabStripState {
    let ctx = egui::Context::default();
    let tmpdir = tempfile::TempDir::new().unwrap();
    let args: Vec<String> = vec!["notedeck-test".into(), "--testrunner".into()];
    let mut notedeck = Notedeck::init(&ctx, tmpdir.path(), &args);
    {
        let app_ctx = notedeck.app_context();
        app_ctx.settings.complete_welcome();
        app_ctx.settings.get_settings_mut().animate_nav_transitions = false;
    }
    let apps =
        TABS.map(|name| notedeck_chrome::NotedeckApp::Other(name.into(), Box::new(StandInApp)));
    let mut chrome = notedeck_chrome::Chrome::new_headless_with_apps(&mut notedeck, apps);
    for slot in 0..TABS.len() {
        chrome.set_active(slot as i32);
    }
    chrome.set_active(ACTIVE as i32);
    TabStripState {
        notedeck,
        chrome,
        _tmpdir: tmpdir,
        fonts_installed: false,
    }
}

/// One chrome frame of a [`TabStripState`]; the first only installs fonts
/// and pins animations off, since fonts apply on the pass after they're set.
fn tab_strip_frame(ui: &mut egui::Ui, state: &mut TabStripState) {
    notedeck::test_harness::full_window(ui, |ui| {
        if !state.fonts_installed {
            let ctx = ui.ctx().clone();
            state.notedeck.setup(&ctx);
            ctx.global_style_mut(|s| s.animation_time = 0.0);
            state.fonts_installed = true;
            return;
        }
        notedeck_chrome::testing::chrome_frame(&mut state.notedeck, &mut state.chrome, ui);
    });
}

/// Where the tab strip's label `name` is drawn. The strip runs along the top
/// of the window, which tells its label apart from any other of that name.
fn tab_label_rect(harness: &Harness<'_, TabStripState>, name: &str) -> egui::Rect {
    harness
        .query_all_by_label(name)
        .map(|node| node.rect())
        .find(|rect| rect.center().y < 40.0)
        .unwrap_or_else(|| panic!("no tab labelled {name} in the tab strip"))
}

/// The x of the tab whose label is at `label`: the first x to its right.
fn tab_close_rect(harness: &Harness<'_, TabStripState>, label: egui::Rect) -> egui::Rect {
    harness
        .query_all_by_label("Close tab")
        .map(|node| node.rect())
        .filter(|rect| rect.center().x > label.center().x)
        .min_by(|a, b| a.center().x.total_cmp(&b.center().x))
        .expect("the hovered tab shows an x")
}

/// Hover the inactive [`HOVERED`] tab so its x shows, and leave the pointer
/// there. Returns where its label is.
fn hover_inactive_tab(harness: &mut Harness<'_, TabStripState>) -> egui::Rect {
    let _ = harness.run_ok();
    let label = tab_label_rect(harness, TABS[HOVERED]);
    harness.hover_at(label.center());
    let _ = harness.run_ok();
    label
}

/// Clicking the x on an inactive tab closes that tab and leaves the active
/// app alone: the x takes the click, and the tab under it doesn't also get
/// selected.
#[tokio::test]
async fn clicking_a_tabs_x_closes_it_without_selecting_it() {
    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(800.0, 600.0))
        .build_ui_state(tab_strip_frame, three_tab_state());

    let label = hover_inactive_tab(&mut harness);
    let x = tab_close_rect(&harness, label);
    harness.hover_at(x.center());
    let _ = harness.run_ok();
    harness
        .query_all_by_label("Close tab")
        .find(|node| node.rect() == x)
        .expect("the x stays while the pointer is on it")
        .click();
    let _ = harness.run_ok();

    let chrome = &harness.state().chrome;
    assert!(!chrome.is_opened(HOVERED), "the hovered tab closed");
    assert_eq!(chrome.active_app(), ACTIVE, "the active app didn't change");
    assert!(chrome.is_opened(0) && chrome.is_opened(ACTIVE));
}

/// The tab strip with the pointer on the inactive [`HOVERED`] tab: its x
/// shows on hover, beside the [`ACTIVE`] tab's own x.
#[cfg(all(feature = "auto-update", feature = "snapshot-testing"))]
#[tokio::test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
async fn snapshot_tab_strip_close_on_hover() {
    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(800.0, 600.0))
        .renderer(notedeck::software_renderer())
        .build_ui_state(tab_strip_frame, three_tab_state());

    hover_inactive_tab(&mut harness);
    harness.snapshot("tab_strip_close_on_hover");
}

/// The tab strip with the pointer on the inactive [`HOVERED`] tab's x
/// itself: the x's hover backdrop and its "Close tab" tooltip.
#[cfg(all(feature = "auto-update", feature = "snapshot-testing"))]
#[tokio::test]
#[ignore] // requires lavapipe — run via scripts/snapshot-test
async fn snapshot_tab_strip_close_x_hovered() {
    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(800.0, 600.0))
        .renderer(notedeck::software_renderer())
        .build_ui_state(tab_strip_frame, three_tab_state());

    let label = hover_inactive_tab(&mut harness);
    let x = tab_close_rect(&harness, label);
    harness.hover_at(x.center());
    let _ = harness.run_ok();
    harness.snapshot("tab_strip_close_x_hovered");
}
