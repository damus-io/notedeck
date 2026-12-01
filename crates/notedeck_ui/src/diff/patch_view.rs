//! [`git_patch_ui`]: a whole [`GitPatch`] in one scroll area — a summary of
//! the changed files, then each file as a collapsible section of hunks, whose
//! lines look like [`DiffLines`](super::DiffLines)' rows.
//!
//! Every row (summary line, file header, hunk header, diff line) is the same
//! height, so the patch is one virtual list: only the rows in the viewport are
//! laid out, and jumping to a file is arithmetic on row indices. A 5k-line
//! patch costs what its visible screenful costs. Diff lines are laid out once
//! as they scroll into view and kept in [`GitPatchState`], so a frame that
//! repaints the same view lays none of them out again.

use super::patch::{FilePatch, FileStatus, GitPatch, LineKind};
use super::patch_images::{images_ui, FileImages, ImageGeometry, ModelInput, ShownImages};
use super::{
    file_extension, DiffTag, RowGalleys, DELETE_COLOR, DIFF_FONT_SIZE, HUNK_BG, HUNK_RANGE_COLOR,
    INSERT_COLOR, LINE_NUMBER_COLOR,
};
use egui::emath::GuiRounding;
use egui::epaint::{text::TextOptions, TextShape};
use egui::text::{LayoutJob, TextWrapping};
use egui::text_selection::LabelSelectionState;
use egui::{
    Color32, FontId, Galley, Label, Rect, RichText, Role, ScrollArea, Sense, Stroke, Ui, UiBuilder,
    WidgetInfo,
};
use notedeck::{tr, tr_plural, Localization};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

/// Files longer than this (in diff lines) start collapsed.
const COLLAPSE_LINES: usize = 1000;

/// Width of the file table's status column (`A`, `M`, `D`, ...).
const STATUS_WIDTH: f32 = 22.0;
/// Gap between the file table's path and stats columns, and between the
/// stats columns themselves.
const COLUMN_GAP: f32 = 8.0;
/// Blocks in a file's add/delete proportion bar.
const BAR_BLOCKS: usize = 5;
/// Side of one block of the bar, and the gap between blocks.
const BAR_BLOCK: f32 = 7.0;
const BAR_BLOCK_GAP: f32 = 2.0;
/// Width of the whole bar.
const BAR_WIDTH: f32 = BAR_BLOCKS as f32 * (BAR_BLOCK + BAR_BLOCK_GAP) - BAR_BLOCK_GAP;

/// Font size of the file table — the summary, each file's row in it and each
/// file's header — and of the one-line notes. A step under the body font, so
/// a row is sized by the diff's own lines rather than by the table's text.
const TABLE_FONT_SIZE: f32 = 13.0;
/// Room above and below the taller of a diff line and a table row, inside
/// every row.
const ROW_PAD: f32 = 0.0;
/// Room kept clear at the file table's right edge, so the stats aren't drawn
/// under the scroll bar, which floats over the rows.
const SCROLL_BAR_GUTTER: f32 = 12.0;
/// Half the width of a file header's collapse chevron.
const CHEVRON_HALF: f32 = 3.5;

/// Gap between a diff line's line numbers and its `+`/`-` marker.
const GUTTER_GAP: f32 = 8.0;
/// Gap between a diff line's marker and its content.
const MARKER_GAP: f32 = 6.0;
/// Rows a [sticky](PatchNote::sticky) note shows while it's pinned, at most;
/// a third of the view, if that's fewer. Its chevron opens it to half the
/// view.
const PINNED_NOTE_ROWS: usize = 4;

/// A scroll the caller asks for; applied on the next [`git_patch_ui`] pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PatchScroll {
    Top,
    Bottom,
    /// The header of file `n`.
    File(usize),
    /// The file after the one at the top of the view.
    NextFile,
    /// The start of the file at the top of the view, or the one before it if
    /// its header is already at the top.
    PrevFile,
    /// Move by this many rows (negative scrolls up).
    Rows(isize),
    /// Move by this many pages (negative scrolls up). A whole page is exact:
    /// forward, the first row that wasn't fully shown lands as the first one
    /// readable (just under the pinned file header, when one is pinned);
    /// back is its inverse. So paging neither skips a line nor shows one
    /// twice. A fractional part moves by that share of the view's height.
    /// Either way the view lands on a row boundary.
    Pages(f32),
    /// The next or previous [sticky](PatchNote::sticky) note above a hunk
    /// (a section's header, such as a code walk's note), landing its first
    /// row as the first readable one, just under the pinned file header, the
    /// way [`File`](Self::File) lands a header at the top. Back from the
    /// first such note goes to the top. With none that way it stays put;
    /// [`GitPatchState::has_sticky_note`] says so beforehand.
    StickyNote(NoteStep),
}

/// Which way a [`PatchScroll::StickyNote`] steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteStep {
    /// Down, to the note after the one at the top of the view.
    Next,
    /// Up, to the note before it, or the top.
    Prev,
}

/// Lines picked in a [`git_patch_ui`] for a comment: a run of one file's
/// lines, inside one hunk. A click on a line's numbers picks it, a shift-click
/// stretches the pick to it and a click on a hunk's header picks the whole
/// hunk; the widget only reports it (see [`GitPatchState::selection`]), and
/// what a comment is, and where it goes, is the caller's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchSelection {
    pub file: usize,
    /// Indices into the file's [`lines`](FilePatch::lines), in order.
    pub lines: Range<usize>,
}

/// Whether a [`PatchNote`] has been sent yet: a draft is drawn warmer, so the
/// reviewer can tell what is still theirs to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchNoteKind {
    /// Written but not sent: marked in the warning colour.
    Draft,
    /// Sent: marked in the selection's colour.
    Posted,
    /// The author's own note on the change, such as a code walk's prose:
    /// marked in the link colour.
    Walk,
}

/// Where a [`PatchNote`] sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotePlace {
    /// Under the last of its lines, which get a bar in their gutter: a
    /// comment on them.
    Under,
    /// Just above the header of the hunk its first line is in, with no bar
    /// on any line: a note introducing the hunk as a whole.
    AboveHunk,
}

/// A note the caller asks for on a file's lines — a review comment, say —
/// set with [`GitPatchState::set_notes`]. It sits under the last of its
/// `lines`, which get a bar in their gutter, or with
/// [`NotePlace::AboveHunk`] above the hunk they're in.
///
/// By default it takes one row and shows the first line of `text`. With
/// `caller_draws`, [`git_patch_ui_with`] hands its space to the caller's
/// drawer instead — a whole note with its author, say — and gives it as many
/// rows as the drawer turns out to need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchNote {
    /// The file (index into the patch's files) it's on.
    pub file: usize,
    /// Indices into the file's [`lines`](FilePatch::lines) the note is about.
    pub lines: Range<usize>,
    /// What the note says: the one line a plain note shows (hovering shows it
    /// all), and its accessible label.
    pub text: String,
    /// How its bar is coloured.
    pub kind: PatchNoteKind,
    /// Where it sits.
    pub place: NotePlace,
    /// The caller draws it (see [`git_patch_ui_with`]); `false` for the
    /// built-in one-line row.
    pub caller_draws: bool,
    /// The caller's own handle for it — an index into its comments, say —
    /// so its drawer knows what to draw. The widget never reads it.
    pub key: usize,
    /// Pin it under the pinned file header while its hunk is read, as a
    /// section header is: once its own first row has scrolled under the top
    /// of the view, it stays there until the hunk's last row pushes it out.
    /// A pin taller than [`PINNED_NOTE_ROWS`] (or a third of the view) is cut
    /// short, with a chevron to show more. Honoured only for
    /// [`NotePlace::AboveHunk`]: a note under lines is about those lines, and
    /// pinning it would hide the code it's on.
    pub sticky: bool,
}

impl PatchNote {
    /// The line it sits before, counting a file's lines across its hunks:
    /// the line after its last for a note under its lines, its first for one
    /// above its hunk (which [`GitPatchState::set_notes`] moves to the
    /// hunk's first line). Notes at the same slot sit under-notes first,
    /// since those belong to the line above.
    fn slot(&self) -> usize {
        match self.place {
            NotePlace::Under => self.lines.end,
            NotePlace::AboveHunk => self.lines.start,
        }
    }

    /// Whether it pins while its hunk is read: [sticky](Self::sticky) and
    /// above its hunk.
    fn pins(&self) -> bool {
        self.sticky && self.place == NotePlace::AboveHunk
    }
}

/// The pick being made: where it started and where it stretches to, both
/// line indices of `file` inside hunk `hunk`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Selection {
    file: usize,
    hunk: usize,
    anchor: usize,
    head: usize,
}

impl Selection {
    fn lines(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head) + 1
    }

    fn contains(&self, file: usize, line: usize) -> bool {
        self.file == file && self.lines().contains(&line)
    }
}

/// View state for one [`GitPatch`]: which files are collapsed, where the view
/// is, and the labels that don't change per frame. Build it with
/// [`GitPatchState::new`] when the patch changes, and give each patch its own
/// [`with_id_salt`](Self::with_id_salt) when one view shows several in turn.
#[derive(Debug, Clone, Default)]
pub struct GitPatchState {
    /// The scroll area's id salt. egui keeps a scroll area's offset in its
    /// memory under the area's id, not here, so two patches drawn at the same
    /// place with the same salt share one offset. `None` is `"git_patch"`.
    id_salt: Option<egui::Id>,
    collapsed: Vec<bool>,
    /// Per file, what its row in the file table shows besides its name,
    /// formatted once.
    rows: Vec<FileRow>,
    /// "N files changed", formatted once.
    summary: String,
    /// The patch's totals, formatted once.
    totals: Stats,
    /// How wide the stats columns are, so they line up down the table.
    columns: StatColumns,
    /// "Binary file not shown" and friends, localized once.
    notes: Notes,
    /// The virtual row of each file's header. Recomputed every pass (its
    /// capacity is kept, so that costs no allocation).
    file_rows: Vec<usize>,
    pending: Option<PatchScroll>,
    /// Scroll offset and view height from the last pass.
    offset: f32,
    viewport_height: f32,
    /// Whether `offset` and `viewport_height` come from a pass yet. A new
    /// state reads 0 for both while egui may hold another offset for its
    /// salt (a reloaded diff reopens where it was left), so a request made
    /// before the first pass waits for it rather than being measured from 0.
    synced: bool,
    /// The file whose row is at the top of the view, if any.
    current_file: Option<usize>,
    /// The row at the top of the view as of the last pass.
    top_row: usize,
    /// The diff lines in view, laid out.
    galleys: LineGalleys,
    /// The lines picked for a comment, if any.
    selection: Option<Selection>,
    /// The caller's rows under diff lines, sorted by file and then by the
    /// line they sit under.
    line_notes: Vec<PatchNote>,
    /// Per file, its run of `line_notes`.
    note_spans: Vec<Range<usize>>,
    /// How many rows each of `line_notes` takes: one for a plain note, what
    /// its drawer last needed for one the caller draws.
    note_rows: Vec<usize>,
    /// Running totals of `note_rows`, one longer than it: the rows every note
    /// before index `n` takes is `note_prefix[n]`.
    note_prefix: Vec<usize>,
    /// Drawn notes whose drawer used a different number of rows than they
    /// had, as `(note, rows)`: applied once the pass's rows are all placed,
    /// since every row of a pass is located against the sizes it began with.
    resized: Vec<(usize, usize)>,
    /// What the caller said `line_notes` were built from (see
    /// [`GitPatchState::set_notes`]); `None` until it sets any.
    notes_stamp: Option<u64>,
    /// Per file, its changed images, when the caller set any (see
    /// [`GitPatchState::set_file_images`]). Empty until it does.
    images: Vec<Option<ShownImages>>,
    /// How big image rows are this pass; measured before the rows are laid
    /// out, so a file's row count and its drawing agree.
    image_geometry: ImageGeometry,
    /// A drag or double-click on a 3D model side, waiting for the caller
    /// (see [`GitPatchState::take_model_input`]).
    model_input: Option<ModelInput>,
    /// Rows kept above the summary for the caller's header, as many as it
    /// last used (see [`with_header`](Self::with_header)); `None` when it
    /// has none.
    header_rows: Option<usize>,
    /// The pinned note (index into `line_notes`) opened past its cap with
    /// its chevron, if any (see [`PatchNote::sticky`]).
    pinned_open: Option<usize>,
}

/// The [sticky](PatchNote::sticky) note pinned at the top of the view, and
/// the run of rows it's pinned over: from its own first row to the end of
/// the hunk under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PinnedNote {
    /// Index into `GitPatchState::line_notes`.
    note: usize,
    /// The virtual row the note itself starts on, just above its hunk.
    hunk_first_row: usize,
    /// The virtual row after the hunk's last: its last line's, or that
    /// line's own notes'.
    hunk_end_row: usize,
}

/// Where a pinned note is drawn, in the scroll content's coordinates: under
/// the pinned file header, or higher once the end of its hunk pushes it out.
#[derive(Debug, Clone, Copy)]
struct PinSpan {
    top: f32,
    bottom: f32,
    /// How many of the note's rows it shows.
    rows: usize,
}

/// Where to draw the caller's header this pass, handed back by
/// [`git_patch_ui_with`] while any of it is in view (see
/// [`GitPatchState::with_header`]). It sits in the scroll area above the
/// summary and scrolls with the diff, but not sideways: it is as wide as the
/// view.
#[derive(Debug, Clone, Copy)]
pub struct PatchHeader {
    /// The rows kept for it, on screen, as the diff is scrolled.
    rect: Rect,
    /// The view: the header is clipped to it.
    clip: Rect,
    /// How many rows it has, and the distance from one row to the next.
    rows: usize,
    step: f32,
}

/// The rows a header drawn by [`PatchHeader::show`] needs, for
/// [`GitPatchState::set_header_rows`].
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderRows(usize);

impl PatchHeader {
    /// Draw the header with `add`, top-down in its rows, and say how many
    /// rows it used. Takes `ui` the diff was drawn in, after
    /// [`git_patch_ui_with`], so it lands over its rows. A header that grew
    /// or shrank asks for another pass, since the diff below it moves once
    /// [`GitPatchState::set_header_rows`] has the new size.
    pub fn show(self, ui: &mut Ui, add: impl FnOnce(&mut Ui)) -> HeaderRows {
        let mut child = ui.new_child(
            UiBuilder::new()
                .id_salt("git_patch_header")
                .max_rect(self.rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        child.set_clip_rect(self.clip.intersect(ui.clip_rect()));
        add(&mut child);
        let spacing = ui.spacing().item_spacing.y;
        let used = child.min_rect().height();
        let needed = (((used + spacing) / self.step).ceil() as usize).max(1);
        if needed != self.rows {
            ui.ctx().request_repaint();
        }
        HeaderRows(needed)
    }
}

/// Laid-out diff lines, kept across passes so a line is laid out once, when
/// it scrolls into view, rather than on every pass it stays there: repainting
/// the same view builds no gutter strings, layout jobs or galleys.
///
/// Holds only the lines drawn in the latest pass, so its size follows the
/// view, not the patch.
#[derive(Clone, Default)]
struct LineGalleys {
    /// What the galleys were laid out against; when it changes they are
    /// dropped and laid out again.
    key: Option<GalleyKey>,
    /// Per `(file, index into its lines)`.
    lines: HashMap<(usize, usize), CachedLine>,
    /// The caller's note rows, one line each, per index into
    /// `GitPatchState::line_notes`.
    notes: HashMap<usize, CachedNote>,
    /// Image captions, per `(file, column)`.
    captions: HashMap<(usize, usize), CachedNote>,
    /// Counts passes, to tell the lines drawn in this one from the rest.
    pass: u64,
}

/// What a laid-out diff line depends on besides its text.
#[derive(Clone)]
struct GalleyKey {
    /// The scale the glyphs were rasterized at.
    pixels_per_point: f32,
    /// The text options the atlas was built with. epaint throws the atlas
    /// away when they change.
    text_options: TextOptions,
    /// How full the font atlas was. epaint clears the atlas once it is over
    /// 80% full, and a galley laid out against the old one points at glyphs
    /// that are gone. The atlas only ever grows between clears, so a lower
    /// ratio than last pass means it was cleared.
    atlas_fill: f32,
    /// Picks the syntax theme.
    dark_mode: bool,
}

impl GalleyKey {
    fn of(ui: &Ui) -> Self {
        let (text_options, atlas_fill) = ui.fonts(|f| (*f.options(), f.font_atlas_fill_ratio()));
        Self {
            pixels_per_point: ui.ctx().pixels_per_point(),
            text_options,
            atlas_fill,
            dark_mode: ui.visuals().dark_mode,
        }
    }

    /// Are galleys laid out under `self` still valid under `now`?
    fn still_valid(&self, now: &Self) -> bool {
        self.pixels_per_point == now.pixels_per_point
            && self.text_options == now.text_options
            && self.atlas_fill <= now.atlas_fill
            && self.dark_mode == now.dark_mode
    }
}

#[derive(Clone)]
struct CachedLine {
    galleys: RowGalleys,
    /// The last pass that drew it.
    pass: u64,
}

#[derive(Clone)]
struct CachedNote {
    /// The note's first line, unwrapped; the row clips it at the view's edge.
    galley: Arc<Galley>,
    pass: u64,
}

impl LineGalleys {
    /// Start a pass: drop everything if what it was laid out against changed.
    fn begin_pass(&mut self, ui: &Ui) {
        // The key is refreshed every pass, not only on a miss, so the atlas
        // fill it remembers is last pass's and a clear shows up as a drop.
        let key = GalleyKey::of(ui);
        if !self.key.as_ref().is_some_and(|k| k.still_valid(&key)) {
            self.lines.clear();
            self.notes.clear();
            self.captions.clear();
        }
        self.key = Some(key);
        self.pass += 1;
    }

    /// File `f`'s line `i`, laid out now if it wasn't in view last pass.
    fn get(&mut self, patch: &GitPatch, f: usize, i: usize, ui: &Ui) -> Option<RowGalleys> {
        let pass = self.pass;
        if let Some(line) = self.lines.get_mut(&(f, i)) {
            line.pass = pass;
            return Some(line.galleys.clone());
        }
        let file = &patch.files()[f];
        let row = patch.diff_row(&file.lines[i])?;
        let lang = file_extension(file.path()).unwrap_or("text");
        let galleys = RowGalleys::layout(&row, lang, ui);
        self.lines.insert(
            (f, i),
            CachedLine {
                galleys: galleys.clone(),
                pass,
            },
        );
        Some(galleys)
    }

    /// Note `n`'s first line, laid out now if it wasn't in view last pass.
    fn note(&mut self, n: usize, note: &PatchNote, ui: &Ui) -> Arc<Galley> {
        let pass = self.pass;
        if let Some(cached) = self.notes.get_mut(&n) {
            cached.pass = pass;
            return cached.galley.clone();
        }
        let first = note.text.lines().next().unwrap_or_default().to_owned();
        let font = table_font();
        let galley = ui.fonts_mut(|f| f.layout_no_wrap(first, font, ui.visuals().text_color()));
        self.notes.insert(
            n,
            CachedNote {
                galley: galley.clone(),
                pass,
            },
        );
        galley
    }

    /// Column `side` of file `f`'s image captions, `text`, laid out now if
    /// it wasn't in view last pass.
    fn caption(&mut self, f: usize, side: usize, text: &str, ui: &Ui) -> Arc<Galley> {
        let pass = self.pass;
        if let Some(cached) = self.captions.get_mut(&(f, side)) {
            cached.pass = pass;
            return cached.galley.clone();
        }
        let font = egui::TextStyle::Small.resolve(ui.style());
        let galley =
            ui.fonts_mut(|fonts| fonts.layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER));
        self.captions.insert(
            (f, side),
            CachedNote {
                galley: galley.clone(),
                pass,
            },
        );
        galley
    }

    /// End a pass: forget the lines, notes and captions it didn't draw.
    fn end_pass(&mut self) {
        let pass = self.pass;
        self.lines.retain(|_, line| line.pass == pass);
        self.notes.retain(|_, note| note.pass == pass);
        self.captions.retain(|_, caption| caption.pass == pass);
    }
}

impl std::fmt::Debug for LineGalleys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LineGalleys")
            .field("lines", &self.lines.len())
            .field("pass", &self.pass)
            .finish()
    }
}

/// A file's row in the file table, less its name (the tail of
/// [`FilePatch::path`], borrowed when drawn).
#[derive(Debug, Clone, Default)]
struct FileRow {
    /// The muted part before the name: the directory with its trailing `/`,
    /// after `old → ` for a rename or copy. Empty for a file at the root.
    dir: String,
    stats: Stats,
}

impl FileRow {
    fn new(file: &FilePatch) -> Self {
        let dir = split_path(file.path()).dir;
        let dir = if file.old_path != file.new_path {
            format!("{} → {dir}", file.old_path)
        } else {
            dir.to_owned()
        };
        Self {
            dir,
            stats: Stats::new(file.additions, file.deletions),
        }
    }
}

/// `+a` and `−d`, each empty when its count is zero, and the counts for the
/// proportion bar.
#[derive(Debug, Clone, Default)]
struct Stats {
    additions: String,
    deletions: String,
    counts: LineCounts,
}

/// A file's added and deleted line counts.
#[derive(Debug, Clone, Copy, Default)]
struct LineCounts {
    additions: usize,
    deletions: usize,
}

impl Stats {
    fn new(additions: usize, deletions: usize) -> Self {
        Self {
            additions: stat_label('+', additions),
            deletions: stat_label('−', deletions),
            counts: LineCounts {
                additions,
                deletions,
            },
        }
    }
}

/// The widths of the table's `+a` and `−d` columns: the widest label of each
/// across the patch (totals included), measured once per font.
#[derive(Debug, Clone, Default)]
struct StatColumns {
    /// The font and scale they were measured in.
    key: Option<(FontId, f32)>,
    additions: f32,
    deletions: f32,
}

impl StatColumns {
    /// Measure the labels again if the stat font or scale changed.
    fn update(&mut self, rows: &[FileRow], totals: &Stats, ui: &Ui) {
        let key = (stat_font(), ui.ctx().pixels_per_point());
        if self.key.as_ref() == Some(&key) {
            return;
        }
        let widest = |label: fn(&Stats) -> &String| {
            let stats = rows.iter().map(|r| &r.stats).chain(std::iter::once(totals));
            ui.fonts_mut(|f| {
                stats
                    .map(label)
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        f.layout_no_wrap(s.clone(), key.0.clone(), Color32::PLACEHOLDER)
                            .size()
                            .x
                    })
                    .fold(0.0, f32::max)
            })
        };
        self.additions = widest(|s| &s.additions);
        self.deletions = widest(|s| &s.deletions);
        self.key = Some(key);
    }

    /// The stats block's width: the two columns and the bar, with the gaps
    /// between them (none for a column no file uses).
    fn width(&self) -> f32 {
        [self.additions, self.deletions]
            .iter()
            .filter(|&&w| w > 0.0)
            .map(|w| w + COLUMN_GAP)
            .sum::<f32>()
            + BAR_WIDTH
    }
}

/// Localized one-line bodies for files without hunks.
#[derive(Debug, Clone, Default)]
struct Notes {
    binary: String,
    renamed: String,
    unchanged: String,
    /// A capped pinned note's chevron, closed and open.
    show_more: String,
    show_less: String,
}

impl GitPatchState {
    /// Fresh state for `patch`: everything expanded except files over
    /// [`COLLAPSE_LINES`], scrolled to the top.
    pub fn new(patch: &GitPatch, i18n: &mut Localization) -> Self {
        let files = patch.files();
        let summary = tr_plural!(
            i18n,
            "{count} file changed",
            "{count} files changed",
            "Summary line above a commit's diff: how many files it touches",
            files.len(),
        );
        let notes = Notes {
            binary: tr!(
                i18n,
                "Binary file not shown",
                "Diff placeholder for a changed binary file"
            ),
            renamed: tr!(
                i18n,
                "File renamed without changes",
                "Diff placeholder for a file moved with identical content"
            ),
            unchanged: tr!(
                i18n,
                "No content changes",
                "Diff placeholder for a file whose only change is its mode"
            ),
            show_more: tr!(
                i18n,
                "Show more",
                "Chevron under a note pinned over the diff, cut short to fit: shows the rest"
            ),
            show_less: tr!(
                i18n,
                "Show less",
                "Chevron under a pinned diff note that was opened: cuts it short again"
            ),
        };
        Self {
            collapsed: files
                .iter()
                .map(|f| f.lines.len() > COLLAPSE_LINES)
                .collect(),
            rows: files.iter().map(FileRow::new).collect(),
            summary,
            totals: Stats::new(patch.additions(), patch.deletions()),
            notes,
            file_rows: Vec::with_capacity(files.len()),
            ..Default::default()
        }
    }

    /// Salt this patch's scroll area with `salt`, so its offset is its own.
    /// A view that swaps one patch for another in the same place (a review
    /// queue stepping cards) passes something that names the patch: a new
    /// one then opens at the top, and going back to one returns to where it
    /// was left. Without it every patch there shares one offset.
    pub fn with_id_salt(mut self, salt: impl std::hash::Hash + std::fmt::Debug) -> Self {
        self.id_salt = Some(egui::Id::unique(salt));
        self
    }

    /// Keep room above the summary for a header the caller draws, which
    /// scrolls away with the diff: while it's in view, [`git_patch_ui_with`]
    /// hands back where it goes ([`PatchHeader`]). It starts one row tall and
    /// takes what [`PatchHeader::show`] measured once that's handed to
    /// [`set_header_rows`](Self::set_header_rows), a pass later.
    pub fn with_header(mut self) -> Self {
        self.header_rows = Some(1);
        self
    }

    /// Give the header the rows [`PatchHeader::show`] said it needs. Ignored
    /// by a state built without [`with_header`](Self::with_header).
    pub fn set_header_rows(&mut self, rows: HeaderRows) {
        if let Some(slot) = &mut self.header_rows {
            *slot = rows.0;
        }
    }

    /// The rows above the summary: the header's, or none.
    fn header_rows(&self) -> usize {
        self.header_rows.unwrap_or(0)
    }

    /// Ask for a scroll on the next pass. A later request replaces an earlier
    /// one that hasn't been applied yet.
    pub fn scroll(&mut self, request: PatchScroll) {
        self.pending = Some(request);
    }

    /// The file at the top of the view as of the last pass; `None` while the
    /// summary is at the top.
    pub fn current_file(&self) -> Option<usize> {
        self.current_file
    }

    /// Whether file `n`'s hunks are hidden.
    pub fn is_collapsed(&self, n: usize) -> bool {
        self.collapsed.get(n).copied().unwrap_or(false)
    }

    /// Show or hide file `n`'s hunks.
    pub fn set_collapsed(&mut self, n: usize, collapsed: bool) {
        if let Some(c) = self.collapsed.get_mut(n) {
            *c = collapsed;
        }
    }

    /// The lines picked for a comment, if any (see [`PatchSelection`]).
    pub fn selection(&self) -> Option<PatchSelection> {
        self.selection.map(|s| PatchSelection {
            file: s.file,
            lines: s.lines(),
        })
    }

    /// Drop the pick, e.g. once a comment on it is written.
    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    /// Show `notes` under their lines, replacing any set before. `stamp` is
    /// whatever the caller built them from, handed back by
    /// [`notes_stamp`](Self::notes_stamp), so it can tell when they're stale
    /// without rebuilding them every frame. A note on a file the patch
    /// doesn't have, on no lines, or on a file without hunks is dropped. A
    /// note [above its hunk](NotePlace::AboveHunk) is taken to be on the
    /// whole hunk its first line is in.
    pub fn set_notes(&mut self, patch: &GitPatch, mut notes: Vec<PatchNote>, stamp: u64) {
        let files = patch.files();
        notes.retain(|n| {
            files.get(n.file).is_some_and(|f| {
                !f.hunks.is_empty() && !n.lines.is_empty() && n.lines.end <= f.lines.len()
            })
        });
        for note in &mut notes {
            if note.place == NotePlace::AboveHunk {
                let file = &files[note.file];
                note.lines = file.hunks[hunk_of(file, note.lines.start)].lines.clone();
            }
        }
        // Stable, so notes at the same place keep the caller's order.
        notes.sort_by_key(|n| (n.file, n.slot(), n.place == NotePlace::AboveHunk));
        self.note_spans.clear();
        for f in 0..files.len() {
            let start = notes.partition_point(|n| n.file < f);
            let end = notes.partition_point(|n| n.file <= f);
            self.note_spans.push(start..end);
        }
        self.note_rows = vec![1; notes.len()];
        self.line_notes = notes;
        self.pinned_open = None;
        self.sum_note_rows();
        self.notes_stamp = Some(stamp);
        // Laid out per index, and the indices just changed.
        self.galleys.notes.clear();
    }

    /// Show file `file`'s changed images in place of its "Binary file not
    /// shown", replacing any set before: its before and after side by side,
    /// each captioned with its size. A side that couldn't be shown is
    /// captioned with why; when neither can, the file keeps its one note row
    /// and it says why instead. Captions are formatted here, once.
    ///
    /// The textures are the caller's to upload, once, when its load lands
    /// (see [`FileImages`]). A file index past the patch's files is ignored.
    pub fn set_file_images(&mut self, file: usize, images: FileImages, i18n: &mut Localization) {
        let files = self.collapsed.len();
        if file >= files {
            return;
        }
        if self.images.len() < files {
            self.images.resize(files, None);
        }
        self.images[file] = ShownImages::new(images, i18n);
        self.galleys.captions.retain(|&(f, _), _| f != file);
    }

    /// The drag or double-click on a 3D model side from the latest pass, if
    /// any, for the caller to turn that side's camera and render it again.
    /// Taking it clears it.
    pub fn take_model_input(&mut self) -> Option<ModelInput> {
        self.model_input.take()
    }

    /// File `f`'s images, if it has any side to draw.
    fn shown_images(&self, f: usize) -> Option<&ShownImages> {
        self.images
            .get(f)
            .and_then(Option::as_ref)
            .filter(|i| i.any_shown())
    }

    /// The `stamp` the notes were last [set](Self::set_notes) with; `None`
    /// on a fresh state, so a reloaded patch asks for its notes again.
    pub fn notes_stamp(&self) -> Option<u64> {
        self.notes_stamp
    }

    /// File `f`'s notes.
    fn file_notes(&self, f: usize) -> &[PatchNote] {
        self.note_spans
            .get(f)
            .map_or(&[], |span| &self.line_notes[span.clone()])
    }

    /// Recount [`note_prefix`](Self::note_prefix) from `note_rows`.
    fn sum_note_rows(&mut self) {
        self.note_prefix.clear();
        self.note_prefix.push(0);
        let mut total = 0;
        for rows in &self.note_rows {
            total += rows;
            self.note_prefix.push(total);
        }
    }

    /// Give note `n` `rows` rows, as its drawer turned out to need.
    fn set_note_rows(&mut self, n: usize, rows: usize) {
        if let Some(slot) = self.note_rows.get_mut(n) {
            *slot = rows.max(1);
            self.sum_note_rows();
        }
    }

    /// How many of file `f`'s notes sit above line `i`: those under a line
    /// before it, and those above its hunk when it's the hunk's first.
    fn notes_before(&self, f: usize, i: usize) -> usize {
        self.file_notes(f).partition_point(|n| n.slot() <= i)
    }

    /// Rows the notes of file `f` above line `i` take (`i` past the end for
    /// all of them).
    fn note_rows_before(&self, f: usize, i: usize) -> usize {
        let Some(span) = self.note_spans.get(f) else {
            return 0;
        };
        let upto = span.start + self.notes_before(f, i);
        self.note_prefix[upto] - self.note_prefix[span.start]
    }

    /// Rows file `f`'s body takes when expanded: its hunk headers, lines and
    /// notes, or for a file without hunks its note or its images.
    fn body_rows(&self, f: usize, file: &FilePatch) -> usize {
        if file.hunks.is_empty() {
            self.shown_images(f)
                .map_or(1, |images| images.rows(self.image_geometry))
        } else {
            file.hunks.len() + file.lines.len() + self.note_rows_before(f, usize::MAX)
        }
    }

    /// Body row (0-based, after the file header) of hunk `h`'s header: every
    /// hunk before it took one header row plus its lines and their notes.
    fn hunk_row(&self, f: usize, file: &FilePatch, h: usize) -> usize {
        let start = file.hunks[h].lines.start;
        h + start + self.note_rows_before(f, start)
    }

    /// Body row of line `i`, which is in hunk `h`.
    fn line_row(&self, f: usize, h: usize, i: usize) -> usize {
        h + 1 + i + self.note_rows_before(f, i)
    }

    /// The hunk whose rows contain body row `b` (binary search on
    /// [`hunk_row`](Self::hunk_row), which grows with `h`). `file` must have
    /// hunks.
    fn hunk_at(&self, f: usize, file: &FilePatch, b: usize) -> usize {
        let (mut lo, mut hi) = (0, file.hunks.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.hunk_row(f, file, mid) <= b {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo.saturating_sub(1)
    }

    /// What body row `b` of hunk `h` shows, past its header: the last line
    /// at or above it, or one of that line's notes.
    fn hunk_body_row(&self, f: usize, file: &FilePatch, h: usize, b: usize) -> Row {
        let lines = file.hunks[h].lines.clone();
        // The last line whose row is at or above `b`.
        let (mut lo, mut hi) = (lines.start, lines.end);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.line_row(f, h, mid) <= b {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let i = lo.saturating_sub(1).max(lines.start);
        let at = self.line_row(f, h, i);
        if b == at {
            return Row::Line(f, i);
        }
        // Under line `i` sit its own notes, then those above the next hunk
        // when `i` is its hunk's last.
        self.note_row(
            self.note_spans[f].start + self.notes_before(f, i),
            b - at - 1,
        )
    }

    /// Row `k` of the run of notes starting at note `first`: the note it
    /// falls in, and which of that note's rows.
    fn note_row(&self, first: usize, k: usize) -> Row {
        let base = self.note_prefix[first];
        let past = self.note_prefix[first..].partition_point(|&p| p - base <= k);
        let note = first + past - 1;
        Row::Comment(note, k - (self.note_prefix[note] - base))
    }

    /// A click on line `i` of file `f`, in hunk `hunk`: pick it, or with
    /// `extend` stretch the pick to it when it's in the same hunk. A click on
    /// the one line already picked drops the pick.
    fn click_line(&mut self, f: usize, hunk: usize, i: usize, extend: bool) {
        let fresh = Selection {
            file: f,
            hunk,
            anchor: i,
            head: i,
        };
        self.selection = match self.selection {
            Some(s) if extend && s.file == f && s.hunk == hunk => Some(Selection { head: i, ..s }),
            Some(s) if !extend && s.file == f && s.anchor == i && s.head == i => None,
            _ => Some(fresh),
        };
    }

    /// A click on hunk `h`'s header in file `f`: pick all its lines.
    fn click_hunk(&mut self, patch: &GitPatch, f: usize, h: usize) {
        let lines = patch.files()[f].hunks[h].lines.clone();
        if lines.is_empty() {
            return;
        }
        self.selection = Some(Selection {
            file: f,
            hunk: h,
            anchor: lines.start,
            head: lines.end - 1,
        });
    }

    /// Lay the rows out for this pass: fill `file_rows` and return the
    /// content's row count. The caller's header, when it has one, takes the
    /// first rows, and the summary the `1 + files` after them.
    fn layout(&mut self, patch: &GitPatch) -> usize {
        let files = patch.files();
        self.file_rows.clear();
        let mut row = self.header_rows() + 1 + files.len();
        for (f, (file, collapsed)) in files.iter().zip(&self.collapsed).enumerate() {
            self.file_rows.push(row);
            row += 1;
            if !collapsed {
                row += self.body_rows(f, file);
            }
        }
        row
    }

    /// What virtual row `row` shows.
    fn locate(&self, patch: &GitPatch, row: usize) -> Row {
        let n = patch.files().len();
        let header = self.header_rows();
        if row < header {
            return Row::Header;
        }
        if row == header {
            return Row::Summary;
        }
        if row <= header + n {
            return Row::SummaryFile(row - header - 1);
        }
        let f = self.file_rows.partition_point(|&r| r <= row) - 1;
        let body = row - self.file_rows[f];
        if body == 0 {
            return Row::FileHeader(f);
        }
        let file = &patch.files()[f];
        if file.hunks.is_empty() {
            if self.shown_images(f).is_some() {
                return Row::Image(f, body - 1);
            }
            return Row::Note(f);
        }
        let b = body - 1;
        if b < self.hunk_row(f, file, 0) {
            // A note above the first hunk.
            return self.note_row(self.note_spans[f].start, b);
        }
        let h = self.hunk_at(f, file, b);
        if b == self.hunk_row(f, file, h) {
            Row::HunkHeader(f, h)
        } else {
            self.hunk_body_row(f, file, h, b)
        }
    }

    /// The file whose section contains `row`.
    fn file_at(&self, row: usize) -> Option<usize> {
        self.file_rows.partition_point(|&r| r <= row).checked_sub(1)
    }

    /// Blank rows after the content, so that even the last file's header can
    /// scroll to the top of the view: a jump always lands the same way, and
    /// [`Self::current_file`] always names the file jumped to.
    fn padding_rows(&self, row_step: f32) -> usize {
        ((self.viewport_height / row_step) as usize).saturating_sub(1)
    }

    /// The [sticky](PatchNote::sticky) note pinned in a view whose top row
    /// is `top`, if any: the last sticky note above a hunk, once `top` is
    /// past its own first row and still inside the hunk. Found by locating
    /// `top`'s hunk, then binary searches over the file's notes, which
    /// [`set_notes`](Self::set_notes) sorted by the line they sit before.
    fn pinned_note(&self, patch: &GitPatch, top: usize) -> Option<PinnedNote> {
        let f = self.file_at(top)?;
        let file = &patch.files()[f];
        if self.is_collapsed(f) || file.hunks.is_empty() {
            return None;
        }
        let b = top.checked_sub(self.file_rows[f] + 1)?;
        // `top` may be on the notes above the hunk after the one it's
        // located in, past that run's first row.
        let h = self.hunk_at(f, file, b);
        [h + 1, h]
            .into_iter()
            .filter(|&g| g < file.hunks.len())
            .filter_map(|g| self.hunk_pin(f, file, g))
            .find(|pin| pin.hunk_first_row < top && top < pin.hunk_end_row)
    }

    /// The pin hunk `g` of file `f` would get: its last sticky note above
    /// it, the row that note starts on and the row after the hunk.
    fn hunk_pin(&self, f: usize, file: &FilePatch, g: usize) -> Option<PinnedNote> {
        let lines = file.hunks[g].lines.clone();
        let last = lines.end.checked_sub(1).filter(|&l| l >= lines.start)?;
        let start = self.note_spans.get(f)?.start;
        let notes = self.file_notes(f);
        // Notes above hunk `g` sit at its first line, after that slot's
        // notes under the line before.
        let above = notes
            .partition_point(|n| (n.slot(), n.place == NotePlace::AboveHunk) < (lines.start, true));
        let after = notes.partition_point(|n| n.slot() <= lines.start);
        let k = (above..after).rev().find(|&k| notes[k].pins())?;
        let body = self.file_rows[f] + 1;
        let header = body + self.hunk_row(f, file, g);
        let note_rows = self.note_prefix[start + after] - self.note_prefix[start + k];
        // The hunk ends after its last line and the notes under that line.
        let under_end = notes
            .partition_point(|n| (n.slot(), n.place == NotePlace::AboveHunk) < (lines.end, true));
        let under = self.note_prefix[start + under_end]
            - self.note_prefix[start + self.notes_before(f, last)];
        Some(PinnedNote {
            note: start + k,
            hunk_first_row: header - note_rows,
            hunk_end_row: body + self.line_row(f, g, last) + 1 + under,
        })
    }

    /// The virtual row note `n` (an index into `line_notes`) starts on;
    /// `None` while its file is collapsed.
    fn note_first_row(&self, patch: &GitPatch, n: usize) -> Option<usize> {
        let note = &self.line_notes[n];
        let f = note.file;
        if self.is_collapsed(f) {
            return None;
        }
        let file = &patch.files()[f];
        let start = self.note_spans[f].start;
        let body = self.file_rows[f] + 1;
        let i = note.slot();
        let row = match note.place {
            // Above its hunk's header, under the rest of the notes before
            // the hunk's first line.
            NotePlace::AboveHunk => {
                let after = start + self.notes_before(f, i);
                let header = body + self.hunk_row(f, file, hunk_of(file, i));
                header - (self.note_prefix[after] - self.note_prefix[n])
            }
            // Under its last line, after the notes before it there.
            NotePlace::Under => {
                let last = i - 1;
                let first = start + self.notes_before(f, last);
                let line = body + self.line_row(f, hunk_of(file, last), last);
                line + 1 + self.note_prefix[n] - self.note_prefix[first]
            }
        };
        Some(row)
    }

    /// The top row a [`PatchScroll::StickyNote`] lands on from a view whose
    /// top row is `top`: one above the next (or previous) pinning note's
    /// first row, so the note is the first row under the pinned file header.
    /// Back with no note above goes to the top. `None` when there's nowhere
    /// to go. Searches from the top row's file in the notes
    /// [`set_notes`](Self::set_notes) sorted by file and line, so it reads
    /// rows only of notes near the view.
    fn sticky_note_top(&self, patch: &GitPatch, top: usize, step: NoteStep) -> Option<usize> {
        let here = self
            .file_at(top)
            .and_then(|f| self.note_spans.get(f).cloned());
        // The top row landing on note `n` takes, for a note that pins.
        let tops = |n: usize| {
            if !self.line_notes[n].pins() {
                return None;
            }
            self.note_first_row(patch, n).map(|row| row - 1)
        };
        match step {
            NoteStep::Next => {
                let from = here.map_or(0, |span| span.start);
                (from..self.line_notes.len())
                    .filter_map(tops)
                    .find(|&t| t > top)
            }
            NoteStep::Prev => {
                let to = here.map_or(0, |span| span.end);
                (0..to)
                    .rev()
                    .filter_map(tops)
                    .find(|&t| t < top)
                    .or((top > 0).then_some(0))
            }
        }
    }

    /// Whether a [`PatchScroll::StickyNote`] that way would move the view
    /// as of the last pass: there's a note to land on, or, back, the top to
    /// go to. `false` before the first pass. For a caller to say why a key
    /// did nothing rather than ask for a scroll that stays put.
    pub fn has_sticky_note(&self, patch: &GitPatch, step: NoteStep) -> bool {
        self.synced
            && self.collapsed.len() == patch.files().len()
            && self.sticky_note_top(patch, self.top_row, step).is_some()
    }

    /// How many of note `n`'s rows a pin may show: [`PINNED_NOTE_ROWS`] and
    /// a third of the view, or half the view once its chevron opened it.
    fn pin_cap(&self, n: usize, step: f32) -> usize {
        if self.pinned_open == Some(n) {
            return ((self.viewport_height / 2.0 / step) as usize).max(1);
        }
        ((self.viewport_height / 3.0 / step) as usize).clamp(1, PINNED_NOTE_ROWS)
    }

    /// Where `pin` is drawn in a view scrolled to `offset`: one row down,
    /// under the pinned file header, and pushed up by as much as its bottom
    /// would pass the bottom of its hunk's last row.
    fn pin_span(&self, pin: PinnedNote, offset: f32, rows: RowMetrics) -> PinSpan {
        let spacing = rows.step - rows.height;
        let shown = self.note_rows[pin.note].min(self.pin_cap(pin.note, rows.step));
        let top = offset + rows.step;
        let bottom = top + shown as f32 * rows.step - spacing;
        let hunk_bottom = pin.hunk_end_row as f32 * rows.step - spacing;
        let push = (bottom - hunk_bottom).max(0.0);
        PinSpan {
            top: top - push,
            bottom: bottom - push,
            rows: shown,
        }
    }

    /// How far down from the top of a view scrolled to `offset` what's
    /// pinned covers the rows: the file header (see [`sticky_header`]), and
    /// under it a [sticky](PatchNote::sticky) note (see [`sticky_note`]).
    /// Nothing on a file's own header row or in the summary.
    fn pinned_cover(&self, patch: &GitPatch, offset: f32, rows: RowMetrics) -> f32 {
        let top = row_at(offset, rows.step);
        match self.file_at(top) {
            Some(f) if self.file_rows[f] != top => {}
            _ => return 0.0,
        }
        let Some(pin) = self.pinned_note(patch, top) else {
            return rows.height;
        };
        let span = self.pin_span(pin, offset, rows);
        (span.bottom - offset).max(rows.height)
    }

    /// How many rows at the top of a view whose top row is `top` what's
    /// pinned hides (see [`Self::pinned_cover`]).
    fn pinned_rows(&self, patch: &GitPatch, top: usize, rows: RowMetrics) -> usize {
        let cover = self.pinned_cover(patch, top as f32 * rows.step, rows);
        ((cover - ROW_SLACK) / rows.step).ceil().max(0.0) as usize
    }

    /// The offset one page on from `offset`: the first row not fully shown
    /// becomes the first readable one. When a header, or a note under it,
    /// would be pinned over it, the view starts higher so they cover rows
    /// already read instead: the lowest top whose pins end at that row. Where
    /// a note's pin starting makes no top end there exactly, the one that
    /// ends short of it, so rows of the note are read twice, never skipped.
    fn page_down(&self, patch: &GitPatch, offset: f32, rows: RowMetrics) -> f32 {
        let top = row_at(offset, rows.step);
        // The first row whose bottom edge is below the view's.
        let bottom = offset + self.viewport_height + ROW_SLACK;
        let next = ((bottom - rows.height) / rows.step).floor() as usize + 1;
        // What's pinned covers at most the header and half the view.
        let most = 2 + (self.viewport_height / 2.0 / rows.step) as usize;
        let new_top = (0..=most.min(next))
            .map(|k| next - k)
            .find(|&t| t + self.pinned_rows(patch, t, rows) <= next)
            .unwrap_or(next.saturating_sub(most));
        new_top.max(top + 1) as f32 * rows.step
    }

    /// The offset one page back from `offset`, the inverse of
    /// [`Self::page_down`]: the row above the first readable one becomes the
    /// last fully shown.
    fn page_up(&self, patch: &GitPatch, offset: f32, rows: RowMetrics) -> f32 {
        let top = row_at(offset, rows.step);
        let hidden = self.pinned_cover(patch, offset, rows);
        let first_read = ((offset + hidden - ROW_SLACK) / rows.step).ceil() as usize;
        // Rows fully shown below an aligned top row.
        let below = ((self.viewport_height + ROW_SLACK - rows.height) / rows.step).floor() as usize;
        let new_top = first_read.saturating_sub(below + 1);
        new_top.min(top.saturating_sub(1)) as f32 * rows.step
    }

    /// The target of a [`PatchScroll::Pages`] request.
    fn pages_target(
        &self,
        patch: &GitPatch,
        pages: f32,
        total_rows: usize,
        rows: RowMetrics,
    ) -> f32 {
        let mut offset = self.offset;
        for _ in 0..(pages.trunc().abs() as usize) {
            offset = if pages > 0.0 {
                self.page_down(patch, offset, rows)
            } else {
                self.page_up(patch, offset, rows)
            };
            offset = self.clamp(offset, total_rows, rows.step);
        }
        let rest = offset + pages.fract() * self.viewport_height;
        (rest / rows.step).round() * rows.step
    }

    /// Turn the pending request into a target offset. Runs after
    /// [`Self::layout`], against this pass's rows. Before the first pass the
    /// request is kept: every request is measured from the view (its offset,
    /// its height, the file at its top), which isn't known yet.
    fn take_target(
        &mut self,
        patch: &GitPatch,
        content_rows: usize,
        rows: RowMetrics,
    ) -> Option<f32> {
        if !self.synced {
            return None;
        }
        let row_step = rows.step;
        let total_rows = content_rows + self.padding_rows(row_step);
        let request = self.pending.take()?;
        let n = self.file_rows.len();
        let top_row = row_at(self.offset, row_step);
        let file = match request {
            PatchScroll::File(i) => Some(i),
            PatchScroll::NextFile => Some(self.current_file.map_or(0, |f| f + 1)),
            PatchScroll::PrevFile => match self.current_file {
                Some(f) if self.file_rows.get(f) == Some(&top_row) => f.checked_sub(1),
                Some(f) => Some(f),
                None => None,
            },
            _ => None,
        };
        if let Some(f) = file.filter(|&f| f < n) {
            let target = self.file_rows[f] as f32 * row_step;
            return Some(self.clamp(target, total_rows, row_step));
        }

        let target = match request {
            PatchScroll::Top | PatchScroll::PrevFile => 0.0,
            PatchScroll::Bottom => content_rows as f32 * row_step - self.viewport_height,
            PatchScroll::Rows(rows) => self.offset + rows as f32 * row_step,
            PatchScroll::Pages(pages) => self.pages_target(patch, pages, total_rows, rows),
            PatchScroll::StickyNote(step) => self
                .sticky_note_top(patch, top_row, step)
                .map_or(self.offset, |t| t as f32 * row_step),
            // Past the last file: stay put.
            PatchScroll::File(_) | PatchScroll::NextFile => self.offset,
        };
        Some(self.clamp(target, total_rows, row_step))
    }

    fn clamp(&self, offset: f32, total_rows: usize, row_step: f32) -> f32 {
        let max = total_rows as f32 * row_step - self.viewport_height;
        offset.min(max).max(0.0)
    }
}

/// What one virtual row shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    /// One of the caller's header rows: drawn by the caller, over them all
    /// (see [`PatchHeader`]).
    Header,
    /// "N files changed", then the totals.
    Summary,
    /// File `n`'s line in the summary.
    SummaryFile(usize),
    FileHeader(usize),
    /// A file with no hunks: binary, a pure rename, or a mode change.
    Note(usize),
    /// Row `.1` of a binary file's before and after images (see
    /// [`GitPatchState::set_file_images`]).
    Image(usize, usize),
    /// File, hunk index.
    HunkHeader(usize, usize),
    /// File, index into its `lines`.
    Line(usize, usize),
    /// Row `.1` of a caller's note, by index into
    /// `GitPatchState::line_notes`.
    Comment(usize, usize),
}

/// The row at scroll offset `offset`. The half-pixel slack keeps an offset
/// that is exactly a row's top (a jump) from rounding down to the row above.
fn row_at(offset: f32, row_step: f32) -> usize {
    ((offset + ROW_SLACK) / row_step) as usize
}

/// Slack, in points, when asking which row an edge falls on, so an edge that
/// is exactly on a row boundary isn't rounded to its neighbour.
const ROW_SLACK: f32 = 0.5;

/// The geometry every row shares: drawn `height` tall, one every `step`
/// (the height plus the item spacing below it).
#[derive(Debug, Clone, Copy)]
struct RowMetrics {
    height: f32,
    step: f32,
}

/// Draw `patch` with `state`, filling the available space. Every note gets
/// the built-in one-line row; see [`git_patch_ui_with`] to draw them.
pub fn git_patch_ui(patch: &GitPatch, state: &mut GitPatchState, ui: &mut Ui) {
    git_patch_ui_with(patch, state, ui, None);
}

/// Draws a [`PatchNote`] with `caller_draws` set, in a `Ui` as wide as the
/// diff past its gutter; the note takes as many rows as the drawer used.
pub type NoteDrawer<'a> = &'a mut dyn FnMut(&mut Ui, &PatchNote);

/// [`git_patch_ui`], with `draw_note` drawing the notes marked
/// `caller_draws` (the rest keep the one-line row). A drawn note starts one
/// row tall and grows to what its drawer used, a pass later.
///
/// With a state built [`with_header`](GitPatchState::with_header), returns
/// where the caller's header goes while any of it is in view.
#[profiling::function]
pub fn git_patch_ui_with(
    patch: &GitPatch,
    state: &mut GitPatchState,
    ui: &mut Ui,
    mut draw_note: Option<NoteDrawer<'_>>,
) -> Option<PatchHeader> {
    if state.collapsed.len() != patch.files().len() {
        // The caller swapped the patch without new state. Recover rather than
        // index out of bounds; the labels fall back to the source strings.
        *state = GitPatchState {
            id_salt: state.id_salt,
            pending: state.pending,
            offset: state.offset,
            viewport_height: state.viewport_height,
            synced: state.synced,
            header_rows: state.header_rows,
            ..GitPatchState::new(patch, &mut Localization::default())
        };
    }

    state.galleys.begin_pass(ui);
    state.columns.update(&state.rows, &state.totals, ui);
    let row_height = row_height(ui);
    let row_step = row_height + ui.spacing().item_spacing.y;
    state.image_geometry = ImageGeometry::new(
        ui,
        ui.cursor().left(),
        ui.max_rect().right(),
        image_indent(ui),
        row_step,
    );
    let content_rows = state.layout(patch);
    let rows = RowMetrics {
        height: row_height,
        step: row_step,
    };
    let target = state.take_target(patch, content_rows, rows);
    let total_rows = content_rows + state.padding_rows(row_step);

    let id_salt = state
        .id_salt
        .unwrap_or_else(|| egui::Id::unique("git_patch"));
    let mut area = ScrollArea::both()
        .id_salt(id_salt)
        .auto_shrink([false, false]);
    if let Some(y) = target {
        area = area.vertical_scroll_offset(y);
    }

    let out = ui
        .scope(|ui| {
            // Every row is a `horizontal`, whose minimum height this is, so
            // they all come out exactly `row_height` tall, and row `n` sits at
            // `n * row_step`.
            ui.spacing_mut().interact_size.y = row_height;
            area.show_viewport(ui, |ui, viewport| {
                let spacing = ui.spacing().item_spacing.y;
                ui.set_height((total_rows as f32 * row_step - spacing).max(0.0));

                // Lay out only the rows the viewport touches (padding rows
                // draw nothing), each at its fixed place.
                let first = (viewport.min.y / row_step) as usize;
                let end = ((viewport.max.y / row_step) as usize + 1).min(content_rows);
                let top = ui.max_rect().top();
                let top_row = row_at(viewport.min.y, row_step);
                let pinned = state.pinned_note(patch, top_row);
                let rows_rect = Rect::from_x_y_ranges(
                    ui.max_rect().x_range(),
                    top + first as f32 * row_step..=top + end as f32 * row_step,
                );
                ui.scope_builder(UiBuilder::new().max_rect(rows_rect), |ui| {
                    ui.skip_ahead_auto_ids(first); // Stable ids as rows scroll.
                    for row in first..end {
                        match state.locate(patch, row) {
                            // A drawn note is drawn whole from its first row,
                            // or from the top of the view when that's above it
                            // and it isn't pinned there instead.
                            Row::Comment(n, part) if state.line_notes[n].caller_draws => {
                                let is_pinned = pinned.is_some_and(|p| p.note == n);
                                match draw_note.as_deref_mut() {
                                    Some(draw) if part == 0 || (row == first && !is_pinned) => {
                                        drawn_note_ui(state, n, part, draw, ui)
                                    }
                                    Some(_) => skip_row(ui),
                                    None => row_ui(patch, state, Row::Comment(n, part), ui),
                                }
                            }
                            // Images are drawn whole the same way.
                            Row::Image(_, part) if part > 0 && row != first => skip_row(ui),
                            located => row_ui(patch, state, located, ui),
                        }
                    }
                });

                let view_top = top + viewport.min.y;
                if let Some(pin) = pinned {
                    let span = state.pin_span(pin, viewport.min.y, rows);
                    let at = PinPlace {
                        top: top + span.top,
                        bottom: top + span.bottom,
                        view_top: view_top + row_height,
                    };
                    // The rows are done with the drawer.
                    sticky_note(state, pin.note, span.rows, at, draw_note, ui);
                }
                sticky_header(patch, state, top_row, view_top, ui);

                // The header's rows, while the view still shows some of them.
                let rows = state.header_rows?;
                let height = rows as f32 * row_step - spacing;
                (viewport.min.y < height).then(|| {
                    let clip = ui.clip_rect();
                    PatchHeader {
                        rect: Rect::from_x_y_ranges(clip.x_range(), top..=top + height),
                        clip,
                        rows,
                        step: row_step,
                    }
                })
            })
        })
        .inner;

    state.galleys.end_pass();
    if !state.resized.is_empty() {
        for i in 0..state.resized.len() {
            let (n, rows) = state.resized[i];
            state.set_note_rows(n, rows);
        }
        state.resized.clear();
        ui.ctx().request_repaint();
    }
    state.offset = out.state.offset.y;
    state.viewport_height = out.inner_rect.height();
    state.synced = true;
    let top_row = row_at(state.offset, row_step);
    state.top_row = top_row;
    state.current_file = state.file_at(top_row);
    if state.pending.is_some() {
        // A row asked for a scroll this pass; apply it on the next one.
        ui.ctx().request_repaint();
    }
    out.inner
}

/// The one height every row is drawn at: the taller of a diff line and a
/// file-table row, with [`ROW_PAD`] above and below. Not the body font's nor
/// egui's minimum interactive height, either of which spaces the diff's lines
/// further apart than its text needs; every row sets its own interactive
/// height to this one.
fn row_height(ui: &Ui) -> f32 {
    let text = ui.fonts_mut(|f| {
        f.row_height(&FontId::monospace(DIFF_FONT_SIZE))
            .max(f.row_height(&table_font()))
    });
    (text + 2.0 * ROW_PAD).ceil()
}

/// The file table's font (see [`TABLE_FONT_SIZE`]).
fn table_font() -> FontId {
    FontId::proportional(TABLE_FONT_SIZE)
}

fn row_ui(patch: &GitPatch, state: &mut GitPatchState, row: Row, ui: &mut Ui) {
    match row {
        Row::Header => skip_row(ui),
        Row::Summary => {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.label(RichText::new(&state.summary).font(table_font()).strong());
                let right = row_right(ui);
                ui.add_space((right - ui.cursor().left() - state.columns.width()).max(COLUMN_GAP));
                stats_ui(&state.totals, &state.columns, ui);
            });
        }
        Row::SummaryFile(f) => {
            let file = &patch.files()[f];
            let row = file_row_ui(file, &state.rows[f], &state.columns, None, ui);
            if clickable(row, Role::Link, file.path()) {
                state.set_collapsed(f, false);
                state.scroll(PatchScroll::File(f));
            }
        }
        Row::FileHeader(f) => {
            if file_header_ui(patch, state, f, ui) {
                let collapsed = state.is_collapsed(f);
                state.set_collapsed(f, !collapsed);
            }
        }
        Row::Note(f) => {
            let file = &patch.files()[f];
            let images_note = state.images.get(f).and_then(Option::as_ref);
            let note: &str = if let Some(note) = images_note.and_then(ShownImages::note) {
                note
            } else if file.binary {
                &state.notes.binary
            } else if matches!(file.status, FileStatus::Renamed { .. }) {
                &state.notes.renamed
            } else {
                &state.notes.unchanged
            };
            ui.horizontal(|ui| {
                // Under the path column.
                ui.add_space(ui.spacing().icon_width + STATUS_WIDTH);
                ui.label(RichText::new(note).font(table_font()).weak());
            });
        }
        Row::Image(f, part) => {
            let Some(images) = state.images.get(f).and_then(Option::as_ref) else {
                return skip_row(ui);
            };
            let galleys = &mut state.galleys;
            let mut caption = |side: usize| {
                let text = &images.sides[side].as_ref()?.caption;
                Some(galleys.caption(f, side, text, ui))
            };
            let captions = [caption(0), caption(1)];
            let input = images_ui(
                images,
                f,
                captions,
                part,
                state.image_geometry,
                image_indent(ui),
                ui,
            );
            if input.is_some() {
                state.model_input = input;
            }
        }
        Row::HunkHeader(f, h) => {
            let header = patch.text(patch.files()[f].hunks[h].header);
            let HunkHeading { range, context } = split_hunk_header(header);
            let row = ui.horizontal(|ui| {
                // A tinted band with a rule along its top, the range in the
                // band's hue and the function after it in strong text, so
                // each hunk opens a section and says where it is.
                let rect = full_row(ui);
                let visuals = ui.visuals();
                let strong = visuals.strong_text_color();
                let rule = visuals.widgets.noninteractive.bg_stroke;
                let band = rect.expand2(egui::vec2(0.0, ui.spacing().item_spacing.y / 2.0));
                ui.painter().rect_filled(band, 0.0, HUNK_BG);
                ui.painter().hline(band.x_range(), band.top(), rule);
                ui.add_space(GUTTER_GAP);
                let mono = |text: &str| RichText::new(text).monospace().size(DIFF_FONT_SIZE);
                ui.label(mono(range).color(HUNK_RANGE_COLOR));
                if !context.is_empty() {
                    ui.add_space(MARKER_GAP);
                    ui.label(mono(context).color(strong));
                }
            });
            // Takes the whole hunk for a comment.
            if clickable(row.response, Role::Button, header) {
                state.click_hunk(patch, f, h);
            }
        }
        Row::Comment(n, _) => {
            let galley = state.galleys.note(n, &state.line_notes[n], ui);
            note_row_ui(&state.line_notes[n], galley, ui);
        }
        Row::Line(f, i) => match state.galleys.get(patch, f, i, ui) {
            Some(galleys) => {
                let height = ui.spacing().interact_size.y;
                let min = ui.cursor().min;
                let row = Rect::from_min_size(
                    min,
                    egui::vec2((ui.clip_rect().right() - min.x).max(0.0), height),
                );
                let selected = state.selection.is_some_and(|s| s.contains(f, i));
                if selected {
                    // Under the diff's own tint and faint, so the picked
                    // lines still read as added or removed.
                    let tint = row.expand2(egui::vec2(0.0, ui.spacing().item_spacing.y / 2.0));
                    let color =
                        notedeck::theme::selection_fill(ui.visuals()).gamma_multiply(SELECTED_TINT);
                    ui.painter().rect_filled(tint, 0.0, color);
                }
                let numbers = diff_line_ui(galleys, ui);
                // A note's lines get a bar down their left edge.
                let noted = state
                    .file_notes(f)
                    .iter()
                    .find(|n| n.place == NotePlace::Under && n.lines.contains(&i))
                    .map(|n| n.kind);
                if let Some(kind) = noted {
                    let bar = Rect::from_min_size(row.min, egui::vec2(NOTE_BAR, height));
                    ui.painter()
                        .rect_filled(bar, 0.0, note_color(kind, ui.visuals()));
                }
                if numbers.clicked() {
                    let extend = ui.input(|input| input.modifiers.shift);
                    let hunk = hunk_of(&patch.files()[f], i);
                    state.click_line(f, hunk, i, extend);
                }
            }
            None => {
                let line = &patch.files()[f].lines[i];
                debug_assert_eq!(line.kind, LineKind::NoNewline);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(patch.text(line.text))
                            .monospace()
                            .size(DIFF_FONT_SIZE)
                            .color(LINE_NUMBER_COLOR),
                    );
                });
            }
        },
    }
}

/// One diff line from its laid-out galleys, in three columns at fixed gaps:
/// the line numbers, the `+`/`-` marker, then the content. Placed as a
/// `horizontal` of labels would place them (left to right, vertically centred
/// in the row) but without one, because a child `Ui` allocates, and so does
/// building the labels' text. The gaps are constants, not the parent's item
/// spacing, which the chrome sets to zero.
///
/// A changed line is tinted across the whole row, out to the view's right
/// edge, with a stronger tint behind its line numbers. The tint also fills
/// the item spacing above and below, so a run of changed lines is one band.
///
/// The content is selectable like a label's; the numbers and marker are only
/// painted, so selecting code picks up neither.
///
/// Returns the line numbers' response: a click there picks the line for a
/// comment (see [`PatchSelection`]).
fn diff_line_ui(galleys: RowGalleys, ui: &mut Ui) -> egui::Response {
    let RowGalleys {
        tag,
        gutter,
        marker,
        content,
    } = galleys;
    let height = ui.spacing().interact_size.y;
    let min = ui.cursor().min;
    let marker_x = min.x + gutter.size().x + GUTTER_GAP;
    let content_x = marker_x + marker.size().x + MARKER_GAP;
    let row = Rect::from_min_size(
        min,
        egui::vec2(content_x - min.x + content.size().x, height),
    );
    let id = ui.advance_cursor_after_rect(row);

    if let Some(tints) = tag.tints() {
        let tint = row
            .expand2(egui::vec2(0.0, ui.spacing().item_spacing.y / 2.0))
            .with_max_x(row.right().max(ui.clip_rect().right()));
        let split = marker_x - GUTTER_GAP / 2.0;
        let painter = ui.painter();
        painter.rect_filled(tint.with_max_x(split), 0.0, tints.gutter);
        painter.rect_filled(tint.with_min_x(split), 0.0, tints.line);
    }

    let centred = |x: f32, size: egui::Vec2| {
        Rect::from_min_size(egui::pos2(x, row.center().y - size.y / 2.0), size).round_ui()
    };
    let gutter_rect = centred(min.x, gutter.size());
    let marker_rect = centred(marker_x, marker.size());
    let content_rect = centred(content_x, content.size());

    let numbers = ui
        .interact(gutter_rect, id.with("gutter"), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    numbers.widget_info(|| WidgetInfo::labeled(Role::Button, true, gutter.text()));
    ui.painter()
        .add(TextShape::new(gutter_rect.min, gutter, LINE_NUMBER_COLOR));
    if tag != DiffTag::Equal {
        let response = ui.interact(marker_rect, id.with("marker"), Sense::hover());
        response.widget_info(|| WidgetInfo::labeled(Role::Label, true, marker.text()));
    }
    ui.painter()
        .add(TextShape::new(marker_rect.min, marker, LINE_NUMBER_COLOR));

    let selectable = ui.style().interaction.selectable_labels;
    let mut sense = Sense::hover();
    if selectable {
        // As a selectable `Label` senses: drag selects, except on touch
        // screens where it scrolls, and never take keyboard focus.
        let select = if ui.input(|i| i.has_touch_screen()) {
            Sense::click()
        } else {
            Sense::click_and_drag()
        };
        sense = sense.union(select - Sense::FOCUSABLE);
    }
    let response = ui.interact(content_rect, id.with("content"), sense);
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, content.text()));
    let color = ui.visuals().text_color();
    if selectable {
        LabelSelectionState::label_text_selection(
            ui,
            &response,
            content_rect.min,
            content,
            color,
            Stroke::NONE,
        );
    } else {
        ui.painter()
            .add(TextShape::new(content_rect.min, content, color));
    }
    numbers
}

/// How much of the selection colour a picked line is tinted with.
const SELECTED_TINT: f32 = 0.35;

/// Width of the bar down the left edge of a note's lines and its row.
const NOTE_BAR: f32 = 3.0;

/// The colour a note of `kind` is marked in: a draft warm, so what is still
/// to send stands out, and a posted one in the selection's colour.
fn note_color(kind: PatchNoteKind, visuals: &egui::Visuals) -> Color32 {
    match kind {
        PatchNoteKind::Draft => visuals.warn_fg_color,
        PatchNoteKind::Posted => visuals.selection.stroke.color,
        PatchNoteKind::Walk => visuals.hyperlink_color,
    }
}

/// A caller's note under its lines: a faint band with the note's bar on the
/// left, then its first line from `galley`, clipped at the view's edge.
/// Hovering shows the whole note. Placed without a child `Ui`, as a diff line
/// is, and laid out once (see [`LineGalleys::note`]).
fn note_row_ui(note: &PatchNote, galley: Arc<Galley>, ui: &mut Ui) {
    let height = ui.spacing().interact_size.y;
    let min = ui.cursor().min;
    let right = ui.clip_rect().right();
    let row = Rect::from_min_size(min, egui::vec2((right - min.x).max(0.0), height));
    let id = ui.advance_cursor_after_rect(row);
    paint_note_row(note, galley, row, row.intersect(ui.clip_rect()), id, ui);
}

/// [`note_row_ui`]'s band, bar, text and hover in `row`, clipped to `clip`,
/// without taking a row's space: also how a pinned plain note is drawn.
fn paint_note_row(
    note: &PatchNote,
    galley: Arc<Galley>,
    row: Rect,
    clip: Rect,
    id: egui::Id,
    ui: &Ui,
) {
    let height = row.height();
    let visuals = ui.visuals();
    let accent = note_color(note.kind, visuals);
    let painter = ui.painter().with_clip_rect(clip);
    painter.rect_filled(row, 0.0, visuals.faint_bg_color);
    painter.rect_filled(
        Rect::from_min_size(row.min, egui::vec2(NOTE_BAR, height)),
        0.0,
        accent,
    );
    let text_min = egui::pos2(
        row.left() + ui.spacing().icon_width + STATUS_WIDTH,
        row.center().y - galley.size().y / 2.0,
    );
    painter.galley(text_min.round_ui(), galley, visuals.text_color());
    let response = ui.interact(clip, id.with("note"), Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, &note.text));
    response.on_hover_ui(|ui| {
        ui.label(&note.text);
    });
}

/// Note `n`, drawn by the caller's `draw` from row `part` of it (the row this
/// pass is at). When the drawer used more or fewer rows than the note has,
/// the note is resized once the pass is done. Advances one row, as every row
/// does; the note's later rows skip.
fn drawn_note_ui(
    state: &mut GitPatchState,
    n: usize,
    part: usize,
    draw: &mut dyn FnMut(&mut Ui, &PatchNote),
    ui: &mut Ui,
) {
    let height = ui.spacing().interact_size.y;
    let spacing = ui.spacing().item_spacing.y;
    let step = height + spacing;
    let min = ui.cursor().min;
    let rows = state.note_rows[n];
    let top = min.y - part as f32 * step;
    let right = ui.clip_rect().right().max(min.x);
    let note_rect = Rect::from_min_max(
        egui::pos2(min.x, top),
        egui::pos2(right, top + rows as f32 * step - spacing),
    );
    let clip = note_rect.intersect(ui.clip_rect());
    let salt = ("patch_note", n);
    let used = place_drawn_note(&state.line_notes[n], note_rect, clip, salt, draw, ui);
    let needed = (((used + spacing) / step).ceil() as usize).max(1);
    if needed != rows {
        // Not now: the rows after this one are still to be located against
        // the size this pass began with.
        state.resized.push((n, needed));
    }
    skip_row(ui);
}

/// Hand `note` to the caller's `draw` in `note_rect`, right of the note's
/// bar, clipped to `clip`, and return how tall the drawer drew it. The bar
/// runs as tall as the drawer drew: no band behind it, since what the caller
/// draws (a comment card, a walk note's card) is its own container, and a
/// band showed as grey padding around it. `salt` keeps the drawer's ids its
/// own where the same note is drawn twice (in its rows, and pinned).
fn place_drawn_note(
    note: &PatchNote,
    note_rect: Rect,
    clip: Rect,
    salt: impl std::hash::Hash + std::fmt::Debug,
    draw: &mut dyn FnMut(&mut Ui, &PatchNote),
    ui: &mut Ui,
) -> f32 {
    let accent = note_color(note.kind, ui.visuals());
    let inner = note_rect.with_min_x(note_rect.left() + NOTE_BAR);
    let mut child = ui.new_child(
        UiBuilder::new()
            .id_salt(salt)
            .max_rect(inner)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.set_clip_rect(clip);
    draw(&mut child, note);

    let used = child.min_rect().height();
    let bar = Rect::from_min_size(note_rect.min, egui::vec2(NOTE_BAR, used));
    ui.painter()
        .with_clip_rect(clip)
        .rect_filled(bar, 0.0, accent);
    used
}

/// Where a pinned note goes this pass, in screen coordinates: `top` and
/// `bottom` of the pin, and `view_top`, the bottom of the pinned file
/// header's row, which it's clipped to as it's pushed out.
#[derive(Debug, Clone, Copy)]
struct PinPlace {
    top: f32,
    bottom: f32,
    view_top: f32,
}

/// Steps of a cut-short pin's fade: painted as bands of rising opacity,
/// since a gradient mesh would allocate every pass.
const PIN_FADE_STEPS: usize = 6;

/// Pin [sticky](PatchNote::sticky) note `n` at `at`, over the rows its hunk
/// scrolls under, showing its first `shown` rows: on an opaque panel, which
/// takes the clicks meant for the rows below, with the caller's `draw` (or
/// the built-in one-line row) clipped to the pin. A note cut short fades out
/// at its bottom and gets a chevron to show more, or less once opened (see
/// [`GitPatchState::pinned_open`]). Draws nothing into the note's rows and
/// doesn't resize it: its rows already do both.
fn sticky_note(
    state: &mut GitPatchState,
    n: usize,
    shown: usize,
    at: PinPlace,
    draw: Option<NoteDrawer<'_>>,
    ui: &mut Ui,
) {
    let left = ui.max_rect().left();
    let right = ui.clip_rect().right().max(left);
    let spacing = ui.spacing().item_spacing.y;
    let step = ui.spacing().interact_size.y + spacing;
    let pin = Rect::from_x_y_ranges(left..=right, at.top..=at.bottom);
    // The panel also fills the spacing between the header's row and the
    // pin, so no sliver of the row under them shows through.
    let panel_rect = pin.with_min_y(pin.top() - spacing);
    let below_header = Rect::everything_below(at.view_top).intersect(ui.clip_rect());
    let clip = pin.intersect(below_header);
    if !clip.is_positive() {
        return;
    }
    let id = ui.scope_id().with(("patch_note_pinned", n));
    let panel = ui.visuals().panel_fill;
    let claimed = panel_rect.intersect(below_header);
    ui.painter()
        .with_clip_rect(claimed)
        .rect_filled(panel_rect, 0.0, panel);
    ui.interact(claimed, id, Sense::click());

    let note = &state.line_notes[n];
    match draw {
        Some(draw) if note.caller_draws => {
            let rows = state.note_rows[n] as f32;
            let whole = pin.with_max_y(pin.top() + rows * step - spacing);
            let salt = ("patch_note_pinned", n);
            place_drawn_note(note, whole, clip, salt, draw, ui);
        }
        // Painted in place, as in its row: a child `Ui` would allocate.
        _ => {
            let galley = state.galleys.note(n, note, ui);
            let row = pin.with_max_y(pin.top() + step - spacing);
            paint_note_row(note, galley, row, clip, id, ui);
        }
    }

    let capped = state.note_rows[n] > shown;
    let open = state.pinned_open == Some(n);
    if !capped && !open {
        return;
    }
    let painter = ui.painter().with_clip_rect(clip);
    if capped {
        let fade = step.min(pin.height());
        let band = fade / PIN_FADE_STEPS as f32;
        for i in 0..PIN_FADE_STEPS {
            let y = pin.bottom() - fade + i as f32 * band;
            let alpha = (i + 1) as f32 / PIN_FADE_STEPS as f32;
            let rect = Rect::from_x_y_ranges(pin.left() + NOTE_BAR..=pin.right(), y..=y + band);
            painter.rect_filled(rect, 0.0, panel.gamma_multiply(alpha));
        }
    }
    let size = ui.spacing().icon_width;
    let chevron = Rect::from_min_size(
        egui::pos2(row_right(ui) - size, pin.bottom() - size),
        egui::vec2(size, size),
    );
    let label = if open {
        &state.notes.show_less
    } else {
        &state.notes.show_more
    };
    let response = ui
        .interact(chevron.intersect(clip), id.with("more"), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    painter.circle_filled(chevron.center(), size / 2.0, panel);
    // Down for more, up for less.
    chevron_ui(ui, if open { -1.0 } else { 1.0 }, chevron);
    if response.clicked() {
        state.pinned_open = if open { None } else { Some(n) };
    }
}

/// How far right of a row's start an image column begins: under the path,
/// as a file's note is.
fn image_indent(ui: &Ui) -> f32 {
    ui.spacing().icon_width + STATUS_WIDTH
}

/// Take one row's space, drawing nothing: a drawn note's later rows.
fn skip_row(ui: &mut Ui) {
    let height = ui.spacing().interact_size.y;
    let row = Rect::from_min_size(ui.cursor().min, egui::vec2(0.0, height));
    ui.advance_cursor_after_rect(row);
}

/// A hunk header split for drawing: git's `@@ -a,b +c,d @@` and the function
/// context it names after it (empty when it names none).
#[derive(Debug, PartialEq, Eq)]
struct HunkHeading<'a> {
    range: &'a str,
    context: &'a str,
}

/// `header` split after its closing `@@`. A header with no closing `@@` is
/// all range.
fn split_hunk_header(header: &str) -> HunkHeading<'_> {
    let end = header
        .get(2..)
        .and_then(|rest| rest.find("@@"))
        .map(|i| i + 4)
        .unwrap_or(header.len());
    let (range, context) = header.split_at(end);
    HunkHeading {
        range,
        context: context.trim(),
    }
}

/// The hunk of `file` that line `i` is in.
fn hunk_of(file: &FilePatch, i: usize) -> usize {
    file.hunks
        .partition_point(|h| h.lines.start <= i)
        .saturating_sub(1)
}

/// A file's header row: collapse arrow, then the same columns as its row in
/// the summary above, so paths and stats line up between the two. Returns
/// whether it was clicked.
fn file_header_ui(patch: &GitPatch, state: &GitPatchState, f: usize, ui: &mut Ui) -> bool {
    let file = &patch.files()[f];
    let openness = if state.is_collapsed(f) { 0.0 } else { 1.0 };
    let row = file_row_ui(file, &state.rows[f], &state.columns, Some(openness), ui);
    clickable(row, Role::Button, file.path())
}

/// One row of the file table, shared by the summary and the file headers:
/// a lead column, the status letter, the path — directory muted and cut short
/// to fit, the name whole — and the stats right-aligned in `columns`. Hovering
/// a row whose path was cut shows it whole.
///
/// `openness` is set for a file header: the row gets the header's opaque
/// background (so it can be pinned over the rows it scrolls past), its
/// collapse arrow in the lead column and a strong name. The summary's rows
/// leave the lead column blank.
///
/// Sets its own gaps rather than inheriting the parent's: the chrome gives
/// apps no horizontal item spacing.
fn file_row_ui(
    file: &FilePatch,
    row: &FileRow,
    columns: &StatColumns,
    openness: Option<f32>,
    ui: &mut Ui,
) -> egui::Response {
    let inner = ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let height = ui.spacing().interact_size.y;
        if openness.is_some() {
            file_header_band(ui);
        }
        let lead = egui::vec2(ui.spacing().icon_width, height);
        let (lead, _) = ui.allocate_exact_size(lead, Sense::hover());
        if let Some(openness) = openness {
            chevron_ui(ui, openness, lead);
        }
        status_ui(file.status, height, ui);

        let body = table_font();
        let visuals = ui.visuals();
        let name_color = if openness.is_some() {
            visuals.strong_text_color()
        } else {
            visuals.text_color()
        };
        let dir_color = visuals.weak_text_color();
        let name = split_path(file.path()).name;
        let name = ui.fonts_mut(|f| f.layout_no_wrap(name.to_owned(), body.clone(), name_color));
        let right = row_right(ui);
        let room = right - ui.cursor().left() - name.size().x - COLUMN_GAP - columns.width();
        let mut elided = false;
        if !row.dir.is_empty() {
            let mut job = LayoutJob::simple_singleline(row.dir.clone(), body, dir_color);
            job.wrap = TextWrapping::truncate_at_width(room.max(0.0));
            let dir = ui.fonts_mut(|f| f.layout_job(job));
            elided = dir.elided;
            ui.add(Label::new(dir));
        }
        ui.add(Label::new(name));
        if file.hunks.is_empty() {
            return elided;
        }
        ui.add_space((right - ui.cursor().left() - columns.width()).max(COLUMN_GAP));
        stats_ui(&row.stats, columns, ui);
        elided
    });
    if inner.inner {
        inner.response.on_hover_text(file.path())
    } else {
        inner.response
    }
}

/// A file header's background: opaque, so it can be pinned over the rows it
/// scrolls past, one step off the panel, with a rule along its top and
/// bottom so the pinned header has an edge against the code under it. It
/// fills the item spacing either side, as a run of changed lines' tint does.
fn file_header_band(ui: &Ui) {
    let visuals = ui.visuals();
    let rect = full_row(ui).expand2(egui::vec2(0.0, ui.spacing().item_spacing.y / 2.0));
    let rule = visuals.widgets.noninteractive.bg_stroke;
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, visuals.panel_fill);
    painter.rect_filled(rect, 0.0, visuals.faint_bg_color);
    painter.hline(rect.x_range(), rect.top(), rule);
    painter.hline(rect.x_range(), rect.bottom(), rule);
}

/// A file header's collapse chevron in `rect`: pointing right while the file
/// is collapsed (`openness` 0), turning to point down as it opens (1). A
/// thin stroke in the line numbers' colour, lighter than egui's filled
/// triangle. Two segments rather than a path, which would allocate.
fn chevron_ui(ui: &Ui, openness: f32, rect: Rect) {
    let rot = egui::emath::Rot2::from_angle((openness - 1.0) * std::f32::consts::FRAC_PI_2);
    let c = rect.center();
    let h = CHEVRON_HALF;
    let [left, tip, right] = [
        egui::vec2(-h, -h / 2.0),
        egui::vec2(0.0, h / 2.0),
        egui::vec2(h, -h / 2.0),
    ]
    .map(|p| c + rot * p);
    let stroke = Stroke::new(1.5, LINE_NUMBER_COLOR);
    ui.painter().line_segment([left, tip], stroke);
    ui.painter().line_segment([tip, right], stroke);
}

/// Make a whole row clickable, as one accessible widget named `label` (the
/// labels inside it are only text). Returns whether it was clicked.
fn clickable(row: egui::Response, typ: Role, label: &str) -> bool {
    let row = row
        .interact(Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    row.widget_info(|| WidgetInfo::labeled(typ, true, label));
    row.clicked()
}

/// Pin the header of the file at the top of the view over the first row, so
/// the path stays visible while scrolling through its hunks.
///
/// `top_row` is the row at the top of the view and `view_top` the screen y of
/// the view's top edge.
fn sticky_header(
    patch: &GitPatch,
    state: &mut GitPatchState,
    top_row: usize,
    view_top: f32,
    ui: &mut Ui,
) {
    let Some(f) = state.file_at(top_row) else {
        return;
    };
    if state.file_rows[f] == top_row {
        return;
    }
    let rect = Rect::from_min_size(
        egui::pos2(ui.max_rect().left(), view_top),
        egui::vec2(ui.max_rect().width(), ui.spacing().interact_size.y),
    );
    let mut child = ui.new_child(
        UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    if file_header_ui(patch, state, f, &mut child) {
        // Collapsing from inside the file: land on its header, not wherever
        // the rows after it happen to end up.
        state.set_collapsed(f, true);
        state.scroll(PatchScroll::File(f));
    }
}

/// Where the file table's rows end: the right edge of the view, less
/// [`SCROLL_BAR_GUTTER`]. Not the `max_rect`'s, which grows past the view
/// once a wide diff line has been laid out above, so rows drawn after one
/// would end further right.
fn row_right(ui: &Ui) -> f32 {
    ui.max_rect().right().min(ui.clip_rect().right()) - SCROLL_BAR_GUTTER
}

/// The rect of the current `horizontal` row, stretched to the full width.
fn full_row(ui: &Ui) -> Rect {
    let min = ui.max_rect().min;
    Rect::from_min_size(
        min,
        egui::vec2(ui.clip_rect().right() - min.x, ui.spacing().interact_size.y),
    )
}

/// The file table's status column: the letter, centred in [`STATUS_WIDTH`].
fn status_ui(status: FileStatus, height: f32, ui: &mut Ui) {
    let (letter, color) = match status {
        FileStatus::Added => ("A", INSERT_COLOR),
        FileStatus::Deleted => ("D", DELETE_COLOR),
        FileStatus::Modified => ("M", ui.visuals().weak_text_color()),
        FileStatus::Renamed { .. } => ("R", ui.visuals().warn_fg_color),
        FileStatus::Copied { .. } => ("C", ui.visuals().warn_fg_color),
    };
    ui.add_sized(
        [STATUS_WIDTH, height],
        Label::new(
            RichText::new(letter)
                .font(table_font())
                .strong()
                .color(color),
        ),
    );
}

/// The stats columns: `+a` and `−d`, each right-aligned in its column and
/// left blank when zero, then the proportion bar.
fn stats_ui(stats: &Stats, columns: &StatColumns, ui: &mut Ui) {
    let font = stat_font();
    let cells = [
        (&stats.additions, columns.additions, INSERT_COLOR),
        (&stats.deletions, columns.deletions, DELETE_COLOR),
    ];
    for (label, width, color) in cells {
        if width <= 0.0 {
            continue;
        }
        if label.is_empty() {
            ui.add_space(width + COLUMN_GAP);
            continue;
        }
        let galley = ui.fonts_mut(|f| f.layout_no_wrap(label.clone(), font.clone(), color));
        ui.add_space(width - galley.size().x);
        ui.add(Label::new(galley));
        ui.add_space(COLUMN_GAP);
    }
    stat_bar_ui(stats.counts, ui);
}

/// GitHub's five-block bar: one block per changed line up to
/// [`BAR_BLOCKS`], green for additions and red for deletions in proportion,
/// the rest grey. Painted, not laid out, so it costs no text.
fn stat_bar_ui(counts: LineCounts, ui: &mut Ui) {
    let height = ui.spacing().interact_size.y;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(BAR_WIDTH, height), Sense::hover());
    let BarBlocks { green, red } = bar_blocks(counts.additions, counts.deletions);
    let grey = ui.visuals().widgets.inactive.bg_fill;
    for i in 0..BAR_BLOCKS {
        let color = if i < green {
            INSERT_COLOR
        } else if i < green + red {
            DELETE_COLOR
        } else {
            grey
        };
        let x = rect.left() + i as f32 * (BAR_BLOCK + BAR_BLOCK_GAP);
        let block = Rect::from_min_size(
            egui::pos2(x, rect.center().y - BAR_BLOCK / 2.0),
            egui::vec2(BAR_BLOCK, BAR_BLOCK),
        );
        ui.painter().rect_filled(block.round_ui(), 1.5, color);
    }
}

/// How many of the stat bar's blocks are lit green and red; the rest are grey.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BarBlocks {
    green: usize,
    red: usize,
}

/// How many of the bar's blocks are green and how many red: one per changed
/// line up to [`BAR_BLOCKS`], split in proportion (rounded), with at least
/// one for each side that changed anything.
fn bar_blocks(additions: usize, deletions: usize) -> BarBlocks {
    let total = additions + deletions;
    let lit = total.min(BAR_BLOCKS);
    if lit == 0 {
        return BarBlocks { green: 0, red: 0 };
    }
    let mut green = (additions * lit + total / 2) / total;
    if additions > 0 {
        green = green.max(1);
    }
    if deletions > 0 {
        green = green.min(lit - 1);
    }
    BarBlocks {
        green,
        red: lit - green,
    }
}

/// The stats' font: the table's, so they sit on the path's baseline. (A
/// monospace one doesn't, even at the same size: its ascent differs, and the
/// row centres each label's box, not its baseline.) Each stat is
/// right-aligned in its column, so the digits needn't be tabular.
fn stat_font() -> FontId {
    table_font()
}

/// `sign` then `n` with thousands separators (`+1,655`), or nothing for zero.
fn stat_label(sign: char, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let digits = n.to_string();
    let mut label = String::with_capacity(sign.len_utf8() + digits.len() * 4 / 3);
    label.push(sign);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            label.push(',');
        }
        label.push(digit);
    }
    label
}

/// `path` split after its last `/`: the directory (with the slash, or empty)
/// and the file name.
fn split_path(path: &str) -> PathSplit<'_> {
    let (dir, name) = match path.rfind('/') {
        Some(i) => path.split_at(i + 1),
        None => ("", path),
    };
    PathSplit { dir, name }
}

/// A path's directory (with its trailing `/`, or empty) and file name.
#[derive(Debug, PartialEq, Eq)]
struct PathSplit<'a> {
    dir: &'a str,
    name: &'a str,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{
        DiffSide, FileImages, ImageSide, LineSpan, MediaKind, ModelGesture, PatchImage, PatchModel,
    };
    use egui::accesskit::Role;
    use egui_kittest::{
        kittest::{NodeT, Queryable},
        Harness,
    };
    use std::ops::RangeInclusive;

    const MULTI: &str = include_str!("testdata/multi.patch");
    const NESTED: &str = include_str!("testdata/nested.patch");

    /// A patch whose first file is `lines` inserted lines, then a small file.
    fn tall_patch(lines: usize) -> GitPatch {
        let mut text = format!(
            "diff --git a/big.txt b/big.txt\n--- a/big.txt\n+++ b/big.txt\n@@ -0,0 +1,{lines} @@\n"
        );
        for i in 1..=lines {
            text.push_str(&format!("+big {i}\n"));
        }
        text.push_str("diff --git a/small.rs b/small.rs\n--- a/small.rs\n+++ b/small.rs\n@@ -1 +1 @@\n-old\n+new\n");
        GitPatch::parse(text)
    }

    /// What a test harness draws: a patch and its view state.
    struct PatchUi {
        patch: GitPatch,
        state: GitPatchState,
    }

    impl PatchUi {
        /// `patch` with a fresh state.
        fn new(patch: GitPatch) -> Self {
            let state = GitPatchState::new(&patch, &mut Localization::default());
            Self { patch, state }
        }
    }

    fn harness(patch: GitPatch, height: f32) -> Harness<'static, PatchUi> {
        sized_harness(patch, egui::vec2(800.0, height))
    }

    fn sized_harness(patch: GitPatch, size: egui::Vec2) -> Harness<'static, PatchUi> {
        // egui's default fonts lack the rename arrow `→`; it draws as tofu
        // here, as before egui 0.36 made a missing glyph panic under kittest.
        Harness::builder()
            .with_size(size)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, PatchUi { patch, state }| git_patch_ui(patch, state, ui),
                PatchUi::new(patch),
            )
    }

    fn shown(harness: &Harness<'_, PatchUi>, label: &str) -> usize {
        harness.query_all_by_label(label).count()
    }

    #[test]
    fn rows_map_to_summary_headers_hunks_and_lines() {
        let patch = GitPatch::parse(MULTI);
        let mut state = GitPatchState::new(&patch, &mut Localization::default());
        let total = state.layout(&patch);
        let rows: Vec<_> = (0..total).map(|r| state.locate(&patch, r)).collect();

        // Summary: heading + 8 files.
        assert_eq!(rows[0], Row::Summary);
        assert_eq!(rows[8], Row::SummaryFile(7));
        // added file.rs: header, hunk header, 2 lines.
        assert_eq!(
            &rows[9..13],
            &[
                Row::FileHeader(0),
                Row::HunkHeader(0, 0),
                Row::Line(0, 0),
                Row::Line(0, 1),
            ]
        );
        // blob.bin: header + note.
        assert_eq!(&rows[13..15], &[Row::FileHeader(1), Row::Note(1)]);
        // long.txt (file 4) has two hunks of 7 and 8 lines.
        let long = state.file_rows[4];
        assert_eq!(rows[long + 1], Row::HunkHeader(4, 0));
        assert_eq!(rows[long + 9], Row::HunkHeader(4, 1));
        assert_eq!(rows[long + 10], Row::Line(4, 7));
        assert_eq!(*rows.last().unwrap(), Row::Line(7, 3));
        assert_eq!(total, rows.len());

        state.set_collapsed(4, true);
        let collapsed_total = state.layout(&patch);
        assert_eq!(collapsed_total, total - 17);
        assert_eq!(state.locate(&patch, long + 1), Row::FileHeader(5));
    }

    /// A note takes a row under the last of its lines, after any before it
    /// on the same line, and the rows after it shift down, across a hunk
    /// boundary too. Collapsing the file hides its notes with it.
    #[test]
    fn notes_take_rows_under_their_lines() {
        let patch = GitPatch::parse(MULTI);
        let mut state = GitPatchState::new(&patch, &mut Localization::default());
        let plain = state.layout(&patch);
        let note = |lines: Range<usize>, text: &str| PatchNote {
            file: 4,
            lines,
            text: text.to_string(),
            kind: PatchNoteKind::Posted,
            place: NotePlace::Under,
            caller_draws: false,
            key: 0,
            sticky: false,
        };
        // long.txt: hunk 0 is lines 0..7, hunk 1 lines 7..15. Given out of
        // order; one on a file that doesn't exist is dropped.
        let notes = vec![
            note(7..8, "b"),
            note(5..7, "a"),
            note(7..8, "c"),
            PatchNote {
                file: 99,
                ..note(0..1, "gone")
            },
        ];
        state.set_notes(&patch, notes, 7);
        assert_eq!(state.notes_stamp(), Some(7));
        let total = state.layout(&patch);
        assert_eq!(total, plain + 3);

        let rows: Vec<_> = (0..total).map(|r| state.locate(&patch, r)).collect();
        let long = state.file_rows[4];
        let texts = |r: Row| match r {
            Row::Comment(n, _) => state.line_notes[n].text.as_str(),
            _ => "",
        };
        assert_eq!(rows[long + 8], Row::Line(4, 6));
        assert_eq!(texts(rows[long + 9]), "a");
        assert_eq!(rows[long + 10], Row::HunkHeader(4, 1));
        assert_eq!(rows[long + 11], Row::Line(4, 7));
        assert_eq!(texts(rows[long + 12]), "b");
        assert_eq!(texts(rows[long + 13]), "c");
        assert_eq!(rows[long + 14], Row::Line(4, 8));
        assert_eq!(*rows.last().unwrap(), Row::Line(7, 3));

        state.set_collapsed(4, true);
        assert_eq!(state.layout(&patch), plain - 17);
        assert_eq!(state.locate(&patch, long + 1), Row::FileHeader(5));

        // A note grown to three rows (as a drawn one does) takes all three,
        // each naming its row of the note, and pushes the rest down.
        state.set_collapsed(4, false);
        state.set_note_rows(0, 3);
        assert_eq!(state.layout(&patch), plain + 5);
        for part in 0..3 {
            assert_eq!(state.locate(&patch, long + 9 + part), Row::Comment(0, part));
        }
        assert_eq!(state.locate(&patch, long + 12), Row::HunkHeader(4, 1));
        assert_eq!(state.locate(&patch, long + 14), Row::Comment(1, 0));
    }

    /// A note above its hunk sits between the hunk before's last line (and
    /// that line's own notes) and the hunk's header — for the first hunk,
    /// right under the file header — and bars none of the hunk's lines.
    #[test]
    fn above_hunk_notes_sit_over_the_hunk_header() {
        let patch = GitPatch::parse(MULTI);
        let mut state = GitPatchState::new(&patch, &mut Localization::default());
        let plain = state.layout(&patch);
        let note = |lines: Range<usize>, place: NotePlace, text: &str| PatchNote {
            file: 4,
            lines,
            text: text.to_string(),
            kind: PatchNoteKind::Walk,
            place,
            caller_draws: false,
            key: 0,
            sticky: false,
        };
        // long.txt: hunk 0 is lines 0..7, hunk 1 lines 7..15. "over 1" is
        // given on a line inside hunk 1 and moves to the hunk.
        let notes = vec![
            note(9..10, NotePlace::AboveHunk, "over 1"),
            note(6..7, NotePlace::Under, "under 6"),
            note(0..1, NotePlace::AboveHunk, "over 0"),
        ];
        state.set_notes(&patch, notes, 1);
        let total = state.layout(&patch);
        assert_eq!(total, plain + 3);

        let long = state.file_rows[4];
        let rows: Vec<_> = (0..total).map(|r| state.locate(&patch, r)).collect();
        let texts = |r: Row| match r {
            Row::Comment(n, _) => state.line_notes[n].text.as_str(),
            _ => "",
        };
        assert_eq!(rows[long], Row::FileHeader(4));
        assert_eq!(texts(rows[long + 1]), "over 0");
        assert_eq!(rows[long + 2], Row::HunkHeader(4, 0));
        assert_eq!(rows[long + 3], Row::Line(4, 0));
        assert_eq!(rows[long + 9], Row::Line(4, 6));
        assert_eq!(texts(rows[long + 10]), "under 6");
        assert_eq!(texts(rows[long + 11]), "over 1");
        assert_eq!(rows[long + 12], Row::HunkHeader(4, 1));
        assert_eq!(rows[long + 13], Row::Line(4, 7));
        assert_eq!(*rows.last().unwrap(), Row::Line(7, 3));

        let over_1 = state
            .line_notes
            .iter()
            .find(|n| n.text == "over 1")
            .unwrap();
        assert_eq!(over_1.lines, 7..15);

        // A grown note above the first hunk still pushes the header down.
        state.set_note_rows(0, 2);
        assert_eq!(state.locate(&patch, long + 2), Row::Comment(0, 1));
        assert_eq!(state.locate(&patch, long + 3), Row::HunkHeader(4, 0));
    }

    /// A drawn note that turns out shorter than the rows it had (a note
    /// whose content got shorter, say) is resized after the pass, not in the
    /// middle of it: the rows below it in the same pass were placed against
    /// the old size, and resizing under them mapped one past the last note
    /// (index out of bounds in the row loop).
    #[test]
    fn a_drawn_note_that_shrinks_is_resized_after_the_pass() {
        let patch = GitPatch::parse(MULTI);
        let mut state = GitPatchState::new(&patch, &mut Localization::default());
        let note = PatchNote {
            file: 4,
            lines: 0..1,
            text: "drawn".to_string(),
            kind: PatchNoteKind::Posted,
            place: NotePlace::Under,
            caller_draws: true,
            key: 0,
            sticky: false,
        };
        state.set_notes(&patch, vec![note], 1);
        // As tall as a longer note was last pass.
        state.set_note_rows(0, 4);
        let size = egui::vec2(800.0, 1600.0);
        // MULTI renames a file; see `sized_harness` for the tofu `→`.
        let mut harness = Harness::builder()
            .with_size(size)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, PatchUi { patch, state }: &mut PatchUi| {
                    let mut draw = |ui: &mut Ui, _: &PatchNote| {
                        ui.label("one line now");
                    };
                    git_patch_ui_with(patch, state, ui, Some(&mut draw));
                },
                PatchUi { patch, state },
            );
        harness.run();
        assert!(harness.query_by_label("one line now").is_some());
        let state = &harness.state().state;
        assert!(state.note_rows[0] < 4, "shrank to {}", state.note_rows[0]);
    }

    /// A note the caller draws is handed to its drawer, and grows to the rows
    /// the drawer used: the line after it moves down by as many.
    #[test]
    fn a_drawn_note_grows_to_what_its_drawer_used() {
        let patch = GitPatch::parse(MULTI);
        let mut state = GitPatchState::new(&patch, &mut Localization::default());
        let note = PatchNote {
            file: 4,
            lines: 0..1,
            text: "drawn".to_string(),
            kind: PatchNoteKind::Posted,
            place: NotePlace::Under,
            caller_draws: true,
            key: 0,
            sticky: false,
        };
        state.set_notes(&patch, vec![note], 1);
        let size = egui::vec2(800.0, 1600.0);
        // MULTI renames a file; see `sized_harness` for the tofu `→`.
        let mut harness = Harness::builder()
            .with_size(size)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, PatchUi { patch, state }: &mut PatchUi| {
                    let mut draw = |ui: &mut Ui, note: &PatchNote| {
                        ui.label(format!("{} by someone", note.text));
                        ui.label("second line");
                        ui.label("third line");
                    };
                    git_patch_ui_with(patch, state, ui, Some(&mut draw));
                },
                PatchUi { patch, state },
            );
        harness.run();
        assert!(harness.query_by_label("drawn by someone").is_some());
        assert!(harness.query_by_label("third line").is_some());
        let state = &harness.state().state;
        assert!(state.note_rows[0] >= 3, "grew to {}", state.note_rows[0]);
    }

    /// A header grows to what its drawer used, sits above the summary and
    /// scrolls away with the diff: a jump to a file leaves it out of view,
    /// and going back to the top brings it back.
    #[test]
    fn a_header_scrolls_with_the_diff() {
        let patch = tall_patch(600);
        let state = GitPatchState::new(&patch, &mut Localization::default()).with_header();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(800.0, 400.0))
            .build_ui_state(
                |ui, PatchUi { patch, state }: &mut PatchUi| {
                    let Some(header) = git_patch_ui_with(patch, state, ui, None) else {
                        return;
                    };
                    let rows = header.show(ui, |ui| {
                        ui.label("header first");
                        ui.label("header second");
                        ui.label("header third");
                    });
                    state.set_header_rows(rows);
                },
                PatchUi { patch, state },
            );
        harness.run();
        assert!(harness.query_by_label("header third").is_some());
        let rows = harness.state().state.header_rows();
        assert!(rows >= 3, "grew to {rows}");
        assert_eq!(harness.state().state.file_rows[0], rows + 1 + 2);
        assert_eq!(harness.state().state.current_file(), None);
        // The summary sits under it, not under its first row.
        let header = harness.get_by_label("header third").rect();
        let summary = harness.state().state.summary.clone();
        let summary = harness.get_by_label(&summary).rect();
        assert!(header.max.y <= summary.min.y, "{header:?} over {summary:?}");

        harness.state_mut().state.scroll(PatchScroll::File(0));
        harness.run();
        assert_eq!(harness.state().state.current_file(), Some(0));
        assert!(harness.query_by_label("header first").is_none());
        assert_eq!(harness.state().state.header_rows(), rows, "kept while away");

        harness.state_mut().state.scroll(PatchScroll::Top);
        harness.run();
        assert!(harness.query_by_label("header first").is_some());
        assert_eq!(harness.state().state.current_file(), None);
    }

    /// A click picks one line, a shift-click stretches the pick within its
    /// hunk, a shift-click into another hunk starts over there, a click on
    /// the one picked line drops it, and a hunk header takes the whole hunk.
    #[test]
    fn clicks_pick_lines_within_one_hunk() {
        let patch = GitPatch::parse(MULTI);
        let mut state = GitPatchState::new(&patch, &mut Localization::default());
        let picked = |state: &GitPatchState| state.selection().map(|s| (s.file, s.lines));

        state.click_line(4, 0, 4, false);
        assert_eq!(picked(&state), Some((4, 4..5)));
        state.click_line(4, 0, 2, true);
        assert_eq!(picked(&state), Some((4, 2..5)), "stretched up to line 2");
        state.click_line(4, 1, 9, true);
        assert_eq!(picked(&state), Some((4, 9..10)), "another hunk starts over");
        state.click_line(4, 1, 9, false);
        assert_eq!(picked(&state), None);

        state.click_hunk(&patch, 4, 1);
        assert_eq!(picked(&state), Some((4, 7..15)));
        state.clear_selection();
        assert_eq!(picked(&state), None);
    }

    /// Clicking a hunk's header in the drawn patch picks its lines.
    #[test]
    fn clicking_a_hunk_header_picks_the_hunk() {
        let mut harness = harness(GitPatch::parse(MULTI), 1600.0);
        harness.run();
        harness
            .get_by_role_and_label(Role::Button, "@@ -1,3 +1,4 @@")
            .click_accesskit();
        harness.run();
        let PatchUi { patch, state } = harness.state();
        let main = patch.file_named("main.rs").unwrap();
        let picked = state.selection().unwrap();
        assert_eq!(picked.file, main);
        assert_eq!(picked.lines, patch.files()[main].hunks[0].lines);
    }

    /// A pick's line numbers are the new file's when it has any, else the
    /// old file's for deletions alone; `lines_in` maps them back.
    #[test]
    fn line_spans_name_a_side_and_map_back() {
        let patch = GitPatch::parse(MULTI);
        let long = &patch.files()[patch.file_named("long.txt").unwrap()];
        let new3 = LineSpan {
            side: DiffSide::New,
            start: 3,
            end: 3,
        };
        let old3 = LineSpan {
            side: DiffSide::Old,
            ..new3
        };
        // -line 3 / +LINE 3 together: the new side's 3.
        assert_eq!(long.line_span(2..4), Some(new3));
        // The deletion alone: the old side's 3.
        assert_eq!(long.line_span(2..3), Some(old3));
        // A context run: new 4-6.
        assert_eq!(
            long.line_span(4..7),
            Some(LineSpan {
                start: 4,
                end: 6,
                ..new3
            })
        );
        assert_eq!(long.lines_in(new3), Some(3..4));
        assert_eq!(long.lines_in(old3), Some(2..3));
        assert_eq!(
            long.lines_in(LineSpan {
                start: 900,
                end: 901,
                ..new3
            }),
            None
        );
        assert_eq!(long.line_span(3..3), None);
    }

    #[test]
    fn renders_summary_files_hunks_and_markers() {
        // Tall enough for the whole patch.
        let mut harness = harness(GitPatch::parse(MULTI), 1600.0);
        harness.run();

        // Fluent wraps the count in bidi isolation marks once the ftl has
        // the key, so match around them.
        harness.get_by_label_contains("files changed");
        // The summary link, then the header button. Since egui 0.36 the path
        // text drawn inside each is no longer a node of its own, so each row
        // reads its path once.
        assert_eq!(shown(&harness, "main.rs"), 2);
        harness.get_by_role_and_label(Role::Link, "main.rs");
        harness.get_by_role_and_label(Role::Button, "main.rs");
        // The hunk header is the button that picks the whole hunk; its text
        // is drawn inside it, so (as the paths above) it reads once.
        assert_eq!(shown(&harness, "@@ -1,3 +1,4 @@"), 1);
        harness.get_by_role_and_label(Role::Button, "@@ -1,3 +1,4 @@");
        assert_eq!(shown(&harness, "    new();"), 1);
        assert_eq!(shown(&harness, "Binary file not shown"), 1);
        assert_eq!(shown(&harness, "No content changes"), 1);

        // Stats drop a zero side: added file.rs is `+2` alone (in the summary
        // and its header), gone.txt `−1` alone; the totals keep both.
        assert_eq!(shown(&harness, "−0"), 0);
        assert_eq!(shown(&harness, "+0"), 0);
        assert_eq!(shown(&harness, "+8"), 1);
        assert_eq!(shown(&harness, "−5"), 1);
        // The rename's old path leads its muted part, in both rows.
        assert_eq!(shown(&harness, "old name.txt → "), 2);
        assert_eq!(shown(&harness, "new name.txt"), 2);
    }

    #[test]
    fn narrow_rows_cut_the_directory_and_keep_the_name() {
        const WIDTH: f32 = 280.0;
        let mut harness = sized_harness(GitPatch::parse(NESTED), egui::vec2(WIDTH, 600.0));
        harness.run();
        // The row widgets carry the whole path.
        harness.get_by_role_and_label(Role::Link, "crates/notedeck_ui/src/diff/patch_view.rs");
        harness.get_by_role_and_label(Role::Button, "crates/notedeck_ui/src/diff/patch_view.rs");

        // The labels are named by their whole text even when cut, so check
        // where they landed: in both rows, directory then name then `+2`, in
        // order and inside the view, so the directory gave up its end.
        let spans = |label: &str| -> Vec<(f64, f64)> {
            harness
                .query_all_by_label(label)
                .map(|n| {
                    let b = n.accesskit_node().bounding_box().expect("laid out");
                    (b.x0, b.x1)
                })
                .collect()
        };
        let dirs = spans("crates/notedeck_ui/src/diff/");
        let names = spans("patch_view.rs");
        let adds = spans("+2");
        assert_eq!((dirs.len(), names.len(), adds.len()), (2, 2, 2));
        for ((dir, name), add) in dirs.iter().zip(&names).zip(&adds) {
            assert!(dir.1 <= name.0 + 0.5, "{dir:?} overlaps {name:?}");
            assert!(name.1 < add.0, "{name:?} runs into {add:?}");
            assert!(add.1 <= WIDTH as f64, "{add:?} is past the view");
        }
        // A root file has no directory part at all: its link and its header
        // button, each read once.
        assert_eq!(harness.query_all_by_label("README.md").count(), 2);
    }

    #[test]
    fn stat_labels_group_thousands_and_drop_zero() {
        assert_eq!(stat_label('+', 0), "");
        assert_eq!(stat_label('+', 17), "+17");
        assert_eq!(stat_label('−', 1655), "−1,655");
        assert_eq!(stat_label('+', 1_234_567), "+1,234,567");
        assert_eq!(stat_label('+', 100_000), "+100,000");
    }

    #[test]
    fn bar_blocks_split_in_proportion() {
        let bar_blocks = |additions, deletions| {
            let BarBlocks { green, red } = bar_blocks(additions, deletions);
            (green, red)
        };
        assert_eq!(bar_blocks(0, 0), (0, 0));
        // Fewer changed lines than blocks: one block each.
        assert_eq!(bar_blocks(2, 0), (2, 0));
        assert_eq!(bar_blocks(1, 1), (1, 1));
        assert_eq!(bar_blocks(1655, 0), (5, 0));
        assert_eq!(bar_blocks(0, 40), (0, 5));
        assert_eq!(bar_blocks(30, 20), (3, 2));
        // A lopsided change still shows its minority side.
        assert_eq!(bar_blocks(1000, 1), (4, 1));
        assert_eq!(bar_blocks(1, 1000), (1, 4));
    }

    #[test]
    fn split_hunk_header_parts_the_range_from_the_function() {
        let heading = split_hunk_header("@@ -1426,8 +1427,9 @@ fn sha_pill(ui: &mut Ui)");
        assert_eq!(
            heading,
            HunkHeading {
                range: "@@ -1426,8 +1427,9 @@",
                context: "fn sha_pill(ui: &mut Ui)",
            }
        );
        let bare = split_hunk_header("@@ -0,0 +1,16 @@");
        assert_eq!(bare.range, "@@ -0,0 +1,16 @@");
        assert_eq!(bare.context, "");
        // No closing `@@`: all of it is the range.
        assert_eq!(split_hunk_header("@@ -1 +1").range, "@@ -1 +1");
    }

    #[test]
    fn split_path_keeps_the_slash_with_the_directory() {
        let split = |dir, name| PathSplit { dir, name };
        assert_eq!(split_path("a/b/c.rs"), split("a/b/", "c.rs"));
        assert_eq!(split_path("c.rs"), split("", "c.rs"));
    }

    #[test]
    fn only_rows_in_view_are_laid_out_and_jumps_land() {
        let mut harness = harness(tall_patch(600), 400.0);
        harness.run();
        assert_eq!(shown(&harness, "big 1"), 1);
        assert_eq!(shown(&harness, "big 600"), 0, "off-screen rows are virtual");
        assert_eq!(harness.state().state.current_file(), None);

        harness.state_mut().state.scroll(PatchScroll::File(1));
        harness.run();
        assert_eq!(shown(&harness, "new"), 1);
        assert_eq!(shown(&harness, "big 1"), 0);
        assert_eq!(harness.state().state.current_file(), Some(1));

        harness.state_mut().state.scroll(PatchScroll::PrevFile);
        harness.run();
        assert_eq!(harness.state().state.current_file(), Some(0));
        assert_eq!(shown(&harness, "big 1"), 1);

        harness.state_mut().state.scroll(PatchScroll::Rows(100));
        harness.run();
        assert_eq!(harness.state().state.current_file(), Some(0));
        // Deep in big.txt: its header is pinned over the top row.
        harness.get_by_role_and_label(Role::Button, "big.txt");
        assert_eq!(shown(&harness, "big 100"), 1);

        harness.state_mut().state.scroll(PatchScroll::NextFile);
        harness.run();
        assert_eq!(harness.state().state.current_file(), Some(1));

        harness.state_mut().state.scroll(PatchScroll::Top);
        harness.run();
        assert_eq!(harness.state().state.current_file(), None);
    }

    /// The rows a reader can read in full at `offset`, worked out row by row
    /// from the geometry rather than by the paging arithmetic: each row's
    /// drawn rect must sit inside the view and below the pinned header.
    /// `None` when no row is readable.
    fn readable(
        patch: &GitPatch,
        state: &GitPatchState,
        offset: f32,
        rows: RowMetrics,
        content: usize,
    ) -> Option<RangeInclusive<usize>> {
        let pinned = state.pinned_cover(patch, offset, rows);
        let mut shown = (0..content).filter(|&r| {
            let top = r as f32 * rows.step - offset;
            top >= pinned - ROW_SLACK && top + rows.height <= state.viewport_height + ROW_SLACK
        });
        let first = shown.next()?;
        Some(first..=shown.next_back().unwrap_or(first))
    }

    /// A sticky note above file `file`'s hunk with line `line`, `rows` rows
    /// tall, as a drawn walk note grows to.
    fn sticky_walk(file: usize, line: usize) -> PatchNote {
        PatchNote {
            file,
            lines: line..line + 1,
            text: "walk".to_string(),
            kind: PatchNoteKind::Walk,
            place: NotePlace::AboveHunk,
            caller_draws: true,
            key: 0,
            sticky: true,
        }
    }

    /// `patch`'s state with `notes` set and each grown to `rows` rows.
    fn noted_state(patch: &GitPatch, notes: Vec<PatchNote>, rows: &[usize]) -> GitPatchState {
        let mut state = GitPatchState::new(patch, &mut Localization::default());
        state.set_notes(patch, notes, 1);
        for (n, &r) in rows.iter().enumerate() {
            state.set_note_rows(n, r);
        }
        state
    }

    /// Paging a page down and back up, from aligned and unaligned offsets,
    /// in views that fit a whole number of rows and views that don't: a page
    /// down starts reading on the row after the last one read (or on that
    /// row's own file header, which a pinned header would otherwise hide),
    /// and a page up ends on the row before the first one read. So no line
    /// is skipped and none is read twice.
    ///
    /// With a sticky note pinned under the header, the page counts the pin
    /// as covering rows too. Where the pin starting makes no page end right
    /// at the next row, a page down may read the note's own rows (and its
    /// hunk's header) again, which the pin restates anyway; never a line of
    /// code, and it never skips one.
    #[test]
    fn a_page_neither_skips_nor_repeats_a_row() {
        let rows = RowMetrics {
            height: 18.0,
            step: 21.0,
        };
        let multi = GitPatch::parse(MULTI);
        let tall = tall_patch(120);
        let cases = [
            (&multi, vec![], vec![]),
            (&tall, vec![], vec![]),
            (&tall, vec![sticky_walk(0, 0)], vec![3]),
            // long.txt's second hunk, under a note on its first's last line,
            // and a note taller than a pin shows.
            (
                &multi,
                vec![
                    PatchNote {
                        place: NotePlace::Under,
                        sticky: false,
                        ..sticky_walk(4, 6)
                    },
                    sticky_walk(4, 7),
                    sticky_walk(4, 0),
                ],
                vec![2, 7, 2],
            ),
        ];
        for (patch, notes, grown) in cases {
            let mut state = noted_state(patch, notes, &grown);
            let content = state.layout(patch);
            // A row a page may read twice: a pinned note's, or its hunk's
            // header.
            let restated = |state: &GitPatchState, r: usize| match state.locate(patch, r) {
                Row::Comment(n, _) => state.line_notes[n].sticky,
                Row::HunkHeader(..) => true,
                _ => false,
            };
            let max = |state: &GitPatchState| content as f32 * rows.step - state.viewport_height;
            for viewport in [100.0, 147.0, 210.0, 333.0] {
                state.viewport_height = viewport;
                for start in (0..content).map(|r| r as f32 * rows.step + [0.0, 7.5][r % 2]) {
                    if start > max(&state) {
                        break;
                    }
                    let Some(read) = readable(patch, &state, start, rows, content) else {
                        continue;
                    };
                    let last = *read.end();
                    let down = state.page_down(patch, start, rows);
                    assert_eq!(down % rows.step, 0.0, "page down lands on a row");
                    if down <= max(&state) {
                        let first = *readable(patch, &state, down, rows, content)
                            .unwrap()
                            .start();
                        let header = state.file_rows.contains(&first);
                        let again = first <= last && (first..=last).all(|r| restated(&state, r));
                        assert!(
                            first == last + 1 || (first == last && header) || again,
                            "viewport {viewport}, from {start}: read to {last}, then from {first}"
                        );
                    }

                    let first = *read.start();
                    let up = state.page_up(patch, start, rows);
                    assert_eq!(up % rows.step, 0.0, "page up lands on a row");
                    if up > 0.0 {
                        let back_last = *readable(patch, &state, up, rows, content).unwrap().end();
                        assert_eq!(
                            back_last + 1,
                            first,
                            "viewport {viewport}, from {start}: read from {first}, back to {back_last}"
                        );
                    }
                }
            }
        }
    }

    /// [`GitPatchState::pinned_note`] agrees with [`GitPatchState::locate`]
    /// on every row: a sticky note pins from the row after its own first
    /// to its hunk's last row (its last line, or that line's notes), worked
    /// out here by walking the rows instead of by the binary searches.
    #[test]
    fn pinned_note_matches_the_rows_it_covers() {
        let patch = GitPatch::parse(MULTI);
        let notes = vec![
            sticky_walk(4, 0),
            PatchNote {
                place: NotePlace::Under,
                sticky: false,
                ..sticky_walk(4, 6)
            },
            sticky_walk(4, 9),
            // Not sticky: never pinned.
            PatchNote {
                sticky: false,
                ..sticky_walk(7, 0)
            },
        ];
        let mut state = noted_state(&patch, notes, &[3, 2, 2, 2]);
        let content = state.layout(&patch);
        let rows: Vec<_> = (0..content).map(|r| state.locate(&patch, r)).collect();
        // Per sticky note, its first row and the row after its hunk.
        let spans: Vec<_> = (0..state.line_notes.len())
            .filter(|&n| state.line_notes[n].sticky)
            .map(|n| {
                let note = &state.line_notes[n];
                let first = rows.iter().position(|&r| r == Row::Comment(n, 0)).unwrap();
                let hunk = note.lines.clone();
                let in_hunk = |r: &Row| match *r {
                    Row::Line(f, i) => f == note.file && hunk.contains(&i),
                    Row::Comment(m, _) => {
                        let m = &state.line_notes[m];
                        m.file == note.file
                            && m.place == NotePlace::Under
                            && m.lines.end == hunk.end
                    }
                    _ => false,
                };
                let end = rows.iter().rposition(in_hunk).unwrap() + 1;
                PinnedNote {
                    note: n,
                    hunk_first_row: first,
                    hunk_end_row: end,
                }
            })
            .collect();
        assert_eq!(spans.len(), 2);
        let mut pinned_rows = 0;
        for (top, row) in rows.iter().enumerate() {
            let want = spans
                .iter()
                .find(|p| p.hunk_first_row < top && top < p.hunk_end_row)
                .copied();
            assert_eq!(state.pinned_note(&patch, top), want, "row {top}: {row:?}");
            pinned_rows += usize::from(want.is_some());
        }
        assert!(pinned_rows > 10, "pinned over {pinned_rows} rows");

        state.set_collapsed(4, true);
        state.layout(&patch);
        assert!((0..state.layout(&patch)).all(|top| state.pinned_note(&patch, top).is_none()));
    }

    /// Notes of every kind, in two files, some taller than a row: an under
    /// note between two sticky notes above long.txt's hunks, a sticky one
    /// under lines (which never pins), and one in a later file.
    fn stepped_notes() -> Vec<PatchNote> {
        vec![
            sticky_walk(4, 0),
            PatchNote {
                place: NotePlace::Under,
                sticky: false,
                ..sticky_walk(4, 6)
            },
            sticky_walk(4, 9),
            // Sticky, but under its line: not a section's note.
            PatchNote {
                place: NotePlace::Under,
                ..sticky_walk(4, 10)
            },
            sticky_walk(7, 0),
        ]
    }

    /// [`GitPatchState::note_first_row`] is the row
    /// [`GitPatchState::locate`] puts each note's first row on, and `None`
    /// while its file is collapsed.
    #[test]
    fn note_first_row_matches_locate() {
        let patch = GitPatch::parse(MULTI);
        let mut state = noted_state(&patch, stepped_notes(), &[3, 2, 2, 1, 4]);
        state.layout(&patch);
        for n in 0..state.line_notes.len() {
            let row = state.note_first_row(&patch, n).unwrap();
            assert_eq!(state.locate(&patch, row), Row::Comment(n, 0), "note {n}");
        }
        state.set_collapsed(4, true);
        state.layout(&patch);
        let collapsed = |n: usize| state.line_notes[n].file == 4;
        for n in 0..state.line_notes.len() {
            assert_eq!(
                state.note_first_row(&patch, n).is_none(),
                collapsed(n),
                "note {n}"
            );
        }
    }

    /// From every top row, a [`PatchScroll::StickyNote`] lands one row above
    /// the next (or previous) pinning note's first row, found here by
    /// walking the rows instead of searching the notes: back from the first
    /// goes to the top, and past the last there's nowhere to go. A collapsed
    /// file's notes are stepped over.
    #[test]
    fn sticky_note_steps_land_on_each_note_in_turn() {
        let patch = GitPatch::parse(MULTI);
        let mut state = noted_state(&patch, stepped_notes(), &[3, 2, 2, 1, 4]);
        for collapse in [None, Some(4)] {
            if let Some(f) = collapse {
                state.set_collapsed(f, true);
            }
            let content = state.layout(&patch);
            let tops: Vec<usize> = (0..content)
                .filter(|&r| match state.locate(&patch, r) {
                    Row::Comment(n, 0) => state.line_notes[n].pins(),
                    _ => false,
                })
                .map(|r| r - 1)
                .collect();
            assert_eq!(tops.len(), [3, 1][usize::from(collapse.is_some())]);
            for top in 0..content {
                let next = tops.iter().copied().find(|&t| t > top);
                let prev = tops.iter().rev().copied().find(|&t| t < top);
                let prev = prev.or((top > 0).then_some(0));
                assert_eq!(
                    state.sticky_note_top(&patch, top, NoteStep::Next),
                    next,
                    "next from {top}, {collapse:?} collapsed"
                );
                assert_eq!(
                    state.sticky_note_top(&patch, top, NoteStep::Prev),
                    prev,
                    "prev from {top}, {collapse:?} collapsed"
                );
            }
        }
    }

    /// A walk note's drawer: three labels, about three rows.
    fn three_labels(ui: &mut Ui, _: &PatchNote) {
        ui.label("walk one");
        ui.label("walk two");
        ui.label("walk three");
    }

    /// A 120-line patch with a sticky walk note over its first file's hunk,
    /// drawn by `draw`.
    fn pinned_harness(draw: fn(&mut Ui, &PatchNote)) -> Harness<'static, PatchUi> {
        let patch = tall_patch(120);
        let mut state = GitPatchState::new(&patch, &mut Localization::default());
        state.set_notes(&patch, vec![sticky_walk(0, 0)], 1);
        Harness::builder()
            .with_size(egui::vec2(800.0, 400.0))
            .build_ui_state(
                move |ui, PatchUi { patch, state }: &mut PatchUi| {
                    let mut draw = draw;
                    git_patch_ui_with(patch, state, ui, Some(&mut draw));
                },
                PatchUi { patch, state },
            )
    }

    /// A sticky note stays in view while its hunk is read, under the pinned
    /// file header; it's gone once the view jumps to the next file, and near
    /// the hunk's end its bottom is pushed up to the hunk's last row.
    #[test]
    fn a_sticky_note_pins_while_its_hunk_is_read() {
        let mut harness = pinned_harness(three_labels);
        harness.run();
        assert!(
            harness.state().state.note_rows[0] >= 2,
            "grew to its labels"
        );

        harness.state_mut().state.scroll(PatchScroll::Rows(60));
        harness.run();
        assert_eq!(shown(&harness, "big 1"), 0, "its own rows are far above");
        assert_eq!(shown(&harness, "walk one"), 1, "pinned");
        harness.get_by_role_and_label(Role::Button, "big.txt");

        harness.state_mut().state.scroll(PatchScroll::File(1));
        harness.run();
        assert_eq!(shown(&harness, "walk one"), 0);

        // The view's top two rows from the hunk's end.
        let PatchUi { patch, state } = harness.state();
        let pin = state.pinned_note(patch, 60).unwrap();
        let end = pin.hunk_end_row;
        let step = harness.state().state.offset / state.file_rows[1] as f32;
        harness.state_mut().state.scroll(PatchScroll::Top);
        harness.run();
        harness
            .state_mut()
            .state
            .scroll(PatchScroll::Rows(end as isize - 2));
        harness.run();
        let PatchUi { patch, state } = harness.state();
        let offset = state.offset;
        let rows = RowMetrics {
            height: step - harness.ctx.global_style().spacing.item_spacing.y,
            step,
        };
        let pin = state
            .pinned_note(patch, row_at(offset, step))
            .expect("still pinned");
        let span = state.pin_span(pin, offset, rows);
        let hunk_bottom = end as f32 * step - (step - rows.height);
        assert!(
            span.bottom <= hunk_bottom + 0.01,
            "{span:?} vs {hunk_bottom}"
        );
        assert!(span.top < offset + step, "pushed up: {span:?}");
        assert_eq!(shown(&harness, "big 120"), 1);
    }

    /// A click on a pinned note goes to the note, not to the line whose
    /// gutter is under it: nothing is picked. The same click below the pin
    /// picks that line. The note draws no widgets of its own, which would
    /// take the click themselves: only the pin stands in its way.
    #[test]
    fn a_click_on_a_pinned_note_picks_nothing_under_it() {
        let mut harness = pinned_harness(|ui, _| ui.add_space(50.0));
        harness.run();
        harness.state_mut().state.scroll(PatchScroll::Rows(60));
        harness.run();
        let rows = harness.state().state.note_rows[0];
        // Row 60 is under the pinned header and the pin covers the next
        // `rows`; line `k` is row `7 + k`.
        let under = format!("big {}", 61 - 7);
        let below = format!("big {}", 61 + rows + 1 - 7);
        let click = |harness: &mut Harness<'_, PatchUi>, label: &str| {
            let y = harness
                .query_all_by_label(label)
                .find(|n| n.accesskit_node().role() == Role::Label)
                .unwrap_or_else(|| panic!("{label} laid out"))
                .rect()
                .center()
                .y;
            let pos = egui::pos2(12.0, y);
            harness.event(egui::Event::PointerMoved(pos));
            harness.step();
            for pressed in [true, false] {
                harness.event(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                });
                harness.step();
            }
            harness.run();
        };
        click(&mut harness, &under);
        assert_eq!(harness.state().state.selection(), None);
        click(&mut harness, &below);
        assert!(
            harness.state().state.selection().is_some(),
            "{below} picked"
        );
    }

    /// A pin cut short by its cap gets a chevron that opens it to half the
    /// view and closes it again; new notes close it.
    #[test]
    fn a_capped_pin_opens_with_its_chevron() {
        let patch = tall_patch(120);
        let mut state = GitPatchState::new(&patch, &mut Localization::default());
        state.set_notes(&patch, vec![sticky_walk(0, 0)], 1);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(800.0, 400.0))
            .build_ui_state(
                |ui, PatchUi { patch, state }: &mut PatchUi| {
                    let mut draw = |ui: &mut Ui, _: &PatchNote| {
                        for line in ["one", "two", "three", "four", "five", "six", "seven"] {
                            ui.label(format!("walk {line}"));
                        }
                    };
                    git_patch_ui_with(patch, state, ui, Some(&mut draw));
                },
                PatchUi { patch, state },
            );
        harness.run();
        harness.state_mut().state.scroll(PatchScroll::Rows(60));
        harness.run();
        assert!(harness.state().state.note_rows[0] > PINNED_NOTE_ROWS);
        let step = harness.state().state.offset / 60.0;
        let cover = |h: &Harness<'_, PatchUi>| {
            let PatchUi { patch, state } = h.state();
            let rows = RowMetrics {
                height: step - h.ctx.global_style().spacing.item_spacing.y,
                step,
            };
            state.pinned_cover(patch, state.offset, rows)
        };
        let closed = cover(&harness);
        assert!(closed <= (1 + PINNED_NOTE_ROWS) as f32 * step, "{closed}");

        harness
            .get_by_role_and_label(Role::Button, "Show more")
            .click_accesskit();
        harness.run();
        assert_eq!(harness.state().state.pinned_open, Some(0));
        let open = cover(&harness);
        assert!(open > closed && open <= step + 200.0, "{closed} -> {open}");

        harness
            .get_by_role_and_label(Role::Button, "Show less")
            .click_accesskit();
        harness.run();
        assert_eq!(harness.state().state.pinned_open, None);

        harness.state_mut().state.pinned_open = Some(0);
        let PatchUi { patch, state } = harness.state_mut();
        state.set_notes(patch, vec![sticky_walk(0, 0)], 2);
        assert_eq!(state.pinned_open, None, "new notes close it");
    }

    /// A patch swapped in where another was scrolled opens at the top when
    /// each has its own salt, and swapping the first back returns to where it
    /// was left, not to where the second was scrolled. With one shared salt
    /// the new patch would inherit the old one's offset from egui's memory:
    /// the review queue's "next card opens halfway down its diff".
    #[test]
    fn a_salted_patch_keeps_its_own_scroll() {
        let PatchUi { patch, state } = salted_tall_patch("first");
        let mut harness = Harness::builder()
            .with_size(egui::vec2(800.0, 400.0))
            .build_ui_state(
                |ui, PatchUi { patch, state }: &mut PatchUi| git_patch_ui(patch, state, ui),
                PatchUi { patch, state },
            );
        harness.run();
        harness.state_mut().state.scroll(PatchScroll::Pages(2.0));
        harness.run();
        let scrolled = harness.state().state.offset;
        assert!(scrolled > 0.0, "the first patch scrolled");

        let first = std::mem::replace(harness.state_mut(), salted_tall_patch("second"));
        harness.run();
        assert_eq!(
            harness.state().state.offset,
            0.0,
            "a new patch opens at the top"
        );
        harness.state_mut().state.scroll(PatchScroll::Pages(1.0));
        harness.run();
        let second = harness.state().state.offset;
        assert!(
            second > 0.0 && second != scrolled,
            "the second scrolled elsewhere"
        );

        *harness.state_mut() = first;
        harness.run();
        assert_eq!(
            harness.state().state.offset,
            scrolled,
            "back where it was left"
        );
    }

    /// A state rebuilt for a patch egui already scrolled (a reloaded diff
    /// under the same salt) measures a request made before its first pass
    /// from where the view really is, not from its own zeroed offset.
    #[test]
    fn a_rebuilt_state_scrolls_from_the_real_offset() {
        let PatchUi { patch, state } = salted_tall_patch("reloaded");
        let mut harness = Harness::builder()
            .with_size(egui::vec2(800.0, 400.0))
            .build_ui_state(
                |ui, PatchUi { patch, state }: &mut PatchUi| git_patch_ui(patch, state, ui),
                PatchUi { patch, state },
            );
        harness.run();
        harness.state_mut().state.scroll(PatchScroll::Rows(1));
        harness.run();
        let step = harness.state().state.offset;
        harness.state_mut().state.scroll(PatchScroll::Pages(2.0));
        harness.run();
        let scrolled = harness.state().state.offset;
        assert!(scrolled > 3.0 * step, "paged well past three rows");

        *harness.state_mut() = salted_tall_patch("reloaded");
        harness.state_mut().state.scroll(PatchScroll::Rows(3));
        harness.run();
        assert_eq!(
            harness.state().state.offset,
            scrolled + 3.0 * step,
            "three rows on from where the view was"
        );
    }

    /// A 600-line patch and a fresh state for it, salted with `salt`.
    fn salted_tall_patch(salt: &str) -> PatchUi {
        let patch = tall_patch(600);
        let state = GitPatchState::new(&patch, &mut Localization::default()).with_id_salt(salt);
        PatchUi { patch, state }
    }

    /// In the widget, pages move by whole rows: a page down lands on a row
    /// boundary short of a full view, two pages up return to the top, and a
    /// half page lands on a row too.
    #[test]
    fn pages_scroll_the_view_by_whole_rows() {
        let mut harness = harness(tall_patch(600), 400.0);
        harness.run();
        let offset = |h: &Harness<'_, PatchUi>| h.state().state.offset;
        // One row's step, as the widget lays it out.
        harness.state_mut().state.scroll(PatchScroll::Rows(1));
        harness.run();
        let step = offset(&harness);
        harness.state_mut().state.scroll(PatchScroll::Top);
        harness.run();
        let on_a_row = |y: f32| (y / step - (y / step).round()).abs() < 1e-3;

        harness.state_mut().state.scroll(PatchScroll::Pages(1.0));
        harness.run();
        let paged = offset(&harness);
        let viewport = harness.state().state.viewport_height;
        assert!(on_a_row(paged), "{paged} is on a {step}pt row");
        assert!(
            paged <= viewport && paged > viewport - 2.0 * step,
            "{paged} vs {viewport}"
        );

        harness.state_mut().state.scroll(PatchScroll::Pages(1.0));
        harness.run();
        assert!(on_a_row(offset(&harness)));
        harness.state_mut().state.scroll(PatchScroll::Pages(-1.0));
        harness.run();
        harness.state_mut().state.scroll(PatchScroll::Pages(-1.0));
        harness.run();
        assert_eq!(offset(&harness), 0.0, "back at the top");

        harness.state_mut().state.scroll(PatchScroll::Pages(0.5));
        harness.run();
        let half = offset(&harness);
        assert!(
            on_a_row(half) && half > 0.0 && half < paged,
            "half a page: {half}"
        );
    }

    #[test]
    fn huge_files_start_collapsed_and_expand_on_click() {
        let mut harness = harness(tall_patch(COLLAPSE_LINES + 1), 400.0);
        harness.run();
        assert!(harness.state().state.is_collapsed(0));
        assert!(!harness.state().state.is_collapsed(1));
        assert_eq!(shown(&harness, "big 1"), 0);
        assert_eq!(shown(&harness, "new"), 1);

        harness
            .get_by_role_and_label(Role::Button, "big.txt")
            .click_accesskit();
        harness.run();
        assert!(!harness.state().state.is_collapsed(0));
        assert_eq!(shown(&harness, "big 1"), 1);
    }

    #[test]
    fn pinned_header_names_the_file_under_the_top_edge() {
        let mut harness = harness(GitPatch::parse(MULTI), 500.0);
        // Row 27 is inside long.txt, whose header (row 20) is above the view.
        harness.state_mut().state.scroll(PatchScroll::Rows(27));
        harness.run();
        assert_eq!(harness.state().state.current_file(), Some(4));
        harness.get_by_role_and_label(Role::Button, "long.txt");
        assert!(harness
            .query_by_role_and_label(Role::Button, "keep.txt")
            .is_none());

        harness.state_mut().state.scroll(PatchScroll::Bottom);
        harness.run();
        assert_eq!(shown(&harness, "no eol now"), 1);
    }

    /// One changed line each way, numbered so its gutter labels are unique.
    const ONE_CHANGE: &str =
        "diff --git a/x.txt b/x.txt\n--- a/x.txt\n+++ b/x.txt\n@@ -10 +10 @@\n-old\n+new\n";

    /// A harness with the chrome's zero horizontal item spacing, which the
    /// diff rows must not depend on; `render` attaches the software renderer.
    fn chrome_harness(patch: GitPatch, render: bool) -> Harness<'static, PatchUi> {
        let mut builder = Harness::builder()
            .with_size(egui::vec2(400.0, 300.0))
            .allow_missing_glyphs();
        if render {
            builder = builder.renderer(notedeck::software_renderer());
        }
        builder.build_ui_state(
            |ui, PatchUi { patch, state }| {
                ui.spacing_mut().item_spacing.x = 0.0;
                git_patch_ui(patch, state, ui)
            },
            PatchUi::new(patch),
        )
    }

    /// A node's screen x-extent and the height of its middle.
    struct Span {
        left: f64,
        right: f64,
        mid_y: f64,
    }

    /// Screen x-extent of the one node labelled `label`.
    fn span(harness: &Harness<'_, PatchUi>, label: &str) -> Span {
        let b = harness
            .get_by_label(label)
            .accesskit_node()
            .bounding_box()
            .expect("laid out");
        Span {
            left: b.x0,
            right: b.x1,
            mid_y: (b.y0 + b.y1) / 2.0,
        }
    }

    #[test]
    fn diff_line_columns_sit_at_fixed_gaps() {
        let mut harness = chrome_harness(GitPatch::parse(ONE_CHANGE), false);
        harness.run();
        // Numbers, marker, content: each column a fixed gap after the last,
        // even with no item spacing to lean on. (Rounding to pixels moves an
        // edge by up to one.)
        for (gutter, marker, content) in [("  10     ", "-", "old"), ("       10", "+", "new")] {
            let (gutter, marker, content) = (
                span(&harness, gutter),
                span(&harness, marker),
                span(&harness, content),
            );
            let gap = marker.left - gutter.right;
            assert!((gap - GUTTER_GAP as f64).abs() <= 1.0, "gutter gap {gap}");
            let gap = content.left - marker.right;
            assert!((gap - MARKER_GAP as f64).abs() <= 1.0, "marker gap {gap}");
        }
    }

    #[test]
    #[ignore] // requires lavapipe — run via scripts/snapshot-test
    fn diff_row_tints_rasterize_across_the_row() {
        let mut harness = chrome_harness(GitPatch::parse(ONE_CHANGE), true);
        harness.run();
        let old = span(&harness, "old");
        let new = span(&harness, "new");
        // Rasterize: tessellates the row fills, which a harness that only
        // runs never does.
        let image = harness.render().expect("software render");
        let ppp = harness.ctx.pixels_per_point() as f64;
        // Well past the end of the text, the row is still tinted its hue.
        let at = |y: f64| image.get_pixel((300.0 * ppp) as u32, (y * ppp) as u32).0;
        let [r, g, _, _] = at(old.mid_y);
        assert!(r > g + 8, "deleted row not red at the far edge: {r},{g}");
        let [r, g, _, _] = at(new.mid_y);
        assert!(g > r + 8, "inserted row not green at the far edge: {r},{g}");
    }

    /// A commit changing one image in place, adding another, and changing a
    /// binary file that isn't one.
    const IMAGES: &str = "\
diff --git a/shot.png b/shot.png
index 1111111..2222222 100644
Binary files a/shot.png and b/shot.png differ
diff --git a/new.png b/new.png
new file mode 100644
index 0000000..3333333
Binary files /dev/null and b/new.png differ
diff --git a/data.bin b/data.bin
index 4444444..5555555 100644
Binary files a/data.bin and b/data.bin differ
";

    /// A flat `w`×`h` side, uploaded to `ctx`.
    fn image_side(ctx: &egui::Context, w: usize, h: usize, bytes: u64) -> ImageSide {
        let pixels = egui::ColorImage::filled([w, h], Color32::from_rgb(200, 80, 40));
        ImageSide::Shown(PatchImage {
            texture: notedeck::media::load_texture_checked(ctx, "side", pixels, Default::default()),
            width: w as u32,
            height: h as u32,
            bytes,
        })
    }

    /// The images patch in a harness, with `shot.png` given both sides and
    /// `new.png` its after.
    fn image_harness() -> Harness<'static, PatchUi> {
        let mut harness = harness(GitPatch::parse(IMAGES), 900.0);
        let ctx = harness.ctx.clone();
        let mut i18n = Localization::no_bidi();
        let state = &mut harness.state_mut().state;
        let shot = FileImages {
            old: Some(image_side(&ctx, 120, 80, 142 * 1024)),
            new: Some(image_side(&ctx, 160, 90, 9_542_000)),
            ..Default::default()
        };
        state.set_file_images(0, shot, &mut i18n);
        let added = FileImages {
            old: None,
            new: Some(image_side(&ctx, 64, 64, 812)),
            ..Default::default()
        };
        state.set_file_images(1, added, &mut i18n);
        harness.run();
        harness
    }

    /// A changed image shows its before and after, captioned with their
    /// sizes; an added one only its after; a binary file with no images
    /// keeps its note.
    #[test]
    fn binary_images_show_before_and_after() {
        let harness = image_harness();
        for caption in [
            "before 120×80 · 142 KB",
            "after 160×90 · 9.1 MB",
            "after 64×64 · 812 B",
        ] {
            assert_eq!(shown(&harness, caption), 2, "{caption}: image + caption");
        }
        assert_eq!(
            harness.query_all_by_role(Role::Image).count(),
            3,
            "one image per side shown"
        );
        assert_eq!(shown(&harness, "Binary file not shown"), 1, "data.bin");
    }

    /// An image file's rows follow its header, as many as its tallest side
    /// and caption need, and the next file's header comes after them.
    /// Collapsing the file hides them.
    #[test]
    fn image_rows_span_the_tallest_side() {
        let mut harness = image_harness();
        let PatchUi { patch, state } = harness.state_mut();
        let total = state.layout(patch);
        let rows: Vec<_> = (0..total).map(|r| state.locate(patch, r)).collect();
        let shot = state.file_rows[0];
        let added = state.file_rows[1];
        assert_eq!(rows[shot], Row::FileHeader(0));
        let image_rows = added - shot - 1;
        assert!(
            image_rows > 3,
            "90pt image + caption span rows: {image_rows}"
        );
        for (part, row) in rows[shot + 1..added].iter().enumerate() {
            assert_eq!(*row, Row::Image(0, part));
        }
        assert_eq!(rows[added], Row::FileHeader(1));
        assert_eq!(rows[state.file_rows[2] + 1], Row::Note(2));

        state.set_collapsed(0, true);
        assert_eq!(state.layout(patch), total - image_rows);
    }

    /// A model side is captioned with its triangles and size, drawn like an
    /// image, and a drag on it or a double-click comes back as that side's
    /// [`ModelInput`].
    #[test]
    fn model_sides_report_drags_and_double_clicks() {
        let mut harness = harness(GitPatch::parse(IMAGES), 900.0);
        let mut i18n = Localization::no_bidi();
        let model = |id, triangles, bytes| {
            Some(ImageSide::Model(PatchModel {
                texture: egui::TextureId::User(id),
                size: egui::vec2(160.0, 120.0),
                triangles,
                bytes,
            }))
        };
        let models = FileImages {
            old: model(1, 12, 2048),
            new: model(2, 1, 812),
            kind: MediaKind::Model,
        };
        harness
            .state_mut()
            .state
            .set_file_images(0, models, &mut i18n);
        harness.run();
        let after = "after 3D model · 1 triangle · 812 B";
        assert_eq!(shown(&harness, "before 3D model · 12 triangles · 2 KB"), 2);
        assert_eq!(shown(&harness, after), 2, "image + caption");
        assert_eq!(harness.query_all_by_role(Role::Image).count(), 2);
        assert_eq!(harness.state_mut().state.take_model_input(), None);

        let center = harness
            .query_all_by_label(after)
            .find(|n| n.accesskit_node().role() == Role::Image)
            .expect("after model drawn")
            .rect()
            .center();
        let button = |pressed| egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        harness.event(egui::Event::PointerMoved(center));
        harness.event(button(true));
        harness.step();
        harness.event(egui::Event::PointerMoved(center + egui::vec2(30.0, 10.0)));
        harness.step();
        let input = harness
            .state_mut()
            .state
            .take_model_input()
            .expect("a drag");
        assert_eq!((input.file, input.side), (0, DiffSide::New));
        let ModelGesture::Orbit(delta) = input.gesture else {
            panic!("expected an orbit, got {:?}", input.gesture);
        };
        assert!(delta.x > 0.0, "{delta:?}");
        harness.event(button(false));
        harness.step();
        harness.state_mut().state.take_model_input();

        // A frame per press and release, close enough in time to count as
        // a double-click (kittest otherwise steps a quarter second a frame).
        harness.event(egui::Event::PointerMoved(center));
        harness.step();
        for (i, pressed) in [true, false, true, false].into_iter().enumerate() {
            harness.input_mut().time = Some(100.0 + i as f64 * 0.05);
            harness.event(button(pressed));
            harness.step();
        }
        let input = harness.state_mut().state.take_model_input();
        assert_eq!(
            input.map(|i| (i.side, i.gesture)),
            Some((DiffSide::New, ModelGesture::Reset))
        );
    }

    /// With no side it can draw, the file keeps one note row, saying why.
    #[test]
    fn unshown_images_say_why_in_the_note() {
        let mut harness = harness(GitPatch::parse(IMAGES), 900.0);
        let mut i18n = Localization::no_bidi();
        let big = FileImages {
            old: Some(ImageSide::TooLarge { bytes: 9_542_000 }),
            new: Some(ImageSide::Omitted),
            ..Default::default()
        };
        harness.state_mut().state.set_file_images(0, big, &mut i18n);
        harness.run();
        assert_eq!(shown(&harness, "before: too large to show (9.1 MB)"), 1);
        assert_eq!(shown(&harness, "Binary file not shown"), 2);
        assert_eq!(harness.query_all_by_role(Role::Image).count(), 0);

        // A model's sides say "3D model", not "image".
        let model = FileImages {
            old: Some(ImageSide::Unreadable),
            new: Some(ImageSide::Omitted),
            kind: MediaKind::Model,
        };
        harness
            .state_mut()
            .state
            .set_file_images(1, model, &mut i18n);
        harness.run();
        assert_eq!(
            shown(&harness, "before: not a 3D model that could be read"),
            1
        );
    }
}
