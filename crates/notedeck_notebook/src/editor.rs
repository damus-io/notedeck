//! The longform (NIP-23, kind 30023) note editor: a full-screen markdown editor
//! with a Write/Preview toggle, paired with the canvas in [`crate::Notebook`].
//!
//! Like the canvas UI ([`crate::ui`]), this module is deliberately
//! persistence-free: [`editor_ui`] edits the working buffers in place and returns
//! at most one [`EditorAction`] for the frame. The app ([`crate::Notebook::render`])
//! turns that into a signed kind-30023 event via [`crate::store::create_longform`]
//! / [`crate::store::edit_longform`]. Keeping the sign/ingest out of here mirrors
//! how the canvas returns a single [`crate::UiIntent`] for the caller to apply, and
//! lets the editor be driven headlessly in tests.

use crate::event::{CanvasView, LongformNote, VaultDocKind};
use egui::{Layout, RichText, ScrollArea, TextEdit};
use nostrdb_net::Pubkey;
use notedeck::{AppContext, ColorTheme, Localization};
use notedeck_ui::context_menu::{PasteBehavior, input_context};

/// Minimum visible rows the source editor requests before it scrolls, so a fresh
/// note still opens with a roomy typing area.
const SOURCE_MIN_ROWS: usize = 20;

/// The comfortable reading/typing measure for the document column. Both the
/// Write and Preview views are centered within this width so long lines don't
/// sprawl edge-to-edge on a wide viewport (the chief eyesore of the old
/// side-by-side split), and toggling between the two never shifts the text.
const CONTENT_MAX_WIDTH: f32 = 720.0;

/// Which face of the note the editor is currently showing. The editor is a
/// single centered document column that toggles between the raw markdown
/// ([`Write`](Self::Write)) and its live rendered form ([`Preview`](Self::Preview)),
/// rather than showing both side-by-side. Held in [`LongformEditor`] so the choice
/// persists across frames; flipped by the header's segmented toggle.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditorView {
    /// Editing the raw markdown source.
    Write,
    /// Reading the rendered markdown (references resolved).
    Preview,
}

/// The persisted identity of the note an editor is bound to: its stable
/// replaceable-event `d` and the `created_at` of the last version we wrote. The
/// `created_at` is the supersede baseline handed to
/// [`crate::store::edit_longform`] on the next save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedLongform {
    /// Stable `d`, minted on the first save and reused by every later edit.
    pub d: String,
    /// `created_at` of the last version we persisted.
    pub created_at: u64,
}

/// State for the full-screen longform editor. The `title`/`content` buffers are
/// edited in place each frame; `saved` plus the `saved_*` snapshots record what's
/// been persisted so [`LongformEditor::dirty`] can report unsaved changes.
///
/// An editor is created either fresh via [`LongformEditor::new`] (the toolbar's
/// New-note button) or bound to an existing note via [`LongformEditor::open`]
/// (clicking a vault row).
pub(crate) struct LongformEditor {
    /// Working title buffer (the NIP-23 `title` tag).
    pub title: String,
    /// Working markdown body buffer (the note content).
    pub content: String,
    /// The persisted note this editor is bound to, or `None` if never saved.
    pub saved: Option<SavedLongform>,
    /// The last-persisted title, to detect an unsaved title change.
    saved_title: String,
    /// The last-persisted content, to detect an unsaved body change.
    saved_content: String,
    /// Which face (raw source or rendered preview) is currently shown.
    view: EditorView,
}

impl LongformEditor {
    /// A fresh, empty editor for composing a brand-new note.
    pub(crate) fn new() -> Self {
        LongformEditor {
            title: String::new(),
            content: String::new(),
            saved: None,
            saved_title: String::new(),
            saved_content: String::new(),
            view: EditorView::Write,
        }
    }

    /// An editor bound to an existing note (opened from the vault), its buffers
    /// seeded from `note` and clean: `saved` carries the note's `d` +
    /// `created_at`, so the next save supersedes it rather than minting a new one.
    pub(crate) fn open(note: &LongformNote) -> Self {
        LongformEditor {
            title: note.title.clone(),
            content: note.content.clone(),
            saved: Some(SavedLongform {
                d: note.d.clone(),
                created_at: note.created_at,
            }),
            saved_title: note.title.clone(),
            saved_content: note.content.clone(),
            // Opened from the vault to read: land on the rendered view, one tap
            // from Write. A brand-new note ([`Self::new`]) instead opens in Write.
            view: EditorView::Preview,
        }
    }

    /// Whether the working buffers differ from what was last persisted — i.e.
    /// there are unsaved changes worth writing. A brand-new note with any text is
    /// dirty (its baseline is empty); a freshly-saved note is clean until edited.
    pub(crate) fn dirty(&self) -> bool {
        self.title != self.saved_title || self.content != self.saved_content
    }

    /// Whether the note is effectively empty (nothing worth persisting yet). Used
    /// to skip creating a blank note, mirroring the canvas's blank-node discard.
    pub(crate) fn is_blank(&self) -> bool {
        self.title.trim().is_empty() && self.content.trim().is_empty()
    }

    /// Record the buffers just persisted (as `saved`) as the new clean baseline.
    /// Called by the app after a successful save so `dirty()` reads false again.
    pub(crate) fn mark_saved(&mut self, saved: SavedLongform) {
        self.saved_title = self.title.clone();
        self.saved_content = self.content.clone();
        self.saved = Some(saved);
    }
}

/// The single action the editor surfaces per frame for the app to act on. Save
/// and Close are mutually exclusive within a frame.
pub(crate) enum EditorAction {
    /// Persist the working buffers (create if new, else supersede the saved note).
    Save,
    /// Leave the editor and return to the canvas.
    Close,
}

/// Render the full-screen longform editor: a header (Close / title / view toggle
/// / Save) over a single centered document column that shows either the raw
/// markdown or its live rendered form, per the header's Write/Preview toggle.
/// Edits land in `editor`'s buffers directly; the frame's single [`EditorAction`]
/// (if any) is returned for [`crate::Notebook::render`] to persist or dismiss.
pub(crate) fn editor_ui(
    editor: &mut LongformEditor,
    ctx: &mut AppContext,
    ui: &mut egui::Ui,
) -> Option<EditorAction> {
    use notedeck::tokens::{SPACING_LG, SPACING_SM};
    let mut action = None;
    let theme = notedeck::ColorTheme::current(ui.ctx());

    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(SPACING_LG as i8, SPACING_SM as i8))
        .show(ui, |ui| {
            header_ui(editor, ui, &theme, &mut action);

            ui.add_space(SPACING_SM);
            ui.separator();
            ui.add_space(SPACING_SM);

            body_ui(editor, ctx, ui);
        });

    action
}

/// The editor header: a `← Canvas` back button on the left; the title (a
/// borderless heading), the Write/Preview toggle, a dirty marker and Save on the
/// right. Laid out right-to-left so the title fills the gap between the back
/// button and the toggle. Sets `action` when Close or Save is triggered.
fn header_ui(
    editor: &mut LongformEditor,
    ui: &mut egui::Ui,
    theme: &ColorTheme,
    action: &mut Option<EditorAction>,
) {
    use notedeck::tokens::{SPACING_MD, SPACING_SM};
    ui.horizontal(|ui| {
        if ui.button("← Canvas").clicked() {
            *action = Some(EditorAction::Close);
        }
        ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
            let dirty = editor.dirty();
            if ui.add_enabled(dirty, egui::Button::new("Save")).clicked() {
                *action = Some(EditorAction::Save);
            }
            if dirty {
                ui.label(RichText::new("●").color(theme.accent))
                    .on_hover_text("Unsaved changes");
            }
            ui.add_space(SPACING_SM);
            view_toggle_ui(ui, theme, &mut editor.view);
            ui.add_space(SPACING_MD);
            ui.add(
                TextEdit::singleline(&mut editor.title)
                    .hint_text("Untitled")
                    .font(egui::TextStyle::Heading)
                    .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(4, 2)))
                    .desired_width(f32::INFINITY),
            );
        });
    });
}

/// The segmented Write/Preview toggle: two pills in a rounded `surface_secondary`
/// track, the active face filled with the interactive-hover tint. Flips
/// `view` in place when the inactive side is clicked. Small enough to sit inline
/// in the header beside Save.
fn view_toggle_ui(ui: &mut egui::Ui, theme: &ColorTheme, view: &mut EditorView) {
    use notedeck::tokens::RADIUS_PILL;
    egui::Frame::new()
        .fill(theme.surface_secondary)
        .corner_radius(egui::CornerRadius::same(RADIUS_PILL as u8))
        .inner_margin(egui::Margin::same(2))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            // `ui.horizontal` shrink-wraps the track to its two segments, but it
            // inherits the header's right-to-left direction — so add Preview then
            // Write to have them render left-to-right as Write | Preview.
            ui.horizontal(|ui| {
                segment_ui(ui, theme, view, EditorView::Preview, "Preview");
                segment_ui(ui, theme, view, EditorView::Write, "Write");
            });
        });
}

/// One pill of the [`view_toggle_ui`] segmented control. The active segment is
/// filled and reads in the primary text color; an inactive segment is transparent
/// and muted, highlighting on hover. Clicking an inactive segment selects `which`.
fn segment_ui(
    ui: &mut egui::Ui,
    theme: &ColorTheme,
    view: &mut EditorView,
    which: EditorView,
    label: &str,
) {
    use notedeck::tokens::{RADIUS_PILL, SPACING_SM};
    let selected = *view == which;
    let color = if selected {
        theme.text_primary
    } else {
        theme.text_muted
    };
    let (galley, desired) = {
        let galley = ui.painter().layout_no_wrap(
            label.to_owned(),
            egui::TextStyle::Body.resolve(ui.style()),
            color,
        );
        let size = galley.size() + egui::vec2(SPACING_SM * 2.0, 4.0);
        (galley, size)
    };
    let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::click());
    // Painted, not a real widget, so publish an accessible label + selected state
    // for screen readers (and so kittest can find the segment by name).
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, label));
    let fill = if selected {
        Some(theme.interactive_hover)
    } else if resp.hovered() {
        Some(theme.interactive_hover.gamma_multiply(0.5))
    } else {
        None
    };
    if let Some(fill) = fill {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(RADIUS_PILL as u8), fill);
    }
    if !selected && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let text_pos = rect.center() - galley.size() / 2.0;
    ui.painter().galley(text_pos, galley, color);
    if resp.clicked() {
        *view = which;
    }
}

/// The editor body: one centered document column (capped at [`CONTENT_MAX_WIDTH`])
/// in a single vertical scroll, showing the raw markdown source or its live
/// preview per the current [`EditorView`]. Centering both views on the same
/// measure keeps text readable on a wide viewport and steady across a toggle.
fn body_ui(editor: &mut LongformEditor, ctx: &mut AppContext, ui: &mut egui::Ui) {
    let height = ui.available_height();
    // The Write field fills the visible height (so a click anywhere lands in a
    // roomy typing area), growing past it as the note does.
    let row_h = ui.text_style_height(&egui::TextStyle::Monospace);
    let rows = ((height / row_h) as usize).max(SOURCE_MIN_ROWS);

    ScrollArea::vertical()
        .id_salt("notebook-editor-body")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            centered_column_ui(ui, |ui| match editor.view {
                EditorView::Write => source_panel_ui(ui, &mut editor.content, ctx, rows),
                EditorView::Preview => preview_body_ui(ui, ctx, &editor.content),
            });
        });
}

/// Run `add_contents` inside a column centered in the available width and capped
/// at [`CONTENT_MAX_WIDTH`], so the document doesn't sprawl edge-to-edge on a wide
/// viewport. On a narrow viewport the cap is a no-op and the column simply fills.
fn centered_column_ui(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    let avail = ui.available_width();
    let width = avail.min(CONTENT_MAX_WIDTH);
    let margin = ((avail - width) / 2.0).max(0.0);
    ui.horizontal_top(|ui| {
        ui.add_space(margin);
        ui.allocate_ui_with_layout(
            egui::vec2(width, ui.available_height()),
            Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(width);
                add_contents(ui);
            },
        );
    });
}

/// The markdown source editor: a frameless monospace code editor that blends into
/// the page (no heavy filled box), sitting in the centered document column. A
/// right-click Paste/Copy/Cut menu (plus middle-click paste) is attached via the
/// shared [`input_context`](notedeck_ui::context_menu::input_context) helper — the
/// same one the rest of notedeck's text inputs use — so editing the note's text
/// works the same everywhere. It's selection-aware: Copy/Cut act on the
/// highlighted span and Paste ([`PasteBehavior::Append`]) drops the clipboard over
/// the selection or at the caret (never clearing the whole note).
fn source_panel_ui(ui: &mut egui::Ui, content: &mut String, ctx: &mut AppContext, rows: usize) {
    let resp = ui
        .add(
            TextEdit::multiline(content)
                .code_editor()
                .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(4, 2)))
                .desired_width(f32::INFINITY)
                .desired_rows(rows),
        )
        // The body has no label or placeholder of its own to be read by.
        .accessible_name("Note body");
    input_context(ui, &resp, ctx.clipboard, content, PasteBehavior::Append);
}

/// Render `content` as the live preview, resolving any inline `nostr:` references
/// exactly like a canvas text node (see
/// [`notedeck_ui::markdown::render_markdown_with_refs`]). Shows a placeholder
/// while the note is empty so the pane never looks broken.
fn preview_body_ui(ui: &mut egui::Ui, ctx: &mut AppContext, content: &str) {
    if content.trim().is_empty() {
        ui.weak("Nothing to preview yet.");
        return;
    }
    // The preview holds no transaction; open one here and pass it in so the
    // markdown's inline references resolve.
    let mut note_ctx = ctx.note_context();
    let txn = nostrdb::Transaction::new(note_ctx.ndb).expect("preview txn");
    notedeck_ui::markdown::render_markdown_with_refs(ui, &mut note_ctx, &txn, content);
}

/// A vault row ready to render: a document's display strings, precomputed once
/// when the vault list is rebuilt (see [`vault_rows`]) rather than per frame in
/// [`vault_ui`] — the render loop must not allocate or format (CLAUDE.md rule 18).
/// A row is a **typed** projection of a vault document: a longform note or a
/// canvas ([`kind`](Self::kind)), which every [`VaultAction`] dispatches on. The
/// full document stays in its store (the note sync / the canvas cache); the app
/// resolves it by [`d`](Self::d) only when a row is actually
/// opened/renamed/deleted.
pub(crate) struct VaultRow {
    /// Note vs canvas — the document type, dispatched on by open/rename/delete and
    /// shown as a distinct leading icon. Only note rows are drag-to-canvas
    /// (a canvas isn't a note-embed; see [`VaultDrag`]).
    pub kind: VaultDocKind,
    /// The document's author, half of the `(author, d)` coordinate a note drag
    /// carries so the drop can build its `nostr:naddr` (see [`VaultDrag`]).
    pub author: Pubkey,
    /// The document's stable addressable `d`, the identity carried in every
    /// [`VaultAction`] so the app can look the full document back up.
    pub d: String,
    /// The document title (already trimmed of surrounding whitespace, but possibly
    /// empty — the row renders "Untitled" for a blank title).
    pub title: String,
    /// `created_at` of the winning revision, used only to sort the mixed list
    /// newest-edited first (the same key [`crate::event::list_vault`] uses).
    pub edited_at: u64,
    /// The muted "edited …" subtitle, e.g. "edited 2h ago". Empty for a canvas
    /// row (a canvas's document `created_at` doesn't move when its nodes change,
    /// so an "edited" time would mislead — canvas rows show only their title).
    pub subtitle: String,
}

/// The payload a vault row carries while being dragged onto the canvas: the
/// dragged note's coordinate, enough to build its `nostr:naddr` and drop a
/// note-embed node on release. Stored via egui's typed drag-and-drop; the canvas
/// drop target ([`crate::ui`]) reads it back out.
#[derive(Clone)]
pub(crate) struct VaultDrag {
    pub author: Pubkey,
    pub d: String,
}

/// Project both vault stores — the account's longform `notes` and its `canvases`
/// — into one typed, newest-edited-first list of renderable [`VaultRow`]s,
/// formatting each note's relative "edited …" subtitle once. Called on the vault
/// relist path (not per frame), so the localized time string and its allocation
/// stay out of the render loop (CLAUDE.md rule 18).
///
/// The inputs are already-folded slices — the note sync's list and the canvas
/// cache's finalized views — so this deliberately does *not* go through
/// [`crate::event::list_vault`] (which re-folds the canvas history every call and
/// would defeat the canvas cache's incremental delta-fold on the per-edit path).
/// It applies the same `(edited_at desc, title, d)` tiebreak `list_vault` uses, so
/// the app and the CLI order a mixed vault identically.
///
/// `now` is the instant the subtitles count back from: the host's clock
/// ([`notedeck::RelativeTimeCache::now`]), so a host whose clock a snapshot
/// test froze draws the same subtitles on every run.
pub(crate) fn vault_rows(
    i18n: &mut Localization,
    notes: &[LongformNote],
    canvases: &[CanvasView],
    now: u64,
) -> Vec<VaultRow> {
    let mut rows: Vec<VaultRow> = notes
        .iter()
        .map(|note| VaultRow {
            kind: VaultDocKind::Note,
            author: Pubkey::new(note.author),
            d: note.d.clone(),
            title: note.title.trim().to_owned(),
            edited_at: note.created_at,
            subtitle: edited_subtitle(i18n, note.created_at, now),
        })
        .collect();
    // Canvas rows carry no subtitle (see [`VaultRow::subtitle`]).
    rows.extend(canvases.iter().map(|canvas| VaultRow {
        kind: VaultDocKind::Canvas,
        author: Pubkey::new(canvas.author),
        d: canvas.id.clone(),
        title: canvas.title.trim().to_owned(),
        edited_at: canvas.created_at,
        subtitle: String::new(),
    }));
    rows.sort_by(|a, b| {
        b.edited_at
            .cmp(&a.edited_at)
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.d.cmp(&b.d))
    });
    rows
}

/// The muted "edited …" subtitle for a vault row, relative to `now`. A note's
/// `created_at` is its last-edited time — kind 30023 is replaceable, so each edit
/// republishes with a fresh timestamp — so this reads as when the note was last
/// touched: "edited just now" for a very recent edit, else "edited <relative> ago"
/// (e.g. "edited 2h ago"), reusing notedeck's shared relative-time bucketer.
fn edited_subtitle(i18n: &mut Localization, created_at: u64, now: u64) -> String {
    // A very recent edit reads oddly through the "edited … ago" frame ("edited now
    // ago"), so phrase it directly. The same `now` drives the relative string
    // below, keeping the two consistent.
    if now.saturating_sub(created_at) <= 2 {
        return "edited just now".to_owned();
    }
    format!(
        "edited {} ago",
        notedeck::time_ago_between(i18n, created_at, now)
    )
}

/// The vault sidebar's transient interaction state — the one thing that must
/// persist across frames in this otherwise-immediate list: an in-progress rename
/// buffer, or a delete awaiting confirmation. Held in [`crate::Notebook`] and
/// driven entirely by [`vault_ui`]; every *completed* interaction leaves as a
/// [`VaultAction`] for the app to persist, so this stays purely UI-local.
#[derive(Default)]
pub(crate) enum VaultState {
    /// Nothing in progress — all rows are plain and clickable.
    #[default]
    Idle,
    /// A row is being inline-renamed.
    Renaming(VaultRename),
    /// A row's delete is awaiting modal confirmation; holds the document's kind
    /// (to word the prompt and dispatch the delete) and its `d`.
    ConfirmingDelete { kind: VaultDocKind, d: String },
}

/// An in-progress inline rename of a vault row. While the vault is in
/// [`VaultState::Renaming`], the row whose document matches [`d`](Self::d) renders
/// an editable title field in place of its label; every other row stays plain.
pub(crate) struct VaultRename {
    /// Whether the document being renamed is a note or a canvas — the committed
    /// [`VaultAction::Rename`] dispatches on it (note edit vs canvas rename).
    pub kind: VaultDocKind,
    /// The `d` of the document being renamed (its stable addressable id).
    pub d: String,
    /// Editable title buffer, seeded from the document's current title.
    pub buffer: String,
    /// True only until the field has grabbed keyboard focus (its first frame).
    pub focus: bool,
}

/// A completed vault interaction the app persists this frame — at most one,
/// mirroring the canvas's single [`crate::UiIntent`]. In-progress steps (arming a
/// rename, opening the delete prompt) mutate the passed-in [`VaultState`] and
/// yield nothing; only a terminal action surfaces here.
pub(crate) enum VaultAction {
    /// Open document `d`: a note opens in the editor; a canvas swaps the active
    /// background surface. Dispatched on [`kind`](VaultDocKind).
    Open { kind: VaultDocKind, d: String },
    /// A rename committed: persist `title` as document `d`'s new title (a note
    /// title-only edit, or a canvas [`Rename`](crate::store::CanvasAction::Rename)).
    Rename {
        kind: VaultDocKind,
        d: String,
        title: String,
    },
    /// A delete was confirmed: tombstone document `d` (a note or canvas tombstone).
    Delete { kind: VaultDocKind, d: String },
}

/// The outcome of one frame of an inline rename field.
#[derive(Clone, Copy)]
enum RenameOutcome {
    /// Still editing.
    Pending,
    /// Committed (Enter or click-away): persist the buffer.
    Commit,
    /// Dismissed (Esc): discard the buffer, keep the old title.
    Cancel,
}

/// Render the vault list — one styled row per document, notes and canvases mixed
/// newest-edited first (see [`vault_rows`]) — plus any in-progress rename field or
/// delete-confirmation modal, and return the single terminal [`VaultAction`] the
/// user triggered this frame. All transient interaction lives in `state`; the rows
/// are pre-projected, so the function reads a borrowed slice and only allocates on
/// a discrete user action — safe to call every frame from the canvas-mode sidebar.
pub(crate) fn vault_ui(
    rows: &[VaultRow],
    state: &mut VaultState,
    ui: &mut egui::Ui,
) -> Option<VaultAction> {
    use notedeck::tokens::{SPACING_SM, SPACING_XS};
    let theme = notedeck::ColorTheme::current(ui.ctx());

    // A muted, small-caps section header, left-aligned with the row titles below.
    // One mixed listing (notes + canvases), so a single "VAULT" header rather than
    // per-type sections (diet-junior-embody §4).
    ui.add_space(SPACING_SM);
    ui.horizontal(|ui| {
        ui.add_space(SPACING_SM);
        ui.label(
            egui::RichText::new("VAULT")
                .small()
                .strong()
                .color(theme.text_muted),
        );
    });
    ui.add_space(SPACING_XS);

    if rows.is_empty() {
        ui.add_space(SPACING_SM);
        ui.vertical_centered(|ui| {
            ui.label(egui::RichText::new("Nothing here yet").color(theme.text_muted));
        });
        return None;
    }

    let mut action = None;
    ScrollArea::vertical()
        .id_salt("notebook-vault-list")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for row in rows {
                // The row being renamed shows an editable field; the rest render
                // as plain, clickable rows with a context menu.
                let renaming = matches!(state, VaultState::Renaming(r) if r.d == row.d);
                let out = if renaming {
                    renaming_row_ui(ui, &theme, state)
                } else {
                    note_menu_row_ui(ui, &theme, row, state)
                };
                if out.is_some() {
                    action = out;
                }
            }
        });

    // A pending delete draws its confirmation modal over the list.
    action.or_else(|| confirm_delete_ui(ui, rows, state))
}

/// Render the active rename row and resolve its outcome: a commit clears `state`
/// to [`VaultState::Idle`] and yields a [`VaultAction::Rename`] (dropping an empty
/// title as a cancel), a cancel just clears it, still-editing leaves it armed.
/// `state` is [`VaultState::Renaming`] for this row (the caller checks).
fn renaming_row_ui(
    ui: &mut egui::Ui,
    theme: &ColorTheme,
    state: &mut VaultState,
) -> Option<VaultAction> {
    let VaultState::Renaming(active) = state else {
        return None;
    };
    let outcome = rename_row_ui(ui, theme, active);
    let committed = matches!(outcome, RenameOutcome::Commit)
        .then(|| {
            (
                active.kind,
                active.d.clone(),
                active.buffer.trim().to_owned(),
            )
        })
        .filter(|(_, _, title)| !title.is_empty());
    if !matches!(outcome, RenameOutcome::Pending) {
        *state = VaultState::Idle;
    }
    committed.map(|(kind, d, title)| VaultAction::Rename { kind, d, title })
}

/// Render a plain, clickable vault row plus its Rename/Delete context menu.
/// Clicking opens the document (note editor, or canvas surface swap — dispatched
/// on [`VaultRow::kind`]); Rename arms the inline field for the next frame; Delete
/// opens the confirmation modal. Both menu entries transition `state`; only a
/// click (Open) returns an action here.
fn note_menu_row_ui(
    ui: &mut egui::Ui,
    theme: &ColorTheme,
    row: &VaultRow,
    state: &mut VaultState,
) -> Option<VaultAction> {
    let label = if row.title.is_empty() {
        "Untitled"
    } else {
        &row.title
    };
    let resp = note_row_ui(ui, theme, row.kind, label, &row.subtitle);

    // Dragging a *note* row onto the canvas drops a note-embed node referencing it:
    // set the drag payload and trail a document chip from the cursor. Only the
    // actively-dragged row clones its `d`, never the whole list per frame. A canvas
    // row isn't a note-embed (canvas embeds are a later item), so it never drags.
    if row.kind == VaultDocKind::Note && resp.dragged() {
        resp.dnd_set_drag_payload(VaultDrag {
            author: row.author,
            d: row.d.clone(),
        });
        drag_chip_ui(ui, theme, label);
    }

    let action = resp.clicked().then(|| VaultAction::Open {
        kind: row.kind,
        d: row.d.clone(),
    });
    // Right-click (or long-press on touch) mirrors the canvas node's menu.
    notedeck_ui::context_menu::context_menu(&resp, |ui| {
        if ui.button("Rename").clicked() {
            *state = VaultState::Renaming(VaultRename {
                kind: row.kind,
                d: row.d.clone(),
                buffer: row.title.clone(),
                focus: true,
            });
            ui.close();
        }
        if ui.button("Delete").clicked() {
            *state = VaultState::ConfirmingDelete {
                kind: row.kind,
                d: row.d.clone(),
            };
            ui.close();
        }
    });
    action
}

/// While a delete is pending, draw the confirmation modal and resolve it: confirm
/// clears `state` and yields a [`VaultAction::Delete`]; cancel (button, backdrop,
/// or Esc) just clears it. No-op unless `state` is [`VaultState::ConfirmingDelete`].
fn confirm_delete_ui(
    ui: &mut egui::Ui,
    rows: &[VaultRow],
    state: &mut VaultState,
) -> Option<VaultAction> {
    let VaultState::ConfirmingDelete { kind, d } = state else {
        return None;
    };
    let (kind, d) = (*kind, d.clone());
    // The document may have vanished (a concurrent sync) — abandon the prompt if so.
    let Some(row) = rows.iter().find(|r| r.d == d) else {
        *state = VaultState::Idle;
        return None;
    };
    match note_delete_confirm_ui(ui, kind, &row.title) {
        DeleteConfirm::Pending => None,
        DeleteConfirm::Cancelled => {
            *state = VaultState::Idle;
            None
        }
        DeleteConfirm::Confirmed => {
            *state = VaultState::Idle;
            Some(VaultAction::Delete { kind, d })
        }
    }
}

/// One vault row in rename mode: a full-width singleline title field that grabs
/// focus on its first frame. Enter or clicking away commits; Esc discards. Sized
/// to match [`note_row_ui`] so the list doesn't jump as a row flips to editing.
fn rename_row_ui(ui: &mut egui::Ui, theme: &ColorTheme, rename: &mut VaultRename) -> RenameOutcome {
    use notedeck::tokens::SPACING_SM;
    let resp = egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(SPACING_SM as i8, 2))
        .show(ui, |ui| {
            ui.add(
                TextEdit::singleline(&mut rename.buffer)
                    .desired_width(f32::INFINITY)
                    .text_color(theme.text_primary)
                    .hint_text("Untitled"),
            )
        })
        .inner;

    if std::mem::take(&mut rename.focus) {
        resp.request_focus();
    }

    if resp.lost_focus() {
        // Esc leaves the buffer behind (cancel); Enter or a click elsewhere keeps
        // the typed title (commit), matching the canvas node editor's blur-commit.
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            return RenameOutcome::Cancel;
        }
        return RenameOutcome::Commit;
    }
    RenameOutcome::Pending
}

/// The user's choice this frame from the vault delete-confirmation modal.
enum DeleteConfirm {
    /// Still open; no choice yet.
    Pending,
    /// Confirmed the deletion.
    Confirmed,
    /// Dismissed (Cancel button, backdrop click, or Esc).
    Cancelled,
}

/// A centered modal confirming deletion of the document titled `title`, worded for
/// its `kind` (note vs canvas), returning the user's choice this frame. Mirrors the
/// canvas node's delete prompt ([`crate::ui`]); a backdrop click or Esc counts as
/// cancelling.
fn note_delete_confirm_ui(ui: &egui::Ui, kind: VaultDocKind, title: &str) -> DeleteConfirm {
    use notedeck::tokens::{SPACING_LG, SPACING_SM};
    let (heading, noun) = match kind {
        VaultDocKind::Note => ("Delete note?", "notes"),
        VaultDocKind::Canvas => ("Delete canvas?", "canvases"),
    };
    let shown = title.trim();
    let shown = if shown.is_empty() { "Untitled" } else { shown };
    let modal =
        egui::Modal::new(egui::Id::unique("notebook_note_delete_confirm")).show(ui.ctx(), |ui| {
            ui.set_max_width(320.0);
            ui.heading(heading);
            ui.add_space(SPACING_SM);
            ui.label(format!("“{shown}” will be removed from your {noun}."));
            ui.add_space(SPACING_LG);
            ui.horizontal(|ui| {
                let delete = egui::Button::new(
                    egui::RichText::new("Delete").color(egui::Color32::from_rgb(0xE0, 0x31, 0x31)),
                );
                if ui.add(delete).clicked() {
                    return DeleteConfirm::Confirmed;
                }
                if ui.button("Cancel").clicked() {
                    return DeleteConfirm::Cancelled;
                }
                DeleteConfirm::Pending
            })
            .inner
        });

    // The buttons take precedence; a backdrop/Esc dismissal otherwise cancels.
    match modal.inner {
        DeleteConfirm::Confirmed => DeleteConfirm::Confirmed,
        DeleteConfirm::Cancelled => DeleteConfirm::Cancelled,
        DeleteConfirm::Pending if modal.should_close() => DeleteConfirm::Cancelled,
        DeleteConfirm::Pending => DeleteConfirm::Pending,
    }
}

/// While a vault row is dragged onto the canvas, paint a compact document chip
/// (icon + title) trailing the cursor, so the drag reads as carrying that note.
/// Drawn in a foreground tooltip layer at the pointer; non-interactive so it never
/// eats the drop.
fn drag_chip_ui(ui: &egui::Ui, theme: &ColorTheme, title: &str) {
    let Some(pos) = ui.ctx().pointer_interact_pos() else {
        return;
    };
    egui::Area::new(egui::Id::unique("notebook-vault-drag-chip"))
        .order(egui::Order::Tooltip)
        .fixed_pos(pos + egui::vec2(12.0, 8.0))
        .interactable(false)
        .show(ui.ctx(), |ui| {
            notedeck_ui::inline_chip(
                ui,
                theme,
                title,
                notedeck::InlineChrome::Pill,
                |ui, size| {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
                    document_icon(ui.painter(), rect.center(), size, theme.text_muted);
                },
            );
        });
}

/// One vault row: a full-width, left-aligned, rounded surface that highlights on
/// hover, with a leading icon typed by `kind` (a document glyph for a note, a
/// canvas glyph for a canvas), the title on top and a muted `subtitle` beneath
/// (omitted when empty). Both lines elide to a single line. Painted with the
/// semantic theme so it reads as part of the app rather than a bare label.
fn note_row_ui(
    ui: &mut egui::Ui,
    theme: &ColorTheme,
    kind: VaultDocKind,
    title: &str,
    subtitle: &str,
) -> egui::Response {
    use notedeck::tokens::{ICON_SM, RADIUS_MD, SPACING_SM};
    let pad = egui::vec2(SPACING_SM, 6.0);
    let title_h = ui.text_style_height(&egui::TextStyle::Body);
    // The subtitle line adds its own height plus a hair of leading; a blank
    // subtitle collapses the row back to a single line.
    let subtitle_h = if subtitle.is_empty() {
        0.0
    } else {
        ui.text_style_height(&egui::TextStyle::Small) + 2.0
    };
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), title_h + subtitle_h + pad.y * 2.0),
        egui::Sense::click_and_drag(),
    );

    if resp.hovered() {
        ui.painter().rect_filled(
            rect,
            egui::CornerRadius::same(RADIUS_MD as u8),
            theme.interactive_hover,
        );
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    // A fixed leading gutter holds a document glyph aligned to the title line, so
    // titles stay aligned regardless of whether a row wraps to two lines.
    let inner = rect.shrink2(pad);
    let icon_center = egui::pos2(inner.left() + ICON_SM / 2.0, inner.top() + title_h / 2.0);
    match kind {
        VaultDocKind::Note => document_icon(ui.painter(), icon_center, ICON_SM, theme.text_muted),
        VaultDocKind::Canvas => canvas_icon(ui.painter(), icon_center, ICON_SM, theme.text_muted),
    }
    let text_rect = egui::Rect::from_min_max(
        egui::pos2(inner.left() + ICON_SM + SPACING_SM, inner.top()),
        inner.max,
    );

    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(text_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.add(
                egui::Label::new(egui::RichText::new(title).color(theme.text_primary))
                    .truncate()
                    .selectable(false),
            );
            if !subtitle.is_empty() {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(subtitle)
                            .small()
                            .color(theme.text_muted),
                    )
                    .truncate()
                    .selectable(false),
                );
            }
        },
    );

    resp
}

/// A small monochrome document glyph — a rounded page with three ruled text lines
/// — for a vault row's leading gutter. Painter-drawn rather than an image asset so
/// it inherits the row's muted theme color and scales with `size`. Also the
/// leading icon of a longform reference chip (see [`crate::render`]).
pub(crate) fn document_icon(
    painter: &egui::Painter,
    center: egui::Pos2,
    size: f32,
    color: egui::Color32,
) {
    let stroke = egui::Stroke::new((size * 0.08).max(1.0), color);
    let page = egui::Rect::from_center_size(center, egui::vec2(size * 0.68, size * 0.86));
    painter.rect_stroke(
        page,
        egui::CornerRadius::same((size * 0.12) as u8),
        stroke,
        egui::StrokeKind::Inside,
    );
    // Three ruled "text" lines, inset from the page edges.
    let x0 = page.left() + size * 0.16;
    let x1 = page.right() - size * 0.16;
    for i in -1..=1 {
        let y = center.y + i as f32 * size * 0.2;
        painter.line_segment([egui::pos2(x0, y), egui::pos2(x1, y)], stroke);
    }
}

/// A small monochrome canvas glyph — a rounded frame holding two little connected
/// node boxes — for a canvas vault row's leading gutter, distinguishing it at a
/// glance from a note's [`document_icon`]. Painter-drawn (like `document_icon`) so
/// it inherits the row's muted theme color and scales with `size`.
pub(crate) fn canvas_icon(
    painter: &egui::Painter,
    center: egui::Pos2,
    size: f32,
    color: egui::Color32,
) {
    let stroke = egui::Stroke::new((size * 0.08).max(1.0), color);
    let frame = egui::Rect::from_center_size(center, egui::vec2(size * 0.9, size * 0.74));
    painter.rect_stroke(
        frame,
        egui::CornerRadius::same((size * 0.12) as u8),
        stroke,
        egui::StrokeKind::Inside,
    );
    // Two small node boxes on a diagonal, joined by a connector — the canvas motif.
    let box_size = egui::vec2(size * 0.26, size * 0.2);
    let a = egui::Rect::from_min_size(
        egui::pos2(frame.left() + size * 0.12, frame.top() + size * 0.1),
        box_size,
    );
    let b = egui::Rect::from_min_size(
        egui::pos2(
            frame.right() - size * 0.12 - box_size.x,
            frame.bottom() - size * 0.1 - box_size.y,
        ),
        box_size,
    );
    painter.line_segment([a.center(), b.center()], stroke);
    for node in [a, b] {
        painter.rect_stroke(
            node,
            egui::CornerRadius::same((size * 0.05) as u8),
            stroke,
            egui::StrokeKind::Inside,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The "edited …" subtitle formatting: very-recent edits read "just now"
    /// (never "now ago"), older edits frame the relative unit, and both use the
    /// same injected `now` so the phrasing is deterministic.
    #[test]
    fn edited_subtitle_phrasing() {
        let mut i18n = Localization::no_bidi();
        let now = 2_000_000u64;

        assert_eq!(edited_subtitle(&mut i18n, now, now), "edited just now");
        assert_eq!(edited_subtitle(&mut i18n, now - 2, now), "edited just now");
        assert_eq!(edited_subtitle(&mut i18n, now - 7200, now), "edited 2h ago");
        assert_eq!(
            edited_subtitle(&mut i18n, now - 86_400, now),
            "edited 1d ago"
        );
        // A note stamped slightly in the future (clock skew) still reads cleanly.
        assert_eq!(edited_subtitle(&mut i18n, now + 1, now), "edited just now");
    }

    /// The dirty/baseline bookkeeping that decides when Save is offered: a new
    /// note is clean until typed into, dirty once it has text, and clean again
    /// after `mark_saved` records that text as the baseline — then dirty once more
    /// on the next edit.
    #[test]
    fn dirty_tracks_baseline_across_saves() {
        let mut editor = LongformEditor::new();
        assert!(!editor.dirty(), "a blank new editor has nothing to save");
        assert!(editor.is_blank());

        editor.content = "hello".to_string();
        assert!(editor.dirty(), "typed content is unsaved");
        assert!(!editor.is_blank());

        editor.mark_saved(SavedLongform {
            d: "abcd".to_string(),
            created_at: 100,
        });
        assert!(!editor.dirty(), "just-saved content is the clean baseline");
        assert_eq!(editor.saved.as_ref().map(|s| s.created_at), Some(100));

        editor.content = "hello world".to_string();
        assert!(editor.dirty(), "editing after a save is unsaved again");

        // A title-only change is also dirtying.
        editor.mark_saved(SavedLongform {
            d: "abcd".to_string(),
            created_at: 101,
        });
        assert!(!editor.dirty());
        editor.title = "Titled".to_string();
        assert!(editor.dirty(), "a title change alone is unsaved");
    }

    fn note(d: &str, title: &str, created_at: u64) -> LongformNote {
        LongformNote {
            author: [7u8; 32],
            d: d.to_string(),
            title: title.to_string(),
            summary: None,
            content: String::new(),
            published_at: None,
            hashtags: vec![],
            created_at,
            deleted: false,
        }
    }

    fn canvas(id: &str, title: &str, created_at: u64) -> CanvasView {
        CanvasView {
            id: id.to_string(),
            author: [9u8; 32],
            title: title.to_string(),
            members: vec![],
            open: false,
            created_at,
            nodes: vec![],
            edges: vec![],
            pending: vec![],
        }
    }

    /// The typed vault-row projection: notes and canvases merge into one list,
    /// each row typed by kind; the list is newest-edited first with the
    /// `(edited_at desc, title, d)` tiebreak; a note carries an "edited …"
    /// subtitle while a canvas carries none; a blank title is left empty (the row
    /// renders its own "Untitled").
    #[test]
    fn vault_rows_projects_typed_sorted_rows() {
        let mut i18n = Localization::no_bidi();
        let notes = [note("n1", "Zeta note", 100), note("n2", "Alpha note", 300)];
        // Two canvases tie on edited_at (200) so the title tiebreak orders them.
        let canvases = [
            canvas("c1", "Beta canvas", 200),
            canvas("c2", "Aardvark canvas", 200),
            canvas("c3", "  ", 50),
        ];

        let rows = vault_rows(&mut i18n, &notes, &canvases, 400);

        // Newest-edited first, ties broken by title then d.
        let order: Vec<(&str, VaultDocKind)> =
            rows.iter().map(|r| (r.d.as_str(), r.kind)).collect();
        assert_eq!(
            order,
            vec![
                ("n2", VaultDocKind::Note),   // 300
                ("c2", VaultDocKind::Canvas), // 200, "Aardvark…" < "Beta…"
                ("c1", VaultDocKind::Canvas), // 200
                ("n1", VaultDocKind::Note),   // 100
                ("c3", VaultDocKind::Canvas), // 50
            ]
        );

        // A note row carries an "edited …" subtitle; a canvas row carries none.
        let n2 = rows.iter().find(|r| r.d == "n2").unwrap();
        assert!(
            n2.subtitle.starts_with("edited "),
            "note has edited subtitle"
        );
        let c1 = rows.iter().find(|r| r.d == "c1").unwrap();
        assert!(c1.subtitle.is_empty(), "canvas has no subtitle");

        // A blank canvas title is left empty (the row renders "Untitled" itself).
        let c3 = rows.iter().find(|r| r.d == "c3").unwrap();
        assert_eq!(c3.title, "", "a whitespace-only title trims to empty");
    }
}
