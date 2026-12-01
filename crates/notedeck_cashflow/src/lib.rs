//! Cashflow — a personal finance dashboard for Notedeck.
//!
//! The ledger itself lives outside the UI: `crates/ledgerdb` is the journal
//! engine and `crates/cashflow` the importers, rules and nostr vault. This crate
//! only draws them.
//!
//! It is laid out to host more than one app's worth of views. [`View`] is the
//! router: one variant per screen, and one module under [`views`] per variant.
//! Each view draws from a [`views::ViewCx`], the one struct every view takes,
//! so a later card that hands views the ledger adds a field there rather than
//! changing eight signatures. The colors every view uses come from the
//! [`ui::palette::Palette`] held in [`CashflowApp`] (never a global), which is
//! the seam a second theme plugs into.
//!
//! The app reports on the [`cashflow::Books`] handed to it with
//! [`CashflowApp::set_books`], over the one [`Period`] every view shares,
//! with accounts put in projects by [`CashflowApp::set_projects`]. The
//! Projects view also shows how the work on each project's Headway boards
//! is moving ([`boards`]).
//! In the chrome they come from a [`journal::JournalSource`]
//! ([`CashflowApp::from_env`]), which loads `$CASHFLOW_DIR`'s journal off the
//! UI thread and hands the app new books whenever a segment arrives or an
//! edit lands; until the first load, or while the journal is empty or
//! unreadable, the shell draws that state in place of every view. It loads
//! the layers [`CashflowApp::layers`] leaves on, and tells the app what the
//! journal is missing with [`CashflowApp::set_missing_segments`]. A
//! [`boards::BoardSource`] beside it folds the boards the vault links to
//! projects.
//!
//! Books always come with their [`Triage`], what the Transactions view's
//! inbox burns down. A view never writes to the vault itself: it queues a
//! [`triage::Action`], and [`CashflowApp`] makes the write in `render`,
//! where it has the host's nostrdb and account. The write lands in the
//! vault, the journal source sees the edits move and re-derives, and the
//! new triage arrives a few frames later.
//!
//! Goals are Headway cards. An app that loads its own books finds them
//! with a [`goal_source::GoalSource`] on the boards `config.toml` names;
//! one handed its books is handed its goals too, with
//! [`CashflowApp::set_goals`]. A view that links to a goal's card asks for
//! it to be opened, and `render` raises the open for the host to route.
//! The app that finds its own goals also reports their progress on their
//! cards, as the account, with a [`goal_writer::GoalWriter`]: a comment
//! when a goal's status changes, and the move to done once it is achieved.
//!
//! A transaction's detail opens over whichever view linked to it, as a
//! [`CashflowRoute::Txn`] on the chrome's nav stack ([`route`]), so the
//! chrome's back returns to where it was opened from. `render_nav` seeds the
//! open detail from the stack's top; after the frame, `render` pushes a
//! detail a row opened, steps back for the detail's own back, and drops
//! every detail entry when a view is picked over one.
//!
//! The Adventure view is the game; the rest of the app stays a dashboard.
//! Two things cross over. Once the Adventure has been opened, a level-up
//! or an achievement toasts over whichever view is showing, once per
//! account across machines ([`news`]). And the triage inbox floats the
//! Bookkeeping XP a categorization earns, unless the vault's
//! `adventure.feedback_in_dashboard` setting is off.

use std::any::Any;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use cashflow::adventure::XpTuning;
use cashflow::board_progress::BoardProgress;
use cashflow::chart::Labels;
use cashflow::goals::Goal;
use cashflow::projects::Projects;
use cashflow::triage::{self, Action, Triage};
use cashflow::zone::Zone;
use cashflow::{Books, CashflowDir, Config, DeriveInputs, Vault};
use ledgerdb::{Date, Ledger};
use notedeck::{AppAction, AppContext, AppResponse, OpenUri};

pub mod boards;
pub mod goal_source;
pub mod goal_writer;
pub mod journal;
pub mod layers;
pub mod money;
pub mod news;
pub mod notes;
pub mod period;
pub mod plan_job;
pub mod route;
pub mod ui;
mod view;
pub mod views;

pub use layers::Layers;
pub use period::Period;
pub use route::{CashflowRoute, TxnRoute};
pub use view::View;

use boards::{BoardSource, Boards, ProjectLink};
use journal::{JournalSource, JournalState, Loaded};
use plan_job::{PlanInputs, PlanJob};
use ui::palette::Palette;

/// How soon to poll again while a load or a sync is running.
const BUSY_REPAINT: Duration = Duration::from_millis(50);

/// The Cashflow app: which view is showing, the books it reports on, and the
/// palette it is drawn in.
pub struct CashflowApp {
    /// The view the router shows in the content pane.
    view: View,
    /// The semantic colors every view draws with, re-derived from the host's
    /// `ColorTheme` when the light/dark mode flips (see [`Palette::refresh`]).
    palette: Palette,
    /// The loaded books, once there are some.
    books: Option<Books>,
    /// What is left to categorize in [`Self::books`], set with them.
    triage: Option<Triage>,
    /// [`Self::books`]' transactions by payee and by amount, set with them.
    similar: cashflow::similar::Index,
    /// The chart's display names and icons.
    labels: Arc<Labels>,
    /// Vault writes the views asked for this frame, made in `render`.
    outbox: Vec<Action>,
    /// What those writes would move, planned off the UI thread before a
    /// view makes them.
    plans: PlanJob,
    /// The raw ledger an app handed its books plans over
    /// ([`Self::set_raw`]); an app loading its own takes it from
    /// [`Self::journal`].
    raw: Option<Arc<Ledger>>,
    /// Where the books come from, when the app loads its own: `None` for an
    /// app handed its books with [`Self::set_books`].
    journal: Option<JournalSource>,
    /// [`ui::journal_status::summary`] of the books, written when they
    /// change.
    summary: String,
    /// Which project each account is in.
    projects: Projects,
    /// Which Headway boards each project links, and their progress.
    boards: Boards,
    /// Folds [`Self::boards`]' progress, when the app loads its own books.
    board_source: Option<BoardSource>,
    /// Bumped every time [`Self::books`] or [`Self::projects`] is replaced,
    /// so a view's cached results know to recompute.
    generation: u64,
    /// The date periods are resolved against.
    today: Date,
    /// The span of days every view reports on.
    period: Period,
    /// The journal layers switched off.
    layers: Layers,
    /// Segments the vault says exist that the local journal lacks.
    missing_segments: usize,
    /// What each view keeps between frames.
    views: views::ViewStates,
    /// The goals on the Headway boards.
    goals: Vec<Goal>,
    /// Bumped every time [`Self::goals`] is replaced.
    goals_generation: u64,
    /// The board slugs goals are looked for on.
    goal_boards: Vec<String>,
    /// Where the goals come from, when the app finds its own: `None` for
    /// an app handed its goals with [`Self::set_goals`].
    goal_source: Option<goal_source::GoalSource>,
    /// Reports the goals' progress on their cards, when the app finds its
    /// own goals.
    goal_writer: Option<goal_writer::GoalWriter>,
    /// Whether an achieved goal's card moves to done (`[goals] auto_done`).
    goal_auto_done: bool,
    /// A card a view asked to open this frame, raised from `render`.
    open_card: Option<String>,
    /// The Adventure's level-up and achievement toasts, and the seen note
    /// they are checked against.
    news: news::AdventureNews,
    /// The journal's [`JournalSource::announced_generation`] last taken.
    announced_generation: u64,
    /// The account [`Self::news`] is for: another account's seen note
    /// starts the news over.
    news_author: Option<[u8; 32]>,
    /// The XP rates the Adventure and the triage inbox's feedback share.
    tuning: XpTuning,
    /// Whether the triage inbox shows the XP a categorization earns.
    adventure_feedback: bool,
    /// The nav stack's top the open detail was last seeded from.
    seen_route: route::SeenRoute,
    /// The notes left on transactions: the register's markers, the open
    /// detail's thread, and the posts it queued.
    notes: notes::NoteSource,
}

/// What a frame did that the chrome's nav stack has to follow.
#[derive(Default)]
struct NavOut {
    /// A detail opened: push its entry.
    opened: Option<TxnRoute>,
    /// The detail's own back: step back.
    back: bool,
    /// A view was picked over an open detail: drop every detail entry.
    left: bool,
}

impl NavOut {
    /// Queue on `navigator` what the frame did.
    fn reconcile(self, navigator: &mut notedeck::Navigator) {
        if self.left {
            navigator.remove_routes::<CashflowRoute>(|_| true);
        }
        if self.back {
            navigator.back();
        }
        if let Some(txn) = self.opened {
            navigator.push_route(CashflowRoute::Txn(txn));
        }
    }
}

impl Default for CashflowApp {
    fn default() -> Self {
        Self::new()
    }
}

impl CashflowApp {
    /// A fresh app showing [`View::Overview`], with no books yet and today's
    /// date from the system clock.
    pub fn new() -> Self {
        Self {
            view: View::Overview,
            palette: Palette::default(),
            books: None,
            triage: None,
            similar: cashflow::similar::Index::default(),
            labels: Arc::new(Labels::default()),
            outbox: Vec::new(),
            plans: PlanJob::default(),
            raw: None,
            journal: None,
            summary: String::new(),
            projects: Projects::default(),
            boards: Boards::default(),
            board_source: None,
            generation: 0,
            today: period::today(),
            period: Period::default(),
            layers: Layers::default(),
            missing_segments: 0,
            views: views::ViewStates::default(),
            goals: Vec::new(),
            goals_generation: 0,
            goal_boards: cashflow::goals::DEFAULT_BOARDS.map(str::to_owned).to_vec(),
            goal_source: None,
            goal_writer: None,
            goal_auto_done: true,
            open_card: None,
            news: news::AdventureNews::default(),
            announced_generation: 0,
            news_author: None,
            tuning: XpTuning::default(),
            adventure_feedback: true,
            seen_route: route::SeenRoute::default(),
            notes: notes::NoteSource::default(),
        }
    }

    /// An app that loads the journal in `dir` and the selected account's
    /// vault, and keeps both current, and finds the goals on the boards
    /// `dir`'s `config.toml` names (the defaults when it doesn't read).
    pub fn with_journal(dir: CashflowDir) -> Self {
        let config = Config::load(&dir).unwrap_or_else(|err| {
            tracing::warn!("cashflow: config.toml doesn't read, so goals use the defaults: {err}");
            Config::default()
        });
        Self {
            journal: Some(JournalSource::new(dir)),
            board_source: Some(BoardSource::default()),
            goal_source: Some(goal_source::GoalSource::default()),
            goal_writer: Some(goal_writer::GoalWriter::default()),
            goal_auto_done: config.goal_auto_done(),
            goal_boards: config.goal_boards(),
            ..Self::new()
        }
    }

    /// [`Self::with_journal`] over `$CASHFLOW_DIR`, the directory the
    /// `cashflow` CLI writes. With no data dir to default to, an app with
    /// no books.
    pub fn from_env() -> Self {
        match CashflowDir::from_env() {
            Ok(dir) => Self::with_journal(dir),
            Err(err) => {
                tracing::error!("cashflow: no journal to load: {err}");
                Self::new()
            }
        }
    }

    /// Report on `books` from now on, derived with no vault edits but the
    /// default counter accounts. Their triage is worked out here, on the
    /// calling thread, without transfer suggestions (it has no raw
    /// ledger); [`Self::set_loaded`] takes one worked out elsewhere.
    pub fn set_books(&mut self, books: Books) {
        let inputs = Arc::new(DeriveInputs::from_edits(cashflow::rules::default_edits()));
        let since = period::start_of_day(self.today);
        self.set_loaded(Loaded::of(None, books, inputs, since));
    }

    /// Report on `loaded`'s books and triage from now on. Every view
    /// recomputes what it shows from them on its next frame.
    pub fn set_loaded(&mut self, loaded: Loaded) {
        let load_time = self.journal.as_ref().and_then(JournalSource::load_time);
        self.summary = ui::journal_status::summary(&loaded.books, load_time);
        self.books = Some(loaded.books);
        self.triage = Some(loaded.triage);
        self.similar = loaded.similar;
        self.generation += 1;
    }

    /// The raw ledger the books handed in with [`Self::set_loaded`] were
    /// derived from, which the views' write plans derive from too. Without
    /// it a handed app plans nothing.
    pub fn set_raw(&mut self, raw: Arc<Ledger>) {
        self.raw = Some(raw);
    }

    /// Whether a write plan a view asked for isn't made yet.
    pub fn is_planning(&self) -> bool {
        self.plans.is_busy()
    }

    /// Which project each account is in, as Projects and goals attribute
    /// it.
    pub fn projects(&self) -> &Projects {
        &self.projects
    }

    /// Attribute accounts to projects by `projects` from now on: the chart
    /// of accounts' attribution ([`cashflow::chart::Chart::projects`]).
    /// Every view recomputes on its next frame.
    pub fn set_projects(&mut self, projects: Projects) {
        if self.projects == projects {
            return;
        }
        self.projects = projects;
        self.generation += 1;
    }

    /// Link projects to Headway boards as `links` says from now on. The
    /// journal source sets them from the vault's settings.
    pub fn set_project_links(&mut self, links: Vec<ProjectLink>) {
        self.boards.set_links(links.into());
    }

    /// Show `progress` for the linked boards from now on, as a
    /// [`BoardSource`] would have folded it.
    pub fn set_board_progress(&mut self, progress: Vec<BoardProgress>) {
        self.boards.set_progress(progress);
    }

    /// Draw accounts with `labels`' names and icons. The journal source
    /// sets them from the vault's chart.
    pub fn set_labels(&mut self, labels: Labels) {
        self.labels = Arc::new(labels);
        self.generation += 1;
    }

    /// Track `goals` from now on: the goals found on the boards. The Goals
    /// view measures them again on its next frame.
    pub fn set_goals(&mut self, goals: Vec<Goal>) {
        if self.goals == goals {
            return;
        }
        self.goals = goals;
        self.goals_generation += 1;
    }

    /// The goals the app tracks.
    pub fn goals(&self) -> &[Goal] {
        &self.goals
    }

    /// The card a view asked to open this frame, taken: what `render`
    /// raises as [`AppAction::Open`].
    pub fn take_open_card(&mut self) -> Option<String> {
        self.open_card.take()
    }

    /// Take `announced` as what the vault's seen note says, as the journal
    /// source does whenever the vault changes: the Adventure's toasts
    /// announce only what it lacks.
    pub fn set_announced(&mut self, announced: news::Announced) {
        self.news.set_announced(announced);
    }

    /// The Adventure's toasts, and what they were checked against.
    pub fn news(&self) -> &news::AdventureNews {
        &self.news
    }

    /// The XP texts the triage inbox is floating ("+35 Bookkeeping XP"),
    /// oldest first: gone once they have faded.
    pub fn floating_xp(&self) -> impl Iterator<Item = &str> {
        self.views.transactions.inbox.floating()
    }

    /// Show the XP a categorization earns in the triage inbox from now on,
    /// or don't. The journal source sets it from the vault.
    pub fn set_adventure_feedback(&mut self, on: bool) {
        self.adventure_feedback = on;
    }

    /// The triage of the books, if any are loaded.
    pub fn triage(&self) -> Option<&Triage> {
        self.triage.as_ref()
    }

    /// The books the app reports on, if any are loaded.
    pub fn books(&self) -> Option<&Books> {
        self.books.as_ref()
    }

    /// The journal source, when the app loads its own books.
    pub fn journal(&self) -> Option<&JournalSource> {
        self.journal.as_ref()
    }

    /// Resolve periods against `today` instead of the system clock's date,
    /// so a test gets the same ranges on every run.
    pub fn set_today(&mut self, today: Date) {
        self.today = today;
    }

    /// The span of days the views report on.
    pub fn period(&self) -> Period {
        self.period
    }

    /// Report on `period` from now on.
    pub fn set_period(&mut self, period: Period) {
        self.period = period;
    }

    /// The journal layers switched on and off. The journal source reloads
    /// with [`Layers::filter`] when [`Layers::generation`] moves; whoever
    /// hands the app its books instead does the same.
    pub fn layers(&self) -> &Layers {
        &self.layers
    }

    /// Say that the vault lists `count` segments the local journal does
    /// not have, so every figure is partial until they arrive. The journal
    /// source sets it every frame.
    pub fn set_missing_segments(&mut self, count: usize) {
        self.missing_segments = count;
    }

    /// The view currently showing.
    pub fn view(&self) -> View {
        self.view
    }

    /// Switch the router to `view`.
    pub fn set_view(&mut self, view: View) {
        self.view = view;
    }

    /// The record whose detail shows over the view, if one does.
    pub fn open_txn(&self) -> Option<&str> {
        self.views.detail.open()
    }

    /// Show `record`'s detail over the view, as a row's click does but
    /// without a nav entry: for a chrome-less embedding.
    pub fn set_open_txn(&mut self, record: Option<&str>) {
        self.views.detail.set_open(record);
    }

    /// The palette the app draws with this frame.
    pub fn palette(&self) -> &Palette {
        &self.palette
    }

    /// Draw the whole app — the view nav and the routed view — into `ui`.
    ///
    /// Takes no [`AppContext`] yet: the shell reads nothing from the host but
    /// its theme. A view that needs the host gets it through
    /// [`views::ViewCx`]. With no host to ask, "now" is the system clock.
    #[profiling::function]
    pub fn ui(&mut self, ui: &mut egui::Ui) {
        self.ui_with(ui, None, true, notedeck::unix_time_secs());
    }

    /// [`Self::ui`], a level-up toast's medallion drawn in 3D through
    /// `renderer` when the host has one. `lands` says this pass draws the
    /// view the nav stack is at, the one that takes keys
    /// ([`notedeck::NavPass::lands`]). Returns what the frame did that the
    /// nav stack has to follow.
    fn ui_with(
        &mut self,
        ui: &mut egui::Ui,
        renderer: Option<&notedeck::Renderer3d>,
        lands: bool,
        now: u64,
    ) -> NavOut {
        self.palette.refresh(ui.ctx());

        let mut nav = NavOut::default();
        let narrow = notedeck::ui::is_narrow(ui.ctx());
        let picked = ui::nav::show(ui, &self.palette, self.view, narrow);
        if let Some(view) = picked {
            self.view = view;
            nav.left |= self.views.detail.leave();
        }

        let Self {
            view,
            palette,
            books,
            triage,
            similar,
            labels,
            outbox,
            plans,
            raw,
            journal,
            summary,
            projects,
            boards,
            board_source: _,
            generation,
            today,
            period,
            layers,
            missing_segments,
            views: states,
            goals,
            goals_generation,
            goal_boards,
            goal_source: _,
            goal_writer: _,
            goal_auto_done: _,
            open_card,
            news,
            announced_generation: _,
            news_author: _,
            tuning,
            adventure_feedback,
            seen_route: _,
            notes,
        } = self;
        let zone = journal.as_ref().map_or(Zone::Local, JournalSource::zone);
        // An `Arc` of it, so the views can read it while the journal is
        // lent to them too; a count bumped, nothing copied.
        let raw = match journal.as_ref() {
            Some(journal) => journal.raw().cloned(),
            None => raw.clone(),
        };
        egui::CentralPanel::default()
            .frame(ui::panel_frame(palette).inner_margin(egui::Margin::symmetric(24, 16)))
            .show(ui, |ui| {
                if let Some(journal) = journal.as_mut() {
                    let delay = if journal.is_busy() {
                        BUSY_REPAINT
                    } else {
                        journal::RESCAN_EVERY
                    };
                    ui.ctx().request_repaint_after(delay);
                    match journal.state(books.is_some()) {
                        JournalState::Loading => {
                            return ui::journal_status::loading_ui(ui, palette);
                        }
                        JournalState::Error => {
                            return ui::journal_status::error_ui(ui, palette, journal);
                        }
                        JournalState::Empty => {
                            return ui::journal_status::empty_ui(ui, palette, journal);
                        }
                        JournalState::Ready => ui::journal_status::banner_ui(ui, palette, journal),
                    }
                }
                let ledger =
                    books
                        .as_ref()
                        .zip(triage.as_ref())
                        .map(|(books, triage)| views::LedgerCx {
                            books,
                            raw: raw.as_deref(),
                            triage,
                            similar,
                            generation: *generation,
                        });
                let goals = views::GoalsCx {
                    goals,
                    generation: *goals_generation,
                    boards: goal_boards,
                };
                // Once the Adventure has been opened, its news reaches
                // every view, so it folds while they show too.
                if let Some(ledger) = ledger
                    && news.wants_fold()
                    && *view != View::Adventure
                {
                    states
                        .adventure
                        .refresh(ledger, goals, projects, zone, *today, tuning);
                }
                let mut cx = views::ViewCx {
                    palette,
                    ledger,
                    labels,
                    outbox,
                    plans,
                    summary,
                    journal: journal.as_mut(),
                    projects,
                    boards,
                    today: *today,
                    now,
                    period,
                    layers,
                    missing_segments: *missing_segments,
                    states,
                    open: None,
                    goals,
                    open_card: None,
                    open_txn: None,
                    lands,
                    tuning,
                    xp_feedback: *adventure_feedback,
                    notes: notes.cx(),
                };
                if cx.states.detail.open().is_some() {
                    let out = views::detail::ui(&mut cx, ui, *view);
                    if out.back {
                        cx.states.detail.set_open(None);
                        nav.back = true;
                    }
                } else {
                    views::show(*view, &mut cx, ui);
                    cx.plans.cancel(plan_job::PlanKey::Detail);
                    cx.plans.cancel(plan_job::PlanKey::Transfer);
                }
                news.check(&cx.states.adventure, *view == View::Adventure);
                if let Some(open) = cx.open {
                    *view = open;
                    nav.left |= cx.states.detail.leave();
                }
                if let Some(record) = cx.open_txn.take() {
                    let title = ledger.map_or_else(
                        || record.clone(),
                        |l| views::detail::title_of(l.books, &record),
                    );
                    cx.states.detail.set_open(Some(&record));
                    nav.opened = Some(TxnRoute { record, title });
                }
                if let Some(card) = cx.open_card {
                    *open_card = Some(card);
                }
            });
        news.show(ui, palette, renderer);
        nav
    }

    /// Write the seen note the Adventure's news queued, as the selected
    /// account. A write that fails is logged: the toasts already showed,
    /// and the note is written again with the next news.
    fn flush_news(&mut self, ctx: &mut AppContext<'_>) {
        let Some(write) = self.news.take_write() else {
            return;
        };
        let Some(vault) = ctx
            .accounts
            .selected_filled()
            .and_then(|full| Vault::new(&full.secret_key.secret_bytes()))
        else {
            return;
        };
        match cashflow::adventure::seen::write(&vault, ctx.ndb, &write.seen, write.after) {
            Ok(written) => self.news.written(written.created_at),
            Err(err) => tracing::warn!("cashflow: saving what the Adventure announced: {err}"),
        }
    }

    /// Take the write plans that finished and start the ones the views
    /// asked for this frame, from the books in hand's raw ledger and edits;
    /// poll again soon while one runs.
    fn update_plans(&mut self, ctx: &mut AppContext<'_>, ui: &egui::Ui) {
        let raw = match &self.journal {
            Some(journal) => journal.raw(),
            None => self.raw.as_ref(),
        };
        let inputs = raw
            .zip(self.triage.as_ref())
            .map(|(raw, triage)| PlanInputs {
                raw,
                inputs: &triage.inputs,
                generation: self.generation,
            });
        if self.plans.update(ctx.job_pool, inputs) {
            ui.ctx().request_repaint_after(BUSY_REPAINT);
        }
    }

    /// Make the vault writes the views queued this frame, as the selected
    /// account. A write that fails is reported back to the Transactions
    /// view, which shows what it had hidden again.
    fn flush_writes(&mut self, ctx: &mut AppContext<'_>) {
        if self.outbox.is_empty() {
            return;
        }
        let vault = ctx
            .accounts
            .selected_filled()
            .and_then(|full| Vault::new(&full.secret_key.secret_bytes()));
        for action in self.outbox.drain(..) {
            let result = match &vault {
                Some(vault) => triage::apply(vault, ctx.ndb, &action, None)
                    .map(drop)
                    .map_err(|e| e.to_string()),
                None => {
                    Err("this account has no secret key, so it can't write to the vault".to_owned())
                }
            };
            if let Err(err) = result {
                tracing::warn!("cashflow: {action:?} failed: {err}");
                self.views.write_failed(err);
            }
        }
    }
}

impl notedeck::App for CashflowApp {
    /// Poll the journal source, and take any books it finished deriving;
    /// poll the goal source, and take any goals it found.
    fn update(&mut self, ctx: &mut AppContext<'_>) {
        if let Some(source) = self.goal_source.as_mut()
            && let Some(goals) = source.update(ctx, &self.goal_boards)
        {
            self.set_goals(goals);
        }
        let Some(journal) = self.journal.as_mut() else {
            return;
        };
        let since = period::start_of_day(self.today);
        let loaded = journal.update(ctx, &mut self.layers, self.books.as_ref(), since);
        self.missing_segments = journal.missing().hashes.len();
        if !Arc::ptr_eq(&self.labels, journal.labels()) {
            self.labels = journal.labels().clone();
            self.generation += 1;
        }
        // What set_projects does, inline because `journal` borrows self.
        // Cloned only on the frames where the vault's chart moved.
        if **journal.projects() != self.projects {
            self.projects = Projects::clone(journal.projects());
            self.generation += 1;
        }
        self.boards.set_links(journal.project_links().clone());
        let author = journal.vault_author().copied();
        if author != self.news_author {
            self.news_author = author;
            self.news = news::AdventureNews::default();
        }
        if journal.announced_generation() != self.announced_generation {
            self.announced_generation = journal.announced_generation();
            self.news.set_announced(journal.announced().clone());
        }
        self.adventure_feedback = journal.adventure_feedback();
        if let Some(loaded) = loaded {
            self.set_loaded(loaded);
        }
        if let Some(source) = self.board_source.as_mut() {
            source.update(ctx, &mut self.boards);
        }
        if let (Some(writer), Some(books)) = (self.goal_writer.as_mut(), self.books.as_ref()) {
            writer.update(
                ctx,
                goal_writer::Inputs {
                    books,
                    books_generation: self.generation,
                    projects: &self.projects,
                    goals: &self.goals,
                    goals_generation: self.goals_generation,
                    today: self.today,
                    auto_done: self.goal_auto_done,
                },
            );
        }
    }

    /// Draw the app from its own state, then have the nav stack follow
    /// what the frame did, on the pass that lands. Chrome-less embeddings
    /// (tests) call this alone; the chrome reaches it through
    /// [`Self::render_nav`], which seeds the state from the stack first.
    fn render(&mut self, ctx: &mut AppContext<'_>, ui: &mut egui::Ui) -> AppResponse {
        let lands = ctx.navigator.pass().lands();
        // After render_nav has seeded which detail is open, so its thread
        // is read for this frame.
        self.notes.update(ctx, self.views.detail.open());
        let now = ctx.time_cache.now();
        let nav = self.ui_with(ui, ctx.renderer3d, lands, now);
        if lands {
            nav.reconcile(ctx.navigator);
        }
        self.update_plans(ctx, ui);
        self.flush_writes(ctx);
        if let Some(err) = self.notes.flush(ctx) {
            self.views.detail.note_failed(err);
        }
        if self.notes.is_saving() {
            ui.ctx().request_repaint_after(BUSY_REPAINT);
        }
        self.flush_news(ctx);
        let open = self.take_open_card();
        AppResponse::action(open.map(|card| AppAction::Open(OpenUri::new(card))))
    }

    /// Draw one entry of the nav stack: a [`CashflowRoute::Txn`] opens its
    /// detail over the view, the root (or anything else) shows the view
    /// alone. Seeded once per change of the top, so a view picked while
    /// the stack catches up sticks.
    fn render_nav(
        &mut self,
        ctx: &mut AppContext<'_>,
        ui: &mut egui::Ui,
        token: &Rc<dyn Any>,
    ) -> AppResponse {
        if self.seen_route.changed_to(token) {
            let route = token.downcast_ref::<CashflowRoute>();
            self.views.detail.set_open(route.map(CashflowRoute::record));
        }
        self.render(ctx, ui)
    }

    /// A detail entry's snapshotted "payee · date"; `None` for the root,
    /// which the chrome titles "Cashflow".
    fn nav_title(&self, token: &Rc<dyn Any>) -> Option<String> {
        let route = token.downcast_ref::<CashflowRoute>()?;
        Some(route.title().to_owned())
    }

    /// A detail entry left the stack: close its detail if it is the one
    /// open.
    fn cleanup_nav(&mut self, _ctx: &mut AppContext<'_>, token: &Rc<dyn Any>) {
        let Some(route) = token.downcast_ref::<CashflowRoute>() else {
            return;
        };
        if self.views.detail.open() == Some(route.record()) {
            self.views.detail.set_open(None);
        }
    }
}
