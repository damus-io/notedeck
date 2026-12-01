//! Load a previous session's conversation from nostr events in ndb.
//!
//! Queries for kind-1988 events with a matching `d` tag (session ID),
//! orders them by their monotonic `seq` tag, and converts them into
//! `Message` variants for populating the chat UI.

use crate::file_update::{FileUpdate, FileUpdateWire};
use crate::messages::{
    AssistantMessage, ExecutedTool, Message, PermissionRequest, RunningTool, UserMessage,
};
use crate::session::PermissionTracker;
use crate::session_events::{
    build_session_state_event, decode_permission_response, get_tag_value, is_conversation_role,
    is_queued_note, referenced_note_id, split_head, turn_start, AI_CONVERSATION_KIND,
    DISPATCHED_ROLE, LIVE_EVENT_SOURCE, TURN_END_ROLE,
};
use crate::split_message::SplitParts;
use crate::tools::ToolResponse;
use nostrdb::{Filter, Ndb, NoteKey, Transaction};
use std::collections::{HashMap, HashSet};

// `query_replaceable` / `query_replaceable_filtered` now live in `enostr`, so
// every consumer (calendar sync, Horizon, Dave sessions) resolves replaceable
// events the same way. Re-exported here for the call sites below and any users
// of this module. (Eventual home is nostrdb itself.)
pub use nostrdb_net::{query_replaceable, query_replaceable_filtered};

/// Total ordering key for a conversation event, at millisecond wall-clock
/// resolution.
///
/// `millis` — the sub-second `ms` tag, or `created_at * 1000` for events synced
/// before that tag existed — is authoritative. Time is used rather than `seq`
/// alone because a session mixes two independent `seq` counters whose ranges
/// diverge (the live `ThreadingState` and `convert_session_to_events`), so
/// `seq`-first ordering floats live-typed user messages to the bottom. `seq` is
/// kept as a same-second tiebreak for legacy events that predate `ms`.
///
/// `id` is the final tiebreak, making this a **total order**: two distinct
/// events can collide on both `ms` and `seq` (a session mixes two independent
/// `seq` counters — live and convert — that both restart at 0, so the same
/// `seq` recurs, and their `ms` can coincide), and without a deterministic last
/// key the tie falls through the stable `sort_by_key` to nostrdb's
/// ingestion/query order, which differs machine-to-machine (the fresh-machine
/// backfill regression). Ordering on the note id — intrinsic to the event, not
/// a stateful counter — is identical everywhere the same event set is loaded.
/// Field order (tail, then millis, then seq, then id) is the comparison order.
///
/// This is the single source of truth for conversation ordering: the loader,
/// the live poll-batch sorter, and out-of-order delivery detection all key off
/// it, so they can never drift apart.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct EventOrder {
    /// A queued user note still waiting for its turn: it sorts after every
    /// note at a real position, and among other such notes by its own time
    /// (see [`EventOrder::at_tail`]). Always false for a note's own order.
    tail: bool,
    millis: u64,
    seq: u32,
    id: [u8; 32],
}

impl EventOrder {
    /// Derive the ordering key from a conversation note's `ms` and `seq` tags,
    /// falling back to the note id as the final total-order tiebreak.
    pub fn from_note(note: &nostrdb::Note) -> Self {
        let millis = get_tag_value(note, "ms")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or_else(|| note.created_at() * 1000);
        let seq = get_tag_value(note, "seq")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(u32::MAX);
        EventOrder {
            tail: false,
            millis,
            seq,
            id: *note.id(),
        }
    }

    /// This order moved past every real one: where a fold shows a queued user
    /// note that no dispatch marker has placed yet. Several such notes keep
    /// their relative order.
    pub fn at_tail(self) -> Self {
        EventOrder { tail: true, ..self }
    }

    /// The event's wall-clock time in milliseconds since the Unix epoch — its
    /// sub-second `ms` tag, or `created_at * 1000` for an event predating it.
    pub fn millis(&self) -> u64 {
        self.millis
    }
}

/// Result of loading session messages, including threading info for live events.
pub struct LoadedSession {
    pub messages: Vec<Message>,
    /// The [`EventOrder`] of each rendered message, aligned 1:1 with
    /// [`messages`](LoadedSession::messages) (a note that renders to no display
    /// message contributes to neither vector). Lets a live follower select the
    /// delta past a previously-printed order key without re-mapping — the
    /// per-message counterpart to the scalar
    /// [`max_order`](LoadedSession::max_order).
    ///
    /// These are display orders, ascending: a queued user note has its dispatch
    /// marker's order, or [`EventOrder::at_tail`] until it has one (see
    /// [`display_order`]).
    pub orders: Vec<EventOrder>,
    pub root_note_id: Option<[u8; 32]>,
    pub last_note_id: Option<[u8; 32]>,
    /// Permission state loaded from events (responded set + request note IDs).
    pub permissions: PermissionTracker,
    /// All note IDs found, for seeding dedup in live polling.
    pub note_ids: HashSet<[u8; 32]>,
    /// Where nostrdb stored each loaded note, for a reader that keys the
    /// notes it has processed by [`NoteKey`] (Dave's note ledger installs
    /// these as history).
    pub note_keys: HashSet<NoteKey>,
    /// Highest [`EventOrder`] among the loaded notes, for seeding the live
    /// poll-merge tail so it knows what's already displayed. `None` when empty.
    ///
    /// Always a note's own order, never a tail order: a follower that advanced
    /// its cursor to a tail order would never see another message.
    pub max_order: Option<EventOrder>,
    /// Highest [`NoteKey`] among the loaded notes: nostrdb assigns keys in the
    /// order it stores notes, so this marks how far into the store the load
    /// reached (see [`load_session_messages_through`]). A note folded past the
    /// bound because the caller had seen it (see
    /// [`load_session_messages_seen_through`]) doesn't count. `None` when empty.
    pub max_key: Option<NoteKey>,
    /// The finished turns, oldest first, each from its [`TURN_END_ROLE`]
    /// marker. A turn ended before markers were published has none.
    pub turns: Vec<TurnSpan>,
}

/// One finished turn on a chat: when it started and ended, and the row it
/// ended on.
///
/// A host records it when the turn ends and publishes it as a
/// [`TURN_END_ROLE`] marker, whose `created_at` is the end and whose
/// [`TURN_START_TAG`](crate::session_events::TURN_START_TAG) the start. A fold
/// puts it on the last row shown before the marker, so the span lands where
/// the host saw the turn end, on every device and after a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnSpan {
    /// Index into the chat of the turn's last row: its footer goes under it.
    pub last_row: usize,
    /// When the turn started, in unix seconds: when the host dispatched it, or
    /// when the backend began a wake-up turn on its own.
    pub start: u64,
    /// When it ended, in unix seconds.
    pub end: u64,
}

impl TurnSpan {
    /// How long the turn ran, in seconds.
    pub fn duration_secs(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }
}

/// A permission request in a loaded session that no response has answered yet —
/// what `agentium approve`/`deny` act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPermission {
    /// The request's `perm-id`, which a response must echo to answer it.
    pub perm_id: uuid::Uuid,
    /// The tool asking to run (e.g. `Bash`, `Edit`, `ExitPlanMode`).
    pub tool_name: String,
    /// When the request was published, in milliseconds since the Unix epoch.
    pub created_ms: u64,
    /// Whether this is an `AskUserQuestion` question set rather than a plain
    /// allow/deny. Approving one needs the answers payload, so a bare approve
    /// can't answer it; a deny still can. Keyed off the tool name as well as the
    /// inferred view, so a payload too malformed to parse as a question set
    /// still counts as one.
    pub is_question: bool,
}

/// The session's still-unanswered permission requests, oldest first, so the
/// newest — the one a human would act on — is last.
///
/// A request is pending when the loader found no `permission_response` carrying
/// its `perm-id`. This is only what the *notes* say: a host that restarted
/// since the request no longer holds it in memory, so a response to it is
/// dropped and the request stays pending here forever.
pub fn pending_permission_requests(loaded: &LoadedSession) -> Vec<PendingPermission> {
    loaded
        .messages
        .iter()
        .zip(&loaded.orders)
        .filter_map(|(msg, order)| match msg {
            Message::PermissionRequest(req) if req.response.is_none() => Some(PendingPermission {
                perm_id: req.id,
                tool_name: req.tool_name.clone(),
                created_ms: order.millis(),
                is_question: req.tool_name == "AskUserQuestion"
                    || req.view.question_set().is_some(),
            }),
            _ => None,
        })
        .collect()
}

/// Load conversation messages from ndb for a given session ID.
///
/// This queries for kind-1988 events with a `d` tag matching the session ID,
/// sorts them by `seq`, and converts relevant roles into Messages.
pub fn load_session_messages(ndb: &Ndb, txn: &Transaction, session_id: &str) -> LoadedSession {
    load_session_messages_with_author(ndb, txn, session_id, None, StoreBound::Everything)
}

/// Load conversation messages for one author-scoped Dave session.
pub fn load_session_messages_for_author(
    ndb: &Ndb,
    txn: &Transaction,
    author: &nostrdb_net::Pubkey,
    session_id: &str,
) -> LoadedSession {
    load_session_messages_with_author(ndb, txn, session_id, Some(author), StoreBound::Everything)
}

/// The chat row kind-1988 note `note_id` shows in: its position in its
/// session's fold, which is what that session's chat is at rest (see
/// `rebuild_chat_from_fold` in notedeck_dave). `None` when the note isn't in
/// ndb, isn't a conversation note, or its session folds to no rows at or
/// before it.
///
/// A later part of a split message shows in its first part's row. A note
/// that renders no row of its own (a tool result, folded into its call's
/// row) shows in the last row at or before it.
///
/// It folds the whole session, so it costs what a restore of it does: call it
/// once per open, not per frame.
#[profiling::function]
pub fn message_row(ndb: &Ndb, txn: &Transaction, note_id: &[u8; 32]) -> Option<usize> {
    let note = ndb.get_note_by_id(txn, note_id).ok()?;
    if note.kind() != AI_CONVERSATION_KIND {
        return None;
    }
    let session_id = get_tag_value(&note, "d")?;
    let author = nostrdb_net::Pubkey::new(*note.pubkey());
    let head_id = split_head(&note).copied().unwrap_or(*note.id());
    let order = match ndb.get_note_by_id(txn, &head_id) {
        Ok(head) => EventOrder::from_note(&head),
        Err(_) => EventOrder::from_note(&note),
    };

    let loaded = load_session_messages_for_author(ndb, txn, &author, session_id);
    // By id first: a queued user note shows at the tail, not at its own order.
    if let Some(row) = loaded.orders.iter().position(|o| o.id == head_id) {
        return Some(row);
    }
    loaded
        .orders
        .partition_point(|o| *o <= order)
        .checked_sub(1)
}

/// Load one author-scoped Dave session, folding only the notes nostrdb stored
/// at or before `through`.
///
/// nostrdb keys notes in the order it stores them and hands a subscription its
/// notes in that order, so a subscriber that has been handed the note at
/// `through` has been handed every earlier one too. Folding up to there gives
/// the view over exactly the notes the subscriber has seen: a note stored
/// since is left for the subscription to deliver, rather than shown before
/// the subscriber has processed it.
pub fn load_session_messages_through(
    ndb: &Ndb,
    txn: &Transaction,
    author: &nostrdb_net::Pubkey,
    session_id: &str,
    through: NoteKey,
) -> LoadedSession {
    load_session_messages_with_author(
        ndb,
        txn,
        session_id,
        Some(author),
        StoreBound::Through {
            through,
            seen: None,
        },
    )
}

/// Like [`load_session_messages_through`], but also folds a note stored after
/// `through` when `seen` already holds its key.
///
/// A subscriber that has already processed a note, or published it itself,
/// has nothing left to do when the subscription delivers it, so folding it
/// early swallows no side effect. Leaving it out would: a subscriber that
/// marks its own notes seen once nostrdb commits them would drop a message it
/// just sent from the view, and skip it again when it arrives.
///
/// Such a note does not advance [`LoadedSession::max_key`], which still says
/// how far the load read the store.
pub fn load_session_messages_seen_through(
    ndb: &Ndb,
    txn: &Transaction,
    author: &nostrdb_net::Pubkey,
    session_id: &str,
    through: NoteKey,
    seen: &HashSet<NoteKey>,
) -> LoadedSession {
    load_session_messages_with_author(
        ndb,
        txn,
        session_id,
        Some(author),
        StoreBound::Through {
            through,
            seen: Some(seen),
        },
    )
}

/// Which of a session's stored notes a load folds.
#[derive(Clone, Copy)]
enum StoreBound<'a> {
    /// Every note stored.
    Everything,
    /// The notes stored at or before `through`, plus any later one whose key
    /// is in `seen`.
    Through {
        through: NoteKey,
        seen: Option<&'a HashSet<NoteKey>>,
    },
}

impl StoreBound<'_> {
    /// Whether the note was stored by the bound's key. `Everything` has no key,
    /// so every note was.
    fn stored_by(&self, note: &nostrdb::Note) -> bool {
        match self {
            StoreBound::Everything => true,
            StoreBound::Through { through, .. } => note.key().is_some_and(|key| key <= *through),
        }
    }

    /// Whether the load folds the note.
    fn folds(&self, note: &nostrdb::Note) -> bool {
        match self {
            StoreBound::Everything => true,
            StoreBound::Through { seen, .. } => {
                self.stored_by(note)
                    || seen.is_some_and(|seen| note.key().is_some_and(|key| seen.contains(&key)))
            }
        }
    }
}

/// The ndb filter selecting one session's kind-1988 conversation notes.
///
/// Deliberately **not** author-scoped, even though every caller has an author in
/// hand. nostrdb's planner (`ndb_filter_plan`) tests `kinds && authors` *before*
/// `tags`, so adding `.authors([..])` here selects `NDB_PLAN_AUTHOR_KINDS`, which
/// walks the author's entire `(pubkey, kind-1988)` subindex backwards and
/// filter-matches every note it passes, stopping only once the result buffer
/// fills. That makes loading one session cost O(whole corpus) instead of
/// O(session): `agentium grep --all` spent 38.5s re-walking 92k notes once per
/// each of 879 sessions, and a 27-message session cost the same ~45ms as a
/// 102-message one. Omitting the author falls through to `NDB_PLAN_TAGS`, which
/// seeks the `note_tags` index straight to `('d', session_id, until)` and stops
/// the moment the tag value stops matching, touching only this session's notes.
///
/// `kinds` is still enforced per note by the plan's `ndb_filter_matches_with`,
/// so kind-31988 state events sharing the `d` tag stay excluded as before. The
/// author is re-applied in Rust by [`load_session_messages_with_author`].
///
/// `base` is a builder the caller may have already seeded — tests hand in one
/// carrying a custom filter element so they can count the notes the query plan
/// feeds the matcher, and thereby pin the plan without asserting on timing.
fn session_conversation_filter(base: nostrdb::FilterBuilder, session_id: &str) -> Filter {
    base.kinds([AI_CONVERSATION_KIND as u64])
        .tags([session_id], 'd')
        .build()
}

fn load_session_messages_with_author(
    ndb: &Ndb,
    txn: &Transaction,
    session_id: &str,
    author: Option<&nostrdb_net::Pubkey>,
    bound: StoreBound,
) -> LoadedSession {
    let filter = session_conversation_filter(Filter::new(), session_id);

    // `fold` rather than `query`: the visitor hands over the `Note` the scan has
    // already resolved, so there is no second `get_note_by_key` round-trip per
    // note — and no `filter_map(..).ok()` quietly dropping a message whose
    // re-lookup failed. A visitor query also carries no result capacity, so a
    // session no longer has to fit inside a fixed cap to load completely.
    //
    // The author is matched here rather than in the filter — see
    // [`session_conversation_filter`] for why. It costs one 32-byte compare per
    // note the `d` index already narrowed us to.
    let mut notes = match ndb.fold(txn, &[filter], Vec::new(), |mut notes, note| {
        let ours = author.is_none_or(|author| note.pubkey() == author.bytes());
        if ours && bound.folds(&note) {
            notes.push(note);
        }
        notes
    }) {
        Ok(notes) => notes,
        Err(_) => {
            return LoadedSession {
                messages: vec![],
                orders: vec![],
                root_note_id: None,
                last_note_id: None,
                permissions: PermissionTracker::new(),
                note_ids: HashSet::new(),
                note_keys: HashSet::new(),
                max_order: None,
                max_key: None,
                turns: Vec::new(),
            };
        }
    };

    // Sort by wall-clock time at millisecond resolution — see [`EventOrder`]
    // for why time, not `seq`, is the authoritative axis. The query plan no
    // longer decides what order the notes arrive in, which is safe precisely
    // because [`EventOrder`] is a *total* order (it tiebreaks on the note id),
    // leaving this stable sort no ties to resolve.
    notes.sort_by_key(|note| EventOrder::from_note(note));

    let note_ids: HashSet<[u8; 32]> = notes.iter().map(|n| *n.id()).collect();
    let note_keys: HashSet<NoteKey> = notes.iter().filter_map(nostrdb::Note::key).collect();

    // Find the first conversation note (skip metadata like queue-operation)
    // so the threading root is a real message.
    let root_note_id = notes
        .iter()
        .find(|n| {
            get_tag_value(n, "role")
                .map(is_conversation_role)
                .unwrap_or(false)
        })
        .map(|n| *n.id());
    let last_note_id = notes.last().map(|n| *n.id());

    // First pass: collect responded permission IDs and perm request note IDs
    let mut permissions = PermissionTracker::new();
    for note in &notes {
        let role = get_tag_value(note, "role");
        if role == Some("permission_response") {
            if let Some(perm_id_str) = get_tag_value(note, "perm-id") {
                if let Ok(perm_id) = uuid::Uuid::parse_str(perm_id_str) {
                    let decoded = decode_permission_response(note.content());
                    permissions.responded.insert(
                        perm_id,
                        crate::messages::PermissionDecision {
                            response: decoded.response_type,
                            auto_accepted: decoded.auto_accepted,
                        },
                    );
                }
            }
        } else if role == Some("permission_request") {
            if let Some(perm_id_str) = get_tag_value(note, "perm-id") {
                if let Ok(perm_id) = uuid::Uuid::parse_str(perm_id_str) {
                    permissions.request_note_ids.insert(perm_id, *note.id());
                }
            }
        }
    }

    // Highest ordering key present, for seeding the live-merge tail (notes are
    // sorted, so the last one is the max).
    let max_order = notes.last().map(EventOrder::from_note);
    let max_key = notes
        .iter()
        .filter(|note| bound.stored_by(note))
        .filter_map(nostrdb::Note::key)
        .max();

    // Display order: a queued user note shows where its turn began, not where
    // it was typed (see [`display_order`]). A stable sort on a total order, so
    // ingestion order still cannot leak through.
    let dispatched_at = dispatch_markers(&notes);
    let mut display: Vec<(EventOrder, &nostrdb::Note)> = notes
        .iter()
        .map(|note| (display_order(note, &dispatched_at), note))
        .collect();
    display.sort_by_key(|(order, _)| *order);

    // Second pass: convert to messages via the shared renderer, retaining each
    // rendered message's ordering key alongside it (aligned 1:1 — a note that
    // renders to nothing contributes to neither vector).
    let mut messages = Vec::new();
    let mut orders = Vec::new();
    let mut turns = Vec::new();
    // A split message shows once, at its first part, with every part's content.
    let splits = SplitParts::collect(&notes);
    for (order, note) in display {
        if split_head(note).is_some_and(|head| note_ids.contains(head)) {
            continue;
        }
        if let Some(turn) = turn_span(note, &messages) {
            turns.push(turn);
            continue;
        }
        let joined = splits.joined(note);
        let content = joined.as_deref().unwrap_or(note.content());
        let Some(mut msg) =
            render_conversation_note_with_content(note, content, &permissions.responded)
        else {
            continue;
        };
        // A marker means the host took the note off the queue.
        if let Message::User(user) = &mut msg {
            user.queued &= !dispatched_at.contains_key(note.id());
        }
        // A later lifecycle note for a subagent already shown updates that row
        // in place (it keeps the spawn's position and order key); a tool result
        // completes its running row, or nests in its subagent's row.
        let Some(msg) = fold_subagent(&mut messages, msg) else {
            continue;
        };
        let Some(msg) = fold_tool(&mut messages, msg) else {
            continue;
        };
        messages.push(msg);
        orders.push(order);
    }

    LoadedSession {
        messages,
        orders,
        root_note_id,
        last_note_id,
        permissions,
        note_ids,
        note_keys,
        max_order,
        max_key,
        turns,
    }
}

/// The span a [`TURN_END_ROLE`] marker records, on the last of `messages`: the
/// rows the fold has shown before it. `None` for any other note, a marker
/// without a start, or one before any row.
///
/// Shared by the loader and the live poll-merge append path in notedeck_dave,
/// as [`render_conversation_note`] is, so the two place a span alike.
pub fn turn_span(note: &nostrdb::Note, messages: &[Message]) -> Option<TurnSpan> {
    if get_tag_value(note, "role") != Some(TURN_END_ROLE) {
        return None;
    }
    Some(TurnSpan {
        last_row: messages.len().checked_sub(1)?,
        start: turn_start(note)?,
        end: note.created_at(),
    })
}

/// The order of each queued user note's dispatch marker, keyed by the user
/// note's id. `notes` is in [`EventOrder`], so a note dispatched twice keeps
/// its first marker.
fn dispatch_markers(notes: &[nostrdb::Note]) -> HashMap<[u8; 32], EventOrder> {
    let mut dispatched_at = HashMap::new();
    for note in notes {
        if get_tag_value(note, "role") != Some(DISPATCHED_ROLE) {
            continue;
        }
        let Some(user_note) = referenced_note_id(note) else {
            continue;
        };
        dispatched_at
            .entry(*user_note)
            .or_insert_with(|| EventOrder::from_note(note));
    }
    dispatched_at
}

/// Where a fold shows `note`.
///
/// A user message sent while a turn was running waits on the host, trailing
/// the chat, until that turn ends and the host dispatches it. Its note is
/// stamped at send time, though, which is mid-turn. So a user note with a
/// dispatch marker takes the marker's order, and a `queued` one without a
/// marker yet sorts at the tail. Every other note, a legacy user note
/// included, keeps its own order.
fn display_order(
    note: &nostrdb::Note,
    dispatched_at: &HashMap<[u8; 32], EventOrder>,
) -> EventOrder {
    let own = EventOrder::from_note(note);
    if get_tag_value(note, "role") != Some("user") {
        return own;
    }
    if let Some(marker) = dispatched_at.get(note.id()) {
        return *marker;
    }
    if is_queued_note(note) {
        return own.at_tail();
    }
    own
}

/// Wire form of a `tool_result` note's `content`: the one-line human `summary`
/// plus the optional raw `output` tail (e.g. bash stdout/stderr).
///
/// The live host holds both on its in-memory [`ExecutedTool`], but only the
/// summary used to reach the wire (the note carried `"tool_name: summary"` and
/// [`ExecutedTool::output`] is `#[serde(skip)]`), so a client reconstructing a
/// remote session purely from notes lost all tool output. Encoding both as JSON
/// here lets [`render_conversation_note`] rebuild the same `ExecutedTool` a
/// remote observer — or a local reload — would otherwise never see
/// (headway:dave/sting-february-sausage).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolResultContent {
    /// Human summary, e.g. `"exit 0"`, `"154 lines"`, `"3 matches"`.
    pub summary: String,
    /// Raw textual output to surface inline; `None` when the tool has none
    /// worth showing (already captured by `summary`, or a diff-bearing edit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// The file edit this tool made, so a reloaded or remote session can
    /// render its diff. An edit the CLI auto-approved (auto / accept-edits
    /// mode) has no `permission_request` note to rebuild it from, so without
    /// this it would show as a bare summary. `None` for non-edit tools, for
    /// edits too large for the wire budget, and for notes older than the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_update: Option<FileUpdateWire>,
}

impl ToolResultContent {
    /// Serialize a tool result into a note's `content` field.
    ///
    /// `output` and `file_update` must already be size-bounded for the wire by
    /// the caller. Truncation is otherwise a display concern (the host keeps the
    /// full output and the UI truncates it), but the note is PNS-wrapped and
    /// published, so the live-event path caps it to stay under relay limits
    /// before encoding.
    pub fn encode(summary: &str, output: Option<&str>, file_update: Option<&FileUpdate>) -> String {
        serde_json::to_string(&Self {
            summary: summary.to_string(),
            output: output.map(str::to_string),
            file_update: file_update.map(FileUpdate::to_wire),
        })
        // A `String` and an `Option<String>` always serialize; never panic the
        // render loop over it — the bare summary is a lossless-enough fallback.
        .unwrap_or_else(|_| summary.to_string())
    }

    /// Parse a note's `content`. Falls back to treating the whole string as the
    /// `summary` with no `output`, which keeps pre-encoding notes (their content
    /// was a plain `"tool_name: summary"` line) rendering as before.
    pub fn decode(content: &str) -> Self {
        serde_json::from_str::<Self>(content).unwrap_or_else(|_| Self {
            summary: content.to_string(),
            output: None,
            file_update: None,
        })
    }
}

/// A tool note's description ([`TOOL_DESC_TAG`](crate::session_events::TOOL_DESC_TAG)),
/// cut like a summary so a note from any publisher can't overrun a row.
fn tool_desc(note: &nostrdb::Note) -> Option<String> {
    get_tag_value(note, crate::session_events::TOOL_DESC_TAG)
        .map(|desc| crate::util::truncate(desc, TOOL_SUMMARY_MAX_CHARS))
}

/// Render one conversation note into a chat [`Message`], or `None` for roles
/// that carry no display message (progress, queue-operation, …). A
/// `permission_response` renders only when it carries user-authored reply text
/// (see [`crate::messages::permission_reply_message`]); otherwise `None`.
///
/// This is the **single** note→message mapping, shared by the loader (a
/// from-scratch rebuild) and the live poll-merge append path in notedeck_dave,
/// so the two can never render the same event differently (path agreement).
/// `responded` supplies the decision to show on a `permission_request` — both
/// the allow/deny outcome and whether it was auto-accepted (which starts the
/// row expanded for review).
pub fn render_conversation_note(
    note: &nostrdb::Note,
    responded: &HashMap<uuid::Uuid, crate::messages::PermissionDecision>,
) -> Option<Message> {
    render_conversation_note_with_content(note, note.content(), responded)
}

/// [`render_conversation_note`] with `content` in place of the note's own: the
/// joined content of a message split across notes (see
/// [`SplitParts`](crate::split_message::SplitParts)).
pub fn render_conversation_note_with_content(
    note: &nostrdb::Note,
    content: &str,
    responded: &HashMap<uuid::Uuid, crate::messages::PermissionDecision>,
) -> Option<Message> {
    match get_tag_value(note, "role") {
        Some("user") => Some(Message::User(UserMessage {
            note_id: Some(*note.id()),
            from_session: crate::session_events::from_session(note).map(str::to_string),
            sent_at: Some(note.created_at()),
            // As far as this note alone says; the loader clears it when a
            // dispatch marker exists.
            queued: is_queued_note(note),
            ..UserMessage::from(content)
        })),
        // A Dave host's tool call is a running row its `tool_result` completes
        // (see [`fold_tool`]). Any other tool call — converted from a JSONL
        // transcript, or published before calls carried a tool id — keeps
        // rendering as assistant text.
        Some("tool_call") if get_tag_value(note, "source") == Some(LIVE_EVENT_SOURCE) => {
            let Some(tool_use_id) = get_tag_value(note, "tool-id") else {
                return Some(Message::Assistant(
                    AssistantMessage::from_text(content.to_string())
                        .with_sent_at(note.created_at()),
                ));
            };
            // Full literals here and for `tool_result` below rather than the
            // `new` constructors: the decode reads every field off the note, so
            // a field added to either struct must fail to compile until it is
            // decoded too.
            Some(Message::ToolRunning(RunningTool {
                tool_use_id: tool_use_id.to_string(),
                tool_name: get_tag_value(note, "tool-name")
                    .unwrap_or("tool")
                    .to_string(),
                summary: content.to_string(),
                description: tool_desc(note),
            }))
        }
        Some("assistant") | Some("tool_call") => Some(Message::Assistant(
            AssistantMessage::from_text(content.to_string()).with_sent_at(note.created_at()),
        )),
        Some("tool_result") => {
            let decoded = ToolResultContent::decode(content);
            let tool_name = get_tag_value(note, "tool-name")
                .unwrap_or("tool")
                .to_string();
            let summary_text = strip_tool_name_prefix(&decoded.summary, &tool_name);
            let summary = crate::util::truncate(summary_text, TOOL_SUMMARY_MAX_CHARS);
            Some(Message::ToolResponse(ToolResponse::executed_tool(
                ExecutedTool {
                    tool_name,
                    summary,
                    output: decoded.output.map(Into::into),
                    parent_task_id: get_tag_value(note, "parent-task").map(str::to_string),
                    file_update: decoded.file_update.map(FileUpdate::from),
                    tool_use_id: get_tag_value(note, "tool-id").map(str::to_string),
                    description: tool_desc(note),
                    is_error: get_tag_value(note, crate::session_events::TOOL_ERROR_TAG)
                        == Some("true"),
                },
            )))
        }
        Some("permission_request") => {
            let content_json = serde_json::from_str::<serde_json::Value>(content).ok()?;
            let tool_name = content_json["tool_name"]
                .as_str()
                .unwrap_or("unknown")
                .to_string();
            let tool_input = content_json
                .get("tool_input")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let perm_id = get_tag_value(note, "perm-id")
                .and_then(|s| uuid::Uuid::parse_str(s).ok())
                .unwrap_or_else(uuid::Uuid::new_v4);
            let decision = responded.get(&perm_id);
            let response = decision.map(|d| d.response);
            let mut request =
                PermissionRequest::new(perm_id, tool_name, tool_input, None, response, None);
            request.auto_accepted = decision.is_some_and(|d| d.auto_accepted);
            Some(Message::PermissionRequest(request))
        }
        Some("permission_response") => {
            // Surface the user's approve/deny reply text as an inline user
            // message so a reconstruct-from-notes render (remote observer or
            // local reload) shows the same record the live local push does.
            // The allow/deny *decision* itself is rendered on the request row
            // (via `responded`); only genuine user-authored reply text renders
            // here — `permission_reply_message` drops empty/placeholder reasons.
            let decoded = crate::session_events::decode_permission_response(content);
            crate::messages::permission_reply_message(decoded.message.as_deref())
                .map(|reply| Message::User(UserMessage::permission_reply(reply)))
        }
        Some("compaction_complete") => {
            let pre_tokens = content.parse::<u64>().unwrap_or(0);
            Some(Message::CompactionComplete(
                crate::messages::CompactionInfo { pre_tokens },
            ))
        }
        // One lifecycle transition; callers collapse a task's notes into one
        // row with [`fold_subagent`].
        Some("subagent") => {
            crate::session_events::decode_subagent_note(note).map(Message::Subagent)
        }
        Some("error") => Some(Message::Error(content.to_string())),
        Some("system") => Some(Message::System(content.into())),
        // The TodoWrite list as JSON; a note that doesn't parse is skipped
        // rather than shown as an empty list.
        Some("todo") => serde_json::from_str(content).ok().map(Message::TodoUpdate),
        // Skip progress, queue-operation, etc.
        _ => None,
    }
}

/// How many characters of a `tool_result` summary the loader keeps; longer
/// summaries are cut here and end in an ellipsis.
pub const TOOL_SUMMARY_MAX_CHARS: usize = 200;

/// Strip a redundant leading `"<tool_name>: "` from a `tool_result` summary.
///
/// Pre-encoding (and any legacy/plaintext) notes stored content as
/// `"{tool_name}: {summary}"`, which [`ToolResultContent::decode`] keeps whole
/// as the summary. The renderer prepends `tool_name` again, so the raw summary
/// would double the name ("Bash Bash: ..."); stripping it shows the name once.
pub fn strip_tool_name_prefix<'a>(summary: &'a str, tool_name: &str) -> &'a str {
    summary
        .strip_prefix(tool_name)
        .and_then(|rest| rest.strip_prefix(": "))
        .unwrap_or(summary)
}

/// One chat row reduced to what a fold over the session's notes can carry.
///
/// Two views of the same session — the host's live chat and
/// [`load_session_messages_for_author`]'s fold — agree when their
/// [`view_signature`]s are equal. Each variant keeps the fields a note
/// round-trips and drops the rest (parser state, images, full tool output, the
/// question-set answer summary), so a difference here is a row a viewer would
/// actually see differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowSig {
    /// A `System` notice's text.
    System(String),
    /// An `Error` row's text.
    Error(String),
    /// A user message. Images are not on the wire, so they are dropped.
    User {
        text: String,
        /// Still waiting for dispatch: shown at the tail with the queued
        /// indicator. A host that dispatched a message without clearing this,
        /// or without the marker that clears it in the fold, disagrees here.
        queued: bool,
        /// A permission response's reply text rather than a user turn: never
        /// queued or redispatched (see [`Message::is_user_turn`]). A view that
        /// renders a reply as a plain user message would redispatch it.
        permission_reply: bool,
    },
    /// An assistant segment's text, trimmed: the host accumulates raw tokens,
    /// whose leading and trailing whitespace a viewer never sees.
    Assistant(String),
    /// A chat-mode tool-call batch, by length. Chat mode publishes no notes.
    ToolCalls(usize),
    /// An in-flight tool, by the id its result will carry.
    ToolRunning {
        tool_use_id: String,
        tool_name: String,
        /// The call's description, cut like `ToolResponse`'s summary.
        description: Option<String>,
    },
    /// A finished agentic tool.
    ToolResponse {
        tool_name: String,
        /// The summary after [`strip_tool_name_prefix`], cut to its first
        /// [`TOOL_SUMMARY_MAX_CHARS`] characters. Cutting (rather than
        /// [`truncate`](crate::util::truncate), which appends an ellipsis)
        /// makes the host's raw summary and the loader's truncated one agree.
        summary: String,
        tool_use_id: Option<String>,
        /// The call's description, cut like the summary.
        description: Option<String>,
        /// Whether the call failed.
        is_error: bool,
    },
    /// A chat-mode tool response (query, present-notes, error), by call id.
    ChatToolResponse(String),
    /// A permission request and the decision shown on it.
    PermissionRequest {
        id: uuid::Uuid,
        response: Option<crate::messages::PermissionResponseType>,
        auto_accepted: bool,
    },
    /// A subagent row. `tool_result_count` is how many of its internal tool
    /// results were folded into it; the output text is display-truncated
    /// differently on each side, so it is not compared.
    Subagent {
        task_id: String,
        status: crate::messages::SubagentStatus,
        tool_result_count: usize,
    },
    /// A todo list, as its JSON.
    TodoUpdate(String),
    /// A compaction boundary.
    CompactionComplete { pre_tokens: u64 },
}

/// Project a chat onto the rows a viewer sees, normalized so two views of the
/// same session compare equal exactly when they would render the same.
///
/// Used to check that the host's live chat matches the fold over what it
/// published, both in tests and as a drift warning when the host reconciles.
pub fn view_signature(messages: &[Message]) -> Vec<RowSig> {
    messages.iter().map(row_signature).collect()
}

/// The [`RowSig`] of one chat row.
fn row_signature(message: &Message) -> RowSig {
    use crate::tools::ToolResponses;
    match message {
        Message::System(system) => RowSig::System(system.text().to_owned()),
        Message::Error(text) => RowSig::Error(text.clone()),
        Message::User(user) => RowSig::User {
            text: user.as_str().to_string(),
            queued: user.queued,
            permission_reply: user.permission_reply,
        },
        Message::Assistant(msg) => RowSig::Assistant(msg.text().trim().to_string()),
        Message::ToolCalls(calls) => RowSig::ToolCalls(calls.len()),
        Message::ToolRunning(running) => RowSig::ToolRunning {
            tool_use_id: running.tool_use_id.clone(),
            tool_name: running.tool_name.clone(),
            description: running.description.as_deref().map(cut_tool_text),
        },
        Message::ToolResponse(resp) => match resp.responses() {
            ToolResponses::ExecutedTool(tool) => RowSig::ToolResponse {
                tool_name: tool.tool_name.clone(),
                summary: cut_tool_text(strip_tool_name_prefix(&tool.summary, &tool.tool_name)),
                tool_use_id: tool.tool_use_id.clone(),
                description: tool.description.as_deref().map(cut_tool_text),
                is_error: tool.is_error,
            },
            _ => RowSig::ChatToolResponse(resp.id().to_string()),
        },
        Message::PermissionRequest(req) => RowSig::PermissionRequest {
            id: req.id,
            response: req.response,
            auto_accepted: req.auto_accepted,
        },
        Message::CompactionComplete(info) => RowSig::CompactionComplete {
            pre_tokens: info.pre_tokens,
        },
        Message::Subagent(info) => RowSig::Subagent {
            task_id: info.task_id.clone(),
            status: info.status,
            tool_result_count: info.tool_results.len(),
        },
        Message::TodoUpdate(todos) => RowSig::TodoUpdate(todos.to_string()),
    }
}

/// A tool row's summary or description as a [`RowSig`] compares it: its first
/// [`TOOL_SUMMARY_MAX_CHARS`] characters, which the host's raw text and the
/// loader's truncated copy share.
fn cut_tool_text(text: &str) -> String {
    text.chars().take(TOOL_SUMMARY_MAX_CHARS).collect()
}

/// Collapse a rendered `role=subagent` message into the row already shown for
/// the same `task-id`, returning `None` when it was folded in and the message
/// unchanged (to be appended) otherwise.
///
/// A subagent publishes one note per lifecycle transition (spawned, then
/// completed or failed), but it is one row in the transcript: the row stays
/// where the spawn put it and takes the newest note's status and output.
/// Callers feed notes in [`EventOrder`], so the last note folded in is the
/// latest status. Shared by the loader and the live remote append path so a
/// rebuild and an append agree.
pub fn fold_subagent(messages: &mut [Message], msg: Message) -> Option<Message> {
    let Message::Subagent(update) = msg else {
        return Some(msg);
    };
    let existing = messages.iter_mut().rev().find_map(|m| match m {
        Message::Subagent(s) if s.task_id == update.task_id => Some(s),
        _ => None,
    });
    let Some(existing) = existing else {
        return Some(Message::Subagent(update));
    };
    existing.status = update.status;
    existing.output = update.output;
    existing.description = update.description;
    existing.subagent_type = update.subagent_type;
    existing.background = update.background;
    // Each note carries the whole id and transcript tail it had; a note
    // without them (an older one, or a spawn) doesn't erase what an earlier
    // note brought.
    if update.agent_id.is_some() {
        existing.agent_id = update.agent_id;
    }
    if !update.transcript.is_empty() {
        existing.transcript = update.transcript;
    }
    None
}

/// Place a rendered `tool_result` the way the host placed it live, returning
/// `None` when it was folded into an existing row and the message unchanged
/// (to be appended) otherwise.
///
/// Mirrors the host's `fold_tool_result` then `place_tool_result`: a result
/// with a `parent-task` goes into that subagent's row; failing that, a result
/// whose `tool-id` matches a still-running row replaces that row in place, so
/// the tool keeps the position its call took. A result with neither (a legacy
/// note, an auto-accepted tool with no call, a subagent not shown) is
/// appended. Shared by the loader and the live remote append path so a
/// rebuild and an append agree.
pub fn fold_tool(messages: &mut [Message], msg: Message) -> Option<Message> {
    let Message::ToolResponse(resp) = &msg else {
        return Some(msg);
    };
    let crate::tools::ToolResponses::ExecutedTool(result) = resp.responses() else {
        return Some(msg);
    };

    if let Some(parent) = result.parent_task_id.as_deref() {
        let subagent = messages.iter_mut().rev().find_map(|m| match m {
            Message::Subagent(s) if s.task_id == parent => Some(s),
            _ => None,
        });
        if let Some(subagent) = subagent {
            subagent.tool_results.push(result.clone());
            return None;
        }
    }

    let Some(tool_use_id) = result.tool_use_id.as_deref() else {
        return Some(msg);
    };
    let running = messages
        .iter_mut()
        .rev()
        .find(|m| matches!(m, Message::ToolRunning(running) if running.tool_use_id == tool_use_id));
    let Some(running) = running else {
        return Some(msg);
    };
    *running = msg;
    None
}

/// The `status` tag value marking a soft-deleted session.
///
/// Deletion is a tombstone, not an erasure: a fresh kind-31988 revision carries
/// this status so it wins nostrdb's replaceable resolution, while every earlier
/// revision (and the session's kind-1988 messages / kind-1989 archive) stays
/// queryable. Loaders key their include/exclude decision off this one string, so
/// it lives in one place rather than being spelled `"deleted"` at each site.
pub const DELETED_STATUS: &str = "deleted";

/// Whether a kind-31988 `status` says the session is in the middle of a turn:
/// streaming (`working`), or waiting on the user's answer to a permission or
/// question (`needs_input`), after which the same turn carries on.
///
/// A message sent to such a session is `queued`: the host takes it once the
/// turn ends, so a fold keeps it at the tail until the host's dispatch marker
/// says where it joined (see [`is_queued_note`]). A sender that isn't the host
/// only knows the status, so this is what it decides by.
pub fn status_in_turn(status: &str) -> bool {
    matches!(status, "working" | "needs_input")
}

/// A persisted session state from a kind-31988 event.
///
/// `Default` is an empty state, for building one by naming only the fields that
/// matter (`SessionState { claude_session_id, status, ..Default::default() }`).
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct SessionState {
    pub claude_session_id: String,
    pub title: String,
    pub custom_title: Option<String>,
    pub cwd: String,
    pub status: String,
    pub indicator: Option<String>,
    pub hostname: String,
    pub home_dir: String,
    pub backend: Option<String>,
    pub permission_mode: Option<String>,
    /// The model the user picked for the session (`/model`, or the new-session
    /// picker), as the CLI takes it (`sonnet`, `claude-opus-5-5`). Absent
    /// when the backend's default is used, and on states written before it
    /// was recorded.
    pub model: Option<String>,
    /// The backend profile the session runs under (`profile` tag): the slug of
    /// a kind-31992 [`BackendProfile`](crate::config::BackendProfile), never its
    /// env. Absent for a session on the plain backend, and on states written
    /// before profiles existed.
    pub profile: Option<String>,
    /// The agent spec the session runs under (`agent-spec` tag,
    /// [`SPEC_TAG`](crate::agent_spec::SPEC_TAG)): a spec's slug, e.g.
    /// `butler`, never the spec itself, which is local config. Absent for a
    /// session that runs under none, and on states written before specs.
    pub agent_spec: Option<String>,
    /// What this session changes about [`agent_spec`](Self::agent_spec)'s
    /// prompt and budget, for it alone (the `spec-*` tags,
    /// [`SpecOverrides`](crate::agent_spec::SpecOverrides)); its model
    /// override is [`model`](Self::model). Empty for a session that runs its
    /// spec as it is, and for one under no spec.
    #[serde(skip_serializing_if = "crate::agent_spec::SpecOverrides::is_empty")]
    pub spec_overrides: crate::agent_spec::SpecOverrides,
    /// Where the session's tools run (`containment` tag,
    /// [`CONTAINMENT_TAG`](crate::agent_spec::CONTAINMENT_TAG)): beside the
    /// spec rather than in the `backend` tag, so a reader that doesn't know
    /// the spec still learns whether its tools ran on the host or in a
    /// sandbox. Absent for a session under no spec, on states written
    /// before it was recorded, and for a spelling this build doesn't know.
    pub containment: Option<crate::agent_spec::Containment>,
    pub created_at: u64,
    /// Real CLI session ID when the d-tag is a provisional UUID.
    /// Present only for sessions created via spawn commands.
    /// Empty string means the backend hasn't started yet.
    pub cli_session_id: Option<String>,
    /// Spawn command UUID linking this session to the request that created it.
    pub spawn_id: Option<String>,
    /// The issue the session is working, as a URI such as
    /// `headway:<board>/<word-id>`, set by `agentium spawn --issue-url`.
    /// Absent when the session was spawned without one.
    pub issue_url: Option<String>,
    /// Display slug of the project the cwd belongs to (git repo root basename).
    /// Absent on old events / non-git cwds — grouping then derives it from the cwd.
    pub project: Option<String>,
    /// Git repo root shared by all the project's worktrees (the grouping key).
    /// Absent on old events / non-git cwds — grouping then falls back to the cwd.
    pub project_root: Option<String>,
    /// The `agentium:` ref of the session that spawned this one, from its spawn
    /// command's `parent-session` tag. Absent when a person spawned it from a
    /// shell, or on states written before lineage was recorded.
    pub parent_session: Option<String>,
    /// How this session relates to [`parent_session`](Self::parent_session):
    /// the `relation` tag, absent (and so [`SessionRelation::None`]) by default.
    pub relation: crate::session_events::SessionRelation,
    /// The trigger conversation the session holds
    /// ([`CONVERSATION_TAG`](crate::session_events::CONVERSATION_TAG)),
    /// `<spec>:<source>:<meta value>`: a spec's `session: {per: …}` trigger
    /// spawned it, and later events of that conversation are sent into it.
    /// Absent for every other session.
    pub conversation: Option<String>,
}

/// Total ordering for a session list: newest state revision first, ties broken
/// by `claude_session_id`.
///
/// [`SessionState::created_at`] is the winning kind-31988 revision's timestamp —
/// "when this session last published state" — at whole-second resolution, so a
/// batch of sessions that last updated within the same second all collide on it.
/// `claude_session_id` is the final tiebreak, making this a **total order**:
/// without a deterministic last key the tie falls through to the order
/// [`query_replaceable_filtered`] returns, which drains a `HashMap` whose
/// `RandomState` is re-seeded per map instance — so the bag order is randomized
/// *per run*, and two listings of the same frozen db disagree.
///
/// `claude_session_id` is the event's `d` tag: unique per session and intrinsic
/// to the event rather than a stateful counter, so it orders identically on
/// every machine. That is the same reasoning — and the same role — as the note
/// id in [`EventOrder`], which `SessionState` cannot use because it keeps
/// neither the note id nor its `NoteKey` (and a `NoteKey` is nostrdb's ingestion
/// ordinal, which differs machine-to-machine anyway).
///
/// This is the single source of truth for session-list ordering: the loader
/// applies it so every caller inherits it, and a caller that merges two loads
/// re-applies it to the merged list.
pub fn session_order(a: &SessionState, b: &SessionState) -> std::cmp::Ordering {
    b.created_at
        .cmp(&a.created_at)
        .then_with(|| a.claude_session_id.cmp(&b.claude_session_id))
}

/// Sort a session list into [`session_order`].
///
/// Unstable sorting is deliberate and safe here: the key is total, so there are
/// no equal elements whose relative order could be disturbed.
pub fn sort_sessions(sessions: &mut [SessionState]) {
    sessions.sort_unstable_by(session_order);
}

impl SessionState {
    /// Build a SessionState from a kind-31988 note's tags.
    ///
    /// Returns None if the note has no d-tag (session ID).
    pub fn from_note(note: &nostrdb::Note, session_id: Option<&str>) -> Option<Self> {
        let claude_session_id = session_id
            .map(|s| s.to_string())
            .or_else(|| get_tag_value(note, "d").map(|s| s.to_string()))?;

        Some(SessionState {
            claude_session_id,
            title: get_tag_value(note, "title")
                .unwrap_or("Untitled")
                .to_string(),
            custom_title: get_tag_value(note, "custom_title").map(|s| s.to_string()),
            cwd: get_tag_value(note, "cwd").unwrap_or("").to_string(),
            status: get_tag_value(note, "status").unwrap_or("idle").to_string(),
            indicator: get_tag_value(note, "indicator").map(|s| s.to_string()),
            hostname: get_tag_value(note, "hostname").unwrap_or("").to_string(),
            home_dir: get_tag_value(note, "home_dir").unwrap_or("").to_string(),
            backend: get_tag_value(note, "backend").map(|s| s.to_string()),
            permission_mode: get_tag_value(note, "permission-mode").map(|s| s.to_string()),
            model: get_tag_value(note, "model").map(|s| s.to_string()),
            profile: get_tag_value(note, "profile")
                .filter(|p| !p.is_empty())
                .map(|s| s.to_string()),
            agent_spec: get_tag_value(note, crate::agent_spec::SPEC_TAG)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string()),
            spec_overrides: crate::agent_spec::SpecOverrides::from_note(note),
            containment: get_tag_value(note, crate::agent_spec::CONTAINMENT_TAG)
                .and_then(crate::agent_spec::Containment::from_tag_str),
            created_at: note.created_at(),
            cli_session_id: get_tag_value(note, "cli_session").map(|s| s.to_string()),
            spawn_id: get_tag_value(note, "spawn_id").map(|s| s.to_string()),
            issue_url: get_tag_value(note, "issue_url").map(|s| s.to_string()),
            project: get_tag_value(note, "project").map(|s| s.to_string()),
            project_root: get_tag_value(note, "project-root").map(|s| s.to_string()),
            parent_session: get_tag_value(note, "parent-session").map(|s| s.to_string()),
            relation: crate::session_events::SessionRelation::parse(get_tag_value(
                note, "relation",
            )),
            conversation: get_tag_value(note, crate::session_events::CONVERSATION_TAG)
                .filter(|c| !c.is_empty())
                .map(|s| s.to_string()),
        })
    }

    /// Serialize this state back into a signed kind-31988 event — the exact
    /// inverse of [`from_note`](Self::from_note).
    ///
    /// Every builder argument reads from a `self` field, so a state round-trips
    /// through the note without losing any tag. Callers that need to publish a
    /// *derived* state (e.g. a deletion tombstone) mutate the relevant fields
    /// (`status`, `created_at`) and call this, rather than re-listing the whole
    /// field set at each site — the pattern that repeatedly stranded fields when
    /// each publish path hand-built its own event.
    pub fn build_event(
        &self,
        secret_key: &[u8; 32],
    ) -> Result<crate::session_events::BuiltEvent, crate::session_events::EventBuildError> {
        build_session_state_event(self, secret_key)
    }

    /// The title to show: the user's custom title when set and non-empty, else
    /// the derived one. Shared by the CLI's row rendering and the selector's
    /// title-substring matching so both agree on what "the title" is.
    pub fn display_title(&self) -> &str {
        match self.custom_title.as_deref() {
            Some(t) if !t.is_empty() => t,
            _ => &self.title,
        }
    }

    /// The sayable `agentium:word-word-word` reference for this session — the
    /// selector `list`/`show` print and [`resolve_session`] accepts back, built
    /// from the stable `claude_session_id`.
    ///
    /// The single place callers derive the URI, so `list --json`, `show`, and the
    /// desktop all quote the same ref rather than each re-encoding the word-id (see
    /// [`crate::wordid::session_ref`]).
    pub fn agentium_uri(&self) -> String {
        crate::wordid::session_ref(&self.claude_session_id)
    }

    /// Whether this is a tombstoned (soft-deleted) session — its latest revision
    /// carries [`DELETED_STATUS`]. Such sessions are kept out of the default list
    /// but stay resolvable so a durable `agentium:` ref can still reopen them.
    pub fn is_deleted(&self) -> bool {
        self.status == DELETED_STATUS
    }
}

/// Resolve a user-typed session selector to exactly one session.
///
/// The shared resolver behind every session-scoped command, modeled on
/// headway's `resolve_card` / notebook's `resolve_node`. Accepts, in precedence
/// order:
/// 1. an exact `claude_session_id` (the kind-31988 d-tag),
/// 2. an exact `cli_session_id` (the real CLI id, when the d-tag is provisional),
/// 3. a word-id — `agentium:word-word-word` or the bare words — matched by
///    re-encoding each session's stable id,
/// 4. a unique prefix of a session/cli id, or a unique case-insensitive
///    substring of the display title.
///
/// Exact and word-id matches win outright. Otherwise a fuzzy form must identify
/// exactly one session: zero matches gives `no session matching '<sel>'`, and
/// two or more gives an error listing the candidates by word-id and title so the
/// caller can retype a longer, unique selector.
pub fn resolve_session<'a>(
    sessions: &'a [SessionState],
    sel: &str,
) -> Result<&'a SessionState, String> {
    // 1. exact session id (the d-tag) — unambiguous, wins outright.
    if let Some(s) = sessions.iter().find(|s| s.claude_session_id == sel) {
        return Ok(s);
    }
    // 2. exact real cli-session id.
    if let Some(s) = sessions
        .iter()
        .find(|s| s.cli_session_id.as_deref() == Some(sel))
    {
        return Ok(s);
    }
    // 3. word-id, with an optional `agentium:` scheme prefix stripped.
    let words = sel
        .strip_prefix(&format!("{}:", crate::wordid::SCHEME))
        .unwrap_or(sel);
    let by_word: Vec<&SessionState> = sessions
        .iter()
        .filter(|s| crate::wordid::encode_session_id(&s.claude_session_id) == words)
        .collect();
    // Word-ids are unique per session, but guard against a 33-bit collision.
    match by_word.as_slice() {
        [one] => return Ok(one),
        [_, _, ..] => return Err(ambiguous_session(sel, &by_word)),
        [] => {}
    }
    // 4. unique id-prefix or display-title substring.
    let needle = sel.to_lowercase();
    let fuzzy: Vec<&SessionState> = sessions
        .iter()
        .filter(|s| {
            s.claude_session_id.starts_with(sel)
                || s.cli_session_id
                    .as_deref()
                    .is_some_and(|c| c.starts_with(sel))
                || s.display_title().to_lowercase().contains(&needle)
        })
        .collect();
    match fuzzy.as_slice() {
        [one] => Ok(one),
        [] => Err(format!("no session matching '{sel}'")),
        many => Err(ambiguous_session(sel, many)),
    }
}

/// Resolve `sel` for a resume-oriented command, falling back to tombstoned
/// sessions when the live set has no match.
///
/// Reopening work — a `resume`, or opening a durable `agentium:` ref quoted long
/// after the session was closed — must still find a session after it's been
/// soft-deleted. This tries the live `sessions` first, so their errors (including
/// an ambiguous live selector) are reported against the clean set, and only on a
/// miss retries against `deleted`. The two sets are disjoint by session id
/// (nostrdb keeps a single latest revision per `d` tag, either live or a
/// tombstone), so the searches can't collide. When both miss, the live-set error
/// is returned — it's the one the caller most likely meant.
pub fn resolve_session_including_deleted<'a>(
    sessions: &'a [SessionState],
    deleted: &'a [SessionState],
    sel: &str,
) -> Result<&'a SessionState, String> {
    match resolve_session(sessions, sel) {
        Ok(s) => Ok(s),
        Err(live_err) => resolve_session(deleted, sel).map_err(|_| live_err),
    }
}

/// Format an "ambiguous selector" error listing each candidate by its sayable
/// word-id and title, so the user can retype a longer, unique selector.
fn ambiguous_session(sel: &str, hits: &[&SessionState]) -> String {
    let mut msg = format!(
        "ambiguous session '{sel}' — matches {} sessions:",
        hits.len()
    );
    for s in hits {
        msg.push_str(&format!(
            "\n  {}  {}",
            crate::wordid::session_ref(&s.claude_session_id),
            s.display_title()
        ));
    }
    msg
}

/// Load all session states from kind-31988 events in ndb.
///
/// Uses `query_replaceable_filtered` to deduplicate by d-tag, keeping
/// only the most recent non-deleted revision of each session state.
///
/// Returned in [`session_order`] — newest first, ties broken by session id.
pub fn load_session_states(ndb: &Ndb, txn: &Transaction) -> Vec<SessionState> {
    load_session_states_with_author(ndb, txn, None, SessionScope::Live)
}

/// Load session state events signed by the selected Dave account.
///
/// Returned in [`session_order`] — newest first, ties broken by session id.
pub fn load_session_states_for_author(
    ndb: &Ndb,
    txn: &Transaction,
    author: &nostrdb_net::Pubkey,
) -> Vec<SessionState> {
    load_session_states_with_author(ndb, txn, Some(author), SessionScope::Live)
}

/// Load only the *tombstoned* (soft-deleted) sessions for the selected account.
///
/// The counterpart to [`load_session_states_for_author`]: it keeps the sessions
/// that one drops, so a resume-oriented path can fall back to them when a durable
/// `agentium:` ref no longer matches anything live (see
/// [`resolve_session_including_deleted`]). Deliberately kept separate — and out of
/// the default list — so the live list stays clean; a caller wanting both merges
/// the two loads.
///
/// Returned in [`session_order`] — newest first, ties broken by session id. A
/// caller that merges this with the live load re-sorts, since concatenating two
/// ordered lists is not itself ordered.
pub fn load_deleted_session_states_for_author(
    ndb: &Ndb,
    txn: &Transaction,
    author: &nostrdb_net::Pubkey,
) -> Vec<SessionState> {
    load_session_states_with_author(ndb, txn, Some(author), SessionScope::Deleted)
}

/// Which revisions the session-state loader keeps once each `d`-tag has been
/// folded to its latest revision.
#[derive(Clone, Copy)]
enum SessionScope {
    /// Live sessions only — tombstones dropped. The default list.
    Live,
    /// Only tombstoned ([`DELETED_STATUS`]) sessions — the resume / `--deleted` set.
    Deleted,
}

fn load_session_states_with_author(
    ndb: &Ndb,
    txn: &Transaction,
    author: Option<&nostrdb_net::Pubkey>,
    scope: SessionScope,
) -> Vec<SessionState> {
    use crate::session_events::AI_SESSION_STATE_KIND;

    let mut filter = Filter::new().kinds([AI_SESSION_STATE_KIND as u64]);
    if let Some(author) = author {
        filter = filter.authors([author.bytes()]);
    }
    let filter = filter.build();

    let is_valid = |note: &nostrdb::Note| {
        // Skip old JSON-content format events regardless of scope.
        if note.content().starts_with('{') {
            return false;
        }
        // Keep or drop the latest revision by whether it's a tombstone, per scope.
        let deleted = get_tag_value(note, "status") == Some(DELETED_STATUS);
        match scope {
            SessionScope::Live => !deleted,
            SessionScope::Deleted => deleted,
        }
    };

    let note_keys = query_replaceable_filtered(ndb, txn, &[filter], is_valid);

    let mut states = Vec::new();
    for key in note_keys {
        let Ok(note) = ndb.get_note_by_key(txn, key) else {
            continue;
        };

        let Some(state) = SessionState::from_note(&note, None) else {
            continue;
        };
        states.push(state);
    }

    // `query_replaceable_filtered` returns its note keys in `HashMap` drain
    // order, which is randomized per run. Impose the total order here, at the
    // single choke point every entry point funnels through, so no caller can
    // observe the bag.
    sort_sessions(&mut states);
    states
}

/// One run config together with where it runs: the host and working directory
/// its kind-31991 event is tagged with. The unit [`load_all_run_configs_from_ndb`]
/// returns, since across hosts a config's cwd alone doesn't say where it lives.
#[derive(Debug, Clone, PartialEq)]
pub struct HostedRunConfig {
    /// The `hostname` tag (empty if the event carries none).
    pub hostname: String,
    /// The `cwd` tag: the directory the run bar launches the command in.
    pub cwd: std::path::PathBuf,
    /// The config itself; `updated_at` is its live revision's `created_at`.
    pub config: crate::config::RunConfig,
}

/// Load every live run configuration from kind-31991 events in ndb, on every
/// host.
///
/// Each event is one config (d-tag = config UUID). Uses `query_replaceable` to
/// deduplicate by d-tag, keeping only the most recent revision, so a config
/// whose latest revision is a tombstone (a `deleted` tag) is absent rather than
/// resurrected by an older upsert.
///
/// Sorted by hostname, then cwd, then name, then id, so the order is total
/// (`query_replaceable` hands back a per-run-randomized bag).
pub fn load_all_run_configs_from_ndb(
    ndb: &Ndb,
    txn: &Transaction,
    author: &nostrdb_net::Pubkey,
) -> Vec<HostedRunConfig> {
    use crate::config::AI_RUN_CONFIG_KIND;
    use crate::session_events::{get_tag_value, parse_run_config_event, CwdRunConfig};

    let filter = Filter::new()
        .kinds([AI_RUN_CONFIG_KIND as u64])
        .authors([author.bytes()])
        .build();
    let note_keys = query_replaceable(ndb, txn, &[filter]);

    let mut configs = Vec::new();
    for key in note_keys {
        let Ok(note) = ndb.get_note_by_key(txn, key) else {
            continue;
        };
        // parse_run_config_event returns None for tombstones
        let Some(CwdRunConfig { cwd, config }) = parse_run_config_event(&note) else {
            continue;
        };
        configs.push(HostedRunConfig {
            hostname: get_tag_value(&note, "hostname").unwrap_or("").to_string(),
            cwd,
            config,
        });
    }
    configs.sort_by(|a, b| {
        (&a.hostname, &a.cwd, &a.config.name, &a.config.id).cmp(&(
            &b.hostname,
            &b.cwd,
            &b.config.name,
            &b.config.id,
        ))
    });
    configs
}

/// Load the run configurations of one host from kind-31991 events in ndb.
///
/// [`load_all_run_configs_from_ndb`] narrowed to configs whose `hostname` tag
/// is `local_hostname` — the set the desktop's run bar offers, since a config
/// runs on the machine that registered it.
///
/// Returns a map from CWD to its configs, sorted by name.
pub fn load_run_configs_from_ndb(
    ndb: &Ndb,
    txn: &Transaction,
    author: &nostrdb_net::Pubkey,
    local_hostname: &str,
) -> std::collections::HashMap<std::path::PathBuf, Vec<crate::config::RunConfig>> {
    let mut map: std::collections::HashMap<std::path::PathBuf, Vec<crate::config::RunConfig>> =
        std::collections::HashMap::new();
    // Already sorted by (hostname, cwd, name), so each bucket fills in name order.
    for hosted in load_all_run_configs_from_ndb(ndb, txn, author) {
        if hosted.hostname != local_hostname {
            continue;
        }
        map.entry(hosted.cwd).or_default().push(hosted.config);
    }
    map
}

/// Load an account's PNS-wrapped replaceable records of `kind`, keyed by
/// d-tag: each d-tag's newest revision, read with `from_note`.
///
/// `query_replaceable` keeps each d-tag's newest revision by
/// `(created_at, id)` — a total order, so a same-second tie resolves the same
/// way on every device. `from_note` answers `None` for a tombstone (or a note
/// it can't read), so a d-tag whose newest revision is deleted is absent
/// rather than resurrected by an older upsert. The map then fixes the output
/// order, since `query_replaceable` hands back a per-run-randomized bag.
pub fn load_account_records<T>(
    ndb: &Ndb,
    txn: &Transaction,
    author: &nostrdb_net::Pubkey,
    kind: u32,
    from_note: impl Fn(&nostrdb::Note) -> Option<T>,
) -> std::collections::BTreeMap<String, T> {
    let filter = Filter::new()
        .kinds([kind as u64])
        .authors([author.bytes()])
        .build();
    query_replaceable(ndb, txn, &[filter])
        .into_iter()
        .filter_map(|key| ndb.get_note_by_key(txn, key).ok())
        .filter_map(|note| {
            let record = from_note(&note)?;
            let d_tag = crate::session_events::get_tag_value(&note, "d")?;
            Some((d_tag.to_owned(), record))
        })
        .collect()
}

/// Load every live backend profile from kind-31992 events in ndb, keyed by
/// slug (the d-tag); see [`load_account_records`].
///
/// Profiles are account-wide, so unlike run configs nothing narrows them to a
/// host.
pub fn load_backend_profiles_from_ndb(
    ndb: &Ndb,
    txn: &Transaction,
    author: &nostrdb_net::Pubkey,
) -> std::collections::BTreeMap<String, crate::config::BackendProfile> {
    load_account_records(
        ndb,
        txn,
        author,
        crate::config::AI_BACKEND_PROFILE_KIND,
        crate::session_events::backend_profile_from_note,
    )
}

/// Look up the latest valid revision of a single session by d-tag.
///
/// PNS wrapping causes relays to store all revisions of replaceable
/// events. This queries for the latest revision and returns it only
/// if it's non-deleted and in the current format.
pub fn latest_valid_session(
    ndb: &Ndb,
    txn: &Transaction,
    session_id: &str,
) -> Option<SessionState> {
    use crate::session_events::AI_SESSION_STATE_KIND;

    let filter = Filter::new()
        .kinds([AI_SESSION_STATE_KIND as u64])
        .tags([session_id], 'd')
        .limit(1)
        .build();

    let results = ndb.query(txn, &[filter], 1).ok()?;
    let note = &results.first()?.note;

    if get_tag_value(note, "status") == Some(DELETED_STATUS) {
        return None;
    }
    if note.content().starts_with('{') {
        return None;
    }

    SessionState::from_note(note, Some(session_id))
}

/// Look up the latest valid revision of a selected-account session by d-tag.
pub fn latest_valid_session_for_author(
    ndb: &Ndb,
    txn: &Transaction,
    author: &nostrdb_net::Pubkey,
    session_id: &str,
) -> Option<SessionState> {
    use crate::session_events::AI_SESSION_STATE_KIND;

    let filter = Filter::new()
        .kinds([AI_SESSION_STATE_KIND as u64])
        .authors([author.bytes()])
        .tags([session_id], 'd')
        .limit(1)
        .build();
    let results = ndb.query(txn, &[filter], 1).ok()?;
    let note = &results.first()?.note;

    if get_tag_value(note, "status") == Some(DELETED_STATUS) {
        return None;
    }
    if note.content().starts_with('{') {
        return None;
    }

    SessionState::from_note(note, Some(session_id))
}

/// The `created_at` of the newest persisted kind-31988 state revision for a
/// session, if any.
///
/// Callers stamp the next state event with `max(now, this + 1)` (see
/// [`crate::session_events::next_state_created_at`]) so each revision is
/// strictly newer than what ndb already holds — the latest status then always
/// wins nostrdb's replaceable resolution and the receive-side `remote_status_ts`
/// guard, even for two transitions in one wall-clock second. The authoritative
/// timestamp lives in ndb (queried here), not duplicated in session state.
pub fn latest_state_created_at(
    ndb: &Ndb,
    txn: &Transaction,
    author: &nostrdb_net::Pubkey,
    session_id: &str,
) -> Option<u64> {
    use crate::session_events::AI_SESSION_STATE_KIND;

    let filter = Filter::new()
        .kinds([AI_SESSION_STATE_KIND as u64])
        .authors([author.bytes()])
        .tags([session_id], 'd')
        .limit(1)
        .build();
    let results = ndb.query(txn, &[filter], 1).ok()?;
    Some(results.first()?.note.created_at())
}

/// The `created_at` of the newest event for a session across *both* its
/// conversation messages (kind-1988) and its state revisions (kind-31988) — the
/// session's last-activity timestamp.
///
/// Read straight from ndb (the authoritative timeline) rather than from a folded
/// [`SessionState`], whose `created_at` only advances when the *status* is
/// republished: an actively streaming session whose status tag hasn't changed
/// still reads as fresh here. Used to fade a stale status indicator. Both kinds
/// tag their session id under `d`, so a single filter ordered by `created_at`
/// yields the global newest with `limit(1)`.
#[profiling::function]
pub fn latest_activity_created_at(
    ndb: &Ndb,
    txn: &Transaction,
    author: &nostrdb_net::Pubkey,
    session_id: &str,
) -> Option<u64> {
    use crate::session_events::AI_SESSION_STATE_KIND;

    let filter = Filter::new()
        .kinds([AI_CONVERSATION_KIND as u64, AI_SESSION_STATE_KIND as u64])
        .authors([author.bytes()])
        .tags([session_id], 'd')
        .limit(1)
        .build();
    let results = ndb.query(txn, &[filter], 1).ok()?;
    Some(results.first()?.note.created_at())
}

/// Extract recent working directories grouped by hostname from kind-31988
/// session state events.
///
/// Returns up to `MAX_RECENT_PER_HOST` unique paths per hostname, ordered
/// by most recently seen first. Useful for populating the directory picker
/// with previously used paths (both local and remote hosts).
pub fn load_recent_paths_by_host(
    ndb: &Ndb,
    txn: &Transaction,
) -> HashMap<String, Vec<std::path::PathBuf>> {
    load_recent_paths_by_host_with_author(ndb, txn, None)
}

/// Extract recent paths only from session states signed by the selected account.
pub fn load_recent_paths_by_host_for_author(
    ndb: &Ndb,
    txn: &Transaction,
    author: &nostrdb_net::Pubkey,
) -> HashMap<String, Vec<std::path::PathBuf>> {
    load_recent_paths_by_host_with_author(ndb, txn, Some(author))
}

fn load_recent_paths_by_host_with_author(
    ndb: &Ndb,
    txn: &Transaction,
    author: Option<&nostrdb_net::Pubkey>,
) -> HashMap<String, Vec<std::path::PathBuf>> {
    use crate::session_events::AI_SESSION_STATE_KIND;

    const MAX_RECENT_PER_HOST: usize = 10;

    let mut filter = Filter::new().kinds([AI_SESSION_STATE_KIND as u64]);
    if let Some(author) = author {
        filter = filter.authors([author.bytes()]);
    }
    let filter = filter.build();

    let is_valid = |note: &nostrdb::Note| {
        if get_tag_value(note, "status") == Some(DELETED_STATUS) {
            return false;
        }
        if note.content().starts_with('{') {
            return false;
        }
        true
    };

    let note_keys = query_replaceable_filtered(ndb, txn, &[filter], is_valid);

    // Collect (hostname, cwd, created_at) triples
    let mut entries: Vec<(String, String, u64)> = Vec::new();
    for key in note_keys {
        let Ok(note) = ndb.get_note_by_key(txn, key) else {
            continue;
        };
        let hostname = get_tag_value(&note, "hostname").unwrap_or("").to_string();
        let cwd = get_tag_value(&note, "cwd").unwrap_or("").to_string();
        if cwd.is_empty() {
            continue;
        }
        entries.push((hostname, cwd, note.created_at()));
    }

    // Most recent first, with `(hostname, cwd)` as a total-order tiebreak. The
    // timestamp is whole-second, so a same-second batch would otherwise keep
    // `query_replaceable_filtered`'s `HashMap` drain order, which is randomized
    // per run. Here that is worse than cosmetic: the loop below dedupes cwds and
    // caps each host at MAX_RECENT_PER_HOST, so a tie straddling the cap changes
    // *which* paths survive, not just their order — the recent-directory picker
    // would offer a different set on each launch. Same reasoning as
    // [`session_order`]; this triple has no session id, and `(hostname, cwd)` is
    // what the dedupe keys on anyway.
    entries.sort_unstable_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });

    // Group by hostname, dedup cwds, cap per host
    let mut result: HashMap<String, Vec<std::path::PathBuf>> = HashMap::new();
    for (hostname, cwd, _) in entries {
        let paths = result.entry(hostname).or_default();
        let path = std::path::PathBuf::from(&cwd);
        if !paths.contains(&path) && paths.len() < MAX_RECENT_PER_HOST {
            paths.push(path);
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_update::FileUpdateType;
    use crate::test_support::{pns_ingest, pns_ndb, pubkey_of, test_config};
    use nostrdb::{IngestMetadata, Ndb, NoteBuildOptions, NoteBuilder};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tempfile::TempDir;

    fn test_secret_key() -> [u8; 32] {
        let mut key = [0u8; 32];
        key[0] = 1; // non-zero so signing works
        key
    }

    /// Hand-build a signed kind-1988 event JSON with an explicit `created_at`
    /// and `seq`, bypassing the live builders so tests control both axes
    /// independently. `content` is the raw note content (JSON for a
    /// permission_request, plain text otherwise); `extra` adds trailing
    /// `(key, value)` tags (e.g. `perm-id`).
    fn build_1988_event_json(
        sk: &[u8; 32],
        session_id: &str,
        role: &str,
        content: &str,
        created_at: u64,
        seq: u32,
        extra: &[(&str, &str)],
    ) -> String {
        let seq_str = seq.to_string();
        let mut builder = NoteBuilder::new()
            .kind(AI_CONVERSATION_KIND)
            .content(content)
            .options(NoteBuildOptions::default())
            .created_at(created_at)
            .start_tag()
            .tag_str("d")
            .tag_str(session_id)
            .start_tag()
            .tag_str("role")
            .tag_str(role)
            .start_tag()
            .tag_str("seq")
            .tag_str(&seq_str);
        for (k, v) in extra {
            builder = builder.start_tag().tag_str(k).tag_str(v);
        }
        let note = builder.sign(sk).build().unwrap();
        format!("[\"EVENT\", {}]", note.json().unwrap())
    }

    async fn ingest_all(ndb: &Ndb, filter: &Filter, events: &[String]) {
        for event in events {
            let sub_id = ndb.subscribe(std::slice::from_ref(filter)).unwrap();
            ndb.process_event_with(event, IngestMetadata::new().client(true))
                .expect("ingest failed");
            let _ = ndb.wait_for_notes(sub_id, 1).await.unwrap();
        }
    }

    /// A session query must touch only its own session's notes.
    ///
    /// `ndb_filter_plan` tests `kinds && authors` before `tags`, so an
    /// author-scoped conversation filter selects `NDB_PLAN_AUTHOR_KINDS` and
    /// rescans the author's whole kind-1988 subindex once per session — the
    /// `agentium grep --all` 38.5s regression (headway:dave/intact-hotel-achieve).
    ///
    /// `ndb_filter_matches_with` walks the filter's elements in the order they
    /// were added and bails on the first that fails, so a custom element added
    /// *first* runs for every note the plan feeds the matcher, before the `d`
    /// tag check can reject it. Counting its calls therefore counts exactly what
    /// the plan scanned — the whole corpus under the author plan, one session
    /// under the tags plan — which pins the plan with no timing assertion.
    #[tokio::test]
    async fn session_query_scans_only_its_own_session() {
        let sk = test_secret_key();
        let sessions = 20;
        let per_session = 5;

        let mut events = Vec::new();
        for s in 0..sessions {
            let session_id = format!("plan-probe-{s:02}");
            for n in 0..per_session {
                events.push(build_1988_event_json(
                    &sk,
                    &session_id,
                    "user",
                    "hello",
                    1_000 + n as u64,
                    n,
                    &[],
                ));
            }
        }

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let seed = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
        ingest_all(&ndb, &seed, &events).await;

        // `FilterBuilder::custom` leaks its boxed closure, so the probe has to
        // be `'static` — a shared counter rather than a borrow.
        let visited = Arc::new(AtomicUsize::new(0));
        let probe = Arc::clone(&visited);
        let filter = session_conversation_filter(
            Filter::new().custom(move |_| {
                probe.fetch_add(1, Ordering::Relaxed);
                true
            }),
            "plan-probe-07",
        );

        let txn = Transaction::new(&ndb).unwrap();
        let found = ndb.fold(&txn, &[filter], 0usize, |n, _| n + 1).unwrap();
        assert_eq!(
            found, per_session as usize,
            "wrong session's notes returned"
        );

        let scanned = visited.load(Ordering::Relaxed);
        assert!(
            scanned <= per_session as usize * 2,
            "query plan scanned {scanned} notes to load a {per_session}-note \
             session out of {}: the filter is author-scoped again and nostrdb \
             fell back to NDB_PLAN_AUTHOR_KINDS",
            sessions * per_session,
        );
    }

    /// Dropping the author from the query filter must not widen what a session
    /// load returns. A second identity's note carrying the same `d` tag is now
    /// rejected in Rust rather than by the query plan, and must still not appear
    /// in the author-scoped load — while the unscoped load still sees it.
    #[tokio::test]
    async fn foreign_author_note_with_same_d_tag_is_excluded() {
        let ours = test_secret_key();
        let mut theirs = [0u8; 32];
        theirs[0] = 2;
        let session_id = "shared-d-tag-test";

        let events = [
            build_1988_event_json(&ours, session_id, "user", "ours", 1_000, 0, &[]),
            build_1988_event_json(&theirs, session_id, "user", "theirs", 1_001, 1, &[]),
        ];

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
        ingest_all(&ndb, &filter, &events).await;

        let our_pubkey = nostrdb_net::Pubkey::new(
            *nostrdb::NoteBuilder::new()
                .kind(AI_CONVERSATION_KIND)
                .content("")
                .options(nostrdb::NoteBuildOptions::default())
                .sign(&ours)
                .build()
                .unwrap()
                .pubkey(),
        );

        let txn = Transaction::new(&ndb).unwrap();

        let scoped = load_session_messages_for_author(&ndb, &txn, &our_pubkey, session_id);
        assert_eq!(
            scoped.messages.len(),
            1,
            "foreign author's note leaked into an author-scoped load: {:?}",
            scoped.messages
        );

        let unscoped = load_session_messages(&ndb, &txn, session_id);
        assert_eq!(
            unscoped.messages.len(),
            2,
            "unscoped load should still see both authors: {:?}",
            unscoped.messages
        );
    }

    /// Within a single wall-clock second, `seq` breaks the tie so a pending
    /// permission request stays after the assistant text it follows and does
    /// not float to the top (regression for the remote-sync "NeedsInput floats
    /// to top" bug, dave#pledge-grief-close). `created_at` is second-resolution,
    /// so a turn's burst of events shares one timestamp; only `seq` can order
    /// them, and the loader uses it as the same-second tiebreaker.
    #[tokio::test]
    async fn same_second_events_order_by_seq() {
        let sk = test_secret_key();
        let session_id = "same-second-test";
        let t = 1_770_000_000; // one shared second for every event

        let perm_content = r#"{"tool_name":"Bash","tool_input":{"command":"rm -rf /tmp/test"}}"#;
        let perm_id = uuid::Uuid::new_v4().to_string();
        let events = [
            build_1988_event_json(&sk, session_id, "user", "run a command", t, 0, &[]),
            build_1988_event_json(&sk, session_id, "assistant", "sure, running it", t, 1, &[]),
            build_1988_event_json(
                &sk,
                session_id,
                "permission_request",
                perm_content,
                t,
                2,
                &[("perm-id", &perm_id)],
            ),
        ];

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
        // Ingest in reverse to mimic out-of-order relay delivery.
        let reversed: Vec<String> = events.iter().rev().cloned().collect();
        ingest_all(&ndb, &filter, &reversed).await;

        let txn = Transaction::new(&ndb).unwrap();
        let loaded = load_session_messages(&ndb, &txn, session_id);

        assert_eq!(loaded.messages.len(), 3);
        assert!(
            matches!(loaded.messages[0], Message::User(_)),
            "user prompt must sort first (seq 0): {:?}",
            loaded.messages
        );
        assert!(
            matches!(loaded.messages.last(), Some(Message::PermissionRequest(_))),
            "permission request must stay last (seq 2), not float to the top: {:?}",
            loaded.messages
        );
    }

    /// Across different seconds, `created_at` wins over `seq`. A session mixes
    /// two independent seq counters — the live `ThreadingState` (seeded from
    /// ndb) and `convert_session_to_events` (restarts at 0) — so a live-typed
    /// user message can carry a much *higher* `seq` than the events that
    /// chronologically follow it. Sorting by `seq` sank those user messages to
    /// the very bottom of the chat; sorting by `created_at` keeps them in place.
    #[tokio::test]
    async fn divergent_seq_orders_by_created_at() {
        let sk = test_secret_key();
        let session_id = "divergent-seq-test";

        // The user message is EARLIER in wall-clock time but carries an
        // inflated seq (490, the live counter); the assistant reply is LATER
        // but carries a low seq (360, the convert counter). created_at must win.
        let events = [
            build_1988_event_json(&sk, session_id, "user", "/compact reorder", 1_000, 490, &[]),
            build_1988_event_json(&sk, session_id, "assistant", "on it", 1_001, 360, &[]),
        ];

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
        ingest_all(&ndb, &filter, &events).await;

        let txn = Transaction::new(&ndb).unwrap();
        let loaded = load_session_messages(&ndb, &txn, session_id);

        assert_eq!(loaded.messages.len(), 2);
        assert!(
            matches!(loaded.messages[0], Message::User(_)),
            "earlier user message must sort first by created_at despite its \
             higher seq (490 vs 360) — sorting by seq sinks it to the bottom: {:?}",
            loaded.messages
        );
        assert!(
            matches!(loaded.messages[1], Message::Assistant(_)),
            "later assistant reply must sort second: {:?}",
            loaded.messages
        );
    }

    /// Within a single wall-clock second, the sub-second `ms` tag wins over
    /// `seq`. This is the case only millisecond time can resolve: two events
    /// share one `created_at`, but their `seq` values come from the two
    /// independent counters (live vs convert) and so disagree with real order.
    /// The event with the *earlier* `ms` must sort first even though it carries
    /// the *higher* `seq`.
    #[tokio::test]
    async fn same_second_events_order_by_ms() {
        let sk = test_secret_key();
        let session_id = "same-second-ms-test";
        let t = 1_770_000_000u64; // one shared second for both events

        // "first" is earlier by ms (t+0.100s) but carries the higher seq (9);
        // "second" is later by ms (t+0.900s) but the lower seq (2). If `seq`
        // won, "second" would sort first — `ms` must override that.
        let first_ms = (t * 1000 + 100).to_string();
        let second_ms = (t * 1000 + 900).to_string();
        let events = [
            build_1988_event_json(&sk, session_id, "user", "first", t, 9, &[("ms", &first_ms)]),
            build_1988_event_json(
                &sk,
                session_id,
                "assistant",
                "second",
                t,
                2,
                &[("ms", &second_ms)],
            ),
        ];

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
        // Ingest reversed to mimic out-of-order relay delivery.
        let reversed: Vec<String> = events.iter().rev().cloned().collect();
        ingest_all(&ndb, &filter, &reversed).await;

        let txn = Transaction::new(&ndb).unwrap();
        let loaded = load_session_messages(&ndb, &txn, session_id);

        assert_eq!(loaded.messages.len(), 2);
        assert!(
            matches!(loaded.messages[0], Message::User(_)),
            "earlier-ms event must sort first despite its higher seq (9 vs 2): {:?}",
            loaded.messages
        );
        assert!(
            matches!(loaded.messages[1], Message::Assistant(_)),
            "later-ms event must sort second despite its lower seq: {:?}",
            loaded.messages
        );
    }

    /// One loaded message as comparable strings: what kind of row it is and
    /// its text.
    #[derive(Debug, PartialEq, Eq)]
    struct Row {
        kind: String,
        text: String,
    }

    /// A [`Row`] of `kind` holding `text`.
    fn row(kind: impl Into<String>, text: impl Into<String>) -> Row {
        Row {
            kind: kind.into(),
            text: text.into(),
        }
    }

    /// Render a loaded transcript to comparable rows so two loads can be
    /// asserted equal regardless of how the events were ingested.
    fn transcript(messages: &[Message]) -> Vec<Row> {
        messages
            .iter()
            .map(|m| match m {
                Message::User(c) => row("user", c.as_str()),
                Message::Assistant(a) => row("assistant", a.text()),
                Message::ToolResponse(_) => row("tool", ""),
                Message::PermissionRequest(p) => row("permission", p.tool_name.as_str()),
                Message::CompactionComplete(info) => row("compaction", info.pre_tokens.to_string()),
                other => row(format!("{other:?}"), ""),
            })
            .collect()
    }

    /// INGESTION-PERMUTATION INVARIANCE: the displayed order must be a pure
    /// function of the event SET, independent of the order events are ingested
    /// into ndb (the fresh-machine negentropy-backfill case). This includes two
    /// events that collide on BOTH `ms` and `seq` — a real possibility because a
    /// session mixes two independent `seq` counters (live vs convert) that both
    /// restart at 0, so the same `seq` can recur, and their `ms` can coincide.
    /// Such a `(ms, seq)` tie has no ordering signal left, so a stable
    /// `sort_by_key` falls through to nostrdb's ingestion/query order, which
    /// differs machine-to-machine. `EventOrder` must break the tie on the note
    /// id so both ingestion orders yield the identical transcript.
    #[tokio::test]
    async fn ingestion_permutation_invariance() {
        let sk = test_secret_key();
        let session_id = "permutation-test";
        let t = 1_770_000_000u64;
        let ms = |off: u64| (t * 1000 + off).to_string();

        // A realistic post-Aug-6 burst, all carrying `ms`. The two `collide-*`
        // events share the SAME (ms, seq) — the tie only the note-id can break.
        let collide_ms = ms(500);
        let events = [
            build_1988_event_json(&sk, session_id, "user", "hello", t, 0, &[("ms", &ms(100))]),
            build_1988_event_json(
                &sk,
                session_id,
                "assistant",
                "collide-A",
                t,
                7,
                &[("ms", &collide_ms)],
            ),
            build_1988_event_json(
                &sk,
                session_id,
                "assistant",
                "collide-B",
                t,
                7,
                &[("ms", &collide_ms)],
            ),
            build_1988_event_json(
                &sk,
                session_id,
                "user",
                "and more",
                t,
                3,
                &[("ms", &ms(900))],
            ),
            // A compaction event must render (loader is a superset of the live
            // merge path) and stay permutation-invariant.
            build_1988_event_json(
                &sk,
                session_id,
                "compaction_complete",
                "12345",
                t,
                4,
                &[("ms", &ms(950))],
            ),
        ];

        // Load the same set from two fresh ndbs: one ingested in authored order,
        // one reversed. Both transcripts must be identical.
        let load_order = |order: Vec<String>| async move {
            let tmp = TempDir::new().unwrap();
            let ndb = Ndb::new(tmp.path().to_str().unwrap(), &test_config()).unwrap();
            let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
            ingest_all(&ndb, &filter, &order).await;
            let txn = Transaction::new(&ndb).unwrap();
            transcript(&load_session_messages(&ndb, &txn, session_id).messages)
        };

        let authored = load_order(events.to_vec()).await;
        let reversed = load_order(events.iter().rev().cloned().collect()).await;

        assert_eq!(
            authored, reversed,
            "displayed order must be independent of ingestion order, even for a \
             (ms, seq) collision: authored={authored:?} reversed={reversed:?}"
        );
    }

    /// A host-side executed tool row, as the live stream builds it.
    fn host_tool(tool_name: &str, summary: &str, tool_use_id: Option<&str>) -> Message {
        Message::ToolResponse(ToolResponse::executed_tool(ExecutedTool {
            tool_use_id: tool_use_id.map(str::to_string),
            ..ExecutedTool::new(tool_name, summary)
        }))
    }

    /// The signature normalizes exactly what the loader changes on the way
    /// through a note: a long tool summary (the loader cuts it to 200 chars
    /// plus an ellipsis), a legacy `"<tool>: "` prefix, and whitespace around
    /// an assistant segment. The host's raw row and the loaded row must agree.
    #[tokio::test]
    async fn view_signature_matches_a_loaded_tool_result() {
        let sk = test_secret_key();
        let session_id = "view-signature-test";
        let t = 1_770_000_000u64;
        let long_summary = "x".repeat(250);

        let events = [
            build_1988_event_json(
                &sk,
                session_id,
                "assistant",
                "hello there",
                t,
                0,
                &[("ms", &(t * 1000 + 1).to_string())],
            ),
            // Legacy plaintext content: `"Bash: <summary>"`.
            build_1988_event_json(
                &sk,
                session_id,
                "tool_result",
                &format!("Bash: {long_summary}"),
                t,
                1,
                &[("ms", &(t * 1000 + 2).to_string()), ("tool-name", "Bash")],
            ),
        ];
        let tmp = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
        ingest_all(&ndb, &filter, &events).await;
        let txn = Transaction::new(&ndb).unwrap();
        let loaded = load_session_messages(&ndb, &txn, session_id);

        let host = [
            Message::Assistant(AssistantMessage::from_text("  hello there\n".to_string())),
            host_tool("Bash", &long_summary, None),
        ];
        assert_eq!(view_signature(&loaded.messages), view_signature(&host));
    }

    /// Rows that a viewer would see differently must not compare equal.
    #[test]
    fn view_signature_distinguishes_visible_differences() {
        let differ = [
            (Message::User("a".into()), Message::User("b".into())),
            (
                host_tool("Bash", "exit 0", Some("toolu_1")),
                host_tool("Bash", "exit 0", None),
            ),
            (
                host_tool("Bash", "exit 0", None),
                host_tool("Read", "exit 0", None),
            ),
            (
                Message::Error("boom".into()),
                Message::System("boom".into()),
            ),
        ];
        for (a, b) in &differ {
            assert_ne!(
                view_signature(std::slice::from_ref(a)),
                view_signature(std::slice::from_ref(b)),
                "{a:?} and {b:?} must differ"
            );
        }
        // A legacy prefix is the only summary rewrite that is not a difference.
        assert_eq!(
            view_signature(&[host_tool("Bash", "Bash: exit 0", None)]),
            view_signature(&[host_tool("Bash", "exit 0", None)]),
        );
    }

    /// A minimal SessionState for resolver tests: only the fields the selector
    /// looks at (id, cli id, title) are meaningful; the rest are inert defaults.
    fn sess(id: &str, cli: Option<&str>, title: &str) -> SessionState {
        SessionState {
            conversation: None,
            model: None,
            claude_session_id: id.to_string(),
            title: title.to_string(),
            custom_title: None,
            cwd: String::new(),
            status: "idle".to_string(),
            indicator: None,
            hostname: String::new(),
            home_dir: String::new(),
            backend: None,
            permission_mode: None,
            created_at: 0,
            cli_session_id: cli.map(|s| s.to_string()),
            spawn_id: None,
            issue_url: None,
            project: None,
            project_root: None,
            parent_session: None,
            relation: Default::default(),
            profile: None,
            agent_spec: None,
            spec_overrides: Default::default(),
            containment: None,
        }
    }

    #[test]
    fn resolve_exact_ids_win() {
        let sessions = vec![
            sess("aaaa-1111", Some("cli-abc"), "Refactor auth"),
            sess("bbbb-2222", None, "Fix relay reconnect"),
        ];
        // exact d-tag
        assert_eq!(
            resolve_session(&sessions, "aaaa-1111")
                .unwrap()
                .claude_session_id,
            "aaaa-1111"
        );
        // exact cli-session id
        assert_eq!(
            resolve_session(&sessions, "cli-abc")
                .unwrap()
                .claude_session_id,
            "aaaa-1111"
        );
    }

    #[test]
    fn resolve_word_id_forms() {
        let sessions = vec![sess("aaaa-1111", None, "Refactor auth")];
        let words = crate::wordid::encode_session_id("aaaa-1111");
        // the full URI ref and the bare words both resolve to the same session.
        for sel in [format!("agentium:{words}"), words.clone()] {
            assert_eq!(
                resolve_session(&sessions, &sel).unwrap().claude_session_id,
                "aaaa-1111",
                "selector {sel:?} should resolve"
            );
        }
    }

    #[test]
    fn resolve_prefix_and_title_substring() {
        let sessions = vec![
            sess("aaaa-1111", None, "Refactor auth"),
            sess("bbbb-2222", None, "Fix relay reconnect"),
        ];
        // unique id prefix
        assert_eq!(
            resolve_session(&sessions, "aaaa")
                .unwrap()
                .claude_session_id,
            "aaaa-1111"
        );
        // unique case-insensitive title substring
        assert_eq!(
            resolve_session(&sessions, "RELAY")
                .unwrap()
                .claude_session_id,
            "bbbb-2222"
        );
    }

    #[test]
    fn resolve_none_and_ambiguous() {
        let sessions = vec![
            sess("aaaa-1111", None, "Refactor auth module"),
            sess("aaaa-9999", None, "Refactor billing"),
        ];
        // nothing matches
        let err = resolve_session(&sessions, "zzz").unwrap_err();
        assert!(err.contains("no session matching 'zzz'"), "{err}");
        // both share the "aaaa" prefix and the "Refactor" title word
        let err = resolve_session(&sessions, "aaaa").unwrap_err();
        assert!(err.starts_with("ambiguous session 'aaaa'"), "{err}");
        assert!(err.contains("agentium:"), "candidates are listed: {err}");
    }

    /// `agentium_uri()` is the `scheme:word-id` wrapper over the session's stable
    /// id — the same ref the resolver accepts back, and what `list --json` exposes.
    #[test]
    fn agentium_uri_is_the_sayable_ref() {
        let s = sess("aaaa-1111", None, "Refactor auth");
        assert_eq!(s.agentium_uri(), crate::wordid::session_ref("aaaa-1111"));
        assert!(s.agentium_uri().starts_with("agentium:"));
        // Round-trips: the URI it renders resolves back to the same session.
        assert_eq!(
            resolve_session(std::slice::from_ref(&s), &s.agentium_uri())
                .unwrap()
                .claude_session_id,
            "aaaa-1111"
        );
    }

    /// A tombstoned session (whose `sess` fixture we mark deleted) that no longer
    /// appears in the live set is still resolvable via the deleted fallback — the
    /// durability the card is about — while a live match always wins over it.
    #[test]
    fn resolve_including_deleted_falls_back() {
        let live = vec![sess("aaaa-1111", None, "Refactor auth")];
        let mut gone = sess("bbbb-2222", Some("cli-old"), "Closed spike");
        gone.status = DELETED_STATUS.to_string();
        let deleted = vec![gone];

        // A live selector resolves against the live set and never reaches deleted.
        assert_eq!(
            resolve_session_including_deleted(&live, &deleted, "aaaa-1111")
                .unwrap()
                .claude_session_id,
            "aaaa-1111"
        );

        // A deleted session's id, cli-id, and word-id all resolve via the fallback,
        // even though it's absent from the live set.
        let words = crate::wordid::encode_session_id("bbbb-2222");
        for sel in ["bbbb-2222", "cli-old", &words, &format!("agentium:{words}")] {
            let s = resolve_session_including_deleted(&live, &deleted, sel).unwrap_or_else(|e| {
                panic!("selector {sel:?} should resolve a deleted session: {e}")
            });
            assert_eq!(s.claude_session_id, "bbbb-2222");
            assert!(s.is_deleted());
        }

        // Missing in both sets reports the live-set error, not the deleted one.
        let err = resolve_session_including_deleted(&live, &deleted, "zzz").unwrap_err();
        assert!(err.contains("no session matching 'zzz'"), "{err}");
    }

    /// A tool result's raw output round-trips through the note content, so a
    /// remote observer (which reconstructs purely from notes) sees the same
    /// output the live host held instead of just the summary.
    #[test]
    fn tool_result_content_round_trips_output() {
        let encoded = ToolResultContent::encode("exit 0", Some("hello\nworld\n"), None);
        let decoded = ToolResultContent::decode(&encoded);
        assert_eq!(decoded.summary, "exit 0");
        assert_eq!(decoded.output.as_deref(), Some("hello\nworld\n"));

        // No output: encodes without an `output` key, decodes back to None.
        let encoded = ToolResultContent::encode("3 matches", None, None);
        assert!(!encoded.contains("output"), "output key omitted: {encoded}");
        assert_eq!(ToolResultContent::decode(&encoded).output, None);
    }

    /// Pre-encoding notes carried a plain `"tool_name: summary"` content line
    /// (not JSON). Decoding must treat the whole string as the summary so old
    /// sessions keep rendering rather than showing raw text as garbage.
    #[test]
    fn tool_result_content_decodes_legacy_plaintext() {
        let decoded = ToolResultContent::decode("Bash: exit 0");
        assert_eq!(decoded.summary, "Bash: exit 0");
        assert_eq!(decoded.output, None);
    }

    /// An edit's file update round-trips through the note content, so a
    /// reloaded or remote session can render the diff of an edit the CLI
    /// auto-approved (no `permission_request` note carries it). The cached
    /// diff lines are recomputed on decode rather than sent.
    #[test]
    fn tool_result_content_round_trips_file_update() {
        let updates = [
            FileUpdate::new(
                "src/lib.rs".to_string(),
                FileUpdateType::Edit {
                    old_string: "let x = 1;\n".to_string(),
                    new_string: "let x = 2;\n".to_string(),
                },
            ),
            FileUpdate::new(
                "src/new.rs".to_string(),
                FileUpdateType::Write {
                    content: "fn main() {}\n".to_string(),
                },
            ),
        ];
        for update in &updates {
            let encoded = ToolResultContent::encode("lib.rs", None, Some(update));
            let decoded = ToolResultContent::decode(&encoded);
            assert_eq!(decoded.summary, "lib.rs");
            let wire = decoded.file_update.expect("file update survives the wire");
            assert_eq!(wire, update.to_wire());
            let rebuilt = FileUpdate::from(wire);
            assert_eq!(rebuilt.diff_lines().len(), update.diff_lines().len());
        }

        // No file update: the key is omitted, and a pre-field JSON note (just
        // summary + output) decodes with no file update.
        let encoded = ToolResultContent::encode("exit 0", Some("ok"), None);
        assert!(!encoded.contains("file_update"), "key omitted: {encoded}");
        let legacy = ToolResultContent::decode(r#"{"summary":"exit 0","output":"ok"}"#);
        assert_eq!(legacy.output.as_deref(), Some("ok"));
        assert_eq!(legacy.file_update, None);
    }

    /// Loading a `tool_result` note whose content encodes both summary and
    /// output surfaces the output on the reconstructed [`ExecutedTool`] — the
    /// remote-observer path that previously lost all tool output.
    #[tokio::test]
    async fn loads_tool_result_output_from_note() {
        let sk = test_secret_key();
        let session_id = "tool-output-test";
        let content = ToolResultContent::encode("exit 0", Some("build succeeded\n"), None);
        let events = [
            build_1988_event_json(&sk, session_id, "user", "run the build", 1_000, 0, &[]),
            build_1988_event_json(
                &sk,
                session_id,
                "tool_result",
                &content,
                1_001,
                1,
                &[("tool-name", "Bash")],
            ),
        ];

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
        ingest_all(&ndb, &filter, &events).await;

        let txn = Transaction::new(&ndb).unwrap();
        let loaded = load_session_messages(&ndb, &txn, session_id);

        let tool = loaded.messages.iter().find_map(|m| match m {
            Message::ToolResponse(r) => match r.responses() {
                crate::tools::ToolResponses::ExecutedTool(t) => Some(t),
                _ => None,
            },
            _ => None,
        });
        let tool = tool.expect("tool_result note should load as an ExecutedTool");
        assert_eq!(tool.tool_name, "Bash");
        assert_eq!(tool.summary, "exit 0");
        assert_eq!(
            tool.output.as_deref(),
            Some("build succeeded\n"),
            "raw output must survive the note round-trip for remote observers",
        );
    }

    /// Loading a `tool_result` note that carries an edit rebuilds the
    /// [`ExecutedTool`]'s file update, so a reloaded or remote session shows the
    /// diff of an auto-approved edit instead of only its summary.
    #[tokio::test]
    async fn loads_tool_result_file_update_from_note() {
        let sk = test_secret_key();
        let session_id = "tool-edit-test";
        let update = FileUpdate::new(
            "src/lib.rs".to_string(),
            FileUpdateType::Edit {
                old_string: "let x = 1;\n".to_string(),
                new_string: "let x = 2;\n".to_string(),
            },
        );
        let content = ToolResultContent::encode("lib.rs", None, Some(&update));
        let events = [
            build_1988_event_json(&sk, session_id, "user", "bump x", 1_000, 0, &[]),
            build_1988_event_json(
                &sk,
                session_id,
                "tool_result",
                &content,
                1_001,
                1,
                &[("tool-name", "Edit")],
            ),
        ];

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
        ingest_all(&ndb, &filter, &events).await;

        let txn = Transaction::new(&ndb).unwrap();
        let loaded = load_session_messages(&ndb, &txn, session_id);

        let tool = loaded
            .messages
            .iter()
            .find_map(|m| match m {
                Message::ToolResponse(r) => match r.responses() {
                    crate::tools::ToolResponses::ExecutedTool(t) => Some(t),
                    _ => None,
                },
                _ => None,
            })
            .expect("tool_result note should load as an ExecutedTool");
        let file_update = tool
            .file_update
            .as_ref()
            .expect("edit must survive the note round-trip for its diff to render");
        assert_eq!(file_update.file_path, "src/lib.rs");
        assert!(!file_update.diff_lines().is_empty());
    }

    /// A legacy/plaintext `tool_result` note stored its content as
    /// `"{tool_name}: {summary}"`. Since the renderer prepends the tool name
    /// again, the redundant `"Bash: "` prefix must be stripped at render time so
    /// the row reads `"Bash exit 0"`, not the doubled `"Bash Bash: exit 0"`.
    #[tokio::test]
    async fn legacy_tool_result_strips_doubled_tool_name() {
        let sk = test_secret_key();
        let session_id = "legacy-doubled-name";
        let events = [
            build_1988_event_json(&sk, session_id, "user", "run the build", 1_000, 0, &[]),
            // Pre-encoding content: a bare "tool_name: summary" line, not JSON.
            build_1988_event_json(
                &sk,
                session_id,
                "tool_result",
                "Bash: exit 0",
                1_001,
                1,
                &[("tool-name", "Bash")],
            ),
        ];

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
        ingest_all(&ndb, &filter, &events).await;

        let txn = Transaction::new(&ndb).unwrap();
        let loaded = load_session_messages(&ndb, &txn, session_id);

        let tool = loaded
            .messages
            .iter()
            .find_map(|m| match m {
                Message::ToolResponse(r) => match r.responses() {
                    crate::tools::ToolResponses::ExecutedTool(t) => Some(t),
                    _ => None,
                },
                _ => None,
            })
            .expect("tool_result note should load as an ExecutedTool");
        assert_eq!(tool.tool_name, "Bash");
        assert_eq!(
            tool.summary, "exit 0",
            "redundant \"Bash: \" prefix must be stripped so the name isn't doubled",
        );
    }

    /// Load a fresh single-session store from `events` and return the rendered
    /// messages. Test helper for the permission-reply cases below.
    async fn load_events(session_id: &str, events: &[String]) -> Vec<Message> {
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
        ingest_all(&ndb, &filter, events).await;
        let txn = Transaction::new(&ndb).unwrap();
        load_session_messages(&ndb, &txn, session_id).messages
    }

    /// The finished turns a fold of `events` records, after checking the fold
    /// doesn't depend on the order they were ingested.
    async fn load_turns_both_orders(session_id: &str, events: &[String]) -> Vec<TurnSpan> {
        let mut turns = Vec::new();
        for events in [events.to_vec(), events.iter().rev().cloned().collect()] {
            let tmp_dir = TempDir::new().unwrap();
            let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
            let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
            ingest_all(&ndb, &filter, &events).await;
            let txn = Transaction::new(&ndb).unwrap();
            turns.push(load_session_messages(&ndb, &txn, session_id).turns);
        }
        assert_eq!(turns[0], turns[1], "the fold depends on ingestion order");
        turns.swap_remove(0)
    }

    /// A turn-end marker puts its turn's span on the last row shown before it,
    /// so a reload shows each finished turn where it ended. A turn still
    /// running has no marker and no span.
    #[tokio::test]
    async fn turn_end_markers_fold_into_turn_spans() {
        let sk = test_secret_key();
        let sid = "turn-spans";
        let marker = |start: &str, at: u64, seq: u32| {
            build_1988_event_json(
                &sk,
                sid,
                TURN_END_ROLE,
                "",
                at,
                seq,
                &[("turn-start", start)],
            )
        };
        let events = [
            build_1988_event_json(&sk, sid, "user", "go", 1_000, 0, &[]),
            build_1988_event_json(&sk, sid, "assistant", "on it", 1_030, 1, &[]),
            build_1988_event_json(&sk, sid, "assistant", "done", 1_090, 2, &[]),
            marker("1000", 1_095, 3),
            build_1988_event_json(&sk, sid, "user", "next", 1_200, 4, &[]),
            build_1988_event_json(&sk, sid, "assistant", "still going", 1_210, 5, &[]),
        ];
        let turns = load_turns_both_orders(sid, &events).await;
        assert_eq!(
            turns,
            [TurnSpan {
                last_row: 2,
                start: 1_000,
                end: 1_095,
            }]
        );
        assert_eq!(turns[0].duration_secs(), 95);

        // The marker renders no row of its own.
        let messages = load_events(sid, &events).await;
        assert_eq!(messages.len(), 5);
    }

    /// A row built from bare text has no time of its own, rather than the
    /// moment it happened to be built.
    #[test]
    fn a_row_from_bare_text_has_no_time() {
        assert_eq!(AssistantMessage::from_text("hi".into()).sent_at(), None);
        assert_eq!(
            AssistantMessage::from_text("hi".into())
                .with_sent_at(1_700_000_000)
                .sent_at(),
            Some(1_700_000_000)
        );
        assert!(AssistantMessage::new().sent_at().is_some());
    }

    /// A chat shows when each message was sent, so a row restored from a note
    /// carries the note's `created_at`, not the moment it was loaded.
    #[tokio::test]
    async fn loaded_messages_carry_their_note_time() {
        let sk = test_secret_key();
        let sid = "sent-at-session";
        let events = [
            build_1988_event_json(&sk, sid, "user", "hi", 1_700_000_000, 0, &[]),
            build_1988_event_json(&sk, sid, "assistant", "hello", 1_700_000_060, 1, &[]),
        ];
        let messages = load_events(sid, &events).await;
        let user = messages.iter().find_map(|m| match m {
            Message::User(u) => u.sent_at,
            _ => None,
        });
        let assistant = messages.iter().find_map(|m| match m {
            Message::Assistant(a) => a.sent_at(),
            _ => None,
        });
        assert_eq!(user, Some(1_700_000_000));
        assert_eq!(assistant, Some(1_700_000_060));
    }

    fn user_replies(messages: &[Message]) -> Vec<String> {
        messages
            .iter()
            .filter_map(|m| match m {
                Message::User(u) => Some(u.as_str().to_string()),
                _ => None,
            })
            .collect()
    }

    fn subagent_info(
        task_id: &str,
        status: crate::messages::SubagentStatus,
        output: &str,
    ) -> crate::messages::SubagentInfo {
        crate::messages::SubagentInfo {
            status,
            output: output.to_string(),
            background: true,
            ..crate::messages::SubagentInfo::running(task_id, "Find the loader", "Explore")
        }
    }

    /// A subagent's spawned → completed notes collapse into ONE
    /// `Message::Subagent` at the spawn's position carrying the final status
    /// and result, and a failed one carries its error — the builder↔loader
    /// round trip `agentium log` and remote observers depend on
    /// (headway:dave/good-note-salute).
    #[tokio::test]
    async fn subagent_lifecycle_notes_fold_into_one_row() {
        use crate::messages::SubagentStatus;
        use crate::session_events::build_subagent_event;

        let sk = test_secret_key();
        let session_id = "subagent-fold";
        let mut threading = crate::session_events::ThreadingState::new();
        let mut build = |info: &crate::messages::SubagentInfo| {
            build_subagent_event(info, session_id, &mut threading, &sk)
                .unwrap()
                .to_event_json()
        };
        let events = [
            build(&subagent_info("t-ok", SubagentStatus::Running, "")),
            build(&subagent_info("t-bad", SubagentStatus::Running, "")),
            build(&subagent_info(
                "t-ok",
                SubagentStatus::Completed,
                "found it",
            )),
            build(&subagent_info("t-bad", SubagentStatus::Failed, "boom")),
        ];

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
        ingest_all(&ndb, &filter, &events).await;
        let txn = Transaction::new(&ndb).unwrap();
        let loaded = load_session_messages(&ndb, &txn, session_id);

        assert_eq!(loaded.messages.len(), 2, "four notes, two subagents");
        assert_eq!(loaded.orders.len(), 2, "orders stay aligned with messages");
        let rows: Vec<_> = loaded
            .messages
            .iter()
            .map(|m| match m {
                Message::Subagent(s) => (
                    s.task_id.as_str(),
                    s.status,
                    s.output.as_str(),
                    s.subagent_type.as_str(),
                    s.description.as_str(),
                    s.background,
                ),
                other => panic!("expected only subagent rows, got {other:?}"),
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    "t-ok",
                    SubagentStatus::Completed,
                    "found it",
                    "Explore",
                    "Find the loader",
                    true
                ),
                (
                    "t-bad",
                    SubagentStatus::Failed,
                    "boom",
                    "Explore",
                    "Find the loader",
                    true
                ),
            ],
            "rows keep spawn order and take the latest status and output"
        );
    }

    /// A completed subagent's `agent-id` tag and transcript survive the
    /// note round trip and fold onto the row its spawn note made, while the
    /// spawn note, written without either like a note from before they
    /// existed, decodes with none (headway:dave/dance-venture-sure).
    #[tokio::test]
    async fn subagent_agent_id_and_transcript_round_trip() {
        use crate::messages::{SubagentStatus, SubagentTranscript, TranscriptKind};
        use crate::session_events::build_subagent_event;

        let sk = test_secret_key();
        let session_id = "subagent-transcript";
        let mut threading = crate::session_events::ThreadingState::new();
        let spawned = subagent_info("t", SubagentStatus::Running, "");
        let mut done = subagent_info("t", SubagentStatus::Completed, "hello");
        done.agent_id = Some("af234d4591821f8d0".to_string());
        done.transcript
            .push(TranscriptKind::Thinking, "they want a greeting");
        done.transcript
            .push(TranscriptKind::Text, "hello from the subagent");

        let load = |events: Vec<String>| async move {
            let tmp_dir = TempDir::new().unwrap();
            let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
            let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
            ingest_all(&ndb, &filter, &events).await;
            let txn = Transaction::new(&ndb).unwrap();
            let mut loaded = load_session_messages(&ndb, &txn, session_id);
            assert_eq!(loaded.messages.len(), 1, "one subagent row");
            match loaded.messages.remove(0) {
                Message::Subagent(s) => s,
                other => panic!("expected a subagent row, got {other:?}"),
            }
        };
        let spawn_note = build_subagent_event(&spawned, session_id, &mut threading, &sk)
            .unwrap()
            .to_event_json();
        let done_note = build_subagent_event(&done, session_id, &mut threading, &sk)
            .unwrap()
            .to_event_json();

        let row = load(vec![spawn_note.clone()]).await;
        assert_eq!(row.agent_id, None);
        assert_eq!(row.transcript, SubagentTranscript::default());

        let row = load(vec![spawn_note, done_note]).await;
        assert_eq!(row.agent_id.as_deref(), Some("af234d4591821f8d0"));
        assert_eq!(row.transcript, done.transcript);
        assert_eq!(row.output, "hello");
    }

    /// A still-running subagent publishes no output (streamed output never goes
    /// on the wire), and a subagent note without a `task-id` renders nothing.
    /// Build a Dave host's live conversation note, the way the host publishes
    /// it: through [`build_live_event`](crate::session_events::build_live_event).
    fn live_note(
        threading: &mut crate::session_events::ThreadingState,
        session_id: &str,
        role: &str,
        content: &str,
        tags: crate::session_events::LiveEventTags<'_>,
    ) -> String {
        crate::session_events::build_live_event(
            content,
            role,
            session_id,
            None,
            tags,
            threading,
            &test_secret_key(),
        )
        .unwrap()
        .to_event_json()
    }

    /// Load `events` ingested in order and in reverse, asserting the two folds
    /// agree, and return the fold.
    async fn load_both_orders(session_id: &str, events: &[String]) -> Vec<Message> {
        let forward = load_events(session_id, events).await;
        let reversed: Vec<String> = events.iter().rev().cloned().collect();
        let backward = load_events(session_id, &reversed).await;
        assert_eq!(
            view_signature(&forward),
            view_signature(&backward),
            "the fold depends on the order the notes were ingested"
        );
        forward
    }

    /// What a finished tool row shows: the tool, its id and its summary.
    #[derive(Debug, PartialEq, Eq)]
    struct ExecutedRow<'a> {
        tool_name: &'a str,
        tool_use_id: Option<&'a str>,
        summary: &'a str,
    }

    /// The tool, tool id and summary of a finished tool row.
    fn executed(msg: &Message) -> ExecutedRow<'_> {
        let Message::ToolResponse(resp) = msg else {
            panic!("expected a tool row, got {msg:?}");
        };
        let crate::tools::ToolResponses::ExecutedTool(tool) = resp.responses() else {
            panic!("expected an executed tool, got {resp:?}");
        };
        ExecutedRow {
            tool_name: tool.tool_name.as_str(),
            tool_use_id: tool.tool_use_id.as_deref(),
            summary: tool.summary.as_str(),
        }
    }

    /// A Dave `tool_call` and the `tool_result` sharing its tool id are one
    /// row: the result replaces the running row where the call put it, in
    /// either ingestion order.
    #[tokio::test]
    async fn tool_call_and_result_pair_into_one_row() {
        use crate::session_events::{LiveEventTags, ThreadingState};

        let session_id = "tool-pairing";
        let mut threading = ThreadingState::new();
        let call_tags = LiveEventTags {
            tool_id: Some("t1"),
            tool_name: Some("Bash"),
            ..Default::default()
        };
        let events = [
            live_note(
                &mut threading,
                session_id,
                "user",
                "run it",
                LiveEventTags::default(),
            ),
            live_note(
                &mut threading,
                session_id,
                "tool_call",
                "cargo test",
                call_tags,
            ),
            live_note(
                &mut threading,
                session_id,
                "tool_result",
                &ToolResultContent::encode("exit 0", Some("ok"), None),
                call_tags,
            ),
            live_note(
                &mut threading,
                session_id,
                "assistant",
                "tests pass",
                LiveEventTags::default(),
            ),
        ];

        let messages = load_both_orders(session_id, &events).await;
        assert_eq!(
            messages.len(),
            3,
            "call and result are one row: {messages:?}"
        );
        assert!(matches!(messages[0], Message::User(_)));
        assert_eq!(
            executed(&messages[1]),
            ExecutedRow {
                tool_name: "Bash",
                tool_use_id: Some("t1"),
                summary: "exit 0",
            }
        );
        assert!(matches!(messages[2], Message::Assistant(_)));

        // Without its result the call is a running row.
        let messages = load_events(session_id, &events[..2]).await;
        assert!(
            matches!(&messages[1], Message::ToolRunning(r)
                if r.tool_use_id == "t1" && r.tool_name == "Bash" && r.summary == "cargo test"),
            "a call without a result is still running: {messages:?}"
        );
    }

    /// [`message_row`] finds each note's row in its session's fold: its own
    /// row, or for a tool result folded into its call, the call's row. A note
    /// of another kind has none.
    #[tokio::test]
    async fn message_row_finds_each_notes_row() {
        use crate::session_events::{LiveEventTags, ThreadingState};

        let session_id = "message-row";
        let mut threading = ThreadingState::new();
        let call_tags = LiveEventTags {
            tool_id: Some("t1"),
            tool_name: Some("Bash"),
            ..Default::default()
        };
        let note = |threading: &mut ThreadingState, role, content: &str, tags| {
            crate::session_events::build_live_event(
                content,
                role,
                session_id,
                None,
                tags,
                threading,
                &test_secret_key(),
            )
            .unwrap()
        };
        let events = [
            note(&mut threading, "user", "run it", LiveEventTags::default()),
            note(&mut threading, "tool_call", "cargo test", call_tags),
            note(
                &mut threading,
                "tool_result",
                &ToolResultContent::encode("exit 0", Some("ok"), None),
                call_tags,
            ),
            note(
                &mut threading,
                "assistant",
                "tests pass",
                LiveEventTags::default(),
            ),
        ];
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
        let json: Vec<String> = events.iter().map(|e| e.to_event_json()).collect();
        ingest_all(&ndb, &filter, &json).await;

        let txn = Transaction::new(&ndb).unwrap();
        let rows: Vec<Option<usize>> = events
            .iter()
            .map(|e| message_row(&ndb, &txn, &e.note_id))
            .collect();
        assert_eq!(rows, [Some(0), Some(1), Some(1), Some(2)]);
        assert_eq!(message_row(&ndb, &txn, &[7; 32]), None, "not in ndb");
    }

    /// The rows of a fold, for asserting where user messages landed among
    /// the assistant's.
    fn rows(messages: &[Message]) -> Vec<Row> {
        messages
            .iter()
            .map(|m| match m {
                Message::User(u) => row("user", u.as_str()),
                Message::Assistant(a) => row("assistant", a.text()),
                other => panic!("unexpected row {other:?}"),
            })
            .collect()
    }

    /// A queued turn as a host publishes it: "first" is dispatched, "second"
    /// is typed while the reply streams (so it is stamped before the reply
    /// closes), and, when `dispatched`, the host's marker hands it to the
    /// backend after the reply, before the answer to it.
    fn queued_turn(session_id: &str, dispatched: bool) -> Vec<String> {
        use crate::session_events::{build_live_event, LiveEventTags, ThreadingState};

        let mut threading = ThreadingState::new();
        let mut note = |role: &str, content: &str, tags: LiveEventTags<'_>| {
            build_live_event(
                content,
                role,
                session_id,
                None,
                tags,
                &mut threading,
                &test_secret_key(),
            )
            .unwrap()
        };
        let first = note("user", "first", LiveEventTags::default());
        let second = note(
            "user",
            "second",
            LiveEventTags {
                queued: true,
                ..Default::default()
            },
        );
        let reply = note("assistant", "reply to first", LiveEventTags::default());
        let mut events = vec![first, second, reply];
        if dispatched {
            let second_id = events[1].note_id;
            events.push(note(
                DISPATCHED_ROLE,
                "",
                LiveEventTags {
                    refs: Some(&second_id),
                    ..Default::default()
                },
            ));
            events.push(note(
                "assistant",
                "reply to second",
                LiveEventTags::default(),
            ));
        }
        events.iter().map(|e| e.to_event_json()).collect()
    }

    /// A dispatch marker moves its queued user note to where the host
    /// dispatched it (after the reply it was typed during), in any ingestion
    /// order, and the note is no longer queued.
    #[tokio::test]
    async fn dispatch_marker_places_a_queued_user_note() {
        let session_id = "queued-dispatched";
        let messages = load_both_orders(session_id, &queued_turn(session_id, true)).await;
        assert_eq!(
            rows(&messages),
            [
                row("user", "first"),
                row("assistant", "reply to first"),
                row("user", "second"),
                row("assistant", "reply to second"),
            ],
        );
        let Message::User(second) = &messages[2] else {
            unreachable!()
        };
        assert!(!second.queued, "a dispatched note is off the queue");
        assert!(second.note_id.is_some(), "the loader records the note id");
    }

    /// A `user` note another session sent carries that session's ref as its
    /// `from-session` tag, and the fold hands it to the row; a note a person
    /// typed has none.
    #[tokio::test]
    async fn from_session_tag_round_trips_through_the_fold() {
        use crate::session_events::{build_live_event, LiveEventTags, ThreadingState};

        let session_id = "from-session-fold";
        let sender = "agentium:width-useless-choose";
        let mut threading = ThreadingState::new();
        let mut note = |content: &str, tags: LiveEventTags<'_>| {
            build_live_event(
                content,
                "user",
                session_id,
                None,
                tags,
                &mut threading,
                &test_secret_key(),
            )
            .unwrap()
            .to_event_json()
        };
        let events = [
            note("typed", LiveEventTags::default()),
            note(
                "sent",
                LiveEventTags {
                    from_session: Some(sender),
                    ..Default::default()
                },
            ),
        ];
        let messages = load_both_orders(session_id, &events).await;
        let senders: Vec<_> = messages
            .iter()
            .map(|m| match m {
                Message::User(u) => (u.as_str(), u.from_session.as_deref()),
                other => panic!("unexpected row {other:?}"),
            })
            .collect();
        assert_eq!(senders, [("typed", None), ("sent", Some(sender))]);
    }

    /// A note with two dispatch markers (a host redispatching it before its
    /// first marker reached it, say after a restart) stays where the first one
    /// put it, in any ingestion order.
    #[tokio::test]
    async fn a_note_dispatched_twice_keeps_its_first_marker() {
        use crate::session_events::{build_live_event, LiveEventTags, ThreadingState};

        let session_id = "queued-dispatched-twice";
        let mut threading = ThreadingState::new();
        let mut note = |role: &str, content: &str, tags: LiveEventTags<'_>| {
            build_live_event(
                content,
                role,
                session_id,
                None,
                tags,
                &mut threading,
                &test_secret_key(),
            )
            .unwrap()
        };
        let first = note("user", "first", LiveEventTags::default());
        let second = note(
            "user",
            "second",
            LiveEventTags {
                queued: true,
                ..Default::default()
            },
        );
        let marker = || LiveEventTags {
            refs: Some(&second.note_id),
            ..Default::default()
        };
        let events = [
            note("assistant", "reply to first", LiveEventTags::default()),
            note(DISPATCHED_ROLE, "", marker()),
            note("assistant", "reply to second", LiveEventTags::default()),
            note(DISPATCHED_ROLE, "", marker()),
            note("assistant", "and again", LiveEventTags::default()),
        ];
        let events: Vec<String> = [&first, &second]
            .into_iter()
            .chain(&events)
            .map(|e| e.to_event_json())
            .collect();

        let messages = load_both_orders(session_id, &events).await;
        assert_eq!(
            rows(&messages),
            [
                row("user", "first"),
                row("assistant", "reply to first"),
                row("user", "second"),
                row("assistant", "reply to second"),
                row("assistant", "and again"),
            ],
        );
    }

    /// A queued note with no marker yet waits at the tail, the way the host
    /// keeps it trailing its chat until the turn ends.
    #[tokio::test]
    async fn undispatched_queued_note_sits_at_the_tail() {
        let session_id = "queued-waiting";
        let events = queued_turn(session_id, false);
        let messages = load_both_orders(session_id, &events).await;
        assert_eq!(
            rows(&messages),
            [
                row("user", "first"),
                row("assistant", "reply to first"),
                row("user", "second"),
            ],
        );
        assert!(matches!(&messages[2], Message::User(u) if u.queued));

        // Display orders stay ascending, so a follower can still cut the
        // suffix past a cursor; the max order is a note's own, never the tail.
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
        ingest_all(&ndb, &filter, &events).await;
        let txn = Transaction::new(&ndb).unwrap();
        let loaded = load_session_messages(&ndb, &txn, session_id);
        assert!(loaded.orders.is_sorted(), "display orders ascend");
        let max = loaded.max_order.unwrap();
        assert!(
            loaded.orders[2] > max,
            "the queued note sorts past every real order"
        );
        assert_eq!(max, loaded.orders[1], "max_order is the reply's own order");
    }

    /// A load through a key folds only the notes stored by then: a marker
    /// stored later is left out, so its queued note still waits at the tail.
    #[tokio::test]
    async fn load_through_a_key_leaves_out_later_notes() {
        let session_id = "load-through";
        let events = queued_turn(session_id, true);
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&test_secret_key())
            .unwrap()
            .pubkey;
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();

        // first, second, reply to first
        ingest_all(&ndb, &filter, &events[..3]).await;
        let through = {
            let txn = Transaction::new(&ndb).unwrap();
            load_session_messages(&ndb, &txn, session_id)
                .max_key
                .unwrap()
        };
        // the marker, reply to second
        ingest_all(&ndb, &filter, &events[3..]).await;

        let txn = Transaction::new(&ndb).unwrap();
        let loaded = load_session_messages_through(&ndb, &txn, &author, session_id, through);
        assert_eq!(
            rows(&loaded.messages),
            [
                row("user", "first"),
                row("assistant", "reply to first"),
                row("user", "second"),
            ],
        );
        assert!(matches!(&loaded.messages[2], Message::User(u) if u.queued));
        assert_eq!(loaded.max_key, Some(through));

        let everything = load_session_messages_for_author(&ndb, &txn, &author, session_id);
        assert_eq!(everything.messages.len(), 4);
        assert!(everything.max_key > Some(through));
    }

    /// A load through a key also folds a later note the caller has seen, but
    /// that note doesn't move `max_key` past the key: the load read the store
    /// only that far.
    #[tokio::test]
    async fn load_seen_through_folds_a_seen_later_note() {
        let session_id = "load-seen-through";
        let events = queued_turn(session_id, true);
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&test_secret_key())
            .unwrap()
            .pubkey;
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();

        // first, second, reply to first
        ingest_all(&ndb, &filter, &events[..3]).await;
        let through = {
            let txn = Transaction::new(&ndb).unwrap();
            load_session_messages(&ndb, &txn, session_id)
                .max_key
                .unwrap()
        };
        // the marker, reply to second
        ingest_all(&ndb, &filter, &events[3..]).await;

        let id_of = |json: &str| -> [u8; 32] {
            // `["EVENT", {..}]`
            let event: serde_json::Value = serde_json::from_str(json).unwrap();
            hex::decode(event[1]["id"].as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap()
        };
        let (marker, reply) = (id_of(&events[3]), id_of(&events[4]));

        // Seen: the marker, not the reply after it.
        let txn = Transaction::new(&ndb).unwrap();
        let seen = HashSet::from([ndb.get_notekey_by_id(&txn, &marker).unwrap()]);
        let loaded =
            load_session_messages_seen_through(&ndb, &txn, &author, session_id, through, &seen);
        assert_eq!(
            rows(&loaded.messages),
            [
                row("user", "first"),
                row("assistant", "reply to first"),
                row("user", "second"),
            ],
        );
        assert!(
            matches!(&loaded.messages[2], Message::User(u) if !u.queued),
            "the seen marker placed the queued note"
        );
        assert!(loaded.note_ids.contains(&marker));
        assert!(!loaded.note_ids.contains(&reply));
        assert_eq!(loaded.max_key, Some(through));
    }

    /// An untagged user note keeps its own order even mid-turn, as every note
    /// published before the `queued` tag existed does.
    #[tokio::test]
    async fn legacy_user_note_keeps_its_own_order() {
        let sk = test_secret_key();
        let session_id = "legacy-user";
        let events = [
            build_1988_event_json(&sk, session_id, "user", "first", 1000, 0, &[]),
            build_1988_event_json(&sk, session_id, "user", "second", 1001, 1, &[]),
            build_1988_event_json(&sk, session_id, "assistant", "reply", 1002, 2, &[]),
        ];
        let messages = load_both_orders(session_id, &events).await;
        assert_eq!(
            rows(&messages),
            [
                row("user", "first"),
                row("user", "second"),
                row("assistant", "reply"),
            ],
        );
    }

    /// A `tool_call` that is not a Dave host's (converted from a JSONL
    /// transcript) or carries no tool id (published before calls did) keeps
    /// rendering as assistant text, so old sessions look as they did.
    #[tokio::test]
    async fn legacy_tool_call_renders_as_assistant_text() {
        let sk = test_secret_key();
        let session_id = "legacy-tool-call";
        let events = [
            build_1988_event_json(
                &sk,
                session_id,
                "tool_call",
                "converted call",
                1000,
                0,
                &[("source", "claude-code"), ("tool-id", "t1")],
            ),
            build_1988_event_json(
                &sk,
                session_id,
                "tool_call",
                "idless call",
                1001,
                1,
                &[("source", LIVE_EVENT_SOURCE)],
            ),
            build_1988_event_json(&sk, session_id, "tool_call", "bare call", 1002, 2, &[]),
        ];

        let messages = load_events(session_id, &events).await;
        let texts: Vec<&str> = messages
            .iter()
            .map(|m| match m {
                Message::Assistant(a) => a.text(),
                other => panic!("expected assistant text, got {other:?}"),
            })
            .collect();
        assert_eq!(texts, ["converted call", "idless call", "bare call"]);
    }

    /// `error`, `system` and `todo` notes render as the rows the host shows for
    /// them; a `todo` whose content isn't JSON is skipped rather than shown as
    /// an empty list.
    #[tokio::test]
    async fn error_system_and_todo_roles_render() {
        let sk = test_secret_key();
        let session_id = "notice-roles";
        let todos = r#"{"todos":[{"content":"write it","status":"in_progress"}]}"#;
        let events = [
            build_1988_event_json(&sk, session_id, "system", "cwd set", 1000, 0, &[]),
            build_1988_event_json(&sk, session_id, "todo", todos, 1001, 1, &[]),
            build_1988_event_json(&sk, session_id, "todo", "{not json", 1002, 2, &[]),
            build_1988_event_json(&sk, session_id, "error", "rate limited", 1003, 3, &[]),
        ];

        let messages = load_events(session_id, &events).await;
        assert_eq!(
            messages.len(),
            3,
            "the unparseable todo is skipped: {messages:?}"
        );
        assert!(matches!(&messages[0], Message::System(t) if t.text() == "cwd set"));
        let Message::TodoUpdate(list) = &messages[1] else {
            panic!("expected a todo row, got {:?}", messages[1]);
        };
        assert_eq!(list["todos"][0]["content"], "write it");
        assert!(matches!(&messages[2], Message::Error(e) if e == "rate limited"));
    }

    /// A `tool_result` with a `parent-task` tag nests in that subagent's row,
    /// the way the host folds it live. One whose subagent isn't shown is
    /// appended top-level, as the host does too.
    #[tokio::test]
    async fn parent_task_result_nests_under_its_subagent() {
        use crate::messages::SubagentStatus;
        use crate::session_events::{build_subagent_event, LiveEventTags, ThreadingState};

        let sk = test_secret_key();
        let session_id = "subagent-tools";
        let mut threading = ThreadingState::new();
        let spawned = build_subagent_event(
            &subagent_info("s1", SubagentStatus::Running, ""),
            session_id,
            &mut threading,
            &sk,
        )
        .unwrap()
        .to_event_json();
        let nested = live_note(
            &mut threading,
            session_id,
            "tool_result",
            &ToolResultContent::encode("3 matches", None, None),
            LiveEventTags {
                tool_id: Some("g1"),
                tool_name: Some("Grep"),
                parent_task: Some("s1"),
                ..Default::default()
            },
        );
        let orphan = live_note(
            &mut threading,
            session_id,
            "tool_result",
            &ToolResultContent::encode("src/lib.rs", None, None),
            LiveEventTags {
                tool_id: Some("r1"),
                tool_name: Some("Read"),
                parent_task: Some("not-shown"),
                ..Default::default()
            },
        );
        let completed = build_subagent_event(
            &subagent_info("s1", SubagentStatus::Completed, "found it"),
            session_id,
            &mut threading,
            &sk,
        )
        .unwrap()
        .to_event_json();

        let messages = load_both_orders(session_id, &[spawned, nested, orphan, completed]).await;
        assert_eq!(messages.len(), 2, "{messages:?}");
        let Message::Subagent(subagent) = &messages[0] else {
            panic!("expected the subagent row first, got {:?}", messages[0]);
        };
        assert_eq!(subagent.status, SubagentStatus::Completed);
        let nested: Vec<_> = subagent
            .tool_results
            .iter()
            .map(|t| (t.tool_name.as_str(), t.tool_use_id.as_deref()))
            .collect();
        assert_eq!(nested, [("Grep", Some("g1"))]);
        assert_eq!(
            executed(&messages[1]),
            ExecutedRow {
                tool_name: "Read",
                tool_use_id: Some("r1"),
                summary: "src/lib.rs",
            }
        );
    }

    #[test]
    fn running_subagent_note_has_no_output() {
        use crate::messages::SubagentStatus;
        use crate::session_events::{build_subagent_event, SubagentContent};

        let sk = test_secret_key();
        let mut threading = crate::session_events::ThreadingState::new();
        let evt = build_subagent_event(
            &subagent_info("t", SubagentStatus::Running, "partial stream"),
            "s",
            &mut threading,
            &sk,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&evt.note_json).unwrap();
        let content: SubagentContent =
            serde_json::from_str(v["content"].as_str().unwrap()).unwrap();
        assert_eq!(content.output, None);
        assert_eq!(content.description, "Find the loader");
    }

    /// `pending_permission_requests` lists only the requests no response has
    /// answered, oldest first, carrying each one's wall-clock time and whether
    /// it is a question set a bare approve can't answer.
    #[tokio::test]
    async fn pending_permission_requests_skips_answered_ones() {
        let sk = test_secret_key();
        let session_id = "perm-pending";
        let answered = uuid::Uuid::new_v4().to_string();
        let bash = uuid::Uuid::new_v4().to_string();
        let question = uuid::Uuid::new_v4().to_string();
        let ask = r#"{"tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"Which?","header":"Pick","options":[{"label":"A","description":"a"}],"multiSelect":false}]}}"#;
        let events = [
            build_1988_event_json(
                &sk,
                session_id,
                "permission_request",
                r#"{"tool_name":"Read","tool_input":{}}"#,
                1_000,
                0,
                &[("perm-id", &answered)],
            ),
            build_1988_event_json(
                &sk,
                session_id,
                "permission_response",
                r#"{"decision":"allow","interrupt":false,"auto":false}"#,
                1_001,
                1,
                &[("perm-id", &answered)],
            ),
            build_1988_event_json(
                &sk,
                session_id,
                "permission_request",
                r#"{"tool_name":"Bash","tool_input":{"command":"ls"}}"#,
                1_002,
                2,
                &[("perm-id", &bash)],
            ),
            build_1988_event_json(
                &sk,
                session_id,
                "permission_request",
                ask,
                1_003,
                3,
                &[("perm-id", &question)],
            ),
        ];

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new().kinds([AI_CONVERSATION_KIND as u64]).build();
        ingest_all(&ndb, &filter, &events).await;
        let txn = Transaction::new(&ndb).unwrap();
        let pending = pending_permission_requests(&load_session_messages(&ndb, &txn, session_id));

        assert_eq!(
            pending,
            vec![
                PendingPermission {
                    perm_id: uuid::Uuid::parse_str(&bash).unwrap(),
                    tool_name: "Bash".into(),
                    created_ms: 1_002_000,
                    is_question: false,
                },
                PendingPermission {
                    perm_id: uuid::Uuid::parse_str(&question).unwrap(),
                    tool_name: "AskUserQuestion".into(),
                    created_ms: 1_003_000,
                    is_question: true,
                },
            ],
        );
    }

    /// A permission_response carrying an approve reply message reconstructs as an
    /// inline user message, so a remote observer / local reload sees the record
    /// of what was said — not just the "Allowed" decision on the request row
    /// (headway:dave/provide-measure-expose).
    #[tokio::test]
    async fn loads_permission_allow_reply_from_note() {
        let sk = test_secret_key();
        let session_id = "perm-allow-reply";
        let perm_id = uuid::Uuid::new_v4().to_string();
        let req = r#"{"tool_name":"Bash","tool_input":{"command":"ls"}}"#;
        let resp = r#"{"decision":"allow","message":"go ahead, but be careful","interrupt":false,"auto":false}"#;
        let events = [
            build_1988_event_json(
                &sk,
                session_id,
                "permission_request",
                req,
                1_000,
                0,
                &[("perm-id", &perm_id)],
            ),
            build_1988_event_json(
                &sk,
                session_id,
                "permission_response",
                resp,
                1_001,
                1,
                &[("perm-id", &perm_id)],
            ),
        ];

        let messages = load_events(session_id, &events).await;
        assert_eq!(
            user_replies(&messages),
            vec!["go ahead, but be careful".to_string()],
            "approve reply must render as an inline user message: {messages:?}",
        );
        // The request row still reflects the decision.
        let responded = messages.iter().any(|m| {
            matches!(
                m,
                Message::PermissionRequest(r)
                    if r.response == Some(crate::messages::PermissionResponseType::Allowed)
            )
        });
        assert!(responded, "request row must show Allowed: {messages:?}");
    }

    /// A deny with a genuine user-authored reason renders it; a plain deny whose
    /// reason is the canned placeholder renders nothing (the request row already
    /// shows "Denied"), so the transcript stays free of `"User denied"` noise.
    #[tokio::test]
    async fn permission_deny_reply_renders_only_user_text() {
        let sk = test_secret_key();

        let deny = |message: &str| {
            format!(
                r#"{{"decision":"deny","message":{},"interrupt":false,"auto":false}}"#,
                serde_json::Value::from(message)
            )
        };
        let make_events = |session_id: &str, reason: &str| {
            let perm_id = uuid::Uuid::new_v4().to_string();
            [
                build_1988_event_json(
                    &sk,
                    session_id,
                    "permission_request",
                    r#"{"tool_name":"Bash","tool_input":{"command":"rm -rf /"}}"#,
                    1_000,
                    0,
                    &[("perm-id", &perm_id)],
                ),
                build_1988_event_json(
                    &sk,
                    session_id,
                    "permission_response",
                    &deny(reason),
                    1_001,
                    1,
                    &[("perm-id", &perm_id)],
                ),
            ]
        };

        let custom = make_events("perm-deny-custom", "use ripgrep instead");
        assert_eq!(
            user_replies(&load_events("perm-deny-custom", &custom).await),
            vec!["use ripgrep instead".to_string()],
            "a user-authored deny reason must render inline",
        );

        let placeholder = make_events("perm-deny-plain", crate::messages::DEFAULT_DENY_REASON);
        assert!(
            user_replies(&load_events("perm-deny-plain", &placeholder).await).is_empty(),
            "the canned deny placeholder must not render as a message",
        );
    }

    /// Hand-build a signed kind-31988 session-state event with an explicit
    /// `created_at`, so a test can put several sessions in the same second.
    fn build_31988_event_json(
        sk: &[u8; 32],
        session_id: &str,
        hostname: &str,
        cwd: &str,
        created_at: u64,
    ) -> String {
        crate::session_events::build_session_state_event(
            &SessionState {
                claude_session_id: session_id.to_string(),
                title: "t".into(),
                cwd: cwd.to_string(),
                status: "idle".into(),
                hostname: hostname.to_string(),
                home_dir: "/home/u".into(),
                backend: Some("claude".into()),
                permission_mode: Some("default".into()),
                created_at: created_at,
                ..Default::default()
            },
            sk,
        )
        .unwrap()
        .to_event_json()
    }

    /// The session list is a total order, so a same-second batch cannot fall
    /// back to the loader's bag order.
    ///
    /// `query_replaceable_filtered` drains a `HashMap`, whose `RandomState` is
    /// re-seeded per map instance — so the order it hands back is randomized per
    /// run, and anything downstream that ties on the whole-second `created_at`
    /// shuffles between invocations. Four of these six sessions share one
    /// second; asserting the *exact* expected sequence (newest first, then
    /// session id ascending) pins the tiebreak, which a "load it twice and
    /// compare" probe would only catch probabilistically.
    #[tokio::test]
    async fn same_second_sessions_order_by_session_id() {
        let sk = test_secret_key();
        let dir = TempDir::new().unwrap();
        let ndb = Ndb::new(dir.path().to_str().unwrap(), &test_config()).unwrap();

        // Deliberately ingested out of order, and not in id order within the
        // tied second, so neither ingestion order nor insertion order can pass
        // the assertion by accident.
        let events = vec![
            build_31988_event_json(&sk, "sess-c", "h1", "/tmp", 2000),
            build_31988_event_json(&sk, "sess-f", "h2", "/tmp", 1000),
            build_31988_event_json(&sk, "sess-a", "h1", "/tmp", 2000),
            build_31988_event_json(&sk, "sess-e", "h2", "/tmp", 3000),
            build_31988_event_json(&sk, "sess-d", "h1", "/tmp", 2000),
            build_31988_event_json(&sk, "sess-b", "h2", "/tmp", 2000),
        ];
        let filter = Filter::new()
            .kinds([crate::session_events::AI_SESSION_STATE_KIND as u64])
            .build();
        ingest_all(&ndb, &filter, &events).await;

        let txn = Transaction::new(&ndb).unwrap();
        let ids: Vec<String> = load_session_states(&ndb, &txn)
            .into_iter()
            .map(|s| s.claude_session_id)
            .collect();

        assert_eq!(
            ids,
            vec![
                // created_at 3000
                "sess-e", // created_at 2000, id-ascending
                "sess-a", "sess-b", "sess-c", "sess-d", // created_at 1000
                "sess-f",
            ],
            "newest first, with the session id breaking the same-second tie",
        );
    }

    /// The tiebreak has to survive a *merged* list too: concatenating two
    /// ordered loads is not itself ordered, which is why `agentium list --all`
    /// re-sorts rather than trusting the loads it glues together.
    #[test]
    fn sort_sessions_orders_a_merged_list() {
        let mk = |id: &str, created_at: u64| SessionState {
            conversation: None,
            model: None,
            claude_session_id: id.to_string(),
            title: String::new(),
            custom_title: None,
            cwd: String::new(),
            status: String::new(),
            indicator: None,
            hostname: String::new(),
            home_dir: String::new(),
            backend: None,
            permission_mode: None,
            created_at,
            cli_session_id: None,
            spawn_id: None,
            issue_url: None,
            project: None,
            project_root: None,
            parent_session: None,
            relation: Default::default(),
            profile: None,
            agent_spec: None,
            spec_overrides: Default::default(),
            containment: None,
        };

        // Two individually-ordered lists, as the live and deleted loads arrive.
        let mut merged = vec![mk("live-b", 20), mk("live-c", 10)];
        merged.extend([mk("del-a", 20), mk("del-d", 10)]);
        sort_sessions(&mut merged);

        let ids: Vec<&str> = merged
            .iter()
            .map(|s| s.claude_session_id.as_str())
            .collect();
        // The two lists interleave: within each second the id decides, so a
        // deleted row can sort above a live one. That is exactly why the merge
        // has to be re-sorted rather than concatenated.
        assert_eq!(ids, vec!["del-a", "live-b", "del-d", "live-c"]);
    }

    /// A same-second tie at the per-host cap must not change *which* recent
    /// paths survive.
    ///
    /// `load_recent_paths_by_host` dedupes cwds and keeps only the newest
    /// MAX_RECENT_PER_HOST (10) per host. Ordering on the whole-second
    /// `created_at` alone left same-second rows in `query_replaceable_filtered`'s
    /// randomized bag order, so a tie straddling that cap silently swapped
    /// entries in and out of the directory picker between launches. Twelve
    /// sessions share one second here, so the cap cuts straight through the tie.
    #[tokio::test]
    async fn same_second_recent_paths_survive_the_cap_deterministically() {
        let sk = test_secret_key();
        let dir = TempDir::new().unwrap();
        let ndb = Ndb::new(dir.path().to_str().unwrap(), &test_config()).unwrap();

        // Ingested in reverse so neither ingestion nor insertion order can pass
        // the assertion by accident.
        let mut events = Vec::new();
        for i in (0..12).rev() {
            events.push(build_31988_event_json(
                &sk,
                &format!("cap-{i:02}"),
                "h1",
                &format!("/proj/{i:02}"),
                5000,
            ));
        }
        let filter = Filter::new()
            .kinds([crate::session_events::AI_SESSION_STATE_KIND as u64])
            .build();
        ingest_all(&ndb, &filter, &events).await;

        let txn = Transaction::new(&ndb).unwrap();
        let paths = load_recent_paths_by_host_with_author(&ndb, &txn, None);

        let kept: Vec<String> = paths["h1"]
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            kept,
            (0..10).map(|i| format!("/proj/{i:02}")).collect::<Vec<_>>(),
            "the cwd tiebreak decides which ten paths clear the cap",
        );
    }

    /// [`SessionState::build_event`] and [`SessionState::from_note`] are exact
    /// inverses: a state with every optional field set survives the trip through
    /// a signed kind-31988 note unchanged. A field the builder forgets to write
    /// (or the parser to read) comes back `None` and fails here.
    #[tokio::test]
    async fn session_state_round_trips_through_its_note() {
        let sk = test_secret_key();
        let dir = TempDir::new().unwrap();
        let ndb = Ndb::new(dir.path().to_str().unwrap(), &test_config()).unwrap();

        let state = SessionState {
            conversation: Some("triage:ext/chat:alice".to_string()),
            model: Some("sonnet".to_string()),
            claude_session_id: "round-trip".to_string(),
            title: "derived".to_string(),
            custom_title: Some("custom".to_string()),
            cwd: "/home/u/proj".to_string(),
            status: "working".to_string(),
            indicator: Some("needs_input".to_string()),
            hostname: "host".to_string(),
            home_dir: "/home/u".to_string(),
            backend: Some("claude".to_string()),
            permission_mode: Some("plan".to_string()),
            created_at: 1_770_000_000,
            cli_session_id: Some("cli-1".to_string()),
            spawn_id: Some("spawn-1".to_string()),
            issue_url: Some("headway:dave/some-card".to_string()),
            project: Some("proj".to_string()),
            project_root: Some("/home/u/proj".to_string()),
            parent_session: Some("agentium:parent-ref-here".to_string()),
            relation: crate::session_events::SessionRelation::Successor,
            profile: Some("hydra".to_string()),
            agent_spec: Some("butler".to_string()),
            spec_overrides: Default::default(),
            containment: Some(crate::agent_spec::Containment::Host),
        };
        let event = state.build_event(&sk).unwrap().to_event_json();
        let filter = Filter::new()
            .kinds([crate::session_events::AI_SESSION_STATE_KIND as u64])
            .build();
        ingest_all(&ndb, &filter, &[event]).await;

        let txn = Transaction::new(&ndb).unwrap();
        let results = ndb.query(&txn, &[filter], 1).unwrap();
        let note = &results.first().expect("the state landed").note;
        let parsed = SessionState::from_note(note, None).expect("parses");

        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            serde_json::to_value(&state).unwrap(),
        );
    }

    /// A `containment` spelling this build doesn't know reads as unknown
    /// (`None`), never as some default containment, and a state with none
    /// writes no tag.
    #[tokio::test]
    async fn an_unknown_containment_reads_as_none() {
        let sk = test_secret_key();
        let dir = TempDir::new().unwrap();
        let ndb = Ndb::new(dir.path().to_str().unwrap(), &test_config()).unwrap();

        let state = SessionState {
            claude_session_id: "plain".to_string(),
            ..Default::default()
        };
        let plain = state.build_event(&sk).unwrap().to_event_json();
        assert!(
            !plain.contains("\"containment\""),
            "no containment tag on a session under no spec: {plain}"
        );

        let note = NoteBuilder::new()
            .kind(crate::session_events::AI_SESSION_STATE_KIND)
            .content("")
            .options(NoteBuildOptions::default())
            .created_at(1_770_000_000)
            .start_tag()
            .tag_str("d")
            .tag_str("future")
            .start_tag()
            .tag_str(crate::agent_spec::CONTAINMENT_TAG)
            .tag_str("teleported")
            .sign(&sk)
            .build()
            .unwrap();
        let future = format!("[\"EVENT\", {}]", note.json().unwrap());
        let filter = Filter::new()
            .kinds([crate::session_events::AI_SESSION_STATE_KIND as u64])
            .build();
        ingest_all(&ndb, &filter, &[future]).await;

        let txn = Transaction::new(&ndb).unwrap();
        let results = ndb.query(&txn, &[filter], 1).unwrap();
        let note = &results.first().expect("the state landed").note;
        let parsed = SessionState::from_note(note, None).expect("parses");
        assert_eq!(parsed.containment, None);
    }

    /// A state written before backend profiles existed (no `profile` tag)
    /// parses to `profile: None`, so an old session runs on the plain backend
    /// rather than failing as one whose profile is missing.
    #[tokio::test]
    async fn session_state_without_a_profile_tag_has_no_profile() {
        let sk = test_secret_key();
        let dir = TempDir::new().unwrap();
        let ndb = Ndb::new(dir.path().to_str().unwrap(), &test_config()).unwrap();

        let state = SessionState {
            claude_session_id: "no-profile".to_string(),
            status: "idle".to_string(),
            backend: Some("claude".to_string()),
            created_at: 1_770_000_000,
            ..Default::default()
        };
        let event = state.build_event(&sk).unwrap().to_event_json();
        assert!(!event.contains("\"profile\""), "event: {event}");
        let filter = Filter::new()
            .kinds([crate::session_events::AI_SESSION_STATE_KIND as u64])
            .build();
        ingest_all(&ndb, &filter, &[event]).await;

        let txn = Transaction::new(&ndb).unwrap();
        let results = ndb.query(&txn, &[filter], 1).unwrap();
        let note = &results.first().expect("the state landed").note;
        let parsed = SessionState::from_note(note, None).expect("parses");
        assert_eq!(parsed.profile, None);
    }

    /// A kind-31991 upsert of `config` on `host`:`cwd` at `created_at`, as a
    /// client `EVENT` message.
    fn run_config_json(
        config: &crate::config::RunConfig,
        host: &str,
        cwd: &str,
        created_at: u64,
    ) -> String {
        let built = crate::session_events::build_run_config_event_at(
            config,
            cwd,
            host,
            Some(created_at),
            &test_secret_key(),
        )
        .unwrap();
        format!("[\"EVENT\", {}]", built.note_json)
    }

    /// A kind-31991 tombstone for config `id` at `created_at`.
    fn run_config_tombstone_json(id: &str, host: &str, cwd: &str, created_at: u64) -> String {
        let built = crate::session_events::build_run_config_delete_event_at(
            id,
            cwd,
            host,
            Some(created_at),
            &test_secret_key(),
        )
        .unwrap();
        format!("[\"EVENT\", {}]", built.note_json)
    }

    fn run_config(id: &str, name: &str, command: &str) -> crate::config::RunConfig {
        crate::config::RunConfig {
            id: id.to_string(),
            name: name.to_string(),
            command: command.to_string(),
            updated_at: 0,
        }
    }

    /// What the builder writes, the loader reads back: every field, plus the
    /// host and cwd the event is tagged with, with `updated_at` taken from the
    /// revision's `created_at`.
    #[tokio::test]
    async fn run_config_round_trips_through_ndb() {
        let dir = TempDir::new().unwrap();
        let ndb = Ndb::new(dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new()
            .kinds([crate::config::AI_RUN_CONFIG_KIND as u64])
            .build();
        let cfg = run_config("cfg-1", "build", "cargo build --release");
        ingest_all(
            &ndb,
            &filter,
            &[run_config_json(&cfg, "macbook", "/home/u/proj", 4000)],
        )
        .await;

        let txn = Transaction::new(&ndb).unwrap();
        let all = load_all_run_configs_from_ndb(&ndb, &txn, &pubkey_of(&test_secret_key()));
        assert_eq!(
            all,
            vec![HostedRunConfig {
                hostname: "macbook".into(),
                cwd: "/home/u/proj".into(),
                config: crate::config::RunConfig {
                    updated_at: 4000,
                    ..cfg
                },
            }]
        );
    }

    /// The all-hosts loader keeps only each config's newest revision — an edit
    /// replaces, a newer tombstone removes (and an older upsert doesn't bring it
    /// back) — and orders by host, cwd, name. The single-host loader is the same
    /// set narrowed to one host and bucketed by cwd.
    #[tokio::test]
    async fn run_config_loaders_fold_revisions_and_bucket_hosts() {
        let dir = TempDir::new().unwrap();
        let ndb = Ndb::new(dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = Filter::new()
            .kinds([crate::config::AI_RUN_CONFIG_KIND as u64])
            .build();

        // Ingested newest-first where it matters, so arrival order can't pass
        // the revision assertions by accident.
        let events = [
            // Edited: the 2000 revision wins over the 1000 one.
            run_config_json(
                &run_config("edit", "test", "cargo test -q"),
                "mac",
                "/p",
                2000,
            ),
            run_config_json(&run_config("edit", "test", "cargo test"), "mac", "/p", 1000),
            // Deleted: the tombstone is newest, so the config is gone.
            run_config_tombstone_json("gone", "mac", "/p", 3000),
            run_config_json(&run_config("gone", "old", "make"), "mac", "/p", 1000),
            // Same host, other cwd; and another host entirely.
            run_config_json(&run_config("a-run", "run", "cargo run"), "mac", "/p", 1000),
            run_config_json(&run_config("q", "serve", "npm start"), "mac", "/q", 1000),
            run_config_json(&run_config("z", "build", "make"), "linux", "/p", 1000),
        ];
        ingest_all(&ndb, &filter, &events).await;

        let txn = Transaction::new(&ndb).unwrap();
        let author = pubkey_of(&test_secret_key());
        let all = load_all_run_configs_from_ndb(&ndb, &txn, &author);
        let rows: Vec<(&str, &str, &str, &str)> = all
            .iter()
            .map(|h| {
                (
                    h.hostname.as_str(),
                    h.cwd.to_str().unwrap(),
                    h.config.name.as_str(),
                    h.config.command.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("linux", "/p", "build", "make"),
                ("mac", "/p", "run", "cargo run"),
                ("mac", "/p", "test", "cargo test -q"),
                ("mac", "/q", "serve", "npm start"),
            ]
        );

        let mac = load_run_configs_from_ndb(&ndb, &txn, &author, "mac");
        assert_eq!(mac.len(), 2, "two cwds on mac");
        let p: Vec<&str> = mac[std::path::Path::new("/p")]
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(p, vec!["run", "test"], "one host's cwd bucket, by name");
        assert!(load_run_configs_from_ndb(&ndb, &txn, &author, "nope").is_empty());
    }

    /// The motivating profile, with a 64-char hex token: the value shape
    /// nostrdb would store as an id if it were a bare tag element.
    fn hydra_profile() -> crate::config::BackendProfile {
        let mut profile = crate::config::BackendProfile::new("hydra", "Hydra");
        for (name, value) in [
            ("ANTHROPIC_BASE_URL", "https://llm.hydra.host"),
            ("ANTHROPIC_AUTH_TOKEN", HYDRA_TOKEN),
            ("ANTHROPIC_MODEL", "glm-5.3-flash"),
            ("ANTHROPIC_API_KEY", ""),
            ("CLAUDE_CODE_MAX_CONTEXT_TOKENS", "524288"),
        ] {
            profile.env.insert(name.into(), value.into());
        }
        profile.models = vec!["glm-5.3-flash".into(), "qwen3.8-flash-next".into()];
        profile.default_model = Some("glm-5.3-flash".into());
        profile.config_dir = Some("/home/u/.claude-hydra".into());
        profile
    }

    /// Mixed-case hex: nostrdb's hex decode would also lowercase it.
    const HYDRA_TOKEN: &str = "DEADbeef00112233445566778899aabbccddeeff00112233445566778899AABB";

    /// Build -> PNS wrap -> ingest -> load gives back the identical profile,
    /// token included byte for byte, and the envelope on the wire carries none
    /// of the secret.
    #[tokio::test]
    async fn backend_profile_round_trips_through_pns() {
        use crate::test_support::TEST_SECKEY;
        let db = pns_ndb();
        let profile = hydra_profile();
        let built = crate::session_events::build_backend_profile_event_at(
            &profile,
            Some(4000),
            &TEST_SECKEY,
        )
        .unwrap();
        let wrapped = pns_ingest(&db.ndb, &built).await;

        assert!(built.note_json.contains(HYDRA_TOKEN), "inner note has it");
        assert!(!wrapped.contains(HYDRA_TOKEN), "envelope leaks the token");
        assert!(
            !wrapped.contains("llm.hydra.host"),
            "envelope leaks the url"
        );
        let envelope: serde_json::Value = serde_json::from_str(&wrapped).unwrap();
        assert_eq!(envelope["kind"], 1080);

        let txn = Transaction::new(&db.ndb).unwrap();
        let loaded = load_backend_profiles_from_ndb(&db.ndb, &txn, &pubkey_of(&TEST_SECKEY));
        let expected = crate::config::BackendProfile {
            updated_at: 4000,
            ..profile
        };
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded["hydra"], expected);
        assert_eq!(loaded["hydra"].env["ANTHROPIC_AUTH_TOKEN"], HYDRA_TOKEN);
    }

    /// A tombstone newer than the profile removes it; an older one doesn't,
    /// and other slugs are untouched either way.
    #[tokio::test]
    async fn backend_profile_tombstones_apply_by_recency() {
        use crate::session_events::{
            build_backend_profile_delete_event_at, build_backend_profile_event_at,
        };
        use crate::test_support::TEST_SECKEY;
        let db = pns_ndb();
        let mut work = hydra_profile();
        work.slug = "work".into();

        for built in [
            build_backend_profile_event_at(&hydra_profile(), Some(2000), &TEST_SECKEY),
            build_backend_profile_delete_event_at("hydra", Some(3000), &TEST_SECKEY),
            build_backend_profile_delete_event_at("work", Some(1000), &TEST_SECKEY),
            build_backend_profile_event_at(&work, Some(2000), &TEST_SECKEY),
        ] {
            pns_ingest(&db.ndb, &built.unwrap()).await;
        }

        let txn = Transaction::new(&db.ndb).unwrap();
        let loaded = load_backend_profiles_from_ndb(&db.ndb, &txn, &pubkey_of(&TEST_SECKEY));
        assert_eq!(loaded.keys().collect::<Vec<_>>(), ["work"]);
        assert_eq!(loaded["work"].updated_at, 2000);
    }

    /// A kind-31992 note for `slug` carrying `backend` as its `backend` tag,
    /// or no such tag at all, as a build before the tag had values wrote.
    fn profile_note_with_backend(
        slug: &str,
        backend: Option<&str>,
        created_at: u64,
    ) -> crate::session_events::BuiltEvent {
        use crate::config::AI_BACKEND_PROFILE_KIND;
        use crate::session_events::{finalize_built_event, init_note_builder};
        let mut builder = init_note_builder(AI_BACKEND_PROFILE_KIND, "", Some(created_at));
        builder = builder.start_tag().tag_str("d").tag_str(slug);
        if let Some(backend) = backend {
            builder = builder.start_tag().tag_str("backend").tag_str(backend);
        }
        builder = builder
            .start_tag()
            .tag_str("env")
            .tag_str("OPENAI_BASE_URL=https://llm.example/v1");
        finalize_built_event(
            builder,
            &crate::test_support::TEST_SECKEY,
            AI_BACKEND_PROFILE_KIND,
        )
        .unwrap()
    }

    /// Profiles of both backends share the kind and load side by side, each
    /// keeping its backend; a note with no `backend` tag is a Claude profile,
    /// and one naming a backend this build doesn't know is skipped.
    #[tokio::test]
    async fn backend_profiles_load_with_their_backend() {
        use crate::config::{BackendProfile, ProfileBackend};
        use crate::session_events::build_backend_profile_event_at;
        use crate::test_support::TEST_SECKEY;
        let db = pns_ndb();
        let mut local = BackendProfile::for_backend(ProfileBackend::OpenAi, "local", "Local");
        local
            .env
            .insert("OPENAI_BASE_URL".into(), "http://127.0.0.1:8080/v1".into());
        local
            .env
            .insert("OPENAI_API_KEY".into(), HYDRA_TOKEN.into());
        local.default_model = Some("qwen3".into());

        for built in [
            build_backend_profile_event_at(&hydra_profile(), Some(2000), &TEST_SECKEY).unwrap(),
            build_backend_profile_event_at(&local, Some(2000), &TEST_SECKEY).unwrap(),
            profile_note_with_backend("old", None, 2000),
            profile_note_with_backend("future", Some("gemini"), 2000),
        ] {
            pns_ingest(&db.ndb, &built).await;
        }

        let txn = Transaction::new(&db.ndb).unwrap();
        let loaded = load_backend_profiles_from_ndb(&db.ndb, &txn, &pubkey_of(&TEST_SECKEY));
        assert_eq!(loaded.keys().collect::<Vec<_>>(), ["hydra", "local", "old"]);
        assert_eq!(loaded["hydra"].backend, ProfileBackend::Claude);
        assert_eq!(loaded["old"].backend, ProfileBackend::Claude);
        assert_eq!(
            loaded["local"],
            BackendProfile {
                updated_at: 2000,
                ..local
            }
        );
    }

    /// An invalid profile never reaches the wire.
    #[test]
    fn backend_profile_builder_rejects_invalid_names() {
        use crate::test_support::TEST_SECKEY;
        let mut bad_slug = hydra_profile();
        bad_slug.slug = "Hydra".into();
        assert!(
            crate::session_events::build_backend_profile_event(&bad_slug, &TEST_SECKEY).is_err()
        );
        let mut bad_env = hydra_profile();
        bad_env.env.insert("A=B".into(), "x".into());
        assert!(
            crate::session_events::build_backend_profile_event(&bad_env, &TEST_SECKEY).is_err()
        );
    }
}
