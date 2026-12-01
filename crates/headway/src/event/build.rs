//! Builders: one [`NoteBuilder`] per headway event kind, the write-side inverse
//! of [`parse`](fn@super::parse).

use nostrdb::{NoteBuildOptions, NoteBuilder};
use nostrdb_net::{NoteId, Pubkey};

use super::attachment::{Attachment, write_attachments};
use super::kinds::{
    KIND_BLOCKERS, KIND_BOARD, KIND_COMMENT, KIND_COVER_NOTE, KIND_ISSUE, KIND_LABEL,
    KIND_PLACEMENT, KIND_RELATED, KIND_RELATION, KIND_REVIEW, KIND_REVIEW_SOURCE, KIND_SEQUENCE,
    KIND_VIEW, NS_SUBJECT, NS_TAG,
};
use super::model::{
    COL_ARCHIVED, ColumnDef, Field, LineSide, ReviewFields, ReviewLocation, ReviewSource,
    ReviewSourceError,
};
use super::parse::Container;
use crate::query::{GroupBy, SortBy, ViewSpec};

fn base<'a>(kind: u32, content: &'a str) -> NoteBuilder<'a> {
    NoteBuilder::new()
        .content(content)
        .kind(kind)
        .options(NoteBuildOptions::default())
}

/// Build a board event (kind 30619) with its ordered columns. A live board; see
/// [`build_board_def`] for one that can carry the deleted tombstone.
pub fn build_board<'a>(
    board_id: &str,
    title: &str,
    description: &str,
    columns: &[ColumnDef],
) -> NoteBuilder<'a> {
    build_board_def(
        board_id,
        BoardDef {
            title,
            description,
            columns,
            deleted: false,
            emoji: None,
        },
    )
}

/// A board definition as [`build_board_def`] writes it: everything a kind-30619
/// board event carries but its slug. Every republish of a board passes the
/// fields it isn't changing through from the current view, so an edit to one
/// (a rename, a column move) never drops another (the emoji, the tombstone).
#[derive(Clone, Copy, Debug)]
pub struct BoardDef<'a> {
    /// The board's display title (`["title", …]`).
    pub title: &'a str,
    /// The board's description (`["description", …]`), left out when empty.
    pub description: &'a str,
    /// The board's ordered columns (`["col", id, name, "terminal"?]`).
    pub columns: &'a [ColumnDef],
    /// The tombstone flag (a bare `["deleted"]`). An edit that isn't a delete
    /// or restore passes the view's own flag through, so it never revives (or
    /// deletes) the board.
    pub deleted: bool,
    /// The emoji shown beside the board's name (`["emoji", "🚀"]`), `None` for
    /// none. A plain glyph, unlike NIP-30's three-element custom-emoji tag, so
    /// a NIP-30 reader finds no image URL and leaves it alone.
    pub emoji: Option<&'a str>,
}

/// Build a board event (kind 30619), tombstoned when `deleted`.
///
/// Deleting a board republishes its definition with a bare `["deleted"]` tag,
/// the board-level counterpart of a card's `__deleted__` placement: the
/// addressable slot's latest revision wins, so the board drops out of listings
/// while its cards, columns and title stay intact, and republishing without the
/// tag restores it. Every republish of a board definition passes the board's
/// current flag through, so an edit to a deleted board never revives it.
pub fn build_board_def<'a>(board_id: &str, def: BoardDef) -> NoteBuilder<'a> {
    let mut b = base(KIND_BOARD, "")
        .start_tag()
        .tag_str("d")
        .tag_str(board_id)
        .start_tag()
        .tag_str("title")
        .tag_str(def.title);

    if def.deleted {
        b = b.start_tag().tag_str("deleted");
    }

    if !def.description.is_empty() {
        b = b
            .start_tag()
            .tag_str("description")
            .tag_str(def.description);
    }

    if let Some(emoji) = def.emoji {
        b = b.start_tag().tag_str("emoji").tag_str(emoji);
    }

    for col in def.columns {
        b = b
            .start_tag()
            .tag_str("col")
            .tag_str(&col.id)
            .tag_str(&col.name);
        // A terminal column carries a trailing "terminal" marker; a plain column
        // omits it, so old readers ignore the extra element and old boards parse
        // as all-non-terminal (falling back to last-column doneness).
        if col.terminal {
            b = b.tag_str("terminal");
        }
    }

    b
}

/// Build a card (NIP-34 issue, kind 1621) anchored to `board_addr`. The body is
/// the event content; `subject` is the initial title.
pub fn build_issue<'a>(board_addr: &str, subject: &str, body: &'a str) -> NoteBuilder<'a> {
    base(KIND_ISSUE, body)
        .start_tag()
        .tag_str("a")
        .tag_str(board_addr)
        .start_tag()
        .tag_str("subject")
        .tag_str(subject)
}

/// Build a placement event (kind 30620) assigning `issue` to `col` at `rank`.
pub fn build_placement<'a>(
    board_id: &str,
    board_addr: &str,
    issue: &NoteId,
    col: &str,
    rank: &str,
) -> NoteBuilder<'a> {
    base(KIND_PLACEMENT, "")
        .start_tag()
        .tag_str("d")
        .tag_str(&format!("{board_id}:{}", issue.hex()))
        .start_tag()
        .tag_str("a")
        .tag_str(board_addr)
        .start_tag()
        .tag_str("e")
        .tag_id(issue.bytes())
        .start_tag()
        .tag_str("col")
        .tag_str(col)
        .start_tag()
        .tag_str("rank")
        .tag_str(rank)
}

/// Build an *archive* placement for `issue`: a placement into the
/// [`COL_ARCHIVED`] sentinel that also records `from_col`, the column the card
/// is being archived from, so a later restore can put it back where it was.
/// `rank` is preserved (reuse the card's current rank) so restore keeps its slot.
pub fn build_archive_placement<'a>(
    board_id: &str,
    board_addr: &str,
    issue: &NoteId,
    from_col: &str,
    rank: &str,
) -> NoteBuilder<'a> {
    build_placement(board_id, board_addr, issue, COL_ARCHIVED, rank)
        .start_tag()
        .tag_str("from")
        .tag_str(from_col)
}

/// Build a subject (title) edit for `issue` (NIP-32 label, `#subject`).
pub fn build_subject_edit<'a>(issue: &NoteId, subject: &str) -> NoteBuilder<'a> {
    base(KIND_LABEL, "")
        .start_tag()
        .tag_str("e")
        .tag_id(issue.bytes())
        .start_tag()
        .tag_str("L")
        .tag_str(NS_SUBJECT)
        .start_tag()
        .tag_str("l")
        .tag_str(subject)
        .tag_str(NS_SUBJECT)
}

/// Build a scalar [`Field`] edit for `issue` (NIP-32 label in the field's `L`
/// namespace, carrying one `l` value). Republishing supersedes it
/// latest-authorised-wins, so an empty (or, for priority, `"none"`) `value`
/// clears the field. The value is the field's wire form — e.g. `Priority::as_str`,
/// a `Date`'s `YYYY-MM-DD`, or an estimate's decimal.
pub fn build_field<'a>(issue: &NoteId, field: Field, value: &str) -> NoteBuilder<'a> {
    let ns = field.namespace();
    base(KIND_LABEL, "")
        .start_tag()
        .tag_str("e")
        .tag_id(issue.bytes())
        .start_tag()
        .tag_str("L")
        .tag_str(ns)
        .start_tag()
        .tag_str("l")
        .tag_str(value)
        .tag_str(ns)
}

/// Build a label event for `issue` (NIP-32, `#t` namespace), one `l` per label.
///
/// Generic over the label string type so both `&[&str]` (e.g. seed literals) and
/// `&[String]` callers work without an intermediate allocation.
pub fn build_labels<'a, S: AsRef<str>>(issue: &NoteId, labels: &[S]) -> NoteBuilder<'a> {
    let mut b = base(KIND_LABEL, "")
        .start_tag()
        .tag_str("e")
        .tag_id(issue.bytes())
        .start_tag()
        .tag_str("L")
        .tag_str(NS_TAG);

    for label in labels {
        b = b
            .start_tag()
            .tag_str("l")
            .tag_str(label.as_ref())
            .tag_str(NS_TAG);
    }

    b
}

/// Build a relation event (kind 30621) making `child` a subissue of `parent`,
/// or detaching it when `parent` is `None`. Addressable on the child, so the
/// newest authorised relation is the child's one parent slot.
pub fn build_relation<'a>(child: &NoteId, parent: Option<&NoteId>) -> NoteBuilder<'a> {
    let mut b = base(KIND_RELATION, "")
        .start_tag()
        .tag_str("d")
        .tag_str(&child.hex())
        .start_tag()
        .tag_str("e")
        .tag_id(child.bytes());

    if let Some(parent) = parent {
        b = b.start_tag().tag_str("parent").tag_id(parent.bytes());
    }

    b
}

/// Build a blockers event (kind 30624) recording the complete set of cards
/// `blocked` is blocked by, one `blocked-by` tag per blocker. Addressable on the
/// blocked card (`d` = its id), so the newest authorised set wins — passing an
/// empty `blockers` clears every dependency. The `e` tag mirrors `d` so the
/// card-anchored fan-out ([`card_meta_filter`](super::card_meta_filter)) can reach it by the blocked card.
pub fn build_blockers<'a>(blocked: &NoteId, blockers: &[NoteId]) -> NoteBuilder<'a> {
    let mut b = base(KIND_BLOCKERS, "")
        .start_tag()
        .tag_str("d")
        .tag_str(&blocked.hex())
        .start_tag()
        .tag_str("e")
        .tag_id(blocked.bytes());

    for blocker in blockers {
        b = b.start_tag().tag_str("blocked-by").tag_id(blocker.bytes());
    }

    b
}

/// Build a related-to event (kind 30625) recording the complete set of cards
/// `card` is related to, one `related` tag per partner. Addressable on `card`
/// (`d` = its id), so the newest authorised set wins — passing an empty `related`
/// clears every relation on this endpoint. The `e` tag mirrors `d` so the
/// card-anchored fan-out ([`card_meta_filter`](super::card_meta_filter)) can reach it by `card`. The
/// relation is symmetric, so it is stored on one endpoint only and the reducer
/// renders it on both.
pub fn build_related<'a>(card: &NoteId, related: &[NoteId]) -> NoteBuilder<'a> {
    let mut b = base(KIND_RELATED, "")
        .start_tag()
        .tag_str("d")
        .tag_str(&card.hex())
        .start_tag()
        .tag_str("e")
        .tag_id(card.bytes());

    for other in related {
        b = b.start_tag().tag_str("related").tag_id(other.bytes());
    }

    b
}

/// Build a sequence event (kind 30622) positioning `issue` at fractional `rank`
/// within `container`. Addressable by `d = <container>:<issue-id>` so republishing
/// supersedes the previous position latest-authorised-wins. `rank` comes from
/// [`rank_between`](super::rank_between), the same kernel that ranks cards within a column.
pub fn build_sequence<'a>(container: &Container, issue: &NoteId, rank: &str) -> NoteBuilder<'a> {
    base(KIND_SEQUENCE, "")
        .start_tag()
        .tag_str("d")
        .tag_str(&format!("{}:{}", container.wire(), issue.hex()))
        .start_tag()
        .tag_str("e")
        .tag_id(issue.bytes())
        .start_tag()
        .tag_str("rank")
        .tag_str(rank)
}

/// Build a cover note (kind 1624) — the editable card description for `issue`,
/// with one `imeta` tag per encrypted [`Attachment`]. The newest cover note is
/// the whole description, so an edit that keeps the attachments passes them
/// again.
pub fn build_cover_note<'a>(
    issue: &NoteId,
    author: &Pubkey,
    body: &'a str,
    attachments: &[Attachment],
) -> NoteBuilder<'a> {
    let b = base(KIND_COVER_NOTE, body)
        .start_tag()
        .tag_str("e")
        .tag_id(issue.bytes())
        .start_tag()
        .tag_str("p")
        .tag_id(author.bytes())
        .start_tag()
        .tag_str("k")
        .tag_str(&KIND_ISSUE.to_string());
    write_attachments(b, attachments)
}

/// Build a review record (kind 1626) on `issue`: an `e` tag naming the card,
/// then one tag per set, non-empty [`ReviewFields`] field (`commit`, `title`,
/// `branch`, …). Content is empty. Append-only — each call is a new record, so a
/// card accumulates one per commit and per host.
pub fn build_review<'a>(issue: &NoteId, review: &ReviewFields) -> NoteBuilder<'a> {
    let mut b = base(KIND_REVIEW, "")
        .start_tag()
        .tag_str("e")
        .tag_id(issue.bytes());

    for tag in review.tags() {
        let Some(value) = tag.value.filter(|v| !v.is_empty()) else {
            continue;
        };
        b = b.start_tag().tag_str(tag.name).tag_str(value);
    }

    b
}

/// Build a review source (kind 1627): `source`'s text as content, belonging to
/// the review `record` on card `issue`. `e` names the card so the
/// card-anchored fan-out reaches it, `review` the record it belongs to, `role`
/// what it is for and `name` its file name. Append-only like the record —
/// re-recording the same name on the same record is a new event, and the
/// reducer keeps the newest.
///
/// Refused, never truncated, when the name isn't a bare file name or the text
/// is over [`MAX_REVIEW_SOURCE_BYTES`](super::MAX_REVIEW_SOURCE_BYTES) on the
/// wire (see [`ReviewSourceError::check`]).
pub fn build_review_source<'a>(
    issue: &NoteId,
    record: &NoteId,
    source: &'a ReviewSource,
) -> Result<NoteBuilder<'a>, ReviewSourceError> {
    ReviewSourceError::check(&source.name, &source.text)?;
    Ok(base(KIND_REVIEW_SOURCE, &source.text)
        .start_tag()
        .tag_str("e")
        .tag_id(issue.bytes())
        .start_tag()
        .tag_str("review")
        .tag_id(record.bytes())
        .start_tag()
        .tag_str("role")
        .tag_str(source.role.as_str())
        .start_tag()
        .tag_str("name")
        .tag_str(&source.name))
}

/// Build a NIP-22 comment (kind 1111) on `issue` (authored by `issue_author`).
///
/// The thread **root** (uppercase `E`/`K`/`P`) is always the issue, carried on
/// every comment — including replies — so the reducer can attach a comment to its
/// card directly without walking the reply chain. The **parent** (lowercase
/// `e`/`k`/`p`) is the issue itself for a top-level comment, or `reply_to`
/// (another kind-1111 comment, with its author) for a threaded reply. This
/// matches how gitworkshop/ngit comment on NIP-34 issues.
///
/// Each encrypted [`Attachment`] is one `imeta` tag after the thread tags.
pub fn build_comment<'a>(
    issue: &NoteId,
    issue_author: &Pubkey,
    reply_to: Option<(&NoteId, &Pubkey)>,
    body: &'a str,
    attachments: &[Attachment],
) -> NoteBuilder<'a> {
    // Root scope: the issue. The `E` event tag carries the issue author in its
    // 4th element (relay hint left empty in slot 3), per NIP-22.
    let b = base(KIND_COMMENT, body)
        .start_tag()
        .tag_str("E")
        .tag_id(issue.bytes())
        .tag_str("")
        .tag_id(issue_author.bytes())
        .start_tag()
        .tag_str("K")
        .tag_str(&KIND_ISSUE.to_string())
        .start_tag()
        .tag_str("P")
        .tag_id(issue_author.bytes());

    // Parent: the comment being replied to, or the issue itself for a top-level
    // comment. `k` is what distinguishes the two (1111 vs 1621).
    let (parent_id, parent_author, parent_kind) = match reply_to {
        Some((cid, cauthor)) => (cid, cauthor, KIND_COMMENT),
        None => (issue, issue_author, KIND_ISSUE),
    };
    let b = b
        .start_tag()
        .tag_str("e")
        .tag_id(parent_id.bytes())
        .tag_str("")
        .tag_id(parent_author.bytes())
        .start_tag()
        .tag_str("k")
        .tag_str(&parent_kind.to_string())
        .start_tag()
        .tag_str("p")
        .tag_id(parent_author.bytes());
    write_attachments(b, attachments)
}

/// Build an inline review comment (kind 1111) on a review `record` (kind 1626,
/// authored by `record_author`), in gitworkshop's inline-comment shape.
///
/// The same NIP-22 comment as [`build_comment`], rooted on the record instead
/// of the card: root `E`/`K 1626`/`P` = the record, parent `e`/`k`/`p` = the
/// record for a top-level comment or `reply_to` (another review comment) for a
/// reply. The `K` is what tells the two threads apart on read. A review comment
/// answers one commit, and the record is what pins it.
///
/// `location`, when set, adds gitworkshop's `f` (file), `c` (commit) and
/// `line` (`"a"` or `"a-b"`, plus `"del"` for old-side lines) tags. There is no
/// `q` repo coordinate: boards don't name a kind-30617 repo.
pub fn build_review_comment<'a>(
    record: &NoteId,
    record_author: &Pubkey,
    reply_to: Option<(&NoteId, &Pubkey)>,
    location: Option<&ReviewLocation>,
    body: &'a str,
) -> NoteBuilder<'a> {
    let mut b = base(KIND_COMMENT, body)
        .start_tag()
        .tag_str("E")
        .tag_id(record.bytes())
        .tag_str("")
        .tag_id(record_author.bytes())
        .start_tag()
        .tag_str("K")
        .tag_str(&KIND_REVIEW.to_string())
        .start_tag()
        .tag_str("P")
        .tag_id(record_author.bytes());

    let (parent_id, parent_author, parent_kind) = match reply_to {
        Some((cid, cauthor)) => (cid, cauthor, KIND_COMMENT),
        None => (record, record_author, KIND_REVIEW),
    };
    b = b
        .start_tag()
        .tag_str("e")
        .tag_id(parent_id.bytes())
        .tag_str("")
        .tag_id(parent_author.bytes())
        .start_tag()
        .tag_str("k")
        .tag_str(&parent_kind.to_string())
        .start_tag()
        .tag_str("p")
        .tag_id(parent_author.bytes());

    let Some(loc) = location else {
        return b;
    };
    b = b
        .start_tag()
        .tag_str("f")
        .tag_str(&loc.path)
        .start_tag()
        .tag_str("c")
        .tag_str(&loc.commit)
        .start_tag()
        .tag_str("line")
        .tag_str(&loc.line_value());
    if loc.side == LineSide::Old {
        b = b.tag_str("del");
    }
    b
}

/// Build a saved list view (kind 30626, [`KIND_VIEW`]): `d` = `slug`, the
/// spec as tags, empty content. `name`, `q` and `show` are always written —
/// `show` even with no properties, so an empty display set reads back apart
/// from the default — and every other tag only off its default:
/// `["group", by]`, `["subgroup", by]`, `["empty"]`, `["sort", by]`,
/// `["desc"]`, `["completed-by-recency"]`, `["hide-subissues"]`,
/// `["board", slug]`. Read back by [`parse_view`](super::parse_view).
pub fn build_view<'a>(slug: &str, spec: &ViewSpec) -> NoteBuilder<'a> {
    let mut b = base(KIND_VIEW, "")
        .start_tag()
        .tag_str("d")
        .tag_str(slug)
        .start_tag()
        .tag_str("name")
        .tag_str(&spec.name)
        .start_tag()
        .tag_str("q")
        .tag_str(&spec.query);

    let grouping = spec.grouping;
    if grouping.by != GroupBy::None {
        b = b.start_tag().tag_str("group").tag_str(grouping.by.name());
    }
    if grouping.sub != GroupBy::None {
        b = b
            .start_tag()
            .tag_str("subgroup")
            .tag_str(grouping.sub.name());
    }
    if grouping.show_empty {
        b = b.start_tag().tag_str("empty");
    }

    let sorting = spec.sorting;
    if sorting.by != SortBy::Manual {
        b = b.start_tag().tag_str("sort").tag_str(sorting.by.name());
    }
    if sorting.descending {
        b = b.start_tag().tag_str("desc");
    }
    if sorting.completed_by_recency {
        b = b.start_tag().tag_str("completed-by-recency");
    }

    b = b.start_tag().tag_str("show");
    for prop in spec.display.iter() {
        b = b.tag_str(prop.name());
    }

    if spec.hide_subissues {
        b = b.start_tag().tag_str("hide-subissues");
    }
    if let Some(board) = &spec.board {
        b = b.start_tag().tag_str("board").tag_str(board);
    }
    b
}

/// Build a deleted saved view: `d` = `slug` and a bare `["deleted"]`, no
/// other tags. It supersedes the view's last revision like any edit, and a
/// later [`build_view`] under the same slug revives it.
pub fn build_view_tombstone<'a>(slug: &str) -> NoteBuilder<'a> {
    base(KIND_VIEW, "")
        .start_tag()
        .tag_str("d")
        .tag_str(slug)
        .start_tag()
        .tag_str("deleted")
}
