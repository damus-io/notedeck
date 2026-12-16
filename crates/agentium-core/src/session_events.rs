//! Convert parsed JSONL lines into kind-1988 nostr events.
//!
//! Each JSONL line becomes one or more nostr events. Assistant messages with
//! mixed content (text + tool_use blocks) are split into separate events.
//! Events are threaded using NIP-10 `e` tags with root/reply markers.

use crate::config::{
    validate_env_name, validate_slug, BackendProfile, ProfileBackend, RunConfig,
    AI_BACKEND_PROFILE_KIND, AI_RUN_CONFIG_KIND,
};
use crate::session_jsonl::{self, ContentBlock, JsonlLine};
use nostrdb::{NoteBuildOptions, NoteBuilder};
use std::collections::HashMap;
use std::path::PathBuf;

/// Nostr event kind for AI conversation notes.
pub const AI_CONVERSATION_KIND: u32 = 1988;

/// Nostr event kind for source-data companion events (archive).
/// Each 1989 event carries the raw JSONL for one line, linked to the
/// corresponding 1988 event via an `e` tag.
pub const AI_SOURCE_DATA_KIND: u32 = 1989;

/// Nostr event kind for AI session state (parameterized replaceable, NIP-33).
/// One live event per session, `d` tag = claude_session_id. nostrdb keeps
/// every version it ingests, not just the newest, so readers pick the latest
/// (`query_replaceable`) and superseded versions stay on disk.
pub const AI_SESSION_STATE_KIND: u32 = 31988;

/// Nostr event kind for AI session commands (parameterized replaceable, NIP-33).
/// Fire-and-forget commands to create sessions on remote hosts.
/// `d` tag = command UUID.
pub const AI_SESSION_COMMAND_KIND: u32 = 31989;

/// Extract the value of a named tag from a note.
pub fn get_tag_value<'a>(note: &'a nostrdb::Note<'a>, tag_name: &str) -> Option<&'a str> {
    for tag in note.tags() {
        if tag.count() < 2 {
            continue;
        }
        let Some(name) = tag.get_str(0) else {
            continue;
        };
        if name != tag_name {
            continue;
        }
        return tag.get_str(1);
    }
    None
}

/// A built nostr event ready for ingestion and relay publishing.
#[derive(Debug)]
pub struct BuiltEvent {
    /// The bare event JSON `{…}` — for relay publishing and ndb ingestion.
    pub note_json: String,
    /// The 32-byte note ID (from the signed event).
    pub note_id: [u8; 32],
    /// The nostr event kind (1988 or 1989).
    pub kind: u32,
}

impl BuiltEvent {
    /// Format as `["EVENT", {…}]` for ndb ingestion via `process_event_with`.
    pub fn to_event_json(&self) -> String {
        format!("[\"EVENT\", {}]", self.note_json)
    }
}

/// The most a wire note's event JSON may be, in bytes.
///
/// It is the plaintext a PNS envelope encrypts with NIP-44. Before C nostrdb
/// 38c407f1b073 ("nip44: pad plaintexts over 32KB the way the spec does"),
/// which this build pins through nostrdb-rs c2f770a85c1d, `unpad` did its
/// padding arithmetic in 16 bits and rejected NIP-44 plaintexts of 32769 to
/// 57344 bytes. Such a note reaches no device still on an older nostrdb: it
/// never indexes there, so no observer, restart or CLI on it sees the note,
/// and a host on it never reconciles the session. Keep every note within this
/// until every device has the fix.
///
/// It bounds the built note, not the payload in it. A payload is JSON-escaped
/// into the note's content and then again into the note, so a newline in tool
/// output costs three bytes here and a quote four.
pub const MAX_WIRE_EVENT_BYTES: usize = 32 * 1024;

/// Build a note whose payload is cut to the largest cap in `0..=max_cap` that
/// keeps it within [`MAX_WIRE_EVENT_BYTES`], or `None` when not even `build(0)`
/// fits.
///
/// `build(cap)` builds the note with its payload cut to `cap` bytes, and the
/// note must not shrink as `cap` grows. `max_cap` is tried first, so a note
/// that fits whole costs one build; otherwise the cap is binary-searched,
/// about fifteen builds. Escaping never makes a payload shorter, so a caller
/// passes at most `payload.len().min(MAX_WIRE_EVENT_BYTES)`.
#[profiling::function]
pub fn build_within_wire_budget(
    max_cap: usize,
    mut build: impl FnMut(usize) -> Result<BuiltEvent, EventBuildError>,
) -> Result<Option<BuiltEvent>, EventBuildError> {
    let fits = |event: &BuiltEvent| event.note_json.len() <= MAX_WIRE_EVENT_BYTES;

    let whole = build(max_cap)?;
    if fits(&whole) {
        return Ok(Some(whole));
    }

    // Every cap below `fit_below` fits and none from `too_big` up does, so the
    // answer is `fit_below - 1` once they meet.
    let (mut fit_below, mut too_big) = (0, max_cap);
    let mut best = None;
    while fit_below < too_big {
        let cap = fit_below + (too_big - fit_below) / 2;
        let event = build(cap)?;
        if fits(&event) {
            best = Some(event);
            fit_below = cap + 1;
        } else {
            too_big = cap;
        }
    }
    Ok(best)
}

/// Wrap an inner event in a kind-1080 PNS envelope for relay publishing.
///
/// The encrypt + sign-1080 construction lives in [`nostrdb_net::pns::wrap`]; this
/// adapts it to agentium's `Result<String, EventBuildError>` by returning the
/// wrapper's event JSON.
pub fn wrap_pns(
    inner_json: &str,
    pns_keys: &nostrdb_net::pns::PnsKeys,
) -> Result<String, EventBuildError> {
    nostrdb_net::pns::wrap(pns_keys, inner_json, now_secs())
        .ok_or_else(|| EventBuildError::Serialize("PNS wrap failed".to_string()))?
        .json()
        .map_err(|e| EventBuildError::Serialize(format!("PNS wrap json: {e}")))
}

/// Maintains threading state across a session's events.
#[derive(Clone)]
pub struct ThreadingState {
    /// Maps JSONL uuid → nostr note ID (32 bytes).
    uuid_to_note_id: HashMap<String, [u8; 32]>,
    /// The note ID of the first event in the session (root).
    root_note_id: Option<[u8; 32]>,
    /// The note ID of the most recently built event.
    last_note_id: Option<[u8; 32]>,
    /// Monotonic sequence counter for unambiguous ordering.
    seq: u32,
    /// Last seen session ID (carried forward for lines that lack it).
    session_id: Option<String>,
    /// Last seen timestamp in seconds (carried forward for lines that lack it).
    last_timestamp: Option<u64>,
    /// Last seen timestamp in milliseconds (carried forward for lines that lack
    /// it). Kept alongside [`last_timestamp`](Self::last_timestamp) so the
    /// sub-second ordering tag stays consistent with the second-resolution
    /// `created_at`.
    last_timestamp_millis: Option<u64>,
}

impl Default for ThreadingState {
    fn default() -> Self {
        Self::new()
    }
}

impl ThreadingState {
    pub fn new() -> Self {
        Self {
            uuid_to_note_id: HashMap::new(),
            root_note_id: None,
            last_note_id: None,
            seq: 0,
            session_id: None,
            last_timestamp: None,
            last_timestamp_millis: None,
        }
    }

    /// The current sequence number.
    pub fn seq(&self) -> u32 {
        self.seq
    }

    /// Update session context from a JSONL line (session_id, timestamp).
    fn update_context(&mut self, line: &JsonlLine) {
        if let Some(sid) = line.session_id() {
            self.session_id = Some(sid.to_string());
        }
        if let Some(ts) = line.timestamp_secs() {
            self.last_timestamp = Some(ts);
        }
        if let Some(ms) = line.timestamp_millis() {
            self.last_timestamp_millis = Some(ms);
        }
    }

    /// Get the session ID for the current line, falling back to the last seen.
    fn session_id_for(&self, line: &JsonlLine) -> Option<String> {
        line.session_id()
            .map(|s| s.to_string())
            .or_else(|| self.session_id.clone())
    }

    /// Get the timestamp for the current line, falling back to the last seen.
    fn timestamp_for(&self, line: &JsonlLine) -> Option<u64> {
        line.timestamp_secs().or(self.last_timestamp)
    }

    /// Get the millisecond timestamp for the current line, falling back to the
    /// last seen. Used to stamp the sub-second ordering tag.
    fn timestamp_millis_for(&self, line: &JsonlLine) -> Option<u64> {
        line.timestamp_millis().or(self.last_timestamp_millis)
    }

    /// Seed threading state from existing events (e.g. loaded from ndb).
    ///
    /// Sets root and last note IDs so that subsequent live events thread
    /// correctly (NIP-10) as replies to the existing conversation. This is now
    /// purely about the reply chain — display order is keyed on wall-clock time
    /// (see [`crate::session_loader::EventOrder`]), so the seeded `seq` no
    /// longer needs to be globally coherent and the counter simply increments
    /// from wherever it is via [`record`](Self::record).
    ///
    /// Safe to call repeatedly, including against a *partial* ndb snapshot
    /// during a fresh resync: `last_note_id` is the loader's most-recent event
    /// by time, and any event this host has already emitted carries a `now`
    /// timestamp that dominates the backfilled history — so a re-seed can never
    /// regress the reply target below a live emit. The conversation root is the
    /// thread's first event and never changes once known, so it is set only
    /// while still unset.
    pub fn seed(&mut self, root_note_id: [u8; 32], last_note_id: [u8; 32]) {
        if self.root_note_id.is_none() {
            self.root_note_id = Some(root_note_id);
        }
        self.last_note_id = Some(last_note_id);
    }

    /// Record a built event's note ID, associated with a JSONL uuid.
    ///
    /// `can_be_root`: if true, this event may become the conversation root.
    /// Metadata events (queue-operation, progress, etc.) should pass false
    /// so they don't become the root of the threading chain.
    pub fn record(&mut self, uuid: Option<&str>, note_id: [u8; 32], can_be_root: bool) {
        if can_be_root && self.root_note_id.is_none() {
            self.root_note_id = Some(note_id);
        }
        if let Some(uuid) = uuid {
            self.uuid_to_note_id.insert(uuid.to_string(), note_id);
        }
        self.last_note_id = Some(note_id);
        self.seq += 1;
    }
}

/// Get the current Unix timestamp in seconds.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The `created_at` for the next kind-31988 state event of a session, kept
/// strictly greater than the last one published for it.
///
/// kind-31988 is a parameterized-replaceable event ordered only by
/// second-resolution `created_at`, so two status transitions within one second
/// would tie and resolve by event id (~random) — letting a stale status win
/// (the "NeedsInput floats to top" regression). Advancing to `last + 1` when
/// wall-clock hasn't ticked guarantees the newest revision always compares
/// newest, in both nostrdb's replaceable resolution and the receive-side
/// `remote_status_ts` guard. Drift above real time is bounded and self-heals
/// once wall-clock passes it.
pub fn next_state_created_at(now: u64, last_published: u64) -> u64 {
    now.max(last_published + 1)
}

/// Get the current Unix timestamp in milliseconds.
///
/// Live events stamp this into the `ms` ordering tag so a turn's burst of
/// events — all sharing one `created_at` second — orders sub-second without
/// leaning on the `seq` counter (see [`crate::session_loader`]).
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Stamp the `ms` sub-second ordering tag (unix milliseconds) when the event's
/// millisecond timestamp is known.
///
/// `created_at` is only second-resolution, so it cannot order the several
/// events a single turn emits within one second. `ms` carries the full
/// millisecond timestamp and is the loader's primary same-second tiebreak,
/// consistent across the archive (`convert`) and live paths because both derive
/// it from the same instant as `created_at`.
fn stamp_ms_tag(builder: NoteBuilder<'_>, timestamp_ms: Option<u64>) -> NoteBuilder<'_> {
    match timestamp_ms {
        Some(ms) => builder.start_tag().tag_str("ms").tag_str(&ms.to_string()),
        None => builder,
    }
}

/// Initialize a NoteBuilder with kind, content, and optional timestamp.
pub(crate) fn init_note_builder(
    kind: u32,
    content: &str,
    timestamp: Option<u64>,
) -> NoteBuilder<'_> {
    let mut builder = NoteBuilder::new()
        .kind(kind)
        .content(content)
        .options(NoteBuildOptions::default());

    if let Some(ts) = timestamp {
        builder = builder.created_at(ts);
    }

    builder
}

/// Sign, build, and serialize a NoteBuilder into a BuiltEvent.
pub(crate) fn finalize_built_event(
    builder: NoteBuilder,
    secret_key: &[u8; 32],
    kind: u32,
) -> Result<BuiltEvent, EventBuildError> {
    let note = builder
        .sign(secret_key)
        .build()
        .ok_or_else(|| EventBuildError::Build("NoteBuilder::build returned None".to_string()))?;

    let note_id: [u8; 32] = *note.id();

    let note_json = note
        .json()
        .map_err(|e| EventBuildError::Serialize(format!("{:?}", e)))?;

    Ok(BuiltEvent {
        note_json,
        note_id,
        kind,
    })
}

/// Whether a role represents a conversation message (not metadata).
pub fn is_conversation_role(role: &str) -> bool {
    matches!(role, "user" | "assistant" | "tool_call" | "tool_result")
}

/// Build nostr events from a single JSONL line.
///
/// Returns one or more events. Assistant messages with mixed content blocks
/// (text + tool_use) are split into multiple events, one per block.
///
/// `secret_key` is the 32-byte secret key for signing events.
pub fn build_events(
    line: &JsonlLine,
    threading: &mut ThreadingState,
    secret_key: &[u8; 32],
) -> Result<Vec<BuiltEvent>, EventBuildError> {
    // Resolve session_id and timestamp with fallback to last seen values,
    // then update context for subsequent lines.
    let session_id = threading.session_id_for(line);
    let timestamp = threading.timestamp_for(line);
    let timestamp_ms = threading.timestamp_millis_for(line);
    threading.update_context(line);

    let msg = line.message();
    let is_assistant = line.line_type() == Some("assistant");

    // Check if this is an assistant message with multiple content blocks
    // that should be split into separate events
    let blocks: Vec<ContentBlock<'_>> = if is_assistant {
        msg.as_ref().map(|m| m.content_blocks()).unwrap_or_default()
    } else {
        vec![]
    };

    let should_split = is_assistant && blocks.len() > 1;

    let mut events = if should_split {
        // Build one event per content block
        let total = blocks.len();
        let mut events = Vec::with_capacity(total);
        for (i, block) in blocks.iter().enumerate() {
            let content = session_jsonl::display_content_for_block(block);
            let role = match block {
                ContentBlock::Text(_) => "assistant",
                ContentBlock::ToolUse { .. } => "tool_call",
                ContentBlock::ToolResult { .. } => "tool_result",
            };
            let tool_id = match block {
                ContentBlock::ToolUse { id, .. } => Some(*id),
                ContentBlock::ToolResult { tool_use_id, .. } => Some(*tool_use_id),
                _ => None,
            };
            let tool_name = match block {
                ContentBlock::ToolUse { name, .. } => Some(*name),
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    // Look up tool name from a prior ToolUse block with matching id
                    blocks.iter().find_map(|b| match b {
                        ContentBlock::ToolUse { id, name, .. } if *id == *tool_use_id => {
                            Some(*name)
                        }
                        _ => None,
                    })
                }
                _ => None,
            };

            let event = build_single_event(
                Some(line),
                &content,
                role,
                "claude-code",
                Some(SplitPart {
                    index: i,
                    total,
                    head: None,
                }),
                &LiveEventTags {
                    tool_id,
                    tool_name,
                    ..Default::default()
                },
                session_id.as_deref(),
                None,
                timestamp,
                timestamp_ms,
                threading,
                secret_key,
            )?;
            threading.record(line.uuid(), event.note_id, is_conversation_role(role));
            events.push(event);
        }
        events
    } else {
        // Single event for the line
        let content = session_jsonl::extract_display_content(line);
        let role = line.role().unwrap_or("unknown");

        // Extract tool_id and tool_name from single-block messages
        let (tool_id, tool_name) = msg
            .as_ref()
            .and_then(|m| {
                let blocks = m.content_blocks();
                if blocks.len() == 1 {
                    match &blocks[0] {
                        ContentBlock::ToolUse { id, name, .. } => {
                            Some((id.to_string(), Some(name.to_string())))
                        }
                        ContentBlock::ToolResult { tool_use_id, .. } => {
                            Some((tool_use_id.to_string(), None))
                        }
                        _ => None,
                    }
                } else {
                    None
                }
            })
            .map_or((None, None), |(id, name)| (Some(id), name));

        let event = build_single_event(
            Some(line),
            &content,
            role,
            "claude-code",
            None,
            &LiveEventTags {
                tool_id: tool_id.as_deref(),
                tool_name: tool_name.as_deref(),
                ..Default::default()
            },
            session_id.as_deref(),
            None,
            timestamp,
            timestamp_ms,
            threading,
            secret_key,
        )?;
        threading.record(line.uuid(), event.note_id, is_conversation_role(role));
        vec![event]
    };

    // Build a kind-1989 source-data companion event linked to the first 1988 event.
    let first_note_id = events[0].note_id;
    let source_data_event = build_source_data_event(
        line,
        &first_note_id,
        threading.seq() - 1,
        session_id.as_deref(),
        timestamp,
        secret_key,
    )?;
    events.push(source_data_event);

    Ok(events)
}

#[derive(Debug)]
pub enum EventBuildError {
    Build(String),
    Serialize(String),
    /// Even with its payload cut to nothing, the note is over
    /// [`MAX_WIRE_EVENT_BYTES`].
    OverWireBudget,
}

impl std::fmt::Display for EventBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EventBuildError::Build(e) => write!(f, "failed to build note: {}", e),
            EventBuildError::Serialize(e) => write!(f, "failed to serialize event: {}", e),
            EventBuildError::OverWireBudget => write!(
                f,
                "note is over the {MAX_WIRE_EVENT_BYTES} byte wire budget with its payload cut"
            ),
        }
    }
}

impl std::error::Error for EventBuildError {}

/// Build a kind-1989 source-data companion event.
///
/// Contains the raw JSONL line and links to the corresponding 1988 event.
/// Does NOT participate in threading (no root/reply, no seq increment).
fn build_source_data_event(
    line: &JsonlLine,
    conversation_note_id: &[u8; 32],
    seq: u32,
    session_id: Option<&str>,
    timestamp: Option<u64>,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    let raw_json = line.to_json();
    let seq_str = seq.to_string();

    let mut builder = init_note_builder(AI_SOURCE_DATA_KIND, "", timestamp);

    // Link to the corresponding 1988 event
    builder = builder
        .start_tag()
        .tag_str("e")
        .tag_id(conversation_note_id);

    if let Some(session_id) = session_id {
        builder = builder.start_tag().tag_str("d").tag_str(session_id);
    }

    // Same seq as the first 1988 event from this line
    builder = builder.start_tag().tag_str("seq").tag_str(&seq_str);

    // The raw JSONL data
    builder = builder
        .start_tag()
        .tag_str("source-data")
        .tag_str(&raw_json);

    finalize_built_event(builder, secret_key, AI_SOURCE_DATA_KIND)
}

/// Build a single kind-1988 nostr event.
///
/// When `line` is provided (archive path), extracts slug, version, model,
/// line_type, and cwd from the JSONL line. When `None` (live path), only
/// uses the explicitly passed parameters.
///
/// `split`: where this event sits when it is one of several built from one
/// message (see [`SplitPart`]).
///
/// `tags`: the optional per-role tags (tool id and name, parent task).
#[allow(clippy::too_many_arguments)]
fn build_single_event(
    line: Option<&JsonlLine>,
    content: &str,
    role: &str,
    source: &str,
    split: Option<SplitPart<'_>>,
    tags: &LiveEventTags<'_>,
    session_id: Option<&str>,
    cwd: Option<&str>,
    timestamp: Option<u64>,
    timestamp_ms: Option<u64>,
    threading: &ThreadingState,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    let mut builder = init_note_builder(AI_CONVERSATION_KIND, content, timestamp);

    // -- Session identity tags --
    if let Some(session_id) = session_id {
        builder = builder.start_tag().tag_str("d").tag_str(session_id);
    }
    if let Some(slug) = line.and_then(|l| l.slug()) {
        builder = builder.start_tag().tag_str("session-slug").tag_str(slug);
    }

    // -- Threading tags (NIP-10) --
    if let Some(root_id) = threading.root_note_id {
        builder = builder
            .start_tag()
            .tag_str("e")
            .tag_id(&root_id)
            .tag_str("")
            .tag_str("root");
    }
    if let Some(reply_id) = threading.last_note_id {
        builder = builder
            .start_tag()
            .tag_str("e")
            .tag_id(&reply_id)
            .tag_str("")
            .tag_str("reply");
    }

    // -- Ordering tags --
    // `ms` (sub-second wall-clock) is the primary same-second tiebreak the
    // loader uses; `seq` is retained as a per-session monotonic index for the
    // JSONL reconstructor and out-of-order detection (see `session_loader`).
    builder = stamp_ms_tag(builder, timestamp_ms);
    let seq_str = threading.seq.to_string();
    builder = builder.start_tag().tag_str("seq").tag_str(&seq_str);

    // -- Message metadata tags --
    builder = builder.start_tag().tag_str("source").tag_str(source);

    if let Some(version) = line.and_then(|l| l.version()) {
        builder = builder
            .start_tag()
            .tag_str("source-version")
            .tag_str(version);
    }

    builder = builder.start_tag().tag_str("role").tag_str(role);

    // Model tag (for assistant messages)
    if let Some(model) = line.and_then(|l| l.message()).and_then(|m| m.model()) {
        builder = builder.start_tag().tag_str("model").tag_str(model);
    }

    if let Some(line_type) = line.and_then(|l| l.line_type()) {
        builder = builder.start_tag().tag_str("turn-type").tag_str(line_type);
    }

    // -- CWD tag --
    let resolved_cwd = cwd.or_else(|| line.and_then(|l| l.cwd()));
    if let Some(cwd) = resolved_cwd {
        builder = builder.start_tag().tag_str("cwd").tag_str(cwd);
    }

    // -- Split tag (for split assistant messages) --
    if let Some(split) = split {
        let split_str = format!("{}/{}", split.index, split.total);
        builder = builder.start_tag().tag_str("split").tag_str(&split_str);
        if let Some(head) = split.head {
            builder = builder
                .start_tag()
                .tag_str("e")
                .tag_id(head)
                .tag_str("")
                .tag_str(SPLIT_MARKER);
        }
    }

    // -- Tool ID tag --
    if let Some(tid) = tags.tool_id {
        builder = builder.start_tag().tag_str("tool-id").tag_str(tid);
    }

    // -- Tool name tag --
    if let Some(tn) = tags.tool_name {
        builder = builder.start_tag().tag_str("tool-name").tag_str(tn);
    }

    // -- Tool description tag --
    if let Some(desc) = tags.tool_desc {
        builder = builder.start_tag().tag_str(TOOL_DESC_TAG).tag_str(desc);
    }

    // -- Tool error tag (a failed tool_result) --
    if tags.tool_error {
        builder = builder.start_tag().tag_str(TOOL_ERROR_TAG).tag_str("true");
    }

    // -- Parent task tag (a subagent-internal tool result) --
    if let Some(task) = tags.parent_task {
        builder = builder.start_tag().tag_str("parent-task").tag_str(task);
    }

    // -- Sender tag (a user note another session sent) --
    if let Some(from) = tags.from_session {
        builder = builder.start_tag().tag_str(FROM_SESSION_TAG).tag_str(from);
    }

    // -- Trigger tag (a user note a per-conversation trigger delivered) --
    if let Some(key) = tags.trigger_key {
        builder = builder.start_tag().tag_str(TRIGGER_KEY_TAG).tag_str(key);
    }

    // -- Queued tag (a user note sent while a turn was in flight) --
    if tags.queued {
        builder = builder.start_tag().tag_str("queued").tag_str("1");
    }

    // -- Referenced note (a dispatch marker's user note) --
    if let Some(id) = tags.refs {
        builder = builder.start_tag().tag_str("e").tag_id(id);
    }

    // -- Turn start (a turn-end marker's span) --
    if let Some(start) = tags.turn_start {
        builder = builder
            .start_tag()
            .tag_str(TURN_START_TAG)
            .tag_str(&start.to_string());
    }

    // -- Discoverability --
    builder = builder.start_tag().tag_str("t").tag_str("ai-conversation");

    finalize_built_event(builder, secret_key, AI_CONVERSATION_KIND)
}

/// The `source` tag of the notes [`build_live_event`] builds: a Dave host's
/// own live events, as opposed to `claude-code` notes converted from a JSONL
/// transcript.
pub const LIVE_EVENT_SOURCE: &str = "notedeck-dave";

/// The optional tags a kind-1988 conversation note carries beside its role.
///
/// Named rather than positional so a call site says which tag each value is,
/// and a new tag is a new field rather than another `None` at every caller.
/// `Default` is a note with none of them (a user or assistant message).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LiveEventTags<'a> {
    /// The tool use id (`tool-id`) a `tool_call` and its `tool_result` share,
    /// so a fold can pair them into one row.
    pub tool_id: Option<&'a str>,
    /// The tool name (`tool-name`), e.g. `"Bash"` or `"Read"`.
    pub tool_name: Option<&'a str>,
    /// The model's one-line account of a tool call ([`TOOL_DESC_TAG`]), on a
    /// `tool_call` and its `tool_result`, from the tool input's `description`.
    pub tool_desc: Option<&'a str>,
    /// Whether a `tool_result` reports a failed call ([`TOOL_ERROR_TAG`]).
    pub tool_error: bool,
    /// The subagent task id (`parent-task`) a subagent-internal `tool_result`
    /// ran under, so a fold nests it in that subagent's row.
    pub parent_task: Option<&'a str>,
    /// A `user` note sent while a turn was in flight (`["queued", "1"]`). It
    /// waits for the turn to end, so a fold shows it at the tail until a
    /// [`DISPATCHED_ROLE`] marker places it (see [`is_queued_note`]).
    pub queued: bool,
    /// The `agentium:` ref of the session that sent a `user` note
    /// ([`FROM_SESSION_TAG`]), when another session sent it rather than a
    /// person typing it (see [`from_session`]).
    pub from_session: Option<&'a str>,
    /// The trigger firing a `user` note delivers ([`TRIGGER_KEY_TAG`]), when
    /// a spec's per-conversation trigger sent it into the conversation's
    /// session rather than a person typing it. It is what tells the trigger
    /// dispatcher the event was already delivered.
    pub trigger_key: Option<&'a str>,
    /// The note this one is about (an unmarked `["e", <id>]`, beside the NIP-10
    /// `root`/`reply` threading tags): a [`DISPATCHED_ROLE`] marker's user note.
    pub refs: Option<&'a [u8; 32]>,
    /// When the turn a [`TURN_END_ROLE`] marker ends started, in unix seconds
    /// ([`TURN_START_TAG`]).
    pub turn_start: Option<u64>,
}

/// The tag carrying a tool call's description, the model's own one-line
/// account of what it does (a Bash call's `description` input), on both its
/// `tool_call` and `tool_result` notes: `["tool-desc", "List the crates"]`.
/// Notes published before it existed have none; a reader falls back to the
/// summary.
pub const TOOL_DESC_TAG: &str = "tool-desc";

/// The tag marking a `tool_result` note whose call failed:
/// `["tool-error", "true"]`. Absent on a call that succeeded and on notes
/// published before failures were recorded, which a reader takes as success.
pub const TOOL_ERROR_TAG: &str = "tool-error";

/// The role of the marker a host publishes when it hands a queued user note to
/// the backend. Its content is empty and its [`LiveEventTags::refs`] names the
/// user note, which a fold then shows at the marker's place in the turn rather
/// than at its own send time (see [`referenced_note_id`]).
pub const DISPATCHED_ROLE: &str = "dispatched";

/// The role of the marker a host publishes when a turn ends. Its content is
/// empty, its `created_at` is when the turn ended and its [`TURN_START_TAG`]
/// when it started, so the one note holds the turn's span. A fold puts the
/// span on the row the marker sorts after, the turn's last (see
/// `session_loader::TurnSpan`). A reader that doesn't know the role renders
/// nothing for it.
pub const TURN_END_ROLE: &str = "turn_end";

/// The tag on a [`TURN_END_ROLE`] marker that says when its turn started, in
/// unix seconds: `["turn-start", "1760380000"]`.
pub const TURN_START_TAG: &str = "turn-start";

/// When the turn a [`TURN_END_ROLE`] marker ends started ([`TURN_START_TAG`]),
/// or `None` for any other note, or one whose tag doesn't parse.
pub fn turn_start(note: &nostrdb::Note) -> Option<u64> {
    get_tag_value(note, TURN_START_TAG)?.parse().ok()
}

/// Whether a `user` note carries the `queued` tag: it was sent while a turn
/// was in flight, so it waits at the tail until its [`DISPATCHED_ROLE`] marker.
pub fn is_queued_note(note: &nostrdb::Note) -> bool {
    get_tag_value(note, "queued") == Some("1")
}

/// The tag naming the session that sent a `user` note: its `agentium:` ref,
/// as `["from-session", "agentium:<word-id>"]`. A note without it was typed by
/// a person.
pub const FROM_SESSION_TAG: &str = "from-session";

/// The `agentium:` ref of the session that sent a `user` note
/// ([`FROM_SESSION_TAG`]), or `None` for a note a person typed.
pub fn from_session<'a>(note: &'a nostrdb::Note<'a>) -> Option<&'a str> {
    get_tag_value(note, FROM_SESSION_TAG)
}

/// The note an unmarked `["e", <id>]` tag refers to ([`LiveEventTags::refs`]).
///
/// NIP-10 threading tags carry a `root`/`reply` marker in their fourth slot
/// and are skipped. The id is read with `get_id` because nostrdb stores a
/// 64-hex tag value as 32 id bytes, which `get_str` does not see.
pub fn referenced_note_id<'a>(note: &'a nostrdb::Note<'a>) -> Option<&'a [u8; 32]> {
    note.tags().iter().find_map(|tag| {
        if tag.count() < 2 || tag.get_str(0) != Some("e") {
            return None;
        }
        if tag.get_str(3).is_some_and(|marker| !marker.is_empty()) {
            return None;
        }
        tag.get_id(1)
    })
}

/// The marker on the `["e", <id>, "", "split"]` tag that every part after the
/// first of a split live message carries, naming the first part (see
/// [`split_head`]).
pub const SPLIT_MARKER: &str = "split";

/// Where a note sits among the notes one message was built into.
///
/// A converted JSONL assistant line puts each content block in a note of its
/// own, `index` of `total`, with no `head`: each part is a message by itself.
/// A live message too big for one note ([`build_live_events`]) is cut into
/// parts whose later ones name their `head`, so a reader joins them back into
/// one message.
#[derive(Clone, Copy)]
struct SplitPart<'a> {
    index: usize,
    total: usize,
    /// The first part's id, on every later part; `None` on the first.
    head: Option<&'a [u8; 32]>,
}

/// The first part of the split message this note continues: the id on its
/// `["e", <id>, "", "split"]` tag. `None` for a note that continues none,
/// the first part itself included.
pub fn split_head<'a>(note: &'a nostrdb::Note<'a>) -> Option<&'a [u8; 32]> {
    note.tags().iter().find_map(|tag| {
        if tag.count() < 4 || tag.get_str(0) != Some("e") {
            return None;
        }
        if tag.get_str(3) != Some(SPLIT_MARKER) {
            return None;
        }
        tag.get_id(1)
    })
}

/// Where a part sits in a message split across notes: part `index` of
/// `total`, from its `["split", "i/n"]` tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitIndex {
    /// This part's position, from 0 for the first part.
    pub index: usize,
    /// How many parts the message was cut into.
    pub total: usize,
}

/// A note's `["split", "i/n"]` tag: it is part `i` of `n`.
pub fn split_index(note: &nostrdb::Note) -> Option<SplitIndex> {
    let (index, total) = get_tag_value(note, "split")?.split_once('/')?;
    Some(SplitIndex {
        index: index.parse().ok()?,
        total: total.parse().ok()?,
    })
}

/// How much bigger than the empty probe [`build_live_events`] measures a part
/// can be besides its content: the digits of its index, total and `seq`, and
/// the `root` and `reply` tags a session's first note lacks but the parts
/// after it have.
const SPLIT_PART_SLACK: usize = 256;

/// The bytes nostrdb's note JSON writes `c` as, inside a string. The
/// characters JSON must escape take a two-byte escape; the rest, other control
/// characters included, are written as they are.
fn wire_escaped_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2,
        _ => c.len_utf8(),
    }
}

/// Cut `content` at char boundaries into pieces that each escape to at most
/// `room` bytes (see [`wire_escaped_len`]). `room` must fit the widest char,
/// four bytes, or a piece could be empty.
fn split_for_wire(content: &str, room: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let (mut start, mut used) = (0, 0);
    for (at, c) in content.char_indices() {
        let cost = wire_escaped_len(c);
        if used + cost > room {
            pieces.push(&content[start..at]);
            (start, used) = (at, 0);
        }
        used += cost;
    }
    pieces.push(&content[start..]);
    pieces
}

/// [`build_live_event`] for a message that may not fit one note: when the note
/// is over [`MAX_WIRE_EVENT_BYTES`], its content is cut into parts that each
/// fit, returned in order, the first part first.
///
/// Every part carries `["split", "i/n"]` and the message's other tags, and
/// every part after the first an `["e", <first part>, "", "split"]` tag, so a
/// reader joins them back into the one message (see [`split_head`]). A device
/// that predates that shows each part as a message of its own, which beats a
/// note it can't decrypt at all. Each part records in `threading`, so the
/// parts reply to each other in turn; nothing is recorded on an error.
pub fn build_live_events(
    content: &str,
    role: &str,
    session_id: &str,
    cwd: Option<&str>,
    tags: LiveEventTags<'_>,
    threading: &mut ThreadingState,
    secret_key: &[u8; 32],
) -> Result<Vec<BuiltEvent>, EventBuildError> {
    // Every part shares one instant; their `seq` orders them.
    let now_ms = now_millis();
    let whole = live_event_at(
        content, role, session_id, cwd, &tags, None, threading, secret_key, now_ms,
    )?;
    if whole.note_json.len() <= MAX_WIRE_EVENT_BYTES {
        threading.record(None, whole.note_id, true);
        return Ok(vec![whole]);
    }

    // A part's note is the note with no content, plus its content escaped.
    let probe_head = [0; 32];
    let probe = SplitPart {
        index: 0,
        total: 0,
        head: Some(&probe_head),
    };
    let empty = live_event_at(
        "",
        role,
        session_id,
        cwd,
        &tags,
        Some(probe),
        threading,
        secret_key,
        now_ms,
    )?;
    let room = MAX_WIRE_EVENT_BYTES
        .checked_sub(empty.note_json.len() + SPLIT_PART_SLACK)
        .filter(|room| *room >= 4)
        .ok_or(EventBuildError::OverWireBudget)?;
    let pieces = split_for_wire(content, room);

    let total = pieces.len();
    let mut parts_threading = threading.clone();
    let mut events: Vec<BuiltEvent> = Vec::with_capacity(total);
    for (index, piece) in pieces.into_iter().enumerate() {
        let split = SplitPart {
            index,
            total,
            head: events.first().map(|head| &head.note_id),
        };
        let event = live_event_at(
            piece,
            role,
            session_id,
            cwd,
            &tags,
            Some(split),
            &parts_threading,
            secret_key,
            now_ms,
        )?;
        // The slack is meant to make this unreachable.
        if event.note_json.len() > MAX_WIRE_EVENT_BYTES {
            return Err(EventBuildError::OverWireBudget);
        }
        parts_threading.record(None, event.note_id, true);
        events.push(event);
    }
    *threading = parts_threading;
    Ok(events)
}

/// Build a kind-1988 event for a live conversation message.
///
/// Unlike `build_events()` which works from JSONL lines, this builds directly
/// from role + content strings. No kind-1989 source-data events are created.
///
/// Calls `threading.record()` internally.
pub fn build_live_event(
    content: &str,
    role: &str,
    session_id: &str,
    cwd: Option<&str>,
    tags: LiveEventTags<'_>,
    threading: &mut ThreadingState,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    build_live_event_at(
        content,
        role,
        session_id,
        cwd,
        tags,
        threading,
        secret_key,
        now_millis(),
    )
}

/// [`build_live_event`] stamped at `at_ms` (unix milliseconds) instead of now:
/// a note from a device whose clock reads `at_ms`, which may run ahead of or
/// behind this one's.
#[allow(clippy::too_many_arguments)]
pub fn build_live_event_at(
    content: &str,
    role: &str,
    session_id: &str,
    cwd: Option<&str>,
    tags: LiveEventTags<'_>,
    threading: &mut ThreadingState,
    secret_key: &[u8; 32],
    at_ms: u64,
) -> Result<BuiltEvent, EventBuildError> {
    let event = live_event_at(
        content, role, session_id, cwd, &tags, None, threading, secret_key, at_ms,
    )?;
    threading.record(None, event.note_id, true);
    Ok(event)
}

/// [`build_live_event`] for a note whose payload can be cut to fit the wire:
/// `content(cap)` is the content with its payload cut to `cap` bytes, and the
/// note keeps the largest cap that fits (see [`build_within_wire_budget`]).
///
/// `None`, with nothing recorded, when not even `content(0)` fits.
#[allow(clippy::too_many_arguments)]
pub fn build_live_event_within(
    max_cap: usize,
    content: impl Fn(usize) -> String,
    role: &str,
    session_id: &str,
    cwd: Option<&str>,
    tags: LiveEventTags<'_>,
    threading: &mut ThreadingState,
    secret_key: &[u8; 32],
) -> Result<Option<BuiltEvent>, EventBuildError> {
    // Every attempt shares one instant, so the kept note's time is the call's.
    let now_ms = now_millis();
    let event = build_within_wire_budget(max_cap, |cap| {
        live_event_at(
            &content(cap),
            role,
            session_id,
            cwd,
            &tags,
            None,
            threading,
            secret_key,
            now_ms,
        )
    })?;
    if let Some(event) = &event {
        threading.record(None, event.note_id, true);
    }
    Ok(event)
}

/// A live conversation note stamped at `now_ms`, without recording it in
/// `threading`.
#[allow(clippy::too_many_arguments)]
fn live_event_at(
    content: &str,
    role: &str,
    session_id: &str,
    cwd: Option<&str>,
    tags: &LiveEventTags<'_>,
    split: Option<SplitPart<'_>>,
    threading: &ThreadingState,
    secret_key: &[u8; 32],
    now_ms: u64,
) -> Result<BuiltEvent, EventBuildError> {
    // One instant for both `created_at` (seconds) and the `ms` ordering tag so
    // they never straddle a second boundary.
    build_single_event(
        None,
        content,
        role,
        LIVE_EVENT_SOURCE,
        split,
        tags,
        Some(session_id),
        cwd,
        Some(now_ms / 1000),
        Some(now_ms),
        threading,
        secret_key,
    )
}

/// Truncate large string values in a tool_input JSON object so that the
/// serialized result fits within `max_bytes`.
///
/// Only modifies top-level string fields in an Object value.  Fields are
/// truncated proportionally based on how much they exceed their share of
/// the budget.  A `"_truncated": true` flag is added when any field is
/// shortened.
fn truncate_tool_input(tool_input: &serde_json::Value, max_bytes: usize) -> serde_json::Value {
    use serde_json::Value;

    let serialized = serde_json::to_string(tool_input).unwrap_or_default();
    if serialized.len() <= max_bytes {
        return tool_input.clone();
    }

    let obj = match tool_input.as_object() {
        Some(o) => o,
        None => return tool_input.clone(),
    };

    // Collect string field names sorted largest-first so we know what to trim
    let mut string_fields: Vec<(&str, usize)> = obj
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.as_str(), s.len())))
        .collect();
    string_fields.sort_by_key(|field| std::cmp::Reverse(field.1));

    if string_fields.is_empty() {
        return tool_input.clone();
    }

    let excess = serialized.len() - max_bytes;
    let suffix = "\n... (truncated)";
    let suffix_len = suffix.len();
    // Safety margin for JSON escaping differences and the added _truncated field
    let trim_target = excess + suffix_len * string_fields.len() + 64;

    // Distribute the trim proportionally among string fields
    let total_string_bytes: usize = string_fields.iter().map(|(_, len)| len).sum();
    let mut trim_amounts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (key, len) in &string_fields {
        let share = (*len as f64 / total_string_bytes as f64 * trim_target as f64).ceil() as usize;
        trim_amounts.insert(key, share.min(*len));
    }

    let mut result = serde_json::Map::new();
    let mut did_truncate = false;
    for (key, val) in obj {
        if let Some(s) = val.as_str() {
            let trim = trim_amounts.get(key.as_str()).copied().unwrap_or(0);
            // A share as big as the field cuts it to nothing but the suffix,
            // rather than keeping it whole: the more that must go, the more
            // goes, which the wire budget's search relies on. A field the
            // suffix would lengthen is left alone.
            let cut = crate::util::floor_char_boundary(s, s.len().saturating_sub(trim));
            if trim > 0 && cut + suffix_len < s.len() {
                let truncated = format!("{}{}", &s[..cut], suffix);
                result.insert(key.clone(), Value::String(truncated));
                did_truncate = true;
            } else {
                result.insert(key.clone(), val.clone());
            }
        } else {
            result.insert(key.clone(), val.clone());
        }
    }

    if did_truncate {
        result.insert("_truncated".to_string(), Value::Bool(true));
    }
    Value::Object(result)
}

/// Build a kind-1988 permission request event.
///
/// Published to relays so remote clients (phone) can see pending permission
/// requests and respond. Tags include `perm-id` (UUID), `tool-name`, and
/// `t: ai-permission` for filtering.
///
/// Large string values in `tool_input` are cut so the note fits
/// [`MAX_WIRE_EVENT_BYTES`]; the local UI keeps the full tool_input. Fails
/// with [`EventBuildError::OverWireBudget`] when the rest of it is too big.
///
/// Participates in threading so that permission events are correctly
/// ordered relative to tool_call / assistant events when reconstructed.
pub fn build_permission_request_event(
    perm_id: &uuid::Uuid,
    tool_name: &str,
    tool_input: &serde_json::Value,
    session_id: &str,
    threading: &mut ThreadingState,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    let now_ms = now_millis();
    let input_len = serde_json::to_string(tool_input).map_or(0, |json| json.len());
    let event = build_within_wire_budget(input_len.min(MAX_WIRE_EVENT_BYTES), |cap| {
        let content = serde_json::json!({
            "tool_name": tool_name,
            "tool_input": truncate_tool_input(tool_input, cap),
        })
        .to_string();
        permission_request_event_at(
            perm_id, tool_name, &content, session_id, threading, secret_key, now_ms,
        )
    })?
    .ok_or(EventBuildError::OverWireBudget)?;
    threading.record(None, event.note_id, false);
    Ok(event)
}

/// A permission request note with `content` already built, stamped at
/// `now_ms`, without recording it in `threading`.
fn permission_request_event_at(
    perm_id: &uuid::Uuid,
    tool_name: &str,
    content: &str,
    session_id: &str,
    threading: &ThreadingState,
    secret_key: &[u8; 32],
    now_ms: u64,
) -> Result<BuiltEvent, EventBuildError> {
    let perm_id_str = perm_id.to_string();

    let mut builder = init_note_builder(AI_CONVERSATION_KIND, content, Some(now_ms / 1000));

    // Session identity
    builder = builder.start_tag().tag_str("d").tag_str(session_id);

    // Ordering tags: `ms` sub-second (primary tiebreak), `seq` monotonic index.
    builder = stamp_ms_tag(builder, Some(now_ms));
    let seq_str = threading.seq.to_string();
    builder = builder.start_tag().tag_str("seq").tag_str(&seq_str);

    // Permission-specific tags
    builder = builder.start_tag().tag_str("perm-id").tag_str(&perm_id_str);
    builder = builder.start_tag().tag_str("tool-name").tag_str(tool_name);
    builder = builder
        .start_tag()
        .tag_str("role")
        .tag_str("permission_request");
    builder = builder
        .start_tag()
        .tag_str("source")
        .tag_str("notedeck-dave");

    // Discoverability
    builder = builder.start_tag().tag_str("t").tag_str("ai-conversation");
    builder = builder.start_tag().tag_str("t").tag_str("ai-permission");

    finalize_built_event(builder, secret_key, AI_CONVERSATION_KIND)
}

/// Build a kind-1988 permission response event.
///
/// Published by remote clients (phone) to allow/deny a permission request.
/// The desktop subscribes for these and routes them through the existing
/// oneshot channel, racing with the local UI.
///
/// Tags include `perm-id` (matching the request), `e` tag linking to the
/// request event, and `t: ai-permission` for filtering.
#[allow(clippy::too_many_arguments)]
pub fn build_permission_response_event(
    perm_id: &uuid::Uuid,
    request_note_id: &[u8; 32],
    allowed: bool,
    message: Option<&str>,
    cancel_turn: bool,
    auto_accepted: bool,
    session_id: &str,
    threading: &mut ThreadingState,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    // Keep the legacy `interrupt` key on the wire for compatibility with
    // sessions that may still decode the earlier payload shape. `auto` records
    // whether the runtime allowlist / Auto Accept All resolved this without a
    // user click, so a remote session rebuilt from ndb can start the responded
    // row expanded for after-the-fact review (see `PermissionRequest`).
    let content = serde_json::json!({
        "decision": if allowed { "allow" } else { "deny" },
        "message": message.unwrap_or(""),
        "interrupt": cancel_turn,
        "auto": auto_accepted,
    })
    .to_string();

    let perm_id_str = perm_id.to_string();

    let now_ms = now_millis();
    let mut builder = init_note_builder(AI_CONVERSATION_KIND, &content, Some(now_ms / 1000));

    // Session identity
    builder = builder.start_tag().tag_str("d").tag_str(session_id);

    // Ordering tags. `ms` (sub-second wall-clock) is the loader's primary
    // same-second tiebreak; `seq` remains a per-session monotonic index. Every
    // kind-1988 conversation event carries a `seq` — see the
    // `no_conversation_event_is_seqless` invariant test.
    builder = stamp_ms_tag(builder, Some(now_ms));
    let seq_str = threading.seq.to_string();
    builder = builder.start_tag().tag_str("seq").tag_str(&seq_str);

    // Link to the request event
    builder = builder.start_tag().tag_str("e").tag_id(request_note_id);

    // Permission-specific tags
    builder = builder.start_tag().tag_str("perm-id").tag_str(&perm_id_str);
    builder = builder
        .start_tag()
        .tag_str("role")
        .tag_str("permission_response");
    builder = builder
        .start_tag()
        .tag_str("source")
        .tag_str("notedeck-dave");

    // Discoverability
    builder = builder.start_tag().tag_str("t").tag_str("ai-conversation");
    builder = builder.start_tag().tag_str("t").tag_str("ai-permission");

    let event = finalize_built_event(builder, secret_key, AI_CONVERSATION_KIND)?;
    threading.record(None, event.note_id, false);
    Ok(event)
}

/// Wire form of a `role=subagent` note's `content`.
///
/// The machine-readable lifecycle (task id, type, status, background) rides in
/// tags so a reader can filter without parsing; the free text lives here.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubagentContent {
    /// What the subagent was asked to do (the Task/Agent `description`).
    pub description: String,
    /// The result text when `completed`, the error text when `failed`; absent
    /// while `running` (streamed output is not published).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// The newest part of the subagent's forwarded text and thinking that fits
    /// the note, oldest first. It is published with each lifecycle note, not
    /// per block, so a chatty subagent costs relays nothing extra; a note
    /// written before transcripts existed has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transcript: Vec<crate::messages::TranscriptRun>,
    /// Whether runs older than `transcript`'s first were left out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transcript_dropped: bool,
}

/// Build a kind-1988 `role=subagent` event for one subagent lifecycle
/// transition (spawned, completed, or failed).
///
/// Each note is self-contained — it repeats the description, type, and
/// background flag — so a reader that only sees the latest note for a
/// `task-id` still has the whole row. Readers take the latest status per
/// `task-id` (see [`session_loader::fold_subagent`](crate::session_loader::fold_subagent)).
/// The output is cut so the note fits [`MAX_WIRE_EVENT_BYTES`] here, so
/// callers can pass the host's full in-memory
/// [`SubagentInfo`](crate::messages::SubagentInfo).
pub fn build_subagent_event(
    info: &crate::messages::SubagentInfo,
    session_id: &str,
    threading: &mut ThreadingState,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    use crate::messages::SubagentStatus;

    let has_output = match info.status {
        SubagentStatus::Running => false,
        SubagentStatus::Completed | SubagentStatus::Failed => true,
    };
    // One cap bounds both the output and the transcript's tail, so the
    // budget search shrinks them together.
    let output_len = if has_output { info.output.len() } else { 0 };
    let max_cap = output_len
        .max(info.transcript.bytes())
        .min(MAX_WIRE_EVENT_BYTES);
    let now_ms = now_millis();
    let event = build_within_wire_budget(max_cap, |cap| {
        let output = has_output.then(|| {
            let end = crate::util::floor_char_boundary(&info.output, cap);
            info.output[..end].to_string()
        });
        let tail = info.transcript.tail(cap);
        let content = serde_json::to_string(&SubagentContent {
            description: info.description.clone(),
            output,
            transcript: tail.runs.cloned().collect(),
            transcript_dropped: tail.dropped,
        })
        .map_err(|e| EventBuildError::Serialize(e.to_string()))?;
        subagent_event_at(info, &content, session_id, threading, secret_key, now_ms)
    })?
    .ok_or(EventBuildError::OverWireBudget)?;
    threading.record(None, event.note_id, false);
    Ok(event)
}

/// A subagent note with `content` already built, stamped at `now_ms`, without
/// recording it in `threading`.
fn subagent_event_at(
    info: &crate::messages::SubagentInfo,
    content: &str,
    session_id: &str,
    threading: &ThreadingState,
    secret_key: &[u8; 32],
    now_ms: u64,
) -> Result<BuiltEvent, EventBuildError> {
    let mut builder = init_note_builder(AI_CONVERSATION_KIND, content, Some(now_ms / 1000));

    // Session identity
    builder = builder.start_tag().tag_str("d").tag_str(session_id);

    // Ordering tags: `ms` sub-second (primary tiebreak), `seq` monotonic index.
    builder = stamp_ms_tag(builder, Some(now_ms));
    let seq_str = threading.seq.to_string();
    builder = builder.start_tag().tag_str("seq").tag_str(&seq_str);

    // Subagent lifecycle tags
    builder = builder.start_tag().tag_str("role").tag_str("subagent");
    builder = builder
        .start_tag()
        .tag_str("task-id")
        .tag_str(&info.task_id);
    builder = builder
        .start_tag()
        .tag_str("subagent-type")
        .tag_str(&info.subagent_type);
    builder = builder
        .start_tag()
        .tag_str("status")
        .tag_str(info.status.as_wire());
    builder = builder
        .start_tag()
        .tag_str("background")
        .tag_str(if info.background { "true" } else { "false" });
    if let Some(agent_id) = &info.agent_id {
        builder = builder.start_tag().tag_str("agent-id").tag_str(agent_id);
    }
    builder = builder
        .start_tag()
        .tag_str("source")
        .tag_str("notedeck-dave");

    // Discoverability
    builder = builder.start_tag().tag_str("t").tag_str("ai-conversation");

    finalize_built_event(builder, secret_key, AI_CONVERSATION_KIND)
}

/// Decode a `role=subagent` note back into the [`SubagentInfo`](crate::messages::SubagentInfo)
/// that [`build_subagent_event`] wrote, or `None` when it lacks a `task-id`.
///
/// An unknown `status` reads as `Running`, and content that isn't
/// [`SubagentContent`] JSON is kept whole as the description. Subagent-internal
/// tool results are not on the wire, so `tool_results` is empty. A note
/// without an `agent-id` tag or a transcript (one written before either
/// existed) decodes with neither.
pub fn decode_subagent_note(note: &nostrdb::Note) -> Option<crate::messages::SubagentInfo> {
    use crate::messages::{SubagentInfo, SubagentStatus, SubagentTranscript};

    // A full literal, not `SubagentInfo::running`: a decoder sets every
    // field, so a field added later must fail to compile here.
    let task_id = get_tag_value(note, "task-id")?.to_string();
    let content = serde_json::from_str::<SubagentContent>(note.content()).unwrap_or_else(|_| {
        SubagentContent {
            description: note.content().to_string(),
            output: None,
            transcript: Vec::new(),
            transcript_dropped: false,
        }
    });
    Some(SubagentInfo {
        task_id,
        description: content.description,
        subagent_type: get_tag_value(note, "subagent-type")
            .unwrap_or("agent")
            .to_string(),
        status: get_tag_value(note, "status")
            .and_then(SubagentStatus::from_wire)
            .unwrap_or(SubagentStatus::Running),
        output: content.output.unwrap_or_default(),
        max_output_size: crate::messages::DEFAULT_MAX_OUTPUT,
        tool_results: Vec::new(),
        background: get_tag_value(note, "background") == Some("true"),
        agent_id: get_tag_value(note, "agent-id").map(str::to_string),
        transcript: SubagentTranscript::from_runs(content.transcript, content.transcript_dropped),
    })
}

/// Decode a permission response from its JSON content string.
///
/// Returns the decision as a `PermissionResponseType` and an optional
/// human-readable message plus whether the denial should interrupt the
/// current turn. Defaults to `Denied`/`false` if the content cannot be
/// parsed or has no `"decision"` field.
/// Decoded fields of a permission-response event's JSON content.
///
/// A named struct rather than a bare tuple because the payload now carries two
/// adjacent booleans (`cancel_turn`, `auto_accepted`) that are easy to transpose
/// positionally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPermissionResponse {
    /// Whether the request was allowed or denied.
    pub response_type: crate::messages::PermissionResponseType,
    /// Optional human-readable message (e.g. the question-set answer payload).
    pub message: Option<String>,
    /// Whether a denial should interrupt the current turn.
    pub cancel_turn: bool,
    /// Whether the runtime allowlist / Auto Accept All resolved this without a
    /// user click. Reconstructs [`PermissionRequest::auto_accepted`] on load.
    pub auto_accepted: bool,
}

pub fn decode_permission_response(content: &str) -> DecodedPermissionResponse {
    use crate::messages::PermissionResponseType;

    let denied = DecodedPermissionResponse {
        response_type: PermissionResponseType::Denied,
        message: None,
        cancel_turn: false,
        auto_accepted: false,
    };

    let Ok(v) = serde_json::from_str::<serde_json::Value>(content) else {
        return denied;
    };

    let allowed = v.get("decision").and_then(|d| d.as_str()).unwrap_or("deny") == "allow";
    let message = v
        .get("message")
        .and_then(|m| m.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let cancel_turn = v
        .get("interrupt")
        .and_then(|i| i.as_bool())
        .unwrap_or(false);
    let auto_accepted = v.get("auto").and_then(|a| a.as_bool()).unwrap_or(false);
    let response_type = if allowed {
        PermissionResponseType::Allowed
    } else {
        PermissionResponseType::Denied
    };
    DecodedPermissionResponse {
        response_type,
        message,
        cancel_turn,
        auto_accepted,
    }
}

/// Build a kind-31988 session state event (parameterized replaceable).
///
/// Published on every status change so remote clients and startup restore
/// can discover active sessions. nostrdb does not replace older versions with
/// the same (kind, pubkey, d-tag): each publish is one more stored note, so
/// readers must take the newest.
///
/// Every tag reads from a field of `state`, which is what makes
/// [`SessionState::from_note`] its exact inverse: a field added to
/// [`SessionState`] is a field this function can't forget, unlike the run of
/// positional arguments it used to take, which stranded fields more than once.
/// [`SessionState::build_event`] is the usual way in.
///
/// `state.created_at` is supplied by the caller (rather than stamped internally)
/// so it can be kept **strictly monotonic per session** — see
/// [`next_state_created_at`]. Both nostrdb's replaceable resolution and the
/// receive-side `remote_status_ts` guard key on this second-resolution
/// timestamp; if two status transitions shared a second the tie was broken by
/// event id (~random), so a stale status could win and the session would stick
/// (e.g. `NeedsInput` floating to the top of the sidebar). Monotonic
/// `created_at` makes the latest revision always compare newest.
///
/// [`SessionState`]: crate::session_loader::SessionState
/// [`SessionState::from_note`]: crate::session_loader::SessionState::from_note
/// [`SessionState::build_event`]: crate::session_loader::SessionState::build_event
pub fn build_session_state_event(
    state: &crate::session_loader::SessionState,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    let event_session_id = state.claude_session_id.as_str();
    let custom_title = state.custom_title.as_deref();
    let indicator = state.indicator.as_deref();
    let backend = state.backend.as_deref().unwrap_or_default();
    let permission_mode = state.permission_mode.as_deref().unwrap_or("default");
    let cli_session_id = state.cli_session_id.as_deref();
    let spawn_id = state.spawn_id.as_deref();
    let issue_url = state.issue_url.as_deref();
    let project = state.project.as_deref();
    let project_root = state.project_root.as_deref();
    let title = state.title.as_str();
    let cwd = state.cwd.as_str();
    let status = state.status.as_str();
    let hostname = state.hostname.as_str();
    let home_dir = state.home_dir.as_str();
    let created_at = state.created_at;
    let mut builder = init_note_builder(AI_SESSION_STATE_KIND, "", Some(created_at));

    // Session identity (makes this a parameterized replaceable event)
    builder = builder.start_tag().tag_str("d").tag_str(event_session_id);

    // Session metadata as tags
    builder = builder.start_tag().tag_str("title").tag_str(title);
    if let Some(ct) = custom_title {
        builder = builder.start_tag().tag_str("custom_title").tag_str(ct);
    }
    builder = builder.start_tag().tag_str("cwd").tag_str(cwd);
    builder = builder.start_tag().tag_str("status").tag_str(status);
    if let Some(ind) = indicator {
        builder = builder.start_tag().tag_str("indicator").tag_str(ind);
    }
    builder = builder.start_tag().tag_str("hostname").tag_str(hostname);
    builder = builder.start_tag().tag_str("home_dir").tag_str(home_dir);
    builder = builder.start_tag().tag_str("backend").tag_str(backend);
    builder = builder
        .start_tag()
        .tag_str("permission-mode")
        .tag_str(permission_mode);
    if let Some(model) = state.model.as_deref().filter(|m| !m.is_empty()) {
        builder = builder.start_tag().tag_str("model").tag_str(model);
    }
    // The backend profile's slug only: its env (endpoint, token) stays in the
    // kind-31992 record, so observers see which profile without its secrets.
    if let Some(profile) = state.profile.as_deref().filter(|p| !p.is_empty()) {
        builder = builder.start_tag().tag_str("profile").tag_str(profile);
    }
    // The agent spec's slug only, beside (never in) the `backend` tag: the
    // spec is local config, so an old reader sees a plain OpenAI session.
    if let Some(spec) = state.agent_spec.as_deref().filter(|s| !s.is_empty()) {
        builder = builder
            .start_tag()
            .tag_str(crate::agent_spec::SPEC_TAG)
            .tag_str(spec);
        // What this session changes about the spec, so a restart or another
        // host runs it the way it was spawned.
        builder = state.spec_overrides.write_tags(builder);
    }
    // Where its tools run, as its own tag too: an old reader still sees
    // `backend=openai` and simply doesn't learn whether it was sandboxed.
    if let Some(containment) = state.containment {
        builder = builder
            .start_tag()
            .tag_str(crate::agent_spec::CONTAINMENT_TAG)
            .tag_str(containment.as_str());
    }

    // The trigger conversation this session holds, so a later event of it
    // finds the session on any host and after a restart.
    if let Some(conversation) = state.conversation.as_deref().filter(|c| !c.is_empty()) {
        builder = builder
            .start_tag()
            .tag_str(CONVERSATION_TAG)
            .tag_str(conversation);
    }

    // Real Claude CLI session ID for backend --resume.
    // Empty string means the backend hasn't started yet.
    // Absent (old events) means the d-tag itself is the CLI ID.
    builder = builder
        .start_tag()
        .tag_str("cli_session")
        .tag_str(cli_session_id.unwrap_or(""));

    // Spawn command UUID linking this session to the request that created it.
    if let Some(sid) = spawn_id {
        builder = builder.start_tag().tag_str("spawn_id").tag_str(sid);
    }

    // The issue the session is working (e.g. a `headway:<board>/<word-id>`
    // card), set at spawn time. Stored verbatim; absent when none was given.
    if let Some(url) = issue_url.filter(|u| !u.is_empty()) {
        builder = builder.start_tag().tag_str("issue_url").tag_str(url);
    }

    // Who spawned the session and how it relates to them, copied from its spawn
    // command. Both absent for a session nobody spawned, or spawned unrelated.
    if let Some(parent) = state.parent_session.as_deref().filter(|p| !p.is_empty()) {
        builder = builder
            .start_tag()
            .tag_str("parent-session")
            .tag_str(parent);
    }
    if !state.relation.is_none() {
        builder = builder
            .start_tag()
            .tag_str("relation")
            .tag_str(state.relation.as_str());
    }

    // Project the session's cwd belongs to. `project-root` is the git repo root
    // shared by all its worktrees (the grouping key); `project` is its display
    // slug. Absent on old events — loaders then fall back to deriving a project
    // from the cwd itself. Remote clients (no local git) rely on these tags to
    // group worktrees of one repo together rather than scattering per-cwd.
    if let Some(root) = project_root {
        builder = builder.start_tag().tag_str("project-root").tag_str(root);
    }
    if let Some(slug) = project {
        builder = builder.start_tag().tag_str("project").tag_str(slug);
    }

    // Discoverability
    builder = builder.start_tag().tag_str("t").tag_str("ai-session-state");
    builder = builder.start_tag().tag_str("t").tag_str("ai-conversation");
    builder = builder
        .start_tag()
        .tag_str("source")
        .tag_str("notedeck-dave");

    finalize_built_event(builder, secret_key, AI_SESSION_STATE_KIND)
}

/// Resume parameters for a spawn command that reopens an *existing* session
/// instead of creating a fresh one.
///
/// When present on [`build_spawn_command_event`], the command's `command` tag
/// becomes `"resume_session"` and it carries the target session's stable
/// identity plus the CLI session id needed for `claude --resume`. The host peels
/// these back in `poll_session_command_events` to revive the tombstoned session
/// rather than minting a new one.
pub struct ResumeSpawn<'a> {
    /// The kind-31988 d-tag of the session to revive (its stable Nostr identity,
    /// i.e. the `agentium:` ref). The host reopens *this* session.
    pub target_session_id: &'a str,
    /// The real CLI session id (the `cli_session` tag value) that the backend
    /// feeds to `claude --resume` to reconstruct the conversation.
    pub cli_session_id: &'a str,
}

/// How a spawned session relates to the session that spawned it, recorded on
/// its kind-31989 spawn command and kind-31988 state as a `relation` tag.
///
/// The relation says who the new session's result is for, which is what every
/// view needs to place it: a `Child` reports back to its parent, a `Successor`
/// carries the parent's work on and reports to nobody, and `None` is merely
/// started by it. A parent is never blocked by any of these.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionRelation {
    /// Started by the parent and nothing more (the default).
    #[default]
    None,
    /// Works for the parent and messages its result back to it.
    Child,
    /// Takes the parent's work on, as the next link of a chain.
    Successor,
}

impl SessionRelation {
    /// The tag value naming this relation.
    pub fn as_str(self) -> &'static str {
        match self {
            SessionRelation::None => "none",
            SessionRelation::Child => "child",
            SessionRelation::Successor => "successor",
        }
    }

    /// Read a `relation` tag value. Absent or unknown values read as
    /// [`SessionRelation::None`], so a note from a newer writer naming a relation
    /// this build doesn't know still loads, just unrelated.
    pub fn parse(value: Option<&str>) -> Self {
        match value {
            Some("child") => SessionRelation::Child,
            Some("successor") => SessionRelation::Successor,
            _ => SessionRelation::None,
        }
    }

    /// Whether this is the default, which writers leave off the wire.
    pub fn is_none(self) -> bool {
        self == SessionRelation::None
    }
}

/// The optional, per-spawn fields of a kind-31989 command.
///
/// Grouped into a struct rather than threaded through
/// [`build_spawn_command_event`] as a run of positional `Option<&str>`
/// arguments, so a call site names the field it is setting and adding another
/// one doesn't renumber the rest. Every field is optional and defaults to
/// absent: `SpawnOptions::default()` is a plain spawn that carries none of
/// these tags, and the host falls back to its own defaults for each.
#[derive(Debug, Default, Clone, Copy)]
pub struct SpawnOptions<'a> {
    /// An explicit, sticky session title (`custom_title` tag). `None`/empty lets
    /// the host derive the title from the session's first message.
    pub title: Option<&'a str>,
    /// The session's first `user` message (`prompt` tag), delivered by the host
    /// the moment it materializes the session. `None`/empty leaves the session
    /// idle. Ignored on a resume.
    pub prompt: Option<&'a str>,
    /// The permission mode the session starts in (`permission_mode` tag), as one
    /// of [`PERMISSION_MODES`]. `None`/empty leaves the host's own default in
    /// place — which is what an older host does with the tag regardless, since it
    /// simply doesn't read it.
    ///
    /// Pass a canonical spelling; [`parse_permission_mode`] turns a human's
    /// input into one. Nothing is validated here, so a caller that skips that
    /// step can put an unknown mode on the wire — where a host will ignore it
    /// and keep its default.
    ///
    /// [`PERMISSION_MODES`]: crate::permission_mode::PERMISSION_MODES
    /// [`parse_permission_mode`]: crate::permission_mode::parse_permission_mode
    pub permission_mode: Option<&'a str>,
    /// The model the session's agent starts on (`model` tag), as the backend
    /// names it: an alias the backend resolves (`opus`, `sonnet`) or a full
    /// model id (`claude-opus-5-5`, `gpt-5.3-codex`). Carried verbatim — the
    /// host hands it to the backend the way a `/model` would, so nothing is
    /// validated here. `None`/empty leaves the backend's own default model.
    pub model: Option<&'a str>,
    /// A key identifying this *request* rather than this transmission of it
    /// (`idempotency_key` tag). Two commands carrying the same key are the same
    /// spawn asked for twice, so a host that already materialized one answers
    /// the other with the session it already has instead of creating a second.
    ///
    /// The `spawn_id` cannot serve here: it is minted fresh per invocation
    /// precisely so a caller can correlate *its* request with the kind-31988
    /// state that answers it. A retry therefore carries a new `spawn_id` and,
    /// without this key, is indistinguishable from a deliberate second spawn —
    /// which is how one mistaken retry becomes two agents in one worktree.
    ///
    /// [`spawn_idempotency_key`] derives one from the request's own fields, so an
    /// identical retry produces an identical key with nothing for the caller to
    /// thread through. A caller with a better notion of request identity (a job
    /// id, say) can supply its own. `None`/empty omits the tag, leaving the spawn
    /// with no idempotency at all — which is also what an older host that doesn't
    /// read the tag effectively has.
    pub idempotency_key: Option<&'a str>,
    /// The issue the new session is working (`issue_url` tag), as a URI such as
    /// `headway:<board>/<word-id>`. The host copies it onto the session's
    /// kind-31988 state, so every observer can jump from the session to its
    /// issue. Stored verbatim; `None`/empty links no issue. Ignored on a resume,
    /// which keeps the value its rehydrated state already carries.
    pub issue_url: Option<&'a str>,
    /// The spawner's `agentium:` ref (`parent-session` tag), taken from its
    /// `$AGENTIUM_SESSION`. `None`/empty when a person spawned from a plain
    /// shell. The host copies it onto the new session's kind-31988 state.
    pub parent_session: Option<&'a str>,
    /// How the new session relates to its parent (`relation` tag). The default,
    /// [`SessionRelation::None`], omits the tag.
    pub relation: SessionRelation,
    /// The backend profile (kind-31992 slug, `profile` tag) the new session runs
    /// under, e.g. `hydra`. The host copies it onto the session, and a host
    /// that lacks the profile fails the session's turns rather than running
    /// them on the plain backend. `None`/empty spawns a plain session. Ignored
    /// on a resume, whose rehydrated state already carries its profile.
    pub profile: Option<&'a str>,
    /// The agent spec (its slug, [`SPEC_TAG`](crate::agent_spec::SPEC_TAG)
    /// tag) the new session runs under, e.g. `butler`. The host looks the
    /// slug up among its own specs and runs the session's turns in the native
    /// loop under it, failing them when it has no such spec. `None`/empty
    /// spawns a session under no spec. Ignored on a resume, whose rehydrated
    /// state already carries its spec.
    pub spec: Option<&'a str>,
    /// What the session changes about [`spec`](Self::spec)'s prompt and
    /// budget, for it alone ([`SpecOverrides`](crate::agent_spec::SpecOverrides),
    /// one `spec-*` tag per set field). Its model override is
    /// [`model`](Self::model). Carried only beside a spec; `None` or an
    /// empty set runs the spec as it is.
    pub spec_overrides: Option<&'a crate::agent_spec::SpecOverrides>,
    /// The trigger conversation the new session carries
    /// ([`CONVERSATION_TAG`]): `<spec>:<source>:<meta value>`, for a session
    /// a spec's `session: {per: …}` trigger spawned, so later events of the
    /// same conversation are sent into it. The host copies it onto the
    /// session's kind-31988 state. `None`/empty for every other spawn.
    /// Ignored on a resume, whose rehydrated state already carries it.
    pub conversation: Option<&'a str>,
}

/// How long a host and client treat a spawn's [`idempotency_key`] as still
/// naming a live request, in seconds.
///
/// Idempotency here is *windowed* rather than permanent, because the default key
/// is derived from the request's own fields: spawning "fix the parser" in the
/// same worktree tomorrow is a new piece of work, not a duplicate of today's, and
/// a permanent key would refuse it forever. Ten minutes is far longer than the
/// retry loop this guards — a caller that mis-parses `--json` and immediately
/// re-runs — and far shorter than the gap between two genuinely separate spawns
/// of the same task.
///
/// [`idempotency_key`]: SpawnOptions::idempotency_key
pub const SPAWN_DEDUPE_WINDOW_SECS: u64 = 600;

/// Derive a spawn command's idempotency key from the request itself, so an
/// identical retry carries an identical key.
///
/// The digest covers exactly the fields that decide *what session you get*: the
/// target host, the cwd it runs in, the backend, and each of `opts`' spawn
/// extras (title, first prompt, permission mode, model, issue, profile, spec).
/// Two spawns differing in any of them are different requests and get
/// different keys. The profile and the spec are hashed only when set, so a
/// plain spawn's key is the one it was before either existed; the spec is
/// labelled first, so a spec and a profile of one slug never hash alike.
///
/// [`SpawnOptions::idempotency_key`] itself is excluded — it names the request,
/// so it cannot be an input to its own name. That also makes the function safe to
/// call on the same `opts` you are about to stamp the result onto. The lineage
/// fields ([`SpawnOptions::parent_session`], [`SpawnOptions::relation`]) are
/// excluded too: they say who asked and why, not what session you get, and a
/// retry always repeats them anyway.
///
/// Fields are length-prefixed before hashing so no two distinct field lists can
/// concatenate to the same bytes (`title = "ab"` with no prompt must not collide
/// with `title = "a"`, `prompt = "b"`), and the digest is domain-separated by a
/// version string so a later change to the field set can't be confused with this
/// one. The result is the first 128 bits, hex-encoded — short enough to read in a
/// tag, wide enough that a collision (which would silently swallow an unrelated
/// spawn) is not a practical concern.
pub fn spawn_idempotency_key(
    target_host: &str,
    cwd: &str,
    backend: &str,
    opts: &SpawnOptions<'_>,
) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(b"agentium-spawn-idempotency-v2");
    for field in [
        target_host,
        cwd,
        backend,
        opts.title.unwrap_or(""),
        opts.prompt.unwrap_or(""),
        opts.permission_mode.unwrap_or(""),
        opts.model.unwrap_or(""),
        opts.issue_url.unwrap_or(""),
    ] {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field.as_bytes());
    }
    if let Some(profile) = opts.profile.filter(|p| !p.is_empty()) {
        hasher.update((profile.len() as u64).to_le_bytes());
        hasher.update(profile.as_bytes());
    }
    if let Some(spec) = opts.spec.filter(|s| !s.is_empty()) {
        hasher.update(b"spec");
        hasher.update((spec.len() as u64).to_le_bytes());
        hasher.update(spec.as_bytes());
    }
    // Labelled and hashed only when set, like the spec, so a spawn without
    // overrides keeps the key it had before they existed.
    if let Some(overrides) = opts.spec_overrides.filter(|o| !o.is_empty()) {
        hasher.update(b"spec-overrides");
        for field in [
            overrides.prompt.clone().unwrap_or_default(),
            overrides
                .max_steps
                .map(|n| n.to_string())
                .unwrap_or_default(),
            overrides
                .max_cost_cents
                .map(|n| n.to_string())
                .unwrap_or_default(),
            overrides
                .timeout_secs
                .map(|n| n.to_string())
                .unwrap_or_default(),
        ] {
            hasher.update((field.len() as u64).to_le_bytes());
            hasher.update(field.as_bytes());
        }
    }
    hex::encode(&hasher.finalize()[..16])
}

/// Build a kind-31989 spawn command event.
///
/// This is a fire-and-forget command that tells a remote host to create a
/// session. The target host discovers the command via its ndb subscription,
/// materializes the session locally, and publishes a kind-31988 state event.
///
/// With `resume` = `None` this is a plain spawn (`command = "spawn_session"`,
/// a new session). With `resume` = `Some`, it is a resume command
/// (`command = "resume_session"`) that reopens the session named by
/// [`ResumeSpawn::target_session_id`] — see [`ResumeSpawn`].
///
/// The per-spawn extras ride in `opts` (see [`SpawnOptions`]): a non-empty
/// `title` stamps a `custom_title` tag on the command (mirroring the tag on
/// kind-31988 state), so the host materializes the new session with that value
/// as its `custom_title` and it shows immediately and survives later messages;
/// a non-empty `prompt` stamps a `prompt` tag carrying the session's first
/// `user` message, which the host injects the moment it materializes the
/// session, so delivery never depends on the spawner still waiting — a slow host
/// that answers after the CLI has given up still starts the session with its
/// prompt; a non-empty `permission_mode` stamps a `permission_mode` tag naming
/// the mode the host should start the session in; a non-empty `model` stamps a
/// `model` tag naming the model its backend should start on; a non-empty `idempotency_key`
/// stamps an `idempotency_key` tag naming the *request*, so a host that already
/// materialized a session for that key answers with it rather than creating a
/// second (see [`SpawnOptions::idempotency_key`] and
/// [`spawn_idempotency_key`]); a non-empty `issue_url` stamps an `issue_url`
/// tag naming the issue the session works, which the host copies onto its
/// kind-31988 state; a non-empty `parent_session` and a non-default `relation`
/// stamp `parent-session` and `relation` tags recording the spawn's lineage,
/// which the host also copies onto its state. Each empty/absent field simply omits its tag, leaving the
/// host's own default in place.
pub fn build_spawn_command_event(
    target_host: &str,
    cwd: &str,
    backend: &str,
    opts: &SpawnOptions<'_>,
    spawn_id: &str,
    resume: Option<&ResumeSpawn<'_>>,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    let command_id = uuid::Uuid::new_v4().to_string();
    let mut builder = init_note_builder(AI_SESSION_COMMAND_KIND, "", Some(now_secs()));

    let command = if resume.is_some() {
        "resume_session"
    } else {
        "spawn_session"
    };

    builder = builder.start_tag().tag_str("d").tag_str(&command_id);
    builder = builder.start_tag().tag_str("command").tag_str(command);
    builder = builder
        .start_tag()
        .tag_str("target_host")
        .tag_str(target_host);
    builder = builder.start_tag().tag_str("cwd").tag_str(cwd);
    builder = builder.start_tag().tag_str("backend").tag_str(backend);

    // An explicit session title, when the spawner set one. The host stamps it
    // into the new session's `custom_title` (not the derived `title`) so it
    // displays at once and no later message overwrites it.
    if let Some(title) = opts.title.filter(|t| !t.is_empty()) {
        builder = builder.start_tag().tag_str("custom_title").tag_str(title);
    }

    // Tags that only make sense for a *new* session. A resume reopens an existing
    // conversation, which already has its own history and its own saved mode, so
    // it carries neither (guarded here rather than at the call site for defence
    // in depth).
    if resume.is_none() {
        // The first `user` message, delivered by the host when it materializes
        // the session.
        if let Some(prompt) = opts.prompt.filter(|p| !p.is_empty()) {
            builder = builder.start_tag().tag_str("prompt").tag_str(prompt);
        }
        // The mode the session starts in. Underscored to match this event's other
        // multiword tags (`target_host`, `custom_title`, `spawn_id`) rather than
        // kind-31988 state's hyphenated `permission-mode`.
        if let Some(mode) = opts.permission_mode.filter(|m| !m.is_empty()) {
            builder = builder.start_tag().tag_str("permission_mode").tag_str(mode);
        }
        // The model the session starts on. Like the mode, the host has to know it
        // before the backend launches, so it rides the command rather than a
        // `/model` sent after the session comes up.
        if let Some(model) = opts.model.filter(|m| !m.is_empty()) {
            builder = builder.start_tag().tag_str("model").tag_str(model);
        }
        // The request's identity, so a host can tell a retry of *this* spawn from
        // a deliberate second one. A resume already names the session it revives,
        // so reviving it twice is idempotent on its own and needs no key.
        if let Some(key) = opts.idempotency_key.filter(|k| !k.is_empty()) {
            builder = builder.start_tag().tag_str("idempotency_key").tag_str(key);
        }
        // The issue the session is working, which the host copies onto its
        // kind-31988 state. A resumed session already carries its own.
        if let Some(url) = opts.issue_url.filter(|u| !u.is_empty()) {
            builder = builder.start_tag().tag_str("issue_url").tag_str(url);
        }
        // Who spawned the session and how it relates to them. Hyphenated like
        // the kind-31988 tags they are copied to. A resumed session keeps the
        // lineage its state already records.
        if let Some(parent) = opts.parent_session.filter(|p| !p.is_empty()) {
            builder = builder
                .start_tag()
                .tag_str("parent-session")
                .tag_str(parent);
        }
        if !opts.relation.is_none() {
            builder = builder
                .start_tag()
                .tag_str("relation")
                .tag_str(opts.relation.as_str());
        }
        // The backend profile the session runs under. Named like the
        // kind-31988 `profile` tag the host copies it to. A resumed session
        // keeps the profile its state already records.
        if let Some(profile) = opts.profile.filter(|p| !p.is_empty()) {
            builder = builder.start_tag().tag_str("profile").tag_str(profile);
        }
        // The agent spec, named like the kind-31988 tag the host copies it
        // to. A resumed session keeps the spec its state already records.
        if let Some(spec) = opts.spec.filter(|s| !s.is_empty()) {
            builder = builder
                .start_tag()
                .tag_str(crate::agent_spec::SPEC_TAG)
                .tag_str(spec);
            // What this session changes about the spec, which the host copies
            // onto its state beside the slug. Never without a spec: there is
            // nothing for them to change.
            if let Some(overrides) = opts.spec_overrides {
                builder = overrides.write_tags(builder);
            }
        }
        // The trigger conversation, named like the kind-31988 tag the host
        // copies it to. A resumed session keeps the one its state records.
        if let Some(conversation) = opts.conversation.filter(|c| !c.is_empty()) {
            builder = builder
                .start_tag()
                .tag_str(CONVERSATION_TAG)
                .tag_str(conversation);
        }
    }

    builder = builder.start_tag().tag_str("spawn_id").tag_str(spawn_id);

    // Resume commands carry the identity of the session to revive plus the CLI
    // session id for `claude --resume`. Absent on a plain spawn.
    if let Some(resume) = resume {
        builder = builder
            .start_tag()
            .tag_str("session_id")
            .tag_str(resume.target_session_id);
        builder = builder
            .start_tag()
            .tag_str("resume_session_id")
            .tag_str(resume.cli_session_id);
    }

    builder = builder
        .start_tag()
        .tag_str("t")
        .tag_str("ai-session-command");
    builder = builder
        .start_tag()
        .tag_str("source")
        .tag_str("notedeck-dave");

    finalize_built_event(builder, secret_key, AI_SESSION_COMMAND_KIND)
}

/// The `command` of a [`build_trigger_claim_event`] note.
pub const TRIGGER_CLAIM_COMMAND: &str = "trigger_claim";

/// The tag naming the trigger firing a claim is for: the same key the
/// firing's spawn command carries as its `idempotency_key`.
pub const TRIGGER_KEY_TAG: &str = "trigger_key";

/// The tag naming the host that made a claim.
pub const TRIGGER_CLAIMANT_TAG: &str = "claimant";

/// The tag naming the trigger conversation a session belongs to,
/// `<spec>:<source>:<meta value>`: on the spawn command a spec's
/// `session: {per: …}` trigger sends, and on the session's kind-31988 state,
/// which every host reads to find the session a later event of the same
/// conversation goes to.
pub const CONVERSATION_TAG: &str = "conversation";

/// Build a kind-31989 claim on one firing of a spec's trigger: `host` says it
/// means to spawn the session the firing named `trigger_key` asks for.
///
/// A trigger fires on every host that runs Dave at once, so each one claims
/// it first and spawns only if its claim wins (the earliest, then the lowest
/// host name, once a settle window has let every claim arrive). The claim
/// rides the command kind so it syncs to the account's other hosts the way
/// spawn commands do. Its `target_host` is empty, so no host's command
/// decoder takes it for a command addressed to it, and an older host ignores
/// the unknown `command` anyway.
pub fn build_trigger_claim_event(
    trigger_key: &str,
    host: &str,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    let command_id = uuid::Uuid::new_v4().to_string();
    let builder = init_note_builder(AI_SESSION_COMMAND_KIND, "", Some(now_secs()))
        .start_tag()
        .tag_str("d")
        .tag_str(&command_id)
        .start_tag()
        .tag_str("command")
        .tag_str(TRIGGER_CLAIM_COMMAND)
        .start_tag()
        .tag_str("target_host")
        .tag_str("")
        .start_tag()
        .tag_str(TRIGGER_KEY_TAG)
        .tag_str(trigger_key)
        .start_tag()
        .tag_str(TRIGGER_CLAIMANT_TAG)
        .tag_str(host)
        .start_tag()
        .tag_str("t")
        .tag_str("ai-session-command")
        .start_tag()
        .tag_str("source")
        .tag_str("notedeck-dave");
    finalize_built_event(builder, secret_key, AI_SESSION_COMMAND_KIND)
}

/// Build a kind-31991 run-config event (parameterized replaceable, NIP-33).
///
/// One event per individual config. The d-tag is the config's stable UUID,
/// which survives renames, command edits, reloads, and cross-device sync.
pub fn build_run_config_event(
    config: &RunConfig,
    cwd: &str,
    hostname: &str,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    build_run_config_event_at(config, cwd, hostname, None, secret_key)
}

/// [`build_run_config_event`] with an explicit `created_at` (`None` = now).
///
/// Replacing a config means publishing a *newer* revision of its d-tag, and
/// the builders stamp whole seconds: a revision stamped in the same second as
/// the one it replaces ties, and a tie is resolved by fold order, not intent.
/// A caller replacing a known revision passes `max(now, prev + 1)` here.
pub fn build_run_config_event_at(
    config: &RunConfig,
    cwd: &str,
    hostname: &str,
    created_at: Option<u64>,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    let mut builder = init_note_builder(AI_RUN_CONFIG_KIND, "", created_at);

    builder = builder.start_tag().tag_str("d").tag_str(&config.id);
    builder = builder.start_tag().tag_str("cwd").tag_str(cwd);
    builder = builder.start_tag().tag_str("hostname").tag_str(hostname);
    builder = builder.start_tag().tag_str("name").tag_str(&config.name);
    builder = builder
        .start_tag()
        .tag_str("command")
        .tag_str(&config.command);

    finalize_built_event(builder, secret_key, AI_RUN_CONFIG_KIND)
}

/// Build a tombstone kind-31991 event to delete a run config.
///
/// Publishes an event with the same d-tag (config UUID) but with a `deleted`
/// tag. This replaces the live config in nostrdb via NIP-33.
pub fn build_run_config_delete_event(
    config_id: &str,
    cwd: &str,
    hostname: &str,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    build_run_config_delete_event_at(config_id, cwd, hostname, None, secret_key)
}

/// [`build_run_config_delete_event`] with an explicit `created_at` (`None` =
/// now) — see [`build_run_config_event_at`] for why a replacing caller wants it.
pub fn build_run_config_delete_event_at(
    config_id: &str,
    cwd: &str,
    hostname: &str,
    created_at: Option<u64>,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    let mut builder = init_note_builder(AI_RUN_CONFIG_KIND, "", created_at);

    builder = builder.start_tag().tag_str("d").tag_str(config_id);
    builder = builder.start_tag().tag_str("cwd").tag_str(cwd);
    builder = builder.start_tag().tag_str("hostname").tag_str(hostname);
    builder = builder.start_tag().tag_str("deleted").tag_str("true");

    finalize_built_event(builder, secret_key, AI_RUN_CONFIG_KIND)
}

/// A run config and the working directory it belongs to, as one kind-31991
/// note carries them.
#[derive(Debug, Clone)]
pub struct CwdRunConfig {
    /// The directory the config runs in.
    pub cwd: PathBuf,
    /// The config itself.
    pub config: RunConfig,
}

/// Parse a kind-31991 run-config note into a single `RunConfig`.
///
/// Returns `None` if this is a tombstone (has `deleted` tag) or if
/// required tags (`d`, `cwd`, `name`, `command`) are missing.
pub fn parse_run_config_event(note: &nostrdb::Note) -> Option<CwdRunConfig> {
    // Tombstone — treat as deleted
    if get_tag_value(note, "deleted").is_some() {
        return None;
    }
    let id = get_tag_value(note, "d")?.to_string();
    let cwd = get_tag_value(note, "cwd")?;
    if cwd.is_empty() {
        return None;
    }
    let name = get_tag_value(note, "name")
        .filter(|s| !s.is_empty())?
        .to_string();
    let command = get_tag_value(note, "command")
        .filter(|s| !s.is_empty())?
        .to_string();

    Some(CwdRunConfig {
        cwd: PathBuf::from(cwd),
        config: RunConfig {
            id,
            name,
            command,
            updated_at: note.created_at(),
        },
    })
}

/// Extract the d-tag from a kind-31991 note. Used to identify tombstones
/// so the caller can remove the config by ID even when `parse_run_config_event`
/// returns `None`.
pub fn run_config_event_id(note: &nostrdb::Note) -> Option<String> {
    get_tag_value(note, "d").map(|s| s.to_string())
}

/// Check whether a kind-31991 note is a deletion tombstone.
pub fn is_run_config_deleted(note: &nostrdb::Note) -> bool {
    get_tag_value(note, "deleted").is_some()
}

/// Build a kind-31992 backend-profile event (parameterized replaceable,
/// NIP-33), d-tag = the profile's slug. Account-wide: no `hostname` tag.
///
/// Every field is its own tag. Env vars are one `["env", "NAME=VALUE"]` tag
/// each: the `=` keeps a value that happens to be 64-char hex (a token, say)
/// from being stored as a 32-byte id that `get_str` can't read back. The inner
/// note holds the secrets in the clear, so it must only ever be published
/// PNS-wrapped ([`wrap_pns`]). [`backend_profile_from_note`] is the inverse.
pub fn build_backend_profile_event(
    profile: &BackendProfile,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    build_backend_profile_event_at(profile, None, secret_key)
}

/// [`build_backend_profile_event`] with an explicit `created_at` (`None` =
/// now) — see [`build_run_config_event_at`] for why a replacing caller wants it.
pub fn build_backend_profile_event_at(
    profile: &BackendProfile,
    created_at: Option<u64>,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    profile
        .validate()
        .map_err(|e| EventBuildError::Build(e.to_string()))?;
    let mut builder = init_note_builder(AI_BACKEND_PROFILE_KIND, "", created_at);

    builder = builder.start_tag().tag_str("d").tag_str(&profile.slug);
    builder = builder
        .start_tag()
        .tag_str("backend")
        .tag_str(profile.backend.as_tag());
    builder = builder.start_tag().tag_str("label").tag_str(&profile.label);
    for (name, value) in &profile.env {
        let var = format!("{name}={value}");
        builder = builder.start_tag().tag_str("env").tag_str(&var);
    }
    for model in &profile.models {
        builder = builder.start_tag().tag_str("model").tag_str(model);
    }
    if let Some(model) = &profile.default_model {
        builder = builder.start_tag().tag_str("default_model").tag_str(model);
    }
    if let Some(dir) = &profile.config_dir {
        builder = builder.start_tag().tag_str("config_dir").tag_str(dir);
    }

    finalize_built_event(builder, secret_key, AI_BACKEND_PROFILE_KIND)
}

/// Build a tombstone kind-31992 event deleting the profile `slug`: the same
/// d-tag with a `deleted` tag, which replaces the live profile via NIP-33.
pub fn build_backend_profile_delete_event(
    slug: &str,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    build_backend_profile_delete_event_at(slug, None, secret_key)
}

/// [`build_backend_profile_delete_event`] with an explicit `created_at`
/// (`None` = now).
pub fn build_backend_profile_delete_event_at(
    slug: &str,
    created_at: Option<u64>,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    validate_slug(slug).map_err(|e| EventBuildError::Build(e.to_string()))?;
    let mut builder = init_note_builder(AI_BACKEND_PROFILE_KIND, "", created_at);

    // No `backend` tag: a slug names one profile whatever its backend, and
    // the tombstone removes it either way.
    builder = builder.start_tag().tag_str("d").tag_str(slug);
    builder = builder.start_tag().tag_str("deleted").tag_str("true");

    finalize_built_event(builder, secret_key, AI_BACKEND_PROFILE_KIND)
}

/// Parse a kind-31992 note back into the [`BackendProfile`]
/// [`build_backend_profile_event`] built it from, with `updated_at` taken from
/// its `created_at`.
///
/// `None` for a tombstone ([`is_backend_profile_deleted`]), a slug that doesn't
/// validate, or a `backend` this build doesn't know (one it can't run). No
/// `backend` tag reads as Claude, the only backend older builds wrote. A
/// malformed `env` tag is skipped rather than failing the whole profile; a
/// missing label falls back to the slug.
pub fn backend_profile_from_note(note: &nostrdb::Note) -> Option<BackendProfile> {
    if is_backend_profile_deleted(note) {
        return None;
    }
    let backend = match get_tag_value(note, "backend") {
        None => ProfileBackend::Claude,
        Some(tag) => ProfileBackend::from_tag(tag)?,
    };
    let slug = get_tag_value(note, "d")?;
    validate_slug(slug).ok()?;

    let mut profile = BackendProfile::for_backend(backend, slug, slug);
    profile.updated_at = note.created_at();
    for tag in note.tags() {
        let (Some(name), Some(value)) = (tag.get_str(0), tag.get_str(1)) else {
            continue;
        };
        match name {
            "label" if !value.is_empty() => profile.label = value.to_string(),
            "env" => {
                let Some((var, val)) = value.split_once('=') else {
                    continue;
                };
                if validate_env_name(var).is_ok() {
                    profile.env.insert(var.to_string(), val.to_string());
                }
            }
            "model" if !value.is_empty() => profile.models.push(value.to_string()),
            "default_model" if !value.is_empty() => profile.default_model = Some(value.to_string()),
            "config_dir" if !value.is_empty() => profile.config_dir = Some(value.to_string()),
            _ => {}
        }
    }
    Some(profile)
}

/// Check whether a kind-31992 note is a deletion tombstone.
pub fn is_backend_profile_deleted(note: &nostrdb::Note) -> bool {
    get_tag_value(note, "deleted").is_some()
}

/// Build a kind-1988 command event to set permission mode on a remote session.
///
/// Published by remote observers to request a permission mode change on the host.
/// The host subscribes for these and applies them via its local backend.
pub fn build_set_permission_mode_event(
    mode: &str,
    session_id: &str,
    threading: &mut ThreadingState,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    let content = serde_json::json!({
        "mode": mode,
    })
    .to_string();

    let now_ms = now_millis();
    let mut builder = init_note_builder(AI_CONVERSATION_KIND, &content, Some(now_ms / 1000));

    builder = builder.start_tag().tag_str("d").tag_str(session_id);

    // Ordering tags: `ms` sub-second (primary tiebreak), `seq` monotonic index.
    // Every kind-1988 conversation event carries a `seq` — see the
    // `no_conversation_event_is_seqless` invariant test.
    builder = stamp_ms_tag(builder, Some(now_ms));
    let seq_str = threading.seq.to_string();
    builder = builder.start_tag().tag_str("seq").tag_str(&seq_str);

    builder = builder
        .start_tag()
        .tag_str("role")
        .tag_str("set_permission_mode");
    builder = builder
        .start_tag()
        .tag_str("source")
        .tag_str("notedeck-dave");
    builder = builder.start_tag().tag_str("t").tag_str("ai-conversation");
    builder = builder.start_tag().tag_str("t").tag_str("ai-command");

    let event = finalize_built_event(builder, secret_key, AI_CONVERSATION_KIND)?;
    threading.record(None, event.note_id, false);
    Ok(event)
}

/// Build a kind-1988 command event to interrupt a remote session's in-flight turn.
///
/// Published by a remote observer to abort whatever turn/tool loop the host is
/// currently running, mirroring the local Escape interrupt. The host subscribes
/// for these (`role = "interrupt"`, `t = ai-command`) and applies them by sending
/// `SessionCommand::Interrupt` to its local backend actor. Carries no payload —
/// the session is identified by the `d` tag.
pub fn build_interrupt_event(
    session_id: &str,
    threading: &mut ThreadingState,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    let now_ms = now_millis();
    let mut builder = init_note_builder(AI_CONVERSATION_KIND, "{}", Some(now_ms / 1000));

    builder = builder.start_tag().tag_str("d").tag_str(session_id);

    // Ordering tags: `ms` sub-second (primary tiebreak), `seq` monotonic index.
    // Every kind-1988 conversation event carries a `seq` — see the
    // `no_conversation_event_is_seqless` invariant test.
    builder = stamp_ms_tag(builder, Some(now_ms));
    let seq_str = threading.seq.to_string();
    builder = builder.start_tag().tag_str("seq").tag_str(&seq_str);

    builder = builder.start_tag().tag_str("role").tag_str("interrupt");
    builder = builder
        .start_tag()
        .tag_str("source")
        .tag_str("notedeck-dave");
    builder = builder.start_tag().tag_str("t").tag_str("ai-conversation");
    builder = builder.start_tag().tag_str("t").tag_str("ai-command");

    let event = finalize_built_event(builder, secret_key, AI_CONVERSATION_KIND)?;
    threading.record(None, event.note_id, false);
    Ok(event)
}

/// The `role` of a kind-1988 set-issue command (see [`build_set_issue_event`]).
pub const SET_ISSUE_ROLE: &str = "set_issue";

/// Build a kind-1988 command event that links a session to the issue it works,
/// or unlinks it.
///
/// The issue is part of the session's kind-31988 state, which only the
/// session's host publishes, so a session spawned without `--issue-url` can't
/// be linked by writing that state from anywhere else. This command asks the
/// host to do it instead: the host subscribes for these (`role = "set_issue"`,
/// `t = ai-command`), sets the session's `issue_url` and republishes its state.
///
/// The content is `{"issue_url": "<uri>"}` to link, or `{"issue_url": null}` to
/// clear the link. [`decode_set_issue`] reads it back.
pub fn build_set_issue_event(
    issue_url: Option<&str>,
    session_id: &str,
    threading: &mut ThreadingState,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    let content = serde_json::json!({
        "issue_url": issue_url.filter(|u| !u.is_empty()),
    })
    .to_string();

    let now_ms = now_millis();
    let mut builder = init_note_builder(AI_CONVERSATION_KIND, &content, Some(now_ms / 1000));

    builder = builder.start_tag().tag_str("d").tag_str(session_id);

    // Ordering tags: `ms` sub-second (primary tiebreak), `seq` monotonic index.
    // Every kind-1988 conversation event carries a `seq` — see the
    // `no_conversation_event_is_seqless` invariant test.
    builder = stamp_ms_tag(builder, Some(now_ms));
    let seq_str = threading.seq.to_string();
    builder = builder.start_tag().tag_str("seq").tag_str(&seq_str);

    builder = builder.start_tag().tag_str("role").tag_str(SET_ISSUE_ROLE);
    builder = builder
        .start_tag()
        .tag_str("source")
        .tag_str("notedeck-dave");
    builder = builder.start_tag().tag_str("t").tag_str("ai-conversation");
    builder = builder.start_tag().tag_str("t").tag_str("ai-command");

    let event = finalize_built_event(builder, secret_key, AI_CONVERSATION_KIND)?;
    threading.record(None, event.note_id, false);
    Ok(event)
}

/// Decode a set-issue command's content (see [`build_set_issue_event`]).
///
/// `Some(Some(uri))` links the session to `uri`, `Some(None)` clears its link,
/// and `None` means the content is not a set-issue payload at all — no JSON
/// object, or no `issue_url` key — which the host ignores rather than reading
/// as a clear, so a malformed command can't silently drop a link.
pub fn decode_set_issue(content: &str) -> Option<Option<String>> {
    let value: serde_json::Value = serde_json::from_str(content).ok()?;
    match value.get("issue_url")? {
        serde_json::Value::Null => Some(None),
        serde_json::Value::String(s) if s.is_empty() => Some(None),
        serde_json::Value::String(s) => Some(Some(s.clone())),
        _ => None,
    }
}

/// The `role` of a kind-1988 set-title command (see [`build_set_title_event`]).
pub const SET_TITLE_ROLE: &str = "set_title";

/// Build a kind-1988 command event that renames a session, or clears its name.
///
/// The title is the session's sticky `custom_title`, part of its kind-31988
/// state, which only the session's host publishes for a session it runs. This
/// command asks the host to set it: the host subscribes for these
/// (`role = "set_title"`, `t = ai-command`), sets the session's `custom_title`
/// and republishes its state, as a rename in the Dave UI does.
///
/// The title rides a `custom_title` tag, as on the spawn command. `Some` with
/// text renames; `None` or an empty title writes the tag empty, which clears
/// the name so the session shows its derived title again. [`decode_set_title`]
/// reads it back.
pub fn build_set_title_event(
    title: Option<&str>,
    session_id: &str,
    threading: &mut ThreadingState,
    secret_key: &[u8; 32],
) -> Result<BuiltEvent, EventBuildError> {
    let now_ms = now_millis();
    let mut builder = init_note_builder(AI_CONVERSATION_KIND, "{}", Some(now_ms / 1000));

    builder = builder.start_tag().tag_str("d").tag_str(session_id);

    // Ordering tags: `ms` sub-second (primary tiebreak), `seq` monotonic index.
    // Every kind-1988 conversation event carries a `seq` — see the
    // `no_conversation_event_is_seqless` invariant test.
    builder = stamp_ms_tag(builder, Some(now_ms));
    let seq_str = threading.seq.to_string();
    builder = builder.start_tag().tag_str("seq").tag_str(&seq_str);

    builder = builder
        .start_tag()
        .tag_str("custom_title")
        .tag_str(title.unwrap_or_default());
    builder = builder.start_tag().tag_str("role").tag_str(SET_TITLE_ROLE);
    builder = builder
        .start_tag()
        .tag_str("source")
        .tag_str("notedeck-dave");
    builder = builder.start_tag().tag_str("t").tag_str("ai-conversation");
    builder = builder.start_tag().tag_str("t").tag_str("ai-command");

    let event = finalize_built_event(builder, secret_key, AI_CONVERSATION_KIND)?;
    threading.record(None, event.note_id, false);
    Ok(event)
}

/// Decode a set-title command (see [`build_set_title_event`]).
///
/// `Some(Some(title))` renames the session, `Some(None)` clears its name (an
/// empty `custom_title` tag), and `None` means the command carries no
/// `custom_title` tag at all, which the host ignores rather than reading as a
/// clear, so a malformed command can't silently drop a name.
pub fn decode_set_title(note: &nostrdb::Note) -> Option<Option<String>> {
    let title = get_tag_value(note, "custom_title")?;
    Some((!title.is_empty()).then(|| title.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_config;

    // Test secret key (32 bytes, not for real use)
    fn test_secret_key() -> [u8; 32] {
        let mut key = [0u8; 32];
        key[0] = 1; // non-zero so signing works
        key
    }

    #[test]
    fn test_build_user_text_event() {
        let line = JsonlLine::parse(
            r#"{"type":"user","uuid":"u1","parentUuid":null,"sessionId":"sess1","timestamp":"2026-02-09T20:43:35.675Z","cwd":"/tmp/project","version":"2.0.64","message":{"role":"user","content":"Human: hello world\n\n"}}"#,
        )
        .unwrap();

        let mut threading = ThreadingState::new();
        let events = build_events(&line, &mut threading, &test_secret_key()).unwrap();

        // 1 conversation event (1988) + 1 source-data event (1989)
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, AI_CONVERSATION_KIND);
        assert_eq!(events[1].kind, AI_SOURCE_DATA_KIND);
        assert!(threading.root_note_id.is_some());
        assert_eq!(threading.root_note_id, Some(events[0].note_id));

        // 1988 event has kind and tags but NO source-data
        let json = &events[0].note_json;
        assert!(json.contains("1988"));
        assert!(json.contains("source"));
        assert!(json.contains("claude-code"));
        assert!(json.contains("role"));
        assert!(json.contains("user"));
        assert!(!json.contains("source-data"));

        // 1989 event has source-data
        assert!(events[1].note_json.contains("source-data"));
    }

    #[test]
    fn test_build_assistant_text_event() {
        let line = JsonlLine::parse(
            r#"{"type":"assistant","uuid":"u2","parentUuid":"u1","sessionId":"sess1","timestamp":"2026-02-09T20:43:38.421Z","cwd":"/tmp/project","version":"2.0.64","message":{"role":"assistant","model":"claude-opus-4-5-20251101","content":[{"type":"text","text":"I can help with that."}]}}"#,
        )
        .unwrap();

        let mut threading = ThreadingState::new();
        // Simulate a prior event
        threading.root_note_id = Some([1u8; 32]);
        threading.last_note_id = Some([1u8; 32]);

        let events = build_events(&line, &mut threading, &test_secret_key()).unwrap();
        // 1 conversation (1988) + 1 source-data (1989)
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, AI_CONVERSATION_KIND);
        assert_eq!(events[1].kind, AI_SOURCE_DATA_KIND);

        let json = &events[0].note_json;
        assert!(json.contains("assistant"));
        assert!(json.contains("claude-opus-4-5-20251101")); // model tag
    }

    #[test]
    fn test_build_split_assistant_mixed_content() {
        let line = JsonlLine::parse(
            r#"{"type":"assistant","uuid":"u3","sessionId":"sess1","timestamp":"2026-02-09T20:00:00Z","cwd":"/tmp","version":"2.0.64","message":{"role":"assistant","model":"claude-opus-4-5-20251101","content":[{"type":"text","text":"Let me check."},{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/tmp/test.rs"}}]}}"#,
        )
        .unwrap();

        let mut threading = ThreadingState::new();
        let events = build_events(&line, &mut threading, &test_secret_key()).unwrap();

        // 2 conversation events (1988) + 1 source-data (1989)
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].kind, AI_CONVERSATION_KIND);
        assert_eq!(events[1].kind, AI_CONVERSATION_KIND);
        assert_eq!(events[2].kind, AI_SOURCE_DATA_KIND);

        // All should have unique note IDs
        assert_ne!(events[0].note_id, events[1].note_id);
        assert_ne!(events[0].note_id, events[2].note_id);
    }

    #[test]
    fn test_threading_chain() {
        let lines = vec![
            r#"{"type":"user","uuid":"u1","parentUuid":null,"sessionId":"s","timestamp":"2026-02-09T20:00:00Z","cwd":"/tmp","version":"2.0.64","message":{"role":"user","content":"hello"}}"#,
            r#"{"type":"assistant","uuid":"u2","parentUuid":"u1","sessionId":"s","timestamp":"2026-02-09T20:00:01Z","cwd":"/tmp","version":"2.0.64","message":{"role":"assistant","content":[{"type":"text","text":"hi"}]}}"#,
            r#"{"type":"user","uuid":"u3","parentUuid":"u2","sessionId":"s","timestamp":"2026-02-09T20:00:02Z","cwd":"/tmp","version":"2.0.64","message":{"role":"user","content":"bye"}}"#,
        ];

        let mut threading = ThreadingState::new();
        let sk = test_secret_key();
        let mut all_events = vec![];

        for line_str in &lines {
            let line = JsonlLine::parse(line_str).unwrap();
            let events = build_events(&line, &mut threading, &sk).unwrap();
            all_events.extend(events);
        }

        // 3 lines × (1 conversation + 1 source-data) = 6 events
        assert_eq!(all_events.len(), 6);

        // Filter to only 1988 events for threading checks
        let conv_events: Vec<_> = all_events
            .iter()
            .filter(|e| e.kind == AI_CONVERSATION_KIND)
            .collect();
        assert_eq!(conv_events.len(), 3);

        // First event should be root (no e tags)
        // Subsequent events should reference root + previous
        assert!(!conv_events[0].note_json.contains("root"));
        assert!(conv_events[1].note_json.contains("root"));
        assert!(conv_events[1].note_json.contains("reply"));
        assert!(conv_events[2].note_json.contains("root"));
        assert!(conv_events[2].note_json.contains("reply"));
    }

    #[test]
    fn test_source_data_preserves_raw_json() {
        let line = JsonlLine::parse(
            r#"{"type":"user","uuid":"u1","sessionId":"s","timestamp":"2026-02-09T20:00:00Z","cwd":"/Users/jb55/dev/notedeck","version":"2.0.64","message":{"role":"user","content":"check /Users/jb55/dev/notedeck/src/main.rs"}}"#,
        )
        .unwrap();

        let mut threading = ThreadingState::new();
        let events = build_events(&line, &mut threading, &test_secret_key()).unwrap();

        // 1988 event should NOT have source-data
        assert!(!events[0].note_json.contains("source-data"));

        // 1989 event should have source-data with raw paths preserved
        let sd_event = events
            .iter()
            .find(|e| e.kind == AI_SOURCE_DATA_KIND)
            .unwrap();
        assert!(sd_event.note_json.contains("source-data"));
        assert!(sd_event.note_json.contains("/Users/jb55/dev/notedeck"));
    }

    #[test]
    fn test_queue_operation_event() {
        let line = JsonlLine::parse(
            r#"{"type":"queue-operation","operation":"dequeue","timestamp":"2026-02-09T20:43:35.669Z","sessionId":"sess1"}"#,
        )
        .unwrap();

        let mut threading = ThreadingState::new();
        let events = build_events(&line, &mut threading, &test_secret_key()).unwrap();
        // 1 conversation (1988) + 1 source-data (1989)
        assert_eq!(events.len(), 2);

        let json = &events[0].note_json;
        assert!(json.contains("queue-operation"));
    }

    #[test]
    fn test_seq_counter_increments() {
        let lines = [
            r#"{"type":"user","uuid":"u1","parentUuid":null,"sessionId":"s","timestamp":"2026-02-09T20:00:00Z","cwd":"/tmp","version":"2.0.64","message":{"role":"user","content":"hello"}}"#,
            r#"{"type":"assistant","uuid":"u2","parentUuid":"u1","sessionId":"s","timestamp":"2026-02-09T20:00:01Z","cwd":"/tmp","version":"2.0.64","message":{"role":"assistant","content":[{"type":"text","text":"hi"}]}}"#,
        ];

        let mut threading = ThreadingState::new();
        let sk = test_secret_key();

        assert_eq!(threading.seq(), 0);

        let line = JsonlLine::parse(lines[0]).unwrap();
        let events = build_events(&line, &mut threading, &sk).unwrap();
        // 1 conversation + 1 source-data
        assert_eq!(events.len(), 2);
        assert_eq!(threading.seq(), 1);
        // First 1988 event should have seq=0
        assert!(events[0].note_json.contains(r#""seq","0"#));
        // 1989 event should also have seq=0 (matches its 1988 event)
        assert!(events[1].note_json.contains(r#""seq","0"#));

        let line = JsonlLine::parse(lines[1]).unwrap();
        let events = build_events(&line, &mut threading, &sk).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(threading.seq(), 2);
        // Second 1988 event should have seq=1
        assert!(events[0].note_json.contains(r#""seq","1"#));
    }

    #[test]
    fn test_split_tags_and_source_data() {
        let line = JsonlLine::parse(
            r#"{"type":"assistant","uuid":"u3","sessionId":"sess1","timestamp":"2026-02-09T20:00:00Z","cwd":"/tmp","version":"2.0.64","message":{"role":"assistant","model":"claude-opus-4-5-20251101","content":[{"type":"text","text":"Let me check."},{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/tmp/test.rs"}}]}}"#,
        )
        .unwrap();

        let mut threading = ThreadingState::new();
        let events = build_events(&line, &mut threading, &test_secret_key()).unwrap();
        // 2 conversation (1988) + 1 source-data (1989)
        assert_eq!(events.len(), 3);

        // First event (text): split 0/2, NO source-data (moved to 1989)
        assert!(events[0].note_json.contains(r#""split","0/2"#));
        assert!(!events[0].note_json.contains("source-data"));

        // Second event (tool_call): split 1/2, NO source-data, has tool-id
        assert!(events[1].note_json.contains(r#""split","1/2"#));
        assert!(!events[1].note_json.contains("source-data"));
        assert!(events[1].note_json.contains(r#""tool-id","t1"#));

        // Third event (1989): has source-data
        assert_eq!(events[2].kind, AI_SOURCE_DATA_KIND);
        assert!(events[2].note_json.contains("source-data"));
    }

    #[test]
    fn test_cwd_tag() {
        let line = JsonlLine::parse(
            r#"{"type":"user","uuid":"u1","sessionId":"s","timestamp":"2026-02-09T20:00:00Z","cwd":"/Users/jb55/dev/notedeck","version":"2.0.64","message":{"role":"user","content":"hello"}}"#,
        )
        .unwrap();

        let mut threading = ThreadingState::new();
        let events = build_events(&line, &mut threading, &test_secret_key()).unwrap();

        assert!(events[0]
            .note_json
            .contains(r#""cwd","/Users/jb55/dev/notedeck"#));
    }

    #[test]
    fn test_tool_result_has_tool_id() {
        let line = JsonlLine::parse(
            r#"{"type":"user","uuid":"u4","parentUuid":"u3","cwd":"/tmp","sessionId":"s","version":"2.0.64","timestamp":"2026-02-09T20:00:03Z","message":{"role":"user","content":[{"tool_use_id":"toolu_abc","type":"tool_result","content":"file contents"}]}}"#,
        )
        .unwrap();

        let mut threading = ThreadingState::new();
        let events = build_events(&line, &mut threading, &test_secret_key()).unwrap();
        // 1 conversation + 1 source-data
        assert_eq!(events.len(), 2);
        assert!(events[0].note_json.contains(r#""tool-id","toolu_abc"#));
    }

    #[tokio::test]
    async fn test_full_roundtrip() {
        use crate::session_reconstructor;
        use nostrdb::{IngestMetadata, Ndb, Transaction};
        use serde_json::Value;
        use tempfile::TempDir;

        // Sample JSONL lines covering different message types
        let jsonl_lines = vec![
            r#"{"type":"queue-operation","operation":"dequeue","timestamp":"2026-02-09T20:00:00Z","sessionId":"roundtrip-test"}"#,
            r#"{"type":"user","uuid":"u1","parentUuid":null,"sessionId":"roundtrip-test","timestamp":"2026-02-09T20:00:01Z","cwd":"/tmp/project","version":"2.0.64","message":{"role":"user","content":"Human: hello world\n\n"}}"#,
            r#"{"type":"assistant","uuid":"u2","parentUuid":"u1","sessionId":"roundtrip-test","timestamp":"2026-02-09T20:00:02Z","cwd":"/tmp/project","version":"2.0.64","message":{"role":"assistant","model":"claude-opus-4-5-20251101","content":[{"type":"text","text":"Let me check that file."},{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"/tmp/project/main.rs"}}]}}"#,
            r#"{"type":"user","uuid":"u3","parentUuid":"u2","sessionId":"roundtrip-test","timestamp":"2026-02-09T20:00:03Z","cwd":"/tmp/project","version":"2.0.64","message":{"role":"user","content":[{"tool_use_id":"toolu_1","type":"tool_result","content":"fn main() {}"}]}}"#,
            r#"{"type":"assistant","uuid":"u4","parentUuid":"u3","sessionId":"roundtrip-test","timestamp":"2026-02-09T20:00:04Z","cwd":"/tmp/project","version":"2.0.64","message":{"role":"assistant","model":"claude-opus-4-5-20251101","content":[{"type":"text","text":"That's a simple main function."}]}}"#,
        ];

        // Set up ndb
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();

        // Build and ingest events one at a time, waiting for each
        let sk = test_secret_key();
        let mut threading = ThreadingState::new();
        let mut total_events = 0;

        let filter = nostrdb::Filter::new()
            .kinds([AI_CONVERSATION_KIND as u64, AI_SOURCE_DATA_KIND as u64])
            .build();

        for line_str in &jsonl_lines {
            let line = JsonlLine::parse(line_str).unwrap();
            let events = build_events(&line, &mut threading, &sk).unwrap();
            for event in &events {
                let sub_id = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
                ndb.process_event_with(&event.to_event_json(), IngestMetadata::new().client(true))
                    .expect("ingest failed");
                let _keys = ndb.wait_for_notes(sub_id, 1).await.unwrap();
                total_events += 1;
            }
        }

        // Each JSONL line produces N conversation events + 1 source-data event.
        // Line 1 (queue-op): 1 conv + 1 sd = 2
        // Line 2 (user): 1 conv + 1 sd = 2
        // Line 3 (assistant split): 2 conv + 1 sd = 3
        // Line 4 (user tool_result): 1 conv + 1 sd = 2
        // Line 5 (assistant): 1 conv + 1 sd = 2
        // Total: 11
        assert_eq!(total_events, 11);

        // Reconstruct JSONL from ndb
        let txn = Transaction::new(&ndb).unwrap();
        let reconstructed =
            session_reconstructor::reconstruct_jsonl_lines(&ndb, &txn, "roundtrip-test").unwrap();

        // Should get back one JSONL line per original line
        assert_eq!(
            reconstructed.len(),
            jsonl_lines.len(),
            "expected {} lines, got {}",
            jsonl_lines.len(),
            reconstructed.len()
        );

        // Compare each line as serde_json::Value for order-independent equality
        for (i, (original, reconstructed)) in
            jsonl_lines.iter().zip(reconstructed.iter()).enumerate()
        {
            let orig_val: Value = serde_json::from_str(original).unwrap();
            let recon_val: Value = serde_json::from_str(reconstructed).unwrap();
            assert_eq!(
                orig_val, recon_val,
                "line {} mismatch.\noriginal:      {}\nreconstructed: {}",
                i, original, reconstructed
            );
        }
    }

    #[test]
    fn test_file_history_snapshot_inherits_context() {
        // file-history-snapshot lines lack sessionId and top-level timestamp.
        // They should inherit session_id from a prior line and get timestamp
        // from snapshot.timestamp.
        let lines = [
            r#"{"type":"user","uuid":"u1","parentUuid":null,"sessionId":"ctx-test","timestamp":"2026-02-09T20:00:00Z","cwd":"/tmp","version":"2.0.64","message":{"role":"user","content":"hello"}}"#,
            r#"{"type":"file-history-snapshot","messageId":"abc","snapshot":{"messageId":"abc","trackedFileBackups":{},"timestamp":"2026-02-11T01:29:31.555Z"},"isSnapshotUpdate":false}"#,
        ];

        let mut threading = ThreadingState::new();
        let sk = test_secret_key();

        // First line sets context
        let line = JsonlLine::parse(lines[0]).unwrap();
        let events = build_events(&line, &mut threading, &sk).unwrap();
        assert!(events[0].note_json.contains(r#""d","ctx-test"#));

        // Second line (file-history-snapshot) should inherit session_id
        let line = JsonlLine::parse(lines[1]).unwrap();
        assert!(line.session_id().is_none()); // no top-level sessionId
        let events = build_events(&line, &mut threading, &sk).unwrap();

        // 1988 event should have inherited d tag
        assert!(events[0].note_json.contains(r#""d","ctx-test"#));
        // Should have snapshot timestamp (1770773371), not the user's
        assert!(events[0].note_json.contains(r#""created_at":1770773371"#));
    }

    #[test]
    fn test_build_permission_request_event() {
        let perm_id = uuid::Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
        let tool_input = serde_json::json!({"command": "rm -rf /tmp/test"});
        let sk = test_secret_key();
        let mut threading = ThreadingState::new();
        // Simulate some prior events so seq is non-zero
        threading.seq = 5;

        let event = build_permission_request_event(
            &perm_id,
            "Bash",
            &tool_input,
            "sess-perm-test",
            &mut threading,
            &sk,
        )
        .unwrap();

        assert_eq!(event.kind, AI_CONVERSATION_KIND);

        let json = &event.note_json;
        // Has permission-specific tags
        assert!(json.contains(r#""perm-id","550e8400-e29b-41d4-a716-446655440000"#));
        assert!(json.contains(r#""tool-name","Bash"#));
        assert!(json.contains(r#""role","permission_request"#));
        // Has session identity
        assert!(json.contains(r#""d","sess-perm-test"#));
        // Has seq tag for ordering
        assert!(json.contains(r#""seq","5"#));
        // Has discoverability tags
        assert!(json.contains(r#""t","ai-conversation"#));
        assert!(json.contains(r#""t","ai-permission"#));
        // Content has tool info
        assert!(json.contains("rm -rf"));
        // Threading state should have advanced
        assert_eq!(threading.seq(), 6);
    }

    /// Seeding sets the reply chain, not `seq`: the root is pinned once and the
    /// `last` note follows the latest seed, while the `seq` counter is left to
    /// advance only via `record`. Display order no longer depends on the seeded
    /// `seq`, so seeding does not touch it (see [`super::EventOrder`]).
    #[test]
    fn seed_sets_reply_chain_not_seq() {
        let root = [1u8; 32];
        let last_a = [2u8; 32];
        let last_b = [3u8; 32];

        let mut threading = ThreadingState::new();

        // First seed pins the root and threads onto `last_a`; `seq` is untouched.
        threading.seed(root, last_a);
        assert_eq!(threading.seq(), 0);
        assert_eq!(threading.root_note_id, Some(root));
        assert_eq!(threading.last_note_id, Some(last_a));

        // A re-seed updates the reply target to the loader's latest note. This
        // is safe against a partial snapshot because a live emit's `now`
        // timestamp dominates backfilled history, so the loader's `last` is
        // never older than an already-emitted event.
        threading.seed(root, last_b);
        assert_eq!(threading.last_note_id, Some(last_b));
        assert_eq!(threading.seq(), 0);

        // Root is set once and never changes.
        threading.seed([9u8; 32], last_b);
        assert_eq!(threading.root_note_id, Some(root));
    }

    /// The `content` of a built note.
    fn note_content(event: &BuiltEvent) -> String {
        let note: serde_json::Value = serde_json::from_str(&event.note_json).unwrap();
        note["content"].as_str().unwrap().to_string()
    }

    /// Text whose JSON escaping costs the most: every quote is escaped into a
    /// note's content JSON and again into the note, so it costs four bytes.
    fn escape_heavy(len: usize) -> String {
        "\"\n".repeat(len / 2)
    }

    /// A note that fits whole is built once, at `max_cap`.
    #[test]
    fn wire_budget_builds_a_fitting_note_once() {
        let sk = test_secret_key();
        let mut caps = Vec::new();
        let event = build_within_wire_budget(100, |cap| {
            caps.push(cap);
            let content = "x".repeat(cap);
            build_live_event(
                &content,
                "user",
                "s",
                None,
                Default::default(),
                &mut ThreadingState::new(),
                &sk,
            )
        })
        .unwrap()
        .expect("fits");
        assert_eq!(caps, [100]);
        assert!(event.note_json.contains(&"x".repeat(100)));
    }

    /// Too big whole, the payload is cut to the largest cap that fits: one
    /// byte more would not.
    #[test]
    fn wire_budget_keeps_the_largest_cap_that_fits() {
        let sk = test_secret_key();
        let payload = escape_heavy(MAX_WIRE_EVENT_BYTES);
        let build = |cap: usize| {
            build_live_event(
                &payload[..cap],
                "user",
                "s",
                None,
                Default::default(),
                &mut ThreadingState::new(),
                &sk,
            )
        };
        let event = build_within_wire_budget(payload.len(), build)
            .unwrap()
            .expect("a cut copy fits");
        assert!(event.note_json.len() <= MAX_WIRE_EVENT_BYTES);

        let kept = note_content(&event).len();
        assert!(
            kept < payload.len(),
            "escaping made the whole payload too big"
        );
        let one_more = build(kept + 1).unwrap();
        assert!(one_more.note_json.len() > MAX_WIRE_EVENT_BYTES);
    }

    /// A note over the budget even with nothing of its payload is not built.
    #[test]
    fn wire_budget_gives_up_when_nothing_fits() {
        let sk = test_secret_key();
        let fixed = "x".repeat(MAX_WIRE_EVENT_BYTES);
        let event = build_within_wire_budget(1000, |cap| {
            let content = format!("{fixed}{}", "y".repeat(cap));
            build_live_event(
                &content,
                "user",
                "s",
                None,
                Default::default(),
                &mut ThreadingState::new(),
                &sk,
            )
        })
        .unwrap();
        assert!(event.is_none());
    }

    /// A permission request's tool input is cut until the built note fits, and
    /// it only records in threading the note it keeps.
    #[test]
    fn permission_request_fits_the_wire() {
        let sk = test_secret_key();
        let input = serde_json::json!({
            "file_path": "/some/file.rs",
            "old_string": escape_heavy(MAX_WIRE_EVENT_BYTES),
            "new_string": escape_heavy(MAX_WIRE_EVENT_BYTES),
        });
        let mut threading = ThreadingState::new();
        let event = build_permission_request_event(
            &uuid::Uuid::new_v4(),
            "Edit",
            &input,
            "s",
            &mut threading,
            &sk,
        )
        .unwrap();
        assert!(event.note_json.len() <= MAX_WIRE_EVENT_BYTES);
        assert!(event.note_json.contains("_truncated"));
        assert_eq!(threading.seq, 1);
        assert_eq!(threading.last_note_id, Some(event.note_id));
    }

    /// A finished subagent's output is cut until the built note fits.
    #[test]
    fn subagent_output_fits_the_wire() {
        let sk = test_secret_key();
        let info = crate::messages::SubagentInfo {
            status: crate::messages::SubagentStatus::Completed,
            output: escape_heavy(2 * MAX_WIRE_EVENT_BYTES),
            ..crate::messages::SubagentInfo::running("t", "d", "Explore")
        };
        let event = build_subagent_event(&info, "s", &mut ThreadingState::new(), &sk).unwrap();
        assert!(event.note_json.len() <= MAX_WIRE_EVENT_BYTES);
        let content: SubagentContent = serde_json::from_str(&note_content(&event)).unwrap();
        let output = content.output.expect("a finished subagent has output");
        assert!(!output.is_empty());
        assert!(info.output.starts_with(&output));
    }

    /// A transcript bigger than a note keeps its newest whole runs, says the
    /// rest were dropped, and the note still fits.
    #[test]
    fn subagent_transcript_fits_the_wire() {
        use crate::messages::{SubagentTranscript, TranscriptKind};
        let sk = test_secret_key();
        let mut transcript = SubagentTranscript::default();
        for i in 0..8 {
            transcript.push(TranscriptKind::Text, &format!("{i}{}", escape_heavy(4096)));
        }
        let info = crate::messages::SubagentInfo {
            status: crate::messages::SubagentStatus::Completed,
            output: "done".to_string(),
            agent_id: Some("a1".to_string()),
            transcript,
            ..crate::messages::SubagentInfo::running("t", "d", "Explore")
        };
        let event = build_subagent_event(&info, "s", &mut ThreadingState::new(), &sk).unwrap();
        assert!(event.note_json.len() <= MAX_WIRE_EVENT_BYTES);
        let content: SubagentContent = serde_json::from_str(&note_content(&event)).unwrap();
        assert!(content.transcript_dropped);
        let last = content.transcript.last().expect("the newest run is kept");
        assert!(last.text.starts_with('7'));
        assert!(content.transcript.len() < 8);
        assert!(event.note_json.contains(r#"["agent-id","a1"]"#));
    }

    /// A message that fits is one note, with no split tag.
    #[test]
    fn live_events_keep_a_fitting_message_whole() {
        let mut threading = ThreadingState::new();
        let events = build_live_events(
            "hello",
            "assistant",
            "s",
            None,
            Default::default(),
            &mut threading,
            &test_secret_key(),
        )
        .unwrap();
        assert_eq!(events.len(), 1);
        assert!(!events[0].note_json.contains(r#""split""#));
        assert_eq!(threading.seq, 1);
    }

    /// A message too big for one note is cut into parts that each fit, whose
    /// contents join back into the message; the later parts name the first,
    /// and each records in threading in turn.
    #[test]
    fn live_events_split_an_oversized_message() {
        let sk = test_secret_key();
        let text = format!(
            "{}{}",
            escape_heavy(2 * MAX_WIRE_EVENT_BYTES),
            "é🦀".repeat(MAX_WIRE_EVENT_BYTES / 4)
        );
        let mut threading = ThreadingState::new();
        let tags = LiveEventTags {
            queued: true,
            ..Default::default()
        };
        let events =
            build_live_events(&text, "user", "s", None, tags, &mut threading, &sk).unwrap();

        let total = events.len();
        assert!(total > 2, "{total} parts");
        let head = hex::encode(events[0].note_id);
        let mut joined = String::new();
        for (index, event) in events.iter().enumerate() {
            assert!(event.note_json.len() <= MAX_WIRE_EVENT_BYTES);
            let note: serde_json::Value = serde_json::from_str(&event.note_json).unwrap();
            let tags = note["tags"].as_array().unwrap();
            let has = |tag: serde_json::Value| tags.contains(&tag);
            assert!(has(serde_json::json!([
                "split",
                format!("{index}/{total}")
            ])));
            assert!(has(serde_json::json!(["queued", "1"])));
            assert_eq!(
                has(serde_json::json!(["e", head, "", SPLIT_MARKER])),
                index > 0
            );
            joined.push_str(note["content"].as_str().unwrap());
        }
        assert_eq!(joined, text);
        assert_eq!(threading.seq as usize, total);
        assert_eq!(threading.last_note_id, Some(events[total - 1].note_id));
    }

    /// Cuts land on char boundaries and count each char at its escaped size.
    #[test]
    fn split_for_wire_counts_escaped_chars() {
        assert_eq!(split_for_wire("ab\"cd", 4), ["ab\"", "cd"]);
        assert_eq!(split_for_wire("🦀🦀", 5), ["🦀", "🦀"]);
        assert_eq!(split_for_wire("", 4), [""]);
    }

    #[test]
    fn test_truncate_tool_input_small() {
        // Small input should pass through unchanged
        let input = serde_json::json!({"command": "ls -la"});
        let result = truncate_tool_input(&input, 1000);
        assert_eq!(input, result);
        assert!(result.get("_truncated").is_none());
    }

    #[test]
    fn test_truncate_tool_input_large_edit() {
        // Large edit should be truncated
        let big_old = "x".repeat(30_000);
        let big_new = "y".repeat(30_000);
        let input = serde_json::json!({
            "file_path": "/some/file.rs",
            "old_string": big_old,
            "new_string": big_new,
        });
        let result = truncate_tool_input(&input, 40_000);

        // Should fit within budget
        let serialized = serde_json::to_string(&result).unwrap();
        assert!(serialized.len() <= 40_000, "got {} bytes", serialized.len());

        // Should be marked as truncated
        assert_eq!(
            result.get("_truncated").and_then(|v| v.as_bool()),
            Some(true)
        );

        // file_path should be preserved
        assert_eq!(
            result.get("file_path").and_then(|v| v.as_str()),
            Some("/some/file.rs")
        );

        // Truncated fields should end with the suffix
        let old = result.get("old_string").and_then(|v| v.as_str()).unwrap();
        assert!(old.ends_with("... (truncated)"));
    }

    #[test]
    fn test_truncate_tool_input_utf8_boundary() {
        // Multibyte chars should not be split
        let big = "\u{1F600}".repeat(10_000); // 4-byte emoji repeated
        let input = serde_json::json!({"content": big});
        let result = truncate_tool_input(&input, 1000);

        let content = result.get("content").and_then(|v| v.as_str()).unwrap();
        // Should be valid UTF-8 (this would panic if not)
        assert!(content.ends_with("... (truncated)"));
    }

    #[test]
    fn test_build_permission_response_event() {
        let perm_id = uuid::Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
        let request_note_id = [42u8; 32];
        let sk = test_secret_key();

        // Test allow response
        let mut threading = ThreadingState::new();
        threading.seq = 7; // prior events in the conversation
        let event = build_permission_response_event(
            &perm_id,
            &request_note_id,
            true,
            Some("looks safe"),
            false,
            false,
            "sess-perm-test",
            &mut threading,
            &sk,
        )
        .unwrap();

        assert_eq!(event.kind, AI_CONVERSATION_KIND);

        let json = &event.note_json;
        assert!(json.contains(r#""perm-id","550e8400-e29b-41d4-a716-446655440000"#));
        assert!(json.contains(r#""role","permission_response"#));
        assert!(json.contains(r#""d","sess-perm-test"#));
        assert!(json.contains("allow"));
        assert!(json.contains("looks safe"));
        // Has e tag linking to request
        assert!(json.contains(r#""e""#));
        // Carries a seq and advances the counter — no seq-less events.
        assert!(json.contains(r#""seq","7"#));
        assert_eq!(threading.seq(), 8);
    }

    #[test]
    fn test_permission_response_deny() {
        let perm_id = uuid::Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
        let request_note_id = [42u8; 32];
        let sk = test_secret_key();

        let mut threading = ThreadingState::new();
        let event = build_permission_response_event(
            &perm_id,
            &request_note_id,
            false,
            Some("too dangerous"),
            true,
            false,
            "sess-perm-test",
            &mut threading,
            &sk,
        )
        .unwrap();

        let json = &event.note_json;
        assert!(json.contains("deny"));
        assert!(json.contains("too dangerous"));
        let parsed: serde_json::Value = serde_json::from_str(json).expect("valid event json");
        let content = parsed["content"]
            .as_str()
            .expect("event content should be a string");
        assert!(content.contains(r#""interrupt":true"#));
    }

    /// INVARIANT: every kind-1988 conversation event carries a `seq` tag.
    ///
    /// A seq-less event sorts by the `u32::MAX` fallback and — worse — inflates
    /// the ndb note count that seeds the live sequence counter, seeding it ahead
    /// of the next turn and floating messages out of order. That was the root of
    /// the long-standing conversation-ordering drift. This test exercises every
    /// kind-1988 builder; if you add a new one, it MUST stamp a `seq` through
    /// [`ThreadingState`] and be listed here.
    #[test]
    fn no_conversation_event_is_seqless() {
        let sk = test_secret_key();
        let session_id = "seq-invariant";
        let assert_has_seq = |json: &str| {
            assert!(
                json.contains(r#"["seq","#),
                "kind-1988 event is missing its seq tag: {json}"
            );
        };

        let mut threading = ThreadingState::new();

        // Live conversation roles (assistant, tool, error, compaction, …).
        for role in ["user", "assistant", "tool_call", "tool_result", "error"] {
            let ev = build_live_event(
                "hi",
                role,
                session_id,
                None,
                LiveEventTags::default(),
                &mut threading,
                &sk,
            )
            .unwrap();
            assert_has_seq(&ev.note_json);
        }

        // Permission request and its response.
        let perm_id = uuid::Uuid::new_v4();
        let req = build_permission_request_event(
            &perm_id,
            "Bash",
            &serde_json::json!({"command": "ls"}),
            session_id,
            &mut threading,
            &sk,
        )
        .unwrap();
        assert_has_seq(&req.note_json);
        let resp = build_permission_response_event(
            &perm_id,
            &req.note_id,
            true,
            None,
            false,
            false,
            session_id,
            &mut threading,
            &sk,
        )
        .unwrap();
        assert_has_seq(&resp.note_json);

        // Set-permission-mode command.
        let mode =
            build_set_permission_mode_event("plan", session_id, &mut threading, &sk).unwrap();
        assert_has_seq(&mode.note_json);

        // Interrupt command.
        let interrupt = build_interrupt_event(session_id, &mut threading, &sk).unwrap();
        assert_has_seq(&interrupt.note_json);

        // Set-issue command, both linking and clearing.
        for issue in [Some("headway:dave/some-card"), None] {
            let set_issue = build_set_issue_event(issue, session_id, &mut threading, &sk).unwrap();
            assert_has_seq(&set_issue.note_json);
        }

        // Set-title command, both renaming and clearing.
        for title in [Some("headway:dave/some-card"), None] {
            let set_title = build_set_title_event(title, session_id, &mut threading, &sk).unwrap();
            assert_has_seq(&set_title.note_json);
        }

        // Subagent lifecycle note.
        let subagent = build_subagent_event(
            &crate::messages::SubagentInfo::running("t", "d", "Explore"),
            session_id,
            &mut threading,
            &sk,
        )
        .unwrap();
        assert_has_seq(&subagent.note_json);

        // JSONL-derived conversation events (build_events → build_single_event).
        let line = JsonlLine::parse(&format!(
            r#"{{"type":"user","uuid":"x1","parentUuid":null,"sessionId":"{session_id}","timestamp":"2024-01-01T00:00:00Z","cwd":"/tmp","version":"2.0.0","message":{{"role":"user","content":"hello"}}}}"#,
        ))
        .unwrap();
        for ev in build_events(&line, &mut threading, &sk).unwrap() {
            if ev.kind == AI_CONVERSATION_KIND {
                assert_has_seq(&ev.note_json);
            }
        }
    }

    #[test]
    fn test_build_interrupt_event() {
        let session_id = "sess-interrupt";
        let sk = test_secret_key();
        let mut threading = ThreadingState::new();

        let ev = build_interrupt_event(session_id, &mut threading, &sk).unwrap();

        assert_eq!(ev.kind, AI_CONVERSATION_KIND);
        let json = &ev.note_json;
        assert!(json.contains(r#"["role","interrupt"]"#));
        assert!(json.contains(r#"["t","ai-command"]"#));
        assert!(json.contains(&format!(r#"["d","{session_id}"]"#)));
        // No payload beyond the empty object — the session id in the `d` tag is
        // all the host needs.
        assert!(json.contains(r#""content":"{}""#));
    }

    /// A set-issue command round-trips through [`decode_set_issue`]: a URI
    /// links, `None` clears, and either way it is a tagged ai-command.
    #[test]
    fn set_issue_event_round_trips_link_and_clear() {
        let sk = test_secret_key();
        let mut threading = ThreadingState::new();

        let link = build_set_issue_event(
            Some("headway:gamedev/wall-harsh-hip"),
            "s",
            &mut threading,
            &sk,
        )
        .unwrap();
        assert_eq!(link.kind, AI_CONVERSATION_KIND);
        assert!(link.note_json.contains(r#"["role","set_issue"]"#));
        assert!(link.note_json.contains(r#"["t","ai-command"]"#));
        assert!(link.note_json.contains(r#"["d","s"]"#));

        let clear = build_set_issue_event(None, "s", &mut threading, &sk).unwrap();
        // An empty URI is a clear too, not a link to "".
        let empty = build_set_issue_event(Some(""), "s", &mut threading, &sk).unwrap();

        let content = |json: &str| {
            let v: serde_json::Value = serde_json::from_str(json).unwrap();
            v["content"].as_str().unwrap().to_string()
        };
        assert_eq!(
            decode_set_issue(&content(&link.note_json)),
            Some(Some("headway:gamedev/wall-harsh-hip".to_string()))
        );
        assert_eq!(decode_set_issue(&content(&clear.note_json)), Some(None));
        assert_eq!(decode_set_issue(&content(&empty.note_json)), Some(None));
    }

    /// Content that isn't a set-issue payload decodes to `None`, never to a
    /// clear, so a malformed command can't drop a session's link.
    #[test]
    fn decode_set_issue_ignores_malformed_content() {
        assert_eq!(decode_set_issue("{}"), None);
        assert_eq!(decode_set_issue("not json"), None);
        assert_eq!(decode_set_issue(r#"{"issue_url":3}"#), None);
    }

    /// A set-title command round-trips through [`decode_set_title`]: a title
    /// renames, `None` or an empty title clears, and either way it is a tagged
    /// ai-command. A command without the tag decodes to `None`, never a clear.
    #[tokio::test]
    async fn set_title_event_round_trips_rename_and_clear() {
        use nostrdb::{IngestMetadata, Ndb, Transaction};
        use tempfile::TempDir;

        let sk = test_secret_key();
        let mut threading = ThreadingState::new();
        let rename = build_set_title_event(
            Some("headway:dave/wall-harsh-hip"),
            "s",
            &mut threading,
            &sk,
        )
        .unwrap();
        assert_eq!(rename.kind, AI_CONVERSATION_KIND);
        assert!(rename.note_json.contains(r#"["role","set_title"]"#));
        assert!(rename.note_json.contains(r#"["t","ai-command"]"#));
        assert!(rename.note_json.contains(r#"["d","s"]"#));
        let clear = build_set_title_event(None, "s", &mut threading, &sk).unwrap();
        let empty = build_set_title_event(Some(""), "s", &mut threading, &sk).unwrap();
        // An interrupt has no `custom_title` tag: not a set-title payload.
        let untagged = build_interrupt_event("s", &mut threading, &sk).unwrap();

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = nostrdb::Filter::new()
            .kinds([AI_CONVERSATION_KIND as u64])
            .build();
        for event in [&rename, &clear, &empty, &untagged] {
            let sub_id = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
            ndb.process_event_with(&event.to_event_json(), IngestMetadata::new().client(true))
                .expect("ingest failed");
            let _keys = ndb.wait_for_notes(sub_id, 1).await.unwrap();
        }

        let txn = Transaction::new(&ndb).unwrap();
        let decoded = |event: &BuiltEvent| {
            let note = ndb.get_note_by_id(&txn, &event.note_id).unwrap();
            decode_set_title(&note)
        };
        assert_eq!(
            decoded(&rename),
            Some(Some("headway:dave/wall-harsh-hip".to_string()))
        );
        assert_eq!(decoded(&clear), Some(None));
        assert_eq!(decoded(&empty), Some(None));
        assert_eq!(decoded(&untagged), None);
    }

    #[test]
    fn test_decode_permission_response_interrupt() {
        let decoded = decode_permission_response(
            r#"{"decision":"deny","message":"stop here","interrupt":true}"#,
        );

        assert_eq!(
            decoded.response_type,
            crate::messages::PermissionResponseType::Denied
        );
        assert_eq!(decoded.message.as_deref(), Some("stop here"));
        assert!(decoded.cancel_turn);
        // No `auto` key → defaults to false (manual decision).
        assert!(!decoded.auto_accepted);
    }

    #[test]
    fn test_decode_permission_response_auto_accepted() {
        // The runtime allowlist / Auto Accept All records `"auto":true` so the
        // responded row can be reconstructed as expanded on a fresh-machine load.
        let decoded =
            decode_permission_response(r#"{"decision":"allow","message":"","auto":true}"#);

        assert_eq!(
            decoded.response_type,
            crate::messages::PermissionResponseType::Allowed
        );
        assert!(decoded.auto_accepted);
    }

    /// Backward compat: a legacy question-set response, where the answers were
    /// serialized to JSON and escaped *inside* `message` (the old
    /// double-encoding), must still decode. The decoder treats `message` as
    /// opaque text, so the escaped JSON round-trips back out as-is — old events
    /// already stored in nostrdb keep working after the encode switched to prose.
    #[test]
    fn test_decode_permission_response_legacy_answers_json() {
        let legacy = r#"{"decision":"allow","message":"{\"answers\":{\"Languages\":{\"selected\":[\"Rust\"]}}}","interrupt":false}"#;
        let decoded = decode_permission_response(legacy);

        assert_eq!(
            decoded.response_type,
            crate::messages::PermissionResponseType::Allowed
        );
        assert_eq!(
            decoded.message.as_deref(),
            Some(r#"{"answers":{"Languages":{"selected":["Rust"]}}}"#),
            "the legacy escaped-JSON message decodes back intact"
        );
        assert!(!decoded.cancel_turn);
        // Legacy events predate the `auto` key → defaults to false.
        assert!(!decoded.auto_accepted);
    }

    #[test]
    fn test_build_session_state_event() {
        let sk = test_secret_key();

        let event = build_session_state_event(
            &crate::session_loader::SessionState {
                claude_session_id: "sess-state-test".into(),
                title: "Fix the login bug".into(),
                custom_title: Some("My Custom Title".into()),
                cwd: "/tmp/project".into(),
                status: "working".into(),
                indicator: Some("needs_input".into()),
                hostname: "my-laptop".into(),
                home_dir: "/home/testuser".into(),
                backend: Some("claude".into()),
                permission_mode: Some("plan".into()),
                issue_url: Some("headway:dave/some-card-ref".into()),
                created_at: 1_770_000_000,
                ..Default::default()
            },
            &sk,
        )
        .unwrap();

        assert_eq!(event.kind, AI_SESSION_STATE_KIND);

        let json = &event.note_json;
        // Kind 31988 (parameterized replaceable)
        assert!(json.contains("31988"));
        // Has d tag for replacement
        assert!(json.contains(r#""d","sess-state-test"#));
        // Has discoverability tags
        assert!(json.contains(r#""t","ai-session-state"#));
        assert!(json.contains(r#""t","ai-conversation"#));
        // Content has state fields
        assert!(json.contains("Fix the login bug"));
        assert!(json.contains("working"));
        assert!(json.contains("/tmp/project"));
        assert!(json.contains(r#""hostname","my-laptop"#));
        assert!(json.contains(r#""backend","claude"#));
        assert!(json.contains(r#""permission-mode","plan"#));
        assert!(json.contains(r#""issue_url","headway:dave/some-card-ref"#));
        // created_at is the caller-supplied value (monotonic per session)
        assert!(json.contains(r#""created_at":1770000000"#), "json: {json}");
    }

    #[test]
    fn spawn_command_has_no_resume_tags() {
        let sk = test_secret_key();
        let event = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions::default(),
            "spawn-1",
            None,
            &sk,
        )
        .unwrap();

        assert_eq!(event.kind, AI_SESSION_COMMAND_KIND);
        let json = &event.note_json;
        assert!(json.contains(r#""command","spawn_session"#), "json: {json}");
        assert!(json.contains(r#""target_host","host-a"#));
        assert!(json.contains(r#""cwd","/tmp/proj"#));
        assert!(json.contains(r#""backend","claude"#));
        assert!(json.contains(r#""spawn_id","spawn-1"#));
        // A plain spawn never carries resume identity.
        assert!(!json.contains("resume_session_id"), "json: {json}");
        assert!(!json.contains(r#""session_id"#), "json: {json}");
        // No title override → no custom_title tag on the command.
        assert!(!json.contains("custom_title"), "json: {json}");
        // No prompt → no prompt tag on the command.
        assert!(!json.contains(r#""prompt"#), "json: {json}");
        // No permission mode → no tag, so the host keeps its own default. This is
        // also what an older CLI's command looks like to a newer host.
        assert!(!json.contains("permission_mode"), "json: {json}");
        // No idempotency key → no tag, so the host has nothing to dedupe on.
        assert!(!json.contains("idempotency_key"), "json: {json}");
        // No issue → no tag, so the session links nothing.
        assert!(!json.contains("issue_url"), "json: {json}");
    }

    /// A spawn's issue rides the command so the host can copy it onto the new
    /// session's state; a resume keeps the issue its rehydrated state carries,
    /// so the builder drops it with the other new-session-only tags.
    #[test]
    fn spawn_command_carries_issue_url_on_new_spawns_only() {
        let sk = test_secret_key();
        let opts = SpawnOptions {
            issue_url: Some("headway:dave/some-card-ref"),
            ..Default::default()
        };
        let spawn =
            build_spawn_command_event("host-a", "/tmp/proj", "claude", &opts, "spawn-1", None, &sk)
                .unwrap();
        assert!(
            spawn
                .note_json
                .contains(r#""issue_url","headway:dave/some-card-ref"#),
            "json: {}",
            spawn.note_json
        );

        let resume = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &opts,
            "spawn-1",
            Some(&ResumeSpawn {
                target_session_id: "sess-1",
                cli_session_id: "cli-1",
            }),
            &sk,
        )
        .unwrap();
        assert!(
            !resume.note_json.contains("issue_url"),
            "json: {}",
            resume.note_json
        );
    }

    /// A spawn under a profile names it on the command, so the host runs the
    /// session under it; a plain spawn and a resume carry no `profile` tag.
    #[test]
    fn spawn_command_carries_the_profile_on_new_sessions_only() {
        let sk = test_secret_key();
        let opts = SpawnOptions {
            profile: Some("hydra"),
            ..Default::default()
        };
        let spawn =
            build_spawn_command_event("host-a", "/tmp/proj", "claude", &opts, "spawn-1", None, &sk)
                .unwrap();
        assert!(
            spawn.note_json.contains(r#"["profile","hydra"]"#),
            "json: {}",
            spawn.note_json
        );

        let plain = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &Default::default(),
            "spawn-1",
            None,
            &sk,
        )
        .unwrap();
        assert!(
            !plain.note_json.contains("profile"),
            "json: {}",
            plain.note_json
        );

        let resume = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &opts,
            "spawn-1",
            Some(&ResumeSpawn {
                target_session_id: "sess-1",
                cli_session_id: "cli-1",
            }),
            &sk,
        )
        .unwrap();
        assert!(
            !resume.note_json.contains("profile"),
            "json: {}",
            resume.note_json
        );
    }

    /// A spawn under a profile is a different request from the same spawn on
    /// the plain backend, and a plain spawn's key doesn't move with the field.
    #[test]
    fn spawn_idempotency_key_covers_the_profile() {
        let plain = SpawnOptions {
            title: Some("t"),
            ..Default::default()
        };
        let hydra = SpawnOptions {
            profile: Some("hydra"),
            ..plain
        };
        let empty = SpawnOptions {
            profile: Some(""),
            ..plain
        };
        let key = |o: &SpawnOptions<'_>| spawn_idempotency_key("h", "/c", "claude", o);
        assert_ne!(key(&plain), key(&hydra));
        assert_eq!(key(&plain), key(&empty));
    }

    /// A spawn under an agent spec names its slug on the command with the
    /// kind-31988 tag the host copies it to; a resume never carries one, and
    /// the spec changes the spawn's idempotency key without colliding with a
    /// profile of the same slug.
    #[test]
    fn spawn_command_carries_the_spec_on_new_sessions_only() {
        let sk = test_secret_key();
        let opts = SpawnOptions {
            spec: Some("butler"),
            ..Default::default()
        };
        let spawn =
            build_spawn_command_event("host-a", "/tmp/proj", "openai", &opts, "spawn-1", None, &sk)
                .unwrap();
        assert!(
            spawn.note_json.contains(r#"["agent-spec","butler"]"#),
            "json: {}",
            spawn.note_json
        );

        let resume = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "openai",
            &opts,
            "spawn-1",
            Some(&ResumeSpawn {
                target_session_id: "sess-1",
                cli_session_id: "cli-1",
            }),
            &sk,
        )
        .unwrap();
        assert!(
            !resume.note_json.contains("agent-spec"),
            "json: {}",
            resume.note_json
        );

        let key = |o: &SpawnOptions<'_>| spawn_idempotency_key("h", "/c", "openai", o);
        let as_profile = SpawnOptions {
            profile: Some("butler"),
            ..Default::default()
        };
        assert_ne!(key(&opts), key(&SpawnOptions::default()));
        assert_ne!(key(&opts), key(&as_profile));
    }

    #[test]
    fn spawn_command_carries_idempotency_key_when_set() {
        let sk = test_secret_key();
        let keyed = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                idempotency_key: Some("abc123"),
                ..Default::default()
            },
            "spawn-1",
            None,
            &sk,
        )
        .unwrap();
        assert!(
            keyed.note_json.contains(r#""idempotency_key","abc123"#),
            "json: {}",
            keyed.note_json
        );

        // An empty key is treated as absent (no stray tag for a host to match on).
        let empty = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                idempotency_key: Some(""),
                ..Default::default()
            },
            "spawn-1",
            None,
            &sk,
        )
        .unwrap();
        assert!(
            !empty.note_json.contains("idempotency_key"),
            "json: {}",
            empty.note_json
        );
    }

    /// A resume names the session it revives, so reviving it twice is already
    /// idempotent — the key would be noise, and the builder drops it with the
    /// other new-session-only tags.
    #[test]
    fn resume_command_drops_the_idempotency_key() {
        let sk = test_secret_key();
        let event = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                idempotency_key: Some("abc123"),
                ..Default::default()
            },
            "spawn-1",
            Some(&ResumeSpawn {
                target_session_id: "sess-1",
                cli_session_id: "cli-1",
            }),
            &sk,
        )
        .unwrap();

        assert!(
            event.note_json.contains(r#""command","resume_session"#),
            "json: {}",
            event.note_json
        );
        assert!(
            !event.note_json.contains("idempotency_key"),
            "json: {}",
            event.note_json
        );
    }

    /// The property the whole dedupe rests on: re-issuing the *same* request
    /// derives the *same* key, with nothing carried over between the two calls.
    #[test]
    fn spawn_idempotency_key_is_stable_across_identical_requests() {
        let opts = || SpawnOptions {
            title: Some("Fix the parser"),
            prompt: Some("read crates/foo and fix it"),
            permission_mode: Some("plan"),
            ..Default::default()
        };

        let first = spawn_idempotency_key("host-a", "/tmp/proj", "claude", &opts());
        let second = spawn_idempotency_key("host-a", "/tmp/proj", "claude", &opts());

        assert_eq!(first, second);
        // 128 bits, hex-encoded.
        assert_eq!(first.len(), 32, "key: {first}");
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()), "key: {first}");
    }

    /// Every field that decides *what session you get* must change the key, or
    /// two different requests would dedupe onto one session.
    #[test]
    fn spawn_idempotency_key_changes_with_every_request_field() {
        let base_opts = SpawnOptions {
            title: Some("t"),
            prompt: Some("p"),
            permission_mode: Some("plan"),
            ..Default::default()
        };
        let base = spawn_idempotency_key("host-a", "/tmp/proj", "claude", &base_opts);

        let variants = [
            (
                "host",
                spawn_idempotency_key("host-b", "/tmp/proj", "claude", &base_opts),
            ),
            (
                "cwd",
                spawn_idempotency_key("host-a", "/tmp/other", "claude", &base_opts),
            ),
            (
                "backend",
                spawn_idempotency_key("host-a", "/tmp/proj", "codex", &base_opts),
            ),
            (
                "title",
                spawn_idempotency_key(
                    "host-a",
                    "/tmp/proj",
                    "claude",
                    &SpawnOptions {
                        title: Some("t2"),
                        ..base_opts
                    },
                ),
            ),
            (
                "prompt",
                spawn_idempotency_key(
                    "host-a",
                    "/tmp/proj",
                    "claude",
                    &SpawnOptions {
                        prompt: Some("p2"),
                        ..base_opts
                    },
                ),
            ),
            (
                "permission_mode",
                spawn_idempotency_key(
                    "host-a",
                    "/tmp/proj",
                    "claude",
                    &SpawnOptions {
                        permission_mode: Some("acceptEdits"),
                        ..base_opts
                    },
                ),
            ),
            (
                "model",
                spawn_idempotency_key(
                    "host-a",
                    "/tmp/proj",
                    "claude",
                    &SpawnOptions {
                        model: Some("sonnet"),
                        ..base_opts
                    },
                ),
            ),
            (
                "issue_url",
                spawn_idempotency_key(
                    "host-a",
                    "/tmp/proj",
                    "claude",
                    &SpawnOptions {
                        issue_url: Some("headway:dave/other-card"),
                        ..base_opts
                    },
                ),
            ),
        ];

        for (field, key) in variants {
            assert_ne!(base, key, "changing {field} must change the key");
        }
    }

    /// The key names the request, so it cannot be an input to itself: deriving
    /// against `opts` you are about to stamp the result onto must be a no-op.
    #[test]
    fn spawn_idempotency_key_ignores_any_key_already_set() {
        let plain = spawn_idempotency_key(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                title: Some("t"),
                ..Default::default()
            },
        );
        let restamped = spawn_idempotency_key(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                title: Some("t"),
                idempotency_key: Some("some-earlier-key"),
                ..Default::default()
            },
        );

        assert_eq!(plain, restamped);
    }

    /// Length-prefixing, concretely: two requests whose fields concatenate to the
    /// same bytes are still different requests and must get different keys.
    /// Without the prefix both would hash `"ab"` and silently share a key.
    #[test]
    fn spawn_idempotency_key_distinguishes_field_boundaries() {
        let split_left = spawn_idempotency_key(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                title: Some("ab"),
                prompt: Some(""),
                ..Default::default()
            },
        );
        let split_right = spawn_idempotency_key(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                title: Some("a"),
                prompt: Some("b"),
                ..Default::default()
            },
        );

        assert_ne!(split_left, split_right);
    }

    #[test]
    fn spawn_command_carries_custom_title_when_set() {
        let sk = test_secret_key();
        // A non-empty title rides the command as a custom_title tag...
        let titled = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                title: Some("Fix the parser"),
                ..Default::default()
            },
            "spawn-1",
            None,
            &sk,
        )
        .unwrap();
        assert!(
            titled
                .note_json
                .contains(r#""custom_title","Fix the parser"#),
            "json: {}",
            titled.note_json
        );

        // ...but an empty title is treated as absent (no stray tag).
        let empty = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                title: Some(""),
                ..Default::default()
            },
            "spawn-1",
            None,
            &sk,
        )
        .unwrap();
        assert!(
            !empty.note_json.contains("custom_title"),
            "json: {}",
            empty.note_json
        );
    }

    #[test]
    fn spawn_command_carries_prompt_when_set() {
        let sk = test_secret_key();
        // A non-empty prompt rides the command as a `prompt` tag, so the host can
        // start the new session with its first message.
        let prompted = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                prompt: Some("do the thing"),
                ..Default::default()
            },
            "spawn-1",
            None,
            &sk,
        )
        .unwrap();
        assert!(
            prompted.note_json.contains(r#""prompt","do the thing"#),
            "json: {}",
            prompted.note_json
        );

        // An empty prompt is treated as absent (no stray tag).
        let empty = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                prompt: Some(""),
                ..Default::default()
            },
            "spawn-1",
            None,
            &sk,
        )
        .unwrap();
        assert!(
            !empty.note_json.contains(r#""prompt"#),
            "json: {}",
            empty.note_json
        );

        // A resume never carries a prompt even if one is passed.
        let resume = ResumeSpawn {
            target_session_id: "dead-session",
            cli_session_id: "cli-uuid",
        };
        let resumed = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                prompt: Some("ignored on resume"),
                ..Default::default()
            },
            "spawn-2",
            Some(&resume),
            &sk,
        )
        .unwrap();
        assert!(
            !resumed.note_json.contains(r#""prompt"#),
            "json: {}",
            resumed.note_json
        );
    }

    #[test]
    fn spawn_command_carries_permission_mode_when_set() {
        let sk = test_secret_key();
        // A mode rides the command as a `permission_mode` tag, so the host starts
        // the session's backend in it rather than in the host's own default.
        let planned = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                permission_mode: Some("plan"),
                ..Default::default()
            },
            "spawn-1",
            None,
            &sk,
        )
        .unwrap();
        assert!(
            planned.note_json.contains(r#""permission_mode","plan"#),
            "json: {}",
            planned.note_json
        );

        // An empty mode is treated as absent (no stray tag).
        let empty = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                permission_mode: Some(""),
                ..Default::default()
            },
            "spawn-1",
            None,
            &sk,
        )
        .unwrap();
        assert!(
            !empty.note_json.contains("permission_mode"),
            "json: {}",
            empty.note_json
        );

        // A resume revives a session that already has a saved mode, so the tag is
        // suppressed there even if one is passed.
        let resume = ResumeSpawn {
            target_session_id: "dead-session",
            cli_session_id: "cli-uuid",
        };
        let resumed = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions {
                permission_mode: Some("plan"),
                ..Default::default()
            },
            "spawn-2",
            Some(&resume),
            &sk,
        )
        .unwrap();
        assert!(
            !resumed.note_json.contains("permission_mode"),
            "json: {}",
            resumed.note_json
        );
    }

    /// A model rides a new spawn verbatim as a `model` tag; an empty one, or one
    /// passed on a resume (which keeps the model its saved state names), puts no
    /// tag on the wire.
    #[test]
    fn spawn_command_carries_model_on_new_spawns_only() {
        let sk = test_secret_key();
        let build = |model: &str, resume: Option<&ResumeSpawn<'_>>| {
            build_spawn_command_event(
                "host-a",
                "/tmp/proj",
                "claude",
                &SpawnOptions {
                    model: Some(model),
                    ..Default::default()
                },
                "spawn-1",
                resume,
                &sk,
            )
            .unwrap()
            .note_json
        };

        let json = build("claude-opus-5-5", None);
        assert!(
            json.contains(r#"["model","claude-opus-5-5"]"#),
            "json: {json}"
        );

        let json = build("", None);
        assert!(!json.contains(r#"["model""#), "json: {json}");

        let resume = ResumeSpawn {
            target_session_id: "dead-session",
            cli_session_id: "cli-uuid",
        };
        let json = build("sonnet", Some(&resume));
        assert!(!json.contains(r#"["model""#), "json: {json}");
    }

    /// Every mode the vocabulary declares is stampable on a spawn command, so the
    /// CLI can offer the whole list without a mode that silently fails to travel.
    #[test]
    fn every_permission_mode_rides_the_spawn_command() {
        let sk = test_secret_key();
        for mode in crate::permission_mode::PERMISSION_MODES {
            let event = build_spawn_command_event(
                "host-a",
                "/tmp/proj",
                "claude",
                &SpawnOptions {
                    permission_mode: Some(mode),
                    ..Default::default()
                },
                "spawn-1",
                None,
                &sk,
            )
            .unwrap();
            assert!(
                event
                    .note_json
                    .contains(&format!(r#""permission_mode","{mode}""#)),
                "mode {mode} missing from json: {}",
                event.note_json
            );
        }
    }

    #[test]
    fn resume_command_carries_target_and_cli_session() {
        let sk = test_secret_key();
        let resume = ResumeSpawn {
            target_session_id: "d-tag-of-dead-session",
            cli_session_id: "claude-cli-uuid",
        };
        let event = build_spawn_command_event(
            "host-a",
            "/tmp/proj",
            "claude",
            &SpawnOptions::default(),
            "spawn-2",
            Some(&resume),
            &sk,
        )
        .unwrap();

        let json = &event.note_json;
        // The discriminator flips so the host takes its resume branch.
        assert!(
            json.contains(r#""command","resume_session"#),
            "json: {json}"
        );
        // The session to revive + the id for `claude --resume`.
        assert!(
            json.contains(r#""session_id","d-tag-of-dead-session"#),
            "json: {json}"
        );
        assert!(
            json.contains(r#""resume_session_id","claude-cli-uuid"#),
            "json: {json}"
        );
    }

    /// Monotonic per-session `created_at`: when wall-clock hasn't advanced past
    /// the last published state event, the next one still gets a strictly
    /// greater timestamp so the newest revision always wins replaceable
    /// resolution and the receive-side guard (the "NeedsInput floats" fix).
    #[test]
    fn next_state_created_at_is_strictly_monotonic() {
        // Same second as last publish -> advance past it.
        assert_eq!(next_state_created_at(100, 100), 101);
        assert_eq!(next_state_created_at(100, 105), 106);
        // Wall-clock has moved on -> use real time.
        assert_eq!(next_state_created_at(200, 105), 200);
        // A burst within one second keeps strictly increasing.
        let mut last = 0;
        let mut prev = 0;
        for _ in 0..5 {
            last = next_state_created_at(500, last);
            assert!(last > prev, "must strictly increase: {prev} -> {last}");
            prev = last;
        }
    }

    #[test]
    fn test_wrap_pns() {
        let sk = test_secret_key();
        let pns_keys = nostrdb_net::pns::derive_pns_keys(&sk);

        let inner = r#"{"kind":1988,"content":"hello","tags":[],"created_at":0,"pubkey":"abc","id":"def","sig":"ghi"}"#;
        let wrapped = wrap_pns(inner, &pns_keys).unwrap();

        // Outer event should be kind 1080
        assert!(wrapped.contains("1080"));
        // Should NOT contain the plaintext inner content
        assert!(!wrapped.contains("hello"));
        // Should be valid JSON
        assert!(serde_json::from_str::<serde_json::Value>(&wrapped).is_ok());
    }

    /// Verify that permission_request events participate in the seq counter,
    /// producing correct ordering when interleaved with tool_call events.
    #[test]
    fn test_permission_request_seq_interleaves_with_tool_calls() {
        let sk = test_secret_key();
        let mut threading = ThreadingState::new();

        // Build a tool_call event (simulating an assistant message with a tool use)
        let tool_call_line = JsonlLine::parse(
            r#"{"type":"assistant","uuid":"u1","sessionId":"seq-interleave","timestamp":"2026-02-09T20:00:01Z","cwd":"/tmp","version":"2.0.64","message":{"role":"assistant","model":"claude-opus-4-5-20251101","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}}]}}"#,
        ).unwrap();
        let tool_events = build_events(&tool_call_line, &mut threading, &sk).unwrap();
        // tool_call event should have seq=0
        assert!(
            tool_events[0].note_json.contains(r#""seq","0"#),
            "tool_call should have seq=0"
        );
        assert_eq!(threading.seq(), 1);

        // Build a permission_request event (should get seq=1)
        let perm_id = uuid::Uuid::new_v4();
        let tool_input = serde_json::json!({"command": "rm -rf /tmp/test"});
        let perm_event = build_permission_request_event(
            &perm_id,
            "Bash",
            &tool_input,
            "seq-interleave",
            &mut threading,
            &sk,
        )
        .unwrap();
        assert!(
            perm_event.note_json.contains(r#""seq","1"#),
            "permission_request should have seq=1"
        );
        assert_eq!(threading.seq(), 2);

        // Build a tool_result event (should get seq=2)
        let tool_result_line = JsonlLine::parse(
            r#"{"type":"user","uuid":"u2","parentUuid":"u1","sessionId":"seq-interleave","timestamp":"2026-02-09T20:00:01Z","cwd":"/tmp","version":"2.0.64","message":{"role":"user","content":[{"tool_use_id":"toolu_1","type":"tool_result","content":"file1.txt\nfile2.txt"}]}}"#,
        ).unwrap();
        let result_events = build_events(&tool_result_line, &mut threading, &sk).unwrap();
        assert!(
            result_events[0].note_json.contains(r#""seq","2"#),
            "tool_result should have seq=2"
        );
        assert_eq!(threading.seq(), 3);
    }

    /// Verify that events with the same created_at but different seq tags
    /// are sorted correctly, simulating the mobile sync scenario.
    #[tokio::test]
    async fn test_reconstruction_ordering_with_permission_requests() {
        use nostrdb::{IngestMetadata, Ndb, Transaction};
        use tempfile::TempDir;

        let sk = test_secret_key();
        let mut threading = ThreadingState::new();
        let session_id = "ordering-test";

        // Build events: user → tool_call → permission_request → tool_result
        let user_line = JsonlLine::parse(
            &format!(
                r#"{{"type":"user","uuid":"u1","parentUuid":null,"sessionId":"{}","timestamp":"2026-02-09T20:00:01Z","cwd":"/tmp","version":"2.0.64","message":{{"role":"user","content":"run a command"}}}}"#,
                session_id
            ),
        ).unwrap();
        let user_events = build_events(&user_line, &mut threading, &sk).unwrap();

        let tool_call_line = JsonlLine::parse(
            &format!(
                r#"{{"type":"assistant","uuid":"u2","parentUuid":"u1","sessionId":"{}","timestamp":"2026-02-09T20:00:01Z","cwd":"/tmp","version":"2.0.64","message":{{"role":"assistant","model":"claude-opus-4-5-20251101","content":[{{"type":"tool_use","id":"toolu_1","name":"Bash","input":{{"command":"rm -rf /tmp/test"}}}}]}}}}"#,
                session_id
            ),
        ).unwrap();
        let tool_call_events = build_events(&tool_call_line, &mut threading, &sk).unwrap();

        let perm_id = uuid::Uuid::new_v4();
        let tool_input = serde_json::json!({"command": "rm -rf /tmp/test"});
        let perm_event = build_permission_request_event(
            &perm_id,
            "Bash",
            &tool_input,
            session_id,
            &mut threading,
            &sk,
        )
        .unwrap();

        // Collect all kind-1988 events
        let mut all_events = Vec::new();
        all_events.extend(
            user_events
                .iter()
                .filter(|e| e.kind == AI_CONVERSATION_KIND),
        );
        all_events.push(&perm_event); // permission_request
        all_events.extend(
            tool_call_events
                .iter()
                .filter(|e| e.kind == AI_CONVERSATION_KIND),
        );

        // Ingest events into ndb in REVERSED order (simulating relay out-of-order delivery)
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();

        let filter = nostrdb::Filter::new()
            .kinds([AI_CONVERSATION_KIND as u64])
            .build();

        // Ingest in reverse to simulate out-of-order relay delivery
        for event in all_events.iter().rev() {
            let sub_id = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
            ndb.process_event_with(&event.to_event_json(), IngestMetadata::new().client(true))
                .expect("ingest failed");
            let _keys = ndb.wait_for_notes(sub_id, 1).await.unwrap();
        }

        // Query and sort the same way session_loader does: (created_at, seq)
        let txn = Transaction::new(&ndb).unwrap();
        let results = ndb.query(&txn, &[filter], 100).unwrap();
        let mut notes: Vec<_> = results
            .iter()
            .filter_map(|qr| ndb.get_note_by_key(&txn, qr.note_key).ok())
            .collect();

        notes.sort_by_key(|note| {
            let seq = get_tag_value(note, "seq")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(u32::MAX);
            (note.created_at(), seq)
        });

        // Extract roles in sorted order
        let roles: Vec<_> = notes
            .iter()
            .filter_map(|n| get_tag_value(n, "role"))
            .collect();

        // Single-block assistant tool_use keeps role "assistant" (split only
        // happens with multiple content blocks). The key invariant is that
        // permission_request comes AFTER the assistant/tool_call event.
        assert_eq!(
            roles,
            vec!["user", "assistant", "permission_request"],
            "permission_request must come after assistant tool_call, got: {:?}",
            roles
        );
    }
}
