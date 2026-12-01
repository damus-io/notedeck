//! egui rendering for the Headway board.
//!
//! Split out of `lib.rs` to keep that file focused on the data/reducer layer
//! (the [`crate::Headway`] app, its [`crate::BoardSync`], the inline-render
//! cache and the `KindRenderer` impls). Everything here is pure egui rendering
//! plus the transient per-board UI state it threads through; none of it touches
//! the nostrdb subscription/fold machinery.
//!
//! This module owns the board's top-level [`board_ui`] and its [`BoardUiState`];
//! each surface it draws lives in a submodule: the [`header`], the kanban
//! [`grid`], the card [`detail`] pane, the dependency [`graph`], the commit
//! [`review`] pane, the cross-board issue [`list`], the [`archived`] sheet, the board [`filter`], the [`inline`] widgets the
//! `KindRenderer`s use, and the small shared [`widgets`].

use std::collections::{HashMap, HashSet};

use nostrdb_net::NoteId;
use notedeck::tokens::{SPACING_LG, SPACING_MD, SPACING_SM};
use notedeck::{ColorTheme, NavPass};

use crate::BoardSummary;
use crate::cache::BoardRef;
use crate::cursor::{self, CursorPos};
use crate::event::{self, BoardView, CardView};
use crate::keys;
use crate::nav::{NavPos, ReviewTarget};
use crate::store::BoardAction;
use crate::ui_tools::{self, CurrentRef, HeadwayUiTool, KeyView};

mod archived;
pub(crate) mod attach;
mod board_picker;
mod card_actions;
mod detail;
mod filter;
mod graph;
mod grid;
mod header;
mod inline;
mod list;
mod review;
mod review_comments;
mod review_sources;
mod widgets;

pub use attach::BlobUploader;
pub use detail::comment_field_id;
pub use graph::{GRAPH_NODE_SIZE, GraphNodeView, graph_node_ui};
pub use header::SyncStatus;
pub use inline::{ChipStatus, board_inline_ui, card_chip_ui, card_inline_ui, issue_inline_ui};

pub(crate) use card_actions::{CardStep, DetailScroll, DetailSpot, reason_field_id};
pub(crate) use filter::{ViewFilter, filter_field_id, parse_board_filter};
pub(crate) use list::{
    DisplaySwitch, GroupStep, ListCursor, ListFold, ListLayout, ListScope, ListState, OrderDir,
    Pick, TabPick, list_field_id, list_view_ui,
};
#[cfg(test)]
pub(crate) use review_comments::DraftComment;

use archived::archived_sheet_ui;
use card_actions::{ReasonComposer, reason_bar_ui};
use detail::card_detail_pane_ui;
use filter::{filter_archived_jump, filter_ref_jump};
use graph::{GraphMode, graph_view_ui};
use grid::{add_column_ui, column_ui, start_move_anims};
use header::{SwitcherEdits, board_switcher, filtered_badge, sync_indicator, view_options_menu};
use review::{NOTICE_SECS, ReviewQueue, ReviewSection, ReviewUi, review_pane_ui, review_queue_ui};
use widgets::KeyedText;
pub(crate) use widgets::{board_nostr_uri, issue_nostr_uri};

pub(crate) use board_picker::{BoardStep, has_other_board, step_board};
pub(crate) use review::{Notice, QueueNotice, QueueScope, SessionOpen};

/// A card key pressed in the issue list, run once the card's detail shows
/// ([`BoardUiState::take_arrival`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Arrival {
    /// The row's card.
    pub(crate) card: NoteId,
    /// What its key does there.
    pub(crate) action: keys::CardAction,
}

/// Transient, per-board UI state that must persist across frames but isn't part
/// of the data model (e.g. which column has an open "add card" composer).
#[derive(Default)]
pub struct BoardUiState {
    /// Which inline text editor is open on the board, if any.
    edit: InlineEdit,
    /// Shared buffer backing whichever inline editor ([`InlineEdit`]) is open;
    /// only one can be active at a time.
    edit_text: String,
    /// Set when the active inline editor should grab focus once — on open, and
    /// after each card is added, so rapid keyboard entry keeps working.
    focus_edit: bool,
    /// The card whose detail view is open, if any.
    selected: Option<NoteId>,
    /// The board grid's keyboard cursor: the card wearing the accent ring.
    /// Deliberately separate from [`selected`](Self::selected) (the open
    /// detail), and never reseeded from the nav route, so backing out of a
    /// card's detail leaves the cursor where you were. Its grid position is
    /// re-derived from the folded view each time it's needed (see
    /// [`crate::cursor`]), so reorders and remote edits can't strand it.
    cursor: Option<NoteId>,
    /// The cursor card and where the grid last drew it, latched as each grid
    /// pass ends, for [`follow_cursor`](Self::follow_cursor) to step off a
    /// card that has left and to keep one that moved in view.
    cursor_slot: Option<(NoteId, CursorPos)>,
    /// The cursor's card, once it has left the board, until the grid next
    /// draws and steps off it ([`note_departed`](Self::note_departed)).
    cursor_left: Option<NoteId>,
    /// The review queue's card, while it was in In Review last pass, so a
    /// verdict on it folding in steps the queue on
    /// ([`follow_queue`](Self::follow_queue)).
    queue_in_review: Option<NoteId>,
    /// The current card, as chrome's keymap edits it
    /// ([`latch_current_ref`](Self::latch_current_ref)).
    current_ref: CurrentRef,
    /// The current card, latched with [`current_ref`](Self::current_ref),
    /// while it has a parent for `g p` to open ([`has_parent`](Self::has_parent)).
    parented: Option<NoteId>,
    /// Set when the cursor moves by keyboard and its card should be scrolled
    /// into view. Consumed into [`scroll_this_frame`](Self::scroll_this_frame)
    /// once per grid render.
    scroll_to_cursor: bool,
    /// This render's latched [`scroll_to_cursor`](Self::scroll_to_cursor). Taken
    /// once per grid pass, so a cursor card that isn't drawn this frame (filtered
    /// out, or the board swapped under it) drops the request instead of leaving
    /// it stuck to fire on some later, unrelated frame.
    scroll_this_frame: bool,
    /// Set by the grid's own drop-down menus (board switcher, View, column ⋯)
    /// on each pass they're open, read by chrome (through
    /// [`crate::ui_tools::key_scopes`]) before the next pass renders, and
    /// reset as that pass starts. egui's `menu_button` keeps its open state in
    /// a private per-bar slot, not the popup memory (`Memory::any_popup_open`)
    /// that chrome's focus gate checks, so this latch is how the keymap knows
    /// to leave keys (Esc, Enter, `a`) to an open menu.
    grid_menu_open: bool,
    /// UI tools called since the last render pass ([`crate::ui_tools`]),
    /// drained as the board renders ([`crate::keys::pane_tools`],
    /// [`crate::keys::grid_tools`]) and dropped as the pass ends. Empty, and
    /// unallocated, on any frame no tool was called.
    queued_tools: Vec<HeadwayUiTool>,
    /// Which card the detail edit buffers below were seeded from. When this
    /// differs from `selected`, the buffers are refreshed from the board.
    detail_for: Option<NoteId>,
    /// Edit buffer for the selected card's title.
    detail_title: String,
    /// The board's title value the title buffer was last synced to. While the
    /// title is shown rendered (not being typed into), a change here versus the
    /// live board drives a refresh so remote edits appear immediately. Keying on
    /// this last-synced value — rather than comparing the buffer to the board —
    /// keeps a just-committed local edit (whose buffer leads the board until its
    /// async ingest lands) from being clobbered back to the old text.
    detail_title_seen: String,
    /// Whether the title is shown rendered or in its raw editor.
    detail_title_mode: EditMode,
    /// Edit buffer for the selected card's description.
    detail_desc: String,
    /// As [`detail_title_seen`](Self::detail_title_seen), for the description
    /// buffer.
    detail_desc_seen: String,
    /// Whether the description is shown rendered or in its raw editor.
    detail_desc_mode: EditMode,
    /// Buffer backing the "add label" field in the detail sheet.
    new_label: String,
    /// Buffer backing the detail sidebar's due-date field (`YYYY-MM-DD`),
    /// cleared whenever another card opens.
    due_draft: String,
    /// Whether the detail sheet's "add label" composer is open (it collapses to
    /// a "+ Add label" affordance, Linear-style).
    label_composer: bool,
    /// Buffer backing the "add subissue" field in the detail sheet.
    new_subissue: String,
    /// Whether the detail sheet's "add sub-issue" composer is open.
    subissue_composer: bool,
    /// Buffer backing the "write a comment" composer in the detail pane.
    comment_draft: String,
    /// Screenshots pasted or dropped into the detail: the uploads under way
    /// and the attachments each draft carries until it is committed.
    attach: attach::AttachState,
    /// Whether the archived-cards sheet is open.
    showing_archived: bool,
    /// The `gb` board picker ([`board_picker::board_picker_ui`]).
    picker: board_picker::BoardPicker,
    /// Whether the board switcher listed a board other than the open one as
    /// the grid last drew, for `]b`/`[b`'s availability, which chrome asks
    /// before the pass renders ([`latch_other_boards`](Self::latch_other_boards)).
    other_boards: bool,
    /// The archived sheet's filter field, read as an [`IssueFilter`] over
    /// the archived cards (see [`archived_sheet_ui`]).
    archived_query: String,
    /// Focus the archived sheet's filter field once, when the board filter
    /// handed it an `is:archived` query ([`filter_archived_jump`]).
    focus_archived_query: bool,
    /// What this frame asked of the app: a board switch, a cross-board card
    /// move, a session open. The keys and widgets that raise them run without
    /// an [`AppContext`](notedeck::AppContext), so they queue here and the app
    /// drains them once a frame ([`take_effects`](Self::take_effects)). Empty
    /// on almost every frame, which costs nothing: an empty `Vec` holds no
    /// allocation.
    effects: Vec<BoardEffect>,
    /// Free-text board filter. Empty means no filtering. Plain words match a
    /// card's title/description/labels/word-id (all must match,
    /// case-insensitive); a `label:foo` token narrows to cards carrying a
    /// label containing `foo`. Pasting a full card reference filters to that
    /// card, switching boards first if it lives on another known board (see
    /// [`headway::query::IssueFilter`] and [`filter_ref_jump`]).
    filter: String,
    /// Hide cards that are someone's sub-issue (they still show as checklist
    /// rows inside their parent's detail). A Linear-style view option, toggled
    /// from the header's "View" menu; folded into [`ViewFilter`] alongside the
    /// text [`filter`](Self::filter) so every card-visibility check asks one
    /// question.
    hide_subissues: bool,
    /// Where each card was drawn last frame (screen rect + column), so a card
    /// that has jumped to a new column since can be animated sliding in from its
    /// previous slot rather than teleporting.
    card_pos: HashMap<NoteId, CardPos>,
    /// Cards mid-slide, mapped to the screen rect they're sliding *from*. The
    /// 0→1 progress itself lives in egui's animation manager, keyed by card id
    /// (see `grid::move_progress_id`); this only remembers the origin slot.
    moves: HashMap<NoteId, egui::Rect>,
    /// Cards whose next cross-column landing should *not* slide, because the user
    /// just dragged them there by hand — the pointer already carried the card
    /// across, so a slide is redundant. Only relay/CLI moves (which the user
    /// didn't physically perform) animate. A *set*, not a single id, because the
    /// flag must outlive the async ingest between the drop and the folded view
    /// reporting the new column: a second drag can be dropped before the first
    /// move lands, leaving two cards awaiting their move at once. Each entry is
    /// consumed when its move is observed (see [`start_move_anims`]).
    suppress_anim: HashSet<NoteId>,
    /// The epic whose dependency-graph view is open, taking over the whole pane
    /// like the card detail. `None` outside graph mode; set by
    /// [`open_graph`](Self::open_graph) and checked before the detail branch in
    /// [`board_ui`], so it wins the pane while it's set.
    graph_epic: Option<NoteId>,
    /// Which edges the graph view draws: blocking dependencies or work order.
    /// Picked in the graph's top bar and deliberately *not* reset by
    /// [`open_graph`](Self::open_graph), so drilling into a sub-epic and back
    /// out keeps the mode the user chose.
    graph_mode: GraphMode,
    /// Persisted pan/zoom of the graph's [`egui::Scene`] (the scene-space region
    /// shown in the pane), mirroring notebook's canvas `scene_rect`. `None` until
    /// the graph first draws, when it is seeded to frame the whole laid-out graph;
    /// thereafter it tracks the user's panning/zooming. Reset to `None` on each
    /// [`open_graph`](Self::open_graph) so a freshly opened epic re-frames.
    graph_scene_rect: Option<egui::Rect>,
    /// The node a connect-drag is currently dragging a new blocking edge *from*,
    /// kept across frames so its side handles are re-created (and the drag keeps
    /// reporting) after the pointer leaves the source node — egui only promotes a
    /// press to a `dragged()` once the threshold is crossed, by which point the
    /// pointer has usually left the handle. Mirrors notebook's `connecting`.
    /// Transient: cleared whenever the graph view is left.
    graph_connecting: Option<NoteId>,
    /// The commit review pane: which card's review is open (seeded from the nav
    /// route like [`graph_epic`](Self::graph_epic)), the picked record, and the
    /// off-thread loader its diffs arrive through.
    review: ReviewUi,
    /// The card detail's Review section: its rows' elided locations and
    /// whether every record shows.
    review_section: ReviewSection,
    /// The review queue (`R`): its snapshot of the In Review column (or an
    /// epic's In Review descendants) and which card the review pane shows.
    /// While it's open the pane shows its card.
    queue: ReviewQueue,
    /// The cross-board issue list: whether it shows (seeded from the nav
    /// route), its query, its rows and its cursor.
    list: ListState,
    /// The detail Sub-issues header's `"done/total"` count, keyed by
    /// `(done, total)`.
    subissue_count: KeyedText<(usize, usize)>,
    /// The detail Sub-issues header's "Review N" label, keyed by N.
    subtree_review: KeyedText<usize>,
    /// A short-lived message, when it went up and in which view: an `R` that
    /// found nothing in review, a verdict that finished the queue, a key in
    /// any view with nothing to act on. Drawn in its view's header for
    /// [`NOTICE_SECS`] seconds, or until its view is left.
    notice: Option<Notice>,
    /// A board edit left for the next frame, because a frame applies one: the
    /// move behind an `X` verdict's comment.
    follow_up: Option<BoardAction>,
    /// The `X`/`C` composer, while it's open, in the view its key was pressed in; it
    /// closes when that view goes. Every keymap stands down while it's open;
    /// it takes Enter and Esc unless another widget has the keyboard.
    reason: Option<ReasonComposer>,
    /// A card key the issue list pressed on a row whose action opens in or
    /// over the card's detail (`r`, `X`, `C`), waiting for the detail the
    /// list opened, on the row's board, to have the card.
    arrival: Option<Arrival>,
    /// A scroll the detail's keys asked of it, applied on its next pass.
    detail_scroll: Option<DetailScroll>,
    /// How far down the detail was scrolled as its last pass ended, and on
    /// which card: the jump list's detail location.
    detail_spot: Option<DetailSpot>,
    /// Whether a widget in the detail held the keyboard as the last detail
    /// pass ended: what tells the detail's Esc that it only unfocused a field
    /// ([`BoardUiState::detail_field_focused`]). Dropped with the card.
    detail_field_focused: bool,
    /// Which view this pass draws, as [`settle_view`](Self::settle_view)
    /// last decided it: what the keys, the UI tools, their availability and
    /// the overlays read, so none of them repeats the precedence or meets a
    /// view the pane is about to drop. Between passes, the view the last
    /// pass that [lands](notedeck::NavPass::lands) drew: a slide's other
    /// pass puts it back as it ends.
    settled: Settled,
    /// Which nav pass is drawing, as [`settle_view`](Self::settle_view) was
    /// told: only the pass that lands retires overlays, runs the UI tools and
    /// latches what the keys read, since a slide draws two views a pass.
    pass: NavPass,
    /// The last card action a tool applied, and to which card: what the
    /// `card_actions_mean_the_same_in_every_view` test compares across views.
    #[cfg(test)]
    pub(crate) last_card_action: Option<(keys::CardAction, NoteId)>,
}

/// Which view a pass draws, once [`BoardUiState::settle_view`] has dropped
/// what left the board: the graph, then the queue, then a review pane, then
/// the detail, then the issue list, else the grid, in [`NavPos::of`]'s
/// precedence. Every card it names is on the board, bar
/// [`DetailPending`](Self::DetailPending)'s and the queue's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Settled {
    /// The board grid.
    #[default]
    Grid,
    /// The cross-board issue list, in the grid's place.
    List,
    /// An epic's dependency graph.
    Graph(NoteId),
    /// The review queue over `scope`, showing `card`. The queue's cards are
    /// a snapshot, so `card` may have left the board since.
    Queue {
        /// The card the queue shows.
        card: NoteId,
        /// What the queue walks.
        scope: QueueScope,
    },
    /// A card's review pane, opened from its detail.
    Review(NoteId),
    /// A card's detail.
    Detail(NoteId),
    /// A card whose detail is open but which hasn't folded in yet: a fresh
    /// deep link, or a card still in flight. The grid (or the list) draws
    /// underneath, and no view takes keys or tools until the card lands.
    DetailPending(NoteId),
}

impl Settled {
    /// The view position this is, as the nav diff and the overlays (a
    /// notice, the `X`/`C` composer) name it. A pending detail is its card's
    /// position, so the nav diff doesn't read its hold as a close.
    pub(crate) fn pos(self) -> NavPos {
        match self {
            Settled::Grid => NavPos::Board,
            Settled::List => NavPos::List,
            Settled::Graph(epic) => NavPos::Graph(epic),
            Settled::Queue { scope, .. } => NavPos::Queue(scope),
            Settled::Review(card) => NavPos::Review(card),
            Settled::Detail(card) | Settled::DetailPending(card) => NavPos::Card(card),
        }
    }
}

impl BoardUiState {
    /// Upload the detail's screenshots through `uploader`
    /// ([`attach::BlobUploader`]).
    pub fn set_blob_uploader(&mut self, uploader: attach::BlobUploader) {
        self.attach.set_uploader(uploader);
    }

    /// Take what this frame asked of the app, in the order it was asked, so
    /// each fires once.
    pub fn take_effects(&mut self) -> Vec<BoardEffect> {
        std::mem::take(&mut self.effects)
    }

    /// Ask the app for `effect`; it's drained after the frame's render.
    pub(crate) fn raise(&mut self, effect: BoardEffect) {
        self.effects.push(effect);
    }

    /// Open a card's full-pane detail view, e.g. when navigating in from a click
    /// on the card's inline widget elsewhere in the app (see [`crate::Headway::open`]).
    /// The detail edit buffers reseed from the board on the next render because
    /// `detail_for` now differs from `selected`.
    pub fn open_card(&mut self, card: NoteId) {
        self.selected = Some(card);
    }

    /// Open the dependency-graph view for `epic`, taking over the whole pane
    /// until it's dismissed. Resets the persisted scene rect so the newly opened
    /// epic re-frames its graph rather than inheriting the last one's pan/zoom.
    ///
    /// The card the graph was entered from stays [`selected`](Self::selected), so
    /// closing the graph returns to that card's detail rather than the board.
    /// The [`GraphMode`] carries over, so a drill-in keeps showing the same edges.
    pub fn open_graph(&mut self, epic: NoteId) {
        self.graph_epic = Some(epic);
        self.graph_scene_rect = None;
        self.graph_connecting = None;
    }

    /// The epic whose dependency-graph view is open, if any.
    pub fn graph_epic(&self) -> Option<NoteId> {
        self.graph_epic
    }

    /// Seed whether the graph view is open from the chrome global-history route
    /// this frame renders, the graph counterpart to [`set_selected`](Self::set_selected).
    ///
    /// Unlike [`open_graph`](Self::open_graph) this leaves
    /// [`graph_scene_rect`](Self::graph_scene_rect) untouched, so re-visiting a
    /// graph entry via back/forward keeps its pan/zoom — only a fresh open (the
    /// detail entry-point button) reframes. Called at the top of each render pass
    /// so a global back/forward/jump onto (or off) a graph entry is reflected
    /// before the board draws; the UI may then close the graph, and the app diffs
    /// the result back into a nav request.
    pub fn set_graph_epic(&mut self, epic: Option<NoteId>) {
        self.graph_epic = epic;
    }

    /// The card whose review pane is open, if any.
    pub fn review_card(&self) -> Option<NoteId> {
        self.review.card()
    }

    /// The record the open review pane shows, by note id (`None` = newest): what
    /// a [`Review`](crate::HeadwayRoute::Review) push snapshots.
    pub fn review_record(&self) -> Option<NoteId> {
        self.review.record()
    }

    /// Seed the review pane — which card, and which of its records — from the
    /// chrome global-history route this frame renders, the review counterpart to
    /// [`set_graph_epic`](Self::set_graph_epic). The record is applied only when
    /// the route differs from the last one seeded, so a pick made in the open
    /// pane holds while back/forward onto another entry reopens that entry's
    /// record. The loaded diffs are left alone.
    pub fn set_review(&mut self, target: Option<ReviewTarget>) {
        self.review.seed(target);
    }

    /// Which view depth this state shows (board, a card, a graph, a review or
    /// the review queue), the value the app diffs across a render into a nav
    /// request.
    pub(crate) fn nav_pos(&self) -> NavPos {
        let pos = NavPos::of(
            self.selected,
            self.graph_epic,
            self.queue.is_open().then(|| self.queue.scope()),
            self.review.card(),
        );
        // The list sits over the grid and under everything opened from it,
        // so it is the position only where the grid would otherwise be.
        if pos == NavPos::Board && self.list.is_open() {
            return NavPos::List;
        }
        pos
    }

    /// Decide which view this pass draws, before the keys, the UI tools,
    /// their availability and the overlays read it, and drop what has left
    /// the board on the way. In order: the queue retakes a snapshot a route
    /// asked for and follows a verdict that folded in; a graph, a review pane
    /// or a detail whose card has left is dropped; then the [`Settled`] view
    /// is stored, and, on the pass that [lands](NavPass::lands), an `X`/`C`
    /// composer or a notice whose view has gone is retired: a slide's other
    /// pass draws a view the user is leaving or passing over. Idempotent:
    /// [`run_view_keys`] runs it again after the tools, which can change the
    /// view. `now` is egui time, `pass` the nav pass drawing.
    pub(crate) fn settle_view(&mut self, view: &BoardView, now: f64, pass: NavPass) -> Settled {
        self.pass = pass;
        self.refresh_queue(view, now);
        self.follow_queue(view, now);
        // An epic that has left the board drops its graph back to the grid
        // rather than rendering an empty pane. Dropped unconditionally, unlike
        // the card selection below: a graph is only ever entered from an epic
        // already on this board, never minted by a deep link, so there is no
        // not-yet-folded-in case to wait for.
        if self
            .graph_epic
            .is_some_and(|epic| find_card(view, epic).is_none())
        {
            self.graph_epic = None;
            self.graph_scene_rect = None;
            self.graph_connecting = None;
        }
        // A card's review pane whose card has left falls back to its detail,
        // which the selection drop below drops in turn. The queue's card is a
        // snapshot, shown even once it has left.
        if self.queue.current().is_none()
            && self
                .review
                .card()
                .is_some_and(|card| find_card(view, card).is_none())
        {
            self.review.close();
        }
        // Only drop a selection whose card has actually *left* the board.
        // `detail_for` is set the first time the detail pane renders a card
        // and cleared when it closes, so `detail_for == selected` means we
        // have already seen this card here — it went away. A selection the
        // detail has never rendered is instead a card that hasn't folded in
        // *yet*: a fresh cross-app deep link, or a remote card still in
        // flight. Clearing that one would make the app's post-render nav diff
        // read Card→Board and emit a `Back` that pops a real global-history
        // entry (see `reconcile_nav`), snapping a just-opened deep link back to
        // the board. Holding it costs nothing — the grid draws underneath, and
        // the detail opens the frame the card lands. Either way the history
        // entry that named a card which left is the app's prune to remove, not
        // this drop's (see `nav::SeenCards`).
        if self
            .selected
            .is_some_and(|card| find_detail_card(view, card).is_none())
            && self.detail_for == self.selected
        {
            self.selected = None;
            self.detail_for = None;
        }
        self.settled = self.settled_of(view);
        if pass.lands() {
            self.retire_stale_reason();
            self.retire_stale_notice();
        }
        self.settled
    }

    /// Whether the pass drawing is the one that [lands](NavPass::lands):
    /// what the overlays, the tools and the latches act on.
    pub(crate) fn lands(&self) -> bool {
        self.pass.lands()
    }

    /// The view the state names now, in [`Settled`]'s precedence, without
    /// dropping anything: what the tool loops ask between tools, since a
    /// tool can change the view but never takes a card off the board.
    pub(crate) fn settled_of(&self, view: &BoardView) -> Settled {
        if let Some(epic) = self.graph_epic {
            return Settled::Graph(epic);
        }
        if let Some(card) = self.queue.current() {
            let scope = self.queue.scope();
            return Settled::Queue { card, scope };
        }
        if let Some(card) = self.review.card() {
            return Settled::Review(card);
        }
        if let Some(card) = self.selected {
            if find_detail_card(view, card).is_some() {
                return Settled::Detail(card);
            }
            return Settled::DetailPending(card);
        }
        if self.list.is_open() {
            return Settled::List;
        }
        Settled::Grid
    }

    /// The view the last [`settle_view`](Self::settle_view) or
    /// [`end_view_pass`] decided on.
    pub(crate) fn settled(&self) -> Settled {
        self.settled
    }

    /// Whether the cross-board issue list shows.
    pub fn list_open(&self) -> bool {
        self.list.is_open()
    }

    /// The card under the issue list's cursor, if any.
    pub(crate) fn list_cursor(&self) -> Option<NoteId> {
        self.list.cursor()
    }

    /// Move the issue list's cursor.
    pub(crate) fn move_list_cursor(&mut self, mv: cursor::CursorMove) {
        self.list.move_cursor(mv);
    }

    /// Where the issue list's cursor rests, card or group header.
    pub(crate) fn list_cursor_spot(&self) -> Option<&ListCursor> {
        self.list.cursor_spot()
    }

    /// Put the issue list's cursor back where `to` rests (a jump back), if
    /// the list still shows that row or header.
    pub(crate) fn restore_list_cursor(&mut self, to: &ListCursor) {
        self.list.restore_cursor(to);
    }

    /// Whether the issue list draws group headers for its fold and `]g`/`[g`
    /// keys.
    pub(crate) fn list_has_groups(&self) -> bool {
        self.list.has_groups()
    }

    /// Whether the issue list's `c` has a group to compose a card in.
    pub(crate) fn list_can_compose(&self) -> bool {
        self.list.can_compose()
    }

    /// Fold the issue list's groups (`za`, `zc`, `zo`, `zM`, `zR`).
    pub(crate) fn fold_list(&mut self, fold: ListFold) {
        self.list.fold(fold);
    }

    /// Change the issue list's tab, grouping, ordering or display, as its
    /// tabs and Display menu do (`gt`/`gT`, `go`, `gs`).
    pub(crate) fn lay_out_list(&mut self, change: &ListLayout) {
        self.list.apply_layout(change);
    }

    /// Step the issue list's cursor to the next or previous group header.
    pub(crate) fn step_list_group(&mut self, step: GroupStep) {
        self.list.step_group(step);
    }

    /// Whether the issue list's `J` (`Down`) or `K` (`Up`) has somewhere to
    /// move the cursor's card in work order.
    pub(crate) fn list_can_move(&self, dir: cursor::Vertical) -> bool {
        self.list.can_move(dir)
    }

    /// The work-order edit the issue list's `J` (`Down`) or `K` (`Up`)
    /// makes of the cursor's card on `view`, the board showing.
    pub(crate) fn move_list_card(
        &mut self,
        view: &BoardView,
        sources: &[BoardRef],
        dir: cursor::Vertical,
    ) -> Option<BoardAction> {
        self.list.move_cursor_card(sources, view, dir)
    }

    /// Open the issue list's composer in the cursor's group (`c`).
    pub(crate) fn compose_in_list_group(&mut self, view: &BoardView) {
        self.list.compose_at_cursor(view);
    }

    /// The issue list, for a test to set up and read.
    #[cfg(test)]
    pub(crate) fn list_mut(&mut self) -> &mut ListState {
        &mut self.list
    }

    /// The issue list, for a test to read.
    #[cfg(test)]
    pub(crate) fn list(&self) -> &ListState {
        &self.list
    }

    /// Seed whether the review queue shows, and over what, from the chrome
    /// global-history route this frame renders, the queue
    /// counterpart to [`set_graph_epic`](Self::set_graph_epic). The queue's
    /// snapshot and position are left alone when the scope is the one it was
    /// taken for, so back/forward onto its entry reopens it where it was left;
    /// another scope's entry retakes the snapshot (see
    /// [`ReviewQueue::set_open`]).
    pub(crate) fn set_queue_open(&mut self, scope: Option<QueueScope>) {
        self.queue.set_open(scope);
    }

    /// The review the open queue shows (its current card, newest record), or
    /// `None` when it's closed: what the review pane is seeded with under a
    /// queue route, which names no card itself.
    pub fn queue_review(&self) -> Option<ReviewTarget> {
        self.queue.target()
    }

    /// Open the review queue over `scope` — the board's In Review column, or
    /// an epic's In Review descendants — snapshotted now. With nothing in
    /// review the queue stays shut and the header says so for a few seconds
    /// instead (`now` is egui time); an epic's empty queue says so of the
    /// epic, and doesn't fall back to the board's.
    pub(crate) fn open_review_queue(&mut self, view: &BoardView, scope: QueueScope, now: f64) {
        if !self.snapshot_queue(view, scope) {
            self.set_notice(scope.empty_notice(), now);
        }
    }

    /// Open the queue over `scope`'s In Review cards as they are now, pointing
    /// the pane at the first. `false`, changing nothing, when there are none.
    fn snapshot_queue(&mut self, view: &BoardView, scope: QueueScope) -> bool {
        if !self.queue.start(view, scope, scope.snapshot(view)) {
            return false;
        }
        self.notice = None;
        self.review.seed(self.queue.target());
        true
    }

    /// Retake the queue's snapshot when a back/forward landed on a queue entry
    /// of another scope than the one it holds (see
    /// [`ReviewQueue::set_open`]). With nothing left in review there the queue
    /// closes, which the app's nav diff turns into a back off the entry, and
    /// says why. The notice goes up after the close, so it belongs to the view
    /// the back lands on rather than the entry it leaves (which
    /// [`retire_stale_notice`](Self::retire_stale_notice) would take it down
    /// with), and it's worded for that view: an epic that has left the board
    /// lands its queue on the grid, where "Nothing in review under this card"
    /// would be about a card that isn't there. Runs before the frame's keys.
    fn refresh_queue(&mut self, view: &BoardView, now: f64) {
        if !self.queue.needs_snapshot() {
            return;
        }
        let scope = self.queue.scope();
        if self.snapshot_queue(view, scope) {
            return;
        }
        let landed = self.close_queue(view);
        self.set_notice(landed.empty_notice(), now);
    }

    /// Step the review queue one card `step`'s way, pointing the pane at it.
    pub(crate) fn step_queue(&mut self, step: CardStep) {
        self.queue.step(step);
        self.review.seed(self.queue.target());
    }

    /// Leave the review queue: the board's for the grid, with the grid's
    /// cursor on the card the queue last showed; an epic's for the epic's
    /// detail it was opened from. A notice about the queue's card (no
    /// explainer) and an open `X` composer go with it.
    ///
    /// An epic archived while its queue was open lands on its detail all the
    /// same, which shows it archived. One that left the board otherwise
    /// (deleted, moved to another board) has no detail to land on, so its
    /// queue leaves as the board's does. Its detail entry under the queue went
    /// with it, pruned when it left (see `nav::DepartedCards`), so the back
    /// lands on the grid.
    ///
    /// Returns the scope of the view it lands on: the epic's, or the board's
    /// for the board's queue and for an epic's whose epic has gone.
    pub(crate) fn close_queue(&mut self, view: &BoardView) -> QueueScope {
        let card = self.queue.close();
        let epic = self.queue.scope().epic();
        let landed = match epic.filter(|&epic| find_detail_card(view, epic).is_some()) {
            // The epic is what the queue was opened from, and stays selected
            // underneath it.
            Some(epic) => {
                self.selected = Some(epic);
                QueueScope::Epic(epic)
            }
            // The board's queue, or an epic's whose epic has gone.
            None => {
                if epic.is_some() {
                    self.selected = None;
                }
                if let Some(card) = card {
                    self.set_cursor(card);
                }
                QueueScope::Board
            }
        };
        self.review.close();
        self.reason = None;
        self.notice = None;
        landed
    }

    /// Whether the review queue is showing.
    #[cfg(test)]
    pub(crate) fn queue_open(&self) -> bool {
        self.queue.is_open()
    }

    /// The card whose detail is currently open, if any.
    ///
    /// The app diffs this against the [`selection it seeded from the nav
    /// route`](Self::set_selected) after a render pass to turn a board↔card
    /// transition the UI made (a card click, a detail close, a subissue swap) into
    /// a chrome global-history request — see [`crate::Headway`].
    pub fn selected(&self) -> Option<NoteId> {
        self.selected
    }

    /// Seed which card's detail is open from the chrome global-history route this
    /// frame renders, making the nav stack — not this transient view-state — the
    /// source of truth for board-vs-card. Called at the top of each render pass so
    /// a global back/forward/jump is reflected before the board draws; the UI may
    /// then mutate the selection (a click, a close), and the app diffs the result
    /// back into a nav request.
    pub fn set_selected(&mut self, selected: Option<NoteId>) {
        if self.selected != selected {
            self.detail_field_focused = false;
        }
        self.selected = selected;
    }

    /// The card holding the board grid's keyboard cursor, if any.
    pub fn cursor(&self) -> Option<NoteId> {
        self.cursor
    }

    /// Put the keyboard cursor on `id` and scroll its card into view on the next
    /// grid render.
    pub(crate) fn set_cursor(&mut self, id: NoteId) {
        self.cursor = Some(id);
        self.scroll_to_cursor = true;
    }

    /// Take the keyboard cursor off the board.
    pub(crate) fn clear_cursor(&mut self) {
        self.cursor = None;
    }

    /// Note the cards that left the board since last frame (archived,
    /// deleted, moved to another board, here or elsewhere; see
    /// `nav::SeenCards`). A cursor on one of them steps off it the next time
    /// the grid draws ([`follow_cursor`](Self::follow_cursor)).
    pub(crate) fn note_departed(&mut self, departed: &[NoteId]) {
        if let Some(cursor) = self.cursor.filter(|c| departed.contains(c)) {
            self.cursor_left = Some(cursor);
        }
    }

    /// Follow a board edit folding in under the grid's cursor, before the
    /// grid's tools run. Off a card that has left (`a`, from here or
    /// anywhere) to the card now in its slot, else the one above it, else
    /// nowhere, so `a a a` triages a column top to bottom; and back into view
    /// after one that moved (`H L J K`, a move from anywhere). The keys'
    /// board edits are chrome's keymap's data tools, which change the board
    /// and not the view, so the view follows them here as they land.
    pub(crate) fn follow_cursor(&mut self, view: &BoardView, filter: &ViewFilter) {
        let slot = self
            .cursor_slot
            .filter(|(card, _)| self.cursor == Some(*card));
        if let Some(gone) = self.cursor_left.take()
            && self.cursor == Some(gone)
        {
            let next = slot.and_then(|(_, at)| cursor::successor(view, filter, at));
            match next {
                Some(next) => self.set_cursor(next),
                None => self.clear_cursor(),
            }
            return;
        }
        let Some((card, was)) = slot else {
            return;
        };
        let moved = cursor::locate(view, filter, card)
            .is_some_and(|now| (now.col, now.vis) != (was.col, was.vis));
        if moved {
            self.scroll_to_cursor = true;
        }
    }

    /// Latch the cursor card's grid slot as a grid pass ends.
    pub(crate) fn latch_cursor_slot(&mut self, view: &BoardView, filter: &ViewFilter) {
        self.cursor_slot = self
            .cursor
            .and_then(|card| Some((card, cursor::locate(view, filter, card)?)));
    }

    /// Follow a verdict on the review queue's card folding in: once the card
    /// it showed in In Review last pass has left the column (`D`, `a`, from
    /// here or anywhere), step the queue on, as a verdict always has. Runs
    /// before the queue's tools; `X` steps the queue on itself.
    fn follow_queue(&mut self, view: &BoardView, now: f64) {
        let current = self.queue.current();
        let left = current.is_some_and(|card| !review::in_review(view, card));
        if left && current == self.queue_in_review {
            self.advance_queue(view, now);
        }
        self.queue_in_review = self
            .queue
            .current()
            .filter(|&card| review::in_review(view, card));
    }

    /// Latch, as the pass ends, the card chrome's keymap edits next pass:
    /// the [view in front](ui_tools::key_view)'s current card, the grid's
    /// cursor only where the grid drew it, and only a card on the board;
    /// the issue list's cursor row on whichever board it's on.
    /// Whether it has a parent is latched with it.
    pub(crate) fn latch_current_ref(&mut self, view: &BoardView) {
        let at = ui_tools::key_view(self);
        // The list's card is its cursor row's, on whichever board that is,
        // and has no parent to open (`g p` isn't offered there).
        if at == Some(KeyView::List) {
            self.parented = None;
            self.current_ref
                .latch_ref(self.list.cursor(), self.list.cursor_ref());
            return;
        }
        let found = at
            .and_then(|at| match at {
                KeyView::Grid => self
                    .cursor_slot
                    .map(|(card, _)| card)
                    .filter(|&card| self.cursor == Some(card)),
                at => ui_tools::current_card(self, at),
            })
            .and_then(|card| find_card(view, card));
        self.parented = found
            .as_ref()
            .filter(|found| found.card.parent.is_some())
            .map(|found| found.card.id);
        self.current_ref
            .latch(&view.id, found.map(|found| found.card.id));
    }

    /// Take the [`Arrival`] waiting on the detail of a card `view` has: the
    /// list opened it, on this board, and its key can run now. One whose card
    /// isn't the detail's any more (it was left before the card folded in)
    /// is dropped; one whose card hasn't folded in yet waits on.
    pub(crate) fn take_arrival(&mut self, view: &BoardView) -> Option<Arrival> {
        let arrival = self.arrival.take()?;
        if self.selected != Some(arrival.card) {
            return None;
        }
        if find_card(view, arrival.card).is_none() {
            self.arrival = Some(arrival);
            return None;
        }
        Some(arrival)
    }

    /// Forget the current card: no board is drawn to edit, and nothing
    /// settled over the grid for the keys to read.
    pub(crate) fn clear_current_ref(&mut self) {
        self.current_ref.latch("", None);
        self.parented = None;
        self.settled = Settled::Grid;
    }

    /// Whether `card` is the current card as last latched, and has a parent.
    /// Asked by [`ui_tools::available`] with the view's current card, so a
    /// card the view moved to since the latch waits for the next pass.
    pub(crate) fn has_parent(&self, card: NoteId) -> bool {
        self.parented == Some(card)
    }

    /// The current card's `headway:<board>/<word-id>`, as last latched.
    pub(crate) fn current_ref(&self) -> Option<&str> {
        self.current_ref.get()
    }

    /// Open the "add card" composer at the foot of column `col`, empty and
    /// focused. Shared by the column's "+ Add card" button and the `c` key.
    pub(crate) fn open_add_card(&mut self, col: usize) {
        self.edit = InlineEdit::AddCard(col);
        self.edit_text.clear();
        self.focus_edit = true;
    }

    /// Whether a board-level overlay owns the keyboard: an inline editor (card
    /// composer, column rename, new column/board), the archived sheet, the
    /// board picker, the `X` composer, or the review queue (whose keys are its own scopes').
    pub(crate) fn keys_blocked(&self) -> bool {
        self.edit != InlineEdit::None
            || self.showing_archived
            || self.picker.is_open()
            || self.reason.is_some()
            || self.queue.is_open()
    }

    /// Reset the [`grid_menu_open`](Self::grid_menu_open) latch as a render
    /// pass starts, for the menus still open to set again as they draw.
    pub(crate) fn reset_grid_menu_open(&mut self) {
        self.grid_menu_open = false;
    }

    /// Whether one of the grid's drop-down menus was open as the last render
    /// pass drew, for the key scopes chrome asks for before this pass renders.
    pub(crate) fn grid_menu_open(&self) -> bool {
        self.grid_menu_open
    }

    /// Open the `gb` board picker over the grid.
    pub(crate) fn open_board_picker(&mut self) {
        self.picker.open();
    }

    /// Whether the `gb` board picker is open.
    #[cfg(test)]
    pub(crate) fn board_picker_open(&self) -> bool {
        self.picker.is_open()
    }

    /// Latch, as the grid draws, whether `boards` lists a board other than
    /// `view`'s, for `]b`/`[b`'s availability next pass.
    pub(crate) fn latch_other_boards(&mut self, view: &BoardView, boards: &[BoardSummary]) {
        self.other_boards = has_other_board(view, boards);
    }

    /// Whether the grid last drew with another board to step to.
    pub(crate) fn other_boards(&self) -> bool {
        self.other_boards
    }

    /// Queue a UI tool for the next render pass to run where its key would.
    pub(crate) fn queue_tool(&mut self, tool: HeadwayUiTool) {
        self.queued_tools.push(tool);
    }

    /// Whether any UI tool is waiting for this pass.
    pub(crate) fn has_queued_tools(&self) -> bool {
        !self.queued_tools.is_empty()
    }

    /// Take the oldest queued UI tool, if any. None on a pass that doesn't
    /// [land](Self::lands): the tools wait for the view they're for.
    pub(crate) fn next_queued_tool(&mut self) -> Option<HeadwayUiTool> {
        if !self.lands() {
            return None;
        }
        (!self.queued_tools.is_empty()).then(|| self.queued_tools.remove(0))
    }

    /// Drop the queued UI tools no view ran this pass: one the graph, an
    /// open editor or the `X` composer had no use for, or one after a tool
    /// that changed the view. A tool runs on the pass after its call or not
    /// at all, never on some later, unrelated frame.
    pub(crate) fn drop_queued_tools(&mut self) {
        if !self.queued_tools.is_empty() {
            tracing::debug!(
                "headway: {} UI tool(s) had nothing to act on",
                self.queued_tools.len()
            );
            self.queued_tools.clear();
        }
    }
}

/// A card's on-screen placement last frame: its screen rect and which column it
/// sat in. Used to detect cross-column jumps (drags, detail-sheet moves, or a
/// `nd headway move` arriving over the relay) and seed the slide animation.
///
/// The column is identified by a hash of its stable id, not its index: indices
/// shift when columns are reordered or removed, which would otherwise read as
/// every card in the board jumping at once.
#[derive(Clone, Copy)]
struct CardPos {
    rect: egui::Rect,
    col: egui::Id,
}

/// The board's inline text editors are mutually exclusive — you can only be
/// composing a card, renaming a column, adding a column, or naming a new board at
/// any one moment — so they share [`BoardUiState::edit_text`] and
/// [`BoardUiState::focus_edit`] and this enum tracks which (if any) is live.
#[derive(Default, PartialEq, Eq)]
enum InlineEdit {
    /// No inline editor open.
    #[default]
    None,
    /// Composing a new card in the column at this index.
    AddCard(usize),
    /// Renaming the column at this index.
    RenameColumn(usize),
    /// Composing a new column.
    AddColumn,
    /// Naming a new board in the switcher.
    NewBoard,
    /// Confirming the active board's deletion in the switcher.
    DeleteBoard,
    /// Setting (or clearing) the active board's emoji in the switcher.
    BoardEmoji,
}

/// Something the board UI asks of the app, which only the app can do: it
/// needs the signing key, the other boards' folds, or another app. Raised into
/// [`BoardUiState::effects`] and drained by the app after the frame's render.
///
/// A board edit is not one of these: [`board_ui`] returns that as its
/// [`BoardAction`], and an edit left for the next frame (an `X`'s move) waits in
/// `follow_up`, since it goes out the same way the next frame's edit does.
pub enum BoardEffect {
    /// Switch to another board, or create one.
    Nav(BoardNav),
    /// Move a card to another board, or link it onto one.
    CardMove(CardBoardMove),
    /// Open a reference — a card's agentium session, from `s`/`S` or the
    /// review header's button — in the app that owns it, as an
    /// [`AppAction::Open`](notedeck::AppAction::Open).
    Open(notedeck::OpenUri),
    /// Persist an edit to the account's saved list views, made on the
    /// list's view tabs (the tabs already show it).
    View(ViewEdit),
}

/// An edit to the account's saved list views, raised as a
/// [`BoardEffect::View`] for the app to sign and store
/// ([`headway::views::save_view`]/[`delete_view`](headway::views::delete_view)).
pub enum ViewEdit {
    /// Save this view: new, changed or renamed.
    Save(headway::views::SavedView),
    /// Delete the view with this slug.
    Delete(String),
}

/// A request from the board switcher, raised as a [`BoardEffect::Nav`] for the
/// app to act on. Switching, creating and deleting are mutually exclusive, so
/// one enum models the request rather than a clutch of `Option`s.
pub enum BoardNav {
    /// Switch the active board to this coordinate (owner + slug), so a joined
    /// board owned by a co-member selects distinctly from one of yours.
    Switch(event::BoardCoord),
    /// Create (seed) a new board with this display title, then switch to it.
    Create(String),
    /// Delete the board at this coordinate — the active one, which the switcher
    /// offers to delete only when the account owns it and has another board to
    /// land on — then switch to another board. A reversible tombstone; see
    /// [`BoardAction::DeleteBoard`].
    Delete(event::BoardCoord),
}

/// Whether a cross-board card request relocates the card or shares it.
#[derive(Clone, Copy, Debug)]
pub enum CardBoardOp {
    /// Relocate the card to the target board (remove it from the current one).
    Move,
    /// Also place the card on the target board, keeping it on the current one —
    /// membership is placement-driven, so the same issue lives on both.
    Link,
}

/// A cross-board card request raised from a card's context menu, as a
/// [`BoardEffect::CardMove`] for the app to act on. The `card` moves to (or is
/// linked onto) the board with slug `to_board`.
pub struct CardBoardMove {
    pub card: NoteId,
    pub to_board: String,
    pub op: CardBoardOp,
}

/// How the detail sheet shows an editable field (title or description): the
/// finished, read-only render or its raw text editor. The states are mutually
/// exclusive and the one-shot focus grab only has meaning while editing, so an
/// enum models it more honestly than a pair of bools.
#[derive(Default, PartialEq, Eq)]
enum EditMode {
    /// The read-only render — a heading for the title, markdown for the
    /// description — with an affordance to switch into the editor.
    #[default]
    Rendered,
    /// The raw text editor. `focus` requests a one-shot keyboard-focus grab on
    /// the frame the editor opens.
    Editing { focus: bool },
}

/// Pick the opening mode for an editable field: blank fields drop straight into
/// the editor (nothing to render), populated ones show their render first.
fn seed_edit_mode(text: &str) -> EditMode {
    if text.trim().is_empty() {
        EditMode::Editing { focus: false }
    } else {
        EditMode::Rendered
    }
}

/// Render the board (header, columns, the add-column affordance and the floating
/// card detail sheet) and return the edit the user made this frame, if any —
/// or, on a frame that made none, one an earlier frame left
/// ([`BoardUiState::take_follow_up`]).
///
/// `lists` is every board the issue list reads, gathered by the app only
/// while the list shows (empty otherwise).
#[allow(clippy::too_many_arguments)]
pub(crate) fn board_ui(
    ui: &mut egui::Ui,
    theme: &ColorTheme,
    app_ctx: &mut notedeck::AppContext,
    view: &BoardView,
    boards: &[BoardSummary],
    lists: &[BoardRef],
    sync: SyncStatus,
    state: &mut BoardUiState,
) -> Option<BoardAction> {
    // During a slide the chrome draws two views a frame; only the one it
    // lands on acts.
    let pass = app_ctx.navigator.pass();
    let landed = state.settled;
    // While the composer is open no view takes tools, so at most one of them
    // edits.
    let ran_tools = pass.lands() && state.has_queued_tools();
    let keyed = run_view_keys(ui.ctx(), view, state, pass);
    if keyed.is_some() || ran_tools {
        // The next card, and an `X`'s follow-up move, want a frame.
        ui.ctx().request_repaint();
    }
    let action = board_pane_ui(ui, theme, app_ctx, view, boards, lists, sync, state);
    if pass.lands() {
        end_view_pass(view, state);
    } else {
        // The keys chrome asks about before the next pass are the landing
        // view's, so this pass's view goes as it ends.
        state.settled = landed;
    }
    // A key swallowed the frame's keys, so the pane's edit could only be a
    // drop landing in the same frame; the key wins, as it does over a drop in
    // the grid.
    keyed.or(action).or_else(|| state.take_follow_up())
}

/// What [`board_ui`] runs before the pane lays out: the grid's menus reset to
/// re-latch as they draw, the view [settled](BoardUiState::settle_view), the
/// `X`/`C` composer's keys, then the UI tools chrome's keymap called for the
/// queue, a review pane or the detail ([`keys::pane_tools`]), and the view
/// settled again, since a tool can leave its view. Running before anything
/// lays out means one that leaves its view (`q`, a verdict on the queue's
/// last card, Enter onto the card) has the view it lands on draw this same
/// frame rather than a blank one. (The grid's and the list's tools run as they
/// lay out, in the pane.) Returns the first edit they made.
///
/// On a `pass` that doesn't [land](NavPass::lands) only the view settles: the
/// keys and tools wait for the pass that does.
pub(crate) fn run_view_keys(
    ctx: &egui::Context,
    view: &BoardView,
    state: &mut BoardUiState,
    pass: NavPass,
) -> Option<BoardAction> {
    let now = ctx.input(|i| i.time);
    if !pass.lands() {
        state.settle_view(view, now, pass);
        return None;
    }
    state.reset_grid_menu_open();
    state.settle_view(view, now, pass);
    let keyed = keys::reason_keys(ctx, view, state);
    let keyed = keyed.or(keys::pane_tools(ctx, view, state));
    state.settle_view(view, now, pass);
    keyed
}

/// What [`board_ui`] runs as a pass that [lands](NavPass::lands) finishes:
/// the tools no view ran are dropped, and the view the pane left (a click may
/// have opened a card, a list row a card on another board) and its current
/// card are latched for the keys chrome asks about before the next pass. Nothing is dropped here:
/// a card the pane opened that isn't on this board is the next pass's to
/// hold or drop, once the board it asked for has switched in.
pub(crate) fn end_view_pass(view: &BoardView, state: &mut BoardUiState) {
    state.drop_queued_tools();
    state.settled = state.settled_of(view);
    state.latch_current_ref(view);
}

/// [`board_ui`]'s body: whichever pane the state names, and its edit.
#[allow(clippy::too_many_arguments)]
fn board_pane_ui(
    ui: &mut egui::Ui,
    theme: &ColorTheme,
    app_ctx: &mut notedeck::AppContext,
    view: &BoardView,
    boards: &[BoardSummary],
    lists: &[BoardRef],
    sync: SyncStatus,
    state: &mut BoardUiState,
) -> Option<BoardAction> {
    // Each view draws an open `X` composer's bar across its top: here, after
    // the pane keys that may have opened it; the grid's after its own keys.
    // (A composer only stays open in the view it was asked in.)
    match state.settled {
        // A dependency-graph view takes over the whole pane like the detail
        // screen, and wins over it while open (an epic's graph is entered from
        // that epic's detail, which stays selected underneath).
        Settled::Graph(_) => return graph_view_ui(ui, theme, view, state),
        // The review queue draws the review pane over its current card (its
        // keys ran in `run_view_keys`, as the plain pane's and the detail's
        // did).
        Settled::Queue { card, .. } => {
            reason_bar_ui(ui, theme, state);
            return review_queue_ui(ui, theme, app_ctx, view, card, state);
        }
        // A card's review pane takes over the pane the same way, entered from
        // (and drawn over) that card's detail.
        Settled::Review(card) => {
            let FoundCard { col, card } = find_card(view, card)?;
            reason_bar_ui(ui, theme, state);
            return review_pane_ui(ui, theme, app_ctx, view, col, card, state);
        }
        // A selected card takes over the whole view as a full-pane detail
        // screen, replacing the board grid until dismissed (back / ✕ /
        // Escape). An archived card's detail opens too, read-mostly with a
        // Restore banner.
        Settled::Detail(_) => {
            let mut action: Option<BoardAction> = None;
            reason_bar_ui(ui, theme, state);
            card_detail_pane_ui(ui, theme, app_ctx, view, state, &mut action);
            return action;
        }
        // The issue list takes the grid's place while it's open, and draws
        // under a card opened from it that hasn't folded in yet.
        Settled::List => return list_view_ui(ui, theme, view, lists, state),
        Settled::DetailPending(_) if state.list.is_open() => {
            return list_view_ui(ui, theme, view, lists, state);
        }
        // The grid draws under a pending card too, its tools held off.
        Settled::DetailPending(_) | Settled::Grid => {}
    }

    // Parsed once per frame from the persisted query; reflects the prior
    // frame's keystroke, which is imperceptible in an immediate-mode UI.
    // Bundled with the view options into the single grid-visibility predicate
    // the keymap, the header and the columns share. Owned, so it doesn't hold
    // `state` borrowed.
    let filter = parse_board_filter(&state.filter, view, state.hide_subissues);
    let view_filter = ViewFilter {
        view,
        filter: &filter,
    };

    // The cursor follows a board edit that folded in since the grid last
    // drew: chrome's keymap made `a`, `D` and `H L J K` as data tools.
    state.follow_cursor(view, &view_filter);
    // The grid's UI tools (j/k/h/l, gg/G, c, /, Esc and the card actions,
    // through chrome's keymap). Only the grid reaches here — the graph, the
    // review panes and the detail returned above, and under a pending card
    // the tools hold off — and they run before any
    // grid widget lays out, so a field that `c` or `/` focuses lays out
    // focused this frame (chrome swallowed the key, so it types nothing).
    // Chrome's keymap stands down during a drag, but should a tool and a drop
    // below ever land in one frame, the drop overwrites it.
    state.latch_other_boards(view, boards);
    let mut action: Option<BoardAction> =
        keys::grid_tools(ui.ctx(), view, &view_filter, boards, state);
    // Drawn after the keys, so a grid `X` shows its composer this frame.
    reason_bar_ui(ui, theme, state);
    // The card a click landed on this frame; opens the detail view next frame.
    let mut clicked: Option<NoteId> = None;

    // Latch this pass's scroll-to-cursor request, so it fires on at most one
    // grid render whether or not the cursor card is drawn.
    state.scroll_this_frame = std::mem::take(&mut state.scroll_to_cursor);

    // Kick off (and retire) slide animations for any card that changed columns
    // since last frame. This reads last frame's placements, so afterwards we can
    // clear them (keeping the map's capacity) and let the card renderers refill
    // `card_pos` with this frame's rects as they go.
    start_move_anims(ui.ctx(), view, state);
    state.card_pos.clear();

    egui::Frame::new()
        .inner_margin(egui::Margin::same(SPACING_LG as i8))
        .show(ui, |ui| {
            // Board switcher: the active board's title as a dropdown listing the
            // account's other boards, plus a "+ New board" composer and — on a
            // board this account owns, when it has another to land on — a
            // "Delete board…" entry.
            let owned = app_ctx.accounts.selected_filled().is_some()
                && &view.author == app_ctx.accounts.selected_account_pubkey().bytes();
            let edits = SwitcherEdits {
                owned,
                deletable: owned
                    && boards
                        .iter()
                        .any(|b| b.id != view.id || b.owner != view.author),
            };
            board_switcher(ui, theme, view, boards, edits, state);
            ui.add_space(SPACING_SM);

            // Board header: how many cards it holds, or — when narrowed — how many
            // of them are showing.
            let total: usize = view.columns.iter().map(|c| c.cards.len()).sum();
            let shown = view
                .columns
                .iter()
                .map(|col| {
                    col.cards
                        .iter()
                        .filter(|c| view_filter.shows(col, c))
                        .count()
                })
                .sum::<usize>();
            let lands = state.lands();
            ui.horizontal(|ui| {
                // Sync affordance: is this board reaching a private relay?
                sync_indicator(ui, theme, sync);
                ui.add_space(SPACING_MD);
                // A narrowed board wears a prominent "Filtered" pill (click to
                // clear); an unnarrowed one just states its size, muted.
                if view_filter.is_active() {
                    if filtered_badge(ui, theme, shown, total).clicked() {
                        state.filter.clear();
                        state.hide_subissues = false;
                    }
                } else {
                    ui.label(
                        egui::RichText::new(format!(
                            "{total} card{} · {} columns",
                            if total == 1 { "" } else { "s" },
                            view.columns.len()
                        ))
                        .color(theme.text_muted),
                    );
                }
                notice_ui(ui, theme, &mut state.notice, lands);
                // The archived entry point only appears when there's something
                // behind it, so the header stays quiet on a fresh board.
                if !view.archived.is_empty() {
                    ui.add_space(SPACING_SM);
                    let label =
                        egui::RichText::new(format!("View archived ({})", view.archived.len()))
                            .color(theme.text_muted);
                    if ui
                        .add(egui::Button::new(label).fill(egui::Color32::TRANSPARENT))
                        .clicked()
                    {
                        state.showing_archived = true;
                    }
                }
                // View menu + filter field, right-aligned. Packs from the right so
                // the clear affordance trails the input and the View menu leads it.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !state.filter.is_empty()
                        && ui
                            .add(egui::Button::new("✕").frame(false))
                            .on_hover_text("Clear filter")
                            .clicked()
                    {
                        state.filter.clear();
                    }
                    // Pin a stable id: the ✕ button is only laid out when the
                    // filter is non-empty, and in this right_to_left layout it
                    // sits ahead of the field. Without a fixed id, typing the
                    // first character inserts that button and shifts egui's
                    // auto-generated id for the field, so it loses focus.
                    let field = egui::TextEdit::singleline(&mut state.filter)
                        .id(filter_field_id())
                        .desired_width(220.0)
                        .hint_text("Filter… e.g. label:bug perf");
                    // A pasted reference to a card on another board switches
                    // to that board (see [`filter_ref_jump`]).
                    // `is:archived` takes the query to the archived sheet
                    // (see [`filter_archived_jump`]).
                    if ui.add(field).changed() {
                        filter_ref_jump(view, boards, state);
                        filter_archived_jump(state);
                    }
                    ui.add_space(SPACING_SM);
                    view_options_menu(ui, theme, view, state);
                });
            });
            ui.add_space(SPACING_SM);
            ui.separator();
            ui.add_space(SPACING_MD);

            egui::ScrollArea::horizontal()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = SPACING_MD;
                        for col_idx in 0..view.columns.len() {
                            column_ui(
                                ui,
                                theme,
                                view,
                                boards,
                                state,
                                &view_filter,
                                col_idx,
                                &mut action,
                                &mut clicked,
                            );
                        }
                        add_column_ui(ui, theme, state, &mut action);
                    });
                });
        });

    if let Some(card_id) = clicked {
        state.selected = Some(card_id);
        // The clicked card also takes the cursor (no scroll: it's already on
        // screen), so coming back from its detail shows where you were.
        state.cursor = Some(card_id);
    }

    // Archived-cards sheet floats above the board.
    archived_sheet_ui(ui, theme, view, state, &mut action);
    // So does the `gb` board picker.
    board_picker::board_picker_ui(ui, theme, view, boards, state);
    state.latch_cursor_slot(view, &view_filter);

    action
}

/// Render the board chrome around a board whose contents haven't folded yet: the
/// switcher plus `message`, and nothing else.
///
/// This is what a not-yet-folded board shows instead of a full-pane message. The
/// distinction matters: a full-pane message takes the switcher away with it, so a
/// board that never folds (a shared board whose definition hasn't arrived, or
/// won't) strands the app with no way to reach another board or make a new one.
/// Here the switcher — the escape hatch — stays live while the board itself is
/// still empty.
///
/// Deliberately no editing affordances: every board-level edit republishes the
/// board definition derived from the view it was given, so an edit made against
/// the placeholder would clobber the real definition once it folds in.
pub fn unfolded_board_ui(
    ui: &mut egui::Ui,
    theme: &ColorTheme,
    view: &BoardView,
    boards: &[BoardSummary],
    state: &mut BoardUiState,
    message: &str,
) {
    // No board, so no view a UI tool could act on, nor a card to edit.
    state.drop_queued_tools();
    state.clear_current_ref();
    egui::Frame::new()
        .inner_margin(egui::Margin::same(SPACING_LG as i8))
        .show(ui, |ui| {
            board_switcher(ui, theme, view, boards, SwitcherEdits::default(), state);
            ui.add_space(SPACING_SM);
            ui.label(egui::RichText::new(message).color(theme.text_muted));
        });
}

/// A centered, muted message shown when there's no board to render yet.
pub fn empty_state(ui: &mut egui::Ui, theme: &ColorTheme, message: &str) {
    egui::Frame::new()
        .inner_margin(egui::Margin::same(SPACING_LG as i8))
        .show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(SPACING_LG * 2.0);
                ui.heading("Headway");
                ui.add_space(SPACING_SM);
                ui.label(egui::RichText::new(message).color(theme.text_muted));
            });
        });
}

/// The [`QueueNotice`] showing, for [`NOTICE_SECS`] seconds after it went up,
/// on the pass that [`lands`](BoardUiState::lands): by then
/// [`retire_stale_notice`](BoardUiState::retire_stale_notice) has taken down
/// one about another view. Schedules the frame that takes it down.
fn notice_ui(ui: &mut egui::Ui, theme: &ColorTheme, notice: &mut Option<Notice>, lands: bool) {
    let Some(up) = notice else {
        return;
    };
    if !lands {
        return;
    }
    let left = NOTICE_SECS - (ui.input(|i| i.time) - up.at);
    if left <= 0.0 {
        *notice = None;
        return;
    }
    let shown = up.what;
    ui.add_space(SPACING_SM);
    ui.label(egui::RichText::new(shown.text()).color(theme.warning));
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_secs_f64(left));
}

/// A card [`find_card`] found on the board, with the column it sits in.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FoundCard<'a> {
    /// Index of the card's column in `view.columns`.
    pub col: usize,
    /// The card.
    pub card: &'a CardView,
}

/// Find a card the detail can open: a live card, with its column, or an
/// archived one, with none ([`event::ResolvedCard::column`]). The detail's own
/// lookup; everything that needs a column (moves, steps, the review pane,
/// the graph) asks [`find_card`], which keeps to live cards.
pub(crate) fn find_detail_card(view: &BoardView, card: NoteId) -> Option<event::ResolvedCard<'_>> {
    event::card_with_column_in_board(view, card.bytes())
}

/// Find a live card on the board's columns. Archived cards aren't found
/// (see [`find_detail_card`]).
pub(crate) fn find_card(view: &BoardView, card: NoteId) -> Option<FoundCard<'_>> {
    view.columns.iter().enumerate().find_map(|(col, column)| {
        let card = column.cards.iter().find(|c| c.id == card)?;
        Some(FoundCard { col, card })
    })
}

/// The title of a card on this board, snapshotted for a global-history entry's
/// label when the app pushes a [`Card`](crate::nav::HeadwayRoute::Card) route
/// (see [`crate::Headway`]). `None` when the card isn't on the folded view — the
/// dropdown then falls back to the app label.
pub(crate) fn card_title(view: &BoardView, card: NoteId) -> Option<String> {
    find_detail_card(view, card).map(|found| found.card.title.clone())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Make `child` a subissue of `parent` on `view`, last in its work-order.
    /// Shared with [`crate::keys`]'s and the review queue's tests.
    pub(crate) fn link(view: &mut BoardView, parent: NoteId, child: NoteId) {
        for card in view.columns.iter_mut().flat_map(|c| c.cards.iter_mut()) {
            if card.id == child {
                card.parent = Some(parent);
            }
            if card.id == parent {
                card.subissues.push(headway::event::SubissueView {
                    id: child,
                    title: String::new(),
                    column: None,
                    done: false,
                    archived: false,
                    seq: None,
                });
            }
        }
    }

    /// A bare card with a zero id and the given text, for tests that only care
    /// about its searchable fields. Shared with [`crate::cursor`]'s tests.
    pub(crate) fn card(title: &str, description: &str, labels: &[&str]) -> CardView {
        CardView {
            id: NoteId::new([0u8; 32]),
            author: [0u8; 32],
            title: title.to_string(),
            description: description.to_string(),
            description_attachments: Vec::new(),
            labels: labels.iter().map(|l| l.to_string()).collect(),
            priority: headway::event::Priority::None,
            due: None,
            estimate: None,
            rank: String::new(),
            seq: None,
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
        }
    }

    /// Board slug used by tests that don't care about reference parsing.
    pub(crate) const BOARD: &str = "headway";

    use crate::cursor::tests::{grid, id};

    /// Take `card` off `view`'s columns, as an archive or a delete folding in
    /// does to [`find_card`].
    fn remove(view: &mut BoardView, card: NoteId) {
        for column in &mut view.columns {
            column.cards.retain(|c| c.id != card);
        }
    }

    /// A graph whose epic has left settles back to the grid, its pan and
    /// zoom dropped, before any key reads the view.
    #[test]
    fn settle_view_drops_a_gone_graph_epic() {
        let mut view = grid();
        let mut state = BoardUiState::default();
        state.open_graph(id(5));
        assert_eq!(
            state.settle_view(&view, 0.0, NavPass::Settled),
            Settled::Graph(id(5))
        );
        state.graph_scene_rect = Some(egui::Rect::EVERYTHING);

        remove(&mut view, id(5));
        assert_eq!(
            state.settle_view(&view, 0.0, NavPass::Settled),
            Settled::Grid
        );
        assert_eq!(state.graph_epic(), None);
        assert_eq!(state.graph_scene_rect, None);
        assert_eq!(ui_tools::key_view(&state), Some(KeyView::Grid));
    }

    /// A review pane whose card has left falls back to the detail beneath,
    /// and the detail, having drawn the card, drops it in turn: the grid.
    #[test]
    fn settle_view_drops_a_gone_review_card_and_its_drawn_detail() {
        let mut view = grid();
        let mut state = BoardUiState::default();
        state.set_selected(Some(id(5)));
        // As the detail draws it.
        state.detail_for = Some(id(5));
        state.set_review(Some(ReviewTarget {
            card: id(5),
            record: None,
        }));
        assert_eq!(
            state.settle_view(&view, 0.0, NavPass::Settled),
            Settled::Review(id(5))
        );

        remove(&mut view, id(5));
        assert_eq!(
            state.settle_view(&view, 0.0, NavPass::Settled),
            Settled::Grid
        );
        assert_eq!(state.review_card(), None);
        assert_eq!(state.selected(), None);
        assert_eq!(state.detail_for, None);
    }

    /// A selection the detail never drew is a card still folding in (a fresh
    /// deep link): it holds, the grid draws under it, and no key or tool
    /// reaches it until it lands. Today's `e` would say it's available and
    /// then drop the tool.
    #[test]
    fn settle_view_holds_an_unfolded_selection_without_keys() {
        let mut view = grid();
        let landed = view.columns[2].cards.pop().expect("card 6");
        let mut state = BoardUiState::default();
        state.set_selected(Some(id(6)));

        assert_eq!(
            state.settle_view(&view, 0.0, NavPass::Settled),
            Settled::DetailPending(id(6))
        );
        assert_eq!(state.selected(), Some(id(6)), "held");
        assert_eq!(state.settled().pos(), NavPos::Card(id(6)));
        assert_eq!(state.nav_pos(), state.settled().pos(), "no nav diff");
        assert_eq!(ui_tools::key_view(&state), None);
        assert!(ui_tools::key_scopes(&state).is_empty());
        assert!(!ui_tools::available(&state, ui_tools::OPEN_EXPLAINER));

        view.columns[2].cards.push(landed);
        assert_eq!(
            state.settle_view(&view, 0.0, NavPass::Settled),
            Settled::Detail(id(6))
        );
        assert!(ui_tools::available(&state, ui_tools::OPEN_EXPLAINER));
    }

    /// A notice on the grid survives a back that lands, for a pass, on the
    /// detail entry of a card that has left: the retire looks at the view
    /// settled after the drop, the grid, not at the gone card's detail.
    #[test]
    fn a_notice_survives_a_pass_on_a_gone_cards_entry() {
        let mut view = grid();
        let mut state = BoardUiState::default();
        state.settle_view(&view, 0.0, NavPass::Settled);
        state.set_notice(QueueNotice::QueueDone, 0.0);
        assert_eq!(state.notice(), Some(QueueNotice::QueueDone));

        // The epic the queue was over has left; the route seeds its detail
        // entry, drawn before, for one pass.
        remove(&mut view, id(5));
        state.set_selected(Some(id(5)));
        state.detail_for = Some(id(5));
        assert_eq!(
            state.settle_view(&view, 0.0, NavPass::Settled),
            Settled::Grid
        );
        assert_eq!(state.notice(), Some(QueueNotice::QueueDone));
    }

    /// A slide draws two views a frame. The one it doesn't land on never
    /// takes the notice down, nor runs a tool; the one it lands on does both.
    #[test]
    fn only_the_landing_pass_retires_the_notice_and_runs_tools() {
        let view = grid();
        let mut state = BoardUiState::default();
        state.settle_view(&view, 0.0, NavPass::Settled);
        state.set_notice(QueueNotice::QueueDone, 0.0);
        state.queue_tool(HeadwayUiTool::AddCard);

        // A push off the grid: the grid beneath, then the card coming in.
        state.set_selected(Some(id(6)));
        state.settle_view(&view, 0.0, NavPass::Beneath { lands: false });
        assert!(state.next_queued_tool().is_none(), "the tool waits");
        assert!(state.notice.is_some(), "a pass that doesn't land leaves it");

        state.settle_view(&view, 0.0, NavPass::IncomingTop);
        assert!(state.notice.is_none(), "the push lands on another view");
        assert!(
            state.next_queued_tool().is_some(),
            "the landing pass runs it"
        );
    }
}
