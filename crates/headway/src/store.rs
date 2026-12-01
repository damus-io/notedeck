//! Persistence for headway boards.
//!
//! This is the app-layer bridge between the pure schema in [`crate::event`] and
//! nostrdb. It seeds the default board and translates UI intents
//! ([`BoardAction`]) into signed nostr events that are ingested into a local
//! nostrdb. Every ingested event is also handed to a [`Publisher`], the single
//! seam for fanning changes outward to a relay: the egui app ingests straight
//! into the nostrdb its embedded relay serves and so uses [`NoPublish`], while
//! the CLI keeps its own nostrdb and publishes each event to the running app's
//! relay over its websocket.

use std::collections::HashSet;

use nostrdb::{IngestMetadata, Ndb, NoteBuilder, Transaction};
use nostrdb_net::{NoteId, Pubkey, private_note};

use crate::event::{
    self, Attachment, BoardDef, BoardView, COL_DELETED, CardView, ColumnDef, Container, Date,
    Field, Priority, ReviewFields, ReviewSource, board_address, build_archive_placement,
    build_blockers, build_board, build_board_def, build_comment, build_cover_note, build_field,
    build_issue, build_labels, build_placement, build_related, build_relation, build_review,
    build_review_comment, build_review_source, build_sequence, build_subject_edit, rank_between,
};
use crate::teams;

/// The single board headway manages for now. Multi-board support will turn this
/// into a per-board identifier carried on [`crate::Headway`].
pub const BOARD_ID: &str = "headway";

/// A UI intent to mutate the board. Collected during rendering and applied
/// afterwards by [`apply`], which turns each variant into one or more ingested
/// events.
pub enum BoardAction {
    /// Move `card` into `to_col` so it lands at display row `to_row`.
    MoveCard {
        card: NoteId,
        to_col: usize,
        to_row: usize,
    },
    /// Create a new card at the end of a column, with every field it starts
    /// with (see [`NewCard`]) ingested in the same publish as the create.
    AddCard(NewCard),
    /// Replace a card's title (subject edit).
    EditTitle { card: NoteId, title: String },
    /// Replace a card's description (cover note) and its encrypted
    /// attachments. The new cover note is the whole description, so an edit
    /// that keeps the card's attachments passes them again (see
    /// [`CardView::description_attachments`](crate::event::CardView::description_attachments)).
    EditDescription {
        card: NoteId,
        description: String,
        attachments: Vec<Attachment>,
    },
    /// Set a card's labels to exactly `labels`, replacing its set (a label
    /// event is the complete set; an empty one clears it).
    SetLabels { card: NoteId, labels: Vec<String> },
    /// Set a card's priority (latest-authorised-wins; `Priority::None` clears it).
    SetPriority { card: NoteId, priority: Priority },
    /// Set a card's due date, or clear it with `None`.
    SetDue { card: NoteId, due: Option<Date> },
    /// Set a card's estimate, or clear it with `None`.
    SetEstimate { card: NoteId, estimate: Option<u32> },
    /// Position `card` within `container`'s work-order at `rank` (a fractional
    /// [`rank_between`] string, computed by [`seq_rank`]). Writes one sequence
    /// overlay; does not touch column placement.
    SetSequence {
        card: NoteId,
        container: Container,
        rank: String,
    },
    /// Sequence every member of `container` (a card's subissues, or a board's
    /// top-level cards) into the exact work-order `order` (top-first). Writes
    /// one sequence overlay per member with fresh, evenly spaced ranks,
    /// promoting a partly- or un-sequenced container to a fully explicit order
    /// in one step. This is what a drag-reorder emits when the container isn't
    /// already fully sequenced: a lone [`Self::SetSequence`] can't land a card
    /// between two *unsequenced* members (they have no rank to insert between,
    /// and a sequenced member always sorts ahead of an unsequenced one), so the
    /// whole container is normalised instead. See [`reorder`].
    Resequence {
        container: Container,
        order: Vec<NoteId>,
    },
    /// Make `card` a subissue of `parent`, or detach it when `parent` is `None`.
    /// Refused (no events) when it would create a parent cycle.
    SetParent {
        card: NoteId,
        parent: Option<NoteId>,
    },
    /// Add `on` to `card`'s blocker set (a dependency edge: `card` is blocked by
    /// `on`). A no-op when the edge already exists or would create a cycle. The
    /// edge is independent of the parent axis and may point at another board.
    Block { card: NoteId, on: NoteId },
    /// Remove `on` from `card`'s blocker set. A no-op when the edge isn't present.
    Unblock { card: NoteId, on: NoteId },
    /// Relate `card` to `other` (an undirected "see also" edge). A no-op when the
    /// edge already exists (in either direction) or is a self-relation. The edge is
    /// independent of the parent/blocking axes, carries no ordering or readiness
    /// meaning, and may point at another board.
    Relate { card: NoteId, other: NoteId },
    /// Remove the `card`-relates-`other` edge. Symmetric: it clears the edge from
    /// whichever endpoint stored it, so unrelating from either side removes it. A
    /// no-op when the edge isn't present.
    Unrelate { card: NoteId, other: NoteId },
    /// Post a NIP-22 comment on `card`. `reply_to`, when set, is another comment
    /// on the same card that this one threads under. `attachments` are its
    /// encrypted files, one `imeta` tag each.
    AddComment {
        card: NoteId,
        body: String,
        reply_to: Option<NoteId>,
        attachments: Vec<Attachment>,
    },
    /// Record review metadata on `card` — the commit that finished it and where
    /// to find it (a kind-1626 review record). Append-only: each call adds a
    /// record, so a card collects one per commit and per host. `sources` are
    /// stored on the new record in the same apply (see
    /// [`BoardAction::AddReviewSources`]), so a caller needn't re-fold to learn
    /// the record's id; they're checked before anything is written, and a bad
    /// one writes neither the record nor any source. Unknown card -> no-op.
    AddReview {
        card: NoteId,
        review: ReviewFields,
        sources: Vec<ReviewSource>,
    },
    /// Post inline review comments on `card`'s review `record` (kind 1111
    /// rooted on the kind-1626 record, see [`event::build_review_comment`]), one
    /// event per comment, in order. Unknown card or record -> no-op, and so is
    /// a comment replying to one that isn't on `record`.
    AddReviewComments {
        card: NoteId,
        record: NoteId,
        comments: Vec<NewReviewComment>,
    },
    /// Store named text files on `card`'s review `record` — its explainer
    /// source and code walk (kind 1627, see [`event::build_review_source`]),
    /// one event per file, sealed like every other edit on a sealed board.
    /// Unknown card or record -> no-op. The batch is checked whole before any
    /// of it is written, so one bad name or one file over
    /// [`event::MAX_REVIEW_SOURCE_BYTES`] writes nothing; callers that want to
    /// say why run [`event::ReviewSourceError::check`] first.
    AddReviewSources {
        card: NoteId,
        record: NoteId,
        sources: Vec<ReviewSource>,
    },
    /// Remove a card from the board (tombstone placement).
    DeleteCard { card: NoteId },
    /// Archive a card: take it off the board but keep it recoverable, recording
    /// the column it came from so a restore can put it back.
    ArchiveCard { card: NoteId },
    /// Restore an archived card to the column it was archived from (or the first
    /// column if that column no longer exists).
    RestoreCard { card: NoteId },
    /// Append a new column named `name`.
    AddColumn { name: String },
    /// Rename the column at `col`.
    RenameColumn { col: usize, name: String },
    /// Remove the column at `col`. Its cards become unplaced and fall back to
    /// the first column on the next reduce.
    RemoveColumn { col: usize },
    /// Move the column at `from` to index `to`.
    MoveColumn { from: usize, to: usize },
    /// Set (or clear) the *terminal* flag on the column at `col`. A terminal
    /// column is a "done" column: cards there clear their dependents and leave
    /// the ready frontier (see [`crate::event::ColumnDef::terminal`]).
    SetColumnTerminal { col: usize, terminal: bool },
    /// Rename the board itself: republish its definition with a new display
    /// `title`, preserving the slug, columns, and description.
    RenameBoard { title: String },
    /// Set the board's emoji, shown beside its name wherever it is named, or
    /// clear it with `None`: republish its definition with the new `["emoji",
    /// …]` tag, everything else carried over. A no-op when it already has that
    /// emoji, so a repeat writes nothing.
    SetBoardEmoji { emoji: Option<String> },
    /// Delete the board: republish its definition as a tombstone (see
    /// [`event::build_board_def`]). Reversible — the cards, columns and title
    /// are untouched, and [`Self::RestoreBoard`] brings it back. A no-op on a
    /// board that is already deleted.
    DeleteBoard,
    /// Restore a deleted board: republish its definition without the tombstone.
    /// A no-op on a live board.
    RestoreBoard,
}

/// One inline review comment for [`BoardAction::AddReviewComments`]: the lines
/// it points at, what it says, and the comment it answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewReviewComment {
    /// The lines it points at; `None` for a comment on the commit as a whole.
    pub location: Option<event::ReviewLocation>,
    pub body: String,
    /// Another review comment on the same record that this one threads under;
    /// `None` for a top-level comment. The store copies nothing from it but
    /// its author (the reply's `p`), so a reply that should sit under the same
    /// lines names them in [`location`](Self::location) itself.
    pub reply_to: Option<NoteId>,
}

/// A sink for events that have been ingested locally and should also be fanned
/// out — typically published to a relay. [`ingest`] hands every event it stores
/// to the publisher as a ready-to-send NIP-01 `["EVENT", {...}]` frame, in the
/// order they were ingested.
pub trait Publisher {
    /// Called once per successfully ingested event with its `["EVENT", {...}]`
    /// JSON frame, ready to write to a relay websocket.
    fn publish(&mut self, event_frame: &str);

    /// Called by [`ingest_signed`] with the id of each note it wrote, just
    /// before [`publish`](Self::publish): on a shared board the *rumor's* id,
    /// which is what nostrdb unwraps the envelope into, not the envelope's.
    ///
    /// A caller that must not answer before its write reads back (`nd`, whose
    /// next command folds the board) collects these and waits until
    /// `ndb.get_note_by_id` finds each one, since ingest is asynchronous. The
    /// default ignores them.
    fn ingested(&mut self, _id: &NoteId) {}
}

/// A [`Publisher`] that drops everything: local ingest only, no fan-out. Used by
/// the egui app, whose embedded relay already serves the same nostrdb it ingests
/// into, so there is nothing to publish.
pub struct NoPublish;

impl Publisher for NoPublish {
    fn publish(&mut self, _event_frame: &str) {}
}

/// The SNS channel a shared board's edits are sealed into: the team keys derived
/// from the board's `team_root`. Held by a [`Signer`] to switch [`ingest_signed`]
/// from publishing plaintext events to publishing kind-1081 SNS envelopes.
///
/// Only the keys live here — the authoring member is the [`Signer`]'s own secret,
/// so the seal inside each envelope attributes the edit to the real author while
/// the envelope is signed by (and addressed to) the shared team keypair.
pub struct SnsChannel {
    /// Team keypair + envelope key, from [`nostrdb_net::sns::derive_sns_keys`].
    pub keys: nostrdb_net::sns::SnsKeys,
}

/// Who is writing an edit, and how it reaches the wire: the signing `secret`
/// (which also identifies the author) plus, for a shared board, the [`SnsChannel`]
/// to seal edits into. A `None` channel publishes plaintext — the single-writer
/// path every board used before SNS.
pub struct Signer<'a> {
    secret: &'a [u8; 32],
    channel: Option<&'a SnsChannel>,
}

impl<'a> Signer<'a> {
    /// A plaintext single-writer signer: events are ingested and published as-is.
    pub fn plain(secret: &'a [u8; 32]) -> Self {
        Self {
            secret,
            channel: None,
        }
    }

    /// A shared-board signer: each event is sealed into an SNS envelope for
    /// `channel` before it is ingested and published.
    pub fn shared(secret: &'a [u8; 32], channel: &'a SnsChannel) -> Self {
        Self {
            secret,
            channel: Some(channel),
        }
    }

    /// A signer that seals into `channel` when present and publishes plaintext
    /// otherwise — the form the app uses, where a board is shared or not.
    pub fn new(secret: &'a [u8; 32], channel: Option<&'a SnsChannel>) -> Self {
        Self { secret, channel }
    }
}

/// The key that signs `action`: the comment key for a comment (on the card or
/// on a review record's commit) when one is set, the editor's own `secret` for
/// everything else. The `headway` CLI and the app's comment tool both decide
/// with this, so an agent's comment keeps its key either way.
///
/// A comment signed by another key shows on every board, attributed to that
/// key. A sealed board's fold takes any rumor sealed into its channel, whoever
/// signed it; a plaintext board's fold takes a plaintext comment from anyone
/// ([`event::fold_shared_board`] with no channel). Only comments get the
/// comment key, so it can't edit anything.
pub fn signing_key<'a>(
    action: &BoardAction,
    secret: &'a [u8; 32],
    comment_secret: Option<&'a [u8; 32]>,
) -> &'a [u8; 32] {
    let is_comment = matches!(
        action,
        BoardAction::AddComment { .. } | BoardAction::AddReviewComments { .. }
    );
    match (is_comment, comment_secret) {
        (true, Some(comment_secret)) => comment_secret,
        _ => secret,
    }
}

/// Sign `builder` with `secret` and ingest+publish the resulting note as
/// plaintext — the single-writer path. Shared boards go through
/// [`ingest_signed`] with a [`Signer::shared`] instead.
pub fn ingest(
    ndb: &Ndb,
    builder: NoteBuilder,
    secret: &[u8; 32],
    publisher: &mut dyn Publisher,
) -> Option<NoteId> {
    ingest_signed(ndb, builder, &Signer::plain(secret), publisher)
}

/// Sign `builder`, ingest the resulting note into the local nostrdb, and hand its
/// `["EVENT", {...}]` frame to `publisher`. Returns the note id, or `None` if
/// building/ingesting failed (in which case nothing is published).
///
/// For a plaintext [`Signer`] the note itself is ingested and published. For a
/// [`Signer::shared`] the signed note is the *rumor*: it is sealed into a
/// kind-1081 SNS envelope ([`nostrdb_net::sns::ingest_rumor`]), and that envelope is what
/// gets ingested (nostrdb auto-unwraps it back to the rumor, since the team_root
/// is registered) and published. Either way the returned id is the rumor's, which
/// nostrdb recomputes identically on unwrap — so a card's id is stable whether the
/// board is shared or not. The rumor must be a complete signed note (nostrdb
/// re-parses it on the seal peel and requires every field but the sig/pubkey,
/// including the id), which `builder.sign(...).build()` guarantees.
pub fn ingest_signed(
    ndb: &Ndb,
    builder: NoteBuilder,
    signer: &Signer,
    publisher: &mut dyn Publisher,
) -> Option<NoteId> {
    let note = builder.sign(signer.secret).build()?;
    let id = NoteId::new(*note.id());
    let frame = match signer.channel {
        None => {
            let frame = nostrdb_net::ClientMessage::event(&note)
                .ok()?
                .to_json()
                .ok()?;
            ndb.process_event_with(&frame, IngestMetadata::new().client(true))
                .ok()?;
            frame
        }
        Some(channel) => {
            let member = nostrdb_net::FullKeypair::from_secret_bytes(signer.secret)?;
            nostrdb_net::sns::ingest_rumor(ndb, &channel.keys, &member, &note).ok()?
        }
    };
    publisher.ingested(&id);
    publisher.publish(&frame);
    Some(id)
}

/// Persist `coord` as `author`'s selected-board preference: the private
/// latest-wins note in [`event::board_pref_slot`] whose content is the board's
/// coordinate, written by [`private_note::write`] (signed by the account key,
/// PNS-wrapped and ingested into the local nostrdb). This is the on-nostrdb
/// replacement for the old `headway-boards.json`; [`event::load_board_pref`]
/// reads it back latest-wins. Carrying the full coordinate (not just the slug)
/// lets the restored selection disambiguate an own board from a joined shared
/// board of the same slug.
///
/// Returns the stamp to pass as the next save's `after`: the one this save was
/// stamped with, or `after` itself when it stored nothing. Rapid board
/// switching saves again before the last save is ingested, and only `after`
/// keeps the two apart. A watch-only account has no `secret` and so can't save
/// one (it never had a real preference to persist); callers guard on the
/// signer.
pub fn save_board_pref(
    ndb: &Ndb,
    author: &Pubkey,
    secret: &[u8; 32],
    coord: &event::BoardCoord,
    after: u64,
) -> u64 {
    private_note::write(
        ndb,
        secret,
        event::board_pref_slot(author),
        &coord.coordinate(),
        after,
    )
    .unwrap_or(after)
}

/// The default columns a fresh board is seeded with. `In Review` and `Done` are
/// both terminal (see [`ColumnDef::terminal`]): work in review counts as done
/// for dependency and frontier purposes, matching an integration-test-at-the-end
/// flow where a card in review no longer blocks its dependents.
fn default_columns() -> Vec<ColumnDef> {
    vec![
        ColumnDef::new("backlog", "Backlog"),
        ColumnDef::new("todo", "Todo"),
        ColumnDef::new("in-progress", "In Progress"),
        ColumnDef::new("in-review", "In Review").terminal(),
        ColumnDef::new("done", "Done").terminal(),
    ]
}

/// Seed a fresh default board for `author` into the local nostrdb: just the
/// board event with its columns, no cards. Cards are added later via
/// [`BoardAction::AddCard`]. Titled "Headway"; use [`seed_board`] to name it.
pub fn seed_default_board(
    ndb: &Ndb,
    author: &Pubkey,
    secret: &[u8; 32],
    board_id: &str,
    publisher: &mut dyn Publisher,
) -> usize {
    seed_board(ndb, author, secret, board_id, "Headway", publisher)
}

/// Derive a board slug (its stable `d`-tag id) from a human `title`, avoiding any
/// slug the `taken` predicate rejects. Lowercase ASCII alphanumerics are kept;
/// every other run collapses to a single `-`. Empty/all-punctuation input falls
/// back to `board`, and a clash gets a `-2`, `-3`, … suffix. Shared so any
/// surface that turns a typed name into a board (e.g. the GUI's "New board") gets
/// the same rule; the CLI takes a slug verbatim and doesn't need it.
pub fn board_slug(title: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut base = String::new();
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            base.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !base.is_empty() && !prev_dash {
            base.push('-');
            prev_dash = true;
        }
    }
    let base = base.trim_end_matches('-');
    let base = if base.is_empty() { "board" } else { base };

    if !taken(base) {
        return base.to_string();
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|slug| !taken(slug))
        .expect("an unused slug exists")
}

/// Seed a fresh board with a display `title` (the `board_id` is its stable slug).
/// Like [`seed_default_board`] but lets a caller create a *named* board — e.g. a
/// separate "Work" board alongside the default one, all under one identity.
///
/// Returns the number of events ingested (0 or 1). Callers awaiting an async
/// writer (tests) use the count to know when the whole seed has committed; the
/// GUI/CLI ignore it.
pub fn seed_board(
    ndb: &Ndb,
    author: &Pubkey,
    secret: &[u8; 32],
    board_id: &str,
    title: &str,
    publisher: &mut dyn Publisher,
) -> usize {
    let _ = author;
    let columns = default_columns();
    ingest(
        ndb,
        build_board(board_id, title, "", &columns),
        secret,
        publisher,
    )
    .is_some() as usize
}

/// Create a board sealed into the SNS channel identified by `team_root` — a board
/// under a "team". Unlike [`seed_board`] (plaintext, single-writer), this registers
/// the root so nostrdb (un)seals the channel, self-shares it (a kind-1082 key-share
/// gift-wrapped to the creator, so the board joins the account's roster like any
/// share and rides its NIP-59 inbox across devices), and seals the board definition
/// into the channel. The board is therefore encrypted from note #1, and sharing it
/// later is just handing the same root to another member
/// ([`nostrdb_net::sns::wrap_keyshare`]) — no history re-seal.
///
/// `team_root` is [derived](nostrdb_net::sns::derive_board_root) from the account secret
/// and the board slug by every create site, so the same board seeded independently
/// on another device lands the same root and converges on one channel; a different
/// slug derives an unrelated root, keeping per-board keys isolated. Returns `true`
/// on success, `false` if the account can't sign (`secret` invalid) or a wrap/ingest
/// step fails. The caller already holds `team_root`, so it can register the board in
/// its in-memory roster immediately — closing the window where an edit made before
/// the self-share folds back in would be written plaintext.
pub fn create_shared_board(
    ndb: &Ndb,
    author: &Pubkey,
    secret: &[u8; 32],
    board_id: &str,
    title: &str,
    team_root: &[u8; 32],
    publisher: &mut dyn Publisher,
) -> bool {
    let Some(keys) = nostrdb_net::sns::derive_sns_keys(team_root) else {
        return false;
    };
    let channel = SnsChannel { keys };

    // Register before ingesting the sealed definition so nostrdb auto-unwraps it.
    ndb.add_team_root(team_root);

    // Self key-share: hand the root to ourselves so the board joins the roster (see
    // notedeck_headway `teams_from_ndb`) and syncs across our own devices — the same
    // gift-wrap [`share_board`] sends a co-member, addressed to us, plus its PNS
    // copy for the devices that can't read the gift-wrap ([`self_share_board`]).
    let board_addr = board_address(author, board_id);
    if !self_share_board(ndb, secret, &board_addr, team_root, publisher) {
        return false;
    }

    // Seal the board definition into the channel — no plaintext board-def.
    ingest_signed(
        ndb,
        build_board(board_id, title, "", &default_columns()),
        &Signer::shared(secret, &channel),
        publisher,
    )
    .is_some()
}

/// Share an existing SNS board with `recipient`: gift-wrap the board's `team_root`
/// to them as a kind-1082 key-share ([`nostrdb_net::sns::wrap_keyshare`]) and ingest +
/// publish it, so it reaches the recipient's NIP-59 inbox and, once they register
/// the root, unseals the board for them.
///
/// Because the board was sealed under this same root from creation
/// ([`create_shared_board`]), the recipient reads all existing history with **no
/// re-seal** — sharing is a metadata hand-off, not a re-encryption of the board.
/// `board_addr` (`30619:<owner>:<board-id>`) tells the recipient which board the
/// root unlocks. Returns `false` if the sharer can't sign or a wrap/ingest step
/// fails. (A self-share — `recipient` == the sharer — is how a freshly created
/// board joins its own creator's roster.)
pub fn share_board(
    ndb: &Ndb,
    sharer_secret: &[u8; 32],
    recipient: &Pubkey,
    board_addr: &str,
    team_root: &[u8; 32],
    publisher: &mut dyn Publisher,
) -> bool {
    let Some(sharer) = nostrdb_net::FullKeypair::from_secret_bytes(sharer_secret) else {
        return false;
    };
    let frame = nostrdb_net::sns::wrap_keyshare(
        &sharer,
        recipient,
        team_root,
        board_addr,
        None,
        now_secs(),
    )
    .and_then(|gw| nostrdb_net::ClientMessage::event(&gw).ok()?.to_json().ok());
    let Some(frame) = frame else {
        return false;
    };
    if ndb
        .process_event_with(&frame, IngestMetadata::new().client(true))
        .is_err()
    {
        return false;
    }
    publisher.publish(&frame);
    true
}

/// Self-share an own board's `team_root` over **both** key-share carriers: the
/// kind-1059 gift-wrap [`share_board`] sends, and the PNS-wrapped copy
/// [`pns_share_board`] sends. Either one puts the board in this account's roster
/// on any device that can read it.
///
/// Both are needed because neither reaches every device on its own. relay.jb55.com
/// serves a 1059 only to an authenticated reader, and notedeck does not answer
/// NIP-42, so a board seeded on one machine never appeared on another
/// (headway:headway/pepper-rack-usual). The PNS copy fixes that, and the 1059
/// still serves clients that predate it. Returns `false` if the account can't
/// sign or either wrap/ingest step fails.
pub fn self_share_board(
    ndb: &Ndb,
    secret: &[u8; 32],
    board_addr: &str,
    team_root: &[u8; 32],
    publisher: &mut dyn Publisher,
) -> bool {
    let Some(me) = nostrdb_net::FullKeypair::from_secret_bytes(secret) else {
        return false;
    };
    share_board(ndb, secret, &me.pubkey, board_addr, team_root, publisher)
        && pns_share_board(ndb, secret, board_addr, team_root, None, publisher)
}

/// Self-share an own board's `team_root` as a PNS-wrapped kind-1082 key-share:
/// the share rumor [`nostrdb_net::sns::wrap_keyshare`] would gift-wrap, signed by
/// the account and wrapped in a kind-1080 note tagged with the account's
/// [`teams::pns_keyshare_marker`]. Ingests it and hands it to `publisher`.
///
/// The PNS stream is the account's private note channel and every device already
/// syncs it, so this carries the key to a board wherever that stream goes, with
/// no gift-wrap to read. nostrdb peels the 1080 into a 1082 rumor whose receiver is
/// the account (the same convention it uses for a gift-wrap), so
/// [`teams::teams_from_ndb`] and notedeck's host roster pick it up unchanged. The
/// marker tag is what lets a client pull just these few notes out of a PNS stream
/// that also carries every dave session and notebook note.
///
/// `epoch` is carried as on any key-share. A re-share of an epoch-bumped root must
/// pass its epoch, or the copy could rank as an older generation than it is.
/// Returns `false` if the account can't sign or a wrap/ingest step fails.
pub fn pns_share_board(
    ndb: &Ndb,
    account_secret: &[u8; 32],
    board_addr: &str,
    team_root: &[u8; 32],
    epoch: Option<u32>,
    publisher: &mut dyn Publisher,
) -> bool {
    let Some(frame) = pns_keyshare_frame(account_secret, board_addr, team_root, epoch) else {
        return false;
    };
    if ndb
        .process_event_with(&frame, IngestMetadata::new().client(true))
        .is_err()
    {
        return false;
    }
    publisher.publish(&frame);
    true
}

/// The `["EVENT", …]` frame of a PNS-carried self-share (see [`pns_share_board`]).
fn pns_keyshare_frame(
    account_secret: &[u8; 32],
    board_addr: &str,
    team_root: &[u8; 32],
    epoch: Option<u32>,
) -> Option<String> {
    let now = now_secs();
    // The same tags `wrap_keyshare` writes, so `parse_keyshare` reads both copies
    // alike. The `alt` tag (NIP-31) describes the note and also keeps this rumor's
    // id distinct from its gift-wrapped twin. The two are otherwise byte-identical
    // within one second, so nostrdb would keep one rumor and link it to only one
    // wrapper, and the host would forward only that wrapper.
    let mut rumor = NoteBuilder::new()
        .kind(nostrdb_net::sns::KEYSHARE_KIND)
        .content("")
        .created_at(now)
        .start_tag()
        .tag_str("team_root")
        .tag_str(&hex::encode(team_root))
        .start_tag()
        .tag_str("a")
        .tag_str(board_addr)
        .start_tag()
        .tag_str("alt")
        .tag_str("headway board key-share to self, carried over PNS");
    if let Some(epoch) = epoch {
        rumor = rumor
            .start_tag()
            .tag_str("epoch")
            .tag_str(&epoch.to_string());
    }
    let rumor_json = rumor.sign(account_secret).build()?.json().ok()?;

    let pns_keys = nostrdb_net::pns::derive_pns_keys(account_secret);
    let content = nostrdb_net::pns::encrypt(&pns_keys.conversation_key, &rumor_json).ok()?;
    let marker = teams::pns_keyshare_marker(account_secret);
    let wrapper = NoteBuilder::new()
        .kind(nostrdb_net::pns::PNS_KIND)
        .content(&content)
        .created_at(now)
        .start_tag()
        .tag_str(teams::PNS_KEYSHARE_TAG)
        .tag_str(&marker)
        .sign(&pns_keys.keypair.secret_key.secret_bytes())
        .build()?;
    nostrdb_net::ClientMessage::event(&wrapper)
        .ok()?
        .to_json()
        .ok()
}

/// Migrate an existing single-writer **plaintext** board to SNS in place, sealing
/// it under `team_root` so it can be shared — without losing card ids, ranks, or
/// history (unlike delete-and-recreate). The board coordinate is unchanged (it's
/// anchored to `author`'s real pubkey), so every card keeps its id/word-id.
///
/// Registers the root, self-shares it (so the board joins the roster and becomes
/// shareable — see [`share_board`]), then re-seals every still-plaintext note of
/// the board: it re-wraps each as a rumor in an SNS envelope
/// ([`nostrdb_net::sns::ingest_rumor_json`]), which ingests it. nostrdb promotes each already-stored
/// plaintext note to a team-sealed rumor in place (same note_key — see
/// `ndb_write_note`), so the board then folds via the shared/team-key path.
/// Idempotent, and cheap to re-run: already-sealed notes are skipped, so a second
/// run seals only what was written plaintext since the first — which is exactly
/// how a board that a plaintext writer has edited since is repaired. See
/// [`preview_migration`] to see what a run would touch before running it.
///
/// Pass the board's **existing** root if it already has one: an already-sealed
/// note cannot be moved to a second channel (the promote path fires only on a
/// plaintext note), so a fresh root would strand the sealed half of the board in
/// the old channel.
///
/// Returns the number of notes re-sealed. Pass the board's
/// [derived](nostrdb_net::sns::derive_board_root) `team_root` (or its existing root when
/// it already has one). As sole author of a single-writer board, `author` can validly seal
/// all of its history. Note the original signed plaintext events remain on relays
/// (they can't be unpublished) — this makes the board shareable and future edits
/// sealed, it does not retract already-public history.
pub fn migrate_board_to_sns(
    ndb: &Ndb,
    author: &Pubkey,
    secret: &[u8; 32],
    board_id: &str,
    team_root: &[u8; 32],
    publisher: &mut dyn Publisher,
) -> usize {
    let Some(member) = nostrdb_net::FullKeypair::from_secret_bytes(secret) else {
        return 0;
    };
    let Some(keys) = nostrdb_net::sns::derive_sns_keys(team_root) else {
        return 0;
    };
    let channel = SnsChannel { keys };
    ndb.add_team_root(team_root);
    let board_addr = board_address(author, board_id);

    // Join the roster so the board resolves as a channel (and is shareable).
    if !self_share_board(ndb, secret, &board_addr, team_root, publisher) {
        return 0;
    }

    // Re-seal the board's still-plaintext notes under the channel. Notes already
    // stored as rumors are skipped rather than re-wrapped: ingest promotes a note
    // to sealed only while it is still *plaintext*, so re-wrapping one is a no-op
    // locally — and republishing it would push the whole board's history to the
    // relay again on every run instead of just the part that changed.
    let mut sealed = 0;
    for note in collect_board_notes(ndb, &board_addr) {
        if note.sealed {
            continue;
        }
        let Ok(frame) = nostrdb_net::sns::ingest_rumor_json(
            ndb,
            &channel.keys,
            &member,
            &note.json,
            note.created_at,
        ) else {
            continue;
        };
        publisher.publish(&frame);
        sealed += 1;
    }
    sealed
}

/// One of a board's existing notes, as [`collect_board_notes`] hands it to the
/// re-seal: the wire JSON to re-wrap, the `created_at` the envelope must carry,
/// and whether it is *already* a team-sealed rumor.
struct BoardNote {
    /// The stored event's JSON — re-wrapped verbatim, which is what keeps the
    /// rumor id (and so the card id and its word-id) identical across the seal.
    json: String,
    /// The original event's timestamp, carried onto the envelope so the re-seal
    /// doesn't reorder history.
    created_at: u64,
    /// Already a rumor nostrdb peeled from an envelope. Re-wrapping one is a
    /// no-op at ingest (the promote path only fires on a *plaintext* stored
    /// note), so this is what separates the notes a migration would really
    /// change from the ones it would merely re-send.
    sealed: bool,
}

/// What a [`migrate_board_to_sns`] run would change, without changing anything —
/// the dry run behind `nd headway migrate --dry-run`.
///
/// Worth having because the operation is irreversible in the way that matters:
/// the sealed envelopes it publishes can't be unpublished. Seeing "19 of 441
/// notes are still plaintext" before committing to that is the difference
/// between a migration and a leap.
pub struct MigrationPreview {
    /// Every note belonging to the board, across both fold phases.
    pub total: usize,
    /// Of those, the ones still plaintext — the notes the run would actually
    /// promote to team-sealed rumors, and so the cards that would reappear on a
    /// shared fold of this board.
    pub unsealed: usize,
}

/// Report what [`migrate_board_to_sns`] would re-seal on `author`'s `board_id`,
/// touching nothing. See [`MigrationPreview`].
pub fn preview_migration(ndb: &Ndb, author: &Pubkey, board_id: &str) -> MigrationPreview {
    let notes = collect_board_notes(ndb, &board_address(author, board_id));
    MigrationPreview {
        total: notes.len(),
        unsealed: notes.iter().filter(|n| !n.sealed).count(),
    }
}

/// Every existing note belonging to the board at `board_addr` to re-seal — every fold phase: the board definition,
/// issues and placements ([`event::board_scoped_filters`]), each card's
/// metadata overlays and comments keyed by card id ([`event::card_meta_filter`] +
/// [`event::comment_filter`]), and the review records' inline comments keyed by
/// record id. Deduped by note id (a comment can match more than one
/// phase-B filter). Used by [`migrate_board_to_sns`]; not filtered by `team_sealed`
/// because on a plaintext board none are sealed yet.
fn collect_board_notes(ndb: &Ndb, board_addr: &str) -> Vec<BoardNote> {
    let Ok(txn) = Transaction::new(ndb) else {
        return Vec::new();
    };
    let Some(phase_a) = event::board_scoped_filters(board_addr) else {
        return Vec::new();
    };

    let mut seen: std::collections::HashSet<[u8; 32]> = std::collections::HashSet::new();
    let mut out: Vec<BoardNote> = Vec::new();
    let mut card_ids: Vec<[u8; 32]> = Vec::new();

    if let Ok(results) = ndb.query(&txn, &phase_a, 5000) {
        for res in results {
            if res.note.kind() == event::KIND_ISSUE {
                card_ids.push(*res.note.id());
            }
            if seen.insert(*res.note.id())
                && let Ok(json) = res.note.json()
            {
                out.push(BoardNote {
                    json,
                    created_at: res.note.created_at(),
                    sealed: res.note.is_rumor(),
                });
            }
        }
    }

    if !card_ids.is_empty() {
        let phase_b = [
            event::card_meta_filter(&card_ids),
            event::comment_filter(&card_ids),
        ];
        let mut record_ids: Vec<[u8; 32]> = Vec::new();
        if let Ok(results) = ndb.query(&txn, &phase_b, 5000) {
            for res in results {
                if res.note.kind() == event::KIND_REVIEW {
                    record_ids.push(*res.note.id());
                }
                if seen.insert(*res.note.id())
                    && let Ok(json) = res.note.json()
                {
                    out.push(BoardNote {
                        json,
                        created_at: res.note.created_at(),
                        sealed: res.note.is_rumor(),
                    });
                }
            }
        }

        // The records' inline review comments root on the record, not the
        // card, so only the record ids reach them (`fold_shared_board`'s
        // phase C).
        if !record_ids.is_empty()
            && let Ok(results) = ndb.query(&txn, &[event::comment_filter(&record_ids)], 5000)
        {
            for res in results {
                if seen.insert(*res.note.id())
                    && let Ok(json) = res.note.json()
                {
                    out.push(BoardNote {
                        json,
                        created_at: res.note.created_at(),
                        sealed: res.note.is_rumor(),
                    });
                }
            }
        }
    }

    out
}

/// Seed a default board *and* a fixed set of demo cards. The product seed
/// ([`seed_default_board`]) is deliberately card-less; this is the populated
/// board used by tests and demos. Cards land 3 / 2 / 1 / 0 / 1 across the
/// columns, in seeded order (increasing ranks per column).
///
/// Every card event is stamped `at` rather than the wall clock, so a seeded
/// board is identical from one run to the next: event ids (and the word-ids
/// derived from them) and the created/updated times the UI renders only stay
/// stable across runs if the seed's timestamps do. Snapshot tests pin `at`
/// (together with [`crate::fmt::freeze_now`]) for reproducible frames.
///
/// Returns the number of events ingested. Ingest is async (a writer thread), so
/// a test can't tell the seed has fully committed by inspecting board state —
/// trailing events land after any given card appears. The count is the race-free
/// signal instead: wait until the writer has delivered exactly this many notes
/// and the whole seed is in, no matter the order or which event is last.
pub fn seed_demo_board(
    ndb: &Ndb,
    author: &Pubkey,
    secret: &[u8; 32],
    board_id: &str,
    at: u64,
    publisher: &mut dyn Publisher,
) -> usize {
    let mut ingested = seed_default_board(ndb, author, secret, board_id, publisher);

    // Tally every event the seed writes. `ingest!` wraps [`ingest`], counting each
    // success; using it for every ingest below keeps the returned count correct as
    // seed events are added or removed — nothing has to be hand-maintained.
    macro_rules! ingest {
        ($builder:expr) => {{
            let id = ingest(ndb, $builder, secret, publisher);
            ingested += id.is_some() as usize;
            id
        }};
    }

    let addr = board_address(author, board_id);
    // The cards are created a fortnight before `at` and amended at instants in
    // between (below), so the demo board's activity timelines — and the
    // relative times next to them — have real depth instead of a wall of
    // "just now". The drag card starts in Todo and the event-model card with
    // an earlier title/description/label set; the post-creation amendments
    // resolve every card to the exact state listed here-adjacent, so tests
    // addressing cards by their final title/column are unaffected.
    let created = at - 14 * 86_400;
    let cards: [(&str, &str, &str, &[&str]); 7] = [
        (
            "backlog",
            "Nostr event model",
            "Decide how boards, columns and cards map to nostr events.",
            &["protocol"],
        ),
        ("backlog", "Sync cards across relays", "", &["nostr"]),
        ("backlog", "Card detail / comments view", "", &["ui"]),
        ("todo", "Inline card creation", "", &["ui"]),
        ("todo", "Column reordering", "", &[]),
        (
            "todo",
            "Drag-and-drop between columns",
            "Reorder within a lane and move across lanes with a live insertion line.",
            &["ux"],
        ),
        ("done", "Scaffold the Headway app crate", "", &["chore"]),
    ];

    // Hand out increasing ranks per column so cards keep their seeded order.
    // Stamp each card's creation events with the one shared timestamp: a label
    // event that landed a second after its issue would count as an "update"
    // (and an activity row) rather than part of creation.
    let mut last_rank: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
    let mut ids: std::collections::HashMap<&str, NoteId> = std::collections::HashMap::new();
    for (col_id, title, body, labels) in cards {
        let Some(id) = ingest!(build_issue(&addr, title, body).created_at(created)) else {
            continue;
        };
        ids.insert(title, id);
        let rank = rank_between(last_rank.get(col_id).map(|s| s.as_str()), None);
        ingest!(build_placement(board_id, &addr, &id, col_id, &rank).created_at(created));
        if !labels.is_empty() {
            ingest!(build_labels(&id, labels).created_at(created));
        }
        last_rank.insert(col_id, rank);
    }

    // Parent the sync and scaffold cards under the event-model card so the demo
    // board exercises subissue rendering: a 1/2 rollup on the parent (the
    // scaffold child sits in Done, the sync child in Backlog) and a parent
    // breadcrumb on each child.
    if let Some(parent) = ids.get("Nostr event model") {
        for child in ["Sync cards across relays", "Scaffold the Headway app crate"] {
            if let Some(child) = ids.get(child) {
                ingest!(build_relation(child, Some(parent)).created_at(created));
            }
        }
    }

    // Wire a small dependency chain so the demo exercises both dependency states
    // and both detail sections. The sync card is blocked on the event-model card
    // (still in Backlog → an *open* blocker) and the scaffold card (in Done → a
    // *cleared* blocker), and in turn blocks the card-detail card. So sync's
    // detail shows a mixed "Blocked by" list (one open, one struck-through) *and*
    // a "Blocks" list, and the board listing marks both sync and the card-detail
    // card with a dim ⊘.
    if let (Some(sync), Some(model), Some(scaffold), Some(card_detail)) = (
        ids.get("Sync cards across relays"),
        ids.get("Nostr event model"),
        ids.get("Scaffold the Headway app crate"),
        ids.get("Card detail / comments view"),
    ) {
        ingest!(build_blockers(sync, &[*model, *scaffold]).created_at(created));
        ingest!(build_blockers(card_detail, &[*sync]).created_at(created));
    }

    // Post-creation history: amend the event-model card (rename → label swap →
    // description edit) and move the drag card into In Progress, each at its
    // own instant, so the detail views showcase a populated activity timeline.
    // These land the cards on their final, test-visible state.
    if let Some(card) = ids.get("Nostr event model") {
        ingest!(
            build_subject_edit(card, "Define nostr event model for boards")
                .created_at(at - 10 * 86_400)
        );
        ingest!(build_labels(card, &["nostr"]).created_at(at - 6 * 86_400));
        ingest!(
            build_cover_note(
                card,
                author,
                "Decide how boards, columns and cards map to nostr events. \
             Likely an addressable (NIP-33) board event plus per-card events.",
                &[],
            )
            .created_at(at - 3 * 86_400)
        );
    }
    if let Some(card) = ids.get("Drag-and-drop between columns") {
        let rank = rank_between(None, None);
        ingest!(
            build_placement(board_id, &addr, card, "in-progress", &rank).created_at(at - 86_400)
        );
    }

    // Prioritise a few cards so the board and detail views showcase the priority
    // glyph across levels (the rest stay at the unadorned `Priority::None`).
    for (title, priority) in [
        // Keyed by each card's *seed* title (`ids`), before the rename above.
        ("Nostr event model", Priority::Urgent),
        ("Drag-and-drop between columns", Priority::High),
        ("Card detail / comments view", Priority::Medium),
        ("Column reordering", Priority::Low),
    ] {
        if let Some(card) = ids.get(title) {
            ingest!(
                build_field(card, Field::Priority, priority.as_str()).created_at(at - 2 * 86_400)
            );
        }
    }

    ingested
}

/// Why the reducer deliberately emitted no events for an edge or parent edit,
/// and which pair of cards it was about.
///
/// Returned by [`apply`] so a caller can tell an *idempotent no-op* (the board
/// already says what the action asked for) from a *refusal* (the edit was
/// well-formed but would break an invariant) — and both from a plain resolution
/// failure, which also emits no events but yields no `Declined`. Without it a
/// caller only sees "no events" and can't say why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Declined {
    pub reason: DeclineReason,
    /// The card the edit was applied to.
    pub card: NoteId,
    /// The other endpoint: the blocker, the related card, or the parent. Equal
    /// to `card` for [`DeclineReason::SelfRelation`].
    pub other: NoteId,
}

/// What [`Declined`] happened. See [`DeclineReason::is_noop`] for the split
/// between "already done" and "refused".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclineReason {
    /// [`BoardAction::Block`] on a blocker the card already has.
    AlreadyBlocked,
    /// [`BoardAction::Unblock`] on an edge that isn't there.
    NotBlocked,
    /// [`BoardAction::Relate`] on a pair already related (in either direction).
    AlreadyRelated,
    /// [`BoardAction::Unrelate`] on an edge that isn't there (on either endpoint).
    NotRelated,
    /// [`BoardAction::Block`] refused: the edge would close a dependency cycle
    /// (see [`would_block_cycle`], which also refuses a self-block).
    BlockCycle,
    /// [`BoardAction::SetParent`] refused: the parent is the card itself or one
    /// of its descendants, or it isn't resolvable on this board (see
    /// [`would_cycle`]).
    ParentCycle,
    /// [`BoardAction::Relate`] refused: both endpoints are the same card.
    SelfRelation,
}

impl DeclineReason {
    /// Is this an idempotent no-op — the board already matching the request —
    /// rather than a refusal? A no-op is success (nothing left to do); a
    /// refusal is an error the caller should surface.
    pub fn is_noop(self) -> bool {
        matches!(
            self,
            Self::AlreadyBlocked | Self::NotBlocked | Self::AlreadyRelated | Self::NotRelated
        )
    }
}

/// What [`apply_outcome`] did, beyond the events it ingested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Why an edge or parent edit was deliberately skipped; see [`apply`].
    pub declined: Option<Declined>,
    /// The id of the card a [`BoardAction::AddCard`] created. `None` for every
    /// other action, and for an add that couldn't resolve its column.
    ///
    /// A caller wanting the new card's id must take it from here rather than
    /// re-folding the board: on a sealed board the card is ingested as a
    /// kind-1081 envelope that nostrdb unwraps into the rumor asynchronously,
    /// so an immediate re-fold usually doesn't see it yet.
    pub created: Option<NoteId>,
}

/// Apply one [`BoardAction`] against the current `view`, ingesting the events it
/// implies. `view` is the pre-action snapshot, used to compute insertion ranks
/// and to reconstruct the column list for board-level edits.
///
/// Returns `Some(`[`Declined`]`)` when an edge or parent edit was deliberately
/// skipped — already-done or refused — so the caller can say which. Every other
/// path returns `None`, including the arms that silently drop an action they
/// can't resolve. Use [`apply_outcome`] to also learn the id an add created.
pub fn apply(
    ndb: &Ndb,
    board_id: &str,
    view: &BoardView,
    author: &Pubkey,
    signer: &Signer,
    action: BoardAction,
    publisher: &mut dyn Publisher,
) -> Option<Declined> {
    apply_outcome(ndb, board_id, view, author, signer, action, publisher).declined
}

/// [`apply`], also reporting the id of a card a [`BoardAction::AddCard`]
/// created (see [`ApplyOutcome::created`]).
pub fn apply_outcome(
    ndb: &Ndb,
    board_id: &str,
    view: &BoardView,
    author: &Pubkey,
    signer: &Signer,
    action: BoardAction,
    publisher: &mut dyn Publisher,
) -> ApplyOutcome {
    let BoardAction::AddCard(new) = action else {
        let declined = apply_edit(ndb, board_id, view, author, signer, action, publisher);
        return ApplyOutcome {
            declined,
            created: None,
        };
    };
    ApplyOutcome {
        declined: None,
        created: add_card(ndb, board_id, view, author, signer, new, publisher),
    }
}

/// A card to create: the payload of [`BoardAction::AddCard`], handed to
/// [`add_card`]. Every field but `col` and `title` is optional, so a caller
/// names what it has and takes the rest from [`Default`]:
/// `NewCard { col, title, ..NewCard::default() }`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewCard {
    /// Index of the column the card is appended to.
    pub col: usize,
    /// The card's title.
    pub title: String,
    /// Initial description (cover note). Empty means none, so the create
    /// emits no cover-note event, same as an `add` with no `--desc`.
    pub description: String,
    /// Labels to tag the card with.
    pub labels: Vec<String>,
    /// The card to make this one a subissue of.
    pub parent: Option<NoteId>,
    /// Starting priority. [`Priority::None`] sets none.
    pub priority: Priority,
    /// Starting estimate, if any.
    pub estimate: Option<u32>,
    /// Starting due date, if any.
    pub due: Option<Date>,
}

/// Ingest a new card — its issue, placement and optional description, labels
/// and parent — returning the issue's id, or `None` when `new.col` isn't a
/// column of `view` or the issue couldn't be signed.
fn add_card(
    ndb: &Ndb,
    board_id: &str,
    view: &BoardView,
    author: &Pubkey,
    signer: &Signer,
    new: NewCard,
    publisher: &mut dyn Publisher,
) -> Option<NoteId> {
    let addr = board_address(&Pubkey::new(view.author), board_id);
    let c = view.columns.get(new.col)?;
    // A brand-new card can't be anyone's ancestor, so parenting it needs
    // no cycle check — just that the parent actually exists.
    let parent = new.parent.filter(|p| find_card_any(view, *p).is_some());
    let id = ingest_signed(ndb, build_issue(&addr, &new.title, ""), signer, publisher)?;
    let rank = rank_for_insert(&c.cards, |c| c.id, |c| c.rank.as_str(), None, c.cards.len());
    ingest_signed(
        ndb,
        build_placement(board_id, &addr, &id, &c.id, &rank),
        signer,
        publisher,
    );
    // Fold an optional initial description into the same publish as the
    // create, reusing the exact cover-note builder `EditDescription`
    // forwards, so `add --desc` needs no separate `desc` round-trip.
    if !new.description.is_empty() {
        ingest_signed(
            ndb,
            build_cover_note(&id, author, &new.description, &[]),
            signer,
            publisher,
        );
    }
    if !new.labels.is_empty() {
        ingest_signed(ndb, build_labels(&id, &new.labels), signer, publisher);
    }
    if let Some(parent) = parent {
        ingest_signed(ndb, build_relation(&id, Some(&parent)), signer, publisher);
    }
    // The scalar fields go through the same builders their `Set*` edits use.
    if new.priority != Priority::None {
        let f = build_field(&id, Field::Priority, new.priority.as_str());
        ingest_signed(ndb, f, signer, publisher);
    }
    if let Some(estimate) = new.estimate {
        let f = build_field(&id, Field::Estimate, &estimate.to_string());
        ingest_signed(ndb, f, signer, publisher);
    }
    if let Some(due) = new.due {
        let f = build_field(&id, Field::Due, &due.to_string());
        ingest_signed(ndb, f, signer, publisher);
    }
    Some(id)
}

/// Every [`BoardAction`] but [`BoardAction::AddCard`], which [`apply_outcome`]
/// routes to [`add_card`] so it can report the created id.
fn apply_edit(
    ndb: &Ndb,
    board_id: &str,
    view: &BoardView,
    author: &Pubkey,
    signer: &Signer,
    action: BoardAction,
    publisher: &mut dyn Publisher,
) -> Option<Declined> {
    // The board `#a` coordinate is the *owner's*, not the signer's. On a shared
    // board the signer is a member, but the board (and every edit anchored to it)
    // lives under `30619:<owner>:<slug>`, which the folded `view` carries as
    // `view.author`. Anchoring at the member's own key would tag the edit at a
    // phantom coordinate `fold_shared_board(owner)` never gathers. On an own board
    // `view.author == author`, so this is a no-op there. `author`/`signer` stay the
    // acting editor, preserving authorship and seal attribution.
    let addr = board_address(&Pubkey::new(view.author), board_id);

    match action {
        BoardAction::MoveCard {
            card,
            to_col,
            to_row,
        } => {
            let col = view.columns.get(to_col)?;
            let rank = rank_for_insert(
                &col.cards,
                |c| c.id,
                |c| c.rank.as_str(),
                Some(card),
                to_row,
            );
            let after = find_card(view, card).map_or(0, |c| c.placed_at);
            ingest_signed(
                ndb,
                build_placement(board_id, &addr, &card, &col.id, &rank)
                    .created_at(next_after(after)),
                signer,
                publisher,
            );
        }
        BoardAction::AddCard(_) => {
            unreachable!("apply_outcome routes AddCard to add_card")
        }
        BoardAction::EditTitle { card, title } => {
            ingest_signed(ndb, build_subject_edit(&card, &title), signer, publisher);
        }
        BoardAction::EditDescription {
            card,
            description,
            attachments,
        } => {
            ingest_signed(
                ndb,
                build_cover_note(&card, author, &description, &attachments),
                signer,
                publisher,
            );
        }
        BoardAction::SetLabels { card, labels } => {
            ingest_signed(ndb, build_labels(&card, &labels), signer, publisher);
        }
        BoardAction::SetPriority { card, priority } => {
            let f = build_field(&card, Field::Priority, priority.as_str());
            ingest_signed(ndb, f, signer, publisher);
        }
        BoardAction::SetDue { card, due } => {
            let value = due.map(|d| d.to_string()).unwrap_or_default();
            ingest_signed(
                ndb,
                build_field(&card, Field::Due, &value),
                signer,
                publisher,
            );
        }
        BoardAction::SetEstimate { card, estimate } => {
            let value = estimate.map(|e| e.to_string()).unwrap_or_default();
            let f = build_field(&card, Field::Estimate, &value);
            ingest_signed(ndb, f, signer, publisher);
        }
        BoardAction::SetSequence {
            card,
            container,
            rank,
        } => {
            // Board-agnostic overlay: keyed by (container, card), no board `a`
            // tag, so it needs no board context here. The caller precomputes
            // `rank` via `seq_rank` against the container's current members.
            ingest_signed(
                ndb,
                build_sequence(&container, &card, &rank),
                signer,
                publisher,
            );
        }
        BoardAction::Resequence { container, order } => {
            // Re-rank the whole container in one shot: walk `order` top-first,
            // appending each member after the previous with the shared
            // `rank_between` kernel. Fresh, strictly increasing ranks give the
            // container a fully explicit order, so a later single-card drag can
            // insert against sequenced neighbours (see `SetSequence`).
            let mut prev: Option<String> = None;
            for card in &order {
                let rank = rank_between(prev.as_deref(), None);
                ingest_signed(
                    ndb,
                    build_sequence(&container, card, &rank),
                    signer,
                    publisher,
                );
                prev = Some(rank);
            }
        }
        BoardAction::SetParent { card, parent } => {
            if let Some(parent) = parent {
                if would_cycle(view, card, parent) {
                    return Some(Declined {
                        reason: DeclineReason::ParentCycle,
                        card,
                        other: parent,
                    });
                }
                ingest_signed(ndb, build_relation(&card, Some(&parent)), signer, publisher);
            } else {
                ingest_signed(ndb, build_relation(&card, None), signer, publisher);
            }
        }
        BoardAction::Block { card, on } => {
            // Refuse an edge that would close a dependency loop (same-board only;
            // see `would_block_cycle`).
            if would_block_cycle(view, card, on) {
                return Some(Declined {
                    reason: DeclineReason::BlockCycle,
                    card,
                    other: on,
                });
            }
            // Rebuild from the *raw* stored set, not the folded `blocked_by`: the
            // fold drops edges it couldn't resolve (e.g. a cross-board blocker),
            // so editing the resolved view would silently discard them.
            let cur = event::current_blockers(ndb, author, &card);
            let mut set: Vec<NoteId> = cur
                .as_ref()
                .map(|b| b.blockers.iter().map(|id| NoteId::new(*id)).collect())
                .unwrap_or_default();
            if set.contains(&on) {
                return Some(Declined {
                    reason: DeclineReason::AlreadyBlocked,
                    card,
                    other: on,
                });
            }
            set.push(on);
            republish_blockers(ndb, &card, &set, cur, signer, publisher);
        }
        BoardAction::Unblock { card, on } => {
            let cur = event::current_blockers(ndb, author, &card);
            let mut set: Vec<NoteId> = cur
                .as_ref()
                .map(|b| b.blockers.iter().map(|id| NoteId::new(*id)).collect())
                .unwrap_or_default();
            let before = set.len();
            set.retain(|id| *id != on);
            if set.len() == before {
                return Some(Declined {
                    reason: DeclineReason::NotBlocked,
                    card,
                    other: on,
                });
            }
            republish_blockers(ndb, &card, &set, cur, signer, publisher);
        }
        BoardAction::Relate { card, other } => {
            // Self-relation is meaningless; the reducer skips it anyway.
            if card == other {
                return Some(Declined {
                    reason: DeclineReason::SelfRelation,
                    card,
                    other,
                });
            }
            // Symmetric: skip if the edge already exists on *either* endpoint, so
            // the pair is stored once. Rebuild from the raw stored set (the fold
            // unions both directions), then add `other` to `card`'s endpoint.
            let cur = event::current_related(ndb, author, &card);
            let mut set: Vec<NoteId> = cur
                .as_ref()
                .map(|r| r.related.iter().map(|id| NoteId::new(*id)).collect())
                .unwrap_or_default();
            let reverse_has = event::current_related(ndb, author, &other)
                .is_some_and(|r| r.related.contains(card.bytes()));
            if set.contains(&other) || reverse_has {
                return Some(Declined {
                    reason: DeclineReason::AlreadyRelated,
                    card,
                    other,
                });
            }
            set.push(other);
            republish_related(ndb, &card, &set, cur, signer, publisher);
        }
        BoardAction::Unrelate { card, other } => {
            // Symmetric: the edge may live on either endpoint, so drop it from both
            // stored sets, republishing only the side(s) that actually change.
            let forward = unrelate_endpoint(ndb, author, &card, &other, signer, publisher);
            let reverse = unrelate_endpoint(ndb, author, &other, &card, signer, publisher);
            if !forward && !reverse {
                return Some(Declined {
                    reason: DeclineReason::NotRelated,
                    card,
                    other,
                });
            }
        }
        BoardAction::AddComment {
            card,
            body,
            reply_to,
            attachments,
        } => {
            // The comment is rooted on the issue, so we need the issue author
            // (the card's author) for the NIP-22 root `P`. Unknown card -> no-op.
            let c = find_card_any(view, card)?;
            let issue_author = Pubkey::new(c.author);

            // A reply additionally names the parent comment's author. If the
            // parent isn't on the card we know about, drop the reply rather than
            // mis-attribute it.
            let parent_author;
            let reply = match &reply_to {
                Some(parent) => {
                    let pc = c.comments.iter().find(|c| c.id == *parent)?;
                    parent_author = Pubkey::new(pc.author);
                    Some((parent, &parent_author))
                }
                None => None,
            };

            // Comments fold in `created_at` order (id as tiebreaker). Nostr
            // timestamps are whole seconds, so two comments posted in the same
            // second would tie and the id tiebreaker would order them at random —
            // a reply could sort ahead of the comment it answers. Stamp strictly
            // past the newest comment already on the card so order stays causal
            // (mirrors [`next_after`]).
            let latest = c.comments.iter().map(|c| c.created_at).max().unwrap_or(0);
            ingest_signed(
                ndb,
                build_comment(&card, &issue_author, reply, &body, &attachments)
                    .created_at(next_after(latest)),
                signer,
                publisher,
            );
        }
        BoardAction::AddReview {
            card,
            review,
            sources,
        } => {
            let c = find_card_any(view, card)?;
            // Every source must build before the record is written, so a bad
            // one leaves no half-recorded review behind.
            if sources
                .iter()
                .any(|s| event::ReviewSourceError::check(&s.name, &s.text).is_err())
            {
                return None;
            }
            // Records sort newest-first by `created_at` (id as tiebreaker), so
            // two recorded in the same second would order at random. Stamp
            // strictly past the card's newest record, like `AddComment`.
            let latest = c.reviews.first().map_or(0, |r| r.created_at);
            let at = next_after(latest);
            let record = ingest_signed(
                ndb,
                build_review(&card, &review).created_at(at),
                signer,
                publisher,
            )?;
            for source in &sources {
                let builder = build_review_source(&card, &record, source).ok()?;
                ingest_signed(ndb, builder.created_at(at), signer, publisher);
            }
        }
        BoardAction::AddReviewComments {
            card,
            record,
            comments,
        } => {
            let c = find_card_any(view, card)?;
            let r = c.reviews.iter().find(|r| r.id == record)?;
            let record_author = Pubkey::new(r.author);
            // A reply's `p` is the author of the comment it answers, so that
            // comment has to be on this record. Checked for the whole batch
            // before any of it is written, so a bad reply doesn't post half.
            let parents = comments
                .iter()
                .map(|comment| match comment.reply_to {
                    Some(id) => {
                        let parent = r.comments.iter().find(|c| c.id == id)?;
                        Some(Some((id, Pubkey::new(parent.author))))
                    }
                    None => Some(None),
                })
                .collect::<Option<Vec<_>>>()?;
            // A record's comments fold oldest-first (id as tiebreaker), so a
            // batch posted in one second would order at random. Stamp each
            // strictly past the one before, like `AddComment`.
            let mut latest = r.comments.last().map_or(0, |c| c.created_at);
            for (comment, parent) in comments.iter().zip(&parents) {
                latest = next_after(latest);
                ingest_signed(
                    ndb,
                    build_review_comment(
                        &record,
                        &record_author,
                        parent.as_ref().map(|(id, author)| (id, author)),
                        comment.location.as_ref(),
                        &comment.body,
                    )
                    .created_at(latest),
                    signer,
                    publisher,
                );
            }
        }
        BoardAction::AddReviewSources {
            card,
            record,
            sources,
        } => {
            let c = find_card_any(view, card)?;
            let r = c.reviews.iter().find(|r| r.id == record)?;
            let builders = sources
                .iter()
                .map(|source| build_review_source(&card, &record, source).ok())
                .collect::<Option<Vec<_>>>()?;
            // Newest per name wins at reduce time, so a re-recorded file must
            // stamp past the copy it replaces even within the same second.
            let latest = r.sources.iter().map(|s| s.created_at).max();
            let at = next_after(latest.unwrap_or(r.created_at));
            for builder in builders {
                ingest_signed(ndb, builder.created_at(at), signer, publisher);
            }
        }
        BoardAction::DeleteCard { card } => {
            // build_placement needs a rank; reuse the card's current one (or a
            // midpoint) — the column is the tombstone sentinel either way.
            let c = find_card(view, card);
            let rank = non_empty_rank(c.map_or("", |c| c.rank.as_str()));
            let after = c.map_or(0, |c| c.placed_at);
            ingest_signed(
                ndb,
                build_placement(board_id, &addr, &card, COL_DELETED, &rank)
                    .created_at(next_after(after)),
                signer,
                publisher,
            );
        }
        BoardAction::ArchiveCard { card } => {
            // Capture the card's current column so a restore can return it there.
            let CardInCol {
                col: from_col,
                card: c,
            } = find_card_col(view, card)?;
            let rank = non_empty_rank(&c.rank);
            ingest_signed(
                ndb,
                build_archive_placement(board_id, &addr, &card, from_col, &rank)
                    .created_at(next_after(c.placed_at)),
                signer,
                publisher,
            );
        }
        BoardAction::RestoreCard { card } => {
            let entry = view.archived.iter().find(|a| a.card.id == card)?;
            // Restore to the origin column, falling back to the first column if
            // that column is gone (the reducer would reflow it there anyway).
            let to_col = entry
                .from
                .as_deref()
                .filter(|id| view.columns.iter().any(|c| c.id == *id))
                .or_else(|| view.columns.first().map(|c| c.id.as_str()))?;
            let rank = non_empty_rank(&entry.card.rank);
            ingest_signed(
                ndb,
                build_placement(board_id, &addr, &card, to_col, &rank)
                    .created_at(next_after(entry.card.placed_at)),
                signer,
                publisher,
            );
        }
        BoardAction::AddColumn { name } => {
            let mut cols = column_defs(view);
            cols.push(ColumnDef::new(unique_col_id(&cols, &name), name));
            republish_board(ndb, board_id, view, signer, &cols, publisher);
        }
        BoardAction::RenameColumn { col, name } => {
            let mut cols = column_defs(view);
            let def = cols.get_mut(col)?;
            def.name = name;
            republish_board(ndb, board_id, view, signer, &cols, publisher);
        }
        BoardAction::RemoveColumn { col } => {
            let mut cols = column_defs(view);
            if col >= cols.len() {
                return None;
            }
            cols.remove(col);
            republish_board(ndb, board_id, view, signer, &cols, publisher);
        }
        BoardAction::MoveColumn { from, to } => {
            let mut cols = column_defs(view);
            if from >= cols.len() || to >= cols.len() || from == to {
                return None;
            }
            let def = cols.remove(from);
            cols.insert(to, def);
            republish_board(ndb, board_id, view, signer, &cols, publisher);
        }
        BoardAction::SetColumnTerminal { col, terminal } => {
            let mut cols = column_defs(view);
            let def = cols.get_mut(col)?;
            if def.terminal == terminal {
                return None;
            }
            def.terminal = terminal;
            republish_board(ndb, board_id, view, signer, &cols, publisher);
        }
        BoardAction::RenameBoard { title } => {
            // Same addressable-event republish as `republish_board`, but swapping
            // the title instead of the columns.
            let columns = column_defs(view);
            let def = BoardDef {
                title: &title,
                ..current_def(view, &columns)
            };
            republish_board_def(ndb, board_id, view, signer, def, publisher);
        }
        BoardAction::SetBoardEmoji { emoji } => {
            if view.emoji == emoji {
                return None;
            }
            let columns = column_defs(view);
            let def = BoardDef {
                emoji: emoji.as_deref(),
                ..current_def(view, &columns)
            };
            republish_board_def(ndb, board_id, view, signer, def, publisher);
        }
        BoardAction::DeleteBoard => set_board_deleted(ndb, board_id, view, signer, true, publisher),
        BoardAction::RestoreBoard => {
            set_board_deleted(ndb, board_id, view, signer, false, publisher)
        }
    }

    None
}

/// A board to operate on across a cross-board action: its `id` (slug), its
/// current folded `view`, and the [`SnsChannel`] its edits seal into. Bundled so
/// [`link_card`]/[`move_card_between_boards`] take one argument per board rather
/// than three each — and so each board's write is signed with *its own* channel,
/// which is the bug the bundle exists to make unrepresentable: a cross-board move
/// writes one event per board, and sealing the target's under the source's key
/// hands the target board a placement its own fold refuses to trust.
#[derive(Clone, Copy)]
pub struct BoardRef<'a> {
    pub id: &'a str,
    pub view: &'a BoardView,
    /// The channel this board's edits seal into — `None` for a plaintext board.
    pub channel: Option<&'a SnsChannel>,
}

/// Why a cross-board [`link_card`]/[`move_card_between_boards`] wrote nothing.
///
/// Both are all-or-nothing: a refusal means neither the target placement nor the
/// source tombstone was written, so the card stays exactly where it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrossBoardError {
    /// The target board's read path can't see the card's issue event, so a
    /// placement there would resolve to nothing and the card would simply vanish
    /// (`finalize` drops a placement whose issue it never gathered). Carries both
    /// board slugs for the message.
    UnreadableOnTarget { source: String, target: String },
    /// The target board has no column to place the card into.
    NoTargetColumn { target: String },
    /// Building or ingesting the placement failed.
    IngestFailed,
}

impl std::fmt::Display for CrossBoardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnreadableOnTarget { source, target } => write!(
                f,
                "a card's history is sealed to the board it was created on, and \
                 '{target}' can't read '{source}'s — the card would leave '{source}' \
                 without ever appearing on '{target}'"
            ),
            Self::NoTargetColumn { target } => {
                write!(f, "'{target}' has no column to place the card into")
            }
            Self::IngestFailed => write!(f, "couldn't ingest the placement"),
        }
    }
}

impl std::error::Error for CrossBoardError {}

/// Whether `target`'s own read path can see `card`'s issue event — the
/// precondition for placing the card there, because [`event::BoardReducer`]'s
/// finalize drops a placement whose issue it never gathered.
///
/// The two read paths gather issues differently, and neither reaches an issue
/// that belongs to a *differently sealed* board:
///
/// - A plaintext board folds by coordinate with no channel
///   ([`event::fold_shared_board`]), which gathers the owner's plaintext issues
///   its placements name, whatever board they are anchored to — but a sealed
///   card is a rumor, which that fold never trusts, so it can't land on one.
/// - A sealed board folds by coordinate over its channels
///   ([`event::board_scoped_filters`]), which gathers issues by their `a` tag or
///   a placement naming them and trusts only rumors sealed under its own team
///   key or its owner's plaintext ([`event::shared_fold_admits`]) — so an issue
///   sealed into another board's channel is invisible to it.
///
/// Channels are per-board by construction (each root derives from the slug), so
/// in practice this holds only between two plaintext boards, or for a card being
/// moved back to the sealed board it was created on. Making a card genuinely
/// cross-channel needs the issue re-sealed into the target channel — a schema
/// change, not a write-path fix (headway:headway/series-high-praise).
fn target_can_read_card(ndb: &Ndb, target: BoardRef, card: NoteId) -> bool {
    let Ok(txn) = Transaction::new(ndb) else {
        return false;
    };
    let Ok(note) = ndb.get_note_by_id(&txn, card.bytes()) else {
        return false;
    };
    let Some(channel) = target.channel else {
        return !note.is_rumor();
    };
    let team = [*channel.keys.team_keypair.pubkey.bytes()];
    if !event::shared_fold_admits(&note, &target.view.author, &team) {
        return false;
    }
    matches!(
        event::parse(&note),
        Some(event::HeadwayEvent::Issue(issue))
            if issue.board_id == target.id && issue.board_author == target.view.author
    )
}

/// Place `card` onto `target`, in the column whose id matches `prefer_col` when
/// the board has one, else the target's first column, at the end. Signed with
/// `secret` and sealed into `target`'s own channel. Returns the placement's note
/// id.
fn place_card(
    ndb: &Ndb,
    target: BoardRef,
    prefer_col: Option<&str>,
    secret: &[u8; 32],
    card: NoteId,
    publisher: &mut dyn Publisher,
) -> Result<NoteId, CrossBoardError> {
    // Anchor the placement at the target board's *owner* coordinate (see `apply`),
    // which the folded `target.view` carries — not the signing member's own key.
    let addr = board_address(&Pubkey::new(target.view.author), target.id);
    let col = prefer_col
        .and_then(|id| target.view.columns.iter().find(|c| c.id == id))
        .or_else(|| target.view.columns.first())
        .ok_or_else(|| CrossBoardError::NoTargetColumn {
            target: target.id.to_string(),
        })?;
    let rank = rank_for_insert(
        &col.cards,
        |c| c.id,
        |c| c.rank.as_str(),
        Some(card),
        col.cards.len(),
    );
    let after = find_card(target.view, card).map_or(0, |c| c.placed_at);
    ingest_signed(
        ndb,
        build_placement(target.id, &addr, &card, &col.id, &rank).created_at(next_after(after)),
        &Signer::new(secret, target.channel),
        publisher,
    )
    .ok_or(CrossBoardError::IngestFailed)
}

/// Link `card` from `source` onto `target`, preserving its column. This is a
/// *link*: membership is placement-driven, so the card keeps any other boards it
/// is already on, and the same issue (with all its overlays — title, labels,
/// comments) now shows on `target` too. It lands in the target column whose id
/// matches the card's column on `source`, falling back to the target's first
/// column when that column doesn't exist there. Returns the placement's note id.
///
/// Re-linking simply re-ranks (latest wins).
///
/// Refused with [`CrossBoardError::UnreadableOnTarget`] when `target`'s fold
/// can't see the card's issue (see [`target_can_read_card`]) — writing the
/// placement anyway would leave `target` holding a placement that resolves to
/// nothing, which reads as a card that was never linked at all.
pub fn link_card(
    ndb: &Ndb,
    source: BoardRef,
    target: BoardRef,
    secret: &[u8; 32],
    card: NoteId,
    publisher: &mut dyn Publisher,
) -> Result<NoteId, CrossBoardError> {
    if !target_can_read_card(ndb, target, card) {
        return Err(CrossBoardError::UnreadableOnTarget {
            source: source.id.to_string(),
            target: target.id.to_string(),
        });
    }
    let from_col = find_card_col(source.view, card).map(|found| found.col);
    place_card(ndb, target, from_col, secret, card, publisher)
}

/// Move `card` from the `source` board to the `target` board: link it onto
/// `target` (preserving its column, see [`link_card`]), then tombstone its
/// placement on `source`. The issue id and all its overlays are preserved — it's
/// the same card, just re-homed. Returns the new placement's note id.
///
/// Ordered link-then-tombstone, and the link is refused *before* either write,
/// so a move that can't land on `target` doesn't take the card off `source`
/// either. That order is load-bearing: the two events go to different boards,
/// and the tombstone is the destructive half.
pub fn move_card_between_boards(
    ndb: &Ndb,
    source: BoardRef,
    target: BoardRef,
    secret: &[u8; 32],
    card: NoteId,
    publisher: &mut dyn Publisher,
) -> Result<NoteId, CrossBoardError> {
    let placed = link_card(ndb, source, target, secret, card, publisher)?;
    // Placement-driven membership: a tombstone on the source removes it from
    // `source` only, leaving the freshly-linked placement on `target`. The
    // tombstone must land on the source *owner's* coordinate (see `apply`), which
    // `source.view.author` carries — not the signing member's own key — and seal
    // into the *source's* channel, which is the one its readers hold.
    let src_addr = board_address(&Pubkey::new(source.view.author), source.id);
    let c = find_card(source.view, card);
    let rank = non_empty_rank(c.map_or("", |c| c.rank.as_str()));
    let after = c.map_or(0, |c| c.placed_at);
    ingest_signed(
        ndb,
        build_placement(source.id, &src_addr, &card, COL_DELETED, &rank)
            .created_at(next_after(after)),
        &Signer::new(secret, source.channel),
        publisher,
    );
    Ok(placed)
}

/// Republish the board event with a new column list, preserving title/description.
///
/// The board is an addressable event, so a republish supersedes the prior one by
/// `created_at`. Nostr timestamps are whole seconds, so a quick succession of
/// edits (or our own seed-then-edit in tests) would tie and the reducer would
/// keep the *old* board — dropping the edit. Stamp a timestamp strictly greater
/// than the version we're editing so the new board always wins.
fn republish_board(
    ndb: &Ndb,
    board_id: &str,
    view: &BoardView,
    signer: &Signer,
    columns: &[ColumnDef],
    publisher: &mut dyn Publisher,
) {
    republish_board_def(
        ndb,
        board_id,
        view,
        signer,
        current_def(view, columns),
        publisher,
    );
}

/// Delete (`deleted`) or restore the board by republishing its definition with
/// the tombstone flag set or cleared, everything else carried over. A no-op when
/// the board is already in that state, so a repeat delete writes nothing.
fn set_board_deleted(
    ndb: &Ndb,
    board_id: &str,
    view: &BoardView,
    signer: &Signer,
    deleted: bool,
    publisher: &mut dyn Publisher,
) {
    if view.deleted == deleted {
        return;
    }
    let columns = column_defs(view);
    let def = BoardDef {
        deleted,
        ..current_def(view, &columns)
    };
    republish_board_def(ndb, board_id, view, signer, def, publisher);
}

/// `view`'s definition as it stands, over `columns`: what a board-level edit
/// starts from, overriding only the field it changes, so every other field
/// (the title, the emoji, the tombstone) carries over untouched.
fn current_def<'a>(view: &'a BoardView, columns: &'a [ColumnDef]) -> BoardDef<'a> {
    BoardDef {
        title: &view.title,
        description: &view.description,
        columns,
        deleted: view.deleted,
        emoji: view.emoji.as_deref(),
    }
}

/// Republish `board_id`'s definition as `def`, stamped strictly after the
/// version in `view` (see [`republish_board`]). The one write path for every
/// board-level edit — columns, title, delete and restore.
fn republish_board_def(
    ndb: &Ndb,
    board_id: &str,
    view: &BoardView,
    signer: &Signer,
    def: BoardDef,
    publisher: &mut dyn Publisher,
) {
    let created_at = now_secs().max(view.created_at + 1);
    let note = build_board_def(board_id, def);
    ingest_signed(ndb, note.created_at(created_at), signer, publisher);
}

/// The `created_at` to stamp on a re-placement that must supersede a prior
/// placement made at `prev`. Nostr timestamps are whole seconds, so a card
/// moved/deleted/archived in the same second it was last placed would *tie* the
/// reducer's latest-wins and silently no-op; stamp strictly past `prev` so the
/// new placement always wins (mirrors [`republish_board`]).
pub(crate) fn next_after(prev: u64) -> u64 {
    now_secs().max(prev + 1)
}

/// The `created_at` a write is stamped with, in whole seconds since the Unix
/// epoch (nostr's unit): [`crate::fmt::now`], the wall clock unless a snapshot
/// test froze it. Read through the same clock the board renders relative
/// times against, so a comment or review written during a frozen test reads
/// the same age on every run rather than how far the wall clock has moved
/// past the frozen instant.
fn now_secs() -> u64 {
    crate::fmt::now()
}

/// The current column definitions carried by `view`, ready to be edited and
/// republished.
fn column_defs(view: &BoardView) -> Vec<ColumnDef> {
    view.columns
        .iter()
        .map(|c| ColumnDef {
            id: c.id.clone(),
            name: c.name.clone(),
            terminal: c.terminal,
        })
        .collect()
}

/// Find a card anywhere on the board by id.
fn find_card(view: &BoardView, card: NoteId) -> Option<&CardView> {
    view.columns
        .iter()
        .flat_map(|c| c.cards.iter())
        .find(|c| c.id == card)
}

/// Find a card by id across the live columns *and* the archived set — commenting
/// on an archived card is still valid, so it needs the wider search.
fn find_card_any(view: &BoardView, card: NoteId) -> Option<&CardView> {
    find_card(view, card).or_else(|| view.archived.iter().map(|a| &a.card).find(|c| c.id == card))
}

/// Publish `card`'s complete blocker set, superseding its previous one. Blocker
/// sets resolve latest-authorised-wins and nostr timestamps are whole seconds, so
/// the new event is stamped strictly past the one it replaces (`prev`) — a
/// same-second re-block/unblock still wins (mirrors [`next_after`]'s use for
/// comments/placements).
fn republish_blockers(
    ndb: &Ndb,
    card: &NoteId,
    set: &[NoteId],
    prev: Option<event::BlockerSet>,
    signer: &Signer,
    publisher: &mut dyn Publisher,
) {
    let after = prev.map_or(0, |b| b.created_at);
    ingest_signed(
        ndb,
        build_blockers(card, set).created_at(next_after(after)),
        signer,
        publisher,
    );
}

/// Publish `card`'s complete related-to set, superseding its previous one.
/// Stamped strictly past `prev` for the same latest-authorised-wins reasons as
/// [`republish_blockers`].
fn republish_related(
    ndb: &Ndb,
    card: &NoteId,
    set: &[NoteId],
    prev: Option<event::RelatedSet>,
    signer: &Signer,
    publisher: &mut dyn Publisher,
) {
    let after = prev.map_or(0, |r| r.created_at);
    ingest_signed(
        ndb,
        build_related(card, set).created_at(next_after(after)),
        signer,
        publisher,
    );
}

/// Drop `other` from `card`'s stored related-to set, republishing the superseding
/// set only when the edge was actually present. One half of the symmetric
/// [`BoardAction::Unrelate`]: called for both endpoints so the edge is cleared
/// wherever it was stored. Returns whether this endpoint actually changed, so
/// the caller can report an edge that was on neither side.
fn unrelate_endpoint(
    ndb: &Ndb,
    author: &Pubkey,
    card: &NoteId,
    other: &NoteId,
    signer: &Signer,
    publisher: &mut dyn Publisher,
) -> bool {
    let cur = event::current_related(ndb, author, card);
    let mut set: Vec<NoteId> = cur
        .as_ref()
        .map(|r| r.related.iter().map(|id| NoteId::new(*id)).collect())
        .unwrap_or_default();
    let before = set.len();
    set.retain(|id| id != other);
    if set.len() == before {
        return false;
    }
    republish_related(ndb, card, &set, cur, signer, publisher);
    true
}

/// Would blocking `card` on `on` create a dependency cycle? A cycle would form
/// iff `on` is already (transitively) blocked by `card`, so this walks the
/// blocked-by graph outward from `on` looking for `card`. Refuses a self-block.
/// Like [`would_cycle`] it sees only this board's folded view; a blocker on
/// another board is treated as a leaf (its edges aren't followed), so cross-board
/// cycles aren't detected — the reducer renders any slipped-through cycle
/// harmlessly as mutual edges. Public so a GUI blocker picker can pre-filter its
/// candidates with the same rule the write path enforces.
pub fn would_block_cycle(view: &BoardView, card: NoteId, on: NoteId) -> bool {
    if card == on {
        return true;
    }
    let mut visited: HashSet<NoteId> = HashSet::new();
    let mut stack = vec![on];
    while let Some(id) = stack.pop() {
        if id == card {
            return true;
        }
        if !visited.insert(id) {
            continue;
        }
        // A blocker we can't resolve on this board (e.g. cross-board) is a leaf:
        // we can't follow its edges, so it can't extend a cycle we'd catch here.
        if let Some(c) = find_card_any(view, id) {
            stack.extend(c.blocked_by.iter().map(|e| e.id));
        }
    }
    false
}

/// Would parenting `card` under `parent` create a cycle? Walks the ancestor
/// chain upward from `parent` looking for `card`. The walk sees this board's
/// view only, so an ancestor placed solely on another board isn't followed —
/// good enough for the write-path guard (the reducer renders a slipped-through
/// cycle harmlessly, one level at a time). Also refuses an unknown parent, and
/// caps the walk so a pre-existing cycle can't spin it forever. Public so the
/// GUI's parent picker can filter its candidates with the same rule the write
/// path enforces.
pub fn would_cycle(view: &BoardView, card: NoteId, parent: NoteId) -> bool {
    let mut cur = Some(parent);
    for _ in 0..64 {
        let Some(id) = cur else {
            return false;
        };
        if id == card {
            return true;
        }
        let Some(c) = find_card_any(view, id) else {
            // Unknown ancestor: can't prove it's safe, refuse.
            return true;
        };
        cur = c.parent;
    }
    true
}

/// A card found on a board by [`find_card_col`], with where it sits.
struct CardInCol<'a> {
    /// The id of the column the card currently sits in.
    col: &'a str,
    /// The card.
    card: &'a CardView,
}

/// Find a card and the id of the column it currently sits in.
fn find_card_col(view: &BoardView, card: NoteId) -> Option<CardInCol<'_>> {
    view.columns.iter().find_map(|col| {
        col.cards.iter().find(|c| c.id == card).map(|c| CardInCol {
            col: col.id.as_str(),
            card: c,
        })
    })
}

/// A placement needs a rank; fall back to a midpoint when the card has none
/// (e.g. it was sitting unplaced in the fallback column).
fn non_empty_rank(rank: &str) -> String {
    if rank.is_empty() {
        "m".to_string()
    } else {
        rank.to_string()
    }
}

/// Compute a fractional rank that lands an item at display index `to_row` among
/// `items` (sorted by rank). `id_of`/`rank_of` read each item's stable id and its
/// current rank string, so this one function serves every ordering axis — a
/// column's cards (keyed on [`CardView::rank`]) today, and any container-scoped
/// sequence tomorrow — rather than a copy per axis. `moving` excludes the item
/// being moved from the neighbour search so an in-place move doesn't fence itself.
fn rank_for_insert<T>(
    items: &[T],
    id_of: impl Fn(&T) -> NoteId,
    rank_of: impl Fn(&T) -> &str,
    moving: Option<NoteId>,
    to_row: usize,
) -> String {
    let others: Vec<&T> = items.iter().filter(|&c| Some(id_of(c)) != moving).collect();

    // `to_row` indexes the displayed list (which still includes the moved item);
    // translate it into an index among `others`.
    let pos = match moving.and_then(|m| items.iter().position(|c| id_of(c) == m)) {
        Some(cur) if cur < to_row => to_row - 1,
        _ => to_row,
    };
    let pos = pos.min(others.len());

    let left = pos
        .checked_sub(1)
        .and_then(|i| others.get(i).copied())
        .map(&rank_of);
    let right = others.get(pos).copied().map(&rank_of);
    rank_between(left, right)
}

/// Where to insert a card within a container's sequenced work-order, resolved by
/// [`seq_rank`]. `After`/`Before` name an anchor that must itself already be
/// sequenced.
pub enum SeqPosition {
    /// Before every currently-sequenced member.
    First,
    /// After every currently-sequenced member.
    Last,
    /// Immediately after the given (already-sequenced) card.
    After(NoteId),
    /// Immediately before the given (already-sequenced) card.
    Before(NoteId),
}

/// A container member with its resolved seq rank, for [`seq_rank`]'s insert math.
struct SeqMember {
    id: NoteId,
    rank: String,
}

/// The container's currently-sequenced members, in work-order (ascending seq
/// rank). A board root's members are its top-level (non-subissue) cards; a card
/// container's are that card's subissues. Unsequenced members are excluded —
/// they have no rank to anchor an insert against.
fn sequenced_members(view: &BoardView, container: &Container) -> Vec<SeqMember> {
    match container {
        Container::Card(parent) => find_card(view, NoteId::new(*parent))
            .map(|c| {
                c.subissues
                    .iter()
                    .filter_map(|s| s.seq.clone().map(|rank| SeqMember { id: s.id, rank }))
                    .collect()
            })
            .unwrap_or_default(),
        Container::BoardRoot(_) => {
            let mut members: Vec<SeqMember> = view
                .columns
                .iter()
                .flat_map(|col| col.cards.iter())
                .filter(|c| c.parent.is_none())
                .filter_map(|c| c.seq.clone().map(|rank| SeqMember { id: c.id, rank }))
                .collect();
            members.sort_by(|a, b| a.rank.cmp(&b.rank));
            members
        }
    }
}

/// Compute the fractional rank that lands `card` at `position` within
/// `container`, using the container's currently-sequenced members and the shared
/// [`rank_for_insert`] kernel (the same one that ranks cards within a column).
/// Errors when an `After`/`Before` anchor isn't itself sequenced yet — with the
/// lazy default most members aren't, so the caller should sequence the anchor
/// first or use `First`/`Last`.
pub fn seq_rank(
    view: &BoardView,
    container: &Container,
    card: NoteId,
    position: &SeqPosition,
) -> std::result::Result<String, String> {
    let members = sequenced_members(view, container);
    let anchor_row = |anchor: &NoteId, offset: usize| {
        members
            .iter()
            .position(|m| &m.id == anchor)
            .map(|i| i + offset)
            .ok_or_else(|| {
                format!(
                    "{} isn't sequenced yet — sequence it first, or use --first/--last",
                    anchor.hex()
                )
            })
    };
    let to_row = match position {
        SeqPosition::First => 0,
        SeqPosition::Last => members.len(),
        SeqPosition::After(a) => anchor_row(a, 1)?,
        SeqPosition::Before(a) => anchor_row(a, 0)?,
    };
    Ok(rank_for_insert(
        &members,
        |m| m.id,
        |m| m.rank.as_str(),
        Some(card),
        to_row,
    ))
}

/// The edit that moves `card` within `container`'s work-order to just above
/// `before` (another member), or to the end when `before` is `None` — what a
/// drag-reorder drop emits, from the card detail's subissue list and the
/// issue list's work-order mode alike. `None` when the drop changes nothing
/// (`card` isn't a member, or it lands where it already is).
///
/// Two paths, because the lazy sort (sequenced members lead by rank, the rest
/// follow by creation order) means a lone [`BoardAction::SetSequence`] can only
/// land a card *ahead of every unsequenced member*:
///
/// - **Already fully sequenced:** one `SetSequence` insert, its rank from
///   [`seq_rank`] against `before` (or after the last member).
/// - **Not fully sequenced:** [`BoardAction::Resequence`] promotes the whole
///   container to an explicit order with `card` in the drop gap. One drag
///   makes the container fully sequenced; every later drag takes the cheap
///   single-insert path above.
pub fn reorder(
    view: &BoardView,
    container: &Container,
    card: NoteId,
    before: Option<NoteId>,
) -> Option<BoardAction> {
    let members = crate::traversal::members(view, container);
    if !members.contains(&card) {
        return None;
    }
    let order = reorder_ids(&members, card, before);
    if order == members {
        return None;
    }
    if sequenced_members(view, container).len() < members.len() {
        return Some(BoardAction::Resequence {
            container: container.clone(),
            order,
        });
    }
    let position = before.map_or(SeqPosition::Last, SeqPosition::Before);
    let rank = seq_rank(view, container, card, &position).ok()?;
    Some(BoardAction::SetSequence {
        card,
        container: container.clone(),
        rank,
    })
}

/// `members` (in work-order) with `card` lifted out and put back just above
/// `before`, or at the end when `before` is `None` or not among them.
fn reorder_ids(members: &[NoteId], card: NoteId, before: Option<NoteId>) -> Vec<NoteId> {
    let mut order: Vec<NoteId> = members.iter().copied().filter(|&id| id != card).collect();
    let at = before
        .and_then(|b| order.iter().position(|&id| id == b))
        .unwrap_or(order.len());
    order.insert(at, card);
    order
}

/// Slugify `name` into a column id not already present in `existing`.
fn unique_col_id(existing: &[ColumnDef], name: &str) -> String {
    let mut base: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    // Collapse runs of '-' and trim them from the ends.
    while base.contains("--") {
        base = base.replace("--", "-");
    }
    let base = base.trim_matches('-').to_string();
    let base = if base.is_empty() {
        "col".to_string()
    } else {
        base
    };

    let taken = |id: &str| existing.iter().any(|c| c.id == id);
    if !taken(&base) {
        return base;
    }
    let mut n = 2;
    loop {
        let candidate = format!("{base}-{n}");
        if !taken(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::load_board;
    use crate::test_config;
    use nostrdb::{Filter, Ndb, SubscriptionStream, Transaction};
    use nostrdb_net::FullKeypair;
    use std::time::Duration;

    struct TestNdb {
        ndb: Ndb,
        _dir: tempfile::TempDir,
        kp: FullKeypair,
    }

    impl TestNdb {
        fn new() -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let ndb = Ndb::new(dir.path().to_str().unwrap(), &test_config()).unwrap();
            Self {
                ndb,
                _dir: dir,
                kp: FullKeypair::generate(),
            }
        }

        fn secret(&self) -> [u8; 32] {
            self.kp.secret_key.secret_bytes()
        }

        /// Fold the board out of ndb until `pred` holds. Ingest is async, so
        /// between folds this awaits the writer's own subscription notification
        /// (see [`await_ingest`]) rather than polling against a wall-clock
        /// deadline — the only way to wait for an async ingest that a loaded CI
        /// runner can't race.
        async fn wait<F>(&self, pred: F) -> BoardView
        where
            F: Fn(&BoardView) -> bool,
        {
            let mut stream = ingest_stream(&self.ndb, &self.kp.pubkey);
            loop {
                {
                    let txn = Transaction::new(&self.ndb).unwrap();
                    if let Some(view) = load_board(&self.ndb, &txn, &self.kp.pubkey, BOARD_ID)
                        && pred(&view)
                    {
                        return view;
                    }
                }
                await_ingest(&mut stream).await;
            }
        }

        /// Apply an action, handing back the reducer's [`Declined`] (if any) so a
        /// test can assert *why* an edit produced no events.
        fn apply(&self, view: &BoardView, action: BoardAction) -> Option<Declined> {
            super::apply(
                &self.ndb,
                BOARD_ID,
                view,
                &self.kp.pubkey,
                &Signer::new(&self.secret(), None),
                action,
                &mut NoPublish,
            )
        }
    }

    /// Open a live await-handle on `author`'s headway events. Subscribing before
    /// a wait means every note the async writer ingests *after* this point wakes
    /// [`await_ingest`], so the fold loops advance on the writer's own
    /// notification instead of a wall-clock sleep.
    fn ingest_stream(ndb: &Ndb, author: &Pubkey) -> SubscriptionStream {
        let sub = ndb.subscribe(&[event::headway_filter(author)]).unwrap();
        SubscriptionStream::new(ndb.clone(), sub)
    }

    /// Await the next batch of ingested notes on `stream`, bounded by
    /// [`crate::INGEST_TIMEOUT`] so a write whose notes never arrive fails here
    /// instead of parking the test thread forever.
    ///
    /// Note what this does *not* bound: a caller looping on a predicate that
    /// never holds while notes keep arriving still spins. The deadline covers
    /// the case that actually bites — nothing being ingested at all.
    async fn await_ingest(stream: &mut SubscriptionStream) {
        stream
            .wait_for_notes(1, crate::INGEST_TIMEOUT)
            .await
            .expect("a note ingested before the deadline");
    }

    fn col_titles(view: &BoardView) -> Vec<String> {
        view.columns.iter().map(|c| c.name.clone()).collect()
    }

    fn card_titles(view: &BoardView, col: usize) -> Vec<String> {
        view.columns[col]
            .cards
            .iter()
            .map(|c| c.title.clone())
            .collect()
    }

    /// The id of the (first) card titled `title`, across every column.
    fn card_id_by_title(view: &BoardView, title: &str) -> Option<NoteId> {
        view.columns
            .iter()
            .flat_map(|c| c.cards.iter())
            .find(|c| c.title == title)
            .map(|c| c.id)
    }

    /// A board created with [`create_shared_board`] is sealed into its SNS channel
    /// from note #1: the definition folds through the shared (team-key) path, not as
    /// a plaintext own-board event. Proves derive → register → seal → auto-unwrap
    /// round-trips through a real `Ndb`.
    #[tokio::test]
    async fn create_shared_board_seals_definition_into_channel() {
        let t = TestNdb::new();
        // The account key must be registered for the self-share (1059) to unwrap.
        t.ndb.add_key(&t.secret());

        let root = nostrdb_net::sns::derive_board_root(&t.secret(), BOARD_ID);
        assert!(create_shared_board(
            &t.ndb,
            &t.kp.pubkey,
            &t.secret(),
            BOARD_ID,
            "Team Board",
            &root,
            &mut NoPublish,
        ));

        let team_pk = nostrdb_net::sns::derive_sns_keys(&root)
            .unwrap()
            .team_keypair
            .pubkey;
        let board_addr = board_address(&t.kp.pubkey, BOARD_ID);

        // Ingest is async; fold the shared coordinate until the sealed def lands.
        let mut stream = ingest_stream(&t.ndb, &t.kp.pubkey);
        let view = loop {
            {
                let txn = Transaction::new(&t.ndb).unwrap();
                if let Some(v) = event::load_shared_board(
                    &t.ndb,
                    &txn,
                    &board_addr,
                    std::slice::from_ref(&team_pk),
                ) {
                    break v;
                }
            }
            await_ingest(&mut stream).await;
        };
        assert_eq!(view.title, "Team Board");
        assert_eq!(col_titles(&view).len(), 5);
    }

    /// Sharing an existing board hands over its key, it does not re-seal history:
    /// [`share_board`] publishes exactly one event — a NIP-59 gift wrap (kind 1059)
    /// of the key-share — and no board content. The board stays sealed under the
    /// same root, so a recipient reads all existing history with just that root
    /// (that a co-member then reads the sealed board is covered by the two-party
    /// relay tests; that the share carries the right root, by the `teams` tests).
    #[test]
    fn sharing_a_board_only_hands_over_the_key() {
        #[derive(Default)]
        struct Recorder {
            frames: Vec<String>,
        }
        impl Publisher for Recorder {
            fn publish(&mut self, frame: &str) {
                self.frames.push(frame.to_owned());
            }
        }

        let t = TestNdb::new();
        t.ndb.add_key(&t.secret());
        let member = FullKeypair::generate();

        let root = nostrdb_net::sns::derive_board_root(&t.secret(), BOARD_ID);
        assert!(create_shared_board(
            &t.ndb,
            &t.kp.pubkey,
            &t.secret(),
            BOARD_ID,
            "Shared",
            &root,
            &mut NoPublish,
        ));
        let board_addr = board_address(&t.kp.pubkey, BOARD_ID);

        let mut rec = Recorder::default();
        assert!(share_board(
            &t.ndb,
            &t.secret(),
            &member.pubkey,
            &board_addr,
            &root,
            &mut rec,
        ));

        // One published event, and it's the key-share gift wrap — no re-sealed
        // board envelopes (kind 1081), so existing history is untouched.
        assert_eq!(rec.frames.len(), 1);
        assert!(rec.frames[0].contains("\"kind\":1059"));
        assert!(!rec.frames[0].contains("\"kind\":1081"));
    }

    /// The auto-seeded default board converges across an account's devices. Each
    /// device seeds the default independently at the same coordinate; because its
    /// root is *derived* from the account secret + slug (not a per-device random
    /// value), both devices arrive at the identical SNS channel, so device B adopts
    /// device A's board instead of forking a second channel that never folds
    /// together. This is exactly why every board's root comes from
    /// [`nostrdb_net::sns::derive_board_root`] (see the create path in `notedeck_headway`).
    #[tokio::test]
    async fn default_board_converges_across_devices() {
        #[derive(Default)]
        struct Recorder {
            frames: Vec<String>,
        }
        impl Publisher for Recorder {
            fn publish(&mut self, frame: &str) {
                self.frames.push(frame.to_owned());
            }
        }

        // One account, two devices (separate dbs) sharing its secret.
        let kp = FullKeypair::generate();
        let secret = kp.secret_key.secret_bytes();

        // The load-bearing property: both devices derive the SAME default root, so
        // independent seeds converge instead of forking the channel.
        let root_a = nostrdb_net::sns::derive_board_root(&secret, BOARD_ID);
        let root_b = nostrdb_net::sns::derive_board_root(&secret, BOARD_ID);
        assert_eq!(
            root_a, root_b,
            "derived default root is stable across devices"
        );
        // Contrast: a different slug derives an unrelated root, so per-board keys
        // stay isolated (sharing one board's key can't unlock another).
        assert_ne!(
            nostrdb_net::sns::derive_board_root(&secret, "other-board"),
            root_a,
            "a different slug derives an unrelated root"
        );

        let team_pk = nostrdb_net::sns::derive_sns_keys(&root_a)
            .unwrap()
            .team_keypair
            .pubkey;
        let board_addr = board_address(&kp.pubkey, BOARD_ID);

        // Device A seeds the default under the derived root and publishes it.
        let dir_a = tempfile::TempDir::new().unwrap();
        let ndb_a = Ndb::new(dir_a.path().to_str().unwrap(), &test_config()).unwrap();
        ndb_a.add_key(&secret);
        let mut wire = Recorder::default();
        assert!(create_shared_board(
            &ndb_a, &kp.pubkey, &secret, BOARD_ID, "Headway", &root_a, &mut wire,
        ));

        // Device B seeds the default independently, before it has synced A's board.
        let dir_b = tempfile::TempDir::new().unwrap();
        let ndb_b = Ndb::new(dir_b.path().to_str().unwrap(), &test_config()).unwrap();
        ndb_b.add_key(&secret);
        assert!(create_shared_board(
            &ndb_b,
            &kp.pubkey,
            &secret,
            BOARD_ID,
            "Headway",
            &root_b,
            &mut NoPublish,
        ));

        // B now syncs A's published board events. Both sealed the board-def at the
        // same coordinate under the same channel key (B registered the identical
        // root, so it unwraps A's envelope), so it is the same replaceable event —
        // B still folds exactly one board under the shared channel, not two.
        for frame in &wire.frames {
            let _ = ndb_b.process_event_with(frame, IngestMetadata::new().client(true));
        }

        let mut ok = false;
        for _ in 0..300 {
            {
                let txn = Transaction::new(&ndb_b).unwrap();
                if event::load_shared_board(
                    &ndb_b,
                    &txn,
                    &board_addr,
                    std::slice::from_ref(&team_pk),
                )
                .is_some()
                {
                    ok = true;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            ok,
            "device B folds the default board under the one shared derived channel"
        );
    }

    /// Migrating a plaintext board re-seals it in place: its existing card folds via
    /// the shared/team-key path afterward, with the **same id** (no delete/recreate).
    /// Exercises the nostrdb promote-in-place path end to end. (Uses a bounded poll,
    /// not an ingest-notification wait, because the promote deliberately does not
    /// notify subscriptions.)
    #[tokio::test]
    async fn migrate_board_to_sns_reseals_in_place() {
        let t = TestNdb::new();
        t.ndb.add_key(&t.secret());

        // Pre-migration: a plaintext board with a card.
        seed_default_board(&t.ndb, &t.kp.pubkey, &t.secret(), BOARD_ID, &mut NoPublish);
        let view = t.wait(|v| v.columns.len() == 5).await;
        t.apply(
            &view,
            BoardAction::AddCard(NewCard {
                col: 0,
                title: "existing card".into(),
                ..NewCard::default()
            }),
        );
        let plaintext = t
            .wait(|v| card_id_by_title(v, "existing card").is_some())
            .await;
        let card_id = card_id_by_title(&plaintext, "existing card").unwrap();

        // Migrate under the board's derived root.
        let root = nostrdb_net::sns::derive_board_root(&t.secret(), BOARD_ID);
        let sealed = migrate_board_to_sns(
            &t.ndb,
            &t.kp.pubkey,
            &t.secret(),
            BOARD_ID,
            &root,
            &mut NoPublish,
        );
        assert!(
            sealed >= 2,
            "board-def + card re-sealed at least; got {sealed}"
        );

        // It now folds via the shared path, with the SAME card id preserved.
        let team_pk = nostrdb_net::sns::derive_sns_keys(&root)
            .unwrap()
            .team_keypair
            .pubkey;
        let board_addr = board_address(&t.kp.pubkey, BOARD_ID);
        let mut folded = None;
        for _ in 0..300 {
            {
                let txn = Transaction::new(&t.ndb).unwrap();
                if let Some(v) = event::load_shared_board(
                    &t.ndb,
                    &txn,
                    &board_addr,
                    std::slice::from_ref(&team_pk),
                ) && card_id_by_title(&v, "existing card").is_some()
                {
                    folded = Some(v);
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let shared = folded.expect("migrated board folds via the shared path with its card");
        assert_eq!(card_id_by_title(&shared, "existing card"), Some(card_id));
    }

    /// Does a migrated board still fold after a db reopen (an app restart)? Seed a
    /// plaintext board + card, migrate it in place, prove it folds live, then drop
    /// the db and reopen the same dir with the team root re-registered. If the
    /// shared fold comes up empty here, the after-restart "Loading shared board…"
    /// hang is reproduced at the fold layer; if it folds, the hang lives upstream
    /// (the app never obtains/keeps the sealed board-def — a reconcile concern).
    #[tokio::test]
    async fn migrated_board_folds_after_reopen() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        let kp = FullKeypair::generate();
        let secret = kp.secret_key.secret_bytes();
        let root = nostrdb_net::sns::derive_board_root(&secret, BOARD_ID);
        let team_pk = nostrdb_net::sns::derive_sns_keys(&root)
            .unwrap()
            .team_keypair
            .pubkey;
        let board_addr = board_address(&kp.pubkey, BOARD_ID);

        async fn wait_plaintext(
            ndb: &Ndb,
            author: &Pubkey,
            pred: impl Fn(&BoardView) -> bool,
        ) -> BoardView {
            let mut stream = ingest_stream(ndb, author);
            loop {
                {
                    let txn = Transaction::new(ndb).unwrap();
                    if let Some(v) = load_board(ndb, &txn, author, BOARD_ID)
                        && pred(&v)
                    {
                        return v;
                    }
                }
                await_ingest(&mut stream).await;
            }
        }

        // Session 1: build a plaintext board + card, then migrate in place.
        {
            let ndb = Ndb::new(&path, &test_config()).unwrap();
            ndb.add_key(&secret);
            seed_default_board(&ndb, &kp.pubkey, &secret, BOARD_ID, &mut NoPublish);
            let view = wait_plaintext(&ndb, &kp.pubkey, |v| v.columns.len() == 5).await;
            apply(
                &ndb,
                BOARD_ID,
                &view,
                &kp.pubkey,
                &Signer::new(&secret, None),
                BoardAction::AddCard(NewCard {
                    col: 0,
                    title: "existing card".into(),
                    ..NewCard::default()
                }),
                &mut NoPublish,
            );
            wait_plaintext(&ndb, &kp.pubkey, |v| {
                card_id_by_title(v, "existing card").is_some()
            })
            .await;

            let sealed =
                migrate_board_to_sns(&ndb, &kp.pubkey, &secret, BOARD_ID, &root, &mut NoPublish);
            assert!(sealed >= 2, "board-def + card re-sealed; got {sealed}");

            // Promote is no-notify: bounded poll until the shared fold surfaces live.
            let mut ok = false;
            for _ in 0..300 {
                {
                    let txn = Transaction::new(&ndb).unwrap();
                    if event::load_shared_board(
                        &ndb,
                        &txn,
                        &board_addr,
                        std::slice::from_ref(&team_pk),
                    )
                    .and_then(|v| card_id_by_title(&v, "existing card"))
                    .is_some()
                    {
                        ok = true;
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            assert!(ok, "migrated board folds live before reopen");
        }

        // Session 2: reopen the same dir (an app restart) and re-register the root.
        let ndb = Ndb::new(&path, &test_config()).unwrap();
        assert!(ndb.add_team_root(&root));
        let txn = Transaction::new(&ndb).unwrap();
        let reopened =
            event::load_shared_board(&ndb, &txn, &board_addr, std::slice::from_ref(&team_pk))
                .expect("migrated board must still fold via the shared path after reopen");
        assert!(
            card_id_by_title(&reopened, "existing card").is_some(),
            "the sealed card survives the reopen"
        );
    }

    #[tokio::test]
    async fn reorder_subissues_promotes_unsequenced_children_into_exact_order() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let view = wait_for_demo_seed(&t).await;

        // A parent with three children, all left unsequenced (creation order).
        t.apply(
            &view,
            BoardAction::AddCard(NewCard {
                col: 1,
                title: "epic".into(),
                ..NewCard::default()
            }),
        );
        let view = t.wait(|v| card_id_by_title(v, "epic").is_some()).await;
        let epic = card_id_by_title(&view, "epic").unwrap();
        for title in ["a", "b", "c"] {
            let v = t.wait(|v| card_id_by_title(v, "epic").is_some()).await;
            t.apply(
                &v,
                BoardAction::AddCard(NewCard {
                    col: 1,
                    title: title.into(),
                    parent: Some(epic),
                    ..NewCard::default()
                }),
            );
        }
        let view = t
            .wait(|v| find_card(v, epic).is_some_and(|c| c.subissues.len() == 3))
            .await;
        let id = |title: &str| card_id_by_title(&view, title).unwrap();
        let (a, b, c) = (id("a"), id("b"), id("c"));

        // Promote into an order that isn't creation order: c, a, b.
        t.apply(
            &view,
            BoardAction::Resequence {
                container: Container::Card(*epic.bytes()),
                order: vec![c, a, b],
            },
        );

        // Every child is now sequenced, in exactly the requested order — the
        // proof a drop into an all-unsequenced list lands where dropped rather
        // than snapping to the top.
        let view = t
            .wait(|v| {
                find_card(v, epic)
                    .is_some_and(|card| card.subissues.iter().all(|s| s.seq.is_some()))
            })
            .await;
        let order: Vec<NoteId> = find_card(&view, epic)
            .unwrap()
            .subissues
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(order, vec![c, a, b]);
    }

    #[test]
    fn reorder_ids_moves_a_card_into_the_drop_gap() {
        let ids: Vec<NoteId> = (1..=4u8).map(|n| NoteId::new([n; 32])).collect();
        let (a, b, c, d) = (ids[0], ids[1], ids[2], ids[3]);

        // Drop D above B (gap `before = B`): D lands just before B.
        assert_eq!(reorder_ids(&ids, d, Some(b)), vec![a, d, b, c]);
        // Drop D to the very top (gap `before` = the old first card A): D leads.
        assert_eq!(reorder_ids(&ids, d, Some(a)), vec![d, a, b, c]);
        // Drop B below C, i.e. above D: reinserted just before D.
        assert_eq!(reorder_ids(&ids, b, Some(d)), vec![a, c, b, d]);
        // Dropped past the last row (`before = None`): appended to the end.
        assert_eq!(reorder_ids(&ids, b, None), vec![a, c, d, b]);
    }

    /// Seed the populated demo board for the card-operation tests to act on.
    /// Columns: Backlog, Todo, In Progress, In Review, Done; cards 3 / 2 / 1 / 0 / 1.
    /// Seeded in the past so follow-up edits (stamped with the wall clock)
    /// always sort after it.
    /// The demo seed, fully folded.
    ///
    /// Trivial now that [`seed_demo`] does not return until every seeded event
    /// is committed; kept because the tests read better naming the barrier, and
    /// because the fold still has to run once to produce the view.
    async fn wait_for_demo_seed(t: &TestNdb) -> BoardView {
        t.wait(|v| v.columns.iter().map(|c| c.cards.len()).sum::<usize>() == 7)
            .await
    }

    /// Seed the demo board and wait for *all* of it to land.
    ///
    /// The count comes from `seed_demo_board` itself, which returns how many
    /// events it ingested. That matters because the seed has a tail: it writes
    /// seven cards and then amends some of them — renaming the event-model card,
    /// moving the drag card out of Todo — and the amendments land independently
    /// of the cards. Every predicate tried here before enumerated some of that
    /// tail and missed the rest. Waiting on seven cards alone let a test add a
    /// card and then race the move; waiting on seven cards plus the rename (the
    /// previous attempt) still missed the move, and `add_card_appends_to_column`
    /// failed on CI with left: "Drag-and-drop between columns", right: "New
    /// idea" — its `columns[1].len() == 3` barrier was satisfied by the drag
    /// card that had not moved out yet, not by the card it had just added.
    ///
    /// Counting the seed's own events needs no such enumeration and cannot go
    /// stale when the fixture gains an event.
    async fn seed_demo(t: &TestNdb) {
        // Subscribed before the first write, so nothing can commit unseen.
        let sub = t
            .ndb
            .subscribe(&[Filter::new().authors([t.kp.pubkey.bytes()]).build()])
            .expect("subscribe");
        let expected = seed_demo_board(
            &t.ndb,
            &t.kp.pubkey,
            &t.secret(),
            BOARD_ID,
            1_700_000_000,
            &mut NoPublish,
        );
        t.ndb
            .wait_for_all_notes_within(sub, expected as u32, Duration::from_secs(30))
            .await
            .expect("demo seed ingested");
    }

    #[tokio::test]
    async fn seed_materialises_default_board() {
        let t = TestNdb::new();
        seed_default_board(&t.ndb, &t.kp.pubkey, &t.secret(), BOARD_ID, &mut NoPublish);

        // The default board is card-less: just the five columns.
        let view = t.wait(|v| v.columns.len() == 5).await;
        assert_eq!(
            col_titles(&view),
            ["Backlog", "Todo", "In Progress", "In Review", "Done"]
        );
        assert!(view.columns.iter().all(|c| c.cards.is_empty()));
    }

    #[tokio::test]
    async fn seed_demo_materialises_cards() {
        let t = TestNdb::new();
        seed_demo(&t).await;

        // Both halves of the seed, cards and the subject amendment that renames
        // the first backlog card — neither implies the other (see
        // `wait_for_demo_seed`).
        let view = wait_for_demo_seed(&t).await;
        assert_eq!(view.columns.iter().map(|c| c.cards.len()).sum::<usize>(), 7);
        assert_eq!(view.columns[0].cards.len(), 3);
        // Done is the last column; the seeded "done" card lands there.
        assert_eq!(view.columns.last().unwrap().cards.len(), 1);
        assert!(!view.columns[0].cards[0].description.is_empty());
    }

    #[tokio::test]
    async fn add_card_appends_to_column() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let view = wait_for_demo_seed(&t).await;

        t.apply(
            &view,
            BoardAction::AddCard(NewCard {
                col: 1,
                title: "New idea".to_string(),
                ..NewCard::default()
            }),
        );

        let view = t.wait(|v| v.columns[1].cards.len() == 3).await;
        assert_eq!(card_titles(&view, 1).last().unwrap(), "New idea");
    }

    #[tokio::test]
    async fn add_card_with_labels_tags_the_new_card() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let view = wait_for_demo_seed(&t).await;

        t.apply(
            &view,
            BoardAction::AddCard(NewCard {
                col: 1,
                title: "Tagged idea".to_string(),
                labels: vec!["bug".to_string(), "ux".to_string()],
                ..NewCard::default()
            }),
        );

        let view = t
            .wait(|v| {
                v.columns[1]
                    .cards
                    .iter()
                    .any(|c| c.title == "Tagged idea" && c.labels.len() == 2)
            })
            .await;
        let card = view.columns[1]
            .cards
            .iter()
            .find(|c| c.title == "Tagged idea")
            .unwrap();
        assert_eq!(card.labels, vec!["bug".to_string(), "ux".to_string()]);
    }

    #[tokio::test]
    async fn add_card_with_description_sets_cover_note() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let view = wait_for_demo_seed(&t).await;

        // A non-empty description on `AddCard` should surface as the card's
        // description, exactly as a follow-up `EditDescription` would — proving
        // the create path emits the same cover note in one publish.
        t.apply(
            &view,
            BoardAction::AddCard(NewCard {
                col: 1,
                title: "Documented idea".to_string(),
                description: "the details".to_string(),
                ..NewCard::default()
            }),
        );

        let view = t
            .wait(|v| {
                v.columns[1]
                    .cards
                    .iter()
                    .any(|c| c.title == "Documented idea" && c.description == "the details")
            })
            .await;
        // An empty description, by contrast, emits no cover note at all.
        let card = view.columns[1]
            .cards
            .iter()
            .find(|c| c.title == "Documented idea")
            .unwrap();
        assert_eq!(card.description, "the details");
    }

    /// An `AddCard` carrying a priority, estimate and due date folds to a card
    /// with all three, from the one apply: no follow-up `Set*` edit.
    #[tokio::test]
    async fn add_card_with_priority_estimate_and_due() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let view = wait_for_demo_seed(&t).await;
        let due = Date::parse("2026-11-02");

        t.apply(
            &view,
            BoardAction::AddCard(NewCard {
                col: 1,
                title: "Planned idea".to_string(),
                priority: Priority::High,
                estimate: Some(3),
                due,
                ..NewCard::default()
            }),
        );

        let view = t
            .wait(|v| {
                v.columns[1].cards.iter().any(|c| {
                    c.title == "Planned idea"
                        && c.priority == Priority::High
                        && c.estimate == Some(3)
                        && c.due == due
                })
            })
            .await;
        assert!(due.is_some());
        assert_eq!(card_titles(&view, 1).last().unwrap(), "Planned idea");
    }

    #[tokio::test]
    async fn block_and_unblock_edit_the_dependency_set() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let mut view = wait_for_demo_seed(&t).await;

        // Three fresh cards to wire edges between.
        for title in ["blocked", "dep one", "dep two"] {
            t.apply(
                &view,
                BoardAction::AddCard(NewCard {
                    col: 0,
                    title: title.to_string(),
                    ..NewCard::default()
                }),
            );
            view = t.wait(|v| card_id_by_title(v, title).is_some()).await;
        }
        let blocked = card_id_by_title(&view, "blocked").unwrap();
        let d1 = card_id_by_title(&view, "dep one").unwrap();
        let d2 = card_id_by_title(&view, "dep two").unwrap();

        // Block on two deps: the set accumulates rather than replacing.
        t.apply(
            &view,
            BoardAction::Block {
                card: blocked,
                on: d1,
            },
        );
        let view = t
            .wait(|v| {
                find_card(v, blocked).is_some_and(|c| c.blocked_by.iter().any(|e| e.id == d1))
            })
            .await;
        t.apply(
            &view,
            BoardAction::Block {
                card: blocked,
                on: d2,
            },
        );
        let view = t
            .wait(|v| find_card(v, blocked).is_some_and(|c| c.blocked_by.len() == 2))
            .await;

        let card = find_card(&view, blocked).unwrap();
        assert!(card.is_blocked());
        let ids: Vec<NoteId> = card.blocked_by.iter().map(|e| e.id).collect();
        assert!(ids.contains(&d1) && ids.contains(&d2));
        // The reverse edge resolves on the blocker.
        assert_eq!(
            find_card(&view, d1)
                .unwrap()
                .blocks
                .iter()
                .map(|e| e.id)
                .collect::<Vec<_>>(),
            vec![blocked]
        );

        // Cycle guard: blocking d1 on `blocked` would close a loop, so it's
        // refused and d1 stays free (the set above is unchanged).
        t.apply(
            &view,
            BoardAction::Block {
                card: d1,
                on: blocked,
            },
        );
        let view = t
            .wait(|v| find_card(v, blocked).is_some_and(|c| c.blocked_by.len() == 2))
            .await;
        assert!(find_card(&view, d1).unwrap().blocked_by.is_empty());

        // Unblock one dep: the other survives (the edit rebuilds from the raw set,
        // so removing d1 doesn't drop d2).
        t.apply(
            &view,
            BoardAction::Unblock {
                card: blocked,
                on: d1,
            },
        );
        let view = t
            .wait(|v| find_card(v, blocked).is_some_and(|c| c.blocked_by.len() == 1))
            .await;
        assert_eq!(find_card(&view, blocked).unwrap().blocked_by[0].id, d2);
    }

    #[tokio::test]
    async fn relate_and_unrelate_edit_the_related_set() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let mut view = wait_for_demo_seed(&t).await;

        // Three fresh cards to wire relations between.
        for title in ["hub", "sib one", "sib two"] {
            t.apply(
                &view,
                BoardAction::AddCard(NewCard {
                    col: 0,
                    title: title.to_string(),
                    ..NewCard::default()
                }),
            );
            view = t.wait(|v| card_id_by_title(v, title).is_some()).await;
        }
        let hub = card_id_by_title(&view, "hub").unwrap();
        let s1 = card_id_by_title(&view, "sib one").unwrap();
        let s2 = card_id_by_title(&view, "sib two").unwrap();

        // Relate hub to two siblings; the set accumulates.
        t.apply(
            &view,
            BoardAction::Relate {
                card: hub,
                other: s1,
            },
        );
        let view = t
            .wait(|v| find_card(v, hub).is_some_and(|c| c.related.iter().any(|e| e.id == s1)))
            .await;
        t.apply(
            &view,
            BoardAction::Relate {
                card: hub,
                other: s2,
            },
        );
        let view = t
            .wait(|v| find_card(v, hub).is_some_and(|c| c.related.len() == 2))
            .await;

        // Symmetric: both siblings list hub back, and hub is never "blocked" by a
        // relation (it's context only).
        let hub_card = find_card(&view, hub).unwrap();
        assert!(!hub_card.is_blocked());
        assert_eq!(
            find_card(&view, s1)
                .unwrap()
                .related
                .iter()
                .map(|e| e.id)
                .collect::<Vec<_>>(),
            vec![hub]
        );

        // Relating an existing pair from the reverse endpoint is a no-op — the edge
        // is stored once, so s2 gains no second entry (and the reducer says why it
        // wrote nothing, rather than storing a redundant mirror of the edge).
        assert_eq!(
            t.apply(
                &view,
                BoardAction::Relate {
                    card: s2,
                    other: hub,
                },
            ),
            Some(Declined {
                reason: DeclineReason::AlreadyRelated,
                card: s2,
                other: hub,
            })
        );
        let view = t
            .wait(|v| find_card(v, hub).is_some_and(|c| c.related.len() == 2))
            .await;
        assert_eq!(find_card(&view, s2).unwrap().related.len(), 1);

        // Unrelate from the endpoint that did NOT store the edge (s1): symmetric
        // removal still clears it from both sides, while the hub↔s2 edge survives.
        t.apply(
            &view,
            BoardAction::Unrelate {
                card: s1,
                other: hub,
            },
        );
        let view = t
            .wait(|v| find_card(v, hub).is_some_and(|c| c.related.len() == 1))
            .await;
        assert!(find_card(&view, s1).unwrap().related.is_empty());
        assert_eq!(find_card(&view, hub).unwrap().related[0].id, s2);
    }

    /// Every deliberate skip in the edge/parent family reports *why* it emitted
    /// no events, so a caller can tell an idempotent no-op from a refusal — and
    /// both from an action the reducer simply couldn't resolve, which reports
    /// nothing.
    #[tokio::test]
    async fn declined_edge_edits_report_a_reason() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let mut view = wait_for_demo_seed(&t).await;

        for title in ["first", "second", "third"] {
            t.apply(
                &view,
                BoardAction::AddCard(NewCard {
                    col: 0,
                    title: title.to_string(),
                    ..NewCard::default()
                }),
            );
            view = t.wait(|v| card_id_by_title(v, title).is_some()).await;
        }
        let a = card_id_by_title(&view, "first").unwrap();
        let b = card_id_by_title(&view, "second").unwrap();
        let c = card_id_by_title(&view, "third").unwrap();

        // A live edit reports no reason: it emitted events.
        assert_eq!(t.apply(&view, BoardAction::Block { card: a, on: b }), None);
        let view = t
            .wait(|v| find_card(v, a).is_some_and(|c| c.blocked_by.len() == 1))
            .await;

        // Already-done: the edge is there / isn't there. Idempotent, not refused.
        assert_eq!(
            t.apply(&view, BoardAction::Block { card: a, on: b }),
            Some(Declined {
                reason: DeclineReason::AlreadyBlocked,
                card: a,
                other: b,
            })
        );
        assert_eq!(
            t.apply(&view, BoardAction::Unblock { card: a, on: c }),
            Some(Declined {
                reason: DeclineReason::NotBlocked,
                card: a,
                other: c,
            })
        );
        assert_eq!(
            t.apply(&view, BoardAction::Unrelate { card: a, other: b }),
            Some(Declined {
                reason: DeclineReason::NotRelated,
                card: a,
                other: b,
            })
        );
        assert!(
            t.apply(&view, BoardAction::Unblock { card: a, on: c })
                .is_some_and(|d| d.reason.is_noop())
        );

        // Refused: the edit is well-formed but would break an invariant.
        assert_eq!(
            t.apply(&view, BoardAction::Block { card: b, on: a }),
            Some(Declined {
                reason: DeclineReason::BlockCycle,
                card: b,
                other: a,
            })
        );
        assert_eq!(
            t.apply(
                &view,
                BoardAction::SetParent {
                    card: a,
                    parent: Some(a),
                }
            ),
            Some(Declined {
                reason: DeclineReason::ParentCycle,
                card: a,
                other: a,
            })
        );
        assert_eq!(
            t.apply(&view, BoardAction::Relate { card: a, other: a }),
            Some(Declined {
                reason: DeclineReason::SelfRelation,
                card: a,
                other: a,
            })
        );
        assert!(
            !t.apply(&view, BoardAction::Block { card: b, on: a })
                .is_some_and(|d| d.reason.is_noop())
        );

        // Relating a pair that's already related is a no-op, not a refusal.
        assert_eq!(
            t.apply(&view, BoardAction::Relate { card: a, other: c }),
            None
        );
        let view = t
            .wait(|v| find_card(v, a).is_some_and(|c| c.related.len() == 1))
            .await;
        assert_eq!(
            t.apply(&view, BoardAction::Relate { card: a, other: c }),
            Some(Declined {
                reason: DeclineReason::AlreadyRelated,
                card: a,
                other: c,
            })
        );

        // An action the reducer can't resolve still reports nothing: a missing
        // card is a resolution failure, not a decline.
        assert_eq!(
            t.apply(
                &view,
                BoardAction::AddComment {
                    card: NoteId::new([0u8; 32]),
                    body: "into the void".to_string(),
                    reply_to: None,
                    attachments: Vec::new(),
                }
            ),
            None
        );
    }

    #[tokio::test]
    async fn publisher_receives_a_frame_per_ingested_event() {
        #[derive(Default)]
        struct Collect(Vec<String>);
        impl Publisher for Collect {
            fn publish(&mut self, frame: &str) {
                self.0.push(frame.to_string());
            }
        }

        let t = TestNdb::new();
        seed_demo(&t).await;
        let view = wait_for_demo_seed(&t).await;

        // AddCard ingests two events — the issue and its placement — so the
        // publisher should see exactly two ready-to-send EVENT frames.
        let mut sink = Collect::default();
        super::apply(
            &t.ndb,
            BOARD_ID,
            &view,
            &t.kp.pubkey,
            &Signer::new(&t.secret(), None),
            BoardAction::AddCard(NewCard {
                col: 1,
                title: "Tracked".to_string(),
                ..NewCard::default()
            }),
            &mut sink,
        );

        assert_eq!(sink.0.len(), 2, "issue + placement each publish a frame");
        for frame in &sink.0 {
            assert!(
                frame.starts_with("[\"EVENT\","),
                "frame is a NIP-01 EVENT message: {frame}"
            );
        }
    }

    #[tokio::test]
    async fn move_card_changes_column() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let view = wait_for_demo_seed(&t).await;

        // Move a Backlog card into Done (the last column, which seeds one card).
        let done = view.columns.len() - 1;
        let card = view.columns[0].cards[0].id;
        t.apply(
            &view,
            BoardAction::MoveCard {
                card,
                to_col: done,
                to_row: view.columns[done].cards.len(),
            },
        );

        let view = t.wait(|v| v.columns[done].cards.len() == 2).await;
        assert_eq!(view.columns[0].cards.len(), 2);
        assert!(view.columns[done].cards.iter().any(|c| c.id == card));
    }

    #[tokio::test]
    async fn edit_title_description_and_labels() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let view = wait_for_demo_seed(&t).await;
        // The second Todo card ("Column reordering") is seeded without labels,
        // so the SetLabels union below is exactly the two we add.
        let card = view.columns[1].cards[1].id;

        t.apply(
            &view,
            BoardAction::EditTitle {
                card,
                title: "Renamed".to_string(),
            },
        );
        t.apply(
            &view,
            BoardAction::EditDescription {
                card,
                description: "the details".to_string(),
                attachments: vec![event::sample_attachment(1)],
            },
        );
        t.apply(
            &view,
            BoardAction::SetLabels {
                card,
                labels: vec!["bug".to_string(), "ux".to_string()],
            },
        );

        let view = t
            .wait(|v| {
                v.columns[1].cards.iter().any(|c| {
                    c.id == card
                        && c.title == "Renamed"
                        && c.description == "the details"
                        && c.labels.len() == 2
                })
            })
            .await;
        let edited = view.columns[1].cards.iter().find(|c| c.id == card).unwrap();
        assert_eq!(edited.title, "Renamed");
        assert_eq!(edited.description, "the details");
        assert_eq!(
            edited.description_attachments,
            vec![event::sample_attachment(1)]
        );
        assert_eq!(edited.labels, vec!["bug".to_string(), "ux".to_string()]);
    }

    #[tokio::test]
    async fn add_comment_and_reply_fold_onto_the_card() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let view = wait_for_demo_seed(&t).await;
        let card = view.columns[1].cards[0].id;

        // Top-level comment.
        t.apply(
            &view,
            BoardAction::AddComment {
                card,
                body: "first comment".to_string(),
                reply_to: None,
                attachments: vec![event::sample_attachment(2), event::sample_attachment(3)],
            },
        );
        let view = t
            .wait(|v| {
                v.columns[1]
                    .cards
                    .iter()
                    .any(|c| c.id == card && c.comments.len() == 1)
            })
            .await;
        let parent = view.columns[1]
            .cards
            .iter()
            .find(|c| c.id == card)
            .unwrap()
            .comments[0]
            .id;

        // A reply threaded under that comment.
        t.apply(
            &view,
            BoardAction::AddComment {
                card,
                body: "a reply".to_string(),
                reply_to: Some(parent),
                attachments: Vec::new(),
            },
        );
        let view = t
            .wait(|v| {
                v.columns[1]
                    .cards
                    .iter()
                    .any(|c| c.id == card && c.comments.len() == 2)
            })
            .await;

        let comments = &view.columns[1]
            .cards
            .iter()
            .find(|c| c.id == card)
            .unwrap()
            .comments;
        assert_eq!(comments[0].body, "first comment");
        assert_eq!(comments[0].parent, None);
        assert_eq!(
            comments[0].attachments,
            vec![event::sample_attachment(2), event::sample_attachment(3)]
        );
        assert_eq!(comments[1].body, "a reply");
        assert_eq!(comments[1].parent, Some(parent));
        assert!(comments[1].attachments.is_empty());
    }

    #[tokio::test]
    async fn delete_card_removes_it() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let view = wait_for_demo_seed(&t).await;
        let card = view.columns[0].cards[0].id;

        t.apply(&view, BoardAction::DeleteCard { card });

        let view = t.wait(|v| v.columns[0].cards.len() == 2).await;
        assert!(!view.columns[0].cards.iter().any(|c| c.id == card));
    }

    #[tokio::test]
    async fn archive_then_restore_round_trips_to_origin() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        // Pick a card out of "In Progress" (column 2), not the first column, so a
        // restore that ignored the origin would land it somewhere else.
        let view = t.wait(|v| v.columns[2].cards.len() == 1).await;
        let card = view.columns[2].cards[0].id;

        t.apply(&view, BoardAction::ArchiveCard { card });

        // It leaves the columns and shows up in the archived list, with origin.
        let view = t.wait(|v| !v.archived.is_empty()).await;
        assert!(
            view.columns
                .iter()
                .all(|c| c.cards.iter().all(|c| c.id != card))
        );
        assert_eq!(view.archived.len(), 1);
        assert_eq!(view.archived[0].card.id, card);
        assert_eq!(view.archived[0].from.as_deref(), Some("in-progress"));

        t.apply(&view, BoardAction::RestoreCard { card });

        // Restored back into the exact column it came from, and unarchived.
        let view = t
            .wait(|v| v.archived.is_empty() && v.columns[2].cards.len() == 1)
            .await;
        assert_eq!(view.columns[2].cards[0].id, card);
    }

    #[tokio::test]
    async fn column_ops_round_trip() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let view = t.wait(|v| v.columns.len() == 5).await;

        t.apply(
            &view,
            BoardAction::AddColumn {
                name: "Review".to_string(),
            },
        );
        let view = t.wait(|v| v.columns.len() == 6).await;
        assert_eq!(view.columns[5].name, "Review");

        t.apply(
            &view,
            BoardAction::RenameColumn {
                col: 0,
                name: "Inbox".to_string(),
            },
        );
        let view = t.wait(|v| v.columns[0].name == "Inbox").await;

        t.apply(&view, BoardAction::MoveColumn { from: 0, to: 1 });
        let view = t.wait(|v| v.columns[1].name == "Inbox").await;

        t.apply(&view, BoardAction::RemoveColumn { col: 1 });
        let view = t
            .wait(|v| !v.columns.iter().any(|c| c.name == "Inbox"))
            .await;
        // The removed column's cards aren't lost; they fall back to column 0.
        assert!(view.columns.iter().map(|c| c.cards.len()).sum::<usize>() >= 7);
    }

    #[tokio::test]
    async fn rename_board_changes_title_preserving_columns_and_cards() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let view = t
            .wait(|v| v.columns.iter().map(|c| c.cards.len()).sum::<usize>() == 7)
            .await;
        let cols_before = col_titles(&view);

        t.apply(
            &view,
            BoardAction::RenameBoard {
                title: "Renamed Board".to_string(),
            },
        );

        let view = t.wait(|v| v.title == "Renamed Board").await;
        // Slug (the addressable `d`-tag) is untouched, so refs still resolve.
        assert_eq!(view.id, BOARD_ID);
        // Columns and cards ride along the republished definition unchanged.
        assert_eq!(col_titles(&view), cols_before);
        assert_eq!(view.columns.iter().map(|c| c.cards.len()).sum::<usize>(), 7);
    }

    /// A board's emoji is set, rides along every other board-level edit (a
    /// rename, a column added) instead of being dropped by the republish, and
    /// clears with `None`. Setting the emoji it already has writes nothing.
    #[tokio::test]
    async fn board_emoji_sets_survives_edits_and_clears() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let view = t.wait(|v| crate::render::card_count(v) == 7).await;
        assert_eq!(view.emoji, None);

        t.apply(
            &view,
            BoardAction::SetBoardEmoji {
                emoji: Some("🚀".to_owned()),
            },
        );
        let view = t.wait(|v| v.emoji.is_some()).await;
        assert_eq!(view.emoji.as_deref(), Some("🚀"));

        let mut count = CountPublish::default();
        super::apply(
            &t.ndb,
            BOARD_ID,
            &view,
            &t.kp.pubkey,
            &Signer::new(&t.secret(), None),
            BoardAction::SetBoardEmoji {
                emoji: Some("🚀".to_owned()),
            },
            &mut count,
        );
        assert_eq!(count.0, 0, "setting the same emoji is a no-op");

        t.apply(
            &view,
            BoardAction::RenameBoard {
                title: "Rocket".to_owned(),
            },
        );
        let view = t.wait(|v| v.title == "Rocket").await;
        assert_eq!(view.emoji.as_deref(), Some("🚀"), "a rename keeps it");
        let columns = view.columns.len();
        t.apply(
            &view,
            BoardAction::AddColumn {
                name: "Later".to_owned(),
            },
        );
        let view = t.wait(|v| v.columns.len() == columns + 1).await;
        assert_eq!(view.emoji.as_deref(), Some("🚀"), "a column edit keeps it");

        t.apply(&view, BoardAction::SetBoardEmoji { emoji: None });
        let view = t.wait(|v| v.emoji.is_none()).await;
        assert_eq!(view.title, "Rocket");
        assert_eq!(crate::render::card_count(&view), 7);
    }

    /// Deleting a board tombstones its definition without touching anything
    /// else, a board-level edit while deleted keeps it deleted, and a restore
    /// brings back the board exactly as it was.
    #[tokio::test]
    async fn delete_board_is_a_reversible_tombstone() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let view = t
            .wait(|v| v.columns.iter().map(|c| c.cards.len()).sum::<usize>() == 7)
            .await;
        let cols_before = col_titles(&view);
        assert!(!view.deleted);

        t.apply(&view, BoardAction::DeleteBoard);
        let view = t.wait(|v| v.deleted).await;
        // Still folds: the cards, columns and title ride along the tombstone, so
        // a restore loses nothing.
        assert_eq!(col_titles(&view), cols_before);
        assert_eq!(view.columns.iter().map(|c| c.cards.len()).sum::<usize>(), 7);

        // A rename on the deleted board must not revive it.
        t.apply(
            &view,
            BoardAction::RenameBoard {
                title: "Renamed While Deleted".to_string(),
            },
        );
        let view = t.wait(|v| v.title == "Renamed While Deleted").await;
        assert!(
            view.deleted,
            "a board-level edit carries the tombstone over"
        );

        t.apply(&view, BoardAction::RestoreBoard);
        let view = t.wait(|v| !v.deleted).await;
        assert_eq!(view.title, "Renamed While Deleted");
        assert_eq!(col_titles(&view), cols_before);
        assert_eq!(view.columns.iter().map(|c| c.cards.len()).sum::<usize>(), 7);
    }

    /// Deleting a deleted board (or restoring a live one) writes nothing, so a
    /// repeat doesn't churn the definition.
    #[tokio::test]
    async fn delete_and_restore_are_noops_in_the_state_they_reach() {
        let t = TestNdb::new();
        seed_demo(&t).await;
        let mut view = t.wait(|_| true).await;
        let published = |view: &BoardView, action| {
            let mut count = CountPublish::default();
            super::apply(
                &t.ndb,
                BOARD_ID,
                view,
                &t.kp.pubkey,
                &Signer::new(&t.secret(), None),
                action,
                &mut count,
            );
            count.0
        };
        assert_eq!(published(&view, BoardAction::RestoreBoard), 0);
        view.deleted = true;
        assert_eq!(published(&view, BoardAction::DeleteBoard), 0);
        assert_eq!(published(&view, BoardAction::RestoreBoard), 1);
    }

    #[test]
    fn board_slug_normalizes_titles() {
        let free = |_: &str| false;
        assert_eq!(board_slug("Work", free), "work");
        assert_eq!(board_slug("My Work Board", free), "my-work-board");
        assert_eq!(board_slug("  Spaced  Out  ", free), "spaced-out");
        assert_eq!(board_slug("C++ & Rust!", free), "c-rust");
        assert_eq!(board_slug("2024 Goals", free), "2024-goals");
    }

    #[test]
    fn board_slug_falls_back_when_empty() {
        let free = |_: &str| false;
        assert_eq!(board_slug("", free), "board");
        assert_eq!(board_slug("   ", free), "board");
        assert_eq!(board_slug("!@#$", free), "board");
    }

    #[test]
    fn board_slug_disambiguates_collisions() {
        // "work" and "work-2" are taken; the next free slug is "work-3".
        let taken = |s: &str| matches!(s, "work" | "work-2");
        assert_eq!(board_slug("Work", taken), "work-3");
        // The fallback also disambiguates.
        let taken_board = |s: &str| s == "board";
        assert_eq!(board_slug("", taken_board), "board-2");
    }

    /// Load an arbitrary board (the [`TestNdb`] helpers are pinned to `BOARD_ID`),
    /// awaiting the writer's ingest notifications until `pred` holds.
    async fn poll_board(
        t: &TestNdb,
        board_id: &str,
        pred: impl Fn(&BoardView) -> bool,
    ) -> BoardView {
        let mut stream = ingest_stream(&t.ndb, &t.kp.pubkey);
        loop {
            {
                let txn = Transaction::new(&t.ndb).unwrap();
                if let Some(view) = load_board(&t.ndb, &txn, &t.kp.pubkey, board_id)
                    && pred(&view)
                {
                    return view;
                }
            }
            await_ingest(&mut stream).await;
        }
    }

    /// Seed two boards, add a card to one, and add a card we can relocate.
    async fn two_boards_with_a_card(t: &TestNdb) -> NoteId {
        seed_default_board(&t.ndb, &t.kp.pubkey, &t.secret(), "src", &mut NoPublish);
        seed_default_board(&t.ndb, &t.kp.pubkey, &t.secret(), "dst", &mut NoPublish);
        poll_board(t, "src", |v| v.columns.len() == 5).await;
        poll_board(t, "dst", |v| v.columns.len() == 5).await;

        let src = poll_board(t, "src", |v| v.columns.len() == 5).await;
        super::apply(
            &t.ndb,
            "src",
            &src,
            &t.kp.pubkey,
            &Signer::new(&t.secret(), None),
            BoardAction::AddCard(NewCard {
                col: 0,
                title: "Roamer".to_string(),
                labels: vec!["wandering".to_string()],
                ..NewCard::default()
            }),
            &mut NoPublish,
        );
        poll_board(t, "src", |v| v.columns[0].cards.len() == 1)
            .await
            .columns[0]
            .cards[0]
            .id
    }

    /// A board's sealing for the cross-board helpers below: the `team_root`
    /// [`create_shared_board`] seeds from, plus the channel derived from it that
    /// signing and folding need. Bundled because a board is seeded from the root
    /// and then read through the keys, and the two must be the same channel.
    struct TestChannel {
        root: [u8; 32],
        channel: SnsChannel,
    }

    /// The channel a board named `slug` would derive in production — or, passed a
    /// slug neither board is called, a channel the boards *share* (which is how
    /// the same-channel test gets a case production can't currently produce).
    fn test_channel(slug: &str, secret: &[u8; 32]) -> TestChannel {
        let root = nostrdb_net::sns::derive_board_root(secret, slug);
        TestChannel {
            root,
            channel: SnsChannel {
                keys: nostrdb_net::sns::derive_sns_keys(&root).expect("derive sns keys"),
            },
        }
    }

    /// The [`SnsChannel`] behind an optional [`TestChannel`], for the call sites
    /// that take a channel rather than the seeding root.
    fn chan(sealing: Option<&TestChannel>) -> Option<&SnsChannel> {
        sealing.map(|s| &s.channel)
    }

    /// Seed `board_id` the way production does — [`seed_default_board`] when
    /// plaintext, [`create_shared_board`] (sealed from note #1, self-shared) when
    /// it is sealed.
    fn seed_via(t: &TestNdb, board_id: &str, sealing: Option<&TestChannel>) {
        let Some(sealing) = sealing else {
            seed_default_board(&t.ndb, &t.kp.pubkey, &t.secret(), board_id, &mut NoPublish);
            return;
        };
        assert!(create_shared_board(
            &t.ndb,
            &t.kp.pubkey,
            &t.secret(),
            board_id,
            board_id,
            &sealing.root,
            &mut NoPublish,
        ));
    }

    /// Fold `board_id` the way its own readers do — author-scoped when plaintext,
    /// by coordinate (and seal-trusting) when sealed — until `pred` holds. The
    /// distinction is the whole point of these tests: a cross-board write that
    /// only resolves under the *author* fold is a card the board's readers can't
    /// see.
    async fn poll_board_via(
        t: &TestNdb,
        board_id: &str,
        sealing: Option<&TestChannel>,
        pred: impl Fn(&BoardView) -> bool,
    ) -> BoardView {
        let addr = board_address(&t.kp.pubkey, board_id);
        let mut stream = ingest_stream(&t.ndb, &t.kp.pubkey);
        loop {
            {
                let txn = Transaction::new(&t.ndb).unwrap();
                let view = match sealing {
                    None => event::load_board(&t.ndb, &txn, &t.kp.pubkey, board_id),
                    Some(s) => event::load_shared_board(
                        &t.ndb,
                        &txn,
                        &addr,
                        std::slice::from_ref(&s.channel.keys.team_keypair.pubkey),
                    ),
                };
                if let Some(view) = view
                    && pred(&view)
                {
                    return view;
                }
            }
            await_ingest(&mut stream).await;
        }
    }

    /// Counts the events a write produced. A refusal has to be *all*-or-nothing,
    /// and ingest is async — re-folding a board right after the attempt races the
    /// writes it was supposed not to make. The publisher is called synchronously
    /// as each event is ingested, so counting frames is the race-free way to
    /// assert nothing was written.
    #[derive(Default)]
    struct CountPublish(usize);

    impl Publisher for CountPublish {
        fn publish(&mut self, _event_frame: &str) {
            self.0 += 1;
        }
    }

    /// What a cross-board move attempt left behind: its result, how many events
    /// it wrote, and each board as *its own readers* fold it. All of it matters —
    /// the bug this guards against took the card off the source and never landed
    /// it on the target, so asserting the refusal alone would miss a half-applied
    /// move.
    struct CrossBoardOutcome {
        result: Result<NoteId, CrossBoardError>,
        published: usize,
        source_cards: usize,
        target_cards: usize,
    }

    /// Seed `src` and `dst` with the given sealing, put one card in `src`'s first
    /// column, then try to move it to `dst`.
    async fn try_cross_board_move(
        t: &TestNdb,
        src_channel: Option<&TestChannel>,
        dst_channel: Option<&TestChannel>,
    ) -> CrossBoardOutcome {
        seed_via(t, "src", src_channel);
        seed_via(t, "dst", dst_channel);
        let src = poll_board_via(t, "src", src_channel, |v| v.columns.len() == 5).await;
        poll_board_via(t, "dst", dst_channel, |v| v.columns.len() == 5).await;

        super::apply(
            &t.ndb,
            "src",
            &src,
            &t.kp.pubkey,
            &Signer::new(&t.secret(), chan(src_channel)),
            BoardAction::AddCard(NewCard {
                col: 0,
                title: "Roamer".to_string(),
                ..NewCard::default()
            }),
            &mut NoPublish,
        );

        let src = poll_board_via(t, "src", src_channel, |v| v.columns[0].cards.len() == 1).await;
        let dst = poll_board_via(t, "dst", dst_channel, |v| v.columns.len() == 5).await;
        let card = src.columns[0].cards[0].id;
        let mut sink = CountPublish::default();
        let result = move_card_between_boards(
            &t.ndb,
            BoardRef {
                id: "src",
                view: &src,
                channel: chan(src_channel),
            },
            BoardRef {
                id: "dst",
                view: &dst,
                channel: chan(dst_channel),
            },
            &t.secret(),
            card,
            &mut sink,
        );

        // Re-fold both boards. Read against `published`: with nothing written
        // there is no ingest in flight, so these are the states the boards were
        // already in.
        let src = poll_board_via(t, "src", src_channel, |_| true).await;
        let dst = poll_board_via(t, "dst", dst_channel, |_| true).await;
        CrossBoardOutcome {
            result,
            published: sink.0,
            source_cards: src.columns.iter().map(|c| c.cards.len()).sum(),
            target_cards: dst.columns.iter().map(|c| c.cards.len()).sum(),
        }
    }

    /// The bug that ate 21 cards (headway:headway/series-high-praise): boards are
    /// sealed per-board, so a move across them wrote the target placement under
    /// the *source* board's key. The target's fold refuses to trust it, the
    /// source's tombstone is trusted, and the card is gone from both. Refuse the
    /// whole move instead.
    #[tokio::test]
    async fn move_between_differently_sealed_boards_is_refused() {
        let t = TestNdb::new();
        let src = test_channel("src", &t.secret());
        let dst = test_channel("dst", &t.secret());
        let out = try_cross_board_move(&t, Some(&src), Some(&dst)).await;

        assert_eq!(
            out.result,
            Err(CrossBoardError::UnreadableOnTarget {
                source: "src".to_string(),
                target: "dst".to_string(),
            })
        );
        // Neither half ran — not the placement, and not the destructive tombstone
        // — so the card is still sitting on the source board.
        assert_eq!(out.published, 0);
        assert_eq!(out.source_cards, 1);
        assert_eq!(out.target_cards, 0);
    }

    /// Same channel, still refused — which is the part that isn't about keys. A
    /// sealed board gathers its cards by the issue's `a` tag
    /// ([`event::board_scoped_filters`]), so an issue created on another board is
    /// invisible to it however it was sealed. Pinning this keeps the guard from
    /// being "weakened" to a key comparison, which would re-open the bug.
    #[tokio::test]
    async fn move_between_boards_on_one_channel_is_still_refused() {
        let t = TestNdb::new();
        let shared = test_channel("shared", &t.secret());
        let out = try_cross_board_move(&t, Some(&shared), Some(&shared)).await;

        assert!(matches!(
            out.result,
            Err(CrossBoardError::UnreadableOnTarget { .. })
        ));
        assert_eq!(out.published, 0);
        assert_eq!(out.source_cards, 1);
        assert_eq!(out.target_cards, 0);
    }

    /// Sealed source, plaintext target: refused too. The card's issue is a rumor
    /// that only exists on a device holding the source board's key, so it would
    /// resolve on the writer's own machine and nowhere else — the worst kind of
    /// broken, because the writer sees it work.
    #[tokio::test]
    async fn move_from_a_sealed_board_to_a_plaintext_one_is_refused() {
        let t = TestNdb::new();
        let src = test_channel("src", &t.secret());
        let out = try_cross_board_move(&t, Some(&src), None).await;

        assert!(matches!(
            out.result,
            Err(CrossBoardError::UnreadableOnTarget { .. })
        ));
        assert_eq!(out.published, 0);
        assert_eq!(out.source_cards, 1);
        assert_eq!(out.target_cards, 0);
    }

    /// Plaintext source, sealed target: refused. The target trusts only rumors
    /// sealed under its own key, so a plaintext issue is invisible to it.
    #[tokio::test]
    async fn move_from_a_plaintext_board_to_a_sealed_one_is_refused() {
        let t = TestNdb::new();
        let dst = test_channel("dst", &t.secret());
        let out = try_cross_board_move(&t, None, Some(&dst)).await;

        assert!(matches!(
            out.result,
            Err(CrossBoardError::UnreadableOnTarget { .. })
        ));
        assert_eq!(out.published, 0);
        assert_eq!(out.source_cards, 1);
        assert_eq!(out.target_cards, 0);
    }

    /// `link_card` shares the guard, and matters more than it looks: a link is
    /// the *non*-destructive half, so without the guard it would quietly write a
    /// placement the target can never resolve — a "linked" card that shows up
    /// nowhere.
    #[tokio::test]
    async fn link_onto_a_differently_sealed_board_is_refused() {
        let t = TestNdb::new();
        let src_ch = test_channel("src", &t.secret());
        let dst_ch = test_channel("dst", &t.secret());
        seed_via(&t, "src", Some(&src_ch));
        seed_via(&t, "dst", Some(&dst_ch));
        let src = poll_board_via(&t, "src", Some(&src_ch), |v| v.columns.len() == 5).await;
        poll_board_via(&t, "dst", Some(&dst_ch), |v| v.columns.len() == 5).await;

        super::apply(
            &t.ndb,
            "src",
            &src,
            &t.kp.pubkey,
            &Signer::new(&t.secret(), Some(&src_ch.channel)),
            BoardAction::AddCard(NewCard {
                col: 0,
                title: "Stayer".to_string(),
                ..NewCard::default()
            }),
            &mut NoPublish,
        );

        let src = poll_board_via(&t, "src", Some(&src_ch), |v| v.columns[0].cards.len() == 1).await;
        let dst = poll_board_via(&t, "dst", Some(&dst_ch), |v| v.columns.len() == 5).await;
        let card = src.columns[0].cards[0].id;
        let mut sink = CountPublish::default();
        let result = link_card(
            &t.ndb,
            BoardRef {
                id: "src",
                view: &src,
                channel: Some(&src_ch.channel),
            },
            BoardRef {
                id: "dst",
                view: &dst,
                channel: Some(&dst_ch.channel),
            },
            &t.secret(),
            card,
            &mut sink,
        );

        assert!(matches!(
            result,
            Err(CrossBoardError::UnreadableOnTarget { .. })
        ));
        assert_eq!(sink.0, 0);
        let dst = poll_board_via(&t, "dst", Some(&dst_ch), |_| true).await;
        assert_eq!(dst.columns.iter().map(|c| c.cards.len()).sum::<usize>(), 0);
    }

    /// The guard is "can the target read this card", not "is the target sealed":
    /// a sealed board can still take a placement for a card *it* owns, which is
    /// what a re-rank (and, one schema change from now, a move back home) needs.
    #[tokio::test]
    async fn a_sealed_board_still_accepts_a_placement_for_its_own_card() {
        let t = TestNdb::new();
        let ch = test_channel("src", &t.secret());
        seed_via(&t, "src", Some(&ch));
        let view = poll_board_via(&t, "src", Some(&ch), |v| v.columns.len() == 5).await;

        super::apply(
            &t.ndb,
            "src",
            &view,
            &t.kp.pubkey,
            &Signer::new(&t.secret(), Some(&ch.channel)),
            BoardAction::AddCard(NewCard {
                col: 0,
                title: "Homebody".to_string(),
                ..NewCard::default()
            }),
            &mut NoPublish,
        );

        let view = poll_board_via(&t, "src", Some(&ch), |v| v.columns[0].cards.len() == 1).await;
        let card = view.columns[0].cards[0].id;
        let board = BoardRef {
            id: "src",
            view: &view,
            channel: Some(&ch.channel),
        };
        assert!(link_card(&t.ndb, board, board, &t.secret(), card, &mut NoPublish).is_ok());
    }

    /// Review records written through [`apply`] on a *sealed* board are sealed
    /// like every other edit and fold back through `fold_shared_board`'s phase-B
    /// card fan-out — the review kind has to be in `card_meta_filter` or they'd
    /// never be reached. Two records back to back also stay in causal order:
    /// `AddReview` stamps past the card's newest record, so the second one is
    /// the head even inside one wall-clock second.
    #[tokio::test]
    async fn add_review_on_a_sealed_board_folds_back_newest_first() {
        let t = TestNdb::new();
        let ch = test_channel("src", &t.secret());
        seed_via(&t, "src", Some(&ch));
        let view = poll_board_via(&t, "src", Some(&ch), |v| v.columns.len() == 5).await;
        let secret = t.secret();
        let signer = Signer::new(&secret, Some(&ch.channel));

        super::apply(
            &t.ndb,
            "src",
            &view,
            &t.kp.pubkey,
            &signer,
            BoardAction::AddCard(NewCard {
                col: 0,
                title: "Reviewed".to_string(),
                ..NewCard::default()
            }),
            &mut NoPublish,
        );
        let view = poll_board_via(&t, "src", Some(&ch), |v| v.columns[0].cards.len() == 1).await;
        let card = view.columns[0].cards[0].id;

        for (commit, host) in [("aaaa", "jex0"), ("bbbb", "quiver")] {
            let view = poll_board_via(&t, "src", Some(&ch), |_| true).await;
            super::apply(
                &t.ndb,
                "src",
                &view,
                &t.kp.pubkey,
                &signer,
                BoardAction::AddReview {
                    card,
                    review: ReviewFields {
                        commit: Some(commit.to_string()),
                        host: Some(host.to_string()),
                        ..Default::default()
                    },
                    sources: Vec::new(),
                },
                &mut NoPublish,
            );
            poll_board_via(&t, "src", Some(&ch), |v| {
                v.card(card).is_some_and(|c| {
                    c.reviews
                        .iter()
                        .any(|r| r.fields.host.as_deref() == Some(host))
                })
            })
            .await;
        }

        let view = poll_board_via(&t, "src", Some(&ch), |_| true).await;
        let reviews = &view.card(card).unwrap().reviews;
        let commits: Vec<_> = reviews.iter().map(|r| r.fields.commit.as_deref()).collect();
        assert_eq!(commits, vec![Some("bbbb"), Some("aaaa")]);
    }

    /// Review sources written through [`apply`] on a *sealed* board go out as
    /// SNS envelopes — the Markdown never reaches the publisher in the clear —
    /// and fold back onto their record through phase B's card fan-out, one at
    /// [`event::MAX_REVIEW_SOURCE_BYTES`] included. A re-recorded name in the
    /// same second still supersedes the older copy.
    #[tokio::test]
    async fn add_review_sources_on_a_sealed_board_are_sealed_and_fold_back() {
        #[derive(Default)]
        struct Collect(Vec<String>);
        impl Publisher for Collect {
            fn publish(&mut self, frame: &str) {
                self.0.push(frame.to_string());
            }
        }

        let t = TestNdb::new();
        let ch = test_channel("src", &t.secret());
        seed_via(&t, "src", Some(&ch));
        let view = poll_board_via(&t, "src", Some(&ch), |v| v.columns.len() == 5).await;
        let secret = t.secret();
        let signer = Signer::new(&secret, Some(&ch.channel));
        let apply = |view: &BoardView, action, sink: &mut Collect| {
            super::apply(&t.ndb, "src", view, &t.kp.pubkey, &signer, action, sink)
        };
        let mut sink = Collect::default();

        apply(
            &view,
            BoardAction::AddCard(NewCard {
                col: 0,
                title: "Explained".to_string(),
                ..NewCard::default()
            }),
            &mut sink,
        );
        let view = poll_board_via(&t, "src", Some(&ch), |v| v.columns[0].cards.len() == 1).await;
        let card = view.columns[0].cards[0].id;
        apply(
            &view,
            BoardAction::AddReview {
                card,
                review: ReviewFields {
                    commit: Some("aaaa".to_string()),
                    ..Default::default()
                },
                sources: Vec::new(),
            },
            &mut sink,
        );
        let view = poll_board_via(&t, "src", Some(&ch), |v| {
            v.card(card).is_some_and(|c| !c.reviews.is_empty())
        })
        .await;
        let record = view.card(card).unwrap().reviews[0].id;

        let source = |role, name: &str, text: &str| ReviewSource {
            role,
            name: name.to_string(),
            text: text.to_string(),
        };
        sink.0.clear();
        apply(
            &view,
            BoardAction::AddReviewSources {
                card,
                record,
                sources: vec![
                    source(event::ReviewSourceRole::Explainer, "c.md", "secret-one"),
                    source(event::ReviewSourceRole::Code, "c.code.md", "secret-walk"),
                    // At the cap, so it must still fit through both seal layers.
                    source(
                        event::ReviewSourceRole::Code,
                        "full.md",
                        &"x".repeat(event::MAX_REVIEW_SOURCE_BYTES - 2),
                    ),
                ],
            },
            &mut sink,
        );
        assert_eq!(sink.0.len(), 3, "one event per source");
        for frame in &sink.0 {
            assert!(!frame.contains("secret-"), "source text leaked: {frame}");
            assert!(
                frame.contains("\"kind\":1081"),
                "not an SNS envelope: {frame}"
            );
        }

        let view = poll_board_via(&t, "src", Some(&ch), |v| {
            v.card(card)
                .is_some_and(|c| c.reviews.first().is_some_and(|r| r.sources.len() == 3))
        })
        .await;
        apply(
            &view,
            BoardAction::AddReviewSources {
                card,
                record,
                sources: vec![source(
                    event::ReviewSourceRole::Explainer,
                    "c.md",
                    "secret-two",
                )],
            },
            &mut sink,
        );
        let view = poll_board_via(&t, "src", Some(&ch), |v| {
            v.card(card).is_some_and(|c| {
                c.reviews[0]
                    .source(event::ReviewSourceRole::Explainer)
                    .is_some_and(|s| s.text == "secret-two")
            })
        })
        .await;
        let review = &view.card(card).unwrap().reviews[0];
        let names: Vec<&str> = review.sources.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["c.code.md", "c.md", "full.md"]);
    }

    /// One source over the cap refuses the whole batch: nothing is written,
    /// not even the files that fit.
    #[tokio::test]
    async fn add_review_sources_writes_nothing_when_one_is_over_the_cap() {
        let t = TestNdb::new();
        seed_via(&t, "src", None);
        let view = poll_board_via(&t, "src", None, |v| v.columns.len() == 5).await;
        let secret = t.secret();
        let signer = Signer::new(&secret, None);
        let mut sink = CountPublish::default();
        let apply = |view: &BoardView, action, sink: &mut CountPublish| {
            super::apply(&t.ndb, "src", view, &t.kp.pubkey, &signer, action, sink)
        };

        apply(
            &view,
            BoardAction::AddCard(NewCard {
                col: 0,
                title: "Too big".to_string(),
                ..NewCard::default()
            }),
            &mut sink,
        );
        let view = poll_board_via(&t, "src", None, |v| v.columns[0].cards.len() == 1).await;
        let card = view.columns[0].cards[0].id;
        apply(
            &view,
            BoardAction::AddReview {
                card,
                review: ReviewFields::default(),
                sources: Vec::new(),
            },
            &mut sink,
        );
        let view = poll_board_via(&t, "src", None, |v| {
            v.card(card).is_some_and(|c| !c.reviews.is_empty())
        })
        .await;
        let record = view.card(card).unwrap().reviews[0].id;

        let before = sink.0;
        let source = |name: &str, text: String| ReviewSource {
            role: event::ReviewSourceRole::Explainer,
            name: name.to_string(),
            text,
        };
        apply(
            &view,
            BoardAction::AddReviewSources {
                card,
                record,
                sources: vec![
                    source("small.md", "fits".to_string()),
                    source("big.md", "x".repeat(event::MAX_REVIEW_SOURCE_BYTES)),
                ],
            },
            &mut sink,
        );
        assert_eq!(sink.0, before, "nothing published");
    }

    /// `AddReview` with sources writes the record and its files in one apply,
    /// the files folding onto the record it just signed. A source over the cap
    /// refuses the whole action: no record, no files.
    #[tokio::test]
    async fn add_review_with_sources_stores_them_on_the_new_record() {
        let t = TestNdb::new();
        seed_via(&t, "src", None);
        let view = poll_board_via(&t, "src", None, |v| v.columns.len() == 5).await;
        let secret = t.secret();
        let signer = Signer::new(&secret, None);
        let mut sink = CountPublish::default();
        let apply = |view: &BoardView, action, sink: &mut CountPublish| {
            super::apply(&t.ndb, "src", view, &t.kp.pubkey, &signer, action, sink)
        };
        let source = |role, name: &str, text: String| ReviewSource {
            role,
            name: name.to_string(),
            text,
        };

        apply(
            &view,
            BoardAction::AddCard(NewCard {
                col: 0,
                title: "Explained".to_string(),
                ..NewCard::default()
            }),
            &mut sink,
        );
        let view = poll_board_via(&t, "src", None, |v| v.columns[0].cards.len() == 1).await;
        let card = view.columns[0].cards[0].id;

        let before = sink.0;
        apply(
            &view,
            BoardAction::AddReview {
                card,
                review: ReviewFields::default(),
                sources: vec![
                    source(event::ReviewSourceRole::Explainer, "ok.md", "fits".into()),
                    source(
                        event::ReviewSourceRole::Code,
                        "big.code.md",
                        "x".repeat(event::MAX_REVIEW_SOURCE_BYTES),
                    ),
                ],
            },
            &mut sink,
        );
        assert_eq!(sink.0, before, "a bad source writes no record either");

        apply(
            &view,
            BoardAction::AddReview {
                card,
                review: ReviewFields {
                    commit: Some("aaaa".to_string()),
                    ..Default::default()
                },
                sources: vec![
                    source(event::ReviewSourceRole::Explainer, "a.md", "# A".into()),
                    source(event::ReviewSourceRole::Code, "a.code.md", "walk".into()),
                ],
            },
            &mut sink,
        );
        assert_eq!(sink.0, before + 3, "the record and both files");
        let view = poll_board_via(&t, "src", None, |v| {
            v.card(card)
                .is_some_and(|c| c.reviews.first().is_some_and(|r| r.sources.len() == 2))
        })
        .await;
        let record = &view.card(card).unwrap().reviews[0];
        assert_eq!(record.fields.commit.as_deref(), Some("aaaa"));
        let explainer = record.source(event::ReviewSourceRole::Explainer).unwrap();
        assert_eq!(
            (explainer.name.as_str(), explainer.text.as_str()),
            ("a.md", "# A")
        );
        let code = record.source(event::ReviewSourceRole::Code).unwrap();
        assert_eq!(
            (code.name.as_str(), code.text.as_str()),
            ("a.code.md", "walk")
        );
    }

    /// Inline review comments written through [`apply`] on a *sealed* board
    /// fold back through `fold_shared_board`'s phase C: they root on the review
    /// record, which the card ids can't reach. A batch lands on the record in
    /// the order it was sent, not on the card's own comments.
    #[tokio::test]
    async fn add_review_comments_on_a_sealed_board_fold_onto_the_record() {
        let t = TestNdb::new();
        let ch = test_channel("src", &t.secret());
        seed_via(&t, "src", Some(&ch));
        let view = poll_board_via(&t, "src", Some(&ch), |v| v.columns.len() == 5).await;
        let secret = t.secret();
        let signer = Signer::new(&secret, Some(&ch.channel));
        let apply = |view: &BoardView, action| {
            super::apply(
                &t.ndb,
                "src",
                view,
                &t.kp.pubkey,
                &signer,
                action,
                &mut NoPublish,
            )
        };

        apply(
            &view,
            BoardAction::AddCard(NewCard {
                col: 0,
                title: "Reviewed".to_string(),
                ..NewCard::default()
            }),
        );
        let view = poll_board_via(&t, "src", Some(&ch), |v| v.columns[0].cards.len() == 1).await;
        let card = view.columns[0].cards[0].id;
        apply(
            &view,
            BoardAction::AddReview {
                card,
                review: ReviewFields {
                    commit: Some("aaaa".to_string()),
                    ..Default::default()
                },
                sources: Vec::new(),
            },
        );
        let view = poll_board_via(&t, "src", Some(&ch), |v| {
            v.card(card).is_some_and(|c| !c.reviews.is_empty())
        })
        .await;
        let record = view.card(card).unwrap().reviews[0].id;

        let comment = |path: &str, body: &str| NewReviewComment {
            location: Some(event::ReviewLocation {
                path: path.to_string(),
                commit: "aaaa".to_string(),
                start: 1,
                end: 2,
                side: event::LineSide::New,
            }),
            body: body.to_string(),
            reply_to: None,
        };
        apply(
            &view,
            BoardAction::AddReviewComments {
                card,
                record,
                comments: vec![comment("b.rs", "one"), comment("a.rs", "two")],
            },
        );
        let view = poll_board_via(&t, "src", Some(&ch), |v| {
            v.card(card)
                .is_some_and(|c| c.reviews.first().is_some_and(|r| r.comments.len() == 2))
        })
        .await;
        let card = view.card(card).unwrap();
        let got: Vec<(&str, &str)> = card.reviews[0]
            .comments
            .iter()
            .map(|c| (c.location.as_ref().unwrap().path.as_str(), c.body.as_str()))
            .collect();
        assert_eq!(got, vec![("b.rs", "one"), ("a.rs", "two")]);
        assert!(
            card.comments.is_empty(),
            "review comments stay off the card"
        );

        // A reply threads under its comment on the same record; one naming a
        // comment the record doesn't hold writes nothing.
        let first = card.reviews[0].comments[0].id;
        let reply = |to: NoteId| NewReviewComment {
            location: None,
            body: "done".to_string(),
            reply_to: Some(to),
        };
        let stray = BoardAction::AddReviewComments {
            card: card.id,
            record,
            comments: vec![reply(NoteId::new([7; 32]))],
        };
        let mut sent = CountPublish(0);
        super::apply(
            &t.ndb,
            "src",
            &view,
            &t.kp.pubkey,
            &signer,
            stray,
            &mut sent,
        );
        assert_eq!(sent.0, 0, "a stray reply writes nothing");
        apply(
            &view,
            BoardAction::AddReviewComments {
                card: card.id,
                record,
                comments: vec![reply(first)],
            },
        );
        let view = poll_board_via(&t, "src", Some(&ch), |v| {
            v.card(card.id)
                .is_some_and(|c| c.reviews.first().is_some_and(|r| r.comments.len() == 3))
        })
        .await;
        let r = &view.card(card.id).unwrap().reviews[0];
        assert_eq!(r.comments[2].parent, Some(first));
        assert_eq!(r.comments[2].location, None);
    }

    /// [`apply_outcome`] reports the id an `AddCard` minted, on a *sealed* board
    /// where the card only reaches the fold once nostrdb has unwrapped its
    /// envelope — so the caller doesn't have to re-fold (and race the unwrap)
    /// to learn it. Every other action reports no `created`.
    #[tokio::test]
    async fn apply_outcome_reports_the_added_card_on_a_sealed_board() {
        let t = TestNdb::new();
        let ch = test_channel("src", &t.secret());
        seed_via(&t, "src", Some(&ch));
        let view = poll_board_via(&t, "src", Some(&ch), |v| v.columns.len() == 5).await;
        let secret = t.secret();
        let signer = Signer::new(&secret, Some(&ch.channel));

        let outcome = apply_outcome(
            &t.ndb,
            "src",
            &view,
            &t.kp.pubkey,
            &signer,
            BoardAction::AddCard(NewCard {
                col: 0,
                title: "Minted".to_string(),
                ..NewCard::default()
            }),
            &mut NoPublish,
        );
        assert_eq!(outcome.declined, None);
        let created = outcome.created.expect("AddCard reports its id");

        let view = poll_board_via(&t, "src", Some(&ch), |v| v.columns[0].cards.len() == 1).await;
        assert_eq!(view.columns[0].cards[0].id, created);

        let outcome = apply_outcome(
            &t.ndb,
            "src",
            &view,
            &t.kp.pubkey,
            &signer,
            BoardAction::EditTitle {
                card: created,
                title: "Renamed".to_string(),
            },
            &mut NoPublish,
        );
        assert_eq!(outcome.created, None);
    }

    /// [`ingest_signed`] tells the publisher every note it wrote, by the
    /// id nostrdb unwraps a sealed board's envelope into: one per frame it
    /// publishes, and each one reads back by id once ingested, which is what
    /// `nd` waits on before it answers an edit.
    #[tokio::test]
    async fn the_publisher_hears_each_written_rumor_id_on_a_sealed_board() {
        struct Written {
            ids: Vec<NoteId>,
            frames: usize,
        }
        impl Publisher for Written {
            fn publish(&mut self, _event_frame: &str) {
                self.frames += 1;
            }
            fn ingested(&mut self, id: &NoteId) {
                self.ids.push(*id);
            }
        }

        let t = TestNdb::new();
        let ch = test_channel("src", &t.secret());
        seed_via(&t, "src", Some(&ch));
        let view = poll_board_via(&t, "src", Some(&ch), |v| v.columns.len() == 5).await;
        let secret = t.secret();
        let signer = Signer::new(&secret, Some(&ch.channel));

        let mut written = Written {
            ids: Vec::new(),
            frames: 0,
        };
        let outcome = apply_outcome(
            &t.ndb,
            "src",
            &view,
            &t.kp.pubkey,
            &signer,
            BoardAction::AddCard(NewCard {
                col: 0,
                title: "Minted".to_string(),
                labels: vec!["bug".to_string()],
                ..NewCard::default()
            }),
            &mut written,
        );
        let created = outcome.created.expect("AddCard reports its id");
        assert_eq!(written.ids.len(), written.frames, "one id per write");
        assert_eq!(written.ids[0], created, "the issue's rumor id comes first");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !written.ids.iter().all(|id| {
            let txn = Transaction::new(&t.ndb).unwrap();
            t.ndb.get_note_by_id(&txn, id.bytes()).is_ok()
        }) {
            assert!(
                std::time::Instant::now() < deadline,
                "a written id never read back"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn link_card_places_on_both_boards() {
        let t = TestNdb::new();
        let card = two_boards_with_a_card(&t).await;

        let src = poll_board(&t, "src", |v| v.columns[0].cards.len() == 1).await;
        let dst = poll_board(&t, "dst", |v| v.columns.len() == 5).await;
        link_card(
            &t.ndb,
            BoardRef {
                id: "src",
                view: &src,
                channel: None,
            },
            BoardRef {
                id: "dst",
                view: &dst,
                channel: None,
            },
            &t.secret(),
            card,
            &mut NoPublish,
        )
        .expect("two plaintext boards, so the target can read the card");

        // Same card on both boards, with its labels intact (it's shared, not copied).
        let src = poll_board(&t, "src", |v| v.columns[0].cards.len() == 1).await;
        let dst = poll_board(&t, "dst", |v| v.columns[0].cards.len() == 1).await;
        assert_eq!(src.columns[0].cards[0].id, card);
        assert_eq!(dst.columns[0].cards[0].id, card);
        assert_eq!(
            dst.columns[0].cards[0].labels,
            vec!["wandering".to_string()]
        );
    }

    #[tokio::test]
    async fn move_card_between_boards_relocates_it() {
        let t = TestNdb::new();
        let card = two_boards_with_a_card(&t).await;

        let src = poll_board(&t, "src", |v| v.columns[0].cards.len() == 1).await;
        let dst = poll_board(&t, "dst", |v| v.columns.len() == 5).await;
        move_card_between_boards(
            &t.ndb,
            BoardRef {
                id: "src",
                view: &src,
                channel: None,
            },
            BoardRef {
                id: "dst",
                view: &dst,
                channel: None,
            },
            &t.secret(),
            card,
            &mut NoPublish,
        )
        .expect("two plaintext boards, so the target can read the card");

        // Leaves src, lands on dst — same id, same overlays.
        let dst = poll_board(&t, "dst", |v| v.columns[0].cards.len() == 1).await;
        poll_board(&t, "src", |v| v.columns[0].cards.is_empty()).await;
        assert_eq!(dst.columns[0].cards[0].id, card);
        assert_eq!(dst.columns[0].cards[0].title, "Roamer");
    }

    #[tokio::test]
    async fn move_card_preserves_column_when_target_has_it() {
        let t = TestNdb::new();
        let card = two_boards_with_a_card(&t).await;

        // Push the card into In Progress on src (both default boards share this column).
        let src = poll_board(&t, "src", |v| v.columns[0].cards.len() == 1).await;
        super::apply(
            &t.ndb,
            "src",
            &src,
            &t.kp.pubkey,
            &Signer::new(&t.secret(), None),
            BoardAction::MoveCard {
                card,
                to_col: 2, // in-progress
                to_row: 0,
            },
            &mut NoPublish,
        );

        let src = poll_board(&t, "src", |v| v.columns[2].cards.len() == 1).await;
        let dst = poll_board(&t, "dst", |v| v.columns.len() == 5).await;
        move_card_between_boards(
            &t.ndb,
            BoardRef {
                id: "src",
                view: &src,
                channel: None,
            },
            BoardRef {
                id: "dst",
                view: &dst,
                channel: None,
            },
            &t.secret(),
            card,
            &mut NoPublish,
        )
        .expect("two plaintext boards, so the target can read the card");

        // Lands in the same-id column (In Progress), not the first column.
        let dst = poll_board(&t, "dst", |v| v.columns[2].cards.len() == 1).await;
        assert_eq!(dst.columns[2].cards[0].id, card);
        assert!(dst.columns[0].cards.is_empty());
    }

    #[tokio::test]
    async fn move_card_falls_back_to_first_column_when_target_lacks_it() {
        let t = TestNdb::new();
        seed_default_board(&t.ndb, &t.kp.pubkey, &t.secret(), "src", &mut NoPublish);
        // A target board whose columns don't include "in-progress".
        ingest(
            &t.ndb,
            build_board(
                "dst",
                "Slim",
                "",
                &[
                    ColumnDef::new("inbox", "Inbox"),
                    ColumnDef::new("done", "Done"),
                ],
            ),
            &t.secret(),
            &mut NoPublish,
        );
        poll_board(&t, "src", |v| v.columns.len() == 5).await;
        poll_board(&t, "dst", |v| v.columns.len() == 2).await;

        // Add a card and move it into In Progress on src.
        let src = poll_board(&t, "src", |v| v.columns.len() == 5).await;
        super::apply(
            &t.ndb,
            "src",
            &src,
            &t.kp.pubkey,
            &Signer::new(&t.secret(), None),
            BoardAction::AddCard(NewCard {
                col: 2, // in-progress
                title: "Homeless".to_string(),
                ..NewCard::default()
            }),
            &mut NoPublish,
        );

        let src = poll_board(&t, "src", |v| v.columns[2].cards.len() == 1).await;
        let card = src.columns[2].cards[0].id;
        let dst = poll_board(&t, "dst", |v| v.columns.len() == 2).await;
        move_card_between_boards(
            &t.ndb,
            BoardRef {
                id: "src",
                view: &src,
                channel: None,
            },
            BoardRef {
                id: "dst",
                view: &dst,
                channel: None,
            },
            &t.secret(),
            card,
            &mut NoPublish,
        )
        .expect("two plaintext boards, so the target can read the card");

        // No "in-progress" on dst, so it falls back to the first column (Inbox).
        let dst = poll_board(&t, "dst", |v| v.columns[0].cards.len() == 1).await;
        assert_eq!(dst.columns[0].id, "inbox");
        assert_eq!(dst.columns[0].cards[0].id, card);
    }

    /// The app re-folds a shared board only when its kind-1081 subscription
    /// reports a new envelope (`BoardCache::poll_shared`), so that notification is
    /// load-bearing: if a locally-authored seal never fires it, the edit is stored
    /// and folded correctly yet the open board keeps drawing its memoized view —
    /// you add a card in the UI and nothing happens.
    #[tokio::test]
    async fn a_local_seal_notifies_the_envelope_subscription() {
        let t = TestNdb::new();
        let mut root = [0u8; 32];
        root[0] = 0x11;
        root[31] = 0x77;
        assert!(t.ndb.add_team_root(&root));
        let keys = nostrdb_net::sns::derive_sns_keys(&root).expect("keys");
        let team_pubkey = keys.team_keypair.pubkey;
        let channel = SnsChannel { keys };

        // Exactly the subscription the app's `poll_shared` opens per channel.
        let sub = t
            .ndb
            .subscribe(&[crate::teams::envelope_filter(std::slice::from_ref(
                &team_pubkey,
            ))])
            .expect("envelope subscription");

        ingest_signed(
            &t.ndb,
            build_board(BOARD_ID, "Headway", "", &default_columns()),
            &Signer::shared(&t.secret(), &channel),
            &mut NoPublish,
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if !t.ndb.poll_for_notes(sub, 64).is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "a locally-ingested envelope never notified the 1081 subscription, \
                 so the open board would never re-fold"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// An edit applied with a [`Signer::shared`] channel is sealed into a kind-1081
    /// SNS envelope before it is ingested and published: nostrdb auto-unwraps it
    /// (the team_root is registered), so the card surfaces through the *shared*
    /// multi-writer read fold and the stored issue is an unwrapped rumor — the
    /// proof it went out sealed rather than as a plaintext event.
    #[tokio::test]
    async fn shared_board_edit_round_trips_as_sns() {
        let t = TestNdb::new();
        // Register the team root so ndb peels our own envelopes on local ingest.
        let mut root = [0u8; 32];
        root[0] = 0x11;
        root[31] = 0x22;
        assert!(t.ndb.add_team_root(&root));
        let channel = SnsChannel {
            keys: nostrdb_net::sns::derive_sns_keys(&root).expect("keys"),
        };

        // A shared board's definition travels sealed too — members subscribe to no
        // plaintext leg, and the shared fold only gathers team-sealed rumors — so
        // seal the definition into the channel rather than seeding it plaintext.
        ingest_signed(
            &t.ndb,
            build_board(BOARD_ID, "Headway", "", &default_columns()),
            &Signer::shared(&t.secret(), &channel),
            &mut NoPublish,
        );
        let view = t.wait(|v| v.id == BOARD_ID).await;
        super::apply(
            &t.ndb,
            BOARD_ID,
            &view,
            &t.kp.pubkey,
            &Signer::new(&t.secret(), Some(&channel)),
            BoardAction::AddCard(NewCard {
                col: 0,
                title: "Sealed card".to_string(),
                ..NewCard::default()
            }),
            &mut NoPublish,
        );

        // The card only surfaces if the envelope unwrapped and the shared fold
        // gathered the resulting rumor.
        let addr = board_address(&t.kp.pubkey, BOARD_ID);
        let card_id = wait_shared_card(
            &t.ndb,
            &t.kp.pubkey,
            &addr,
            &channel.keys.team_keypair.pubkey,
            "Sealed card",
        )
        .await;

        let txn = Transaction::new(&t.ndb).unwrap();
        let issue = t.ndb.get_note_by_id(&txn, card_id.bytes()).unwrap();
        assert!(
            issue.is_rumor(),
            "a shared-board edit must be stored as an unwrapped rumor, not plaintext"
        );
    }

    /// Fold the *shared* board (multi-writer) until a card titled `title` appears,
    /// returning its id. Mirrors [`TestNdb::wait`] but over
    /// [`event::fold_shared_board`], awaiting the writer's ingest notification
    /// between folds rather than sleeping.
    async fn wait_shared_card(
        ndb: &Ndb,
        author: &Pubkey,
        addr: &str,
        team_pubkey: &Pubkey,
        title: &str,
    ) -> NoteId {
        let mut stream = ingest_stream(ndb, author);
        loop {
            {
                let txn = Transaction::new(ndb).unwrap();
                if let Some(reducer) =
                    event::fold_shared_board(ndb, &txn, addr, std::slice::from_ref(team_pubkey))
                {
                    let found = reducer
                        .finalize()
                        .iter()
                        .flat_map(|b| b.columns.iter())
                        .flat_map(|c| c.cards.iter())
                        .find(|c| c.title == title)
                        .map(|c| c.id);
                    if let Some(id) = found {
                        return id;
                    }
                }
            }
            await_ingest(&mut stream).await;
        }
    }

    /// Round-trip the board-selection preference through nostrdb: a save is
    /// PNS-wrapped + ingested, and [`event::load_board_pref`] reads the coordinate
    /// back; a later save supersedes latest-wins. Registers the device key with
    /// `add_key` so nostrdb unwraps the kind-1080 envelope (the app does this at
    /// sign-in), and subscribes to the inner kind-30623 so the fold advances on
    /// the writer's ingest notification rather than a sleep.
    #[tokio::test]
    async fn board_pref_round_trip_latest_wins() {
        let dir = tempfile::TempDir::new().unwrap();
        let ndb = Ndb::new(dir.path().to_str().unwrap(), &test_config()).unwrap();
        let kp = FullKeypair::generate();
        let secret = kp.secret_key.secret_bytes();
        assert!(ndb.add_key(&secret));

        let pref_filter = nostrdb::Filter::new()
            .authors([kp.pubkey.bytes()])
            .kinds([event::KIND_BOARD_PREF as u64])
            .build();
        let sub = ndb.subscribe(&[pref_filter]).unwrap();
        let mut stream = SubscriptionStream::new(ndb.clone(), sub).notes_per_await(64);

        // Advance the ingest until the preference reads back as `want`. Checks
        // first so an already-committed save doesn't hang awaiting a note that
        // won't come.
        async fn wait_pref(
            ndb: &Ndb,
            stream: &mut SubscriptionStream,
            author: &Pubkey,
            want: &event::BoardCoord,
        ) {
            while event::load_board_pref(ndb, author).as_ref() != Some(want) {
                stream
                    .wait_for_notes(1, crate::INGEST_TIMEOUT)
                    .await
                    .expect("a note ingested before the deadline");
            }
        }

        let work = event::BoardCoord::new(*kp.pubkey.bytes(), "work");
        let personal = event::BoardCoord::new(*kp.pubkey.bytes(), "personal");

        // Nothing saved yet.
        assert_eq!(event::load_board_pref(&ndb, &kp.pubkey), None);

        let stamp = save_board_pref(&ndb, &kp.pubkey, &secret, &work, 0);
        wait_pref(&ndb, &mut stream, &kp.pubkey, &work).await;

        // A later save supersedes the previous revision latest-wins.
        save_board_pref(&ndb, &kp.pubkey, &secret, &personal, stamp);
        wait_pref(&ndb, &mut stream, &kp.pubkey, &personal).await;
    }

    /// A preference note written before selection became coordinate-aware stored
    /// the bare slug as its content. [`event::load_board_pref`] must still resolve
    /// it — as an own board (`owner = the querying author`) — so a previously saved
    /// selection keeps working without a migration.
    #[tokio::test]
    async fn board_pref_reads_legacy_bare_slug() {
        let dir = tempfile::TempDir::new().unwrap();
        let ndb = Ndb::new(dir.path().to_str().unwrap(), &test_config()).unwrap();
        let kp = FullKeypair::generate();
        let secret = kp.secret_key.secret_bytes();
        assert!(ndb.add_key(&secret));

        let pref_filter = nostrdb::Filter::new()
            .authors([kp.pubkey.bytes()])
            .kinds([event::KIND_BOARD_PREF as u64])
            .build();
        let sub = ndb.subscribe(&[pref_filter]).unwrap();
        let mut stream = SubscriptionStream::new(ndb.clone(), sub).notes_per_await(64);

        // Hand-write the legacy note: its content is a bare slug, not a coordinate.
        private_note::write(&ndb, &secret, event::board_pref_slot(&kp.pubkey), "work", 0)
            .expect("write legacy pref");

        // It resolves to an own-board coordinate.
        let want = event::BoardCoord::new(*kp.pubkey.bytes(), "work");
        while event::load_board_pref(&ndb, &kp.pubkey).as_ref() != Some(&want) {
            stream
                .wait_for_notes(1, crate::INGEST_TIMEOUT)
                .await
                .expect("a note ingested before the deadline");
        }
    }
}
