use agentium_core::agent_spec::{Containment, SpecOverrides};
use agentium_core::session_events::SessionRelation;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::agent_status::AgentStatus;
use crate::backend::{BackendChoice, BackendType};
use crate::card_titles::CardTitles;
use crate::config::AiMode;
use crate::focus_queue::FocusPriority;
use crate::git_status::GitStatusCache;
use crate::messages::{
    CompactionInfo, ExecutedTool, QuestionAnswer, RunningTool, SessionInfo, SubagentInfo,
    SubagentStatus,
};
use crate::session_events::ThreadingState;
use crate::turn_rows::TurnRows;
use crate::ui::BlockNav;
use crate::{DaveApiResponse, Message};
pub use agentium_core::session_loader::TurnSpan;
use claude_agent_sdk_rs::PermissionMode;
use uuid::Uuid;

pub type SessionId = u32;

mod attachments;
mod lineage;
mod screenshot;
mod section_tree;
mod subagent;
pub use attachments::{compose_message, stage_path, ATTACHED_FILES_HEADER};
pub use lineage::{Edge, EdgeKind, Nesting, Place};
pub use screenshot::{land_saves, screenshot_dir, ScreenshotSave};
pub use section_tree::{Header, Rows, Section, SectionTree};
pub use subagent::{composer_block, parent_instruction, SubagentMessage, SubagentOf};

/// A user message bound for a session's backend: a remote client's message,
/// or the first prompt a spawn command carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionMessage {
    /// The session the message is for.
    pub session_id: SessionId,
    /// What the user wrote.
    pub text: String,
}

/// Current wall-clock time as unix seconds, matching the resolution of nostr
/// `created_at`. Used to stamp and age `ChatSession::last_activity`.
pub(crate) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// How long a session has spent working: its finished turns' total, and when
/// the turn now running started.
///
/// Foreground turns only, from dispatch (or a wake-up turn's start) to turn
/// end; a background subagent that outlives its turn doesn't count. Read from
/// the chat ([`ChatSession::walltime`]): the finished turns are its
/// [`TurnSpan`]s, which every device folds from the same turn-end markers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Walltime {
    /// Seconds spent over the finished turns.
    pub worked_secs: u64,
    /// When the running turn started, in unix seconds; `None` when idle.
    pub working_since: Option<u64>,
}

impl Walltime {
    /// Seconds spent working as of `now` (unix seconds): the finished turns
    /// plus the running one so far.
    pub fn total_at(&self, now: u64) -> u64 {
        let running = self
            .working_since
            .map_or(0, |since| now.saturating_sub(since));
        self.worked_secs + running
    }
}

/// Which turn of its chat a turn is: the first turn this host starts is 1, and
/// each turn it starts after that one ends is the next. [`TurnSeq::NONE`] is
/// before the first.
///
/// Work done once per turn (a child's report to its parent) records the seq it
/// did it for, rather than a marker read off the chat's shape. Local only for
/// now: the turn-end marker doesn't carry it yet, so a remote session reads
/// [`TurnSeq::NONE`], and a restart numbers the turns from 1 again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct TurnSeq(u64);

impl TurnSeq {
    /// Before the chat's first turn.
    pub const NONE: TurnSeq = TurnSeq(0);

    /// How many turns started after `earlier` up to and including this one, or
    /// `None` when `earlier` is the later of the two.
    pub fn turns_since(self, earlier: TurnSeq) -> Option<u64> {
        self.0.checked_sub(earlier.0)
    }

    /// The turn after this one.
    fn next(self) -> TurnSeq {
        TurnSeq(self.0 + 1)
    }
}

/// A chat's finished turns, oldest first, with the seconds they add up to kept
/// beside them so the walltime never walks the list, and the seq of the last
/// turn started.
#[derive(Debug, Default)]
pub struct Turns {
    spans: Vec<TurnSpan>,
    worked_secs: u64,
    started: TurnSeq,
}

impl Turns {
    /// The last turn started: the running one, else the last to end.
    pub fn last_started(&self) -> TurnSeq {
        self.started
    }

    /// Number the turn starting now.
    fn start(&mut self) {
        self.started = self.started.next();
    }

    /// The finished turns, oldest first.
    pub fn spans(&self) -> &[TurnSpan] {
        &self.spans
    }

    /// The seconds the finished turns add up to.
    pub fn worked_secs(&self) -> u64 {
        self.worked_secs
    }

    fn push(&mut self, span: TurnSpan) {
        self.worked_secs += span.duration_secs();
        self.spans.push(span);
    }

    /// Replace the spans. The turn count stays: a chat replace re-derives
    /// where the turns ended, not how many this host has started.
    fn set(&mut self, spans: Vec<TurnSpan>) {
        self.worked_secs = spans.iter().map(TurnSpan::duration_secs).sum();
        self.spans = spans;
    }
}

/// When a chat row was written, for the rows that know: a user message or an
/// assistant reply.
pub(crate) fn row_time(message: &Message) -> Option<u64> {
    match message {
        Message::User(user) => user.sent_at,
        Message::Assistant(reply) => reply.sent_at(),
        _ => None,
    }
}

/// Convert PermissionMode to a stable string for nostr tags.
pub fn permission_mode_to_str(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Default => "default",
        PermissionMode::Plan => "plan",
        PermissionMode::AcceptEdits => "accept_edits",
        PermissionMode::Auto => "auto",
        PermissionMode::BypassPermissions => "bypass",
    }
}

/// Parse PermissionMode from a nostr tag string.
pub fn permission_mode_from_str(s: &str) -> PermissionMode {
    match s {
        "plan" => PermissionMode::Plan,
        "accept_edits" => PermissionMode::AcceptEdits,
        "auto" => PermissionMode::Auto,
        "bypass" => PermissionMode::BypassPermissions,
        _ => PermissionMode::Default,
    }
}

/// Whether this session runs locally or is observed remotely via relays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionSource {
    /// Local Claude process running on this machine.
    #[default]
    Local,
    /// Remote session observed via relay events (no local process).
    Remote,
}

/// Session metadata for display in chat headers
pub struct SessionDetails {
    pub title: String,
    /// User-set title that takes precedence over the auto-generated one.
    pub custom_title: Option<String>,
    /// The issue this session works, as a URI such as
    /// `headway:<board>/<word-id>` — set when it was spawned with
    /// `agentium spawn --issue-url`, and synced through kind-31988 state.
    /// `s` in normal mode opens it.
    pub issue_url: Option<String>,
    /// The `agentium:` ref of the session that spawned this one (its
    /// `parent-session`), set from the spawn command and synced through
    /// kind-31988 state. `None` when a person spawned it, or it predates lineage.
    pub parent_session: Option<String>,
    /// How this session relates to [`parent_session`](Self::parent_session).
    pub relation: SessionRelation,
    pub hostname: String,
    pub cwd: Option<PathBuf>,
    /// Home directory of the machine where this session originated.
    /// Used to abbreviate cwd paths for remote sessions.
    pub home_dir: String,
    /// Display slug of the project the cwd belongs to (git repo root basename).
    /// `None` until resolved; grouping then falls back to deriving it from `cwd`.
    /// See [`crate::worktree::project_for`].
    pub project_slug: Option<String>,
    /// Git repo root shared by all the project's worktrees — the grouping key
    /// that keeps worktrees of one repo under a single sidebar project instead of
    /// scattering per-cwd. `None` until resolved (grouping falls back to `cwd`).
    pub project_root: Option<PathBuf>,
    /// User-requested model override for new backend requests and clones.
    ///
    /// `None` means "let the backend choose its default model".
    pub requested_model: Option<String>,
    /// The backend profile the session runs under: the slug of a kind-31992
    /// [`BackendProfile`](agentium_core::config::BackendProfile), whose env
    /// overlays the Claude backend's (see `backend::shared::session_env`).
    /// `None` runs on the plain backend. Set when the session is created and
    /// fixed for its life; a slug this host has no profile for fails every
    /// turn rather than falling back (see `stream_events::dispatch_turn`).
    pub profile: Option<String>,
    /// The agent spec the session runs under, by slug (e.g. `butler`): its
    /// turns go to the native loop on the spec's model, with the spec's
    /// prompt, tools and budget (see `spec_runner`). `None` runs under no
    /// spec. Set when the session is created and fixed for its life, like
    /// `profile`; a slug this host has no spec for fails every turn.
    pub agent_spec: Option<String>,
    /// What this session changes about its spec's prompt and budget, for
    /// it alone (a spawn's `--system-prompt`, `--max-steps`, …). Its model
    /// override is `requested_model`. Set at spawn and fixed for its life,
    /// like `agent_spec`; synced through the kind-31988 `spec-*` tags.
    pub spec_overrides: SpecOverrides,
    /// Where the spec's tools run (in notedeck, on the host, in a
    /// sandbox), taken from the spec each time a turn dispatches on its
    /// runner, so it names where the last turn actually ran. Synced through
    /// kind-31988 state as its own `containment` tag, which is how a remote
    /// observer, who has no copy of the spec, learns it. `None` under no
    /// spec, and before a spec session's first turn.
    pub containment: Option<Containment>,
    /// The trigger conversation this session holds,
    /// `<spec>:<source>:<meta value>`: a spec's `session: {per: …}` trigger
    /// spawned it, and later events of that conversation are sent into it
    /// (see `spec_triggers`). Set at spawn and fixed for its life, synced
    /// through the kind-31988 `conversation` tag; a clone doesn't copy it,
    /// so one conversation never has two sessions. `None` for every other
    /// session.
    pub conversation: Option<String>,
    /// Model currently reported by the backend for display.
    ///
    /// This may differ from `requested_model` if the backend resolved an alias
    /// to a concrete version or fell back to a different model.
    pub model: Option<String>,
}

impl SessionDetails {
    /// Returns custom_title if set, otherwise the auto-generated title.
    pub fn display_title(&self) -> &str {
        self.custom_title.as_deref().unwrap_or(&self.title)
    }

    /// The strings that may name the card this session works, trimmed: its
    /// title, then its [`issue_url`](Self::issue_url). Each is a card only
    /// once a lookup of it found an outline (see
    /// [`CardTitles::is_card`](crate::card_titles::CardTitles::is_card)), so
    /// these are what the lookups are made for.
    pub fn card_candidates(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.display_title())
            .chain(self.issue_url.as_deref())
            .map(str::trim)
    }

    /// The session's title, trimmed, when the whole of it is a reference to
    /// a card, as `titles` last looked it up (a session autowork spawned is
    /// titled `headway:<board>/<word-id>`). A title that is some other
    /// reference, such as an `agentium:` session, isn't a card.
    pub fn title_ref(&self, titles: &CardTitles) -> Option<&str> {
        let title = self.display_title().trim();
        titles.is_card(title).then_some(title)
    }

    /// The card this session works, as its ref: its
    /// [`title_ref`](Self::title_ref), else its [`issue_url`](Self::issue_url)
    /// when `titles` holds that as a card. The session list sorts the
    /// sessions sharing one next to each other, each on its own row.
    pub fn card_ref(&self, titles: &CardTitles) -> Option<&str> {
        self.title_ref(titles).or_else(|| {
            let url = self.issue_url.as_deref()?.trim();
            titles.is_card(url).then_some(url)
        })
    }

    /// Returns a human-friendly model name for display.
    ///
    /// Converts raw model IDs like "claude-opus-4-6-20250514" to "Opus 4.6",
    /// "gpt-5.2-codex" to "GPT-5.2 Codex", etc.
    pub fn display_model(&self) -> Option<&str> {
        self.model.as_deref().map(friendly_model_name)
    }

    /// Resolve the model to use for an API request.
    ///
    /// Returns the user-selected model if set, otherwise `None` to let
    /// the backend use its own default.
    pub fn resolve_model(&self) -> Option<String> {
        self.requested_model.clone()
    }
}

/// Table mapping model ID prefixes to human-friendly display names.
///
/// Entries are checked in order; the first matching prefix wins.
/// If no prefix matches, the raw model ID is returned as-is.
const MODEL_DISPLAY_NAMES: &[(&str, &str)] = &[
    // Claude Opus
    ("claude-opus-4-6", "Opus 4.6"),
    ("claude-opus-4-5", "Opus 4.5"),
    ("claude-opus-4", "Opus 4"),
    // Claude Sonnet
    ("claude-sonnet-4-6", "Sonnet 4.6"),
    ("claude-sonnet-4-5", "Sonnet 4.5"),
    ("claude-sonnet-4.5", "Sonnet 4.5"),
    ("claude-sonnet-4", "Sonnet 4"),
    ("claude-3-5-sonnet", "Sonnet 3.5"),
    ("claude-3-sonnet", "Sonnet 3"),
    // Claude Haiku
    ("claude-haiku-4-5", "Haiku 4.5"),
    ("claude-3-5-haiku", "Haiku 3.5"),
    ("claude-3-haiku", "Haiku 3"),
];

/// Convert a raw model ID to a human-friendly display name.
///
/// Falls back to the raw ID if no known prefix matches.
pub fn friendly_model_name(model: &str) -> &str {
    for &(prefix, display) in MODEL_DISPLAY_NAMES {
        if model.starts_with(prefix) {
            return display;
        }
    }
    model
}

/// The user turn compact-and-proceed sends once compaction completes.
pub const PROCEED_MESSAGE: &str = "Proceed with implementing the plan.";

/// Unified compaction intent — replaces the old `CompactAndProceedState`
/// enum *and* the separate `is_compacting: bool` field.
///
/// `None` = idle (no compaction in progress, no compact-and-proceed pending).
/// Each variant captures exactly one phase of the compaction lifecycle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CompactIntent {
    /// Manual compact (Compact button pressed); no "Proceed" afterwards.
    Manual,
    /// "Compact & Approve" clicked; waiting for the current stream to end
    /// so we can dispatch the compact query.
    ProceedAfterStreamEnd,
    /// Compact query dispatched; waiting for CompactionComplete.
    ProceedAfterCompaction,
    /// Compaction finished; send "Proceed" at next opportunity
    /// (stream-end for local, immediately for remote).
    ReadyToProceed,
}

/// State for permission response with message
#[derive(Default, Clone, Copy, PartialEq)]
pub enum PermissionMessageState {
    #[default]
    None,
    /// User pressed Shift+1, waiting for message then will Allow
    TentativeAccept,
    /// User pressed Shift+2, waiting for message then will Deny
    TentativeDeny,
    /// User pressed Shift+3, waiting for message then will Allow and add the
    /// tool to the runtime allowlist. The grant waits for the send too: added
    /// up front, the per-frame auto-resolve pass would accept the request as
    /// an auto-accept before the message was typed, and drop it.
    TentativeAllowAlways,
}

// PermissionTracker is platform-neutral session state; it now lives in the
// agentium-core engine. Keep it reachable as `crate::session::PermissionTracker`.
pub use agentium_core::session::PermissionTracker;

/// Agentic-mode specific session data (Claude backend only)
pub struct AgenticSessionData {
    /// Permission state (pending channels, note IDs, responded set)
    pub permissions: PermissionTracker,
    /// Permission mode for Claude (Default or Plan)
    pub permission_mode: PermissionMode,
    /// State for permission response message (tentative accept/deny)
    pub permission_message_state: PermissionMessageState,
    /// State for pending AskUserQuestion responses (keyed by request UUID)
    pub question_answers: HashMap<Uuid, Vec<QuestionAnswer>>,
    /// Current question index for multi-question AskUserQuestion (keyed by request UUID)
    pub question_index: HashMap<Uuid, usize>,
    /// Working directory for claude-code subprocess
    pub cwd: PathBuf,
    /// Session info from Claude Code CLI (tools, model, agents, etc.)
    pub session_info: Option<SessionInfo>,
    /// Compaction lifecycle state. `None` = idle.
    pub compact_intent: Option<CompactIntent>,
    /// Info from the last completed compaction (for display)
    pub last_compaction: Option<CompactionInfo>,
    /// Claude session ID to resume (UUID from Claude CLI's session storage)
    /// When set, the backend will use --resume to continue this session
    pub resume_session_id: Option<String>,
    /// Git status cache for this session's working directory
    pub git_status: GitStatusCache,
    /// Threading state for live kind-1988 event generation.
    pub live_threading: ThreadingState,
    /// Status as reported by the remote desktop's kind-31988 event.
    /// Only meaningful when session source is Remote.
    pub remote_status: Option<AgentStatus>,
    /// Timestamp of the kind-31988 event that last set `remote_status`.
    /// Used to ignore older replaceable event revisions that arrive out of order.
    pub remote_status_ts: u64,
    /// Which of the session's kind-1988 notes this host published, which have
    /// been processed, which of the host's are still on their way into
    /// nostrdb, and how far the conversation poll has got (see
    /// [`NoteLedger`](crate::note_ledger::NoteLedger)). Filled by
    /// [`record_self_note`](Self::record_self_note) on every publish, settled
    /// each frame (`Dave::settle_publishes`), and filled by the poll
    /// (`process_conversation_notes`) and by a restore; a rebuild only notes
    /// which own notes it couldn't show. The chat is only rebuilt from the
    /// fold once every note published has settled: a fold taken earlier would
    /// be missing rows the host is showing.
    pub(crate) ledger: crate::note_ledger::NoteLedger,
    /// Highest [`EventOrder`](agentium_core::session_loader::EventOrder) already
    /// reflected in `chat` for a remote session — the fast-path tail marker.
    /// When a poll batch's new notes all sort after this, they are appended in
    /// order (O(batch)) instead of triggering a full rebuild (O(n)); a note at
    /// or before it forces a rebuild. Seeded from the loader on every rebuild
    /// (see `rebuild_chat_from_fold`); `None` conservatively forces a rebuild, so a
    /// missed seeding can never misorder — it only costs one extra rebuild.
    pub tail_order: Option<agentium_core::session_loader::EventOrder>,
    /// The chat gained a row since it last matched the fold, so the next
    /// reconcile at rest has work to do (see `reconcile.rs`). Set by a note
    /// the host published ([`record_self_note`](Self::record_self_note)) and
    /// by a remote user message appended to a local session.
    pub fold_dirty: bool,
    /// Runtime allowlist for auto-accepting permissions this session: the
    /// "Allow Always" grants, in the order the inspector lists them. Held in
    /// memory only — never persisted or published — so each host (and each
    /// remote viewer) has its own.
    pub runtime_allows: BTreeSet<RuntimeAllow>,
    /// Stable Nostr event identity for this session (d-tag for kind-31988
    /// and kind-1988 events). Generated at creation; a restore or resume
    /// replaces it with the identity it brings back (see
    /// [`set_event_id`](Self::set_event_id)). Separate from the Claude CLI
    /// session ID used for `--resume`.
    event_id: String,
    /// The session's sayable `agentium:<word-id>` ref, derived from
    /// [`event_id`](Self::event_id) whenever that is set, so the header and
    /// the sidebar can lend it to a copy button without formatting it each
    /// frame. Read it, never write it: only
    /// [`set_event_id`](Self::set_event_id) does, which keeps it in step with
    /// the identity. Crate-visible (rather than only through
    /// [`session_ref()`](Self::session_ref)) so a borrow of it can sit beside
    /// `&mut` borrows of the other fields, as the chat view's builder needs.
    pub(crate) session_ref: String,
    /// The last turn this session, as a `--child`, reported to its parent
    /// (see [`crate::child_report`]); `None` before its first report. A turn
    /// reports once, and only text written after the reported turn ended, so
    /// it never re-sends an earlier turn's text.
    pub reported_turn: Option<TurnSeq>,
}

/// One "Allow Always" grant on a session's runtime allowlist.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuntimeAllow {
    /// Any Bash command whose first word is this binary.
    Command(String),
    /// Any call to this (non-Bash) tool.
    Tool(String),
}

impl RuntimeAllow {
    /// The rule an "Allow Always" on this request grants: a Bash command's
    /// binary (its first word), or the tool itself. `None` for a Bash request
    /// with no command.
    pub fn of(tool_name: &str, tool_input: &serde_json::Value) -> Option<Self> {
        if tool_name != "Bash" {
            return Some(Self::Tool(tool_name.to_string()));
        }
        bash_binary(tool_input).map(|bin| Self::Command(bin.to_string()))
    }

    /// Whether this rule covers the request. Checked without allocating,
    /// since a remote session asks every frame.
    pub fn matches(&self, tool_name: &str, tool_input: &serde_json::Value) -> bool {
        match self {
            Self::Command(bin) => tool_name == "Bash" && bash_binary(tool_input) == Some(bin),
            Self::Tool(tool) => tool_name != "Bash" && tool_name == tool,
        }
    }
}

/// A Bash request's binary: the first word of its command.
fn bash_binary(tool_input: &serde_json::Value) -> Option<&str> {
    tool_input
        .get("command")
        .and_then(|v| v.as_str())
        .and_then(|cmd| cmd.split_whitespace().next())
}

/// `Bash(git:*)` or `Edit`: Claude Code's own permission-rule spelling.
impl std::fmt::Display for RuntimeAllow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Command(bin) => write!(f, "Bash({bin}:*)"),
            Self::Tool(tool) => f.write_str(tool),
        }
    }
}

impl AgenticSessionData {
    pub fn new(cwd: PathBuf) -> Self {
        let git_status = GitStatusCache::new(cwd.clone());

        let mut data = AgenticSessionData {
            permissions: PermissionTracker::new(),
            permission_mode: PermissionMode::Auto,
            permission_message_state: PermissionMessageState::None,
            question_answers: HashMap::new(),
            question_index: HashMap::new(),
            cwd,
            session_info: None,
            compact_intent: None,
            last_compaction: None,
            resume_session_id: None,
            git_status,
            live_threading: ThreadingState::new(),
            remote_status: None,
            remote_status_ts: 0,
            ledger: Default::default(),
            tail_order: None,
            fold_dirty: false,
            runtime_allows: BTreeSet::new(),
            event_id: String::new(),
            session_ref: String::new(),
            reported_turn: None,
        };
        data.set_event_id(uuid::Uuid::new_v4().to_string());
        data
    }

    /// Check if a permission request should be auto-accepted this session:
    /// the session is in bypass mode, or the tool matches the per-session
    /// runtime allowlist (an "allow this command for the rest of the session"
    /// grant). This is the single dave-side checkpoint every backend's
    /// permission requests flow through, so it is backend-agnostic.
    ///
    /// Bypass is checked here as well as handed to the backend because only
    /// Claude's CLI has a bypass mode of its own. Codex never hears of it, so
    /// without this its approvals would keep prompting under a red BYPASS
    /// badge; and a Claude CLI that refused the switch still runs everything.
    pub fn should_runtime_allow(&self, tool_name: &str, tool_input: &serde_json::Value) -> bool {
        // Decision-type prompts (AskUserQuestion / ExitPlanMode plan review)
        // always need a real user decision — a question set needs a selection
        // and a plan review needs approval, neither is a yes/no tool grant — so
        // never auto-accept them, not even in bypass.
        if crate::messages::PermissionView::is_decision_tool(tool_name) {
            return false;
        }
        if self.permission_mode == PermissionMode::BypassPermissions {
            return true;
        }
        self.runtime_allows
            .iter()
            .any(|rule| rule.matches(tool_name, tool_input))
    }

    /// Add a runtime allow rule from a permission request.
    /// Returns the rule that was added (for logging).
    pub fn add_runtime_allow(
        &mut self,
        tool_name: &str,
        tool_input: &serde_json::Value,
    ) -> Option<RuntimeAllow> {
        let rule = RuntimeAllow::of(tool_name, tool_input)?;
        self.runtime_allows.insert(rule.clone());
        Some(rule)
    }

    /// Revoke an "Allow Always" grant, so the next request it covered prompts
    /// again. Returns whether the rule was on the allowlist. A request already
    /// auto-accepted under it stays answered.
    pub fn remove_runtime_allow(&mut self, rule: &RuntimeAllow) -> bool {
        self.runtime_allows.remove(rule)
    }

    /// Record a kind-1988 note this host just handed to nostrdb for the
    /// session.
    ///
    /// Holds it in flight until nostrdb commits it, which `sub` (a
    /// subscription on its id, taken before the note was handed over) or its
    /// echo through the conversation subscription shows; it is the host's own
    /// from then on, so that echo is not processed again (see
    /// [`NoteLedger`](crate::note_ledger::NoteLedger)). The session's chat no
    /// longer matches the fold until the note settles.
    ///
    /// Called through [`publish::record_published`](crate::publish::record_published),
    /// the one funnel for a published note, rather than directly.
    pub fn record_self_note(&mut self, note_id: [u8; 32], sub: Option<nostrdb::Subscription>) {
        self.ledger.publish(note_id, sub, std::time::Instant::now());
        self.fold_dirty = true;
    }

    /// Stable Nostr event identity (d-tag for kind-1988 / kind-31988).
    ///
    /// This is always available — every session gets a UUID at creation.
    /// It is independent of the Claude CLI session ID.
    pub fn event_session_id(&self) -> &str {
        &self.event_id
    }

    /// Give the session the Nostr identity `event_id` (its kind-31988 /
    /// kind-1988 d-tag) and derive its `agentium:` ref from it. The one way
    /// the identity changes, so the ref never goes stale.
    pub fn set_event_id(&mut self, event_id: String) {
        self.session_ref = agentium_core::wordid::session_ref(&event_id);
        self.event_id = event_id;
    }

    /// The session's sayable `agentium:<word-id>` ref, as `nd agentium id`
    /// prints it: what a person pastes to name this session.
    pub fn session_ref(&self) -> &str {
        &self.session_ref
    }

    /// Whether a compaction operation is currently in-flight.
    pub fn is_compacting(&self) -> bool {
        matches!(
            self.compact_intent,
            Some(CompactIntent::Manual | CompactIntent::ProceedAfterCompaction)
        )
    }

    /// Get the CLI session ID for backend `--resume`.
    ///
    /// Returns the real Claude CLI session ID.  `None` means the backend
    /// hasn't started yet (no session to resume).
    pub fn cli_resume_id(&self) -> Option<&str> {
        self.session_info
            .as_ref()
            .and_then(|i| i.claude_session_id.as_deref())
            .or(self.resume_session_id.as_deref())
    }
}

/// Tracks the lifecycle of a dispatch to the AI backend.
///
/// Transitions:
/// - `Idle → AwaitingResponse` when `send_user_message_for()` dispatches
/// - `AwaitingResponse → Streaming` when the backend produces content
/// - `Streaming | AwaitingResponse → Idle` at stream end
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum DispatchState {
    /// No active dispatch.
    #[default]
    Idle,
    /// Dispatched `count` trailing user messages; backend hasn't
    /// produced visible content yet.
    AwaitingResponse { count: usize },
    /// Backend is actively producing content for this dispatch.
    Streaming { dispatched_count: usize },
}

impl DispatchState {
    /// Number of user messages that were dispatched in the current batch.
    /// Used by `append_token` for insert position and UI for queued indicator.
    pub fn dispatched_count(&self) -> usize {
        match self {
            DispatchState::Idle => 0,
            DispatchState::AwaitingResponse { count } => *count,
            DispatchState::Streaming { dispatched_count } => *dispatched_count,
        }
    }

    /// Transition: backend produced content.
    /// `AwaitingResponse → Streaming`; other states unchanged.
    pub fn backend_responded(&mut self) {
        if let DispatchState::AwaitingResponse { count } = *self {
            *self = DispatchState::Streaming {
                dispatched_count: count,
            };
        }
    }

    /// Transition: stream ended. Resets to `Idle`.
    pub fn stream_ended(&mut self) {
        *self = DispatchState::Idle;
    }
}

/// Boundary in `chat` between this turn's content (dispatched user message(s)
/// plus assistant/tool/todo output) and any queued (not-yet-dispatched) user
/// messages — i.e. the index the next piece of content is inserted at, and
/// equivalently where the queued-user run begins.
///
/// Queued user messages are always kept as the trailing run of `chat` (see
/// [`ChatSession::insert_turn_content`]). The boundary sits after the last
/// non-user message; before this turn has produced any content, the trailing
/// user run still begins with the dispatched message(s), so those are skipped.
/// `turn_has_content` is the single signal that distinguishes those two cases —
/// a tool call can be a turn's first output without any token, so the state
/// alone is not enough.
///
/// A viewer that recorded no dispatch (a remote observer, whose state is
/// `Idle` and `turn_has_content` false) can't tell the cases apart, and assumes
/// the run begins with the dispatched message — except after a permission
/// reply row. A reply answers a request in the middle of a turn, which then
/// carries on, so the run after it was sent mid-turn and is queued.
fn turn_content_boundary(
    chat: &[Message],
    dispatch_state: DispatchState,
    turn_has_content: bool,
) -> usize {
    let last_content = chat.iter().rposition(|m| !m.is_user_turn());
    let after_content = last_content.map(|i| i + 1).unwrap_or(0);
    let after_reply = last_content
        .is_some_and(|i| matches!(&chat[i], Message::User(user) if user.permission_reply));
    let skip = if turn_has_content || (after_reply && dispatch_state.dispatched_count() == 0) {
        0
    } else {
        dispatch_state.dispatched_count().max(1)
    };
    (after_content + skip).min(chat.len())
}

/// Index into `chat` at which queued (not-yet-dispatched) user messages start,
/// or `None` when nothing is queued.
///
/// This is exactly the [`turn_content_boundary`] when a queued message sits past
/// it, so the "queued" indicator marks precisely the messages that will be
/// redispatched. Reads `turn_has_content` so it stays correct through a
/// tool-using turn, where the last non-user message is a tool row rather than a
/// streaming assistant.
///
/// This drives the "queued" indicator in `DaveUi::render_chat`. Tests must call
/// it rather than reimplement it: a private copy in the test module cannot
/// notice the production path changing, or going away.
pub fn queued_from(
    chat: &[Message],
    is_working: bool,
    dispatch_state: DispatchState,
    turn_has_content: bool,
) -> Option<usize> {
    if !is_working {
        return None;
    }

    let queued_start = turn_content_boundary(chat, dispatch_state, turn_has_content);
    (queued_start < chat.len()).then_some(queued_start)
}

/// A single chat session with Dave
pub struct ChatSession {
    pub id: SessionId,
    pub chat: Vec<Message>,
    pub input: String,
    /// Images staged for the next message send, cleared after dispatch.
    pub pending_images: Vec<crate::messages::ImageAttachment>,
    /// Files staged as chips for the next message send, absolute and
    /// deduped, cleared after dispatch. Only a local session stages any (see
    /// [`ChatSession::attach_path`]); sending lists them in the message
    /// ([`ChatSession::take_draft`]).
    pub pending_paths: Vec<PathBuf>,
    /// Screenshots pasted into a local session's composer, still being
    /// written to disk. Each lands on [`Self::pending_paths`] once saved
    /// ([`land_saves`]).
    pub saving_screenshots: Vec<ScreenshotSave>,
    /// The input's slash-command popup.
    pub slash: crate::slash::SlashPopup,
    /// The commands and models this session's own CLI reported when it last
    /// connected. Until then the popup uses its cwd's probed catalog.
    pub slash_catalog: Option<std::rc::Rc<crate::slash::SlashCatalog>>,
    pub incoming_tokens: Option<Receiver<DaveApiResponse>>,
    /// Handle to the background task processing this session's AI requests.
    /// Aborted on drop to clean up the subprocess.
    pub task_handle: Option<tokio::task::JoinHandle<()>>,
    /// The round of tool calls Dave is running for this turn, off the frame
    /// thread; `None` when none is outstanding. While it is, the turn isn't
    /// over even if the backend's stream has ended (see
    /// [`ToolRound`](crate::tool_round::ToolRound)).
    pub(crate) tool_round: Option<crate::tool_round::ToolRound>,
    /// The app tools this session runs under its agent spec (see
    /// [`native_tools`](crate::native_tools)): what its backend advertises
    /// in place of Dave's own tools, and the approval each call needs.
    /// `None` for a session under no spec, which can call no app tool.
    pub(crate) spec_tools: Option<crate::native_tools::SpecTools>,
    /// The microVM guest this session's coding calls run in, when its
    /// spec's Coding toolset runs on the Microsandbox runner (see
    /// [`crate::sandbox`]). Made at its spec turn's dispatch, booted by its
    /// first coding call, shut down when this lets go of it.
    pub(crate) sandbox: Option<crate::sandbox::SessionSandbox>,
    /// A wake-up turn (one the backend began on its own, when a background
    /// task, wake-up or cron resumed the session) is underway. Set by
    /// [`DaveApiResponse::WakeupTurnStarted`], cleared at its `QueryComplete`.
    /// Such a turn has no `task_handle`, so this is what shows it Working.
    pub wakeup_turn: bool,
    /// When the turn this host runs started, in unix seconds; `None` between
    /// turns, and on a remote session. Set by [`start_turn`](Self::start_turn)
    /// at dispatch or a wake-up turn's start, taken by
    /// [`end_turn`](Self::end_turn).
    pub turn_started_at: Option<u64>,
    /// This chat's finished turns, oldest first: where each ended and how long
    /// it ran. Pushed by [`end_turn`](Self::end_turn) and the live append
    /// path, and replaced with the fold's own whenever the chat is (see
    /// `conversation::apply_loaded_chat`). A field rather than only
    /// [`turns`](Self::turns) so the chat view can borrow it beside the
    /// session's other fields.
    pub turns: Turns,
    /// The chat's turn headers and footers, as text: reseeded when the rows,
    /// the turns or the local day change, read by the chat view every frame.
    pub chat_times: crate::ui::chat_times::ChatTimes,
    /// The message range picked in the chat (Shift+click) and its pill's
    /// text, to see how long a stretch of the chat took.
    pub chat_range: crate::ui::chat_range::ChatRange,
    /// The header's walltime, as text: rebuilt when the value it shows, the
    /// turn count or the locale change, read by the header every frame.
    pub walltime_label: crate::ui::walltime::WalltimeLabel,
    /// What the backend says will resume the session once its foreground turn
    /// ends ([`DaveApiResponse::WaitingOn`]); drives [`AgentStatus::Waiting`].
    pub waiting_on: crate::messages::WaitingOn,
    /// What the Details tab knows about this session, folded from its backend's
    /// responses.
    pub inspector: crate::inspector::SessionInspector,
    /// Which tab this session shows (Chat or Details) and where its Details
    /// rail points. UI state only; never published.
    pub inspector_view: crate::inspector::InspectorView,
    /// Tracks the dispatch lifecycle for redispatch and insert-position logic.
    pub dispatch_state: DispatchState,
    /// Whether the current turn has produced any content (assistant text, a tool
    /// row, a todo, …) yet. Reset in [`mark_dispatched`](Self::mark_dispatched)
    /// and set the first time this turn inserts content via
    /// [`insert_turn_content`](Self::insert_turn_content). Drives where new
    /// content lands relative to the dispatched user message(s): before any
    /// content exists, content must skip past the dispatched user(s); afterwards
    /// it appends after the prior content but still before queued user messages.
    turn_has_content: bool,
    /// Chat positions of the rows the turn comes back to: the assistant
    /// segment still receiving tokens, in-flight tool rows and subagent rows.
    ///
    /// The open segment is recorded when [`append_token`](Self::append_token)
    /// starts a new assistant row and taken by
    /// [`close_open_assistant`](Self::close_open_assistant) when the segment
    /// ends (at the next row the turn inserts, or at stream end), so each
    /// segment is published once, in its place in the turn. A running tool
    /// row is upgraded in place when its result lands
    /// ([`place_tool_result`](Self::place_tool_result)) or finalized at turn
    /// end ([`finalize_running_tools`](Self::finalize_running_tools)).
    ///
    /// Rows go into the middle of `chat` only through
    /// [`insert_turn_content`](Self::insert_turn_content) and the whole chat
    /// is replaced only through [`replace_chat`](Self::replace_chat), which
    /// keep these positions pointing at their rows.
    turn_rows: TurnRows,
    /// Cached status for the agent (derived from session state)
    cached_status: AgentStatus,
    /// Set when cached_status changes, cleared after publishing state event
    pub state_dirty: bool,
    /// Whether this session's input should be focused on the next frame
    pub focus_requested: bool,
    /// Registry of this chat's collapsible blocks, rebuilt every frame, plus the
    /// keyboard cursor over them. Per-session so each chat keeps its own cursor.
    pub block_nav: BlockNav,
    /// AI interaction mode for this session (Chat vs Agentic)
    pub ai_mode: AiMode,
    /// Agentic-mode specific data (None in Chat mode)
    pub agentic: Option<AgenticSessionData>,
    /// Whether this session is local (has a Claude process) or remote (relay-only).
    pub source: SessionSource,
    /// Session metadata for display (title, hostname, cwd)
    pub details: SessionDetails,
    /// Which backend this session uses (Claude, Codex, etc.)
    pub backend_type: BackendType,
    /// When the last activity was seen, as wall-clock unix seconds (for
    /// "5m ago" display). Set from the local token stream for local sessions
    /// and from ingested note/state `created_at` for remote sessions, so a
    /// wall-clock value is required rather than a monotonic `Instant`.
    pub last_activity: Option<u64>,
    /// Focus indicator dot state (persisted in kind-31988 note).
    /// Set on status transitions, cleared when user dismisses it.
    pub indicator: Option<FocusPriority>,
    /// When set, this session is a pending placeholder waiting for the remote
    /// host to respond with a real kind-31988 session state event.
    /// Cleared when matched to an incoming session event.
    pub pending_created_at: Option<Instant>,
    /// Spawn command UUID linking this session to the kind-31989 that created it.
    /// Set on both the placeholder (sender) and the spawned session (receiver),
    /// echoed in kind-31988 events so the sender can match the response.
    pub spawn_id: Option<String>,
    /// For a *resume* placeholder: the kind-31988 d-tag of the session being
    /// revived on another host. The revived state always comes back on this
    /// d-tag (unlike a freshly-minted `spawn_id`), so the discovery fold
    /// correlates the placeholder by it — see
    /// [`Dave::pending_placeholder_for`](crate::Dave). `None` for a spawn
    /// placeholder (no session exists yet) and for real sessions.
    pub pending_resume_target: Option<String>,
    /// Set when this is a Claude subagent's virtual session (see
    /// [`subagent`]): no backend of its own, its chat built from the parent's
    /// subagent row.
    pub subagent_of: Option<SubagentOf>,
    /// Bumped when a subagent row changes, so its virtual session rebuilds
    /// (see [`mark_subagents_changed`](Self::mark_subagents_changed)).
    subagent_rev: u64,
    /// What this session's virtual sessions were last built from.
    subagent_synced: Option<subagent::SubagentStamp>,
}

impl Drop for ChatSession {
    fn drop(&mut self) {
        if let Some(handle) = self.task_handle.take() {
            handle.abort();
        }
    }
}

impl ChatSession {
    pub fn new(id: SessionId, cwd: PathBuf, ai_mode: AiMode, backend_type: BackendType) -> Self {
        let details_cwd = if ai_mode == AiMode::Agentic {
            Some(cwd.clone())
        } else {
            None
        };
        // Resolve the project (git repo) the cwd belongs to once, at creation —
        // `project_for` spawns git, so it must never run from a per-frame path.
        // Chat sessions have no cwd and no project.
        let project = (ai_mode == AiMode::Agentic).then(|| crate::worktree::project_for(&cwd));
        let agentic = match ai_mode {
            AiMode::Agentic => Some(AgenticSessionData::new(cwd)),
            AiMode::Chat => None,
        };

        ChatSession {
            id,
            chat: vec![],
            input: String::new(),
            pending_images: vec![],
            pending_paths: vec![],
            saving_screenshots: vec![],
            slash: Default::default(),
            slash_catalog: None,
            incoming_tokens: None,
            task_handle: None,
            tool_round: None,
            spec_tools: None,
            sandbox: None,
            wakeup_turn: false,
            turn_started_at: None,
            turns: Turns::default(),
            chat_times: Default::default(),
            chat_range: Default::default(),
            walltime_label: Default::default(),
            waiting_on: Default::default(),
            inspector: Default::default(),
            inspector_view: Default::default(),
            dispatch_state: DispatchState::Idle,
            turn_has_content: false,
            turn_rows: TurnRows::default(),
            cached_status: AgentStatus::Idle,
            state_dirty: true,
            focus_requested: false,
            block_nav: BlockNav::default(),
            ai_mode,
            agentic,
            source: SessionSource::Local,
            details: SessionDetails {
                title: "New Chat".to_string(),
                custom_title: None,
                issue_url: None,
                parent_session: None,
                relation: SessionRelation::None,
                hostname: String::new(),
                cwd: details_cwd,
                home_dir: dirs::home_dir()
                    .map(|h| h.to_string_lossy().to_string())
                    .unwrap_or_default(),
                project_slug: project.as_ref().map(|p| p.slug.clone()),
                project_root: project.map(|p| p.root),
                requested_model: None,
                profile: None,
                agent_spec: None,
                spec_overrides: SpecOverrides::default(),
                containment: None,
                conversation: None,
                model: None,
            },
            backend_type,
            last_activity: None,
            indicator: None,
            pending_created_at: None,
            spawn_id: None,
            pending_resume_target: None,
            subagent_of: None,
            subagent_rev: 0,
            subagent_synced: None,
        }
    }

    /// Create a new session that resumes an existing Claude conversation
    pub fn new_resumed(
        id: SessionId,
        cwd: PathBuf,
        resume_session_id: String,
        title: String,
        ai_mode: AiMode,
        backend_type: BackendType,
    ) -> Self {
        let mut session = Self::new(id, cwd, ai_mode, backend_type);
        if let Some(ref mut agentic) = session.agentic {
            if !resume_session_id.is_empty() {
                agentic.resume_session_id = Some(resume_session_id);
            }
        }
        session.details.title = title;
        session
    }

    /// Create a lightweight pending placeholder for a remote spawn/resume command.
    /// Skips `AgenticSessionData` (no git status, no threading, no subscriptions)
    /// since the placeholder only exists until the real session event arrives.
    ///
    /// `resume_target` is the d-tag of the session being revived for a *resume*
    /// placeholder (so the discovery fold can correlate the revived state by its
    /// stable id), or `None` for a *spawn* placeholder (correlated by `spawn_id`).
    pub fn new_pending_placeholder(
        id: SessionId,
        cwd: PathBuf,
        hostname: String,
        backend_type: BackendType,
        spawn_id: String,
        resume_target: Option<String>,
    ) -> Self {
        ChatSession {
            id,
            chat: vec![],
            input: String::new(),
            incoming_tokens: None,
            task_handle: None,
            tool_round: None,
            spec_tools: None,
            sandbox: None,
            wakeup_turn: false,
            turn_started_at: None,
            turns: Turns::default(),
            chat_times: Default::default(),
            chat_range: Default::default(),
            walltime_label: Default::default(),
            waiting_on: Default::default(),
            inspector: Default::default(),
            inspector_view: Default::default(),
            dispatch_state: DispatchState::Idle,
            turn_has_content: false,
            turn_rows: TurnRows::default(),
            cached_status: AgentStatus::Pending,
            state_dirty: false, // placeholder should not publish state events
            focus_requested: false,
            block_nav: BlockNav::default(),
            ai_mode: AiMode::Agentic,
            agentic: None, // no agentic data — placeholder only
            source: SessionSource::Remote,
            details: SessionDetails {
                title: "Connecting...".to_string(),
                custom_title: None,
                issue_url: None,
                parent_session: None,
                relation: SessionRelation::None,
                hostname,
                cwd: Some(cwd),
                home_dir: String::new(),
                // Placeholder: the real project is filled in on hydration from the
                // arriving state event (remote) or recomputed from git (local).
                project_slug: None,
                project_root: None,
                requested_model: None,
                profile: None,
                agent_spec: None,
                spec_overrides: SpecOverrides::default(),
                containment: None,
                conversation: None,
                model: None,
            },
            backend_type,
            last_activity: None,
            indicator: None,
            pending_images: vec![],
            pending_paths: vec![],
            saving_screenshots: vec![],
            slash: Default::default(),
            slash_catalog: None,
            pending_created_at: Some(Instant::now()),
            spawn_id: Some(spawn_id),
            pending_resume_target: resume_target,
            subagent_of: None,
            subagent_rev: 0,
            subagent_synced: None,
        }
    }

    // === Helper methods for accessing agentic data ===

    /// Get agentic data, panics if not in agentic mode (use in agentic-only code paths)
    pub fn agentic(&self) -> &AgenticSessionData {
        self.agentic
            .as_ref()
            .expect("agentic data only available in Agentic mode")
    }

    /// Get mutable agentic data
    pub fn agentic_mut(&mut self) -> &mut AgenticSessionData {
        self.agentic
            .as_mut()
            .expect("agentic data only available in Agentic mode")
    }

    /// Check if session has agentic capabilities
    pub fn is_agentic(&self) -> bool {
        self.agentic.is_some()
    }

    /// Check if this is a remote session (observed via relay, no local process)
    pub fn is_remote(&self) -> bool {
        self.source == SessionSource::Remote
    }

    /// Record host/agent activity at `created_at` (wall-clock unix seconds),
    /// keeping the newest so out-of-order remote notes never move it backwards.
    pub fn mark_activity(&mut self, created_at: u64) {
        self.last_activity = Some(
            self.last_activity
                .map_or(created_at, |cur| cur.max(created_at)),
        );
    }

    /// Check if session has pending permission requests that genuinely
    /// need user input (i.e. would NOT be auto-accepted by the runtime
    /// allowlist).
    pub fn has_pending_permissions(&self) -> bool {
        if self.is_remote() {
            // Remote: check for unresponded PermissionRequest messages in chat,
            // but skip any that the runtime allowlist would auto-accept.
            let agentic = self.agentic.as_ref();
            let responded = agentic.map(|a| &a.permissions.responded);
            return self.chat.iter().any(|msg| {
                if let Message::PermissionRequest(req) = msg {
                    if req.response.is_some() {
                        return false;
                    }
                    if responded.is_some_and(|ids| ids.contains_key(&req.id)) {
                        return false;
                    }
                    // Skip if runtime allowlist would auto-accept
                    if agentic
                        .is_some_and(|a| a.should_runtime_allow(&req.tool_name, &req.tool_input))
                    {
                        return false;
                    }
                    true
                } else {
                    false
                }
            });
        }
        // Local: check oneshot senders
        self.agentic
            .as_ref()
            .is_some_and(|a| a.permissions.has_pending())
    }

    /// Auto-resolve any pending local permissions that now match the
    /// runtime allowlist (e.g. after the user clicked "Allow Always"
    /// and the allowlist was updated). Returns the perm ids resolved, whose
    /// auto-accept responses the caller publishes.
    pub fn auto_resolve_runtime_allowed(&mut self) -> Vec<uuid::Uuid> {
        let Some(agentic) = &self.agentic else {
            return Vec::new();
        };
        if !agentic.permissions.has_pending() {
            return Vec::new();
        }

        // Collect IDs of pending permissions whose tool matches the allowlist
        let to_resolve: Vec<uuid::Uuid> = self
            .chat
            .iter()
            .filter_map(|msg| {
                if let Message::PermissionRequest(req) = msg {
                    if req.response.is_none()
                        && agentic.permissions.is_pending(req.id)
                        && agentic.should_runtime_allow(&req.tool_name, &req.tool_input)
                    {
                        return Some(req.id);
                    }
                }
                None
            })
            .collect();

        if to_resolve.is_empty() {
            return to_resolve;
        }

        // The allowlist accepted these without a user click, so flag them as
        // auto-accepted — their responded rows start expanded for review.
        for msg in self.chat.iter_mut() {
            if let Message::PermissionRequest(req) = msg {
                if to_resolve.contains(&req.id) {
                    req.auto_accepted = true;
                }
            }
        }

        // Resolve each: send Allow on the oneshot and mark in chat
        let agentic = self.agentic.as_mut().unwrap();
        for id in &to_resolve {
            agentic.permissions.resolve(
                &mut self.chat,
                *id,
                crate::messages::PermissionResponseType::Allowed,
                None,
                false,
                Some(crate::messages::PermissionResponse::Allow { message: None }),
            );
        }

        to_resolve
    }

    /// Check if session is in plan mode
    pub fn is_plan_mode(&self) -> bool {
        self.agentic
            .as_ref()
            .is_some_and(|a| a.permission_mode == PermissionMode::Plan)
    }

    /// Get the current permission mode (defaults to Default for non-agentic)
    pub fn permission_mode(&self) -> PermissionMode {
        self.agentic
            .as_ref()
            .map(|a| a.permission_mode)
            .unwrap_or(PermissionMode::Default)
    }

    /// Get the working directory (agentic only)
    pub fn cwd(&self) -> Option<&PathBuf> {
        self.agentic.as_ref().map(|a| &a.cwd)
    }

    /// Where the session runs: host, project and worktree, as the session
    /// list groups it and the scene map places it.
    pub fn workspace(&self) -> Workspace<'_> {
        let cwd = self
            .cwd()
            .or(self.details.cwd.as_ref())
            .map_or(Path::new(""), PathBuf::as_path);
        // Old events and non-git cwds have no project, so the cwd stands in
        // as a single-workspace project.
        let project_root = self.details.project_root.as_deref().unwrap_or(cwd);
        Workspace {
            host: &self.details.hostname,
            project_root,
            cwd,
        }
    }

    /// The project's display slug: its persisted slug, or the root's name.
    pub fn project_slug(&self) -> std::borrow::Cow<'_, str> {
        match &self.details.project_slug {
            Some(slug) => slug.into(),
            None => project_slug_from_root(self.workspace().project_root).into(),
        }
    }

    /// Chat positions of the rows the current turn comes back to (see
    /// [`TurnRows`]).
    pub fn turn_rows(&self) -> &TurnRows {
        &self.turn_rows
    }

    /// Show chat row `row`: switch to the chat tab and put the block cursor
    /// on the row, scrolled into view, on the next render pass (see
    /// [`BlockNav::seek_row`](crate::ui::BlockNav::seek_row)).
    pub fn show_chat_row(&mut self, row: usize) {
        self.inspector_view.show_chat();
        self.block_nav.seek_row(row);
    }

    /// Replace the whole chat, re-indexing the rows the turn tracks against
    /// the new one. The finished turns pointed into the old chat, so they are
    /// cleared: a fold installs its own after this
    /// ([`set_turns`](Self::set_turns)).
    pub fn replace_chat(&mut self, chat: Vec<Message>) {
        self.chat = chat;
        self.set_turns(Vec::new());
        self.turn_rows.reindex(&self.chat);
        self.mark_subagents_changed();
    }

    /// The subagent row for `task_id`, if it is still at its recorded
    /// position.
    fn subagent_mut(&mut self, task_id: &str) -> Option<&mut SubagentInfo> {
        let idx = self.turn_rows.subagent(task_id)?;
        self.mark_subagents_changed();
        match self.chat.get_mut(idx) {
            Some(Message::Subagent(subagent)) => Some(subagent),
            _ => None,
        }
    }

    /// Treat `info`, a subagent task that just started, as a resume of the
    /// subagent row with the same `agentId`, if there is one: `SendMessage`
    /// to a finished subagent runs it again as a new task, keyed by that
    /// call's tool_use id. The new task id is made an alias of the row, which
    /// runs again in the background, so the resumed run's completion and
    /// progress land on it rather than on a second row. Its text and tool
    /// calls already do: the CLI keys them by the original launch.
    ///
    /// Returns the row's own task id when `info` was a resume.
    pub fn resume_subagent(&mut self, info: &SubagentInfo) -> Option<String> {
        let agent_id = info.agent_id.as_deref()?;
        let task_id = self
            .turn_rows
            .subagent_rows()
            .find_map(|idx| match self.chat.get(idx) {
                Some(Message::Subagent(row))
                    if row.task_id != info.task_id && row.agent_id.as_deref() == Some(agent_id) =>
                {
                    Some(row.task_id.clone())
                }
                _ => None,
            })?;
        self.turn_rows
            .alias_subagent(info.task_id.clone(), task_id.clone());
        let row = self.subagent_mut(&task_id)?;
        row.status = SubagentStatus::Running;
        row.background = true;
        Some(task_id)
    }

    /// Record the CLI's `agentId` for a subagent (see
    /// [`SubagentInfo::agent_id`]).
    pub fn set_subagent_agent_id(&mut self, task_id: &str, agent_id: String) {
        let Some(subagent) = self.subagent_mut(task_id) else {
            return;
        };
        subagent.agent_id = Some(agent_id);
    }

    /// Append one forwarded text or thinking block to a subagent's
    /// transcript. A block for a subagent with no row (one spawned before a
    /// restart) is dropped.
    pub fn push_subagent_text(
        &mut self,
        task_id: &str,
        kind: crate::messages::TranscriptKind,
        text: &str,
    ) {
        let Some(subagent) = self.subagent_mut(task_id) else {
            return;
        };
        let after_tools = subagent.tool_results.len();
        subagent
            .transcript
            .push_after_tools(kind, text, after_tools);
    }

    /// Update a subagent's output (appending new content, keeping only the tail)
    pub fn update_subagent_output(&mut self, task_id: &str, new_output: &str) {
        let Some(subagent) = self.subagent_mut(task_id) else {
            return;
        };
        subagent.output.push_str(new_output);
        // Keep only the most recent content up to max_output_size.
        // Must find a valid UTF-8 char boundary to avoid panics.
        if subagent.output.len() > subagent.max_output_size {
            let mut keep_from = subagent.output.len() - subagent.max_output_size;
            while !subagent.output.is_char_boundary(keep_from) {
                keep_from += 1;
            }
            subagent.output = subagent.output[keep_from..].to_string();
        }
    }

    /// Mark a subagent as completed
    pub fn complete_subagent(&mut self, task_id: &str, result: &str) {
        if let Some(subagent) = self.subagent_mut(task_id) {
            subagent.status = SubagentStatus::Completed;
            subagent.output = result.to_string();
        }
    }

    /// Mark a subagent as failed
    pub fn fail_subagent(&mut self, task_id: &str, error: &str) {
        if let Some(subagent) = self.subagent_mut(task_id) {
            subagent.status = SubagentStatus::Failed;
            subagent.output = error.to_string();
        }
    }

    /// Whether the subagent row `task_id` is still running.
    pub fn subagent_running(&self, task_id: &str) -> bool {
        self.turn_rows.subagent(task_id).is_some_and(|idx| {
            matches!(
                self.chat.get(idx),
                Some(Message::Subagent(info)) if info.status == SubagentStatus::Running
            )
        })
    }

    /// Whether any background subagent is still running.
    ///
    /// A background subagent (`run_in_background`) keeps executing after the
    /// foreground turn that launched it completes; the CLI resumes the session
    /// with a wake-up turn once it finishes. Until then the session is still
    /// doing work even though no foreground turn is in flight, so
    /// [`status`](Self::status) reports `Working`.
    pub fn has_running_background_subagent(&self) -> bool {
        self.turn_rows.subagent_rows().any(|idx| {
            matches!(
                self.chat.get(idx),
                Some(Message::Subagent(info))
                    if info.background && info.status == SubagentStatus::Running
            )
        })
    }

    /// Try to fold a tool result into its parent subagent.
    /// Returns None if folded, Some(result) if it couldn't be folded.
    pub fn fold_tool_result(&mut self, result: ExecutedTool) -> Option<ExecutedTool> {
        let Some(parent_id) = result.parent_task_id.as_deref() else {
            return Some(result);
        };
        let Some(subagent) = self.subagent_mut(parent_id) else {
            return Some(result);
        };
        subagent.tool_results.push(result);
        None
    }

    /// Insert an in-flight `Message::ToolRunning` row before any queued user
    /// messages. [`insert_turn_content`](Self::insert_turn_content) records
    /// its position so the matching result can upgrade it in place.
    pub fn push_running_tool(&mut self, running: RunningTool) {
        self.insert_turn_content(Message::ToolRunning(running));
    }

    /// Place a completed foreground tool result into chat. When it correlates to
    /// an in-flight running row (by `tool_use_id`), that row is upgraded in
    /// place — no new row, so message ordering is preserved.
    /// Otherwise (no running row, or a stale index) the result is appended.
    pub fn place_tool_result(&mut self, result: ExecutedTool) {
        let running_idx = result
            .tool_use_id
            .as_deref()
            .and_then(|id| self.turn_rows.take_running_tool(id));
        let message = Message::ToolResponse(crate::tools::ToolResponse::executed_tool(result));
        match running_idx {
            Some(idx) if matches!(self.chat.get(idx), Some(Message::ToolRunning(_))) => {
                self.chat[idx] = message;
            }
            // No running row to upgrade (auto-accepted tool, or a stale index):
            // insert before queued user messages rather than at the very end.
            _ => {
                self.insert_turn_content(message);
            }
        }
    }

    /// Resolve any still-running tool rows at a turn boundary. A tool whose
    /// result never arrived (an interrupted turn) would otherwise keep spinning
    /// forever; convert each dangling `Message::ToolRunning` to its terminal
    /// static `ToolResponse` in place and stop tracking it.
    ///
    /// Returns the results it made up, in chat order, so the caller can
    /// publish them: without a `tool_result` note the fold would keep showing
    /// the tool as running.
    pub fn finalize_running_tools(&mut self) -> Vec<ExecutedTool> {
        // Publish in the order the rows show.
        let dangling = self.turn_rows.drain_running_tools();
        let mut finalized = Vec::with_capacity(dangling.len());
        for idx in dangling {
            let Some(Message::ToolRunning(running)) = self.chat.get(idx) else {
                continue;
            };
            let executed = running.to_executed();
            self.chat[idx] =
                Message::ToolResponse(crate::tools::ToolResponse::executed_tool(executed.clone()));
            finalized.push(executed);
        }
        finalized
    }

    /// Update the session title from the last message (user or assistant)
    pub fn update_title_from_last_message(&mut self) {
        for msg in self.chat.iter().rev() {
            let text: &str = match msg {
                Message::User(msg) => {
                    let t = msg.as_str();
                    if t.is_empty() && !msg.images.is_empty() {
                        "[Image]"
                    } else {
                        t
                    }
                }
                Message::Assistant(msg) => msg.text(),
                _ => continue,
            };
            // Use first ~30 chars of last message as title
            let title: String = text.chars().take(30).collect();
            let new_title = if text.len() > 30 {
                format!("{}...", title)
            } else {
                title
            };
            if new_title != self.details.title {
                self.details.title = new_title;
                self.state_dirty = true;
            }
            break;
        }
    }

    /// Get the current status of this session/agent
    pub fn status(&self) -> AgentStatus {
        self.cached_status
    }

    /// Update the cached status based on current session state.
    /// Sets `state_dirty` when the status actually changes.
    /// Also sets the focus indicator when transitioning to a notable state.
    pub fn update_status(&mut self) {
        let new_status = self.derive_status();
        if new_status != self.cached_status {
            self.cached_status = new_status;
            // A subagent asks for attention only when its prompt waits: its
            // finishing is the parent's business, not a queue entry each.
            let notable = self.subagent_of.is_none() || new_status == AgentStatus::NeedsInput;
            if let Some(priority) = FocusPriority::from_status(new_status).filter(|_| notable) {
                // Set indicator when entering a notable state
                self.indicator = Some(priority);
            } else if self.indicator.is_some() {
                // Clear stale indicator when agent resumes work
                self.indicator = None;
            }
            self.state_dirty = true;
        }
    }

    /// Derive status from the current session state
    fn derive_status(&self) -> AgentStatus {
        // A subagent's session shows what its last sync derived from the
        // parent's row.
        if let Some(link) = &self.subagent_of {
            return link.status;
        }

        // Pending placeholder sessions always show Pending
        if self.pending_created_at.is_some() {
            return AgentStatus::Pending;
        }

        // Remote sessions derive status from the kind-31988 state event,
        // but override to NeedsInput if there are unresponded permission requests.
        if self.is_remote() {
            if self.has_pending_permissions() {
                return AgentStatus::NeedsInput;
            }
            return self
                .agentic
                .as_ref()
                .and_then(|a| a.remote_status)
                .unwrap_or(AgentStatus::Idle);
        }

        // Check for pending permission requests (needs input) - agentic only
        if self.has_pending_permissions() {
            return AgentStatus::NeedsInput;
        }

        // Check for error in last message
        if let Some(Message::Error(_)) = self.chat.last() {
            return AgentStatus::Error;
        }

        // Check if actively working (has task handle and receiving tokens)
        if self.task_handle.is_some() && self.incoming_tokens.is_some() {
            return AgentStatus::Working;
        }

        // Dave is running the turn's tool calls; the backend's stream may
        // have ended already, but the turn goes on with their answers.
        if self.tool_round.is_some() {
            return AgentStatus::Working;
        }

        // A wake-up turn is running: the backend resumed the session itself.
        if self.wakeup_turn {
            return AgentStatus::Working;
        }

        // A background subagent is still running: the foreground turn has ended
        // (no task handle) but a wake-up turn will resume the session when the
        // task finishes. It is spending tokens on the user's behalf meanwhile,
        // so it stays Working rather than Waiting.
        if self.has_running_background_subagent() {
            return AgentStatus::Working;
        }

        // The turn has ended, but something the session started (a background
        // task, wake-up or cron) will resume it: parked, not done.
        if self.waiting_on.is_waiting(now_unix()) {
            return AgentStatus::Waiting;
        }

        // Check if done (has messages and no active task)
        if !self.chat.is_empty() && self.task_handle.is_none() {
            // Check if the last meaningful message was from assistant
            for msg in self.chat.iter().rev() {
                match msg {
                    Message::Assistant(_) | Message::CompactionComplete(_) => {
                        return AgentStatus::Done;
                    }
                    // Waiting for response. A permission reply row is the
                    // turn's content, not a message waiting, so it is skipped
                    // like the request it answers.
                    m if m.is_user_turn() => return AgentStatus::Idle,
                    Message::Error(_) => return AgentStatus::Error,
                    _ => continue,
                }
            }
        }

        AgentStatus::Idle
    }
}

/// Tracks a pending external editor process
pub struct EditorJob {
    /// The spawned editor process
    pub child: std::process::Child,
    /// Path to the temp file being edited
    pub temp_path: PathBuf,
    /// Session ID that initiated the editor
    pub session_id: SessionId,
}

/// A pending permission the runtime allowlist resolved without a user click
/// (see [`SessionManager::update_all_statuses`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoResolved {
    /// The session the request belongs to.
    pub session: SessionId,
    /// The resolved request's perm id.
    pub perm_id: uuid::Uuid,
}

/// Everything a new session starts with: where it runs, its mode, and the
/// backend, profile, spec and model it runs on. Handed whole to
/// [`SessionManager::create`], so a setting can't be dropped by a create
/// path that forgets to assign it afterwards.
#[derive(Debug, Clone)]
pub struct NewSession {
    /// The session's working directory.
    pub cwd: PathBuf,
    /// Chat or agentic.
    pub ai_mode: AiMode,
    /// The backend, profile, spec and model it runs on.
    pub choice: BackendChoice,
}

/// Manages multiple chat sessions
pub struct SessionManager {
    sessions: HashMap<SessionId, ChatSession>,
    order: Vec<SessionId>, // Sorted by recency (most recent first)
    active: Option<SessionId>,
    next_id: SessionId,
    /// Pending external editor job (only one at a time)
    pub pending_editor: Option<EditorJob>,
    /// Cached agent grouping: host → project → cwd → sessions.
    /// Rebuilt via `rebuild_groups()` when sessions change.
    host_groups: Vec<HostGroup>,
    /// Cached agent grouping by the group each session's card lives in (see
    /// [`CardTitles::group`](crate::card_titles::CardTitles::group)), for
    /// the board groupings (see
    /// [`Grouping::uses_card_tree`](crate::grouping::Grouping::uses_card_tree)).
    /// Rebuilt with `host_groups`.
    outline_groups: Vec<OutlineGroupRows>,
    /// How the list groups sessions, for [`section_tree`](Self::section_tree).
    grouping: crate::grouping::Grouping,
    /// Cached agent grouping by [`grouping`](Self::grouping): one generic
    /// two-level tree for any pair. Rebuilt with `host_groups`.
    section_tree: SectionTree,
    /// Whether host grouping cache must be rebuilt before reads.
    host_groups_dirty: bool,
    /// Cached chat session IDs in recency order.
    chat_ids: Vec<SessionId>,
    /// Whether chat ID cache must be rebuilt before reads.
    chat_ids_dirty: bool,
    /// The current titles of the cards session titles refer to, kept for the
    /// session list (see [`CardTitles`](crate::card_titles::CardTitles)).
    pub card_titles: crate::card_titles::CardTitles,
    /// Each session's `agentium:` ref, to find the session a
    /// `parent-session` names when regrouping.
    session_refs: lineage::SessionRefs,
    /// How sessions spawned one another, for the map's lines (see
    /// [`lineage::walk`]). Rebuilt with the groups.
    lineage_edges: Vec<lineage::Edge>,
}

/// Where a session runs (see [`ChatSession::workspace`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Workspace<'a> {
    /// Empty for this machine.
    pub host: &'a str,
    /// The git repo root shared by the project's worktrees, or the cwd.
    pub project_root: &'a Path,
    pub cwd: &'a Path,
}

/// A group of sessions under a single hostname.
#[derive(Clone)]
pub struct HostGroup {
    pub hostname: String,
    pub project_groups: Vec<ProjectGroup>,
}

/// A group of workspaces (cwds/worktrees) belonging to one project.
///
/// A project is the git repository shared by all its worktrees, so every
/// worktree lands under one sidebar entry instead of scattering per-cwd. A cwd
/// that isn't in a git repo forms its own single-workspace project.
#[derive(Clone)]
pub struct ProjectGroup {
    /// Display slug — the git repo root basename (or cwd basename for non-git).
    pub slug: String,
    /// Grouping key — the project root shared by the worktrees, or the cwd itself.
    pub root: PathBuf,
    pub cwd_groups: Vec<CwdGroup>,
}

impl ProjectGroup {
    /// A project renders "flat" — sessions directly under the project header,
    /// with no workspace sub-level — when it has a single workspace located at
    /// the project root (the common single-checkout case). Multi-workspace
    /// projects (worktrees) and single workspaces sitting in a subdirectory keep
    /// the workspace level so their paths stay distinguishable.
    pub fn is_flat(&self) -> bool {
        self.cwd_groups.len() == 1 && self.cwd_groups[0].cwd == self.root
    }
}

/// A group of sessions sharing a working directory.
#[derive(Clone)]
pub struct CwdGroup {
    pub display_cwd: String,
    pub cwd: PathBuf,
    /// Every session listed here, in the order the list draws them: each
    /// top-level session or chain followed by what nests under it (see
    /// [`lineage`]).
    pub session_ids: Vec<SessionId>,
    /// Where each of [`session_ids`](Self::session_ids) is drawn, parallel to it.
    pub rows: Vec<ListRow>,
    /// The successor chains among [`session_ids`](Self::session_ids), in order.
    pub chains: Vec<ChainSpan>,
}

/// Where one session of a [`CwdGroup`] is drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListRow {
    pub place: Place,
    /// Where the session runs, `host:cwd` or `cwd`, when that isn't the
    /// group's own workspace: a child listed under a session in another
    /// worktree, or on another host. A chain link never is: chains stay in
    /// their own workspace.
    pub elsewhere: Option<String>,
}

/// A successor chain's run of rows in a [`CwdGroup`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainSpan {
    /// Index of the first link in [`CwdGroup::session_ids`].
    pub start: usize,
    /// One past the chain's last row.
    pub end: usize,
}

impl CwdGroup {
    /// The chain starting at row `index`, if one does.
    pub fn chain_at(&self, index: usize) -> Option<&ChainSpan> {
        self.row_run().chain_at(index)
    }

    /// Its rows, as the list draws them.
    pub fn row_run(&self) -> RowRun<'_> {
        RowRun {
            session_ids: &self.session_ids,
            rows: &self.rows,
            chains: &self.chains,
        }
    }
}

/// The sessions whose cards live in one [`OutlineGroup`](notedeck::OutlineGroup)
/// (a headway card's board), for the list's board groupings (see
/// [`Grouping::uses_card_tree`](crate::grouping::Grouping::uses_card_tree)):
/// first under the epics their cards are subissues of
/// ([`epics`](Self::epics)), then the rest. Hosts and workspaces aren't
/// levels here: a remote session names its host on its row
/// ([`ListRow::elsewhere`]).
#[derive(Clone)]
pub struct OutlineGroupRows {
    /// The group's [`key`](notedeck::OutlineGroup::key), or empty for the
    /// sessions whose card isn't looked up yet or lives in no group (or that
    /// have no card), which list last. What a collapse is remembered by.
    pub key: String,
    /// The group's [`label`](notedeck::OutlineGroup::label) as of the last
    /// regroup, empty for the ungrouped. A relabel regroups (see
    /// [`SessionManager::lineage_changed`]), so this is never stale for long.
    /// What the groups sort by.
    pub label: String,
    /// The group's [`emoji`](notedeck::OutlineGroup::emoji) (a board's) as
    /// of the same regroup, drawn as its header's icon; `None` keeps the
    /// generic board glyph.
    pub emoji: Option<String>,
    /// The group's sessions whose cards are subissues of an epic, one group
    /// per epic, by its ref. Drawn before [`session_ids`](Self::session_ids).
    pub epics: Vec<EpicGroup>,
    /// The group's sessions under no epic, in draw order, like
    /// [`CwdGroup::session_ids`].
    pub session_ids: Vec<SessionId>,
    /// Where each of [`session_ids`](Self::session_ids) is drawn, parallel to it.
    pub rows: Vec<ListRow>,
    /// The successor chains among [`session_ids`](Self::session_ids), in order.
    pub chains: Vec<ChainSpan>,
}

impl OutlineGroupRows {
    /// Whether this is the group of sessions with no card or no group.
    pub fn is_ungrouped(&self) -> bool {
        self.key.is_empty()
    }

    /// Its rows under no epic, as the list draws them.
    pub fn row_run(&self) -> RowRun<'_> {
        RowRun {
            session_ids: &self.session_ids,
            rows: &self.rows,
            chains: &self.chains,
        }
    }

    /// Every session listed under the group, in draw order: each epic's,
    /// then the rest.
    pub fn all_session_ids(&self) -> impl Iterator<Item = SessionId> + '_ {
        self.epics
            .iter()
            .flat_map(|e| e.session_ids.iter())
            .chain(&self.session_ids)
            .copied()
    }

    fn rows_mut(&mut self) -> RowsMut<'_> {
        RowsMut {
            session_ids: &mut self.session_ids,
            rows: &mut self.rows,
            chains: &mut self.chains,
        }
    }
}

/// The sessions of a [`OutlineGroupRows`] whose cards are subissues of one epic
/// card, and the sessions on the epic card itself.
#[derive(Clone)]
pub struct EpicGroup {
    /// The epic card's ref (`headway:<board>/<word-id>`).
    pub epic: String,
    /// The epic's title as of the last regroup, `None` until it is looked
    /// up. A title or progress that changes regroups (see
    /// [`SessionManager::lineage_changed`]), so this is never stale for long.
    pub title: Option<String>,
    /// How many of the epic's subissues are done, as `done/total`, when it
    /// has any.
    pub progress: Option<String>,
    /// Its sessions in draw order, like [`CwdGroup::session_ids`].
    pub session_ids: Vec<SessionId>,
    /// Where each of [`session_ids`](Self::session_ids) is drawn, parallel to it.
    pub rows: Vec<ListRow>,
    /// The successor chains among [`session_ids`](Self::session_ids), in order.
    pub chains: Vec<ChainSpan>,
}

impl EpicGroup {
    /// The header text: the epic's title, or its ref until that's known.
    pub fn label(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.epic)
    }

    /// Its rows, as the list draws them.
    pub fn row_run(&self) -> RowRun<'_> {
        RowRun {
            session_ids: &self.session_ids,
            rows: &self.rows,
            chains: &self.chains,
        }
    }

    fn rows_mut(&mut self) -> RowsMut<'_> {
        RowsMut {
            session_ids: &mut self.session_ids,
            rows: &mut self.rows,
            chains: &mut self.chains,
        }
    }
}

/// One group's rows, borrowed: what the list draws for a [`CwdGroup`] or a
/// [`OutlineGroupRows`], whichever grouping is on.
#[derive(Clone, Copy)]
pub struct RowRun<'a> {
    pub session_ids: &'a [SessionId],
    /// Parallel to [`session_ids`](Self::session_ids).
    pub rows: &'a [ListRow],
    pub chains: &'a [ChainSpan],
}

impl<'a> RowRun<'a> {
    /// The chain starting at row `index`, if one does.
    pub fn chain_at(&self, index: usize) -> Option<&'a ChainSpan> {
        self.chains.iter().find(|c| c.start == index)
    }
}

/// The group a session's card lives in (its board), as last looked up.
fn card_group<'a>(
    session: &ChatSession,
    titles: &'a CardTitles,
) -> Option<&'a notedeck::OutlineGroup> {
    titles.group(session.details.card_ref(titles)?)
}

/// Fallback project slug for a root that carries no persisted slug (old events /
/// non-git cwds): the root's basename, or the whole path if it has no final
/// component. A pure alternative to [`crate::worktree::project_for`] that never
/// spawns git, safe to call from the grouping rebuild.
fn project_slug_from_root(root: &std::path::Path) -> String {
    root.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.to_string_lossy().into_owned())
}

/// Append a workspace's sessions to `ids` unless it's a collapsible
/// (multi-session) folder that's currently collapsed.
///
/// A single-session workspace renders inline with no folder header (see
/// `cwd_section_ui`), so it has no collapse UI and stays visible regardless of
/// a stale `is_cwd_collapsed` entry. Only multi-session workspaces get a
/// collapsible folder. This is the one rule shared by flat projects and the
/// workspaces inside a multi-workspace project, keeping `visual_order` in lock
/// step with what `session_list` renders.
fn push_visible_cwd(
    ids: &mut Vec<SessionId>,
    collapse: &crate::collapse_state::CollapseState,
    hostname: &str,
    cwd_group: &CwdGroup,
) {
    let collapsible = cwd_group.session_ids.len() > 1;
    if collapsible && collapse.is_cwd_collapsed(hostname, &cwd_group.cwd) {
        return;
    }
    ids.extend_from_slice(&cwd_group.session_ids);
}

/// How a session's cwd reads in the list: home-abbreviated, or
/// `(unknown)` when it has none.
fn display_cwd(session: &ChatSession) -> String {
    match session.cwd().or(session.details.cwd.as_ref()) {
        Some(cwd) => {
            let home = &session.details.home_dir;
            if home.is_empty() {
                crate::path_utils::abbreviate_path(cwd)
            } else {
                crate::path_utils::abbreviate_with_home(cwd, home)
            }
        }
        None => "(unknown)".to_string(),
    }
}

/// The vectors one group's rows are appended to (see [`push_entry`]).
struct RowsMut<'g> {
    session_ids: &'g mut Vec<SessionId>,
    rows: &'g mut Vec<ListRow>,
    chains: &'g mut Vec<ChainSpan>,
}

/// Append `entry`'s sessions to `into` with their places, and its chain's
/// span. `elsewhere` says what a session's row names about where it runs.
fn push_entry(
    into: RowsMut<'_>,
    entry: lineage::Entry,
    elsewhere: impl Fn(SessionId) -> Option<String>,
) {
    let start = into.session_ids.len();
    for (&id, &place) in entry.ids.iter().zip(&entry.places) {
        into.session_ids.push(id);
        into.rows.push(ListRow {
            place,
            elsewhere: elsewhere(id),
        });
    }
    if entry.chain.is_none() {
        return;
    }
    into.chains.push(ChainSpan {
        start,
        end: into.session_ids.len(),
    });
}

/// Append `entry`'s sessions to `group` with their places, and its chain's
/// span. A session running somewhere other than `group`'s workspace on
/// `hostname` says where on its row.
fn expand_entry(
    group: &mut CwdGroup,
    hostname: &str,
    entry: lineage::Entry,
    sessions: &HashMap<SessionId, ChatSession>,
) {
    let cwd = &group.cwd;
    let into = RowsMut {
        session_ids: &mut group.session_ids,
        rows: &mut group.rows,
        chains: &mut group.chains,
    };
    push_entry(into, entry, |id| {
        let s = sessions.get(&id)?;
        let session_cwd = s.cwd().or(s.details.cwd.as_ref())?;
        let same_host = s.details.hostname == hostname;
        if same_host && session_cwd == cwd {
            return None;
        }
        let shown = display_cwd(s);
        Some(if same_host {
            shown
        } else {
            format!("{}:{shown}", s.details.hostname)
        })
    });
}

/// Append `entry`'s sessions to a group's or an epic's rows. Workspaces
/// aren't shown in group mode, so a row names only a remote session's host.
fn expand_group_entry(
    into: RowsMut<'_>,
    entry: lineage::Entry,
    sessions: &HashMap<SessionId, ChatSession>,
) {
    push_entry(into, entry, |id| {
        let s = sessions.get(&id)?;
        if !s.is_remote() || s.details.hostname.is_empty() {
            return None;
        }
        Some(s.details.hostname.clone())
    });
}

/// What an entry's anchor sorts by inside its group: its card, then its
/// title, so sessions on one card sort by its ref and their rows sit
/// together. A chain sorts by its epic, or its first link.
fn anchor_sort_key<'a>(
    sessions: &'a HashMap<SessionId, ChatSession>,
    entries: &'a HashMap<SessionId, lineage::Entry>,
    titles: &CardTitles,
    anchor: SessionId,
) -> &'a str {
    let session_key = |id: SessionId| {
        sessions
            .get(&id)
            .map(|s| {
                s.details
                    .card_ref(titles)
                    .unwrap_or(s.details.display_title())
            })
            .unwrap_or("")
    };
    let Some(entry) = entries.get(&anchor) else {
        return session_key(anchor);
    };
    match &entry.chain {
        Some(chain) => chain
            .epic
            .as_deref()
            .unwrap_or_else(|| session_key(entry.ids[0])),
        None => session_key(entry.ids[0]),
    }
}

/// The epic an entry anchored at `anchor` lists under in group grouping: a
/// chain's epic, or the card its session's card is a subissue of.
fn entry_epic<'a>(
    sessions: &'a HashMap<SessionId, ChatSession>,
    entries: &'a HashMap<SessionId, lineage::Entry>,
    titles: &'a crate::card_titles::CardTitles,
    anchor: SessionId,
) -> Option<&'a str> {
    if let Some(chain) = entries.get(&anchor).and_then(|e| e.chain.as_ref()) {
        return chain.epic.as_deref();
    }
    let card = sessions.get(&anchor)?.details.card_ref(titles)?;
    titles.parent(card)
}

/// Split a `group`'s sorted `anchors` into its epics' groups and the
/// rest. An entry goes under its epic (see [`entry_epic`]); one on the
/// epic's own card, with no parent of its own, goes first under that epic
/// when the group has it, so an epic's setup session sits with its work.
fn split_by_epic(
    group: &mut OutlineGroupRows,
    anchors: &[SessionId],
    sessions: &HashMap<SessionId, ChatSession>,
    entries: &HashMap<SessionId, lineage::Entry>,
    titles: &crate::card_titles::CardTitles,
) {
    let epic_of = |anchor: SessionId| entry_epic(sessions, entries, titles, anchor);
    for &anchor in anchors {
        let Some(epic) = epic_of(anchor) else {
            continue;
        };
        if group.epics.iter().any(|g| g.epic == epic) {
            continue;
        }
        group.epics.push(EpicGroup {
            epic: epic.to_owned(),
            title: titles.get(epic).map(str::to_owned),
            progress: titles
                .parts(epic)
                .map(|p| format!("{}/{}", p.done, p.total)),
            session_ids: Vec::new(),
            rows: Vec::new(),
            chains: Vec::new(),
        });
    }
    group.epics.sort_by(|a, b| a.epic.cmp(&b.epic));

    // An entry on an epic's own card, with no epic of its own.
    let on_epic = |anchor: SessionId| -> Option<&str> {
        if epic_of(anchor).is_some() {
            return None;
        }
        sessions.get(&anchor)?.details.card_ref(titles)
    };
    for &anchor in anchors {
        let Some(card) = on_epic(anchor) else {
            continue;
        };
        let Some(entry) = entries.get(&anchor) else {
            continue;
        };
        let Some(epic) = group.epics.iter_mut().find(|g| g.epic == card) else {
            continue;
        };
        expand_group_entry(epic.rows_mut(), entry.clone(), sessions);
    }
    for &anchor in anchors {
        let Some(entry) = entries.get(&anchor) else {
            continue;
        };
        if let Some(epic) = epic_of(anchor) {
            if let Some(g) = group.epics.iter_mut().find(|g| g.epic == epic) {
                expand_group_entry(g.rows_mut(), entry.clone(), sessions);
            }
            continue;
        }
        let joined = on_epic(anchor).is_some_and(|card| group.epics.iter().any(|g| g.epic == card));
        if !joined {
            expand_group_entry(group.rows_mut(), entry.clone(), sessions);
        }
    }
}

/// Group the agent sessions anchoring `entries` by the group the anchor's
/// card lives in (see [`card_group`]): groups by label, then the sessions
/// whose card has no group or isn't looked up yet, or that have no card;
/// inside a group,
/// under the epic their card is a subissue of (see [`split_by_epic`]), each
/// level sorted like a workspace's sessions (see [`anchor_sort_key`]), each
/// entry followed by what nests under it.
fn outline_groups(
    order: &[SessionId],
    sessions: &HashMap<SessionId, ChatSession>,
    entries: &HashMap<SessionId, lineage::Entry>,
    titles: &crate::card_titles::CardTitles,
) -> Vec<OutlineGroupRows> {
    let mut groups: Vec<OutlineGroupRows> = Vec::new();
    for &id in order {
        if !entries.contains_key(&id) {
            continue;
        }
        let Some(session) = sessions.get(&id) else {
            continue;
        };
        let group = card_group(session, titles);
        let key = group.map_or("", |g| g.key.as_str());
        match groups.iter_mut().find(|g| g.key == key) {
            Some(rows) => rows.session_ids.push(id),
            None => groups.push(OutlineGroupRows {
                key: key.to_owned(),
                label: group.map(|g| g.label.clone()).unwrap_or_default(),
                emoji: group.and_then(|g| g.emoji.clone()),
                epics: Vec::new(),
                session_ids: vec![id],
                rows: Vec::new(),
                chains: Vec::new(),
            }),
        }
    }
    // Groups by label (then key, for two of one name), and the ungrouped last.
    groups.sort_by(|a, b| {
        a.is_ungrouped()
            .cmp(&b.is_ungrouped())
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.key.cmp(&b.key))
    });
    for group in &mut groups {
        let key = |anchor: &SessionId| anchor_sort_key(sessions, entries, titles, *anchor);
        group
            .session_ids
            .sort_by(|a, b| key(a).cmp(key(b)).then(a.cmp(b)));
        let anchors = std::mem::take(&mut group.session_ids);
        split_by_epic(group, &anchors, sessions, entries, titles);
    }
    groups
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionManager {
    pub fn new() -> Self {
        SessionManager {
            sessions: HashMap::new(),
            order: Vec::new(),
            active: None,
            next_id: 1,
            pending_editor: None,
            host_groups: Vec::new(),
            outline_groups: Vec::new(),
            grouping: Default::default(),
            section_tree: SectionTree::default(),
            host_groups_dirty: false,
            chat_ids: Vec::new(),
            chat_ids_dirty: false,
            card_titles: Default::default(),
            session_refs: Default::default(),
            lineage_edges: Vec::new(),
        }
    }

    /// Create a new session with the given cwd on `backend_type`'s plain
    /// choice (no profile, no spec, default model) and make it active.
    pub fn new_session(
        &mut self,
        cwd: PathBuf,
        ai_mode: AiMode,
        backend_type: BackendType,
    ) -> SessionId {
        self.create(NewSession {
            cwd,
            ai_mode,
            choice: BackendChoice::plain(backend_type),
        })
    }

    /// Create the session `new` describes and make it active.
    ///
    /// Every setting the choice carries (profile, spec, model) is on the
    /// session before it is inserted, so no caller can create one and forget
    /// to set them afterwards: the first dispatch, even later in the same
    /// frame, already sees them.
    pub fn create(&mut self, new: NewSession) -> SessionId {
        let NewSession {
            cwd,
            ai_mode,
            choice:
                BackendChoice {
                    backend,
                    profile,
                    spec,
                    model,
                },
        } = new;
        let id = self.next_id;
        self.next_id += 1;

        let mut session = ChatSession::new(id, cwd, ai_mode, backend);
        let model_id = model.to_model_id().map(str::to_string);
        session.details.requested_model = model_id.clone();
        session.details.model = model_id;
        session.details.profile = profile;
        session.details.agent_spec = spec;
        self.sessions.insert(id, session);
        self.order.insert(0, id); // Most recent first
        self.active = Some(id);
        self.rebuild_groups();

        id
    }

    /// Create a new session that resumes an existing Claude conversation
    pub fn new_resumed_session(
        &mut self,
        cwd: PathBuf,
        resume_session_id: String,
        title: String,
        ai_mode: AiMode,
        backend_type: BackendType,
    ) -> SessionId {
        let id = self.next_id;
        self.next_id += 1;

        let session =
            ChatSession::new_resumed(id, cwd, resume_session_id, title, ai_mode, backend_type);
        self.sessions.insert(id, session);
        self.order.insert(0, id); // Most recent first
        self.active = Some(id);
        self.rebuild_groups();

        id
    }

    /// Create a lightweight pending placeholder session for a remote spawn or
    /// resume. `resume_target` names the session being revived (resume) or is
    /// `None` (spawn) — see [`ChatSession::new_pending_placeholder`].
    pub fn new_pending_placeholder(
        &mut self,
        cwd: PathBuf,
        hostname: String,
        backend_type: BackendType,
        spawn_id: String,
        resume_target: Option<String>,
    ) -> SessionId {
        let id = self.next_id;
        self.next_id += 1;

        let session = ChatSession::new_pending_placeholder(
            id,
            cwd,
            hostname,
            backend_type,
            spawn_id,
            resume_target,
        );
        self.sessions.insert(id, session);
        self.order.insert(0, id);
        self.active = Some(id);
        self.rebuild_groups();

        id
    }

    /// Get a reference to the active session
    pub fn get_active(&self) -> Option<&ChatSession> {
        self.active.and_then(|id| self.sessions.get(&id))
    }

    /// Get a mutable reference to the active session
    pub fn get_active_mut(&mut self) -> Option<&mut ChatSession> {
        self.mark_grouping_cache_dirty();
        self.active.and_then(|id| self.sessions.get_mut(&id))
    }

    /// Get the active session ID
    pub fn active_id(&self) -> Option<SessionId> {
        self.active
    }

    /// Switch to a different session
    pub fn switch_to(&mut self, id: SessionId) -> bool {
        if self.sessions.contains_key(&id) {
            self.active = Some(id);
            true
        } else {
            false
        }
    }

    /// Delete a session
    /// Returns true if the session was deleted, false if it didn't exist.
    /// If the last session is deleted, active will be None and the caller
    /// should open the directory picker to create a new session.
    pub fn delete_session(&mut self, id: SessionId) -> bool {
        if self.sessions.remove(&id).is_some() {
            // A subagent's session lives only as long as its parent's.
            self.sessions
                .retain(|_, s| s.subagent_of.as_ref().is_none_or(|link| link.parent != id));
            let sessions = &self.sessions;
            self.order.retain(|x| sessions.contains_key(x));

            // If we deleted the active session, switch to another
            if self.active.is_some_and(|a| !self.sessions.contains_key(&a)) {
                self.active = self.order.first().copied();
            }
            self.rebuild_groups();
            true
        } else {
            false
        }
    }

    /// Get sessions in order of recency (most recent first)
    pub fn sessions_ordered(&self) -> Vec<&ChatSession> {
        self.order
            .iter()
            .filter_map(|id| self.sessions.get(id))
            .collect()
    }

    /// Update the recency of a session (move to front of order)
    pub fn touch(&mut self, id: SessionId) {
        if self.sessions.contains_key(&id) {
            self.order.retain(|&x| x != id);
            self.order.insert(0, id);
            self.mark_grouping_cache_dirty();
        }
    }

    /// Get the number of sessions
    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    /// Check if there are no sessions
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Get a reference to a session by ID
    pub fn get(&self, id: SessionId) -> Option<&ChatSession> {
        self.sessions.get(&id)
    }

    /// Get a mutable reference to a session by ID
    pub fn get_mut(&mut self, id: SessionId) -> Option<&mut ChatSession> {
        self.mark_grouping_cache_dirty();
        self.sessions.get_mut(&id)
    }

    /// Iterate over all sessions
    pub fn iter(&self) -> impl Iterator<Item = &ChatSession> {
        self.sessions.values()
    }

    /// Iterate over all sessions mutably
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut ChatSession> {
        self.mark_grouping_cache_dirty();
        self.sessions.values_mut()
    }

    /// Update status for all sessions.
    ///
    /// First drains any pending permissions that now match the runtime
    /// allowlist (e.g. after "Allow Always"), then derives status. Returns
    /// the permissions it resolved, whose auto-accept responses the caller
    /// publishes.
    pub fn update_all_statuses(&mut self) -> Vec<AutoResolved> {
        let mut resolved = Vec::new();
        for session in self.sessions.values_mut() {
            let perm_ids = session.auto_resolve_runtime_allowed();
            resolved.extend(perm_ids.into_iter().map(|perm_id| AutoResolved {
                session: session.id,
                perm_id,
            }));
            session.update_status();
        }
        resolved
    }

    /// Get the first session that needs attention (NeedsInput status)
    pub fn find_needs_attention(&self) -> Option<SessionId> {
        for session in self.sessions.values() {
            if session.status() == AgentStatus::NeedsInput {
                return Some(session.id);
            }
        }
        None
    }

    /// Get all session IDs
    pub fn session_ids(&self) -> Vec<SessionId> {
        self.order.clone()
    }

    /// How sessions spawned one another, as of the last regroup (see
    /// [`ensure_grouping_cache`](Self::ensure_grouping_cache)).
    pub fn lineage_edges(&self) -> &[Edge] {
        &self.lineage_edges
    }

    /// The session whose `agentium:` ref is `session_ref`, among those
    /// known at the last regroup.
    pub fn find_by_ref(&self, session_ref: &str) -> Option<SessionId> {
        self.session_refs.find(session_ref)
    }

    /// Get cached agent session groups: host → cwd → sessions.
    pub fn host_groups(&mut self) -> &[HostGroup] {
        self.ensure_grouping_cache();
        &self.host_groups
    }

    /// Get cached agent session groups by card group: group → epic → sessions.
    pub fn outline_groups(&mut self) -> &[OutlineGroupRows] {
        self.ensure_grouping_cache();
        &self.outline_groups
    }

    /// The card groups as of the last regroup, for a reader that can't
    /// borrow the manager mutably: call
    /// [`ensure_grouping_cache`](Self::ensure_grouping_cache) first.
    pub fn outline_groups_as_built(&self) -> &[OutlineGroupRows] {
        &self.outline_groups
    }

    /// How the list groups sessions: what [`section_tree`](Self::section_tree)
    /// is built for.
    pub fn grouping(&self) -> crate::grouping::Grouping {
        self.grouping
    }

    /// Group the list's sessions by `grouping`, regrouping on the next read
    /// when it changed. Kept in step with
    /// [`CollapseState::grouping`](crate::collapse_state::CollapseState::grouping),
    /// which saves it.
    pub fn set_grouping(&mut self, grouping: crate::grouping::Grouping) {
        if self.grouping == grouping {
            return;
        }
        self.grouping = grouping;
        self.mark_grouping_cache_dirty();
    }

    /// The agent sessions in their sections for the current
    /// [`grouping`](Self::grouping) (see [`SectionTree`]), rebuilt only when
    /// the sessions, their cards or the grouping changed.
    pub fn section_tree(&mut self) -> &SectionTree {
        self.ensure_grouping_cache();
        &self.section_tree
    }

    /// Collect unique remote hostnames from all sessions.
    pub fn remote_hostnames(&self) -> Vec<String> {
        let mut hosts: Vec<String> = self
            .sessions
            .values()
            .filter(|session| session.is_remote())
            .map(|session| session.details.hostname.clone())
            .filter(|hostname| !hostname.is_empty())
            .collect();
        hosts.sort_unstable();
        hosts.dedup();
        hosts
    }

    /// Get cached chat session IDs in recency order.
    pub fn chat_ids(&mut self) -> &[SessionId] {
        self.ensure_grouping_cache();
        &self.chat_ids
    }

    /// Session IDs in visual/display order (host → project → cwd groups, or
    /// card groups when grouped by board or epic,
    /// then chats), filtered by collapse state. Sessions inside a collapsed host,
    /// project, or workspace folder are excluded — this must mirror what
    /// `session_list` renders so keyboard nav lands only on visible rows.
    pub fn visual_order(
        &mut self,
        collapse: &crate::collapse_state::CollapseState,
    ) -> Vec<SessionId> {
        self.ensure_grouping_cache();
        let mut ids = Vec::new();
        if collapse.grouping().uses_card_tree() {
            for group in &self.outline_groups {
                if collapse.is_group_collapsed(&group.key) {
                    continue;
                }
                for epic in &group.epics {
                    if !collapse.is_epic_collapsed(&group.key, &epic.epic) {
                        ids.extend_from_slice(&epic.session_ids);
                    }
                }
                ids.extend_from_slice(&group.session_ids);
            }
            ids.extend_from_slice(&self.chat_ids);
            return ids;
        }
        for host_group in &self.host_groups {
            if collapse.is_host_collapsed(&host_group.hostname) {
                continue;
            }
            for project in &host_group.project_groups {
                if project.is_flat() {
                    // Flat projects render flush (no project header): the single
                    // workspace inlines a lone session or folds multiple.
                    push_visible_cwd(
                        &mut ids,
                        collapse,
                        &host_group.hostname,
                        &project.cwd_groups[0],
                    );
                    continue;
                }

                // Multi-workspace project: a collapsible slug header wrapping its
                // workspaces. Each workspace follows the same inline-single /
                // folder-multi rule as a flat project, so a single-session
                // workspace stays visible even with a stale collapse entry.
                if collapse.is_project_collapsed(&host_group.hostname, &project.root) {
                    continue;
                }
                for cwd_group in &project.cwd_groups {
                    push_visible_cwd(&mut ids, collapse, &host_group.hostname, cwd_group);
                }
            }
        }
        ids.extend_from_slice(&self.chat_ids);
        ids
    }

    /// Get a session's index in the recency-ordered list (for keyboard shortcuts).
    pub fn session_index(&self, id: SessionId) -> Option<usize> {
        self.order.iter().position(|&oid| oid == id)
    }

    /// Rebuild the cached host → project → cwd groups from current sessions.
    /// Call after adding/removing sessions or changing a session's cwd/project.
    ///
    /// Sessions are grouped by lineage first (see [`lineage`]): a child
    /// session is listed under the session that spawned it, and a
    /// successor chain as one run. A chain only joins links that run in the
    /// same workspace (host and cwd), so a handoff into another worktree or
    /// host starts a new chain there instead of moving the session.
    pub fn rebuild_groups(&mut self) {
        self.host_groups.clear();
        self.chat_ids.clear();

        let agentic = |s: &&ChatSession| s.ai_mode == AiMode::Agentic;
        // A subagent's virtual session gets no row of its own: it is reached
        // from its parent's chat, the inspector or the scene map.
        let listed = |s: &&ChatSession| s.subagent_of.is_none();
        self.session_refs.sync(
            self.sessions
                .values()
                .filter(agentic)
                .filter_map(|s| Some((s.id, s.agentic.as_ref()?.event_session_id()))),
        );
        let titles = &self.card_titles;
        let nodes: Vec<lineage::Node<'_>> = self
            .order
            .iter()
            .filter_map(|id| self.sessions.get(id))
            .filter(agentic)
            .filter(listed)
            .map(|s| {
                let card = s.details.card_ref(titles);
                lineage::Node {
                    id: s.id,
                    spawner: s
                        .details
                        .parent_session
                        .as_deref()
                        .and_then(|r| self.session_refs.find(r)),
                    relation: s.details.relation,
                    workspace: lineage::Workspace {
                        host: &s.details.hostname,
                        cwd: s.cwd().or(s.details.cwd.as_ref()).map(|p| p.as_path()),
                    },
                    card,
                    card_parent: card.and_then(|c| titles.parent(c)),
                }
            })
            .collect();
        let walked = lineage::walk(&nodes);
        self.lineage_edges = walked.edges;
        let mut entries: HashMap<SessionId, lineage::Entry> =
            walked.entries.into_iter().map(|e| (e.anchor, e)).collect();
        self.outline_groups =
            outline_groups(&self.order, &self.sessions, &entries, &self.card_titles);
        let anchors: Vec<SessionId> = self
            .order
            .iter()
            .copied()
            .filter(|id| entries.contains_key(id))
            .collect();
        self.section_tree = SectionTree::build(
            self.grouping,
            &anchors,
            &section_tree::Sources {
                sessions: &self.sessions,
                entries: &entries,
                titles: &self.card_titles,
            },
        );

        for &id in &self.order {
            let Some(session) = self.sessions.get(&id) else {
                continue;
            };
            if session.ai_mode != AiMode::Agentic {
                // A subagent's session gets no row, as a chat or otherwise.
                if session.ai_mode == AiMode::Chat && session.subagent_of.is_none() {
                    self.chat_ids.push(id);
                }
                continue;
            }
            // Only an entry's anchor places it; the rest of the entry follows.
            if !entries.contains_key(&id) {
                continue;
            }

            // Project identity: the persisted/computed repo root groups all
            // worktrees together.
            let workspace = session.workspace();
            let hostname = workspace.host.to_owned();
            let raw_cwd = workspace.cwd.to_path_buf();
            let project_root = workspace.project_root.to_path_buf();
            let project_slug = session.project_slug().into_owned();

            // Find or create host group
            let host_group = if let Some(hg) = self
                .host_groups
                .iter_mut()
                .find(|hg| hg.hostname == hostname)
            {
                hg
            } else {
                self.host_groups.push(HostGroup {
                    hostname: hostname.clone(),
                    project_groups: Vec::new(),
                });
                self.host_groups.last_mut().unwrap()
            };

            // Find or create project group within host (keyed by root)
            let project_group = if let Some(pg) = host_group
                .project_groups
                .iter_mut()
                .find(|pg| pg.root == project_root)
            {
                pg
            } else {
                host_group.project_groups.push(ProjectGroup {
                    slug: project_slug,
                    root: project_root,
                    cwd_groups: Vec::new(),
                });
                host_group.project_groups.last_mut().unwrap()
            };

            // Find or create cwd group within project. Its session_ids hold
            // only entry anchors until they are sorted and expanded below.
            if let Some(cg) = project_group
                .cwd_groups
                .iter_mut()
                .find(|cg| cg.cwd == raw_cwd)
            {
                cg.session_ids.push(id);
            } else {
                project_group.cwd_groups.push(CwdGroup {
                    display_cwd: display_cwd(session),
                    cwd: raw_cwd,
                    session_ids: vec![id],
                    rows: Vec::new(),
                    chains: Vec::new(),
                });
            }
        }

        // Sort host groups alphabetically (empty hostname = local, sorts first)
        self.host_groups.sort_by(|a, b| a.hostname.cmp(&b.hostname));

        for host_group in &mut self.host_groups {
            // Sort projects by slug (then root, so same-named repos stay stable)
            host_group
                .project_groups
                .sort_by(|a, b| a.slug.cmp(&b.slug).then_with(|| a.root.cmp(&b.root)));

            for project in &mut host_group.project_groups {
                // Sort workspaces, and sessions within each
                project
                    .cwd_groups
                    .sort_by(|a, b| a.display_cwd.cmp(&b.display_cwd));

                for cwd_group in &mut project.cwd_groups {
                    let key = |anchor: &SessionId| {
                        anchor_sort_key(&self.sessions, &entries, &self.card_titles, *anchor)
                    };
                    cwd_group
                        .session_ids
                        .sort_by(|a, b| key(a).cmp(key(b)).then(a.cmp(b)));

                    let anchors = std::mem::take(&mut cwd_group.session_ids);
                    for anchor in anchors {
                        let Some(entry) = entries.remove(&anchor) else {
                            continue;
                        };
                        expand_entry(cwd_group, &host_group.hostname, entry, &self.sessions);
                    }
                }
            }
        }

        self.host_groups_dirty = false;
        self.chat_ids_dirty = false;
    }

    /// Regroup on the next read, because something lineage reads outside
    /// the sessions changed: a card's parent or group (a card moved boards,
    /// or its board was renamed), or a card or epic title or progress a
    /// chain's or group's header shows (see
    /// [`CardTitles::store`](crate::card_titles::CardTitles::store)).
    pub fn lineage_changed(&mut self) {
        self.mark_grouping_cache_dirty();
    }

    /// Mark cached grouping state dirty after mutable session access.
    fn mark_grouping_cache_dirty(&mut self) {
        self.host_groups_dirty = true;
        self.chat_ids_dirty = true;
    }

    /// Ensure host/cwd and chat caches are rebuilt before read access.
    pub fn ensure_grouping_cache(&mut self) {
        if self.host_groups_dirty || self.chat_ids_dirty {
            self.rebuild_groups();
        }
    }
}

impl ChatSession {
    /// Whether the session is actively streaming a response from the backend.
    pub fn is_streaming(&self) -> bool {
        self.incoming_tokens.is_some()
    }

    /// Whether a dispatch is active (message sent to backend, waiting for
    /// or receiving response). This is more reliable than `is_streaming()`
    /// because it covers the window between dispatch and first token arrival.
    pub fn is_dispatched(&self) -> bool {
        !matches!(self.dispatch_state, DispatchState::Idle)
    }

    /// Stop the round of tool calls this turn is running, if any: its jobs
    /// are told to stop, and the next drain answers each call still running
    /// as cancelled and ends the turn without asking the model to go on.
    pub fn cancel_tool_round(&self) {
        if let Some(round) = &self.tool_round {
            round.cancel();
        }
    }

    /// Whether this is a local agentic session with nothing in flight, so its
    /// chat can be swapped for the fold over its notes (see `reconcile.rs`).
    ///
    /// Nothing is in flight when no turn is dispatched or running, no
    /// assistant segment is open, no tool is running (a spontaneous wake-up
    /// turn streams without a dispatch), no permission awaits an answer and no
    /// compaction is under way. Remote sessions already show the fold, and
    /// chat-mode sessions publish nothing to fold.
    ///
    /// A chat that ends on a user turn ([`has_pending_user_message`]) isn't
    /// at rest either, whether or not that turn has been dispatched yet: a
    /// turn is about to start. The dispatch sends the chat's trailing user
    /// messages, and the fold places a message by when it was typed, which
    /// can be above the host's last row (a phone sending as the turn
    /// finished). Swapping the chat then would leave nothing trailing to
    /// dispatch. A permission reply row is not a user turn.
    ///
    /// [`has_pending_user_message`]: Self::has_pending_user_message
    pub fn at_rest(&self) -> bool {
        let Some(agentic) = &self.agentic else {
            return false;
        };
        !self.is_remote()
            && self.backend_type.is_agentic()
            && self.task_handle.is_none()
            && !self.is_dispatched()
            && !self.turn_rows.has_open_assistant()
            && !self.turn_rows.has_running_tools()
            && !agentic.permissions.has_pending()
            && agentic.compact_intent.is_none()
            && !self.has_pending_user_message()
    }

    /// Append a streaming token to the current assistant message.
    ///
    /// If the last message is an Assistant, append there. Otherwise
    /// search backwards through only trailing User messages (queued
    /// ones) for a still-streaming Assistant. If none is found,
    /// create a new Assistant — inserted after the dispatched user
    /// message but before any queued ones.
    ///
    /// We intentionally do NOT search past ToolCalls, ToolResponse,
    /// or other non-User messages. When Claude sends text → tool
    /// call → more text, the post-tool tokens must go into a NEW
    /// Assistant so the tool call appears between the two text blocks.
    pub fn append_token(&mut self, token: &str) {
        // Content arrived — transition AwaitingResponse → Streaming.
        self.dispatch_state.backend_responded();
        self.mark_activity(now_unix());

        // Fast path: last message is the ACTIVE (still-streaming) assistant
        // response. A finalized assistant must NOT be extended — e.g. when a
        // spontaneous wake-up turn begins with no separating user message, the
        // last message is the previous turn's finalized assistant, and its
        // parser is already dropped. Fall through to start a new message.
        if let Some(Message::Assistant(msg)) = self.chat.last_mut() {
            if msg.is_streaming() {
                msg.push_token(token);
                return;
            }
        }

        // Slow path: look backwards through only trailing User messages.
        // If we find a streaming Assistant just before them, append there.
        let mut appended = false;
        for m in self.chat.iter_mut().rev() {
            match m {
                _ if m.is_user_turn() => continue, // skip queued user messages
                Message::Assistant(msg) if msg.is_streaming() => {
                    msg.push_token(token);
                    appended = true;
                    break;
                }
                _ => break, // stop at ToolCalls, ToolResponse, finalized Assistant, etc.
            }
        }

        if !appended {
            // No streaming assistant reachable — start a new one. Route through
            // `insert_turn_content` so it lands after the dispatched user
            // message(s) and this turn's prior content, but before any queued
            // user messages (which must stay trailing to trigger redispatch).
            // `insert_turn_content` records it as the open segment.
            let mut msg = crate::messages::AssistantMessage::new();
            msg.push_token(token);
            self.insert_turn_content(Message::Assistant(msg));
        }
    }

    /// End the open assistant segment: finalize its row so no later token can
    /// extend it, and return its text for publishing.
    ///
    /// Returns `None` when no segment is open, or when the tracked row is no
    /// longer a streaming assistant (the chat was replaced under it) or is
    /// empty. Each segment is returned at most once.
    pub fn close_open_assistant(&mut self) -> Option<String> {
        let idx = self.turn_rows.take_open_assistant()?;
        let Some(Message::Assistant(msg)) = self.chat.get_mut(idx) else {
            return None;
        };
        if !msg.is_streaming() {
            return None;
        }
        msg.finalize();
        if msg.text().is_empty() {
            return None;
        }
        Some(msg.text().to_string())
    }

    /// Whether placing this tool result inserts a new chat row, which ends the
    /// open assistant segment.
    ///
    /// It does not when the result folds into its parent subagent's row
    /// ([`fold_tool_result`](Self::fold_tool_result)) or upgrades its running
    /// row in place ([`place_tool_result`](Self::place_tool_result)); this
    /// mirrors the conditions those two apply.
    pub fn tool_result_inserts_row(&self, result: &ExecutedTool) -> bool {
        let folds = result
            .parent_task_id
            .as_deref()
            .and_then(|id| self.turn_rows.subagent(id))
            .is_some_and(|idx| matches!(self.chat.get(idx), Some(Message::Subagent(_))));
        let upgrades = result
            .tool_use_id
            .as_deref()
            .and_then(|id| self.turn_rows.running_tool(id))
            .is_some_and(|idx| matches!(self.chat.get(idx), Some(Message::ToolRunning(_))));
        !folds && !upgrades
    }

    /// Finalize the last assistant message (cache parsed markdown, etc).
    ///
    /// Searches backwards because queued user messages may appear after
    /// the assistant response in the chat.
    pub fn finalize_last_assistant(&mut self) {
        for msg in self.chat.iter_mut().rev() {
            if let Message::Assistant(assistant) = msg {
                assistant.finalize();
                return;
            }
        }
    }

    /// Get the text of the last assistant message.
    ///
    /// Searches backwards because queued user messages may appear after
    /// the assistant response in the chat.
    pub fn last_assistant_text(&self) -> Option<String> {
        self.chat.iter().rev().find_map(|m| match m {
            Message::Assistant(msg) => {
                let text = msg.text().to_string();
                if text.is_empty() {
                    None
                } else {
                    Some(text)
                }
            }
            _ => None,
        })
    }

    /// Whether the session has an unanswered user message at the end of the
    /// chat that needs to be dispatched to the backend.
    pub fn has_pending_user_message(&self) -> bool {
        self.chat.last().is_some_and(Message::is_user_turn)
    }

    /// Whether a newly arrived remote user message should be dispatched to
    /// the backend right now. Returns false if a dispatch is already
    /// active — the message is already in chat and will be picked up
    /// when the current stream finishes.
    pub fn should_dispatch_remote_message(&self) -> bool {
        !self.is_dispatched() && self.has_pending_user_message()
    }

    /// Mark the current trailing user messages as dispatched to the backend.
    /// Call this when starting a new stream for this session.
    pub fn mark_dispatched(&mut self) {
        let count = self.trailing_user_count();
        self.dispatch_state = DispatchState::AwaitingResponse { count };
        // A fresh turn has produced nothing yet, so its first content must skip
        // past the just-dispatched user message(s).
        self.turn_has_content = false;
        self.start_turn(now_unix());
    }

    /// Record that a turn started at `now` (unix seconds) and number it the
    /// next [`TurnSeq`], unless one is already running: a wake-up turn
    /// reported while a dispatched one runs is the same turn.
    pub fn start_turn(&mut self, now: u64) {
        if self.turn_started_at.is_some() {
            return;
        }
        self.turn_started_at = Some(now);
        self.turns.start();
    }

    /// The running turn's seq, else the last turn's; [`TurnSeq::NONE`] before
    /// this host started one.
    pub fn turn_seq(&self) -> TurnSeq {
        self.turns.last_started()
    }

    /// End the running turn at `now` (unix seconds) and record its span on
    /// the turn's last row, which is returned for the host to publish. `None`,
    /// changing nothing, when no turn is running, so a second stream end for
    /// one turn (a disconnect after its `QueryComplete`) counts it once.
    ///
    /// Call it before the dispatch state resets: the turn's last row is found
    /// from it, before any message queued behind the turn.
    pub fn end_turn(&mut self, now: u64) -> Option<TurnSpan> {
        let start = self.turn_started_at.take()?;
        let span = TurnSpan {
            last_row: self.turn_content_pos().checked_sub(1)?,
            start,
            end: now.max(start),
        };
        self.push_turn(span);
        Some(span)
    }

    /// This chat's finished turns, oldest first.
    pub fn turns(&self) -> &[TurnSpan] {
        self.turns.spans()
    }

    /// Record a finished turn after the others.
    pub fn push_turn(&mut self, span: TurnSpan) {
        self.turns.push(span);
    }

    /// Replace the finished turns with a fold's, which point into the chat it
    /// installed.
    pub fn set_turns(&mut self, turns: Vec<TurnSpan>) {
        self.turns.set(turns);
    }

    /// How long this session has spent working: its finished turns, and the
    /// start of the one running.
    pub fn walltime(&self) -> Walltime {
        Walltime {
            worked_secs: self.turns.worked_secs(),
            working_since: self.running_turn_start(),
        }
    }

    /// When the running turn started, in unix seconds, or `None` when none
    /// runs.
    ///
    /// The host that runs it knows ([`turn_started_at`](Self::turn_started_at)).
    /// An observer infers it from the chat while the owner's status says a
    /// turn is on: the first timed row since the turn began, which is after
    /// both the last finished turn and the last user message dispatched (a
    /// queued one waits at the tail and starts no turn yet). A wake-up turn
    /// has no user message, so it reads from its first reply: a little late.
    /// So does a dispatched queued message, from when it was typed: a little
    /// early.
    fn running_turn_start(&self) -> Option<u64> {
        if !self.is_remote() {
            return self.turn_started_at;
        }
        if !agentium_core::session_loader::status_in_turn(self.status().as_str()) {
            return None;
        }
        let after_turn = self.turns().last().map_or(0, |t| t.last_row + 1);
        let last_user = self
            .chat
            .iter()
            .rposition(|m| matches!(m, Message::User(u) if !u.permission_reply && !u.queued))
            .unwrap_or(0);
        let from = after_turn.max(last_user);
        self.chat.get(from..)?.iter().find_map(row_time)
    }

    /// Index at which this turn's next content (assistant text, a tool row, a
    /// todo, an error, a subagent, …) should be inserted so it lands after the
    /// dispatched user message(s) and this turn's earlier content, but BEFORE any
    /// queued (trailing) user messages.
    ///
    /// Keeping queued user messages as the trailing run of `chat` is load-bearing:
    /// [`needs_redispatch_after_stream_end`](Self::needs_redispatch_after_stream_end)
    /// and [`queued_from`] read the tail to find them, and the redispatch prompt
    /// collects trailing user messages. Content pushed to the end would bury a
    /// queued message and silently drop it.
    fn turn_content_pos(&self) -> usize {
        turn_content_boundary(&self.chat, self.dispatch_state, self.turn_has_content)
    }

    /// Whether the current turn has produced any content yet (drives the queued
    /// indicator's insert-boundary — see [`queued_from`]).
    pub fn turn_has_content(&self) -> bool {
        self.turn_has_content
    }

    /// Insert this turn's content at [`turn_content_pos`](Self::turn_content_pos),
    /// preserving the trailing queued-user invariant, and return the index it
    /// landed at. A streaming assistant, running tool or subagent row is
    /// recorded in [`TurnRows`], which also moves any recorded row the insert
    /// shifts.
    pub fn insert_turn_content(&mut self, message: Message) -> usize {
        if matches!(message, Message::Subagent(_)) {
            self.mark_subagents_changed();
        }
        let pos = self.turn_content_pos();
        self.turn_rows.insert(&mut self.chat, pos, message);
        self.turn_has_content = true;
        pos
    }

    /// Show the reply text a permission response carries as a user row, as
    /// the fold renders that response's note (see
    /// `session_loader::render_conversation_note`).
    /// [`permission_reply_message`](crate::messages::permission_reply_message)
    /// drops empty and canned-placeholder reasons, so a plain allow or deny
    /// adds no row. The reply is this turn's content, not a queued message, so
    /// it goes in through [`insert_turn_content`](Self::insert_turn_content).
    pub fn insert_permission_reply(&mut self, message: Option<&str>) {
        if let Some(reply) = crate::messages::permission_reply_message(message) {
            self.insert_turn_content(Message::User(
                crate::messages::UserMessage::permission_reply(reply),
            ));
        }
    }

    /// Count trailing user messages at the end of the chat.
    pub fn trailing_user_count(&self) -> usize {
        self.chat
            .iter()
            .rev()
            .take_while(|m| m.is_user_turn())
            .count()
    }

    /// Whether the session needs a re-dispatch after a stream ends.
    /// This catches user messages that arrived while we were streaming.
    ///
    /// Uses `dispatch_state` to distinguish genuinely new messages from
    /// messages that were already dispatched:
    ///
    /// - `Streaming`: backend responded, so any trailing user messages
    ///   are genuinely new (queued during the response).
    /// - `AwaitingResponse`: backend returned empty. Only redispatch if
    ///   NEW messages arrived beyond what was dispatched (prevents the
    ///   infinite loop on empty responses).
    /// - `Idle`: nothing to redispatch.
    pub fn needs_redispatch_after_stream_end(&self) -> bool {
        match self.dispatch_state {
            DispatchState::Streaming { .. } => self.has_pending_user_message(),
            DispatchState::AwaitingResponse { count } => self.trailing_user_count() > count,
            DispatchState::Idle => false,
        }
    }

    /// If "Compact & Approve" has reached ReadyToProceed, consume the state,
    /// push a [`PROCEED_MESSAGE`] user message, and return true. The caller
    /// publishes it.
    ///
    /// Called from:
    /// - Local sessions: at stream-end in process_events()
    /// - Remote sessions: on compaction_complete in poll_remote_conversation_events()
    pub fn take_compact_and_proceed(&mut self) -> bool {
        let ready = self
            .agentic
            .as_ref()
            .is_some_and(|a| a.compact_intent == Some(CompactIntent::ReadyToProceed));

        if !ready {
            return false;
        }

        self.agentic.as_mut().unwrap().compact_intent = None;
        self.chat.push(Message::User(PROCEED_MESSAGE.into()));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `create` puts the whole choice on the session before anything can
    /// read it: backend, profile, spec, and the model as both the requested
    /// and the current one. A profile or spec left for the caller to assign
    /// afterwards is one a create path can forget.
    #[test]
    fn create_applies_the_whole_choice() {
        use crate::backend::Model;
        let mut mgr = SessionManager::new();
        let id = mgr.create(NewSession {
            cwd: PathBuf::from("/work"),
            ai_mode: AiMode::Agentic,
            choice: BackendChoice {
                backend: BackendType::Claude,
                profile: Some("hydra".to_string()),
                spec: Some("butler".to_string()),
                model: Model::Custom("glm-5.3-flash".to_string()),
            },
        });

        assert_eq!(mgr.active_id(), Some(id));
        let session = mgr.get(id).unwrap();
        assert_eq!(session.backend_type, BackendType::Claude);
        assert_eq!(session.ai_mode, AiMode::Agentic);
        assert_eq!(session.cwd(), Some(&PathBuf::from("/work")));
        let details = &session.details;
        assert_eq!(details.profile.as_deref(), Some("hydra"));
        assert_eq!(details.agent_spec.as_deref(), Some("butler"));
        assert_eq!(details.requested_model.as_deref(), Some("glm-5.3-flash"));
        assert_eq!(details.model.as_deref(), Some("glm-5.3-flash"));
    }

    /// The scene map repacks when a session joins or moves, never when one
    /// only changes status or title.
    #[test]
    fn scene_membership_ignores_status_and_title() {
        use crate::scene_layout::membership;
        let mut mgr = SessionManager::new();
        let id = mgr.new_session(PathBuf::from("/r/a"), AiMode::Agentic, BackendType::Claude);
        let m0 = membership(&mgr);

        let session = mgr.get_mut(id).unwrap();
        session.cached_status = AgentStatus::Working;
        session.details.title = "renamed".to_string();
        assert_eq!(membership(&mgr), m0);

        mgr.get_mut(id).unwrap().details.hostname = "hydra".to_string();
        let m1 = membership(&mgr);
        assert_ne!(m1, m0);

        mgr.new_session(PathBuf::from("/r/b"), AiMode::Agentic, BackendType::Claude);
        assert_ne!(membership(&mgr), m1);
    }
    use crate::backend::BackendType;
    use crate::card_titles::CardLookup;
    use crate::collapse_state::CollapseState;
    use crate::config::AiMode;
    use crate::messages::AssistantMessage;
    use std::sync::mpsc;

    /// The wire vocabulary in `agentium_core` and this crate's mapping onto the
    /// backend SDK's enum are declared in two places and must not drift: every
    /// canonical mode a client may put on the wire has to survive a round trip
    /// through the converters here. A mode added to one side and not the other
    /// would silently arrive as `Default`.
    #[test]
    fn every_wire_permission_mode_round_trips() {
        for mode in agentium_core::permission_mode::PERMISSION_MODES {
            assert_eq!(
                permission_mode_to_str(permission_mode_from_str(mode)),
                mode,
                "wire mode {mode} does not round-trip through this crate's converters",
            );
        }
    }

    #[test]
    fn runtime_allowlist_grants_persist_per_session() {
        let mut agentic = AgenticSessionData::new(PathBuf::from("/tmp"));

        // Off: a command not on the allowlist is not auto-accepted.
        let ls = serde_json::json!({ "command": "ls -la" });
        assert!(!agentic.should_runtime_allow("Bash", &ls));

        // Granting `ls` (by binary name) auto-accepts future `ls` invocations
        // this session, but not other binaries.
        agentic.add_runtime_allow("Bash", &ls);
        assert!(agentic.should_runtime_allow("Bash", &serde_json::json!({ "command": "ls foo" })));
        assert!(
            !agentic.should_runtime_allow("Bash", &serde_json::json!({ "command": "rm -rf /" }))
        );
    }

    /// Bypass accepts every tool call with no grant on the allowlist, on any
    /// backend, but still leaves a question or a plan review to the user.
    #[test]
    fn bypass_mode_accepts_every_tool_but_not_decisions() {
        let mut agentic = AgenticSessionData::new(PathBuf::from("/tmp"));
        let rm = serde_json::json!({ "command": "rm -rf target" });
        assert!(!agentic.should_runtime_allow("Bash", &rm));

        agentic.permission_mode = PermissionMode::BypassPermissions;
        assert!(agentic.should_runtime_allow("Bash", &rm));
        assert!(agentic.should_runtime_allow("Edit", &serde_json::json!({ "file_path": "/a" })));
        assert!(!agentic.should_runtime_allow("AskUserQuestion", &serde_json::json!({})));
        assert!(!agentic.should_runtime_allow("ExitPlanMode", &serde_json::json!({})));

        // Leaving bypass prompts again; it granted nothing that outlives it.
        agentic.permission_mode = PermissionMode::Auto;
        assert!(!agentic.should_runtime_allow("Bash", &rm));
    }

    /// Revoking a grant makes the next matching request prompt again, and
    /// leaves the other grants alone.
    #[test]
    fn revoked_runtime_allow_prompts_again() {
        let mut agentic = AgenticSessionData::new(PathBuf::from("/tmp"));
        let git = serde_json::json!({ "command": "git status" });
        let edit = serde_json::json!({ "file_path": "/tmp/a" });

        let rule = agentic.add_runtime_allow("Bash", &git).unwrap();
        agentic.add_runtime_allow("Edit", &edit);
        assert_eq!(rule, RuntimeAllow::Command("git".into()));
        assert_eq!(rule.to_string(), "Bash(git:*)");

        assert!(agentic.remove_runtime_allow(&rule));
        assert!(!agentic.should_runtime_allow("Bash", &git));
        assert!(agentic.should_runtime_allow("Edit", &edit));
        // Gone already.
        assert!(!agentic.remove_runtime_allow(&rule));
    }

    /// A tool grant and a Bash binary of the same name are different rules.
    #[test]
    fn tool_grant_does_not_cover_a_bash_binary_of_its_name() {
        let mut agentic = AgenticSessionData::new(PathBuf::from("/tmp"));
        agentic.add_runtime_allow("Read", &serde_json::json!({ "file_path": "/a" }));
        assert!(!agentic.should_runtime_allow("Bash", &serde_json::json!({ "command": "Read x" })));
        assert!(agentic.should_runtime_allow("Read", &serde_json::json!({ "file_path": "/b" })));
    }

    #[test]
    fn decision_tools_never_auto_accepted() {
        let mut agentic = AgenticSessionData::new(PathBuf::from("/tmp"));

        let question = serde_json::json!({
            "questions": [{
                "header": "Approach",
                "question": "Which one?",
                "options": [{ "label": "A" }, { "label": "B" }],
            }],
        });
        let plan = serde_json::json!({ "plan": "# Do the thing" });

        // A question set / plan review needs a real user decision, so it is
        // never auto-accepted — not even if it were somehow on the allowlist.
        assert!(!agentic.should_runtime_allow("AskUserQuestion", &question));
        assert!(!agentic.should_runtime_allow("ExitPlanMode", &plan));

        agentic.add_runtime_allow("AskUserQuestion", &question);
        agentic.add_runtime_allow("ExitPlanMode", &plan);
        assert!(!agentic.should_runtime_allow("AskUserQuestion", &question));
        assert!(!agentic.should_runtime_allow("ExitPlanMode", &plan));
    }

    fn test_session() -> ChatSession {
        ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Claude,
        )
    }

    /// Each turn this host starts gets the next seq; a wake-up reported while
    /// a dispatched turn runs is that turn, and a chat replace keeps the count.
    #[test]
    fn a_turn_is_numbered_once() {
        let mut session = test_session();
        assert_eq!(session.turn_seq(), TurnSeq::NONE);
        session.chat.push(Message::User("go".into()));
        session.mark_dispatched();
        let first = session.turn_seq();
        assert!(first > TurnSeq::NONE);
        session.start_turn(now_unix());
        assert_eq!(session.turn_seq(), first, "a wake-up mid-dispatch");
        session.append_token("done");
        session.end_turn(now_unix()).expect("a turn was running");
        assert_eq!(session.turn_seq(), first, "the last turn, once it ended");

        session.set_turns(Vec::new());
        assert_eq!(session.turn_seq(), first, "a chat replace keeps the count");
        session.start_turn(now_unix());
        assert_eq!(session.turn_seq().turns_since(first), Some(1));
    }

    /// A turn's time counts once, from its start to its end, and lands on the
    /// row it ended on; a second end for the same turn (a disconnect after its
    /// `QueryComplete`) changes nothing, and a start while one runs is the
    /// same turn.
    #[test]
    fn turn_time_counts_once_per_turn() {
        let mut session = test_session();
        session.chat.push(Message::User("go".into()));
        session.start_turn(1_000);
        session.mark_dispatched();
        assert_eq!(session.turn_started_at, Some(1_000), "dispatch keeps it");
        session.append_token("done");

        let span = session.end_turn(1_090).expect("a turn was running");
        assert_eq!(
            span,
            TurnSpan {
                last_row: 1,
                start: 1_000,
                end: 1_090,
            }
        );
        assert_eq!(session.turns(), [span]);
        assert_eq!(session.end_turn(1_100), None, "ended already");
        assert_eq!(
            session.walltime(),
            Walltime {
                worked_secs: 90,
                working_since: None,
            }
        );

        session.start_turn(2_000);
        session.start_turn(2_010);
        assert_eq!(session.walltime().total_at(2_020), 110);
        session.end_turn(2_030);
        assert_eq!(session.turns.worked_secs(), 120);
        assert_eq!(session.turns().len(), 2);
    }

    /// A message queued during a turn is the next turn's, so the turn ends on
    /// the row before it.
    #[test]
    fn a_turn_ends_before_the_message_queued_behind_it() {
        let mut session = test_session();
        session.chat.push(Message::User("first".into()));
        session.start_turn(1_000);
        session.mark_dispatched();
        session.append_token("working on it");
        session.chat.push(Message::User("second".into()));

        let span = session.end_turn(1_060).expect("a turn was running");
        assert_eq!(span.last_row, 1, "the reply, not the queued message");
    }

    /// The finished turns point into the chat they were recorded on, so a
    /// replaced chat drops them until a fold installs its own.
    #[test]
    fn replacing_the_chat_drops_its_turns() {
        let mut session = test_session();
        session.chat.push(Message::User("go".into()));
        session.start_turn(1_000);
        session.end_turn(1_030);
        assert_eq!(session.turns().len(), 1);

        session.replace_chat(vec![Message::User("go".into())]);
        assert!(session.turns().is_empty());
        assert_eq!(session.walltime().worked_secs, 0);

        session.set_turns(vec![TurnSpan {
            last_row: 0,
            start: 1_000,
            end: 1_045,
        }]);
        assert_eq!(session.walltime().worked_secs, 45, "the fold's turns");
    }

    /// An observer has no clock of its own for the owner's turn: while the
    /// owner says one runs, it starts at the first timed row since the last
    /// finished turn and the last dispatched message. A message still queued
    /// at the tail starts nothing.
    #[test]
    fn an_observer_infers_the_running_turn_start() {
        use crate::messages::UserMessage;

        let mut session = test_session();
        session.source = SessionSource::Remote;
        let user = |text: &str, sent_at: u64, queued: bool| {
            Message::User(UserMessage {
                sent_at: Some(sent_at),
                queued,
                ..UserMessage::from(text)
            })
        };
        session.replace_chat(vec![
            user("first", 1_000, false),
            Message::Assistant(AssistantMessage::new().with_sent_at(1_020)),
            user("second", 2_000, false),
            Message::ToolResponse(crate::tools::ToolResponse::error("t".into(), "x".into())),
            Message::Assistant(AssistantMessage::new().with_sent_at(2_050)),
            user("waiting", 2_060, true),
        ]);
        session.set_turns(vec![TurnSpan {
            last_row: 1,
            start: 1_000,
            end: 1_030,
        }]);

        session.agentic.as_mut().unwrap().remote_status = None;
        session.update_status();
        assert_eq!(session.walltime().working_since, None, "idle");

        session.agentic.as_mut().unwrap().remote_status = Some(AgentStatus::Working);
        session.update_status();
        let walltime = session.walltime();
        assert_eq!(walltime.working_since, Some(2_000));
        assert_eq!(walltime.total_at(2_100), 30 + 100);
    }

    #[test]
    fn mark_activity_keeps_the_newest() {
        let mut session = test_session();
        assert_eq!(session.last_activity, None);

        session.mark_activity(1_000);
        assert_eq!(session.last_activity, Some(1_000));

        // A newer timestamp advances it.
        session.mark_activity(2_000);
        assert_eq!(session.last_activity, Some(2_000));

        // An older (out-of-order) timestamp does not move it backwards.
        session.mark_activity(1_500);
        assert_eq!(session.last_activity, Some(2_000));
    }

    fn create_grouped_session(
        mgr: &mut SessionManager,
        hostname: &str,
        cwd: &str,
        title: &str,
        ai_mode: AiMode,
    ) -> SessionId {
        let backend = match ai_mode {
            AiMode::Agentic => BackendType::Claude,
            AiMode::Chat => BackendType::OpenAI,
        };
        let id = mgr.new_session(PathBuf::from(cwd), ai_mode, backend);
        let session = mgr.get_mut(id).expect("session should exist");
        session.details.hostname = hostname.to_string();
        session.details.title = title.to_string();
        session.details.custom_title = None;
        session.details.home_dir = "/home/tester".to_string();
        id
    }

    /// A session is on the card its title names, else the one its issue url
    /// names; a session spawned on a card with a title of its own still sorts
    /// next to the card's other sessions, between titles it would otherwise
    /// sort among.
    #[test]
    fn sessions_on_one_card_sort_together_by_title_ref_or_issue_url() {
        let card = "headway:dave/tone-grief-hour";
        let mut mgr = SessionManager::new();
        let by_title = create_grouped_session(&mut mgr, "", "/w", card, AiMode::Agentic);
        let other = create_grouped_session(&mut mgr, "", "/w", "investigate", AiMode::Agentic);
        let by_issue = create_grouped_session(&mut mgr, "", "/w", "zz retry", AiMode::Agentic);
        mgr.get_mut(by_issue).unwrap().details.issue_url = Some(card.to_string());
        let loose = create_grouped_session(&mut mgr, "", "/w", "aa notes", AiMode::Agentic);
        mgr.get_mut(loose).unwrap().details.issue_url = Some("https://x/1".to_string());
        mgr.card_titles.store(card, CardLookup::card("Tone"), 0.0);
        mgr.rebuild_groups();

        let titles = &mgr.card_titles;
        let details = |id| &mgr.get(id).unwrap().details;
        assert_eq!(details(by_title).card_ref(titles), Some(card));
        assert_eq!(details(by_issue).card_ref(titles), Some(card));
        assert_eq!(details(by_issue).title_ref(titles), None);
        assert_eq!(
            details(loose).card_ref(titles),
            None,
            "an issue url that isn't a card"
        );

        let ids = &mgr.host_groups()[0].project_groups[0].cwd_groups[0].session_ids;
        assert_eq!(ids, &[loose, by_title, by_issue, other]);
    }

    /// Dave knows no card scheme: a title is a card only once its lookup
    /// found an outline. An `agentium:` title resolves to a session, which
    /// has none, so it isn't a card, and neither is a card ref not looked
    /// up yet or one whose card isn't in the db.
    #[test]
    fn only_a_reference_with_an_outline_is_a_card() {
        let card = "headway:a/x-y-z";
        let session_ref = "agentium:tone-grief-hour";
        let missing = "headway:a/not-here-yet";
        let mut mgr = SessionManager::new();
        let on_card = create_grouped_session(&mut mgr, "", "/w", card, AiMode::Agentic);
        let on_session = create_grouped_session(&mut mgr, "", "/w", session_ref, AiMode::Agentic);
        let on_missing = create_grouped_session(&mut mgr, "", "/w", missing, AiMode::Agentic);
        let plain = create_grouped_session(&mut mgr, "", "/w", "investigate", AiMode::Agentic);

        let details = |mgr: &SessionManager, id| {
            mgr.get(id)
                .unwrap()
                .details
                .card_ref(&mgr.card_titles)
                .map(str::to_owned)
        };
        assert_eq!(details(&mgr, on_card), None, "not looked up yet");

        mgr.card_titles.store(card, CardLookup::card("XYZ"), 0.0);
        mgr.card_titles
            .store(session_ref, CardLookup::titled("a session"), 0.0);
        mgr.card_titles.store(missing, CardLookup::default(), 0.0);
        assert_eq!(details(&mgr, on_card).as_deref(), Some(card));
        assert_eq!(details(&mgr, on_session), None, "a session has no outline");
        assert_eq!(details(&mgr, on_missing), None, "didn't resolve");
        assert_eq!(details(&mgr, plain), None);
    }

    #[test]
    fn dispatch_when_idle_with_user_message() {
        let mut session = test_session();
        session.chat.push(Message::User("hello".into()));
        assert!(session.should_dispatch_remote_message());
    }

    #[test]
    fn no_dispatch_while_streaming() {
        let mut session = test_session();
        session.chat.push(Message::User("hello".into()));

        // Dispatch and start streaming
        let _tx = make_streaming(&mut session);

        // New user message arrives while streaming
        session.chat.push(Message::User("another".into()));
        assert!(!session.should_dispatch_remote_message());
    }

    #[test]
    fn redispatch_after_stream_ends_with_pending_user_message() {
        let mut session = test_session();
        session.chat.push(Message::User("msg1".into()));

        // Dispatch and start streaming
        let tx = make_streaming(&mut session);

        // Assistant responds via append_token (transitions to Streaming)
        session.append_token("response");
        session.finalize_last_assistant();

        // New user message arrives while stream is still open
        session.chat.push(Message::User("msg2".into()));

        // Stream ends
        drop(tx);
        session.incoming_tokens = None;

        assert!(session.needs_redispatch_after_stream_end());
    }

    #[test]
    fn no_redispatch_when_assistant_is_last() {
        let mut session = test_session();
        session.chat.push(Message::User("hello".into()));

        // Dispatch and start streaming
        let tx = make_streaming(&mut session);

        // Backend responds
        session.append_token("done");
        session.finalize_last_assistant();

        drop(tx);
        session.incoming_tokens = None;

        assert!(!session.needs_redispatch_after_stream_end());
    }

    /// The key bug scenario: multiple remote messages arrive across frames
    /// while streaming. None should trigger dispatch. After stream ends,
    /// the last pending message should trigger redispatch.
    #[test]
    fn multiple_remote_messages_while_streaming() {
        let mut session = test_session();

        // First message — dispatched normally
        session.chat.push(Message::User("msg1".into()));
        assert!(session.should_dispatch_remote_message());

        // Dispatch and start streaming
        let tx = make_streaming(&mut session);

        // Messages arrive one per frame while streaming
        session.chat.push(Message::User("msg2".into()));
        assert!(!session.should_dispatch_remote_message());

        session.chat.push(Message::User("msg3".into()));
        assert!(!session.should_dispatch_remote_message());

        // Stream ends (backend didn't produce content — e.g. connection dropped)
        drop(tx);
        session.incoming_tokens = None;

        // Should redispatch — new messages arrived beyond what was dispatched
        assert!(session.needs_redispatch_after_stream_end());
    }

    // ---- append_token tests ----

    #[test]
    fn append_token_creates_assistant_when_empty() {
        let mut session = test_session();
        session.append_token("hello");
        assert!(matches!(session.chat.last(), Some(Message::Assistant(_))));
        assert_eq!(session.last_assistant_text().unwrap(), "hello");
    }

    #[test]
    fn append_token_extends_existing_assistant() {
        let mut session = test_session();
        session.chat.push(Message::User("hi".into()));
        session.append_token("hel");
        session.append_token("lo");
        assert_eq!(session.last_assistant_text().unwrap(), "hello");
        assert!(matches!(session.chat.last(), Some(Message::Assistant(_))));
    }

    /// The key bug this prevents: tokens arriving after a queued user
    /// message must NOT create a new Assistant that buries the queued
    /// message. They should append to the existing Assistant before it.
    #[test]
    fn tokens_after_queued_message_dont_bury_it() {
        let mut session = test_session();

        // User sends initial message, dispatched and streaming starts
        session.chat.push(Message::User("hello".into()));
        let _tx = make_streaming(&mut session);
        session.append_token("Sure, ");
        session.append_token("I can ");

        // User queues a follow-up while streaming
        session.chat.push(Message::User("also do this".into()));

        // More tokens arrive from the CURRENT stream (not the queued msg)
        session.append_token("help!");

        // The queued user message must still be last
        assert!(
            matches!(session.chat.last(), Some(Message::User(_))),
            "queued user message should still be the last message"
        );
        assert!(session.has_pending_user_message());

        // Tokens should have been appended to the existing assistant
        assert_eq!(session.last_assistant_text().unwrap(), "Sure, I can help!");

        // After stream ends, redispatch should fire
        assert!(session.needs_redispatch_after_stream_end());
    }

    /// Multiple queued messages: all should remain after the assistant
    /// response, and redispatch should still trigger.
    #[test]
    fn multiple_queued_messages_preserved() {
        let mut session = test_session();

        session.chat.push(Message::User("first".into()));
        let _tx = make_streaming(&mut session);
        session.append_token("response");

        // Queue two messages
        session.chat.push(Message::User("second".into()));
        session.chat.push(Message::User("third".into()));

        // More tokens arrive
        session.append_token(" done");

        // Last message should still be the queued user message
        assert!(session.has_pending_user_message());
        assert!(session.needs_redispatch_after_stream_end());

        // Assistant text should be the combined response
        assert_eq!(session.last_assistant_text().unwrap(), "response done");
    }

    /// After a turn is finalized, a new user message is sent and Claude
    /// responds. Tokens for the NEW response must create a new Assistant
    /// after the user message, not append to the finalized old one.
    /// This was the root cause of the infinite redispatch loop.
    #[test]
    fn tokens_after_finalized_turn_create_new_assistant() {
        let mut session = test_session();

        // Complete turn 1
        session.chat.push(Message::User("hello".into()));
        session.append_token("first response");
        session.finalize_last_assistant();

        // User sends a new message (primary, not queued). The real send path
        // (`send_user_message_for`) marks it dispatched before streaming, which
        // is what distinguishes a dispatched user message from a queued one.
        session.chat.push(Message::User("follow up".into()));
        session.mark_dispatched();

        // Tokens arrive from Claude's new response
        session.append_token("second ");
        session.append_token("response");

        // The new tokens must be in a NEW assistant after the user message
        assert!(
            matches!(session.chat.last(), Some(Message::Assistant(_))),
            "new assistant should be the last message"
        );
        assert_eq!(session.last_assistant_text().unwrap(), "second response");

        // The old assistant should still have its original text
        let first_assistant_text = session
            .chat
            .iter()
            .find_map(|m| match m {
                Message::Assistant(msg) => {
                    let t = msg.text().to_string();
                    if t == "first response" {
                        Some(t)
                    } else {
                        None
                    }
                }
                _ => None,
            })
            .expect("original assistant should still exist");
        assert_eq!(first_assistant_text, "first response");

        // No pending user message — assistant is last
        assert!(!session.has_pending_user_message());
    }

    /// A spontaneous wake-up turn (a background task completing) begins with no
    /// separating user message: the last chat message is the PREVIOUS turn's
    /// finalized assistant. Its tokens must start a NEW assistant bubble, not
    /// extend the finalized one (whose parser is already dropped, so appended
    /// text would neither render nor belong to that turn).
    #[test]
    fn wakeup_tokens_after_finalized_assistant_start_new_bubble() {
        let mut session = test_session();

        // Complete turn 1 (user + finalized assistant) with no queued message.
        session
            .chat
            .push(Message::User("start a background task".into()));
        session.append_token("started it");
        session.finalize_last_assistant();
        session.dispatch_state.stream_ended();

        let before = session.chat.len();

        // Wake-up turn tokens arrive with the finalized assistant last and no
        // user message in between.
        session.append_token("bg task ");
        session.append_token("done");

        // A new assistant bubble was created for the wake-up turn.
        assert_eq!(session.chat.len(), before + 1);
        assert!(matches!(session.chat.last(), Some(Message::Assistant(_))));
        assert_eq!(session.last_assistant_text().unwrap(), "bg task done");

        // The previous turn's assistant is preserved untouched.
        let preserved = session
            .chat
            .iter()
            .any(|m| matches!(m, Message::Assistant(msg) if msg.text() == "started it"));
        assert!(preserved, "previous assistant should be preserved");
    }

    /// When a queued message arrives before the first token, the new
    /// Assistant must be inserted between the dispatched user message
    /// and the queued one, not after the queued one.
    #[test]
    fn queued_before_first_token_ordering() {
        let mut session = test_session();

        // Turn 1 complete
        session.chat.push(Message::User("hello".into()));
        session.append_token("response 1");
        session.finalize_last_assistant();

        // User sends a new message, dispatched to Claude (single dispatch)
        session.chat.push(Message::User("follow up".into()));
        session.mark_dispatched();

        // User queues another message BEFORE any tokens arrive
        session.chat.push(Message::User("queued msg".into()));

        // Now first token arrives from Claude's response to "follow up"
        session.append_token("response ");
        session.append_token("2");

        // Expected order: User("follow up"), Assistant("response 2"), User("queued msg")
        let msgs: Vec<&str> = session
            .chat
            .iter()
            .filter_map(|m| match m {
                Message::User(s) if s.text == "follow up" => Some("U:follow up"),
                Message::User(s) if s.text == "queued msg" => Some("U:queued msg"),
                Message::Assistant(a) if a.text() == "response 2" => Some("A:response 2"),
                _ => None,
            })
            .collect();
        assert_eq!(
            msgs,
            vec!["U:follow up", "A:response 2", "U:queued msg"],
            "assistant response should appear between dispatched and queued messages"
        );

        // Queued message should still be last → triggers redispatch
        assert!(session.has_pending_user_message());
    }

    /// Text → tool call → more text: post-tool tokens must create a
    /// new Assistant so the tool call appears between the two text blocks,
    /// not get appended to the pre-tool Assistant (which would push the
    /// tool call to the bottom).
    #[test]
    fn tokens_after_tool_call_create_new_assistant() {
        let mut session = test_session();

        session.chat.push(Message::User("do something".into()));
        session.append_token("Let me read that file.");

        // Tool call arrives mid-stream
        let tool = crate::tools::ToolCall::invalid(
            "call-1".into(),
            Some("Read".into()),
            None,
            "test".into(),
        );
        session.chat.push(Message::ToolCalls(vec![tool]));
        session
            .chat
            .push(Message::ToolResponse(crate::tools::ToolResponse::error(
                "call-1".into(),
                "test result".into(),
            )));

        // More tokens arrive after the tool call
        session.append_token("Here is what I found.");

        // Verify ordering: Assistant, ToolCalls, ToolResponse, Assistant
        let labels: Vec<&str> = session
            .chat
            .iter()
            .map(|m| match m {
                Message::User(_) => "User",
                Message::Assistant(_) => "Assistant",
                Message::ToolCalls(_) => "ToolCalls",
                Message::ToolResponse(_) => "ToolResponse",
                _ => "Other",
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                "User",
                "Assistant",
                "ToolCalls",
                "ToolResponse",
                "Assistant"
            ],
            "post-tool tokens should be in a new assistant, not appended to the first"
        );

        // Verify content of each assistant
        let assistants: Vec<String> = session
            .chat
            .iter()
            .filter_map(|m| match m {
                Message::Assistant(a) => Some(a.text().to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(assistants[0], "Let me read that file.");
        assert_eq!(assistants[1], "Here is what I found.");
    }

    // ---- finalize_last_assistant tests ----

    #[test]
    fn finalize_finds_assistant_before_queued_messages() {
        let mut session = test_session();

        session.chat.push(Message::User("hi".into()));
        session.append_token("response");
        session.chat.push(Message::User("queued".into()));

        // Should finalize without panicking, even though last() is User
        session.finalize_last_assistant();

        // Asserting the queued message survived says nothing: this function
        // can't add, remove or reorder messages. Assert what it is for — the
        // assistant sitting *behind* the queued user message got finalized.
        let assistant = session
            .chat
            .iter()
            .find_map(|m| match m {
                Message::Assistant(a) => Some(a),
                _ => None,
            })
            .expect("the streamed assistant is in the chat");
        assert!(
            !assistant.is_streaming(),
            "the assistant behind the queued user message must be finalized"
        );
    }

    // ---- status tests ----

    /// Helper to put a session into "streaming" state.
    /// Also calls `mark_dispatched()` to mirror what `send_user_message_for()`
    /// does in real code — the trailing user messages are marked as dispatched.
    fn make_streaming(session: &mut ChatSession) -> mpsc::Sender<DaveApiResponse> {
        session.mark_dispatched();
        let (tx, rx) = mpsc::channel::<DaveApiResponse>();
        session.incoming_tokens = Some(rx);
        tx
    }

    #[test]
    fn status_idle_initially() {
        let session = test_session();
        assert_eq!(session.status(), AgentStatus::Idle);
    }

    #[test]
    fn status_idle_with_pending_user_message() {
        let mut session = test_session();
        session.chat.push(Message::User("hello".into()));
        session.update_status();
        // No task handle or incoming tokens → Idle
        assert_eq!(session.status(), AgentStatus::Idle);
    }

    #[test]
    fn status_done_when_assistant_is_last() {
        let mut session = test_session();
        session.chat.push(Message::User("hello".into()));
        session
            .chat
            .push(Message::Assistant(AssistantMessage::from_text(
                "reply".into(),
            )));
        session.update_status();
        assert_eq!(session.status(), AgentStatus::Done);
    }

    // ---- batch redispatch lifecycle tests ----

    /// Simulates the full lifecycle of queued message batch dispatch:
    /// 1. User sends message → dispatched
    /// 2. While streaming, user queues 3 more messages
    /// 3. Stream ends → needs_redispatch is true
    /// 4. On redispatch, get_pending_user_messages collects all 3
    /// 5. After redispatch, new tokens create response after all queued msgs
    #[test]
    fn batch_redispatch_full_lifecycle() {
        let mut session = test_session();
        use crate::backend::shared;

        // Step 1: User sends first message, it gets dispatched (single)
        session.chat.push(Message::User("hello".into()));
        assert!(session.should_dispatch_remote_message());

        // Backend starts streaming (mark_dispatched called by make_streaming)
        let tx = make_streaming(&mut session);
        assert!(session.is_streaming());
        assert!(!session.should_dispatch_remote_message());

        // First tokens arrive
        session.append_token("Sure, ");
        session.append_token("I can help.");

        // Step 2: User queues 3 messages while streaming
        session.chat.push(Message::User("also".into()));
        session.chat.push(Message::User("do this".into()));
        session.chat.push(Message::User("and this".into()));

        // Should NOT dispatch while streaming
        assert!(!session.should_dispatch_remote_message());

        // More tokens arrive — should append to the streaming assistant,
        // not create new ones after the queued messages
        session.append_token(" Let me ");
        session.append_token("check.");

        // Verify the assistant text is continuous
        assert_eq!(
            session.last_assistant_text().unwrap(),
            "Sure, I can help. Let me check."
        );

        // Queued messages should still be at the end
        assert!(session.has_pending_user_message());

        // Step 3: Stream ends
        session.finalize_last_assistant();
        drop(tx);
        session.incoming_tokens = None;

        assert!(!session.is_streaming());
        assert!(session.needs_redispatch_after_stream_end());

        // Step 4: At redispatch time, get_pending_user_messages should
        // collect ALL trailing user messages
        let prompt = shared::get_pending_user_messages(&session.chat);
        assert_eq!(prompt, "also\ndo this\nand this");

        // Step 5: Backend dispatches with the batch prompt (3 messages)
        let _tx2 = make_streaming(&mut session);

        // New tokens arrive — should create a new assistant after ALL
        // dispatched messages (since they were all sent in the batch)
        session.append_token("OK, doing all three.");

        // Verify chat order: response 2 should come after all 3
        // batch-dispatched user messages
        let types: Vec<&str> = session
            .chat
            .iter()
            .map(|m| match m {
                Message::User(_) => "User",
                Message::Assistant(_) => "Assistant",
                _ => "?",
            })
            .collect();
        assert_eq!(
            types,
            // Turn 1: User → Assistant
            // Turn 2: User, User, User (batch) → Assistant
            vec!["User", "Assistant", "User", "User", "User", "Assistant"],
        );
        // Verify the second assistant has the right text
        assert_eq!(
            session.last_assistant_text().unwrap(),
            "OK, doing all three."
        );
    }

    /// When all queued messages are batch-dispatched, no redispatch
    /// should be needed after the second stream completes (assuming
    /// no new messages arrive).
    #[test]
    fn no_double_redispatch_after_batch() {
        let mut session = test_session();

        // Turn 1: single dispatch
        session.chat.push(Message::User("first".into()));
        let tx = make_streaming(&mut session);
        session.append_token("response 1");
        session.chat.push(Message::User("queued A".into()));
        session.chat.push(Message::User("queued B".into()));
        session.finalize_last_assistant();
        drop(tx);
        session.incoming_tokens = None;
        assert!(session.needs_redispatch_after_stream_end());

        // Turn 2: batch redispatch handles both queued messages
        let tx2 = make_streaming(&mut session);
        session.append_token("response 2");
        session.finalize_last_assistant();
        drop(tx2);
        session.incoming_tokens = None;

        // No more pending user messages after the assistant response
        assert!(
            !session.needs_redispatch_after_stream_end(),
            "should not need another redispatch when no new messages arrived"
        );
    }

    /// When a stream ends with an error (no tokens produced), the
    /// Error message should prevent infinite redispatch.
    #[test]
    fn error_prevents_redispatch_loop() {
        let mut session = test_session();

        session.chat.push(Message::User("hello".into()));
        let tx = make_streaming(&mut session);

        // Error arrives (no tokens were sent)
        session
            .chat
            .push(Message::Error("context window exceeded".into()));

        // Stream ends
        drop(tx);
        session.incoming_tokens = None;

        assert!(
            !session.needs_redispatch_after_stream_end(),
            "error should prevent redispatch"
        );
    }

    /// Reproduction: a message queued *during* a tool-using turn must still be
    /// redispatched after the turn ends. Any mid-turn message that lands at the
    /// end of `chat` (a second tool's running row, a todo update, an error)
    /// buries the queued user message so it is no longer `chat.last()`, and the
    /// redispatch check (which looks at the last message) silently drops it.
    ///
    /// This is the concrete failure behind "queued sending doesn't work": a
    /// plain-text turn works, but the common agentic case — queueing behind a
    /// turn that keeps using tools — loses the queued message entirely.
    #[test]
    fn queued_message_survives_tool_activity_after_queue() {
        let mut session = test_session();

        // Turn 1 dispatched.
        session.chat.push(Message::User("do the thing".into()));
        let _tx = make_streaming(&mut session);

        // Assistant text, then a tool starts running.
        session.append_token("On it. ");
        session.push_running_tool(running_tool("t1", "Read", "hostname"));

        // User queues a follow-up while the first tool is in flight.
        session
            .chat
            .push(Message::User("also check the tests".into()));

        // First tool completes — resolved in place (fine).
        session.place_tool_result(executed_tool("t1", "Read"));

        // Claude keeps working: a SECOND tool. `push_running_tool` appends to the
        // end of chat, landing *after* the queued user message and burying it.
        session.push_running_tool(running_tool("t2", "Bash", "cargo test"));
        session.place_tool_result(executed_tool("t2", "Bash"));
        session.append_token("Done.");

        // Turn ends.
        session.finalize_last_assistant();
        session.finalize_running_tools();

        // The queued message must still be redispatched and its text recoverable.
        assert!(
            session.needs_redispatch_after_stream_end(),
            "queued message must trigger redispatch after a tool-using turn; \
             chat tail = {:?}",
            session.chat.last().map(std::mem::discriminant)
        );
        let prompt = crate::backend::shared::get_pending_user_messages(&session.chat);
        assert!(
            prompt.contains("also check the tests"),
            "queued prompt was lost; got {prompt:?}"
        );
    }

    /// A permission reply row is the turn's content, not a queued message: the
    /// model's next text lands below it, a message queued after it is still
    /// the only thing redispatched, and a turn that ends on it redispatches
    /// nothing (its text already reached the model with the response).
    #[test]
    fn permission_reply_row_is_turn_content_not_queued() {
        use crate::messages::{PermissionRequest, UserMessage};

        let mut session = test_session();
        session.chat.push(Message::User("which way?".into()));
        let _tx = make_streaming(&mut session);
        session.insert_turn_content(Message::PermissionRequest(PermissionRequest::pending(
            Uuid::new_v4(),
            "AskUserQuestion".to_string(),
            serde_json::json!({}),
        )));
        session.insert_turn_content(Message::User(UserMessage::permission_reply(
            "Approach: Fold",
        )));
        // The request reaching the host is the backend responding: the turn is
        // `Streaming`, where any trailing user turn is redispatched. (Still
        // `AwaitingResponse { count: 1 }`, the check would pass either way.)
        session.dispatch_state.backend_responded();
        assert!(
            !session.needs_redispatch_after_stream_end(),
            "a turn ending on a reply row must not redispatch it"
        );

        session.append_token("going with the fold");
        assert!(
            matches!(session.chat.last(), Some(Message::Assistant(_))),
            "the model's text lands below the reply row"
        );

        session.chat.push(Message::User("and then?".into()));
        session.finalize_last_assistant();
        assert!(session.needs_redispatch_after_stream_end());
        assert_eq!(
            crate::backend::shared::get_pending_user_messages(&session.chat),
            "and then?"
        );
    }

    /// A message queued mid-turn followed by a `TodoUpdate` (pushed to the end
    /// of chat in `process_events`) must likewise survive to redispatch.
    #[test]
    fn queued_message_survives_todo_update_after_queue() {
        let mut session = test_session();

        session.chat.push(Message::User("start".into()));
        let _tx = make_streaming(&mut session);
        session.append_token("working");

        // Queue a follow-up, then a todo update lands. `process_events` routes
        // TodoUpdate through `insert_turn_content` so it must not bury the queue.
        session.chat.push(Message::User("one more thing".into()));
        session.insert_turn_content(Message::TodoUpdate(serde_json::json!({"todos": []})));

        session.finalize_last_assistant();

        assert!(
            session.needs_redispatch_after_stream_end(),
            "queued message must survive a trailing TodoUpdate"
        );
    }

    /// When the backend returns immediately with no content (e.g. a
    /// skill command it can't handle), the dispatched user message is
    /// still the last in chat. Without the trailing-count guard this
    /// would trigger an infinite redispatch loop.
    #[test]
    fn empty_response_prevents_redispatch_loop() {
        let mut session = test_session();

        session
            .chat
            .push(Message::User("/refactor something".into()));
        let tx = make_streaming(&mut session);

        // Backend returns immediately — no tokens, no tools, nothing
        session.finalize_last_assistant();
        drop(tx);
        session.incoming_tokens = None;

        assert!(
            !session.needs_redispatch_after_stream_end(),
            "should not redispatch already-dispatched messages with empty response"
        );
    }

    /// Verify chat ordering when queued messages arrive before any
    /// tokens, and after tokens, across a full batch lifecycle.
    #[test]
    fn chat_ordering_with_mixed_timing() {
        let mut session = test_session();

        // Turn 1 complete
        session.chat.push(Message::User("hello".into()));
        session.append_token("hi there");
        session.finalize_last_assistant();

        // User sends new message (single dispatch)
        session.chat.push(Message::User("question".into()));
        let tx = make_streaming(&mut session);

        // Queued BEFORE first token
        session.chat.push(Message::User("early queue".into()));

        // First token arrives
        session.append_token("answer ");

        // Queued AFTER first token
        session.chat.push(Message::User("late queue".into()));

        // More tokens
        session.append_token("here");

        // Verify: assistant response should be between dispatched
        // user and the queued messages
        let types: Vec<String> = session
            .chat
            .iter()
            .map(|m| match m {
                Message::User(s) => format!("U:{}", s.text),
                Message::Assistant(a) => format!("A:{}", a.text()),
                _ => "?".into(),
            })
            .collect();

        // The key constraint: "answer here" must appear after
        // "question" and before the queued messages
        let answer_pos = types.iter().position(|t| t == "A:answer here").unwrap();
        let question_pos = types.iter().position(|t| t == "U:question").unwrap();
        let early_pos = types.iter().position(|t| t == "U:early queue").unwrap();
        let late_pos = types.iter().position(|t| t == "U:late queue").unwrap();

        // Both queued messages, not just one: "late queue" trails the answer
        // for any insert position, so an `||` here passes even when the
        // assistant is appended at the very end.
        assert!(
            question_pos < answer_pos && answer_pos < early_pos && early_pos < late_pos,
            "expected question < answer < early queue < late queue, got {types:?}"
        );

        // Finalize and check redispatch
        session.finalize_last_assistant();
        drop(tx);
        session.incoming_tokens = None;
        assert!(session.needs_redispatch_after_stream_end());
    }

    /// The user messages the UI would tag "queued", by text.
    ///
    /// Calls the production `queued_from` and applies the same predicate
    /// `render_chat` does (`i >= queued_from`, for `Message::User` only), so
    /// these cases fail when the production path changes.
    fn queued_texts(
        session: &ChatSession,
        is_working: bool,
        dispatch_state: DispatchState,
    ) -> Vec<&str> {
        let Some(qi) = queued_from(
            &session.chat,
            is_working,
            dispatch_state,
            session.turn_has_content(),
        ) else {
            return vec![];
        };
        session.chat[qi..]
            .iter()
            .filter_map(|m| match m {
                Message::User(s) => Some(s.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn queued_indicator_before_first_token() {
        // Chat: [...finalized Asst], User("dispatched"), User("queued")
        // No streaming assistant yet → dispatched is being processed,
        // only "queued" should show the indicator.
        let mut session = test_session();
        session.chat.push(Message::User("prev".into()));
        session
            .chat
            .push(Message::Assistant(AssistantMessage::from_text(
                "prev reply".into(),
            )));
        session.chat.push(Message::User("dispatched".into()));
        session.chat.push(Message::User("queued 1".into()));
        session.chat.push(Message::User("queued 2".into()));

        // Single dispatch
        let queued = queued_texts(&session, true, DispatchState::AwaitingResponse { count: 1 });
        assert_eq!(
            queued,
            vec!["queued 1", "queued 2"],
            "dispatched message should not be marked as queued"
        );
    }

    #[test]
    fn queued_indicator_during_streaming() {
        // Chat: User("dispatched"), Assistant(streaming), User("queued")
        // Streaming assistant separates dispatched from queued.
        let mut session = test_session();
        session.chat.push(Message::User("dispatched".into()));
        session.append_token("streaming...");
        session.chat.push(Message::User("queued 1".into()));
        session.chat.push(Message::User("queued 2".into()));

        // Dispatch state doesn't matter here — streaming assistant
        // branch doesn't use the dispatched count
        let queued = queued_texts(&session, true, DispatchState::AwaitingResponse { count: 1 });
        assert_eq!(
            queued,
            vec!["queued 1", "queued 2"],
            "all user messages after streaming assistant should be queued"
        );
    }

    #[test]
    fn queued_indicator_not_working() {
        // When not working, nothing should be marked as queued
        let mut session = test_session();
        session.chat.push(Message::User("msg 1".into()));
        session.chat.push(Message::User("msg 2".into()));

        let queued = queued_texts(&session, false, DispatchState::Idle);
        assert!(
            queued.is_empty(),
            "nothing should be queued when not working"
        );
    }

    #[test]
    fn queued_indicator_no_queued_messages() {
        // Working but only one user message → nothing queued
        let mut session = test_session();
        session
            .chat
            .push(Message::Assistant(AssistantMessage::from_text(
                "prev".into(),
            )));
        session.chat.push(Message::User("only one".into()));

        let queued = queued_texts(&session, true, DispatchState::AwaitingResponse { count: 1 });
        assert!(
            queued.is_empty(),
            "single dispatched message should not be queued"
        );
    }

    #[test]
    fn queued_indicator_after_tool_call_with_streaming() {
        // Chat: User, Asst, ToolCalls, ToolResponse, Asst(streaming), User(queued)
        let mut session = test_session();
        session.chat.push(Message::User("do something".into()));
        session.append_token("Let me check.");

        let tool =
            crate::tools::ToolCall::invalid("c1".into(), Some("Read".into()), None, "test".into());
        session.chat.push(Message::ToolCalls(vec![tool]));
        session
            .chat
            .push(Message::ToolResponse(crate::tools::ToolResponse::error(
                "c1".into(),
                "result".into(),
            )));

        // Post-tool tokens create new streaming assistant
        session.append_token("Found it.");
        session.chat.push(Message::User("queued".into()));

        let queued = queued_texts(&session, true, DispatchState::AwaitingResponse { count: 1 });
        assert_eq!(queued, vec!["queued"]);
    }

    /// The queued indicator must still mark a message queued when the last
    /// non-user message is a tool row (not a streaming assistant). This is the
    /// same tool-burial scenario as `queued_message_survives_tool_activity_after_queue`,
    /// viewed from the UI: the badge marks exactly what will be redispatched.
    #[test]
    fn queued_indicator_after_tool_row() {
        let mut session = test_session();
        session.chat.push(Message::User("do the thing".into()));
        let _tx = make_streaming(&mut session);
        session.append_token("On it. ");
        session.push_running_tool(running_tool("t1", "Read", "hostname"));
        session.chat.push(Message::User("queued".into()));

        let queued = queued_texts(&session, true, DispatchState::AwaitingResponse { count: 1 });
        assert_eq!(
            queued,
            vec!["queued"],
            "a message queued behind a tool row must still be marked queued"
        );
    }

    /// Batch dispatch: when 3 messages were dispatched together,
    /// none should show "queued" before the first token arrives.
    #[test]
    fn queued_indicator_batch_dispatch_no_queued() {
        let mut session = test_session();
        session
            .chat
            .push(Message::Assistant(AssistantMessage::from_text(
                "prev reply".into(),
            )));
        session.chat.push(Message::User("a".into()));
        session.chat.push(Message::User("b".into()));
        session.chat.push(Message::User("c".into()));

        // All 3 were batch-dispatched
        let queued = queued_texts(&session, true, DispatchState::AwaitingResponse { count: 3 });
        assert!(
            queued.is_empty(),
            "all 3 messages were dispatched — none should show queued"
        );
    }

    /// Batch dispatch with new message queued after: 3 dispatched,
    /// then 1 more arrives. Only the new one should be "queued".
    #[test]
    fn queued_indicator_batch_with_new_queued() {
        let mut session = test_session();
        session
            .chat
            .push(Message::Assistant(AssistantMessage::from_text(
                "prev reply".into(),
            )));
        session.chat.push(Message::User("a".into()));
        session.chat.push(Message::User("b".into()));
        session.chat.push(Message::User("c".into()));
        session.chat.push(Message::User("new queued".into()));

        // 3 were dispatched, 1 new arrival
        let queued = queued_texts(&session, true, DispatchState::AwaitingResponse { count: 3 });
        assert_eq!(
            queued,
            vec!["new queued"],
            "only the message after the batch should be queued"
        );
    }

    /// A working session whose dispatch state is `Idle` — nothing ever recorded
    /// a count — must still treat the last trailing user message as dispatched.
    /// That is what the `.max(1)` clamp is for; without it the message actually
    /// being worked on renders as "queued".
    #[test]
    fn queued_indicator_working_without_dispatch_count() {
        let mut session = test_session();
        session
            .chat
            .push(Message::Assistant(AssistantMessage::from_text(
                "prev reply".into(),
            )));
        session.chat.push(Message::User("dispatched".into()));

        assert!(
            queued_texts(&session, true, DispatchState::Idle).is_empty(),
            "the trailing user message is being worked on, not queued"
        );

        session.chat.push(Message::User("queued".into()));
        assert_eq!(
            queued_texts(&session, true, DispatchState::Idle),
            vec!["queued"],
            "only the message after the dispatched one should be queued"
        );
    }

    /// A remote observer records no dispatch, so it assumes the trailing
    /// user run begins with the message being worked on. A reply row answers a
    /// request mid-turn, so a message after it was sent while that turn ran
    /// and is queued — as it was before reply rows stopped counting as user
    /// turns.
    #[test]
    fn queued_indicator_remote_after_permission_reply() {
        use crate::messages::{PermissionRequest, UserMessage};

        let mut session = test_session();
        session.chat.push(Message::User("which way?".into()));
        session
            .chat
            .push(Message::Assistant(AssistantMessage::from_text(
                "let me ask".into(),
            )));
        session
            .chat
            .push(Message::PermissionRequest(PermissionRequest::pending(
                Uuid::new_v4(),
                "AskUserQuestion".to_string(),
                serde_json::json!({}),
            )));
        session
            .chat
            .push(Message::User(UserMessage::permission_reply(
                "Approach: Fold",
            )));

        assert!(
            queued_texts(&session, true, DispatchState::Idle).is_empty(),
            "the reply row is the turn's content, never queued"
        );

        session.chat.push(Message::User("also, hurry".into()));
        assert_eq!(
            queued_texts(&session, true, DispatchState::Idle),
            vec!["also, hurry"],
            "a message after the reply waits for the turn it was sent during"
        );
    }

    /// A turn that ends on a permission reply row ended with the agent's
    /// output, not on a message waiting for one: the reply is skipped like
    /// the request it answers, and the status is `Done`.
    #[test]
    fn status_done_when_turn_ends_on_permission_reply() {
        use crate::messages::{PermissionRequest, PermissionResponseType, UserMessage};

        let mut session = test_session();
        session.chat.push(Message::User("which way?".into()));
        session
            .chat
            .push(Message::Assistant(AssistantMessage::from_text(
                "let me ask".into(),
            )));
        let mut request = PermissionRequest::pending(
            Uuid::new_v4(),
            "AskUserQuestion".to_string(),
            serde_json::json!({}),
        );
        request.response = Some(PermissionResponseType::Allowed);
        session.chat.push(Message::PermissionRequest(request));
        session
            .chat
            .push(Message::User(UserMessage::permission_reply(
                "Approach: Fold",
            )));

        assert_eq!(session.derive_status(), AgentStatus::Done);
    }

    #[test]
    fn test_friendly_model_name_known_models() {
        for model in BackendType::Claude.available_models() {
            if let Some(id) = model.to_model_id() {
                let friendly = friendly_model_name(id);
                assert_ne!(
                    friendly, id,
                    "Claude model {id:?} should have a friendly display name"
                );
            }
        }
    }

    // ---- remote session tests ----

    fn test_remote_session() -> ChatSession {
        let mut session = ChatSession::new(
            99,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Claude,
        );
        session.source = SessionSource::Remote;
        session
    }

    #[test]
    fn remote_session_source() {
        let session = test_remote_session();
        assert!(session.is_remote());
    }

    #[test]
    fn local_session_is_not_remote() {
        let session = test_session();
        assert!(!session.is_remote());
    }

    #[test]
    fn remote_hostnames_only_returns_unique_sorted_remote_hosts() {
        let mut mgr = SessionManager::new();

        let local_id =
            create_grouped_session(&mut mgr, "local-host", "/work/a", "Local", AiMode::Agentic);
        let remote_b =
            create_grouped_session(&mut mgr, "beta-host", "/srv/b", "Remote B", AiMode::Agentic);
        let remote_a = create_grouped_session(
            &mut mgr,
            "alpha-host",
            "/srv/a",
            "Remote A",
            AiMode::Agentic,
        );
        let remote_dup = create_grouped_session(
            &mut mgr,
            "beta-host",
            "/srv/other",
            "Remote B 2",
            AiMode::Agentic,
        );

        mgr.get_mut(local_id).expect("local session").source = SessionSource::Local;
        mgr.get_mut(remote_a).expect("remote session").source = SessionSource::Remote;
        mgr.get_mut(remote_b).expect("remote session").source = SessionSource::Remote;
        mgr.get_mut(remote_dup).expect("remote session").source = SessionSource::Remote;

        assert_eq!(
            mgr.remote_hostnames(),
            vec!["alpha-host".to_string(), "beta-host".to_string()]
        );
    }

    #[test]
    fn remote_dispatch_idle_with_user_message() {
        let mut session = test_remote_session();
        session.chat.push(Message::User("hello".into()));
        assert!(session.should_dispatch_remote_message());
    }

    #[test]
    fn remote_no_dispatch_without_user_message() {
        let session = test_remote_session();
        assert!(!session.should_dispatch_remote_message());
    }

    #[test]
    fn remote_no_dispatch_while_streaming() {
        let mut session = test_remote_session();
        session.chat.push(Message::User("hello".into()));
        let _tx = make_streaming(&mut session);
        session.chat.push(Message::User("another".into()));
        assert!(!session.should_dispatch_remote_message());
    }

    // ---- subagent lifecycle tests ----

    fn make_subagent(task_id: &str, desc: &str) -> crate::messages::SubagentInfo {
        crate::messages::SubagentInfo {
            max_output_size: 1000,
            ..crate::messages::SubagentInfo::running(task_id, desc, "Explore")
        }
    }

    #[test]
    fn subagent_output_updates() {
        let mut session = test_session();
        let subagent = make_subagent("task-1", "exploring");
        let task_id = subagent.task_id.clone();
        let idx = session.chat.len();
        session.chat.push(Message::Subagent(subagent));
        session.turn_rows.reindex(&session.chat);

        session.update_subagent_output(&task_id, "first ");
        session.update_subagent_output(&task_id, "second");

        if let Some(Message::Subagent(s)) = session.chat.get(idx) {
            assert_eq!(s.output, "first second");
            assert_eq!(s.status, crate::messages::SubagentStatus::Running);
        } else {
            panic!("expected Subagent message at index {}", idx);
        }
    }

    #[test]
    fn subagent_completion() {
        let mut session = test_session();
        let subagent = make_subagent("task-1", "exploring");
        let task_id = subagent.task_id.clone();
        let idx = session.chat.len();
        session.chat.push(Message::Subagent(subagent));
        session.turn_rows.reindex(&session.chat);

        session.update_subagent_output(&task_id, "partial output");
        session.complete_subagent(&task_id, "final result");

        if let Some(Message::Subagent(s)) = session.chat.get(idx) {
            assert_eq!(s.status, crate::messages::SubagentStatus::Completed);
            assert_eq!(s.output, "final result");
        } else {
            panic!("expected Subagent message at index {}", idx);
        }
    }

    #[test]
    fn running_background_subagent_keeps_session_working() {
        let mut session = test_session();
        // A finished foreground turn that launched a background subagent: the
        // task handle is cleared, but the subagent is still running.
        session
            .chat
            .push(Message::User("do background work".into()));
        let mut subagent = make_subagent("toolu_root", "background task");
        subagent.background = true;
        session.chat.push(Message::Subagent(subagent));
        session.turn_rows.reindex(&session.chat);
        session.task_handle = None;

        session.update_status();
        assert_eq!(
            session.status(),
            AgentStatus::Working,
            "a running background subagent should keep the session Working"
        );

        // Once it completes, the session is no longer Working on its account.
        session.complete_subagent("toolu_root", "done");
        session.update_status();
        assert_ne!(session.status(), AgentStatus::Working);
    }

    #[test]
    fn foreground_subagent_does_not_keep_session_working() {
        let mut session = test_session();
        session.chat.push(Message::User("explore".into()));
        // A foreground subagent (background: false) must not by itself hold the
        // session in Working after the turn ends.
        let subagent = make_subagent("toolu_fg", "foreground task");
        session.chat.push(Message::Subagent(subagent));
        session.turn_rows.reindex(&session.chat);
        session.task_handle = None;

        session.update_status();
        assert_ne!(session.status(), AgentStatus::Working);
    }

    #[test]
    fn subagent_failure() {
        let mut session = test_session();
        let subagent = make_subagent("task-1", "exploring");
        let task_id = subagent.task_id.clone();
        let idx = session.chat.len();
        session.chat.push(Message::Subagent(subagent));
        session.turn_rows.reindex(&session.chat);

        session.fail_subagent(&task_id, "it crashed");

        if let Some(Message::Subagent(s)) = session.chat.get(idx) {
            assert_eq!(s.status, crate::messages::SubagentStatus::Failed);
            assert_eq!(s.output, "it crashed");
        } else {
            panic!("expected Subagent message at index {}", idx);
        }
    }

    #[test]
    fn subagent_output_truncation() {
        let mut session = test_session();
        let mut subagent = make_subagent("task-1", "exploring");
        subagent.max_output_size = 20;
        let task_id = subagent.task_id.clone();
        let idx = session.chat.len();
        session.chat.push(Message::Subagent(subagent));
        session.turn_rows.reindex(&session.chat);

        // Push output that exceeds max_output_size
        session
            .update_subagent_output(&task_id, "a long output that is way too big for the buffer");

        if let Some(Message::Subagent(s)) = session.chat.get(idx) {
            assert!(
                s.output.len() <= 20,
                "output should be truncated to max_output_size, got len {}",
                s.output.len()
            );
        } else {
            panic!("expected Subagent message");
        }
    }

    /// Truncation must not panic on multi-byte UTF-8 characters.
    /// Before the fix, slicing at arbitrary byte offsets would panic
    /// with "byte index X is not a char boundary".
    #[test]
    fn subagent_output_truncation_utf8_emoji() {
        let mut session = test_session();
        let mut subagent = make_subagent("task-emoji", "exploring");
        subagent.max_output_size = 7;
        let task_id = subagent.task_id.clone();
        let idx = session.chat.len();
        session.chat.push(Message::Subagent(subagent));
        session.turn_rows.reindex(&session.chat);

        // "OK🌍" = 6 bytes (O=1, K=1, 🌍=4)
        session.update_subagent_output(&task_id, "OK🌍");
        // "More🎉test" = 11 bytes
        // Total: 17 bytes, max: 7, keep_from: 10
        // Byte 10 is mid-emoji — must not panic
        session.update_subagent_output(&task_id, "More🎉test");

        if let Some(Message::Subagent(s)) = session.chat.get(idx) {
            // 18 bytes total, max 7, so the cut is at byte 11 — inside the
            // 🎉 (bytes 10..13). Walking forward to the next boundary drops the
            // partial char and keeps the tail from byte 14.
            assert_eq!(s.output, "test");
        } else {
            panic!("expected Subagent message");
        }
    }

    #[test]
    fn test_friendly_model_name_unknown() {
        for model in BackendType::OpenAI.available_models() {
            if let Some(id) = model.to_model_id() {
                assert_eq!(
                    friendly_model_name(id),
                    id,
                    "OpenAI model should pass through as-is"
                );
            }
        }
        assert_eq!(
            friendly_model_name("some-unknown-model"),
            "some-unknown-model"
        );
    }

    #[test]
    fn subagent_output_truncation_utf8_cjk() {
        let mut session = test_session();
        let mut subagent = make_subagent("task-cjk", "exploring");
        subagent.max_output_size = 8;
        let task_id = subagent.task_id.clone();
        let idx = session.chat.len();
        session.chat.push(Message::Subagent(subagent));
        session.turn_rows.reindex(&session.chat);

        // "你好" = 6 bytes (3 per CJK char)
        session.update_subagent_output(&task_id, "你好");
        // "世界" = 6 bytes
        // Total: 12 bytes, max: 8, keep_from: 4 — mid-char boundary
        session.update_subagent_output(&task_id, "世界");

        if let Some(Message::Subagent(s)) = session.chat.get(idx) {
            assert!(s.output.len() <= 8, "got len {}", s.output.len());
        } else {
            panic!("expected Subagent message");
        }
    }

    #[test]
    fn fold_tool_result_into_subagent() {
        let mut session = test_session();
        let subagent = make_subagent("task-1", "exploring");
        let idx = session.chat.len();
        session.chat.push(Message::Subagent(subagent));
        session.turn_rows.reindex(&session.chat);

        let result = crate::messages::ExecutedTool {
            parent_task_id: Some("task-1".to_string()),
            ..crate::messages::ExecutedTool::new("Read", "42 lines")
        };

        // Should be folded (returns None)
        let folded = session.fold_tool_result(result);
        assert!(
            folded.is_none(),
            "result with matching parent should be folded"
        );

        // Verify it was added to the subagent's tool_results
        if let Some(Message::Subagent(s)) = session.chat.get(idx) {
            assert_eq!(s.tool_results.len(), 1);
            assert_eq!(s.tool_results[0].tool_name, "Read");
        } else {
            panic!("expected Subagent message");
        }
    }

    #[test]
    fn fold_tool_result_no_parent() {
        let mut session = test_session();
        let result = crate::messages::ExecutedTool::new("Bash", "exit 0");

        // Should NOT be folded (returns Some)
        let not_folded = session.fold_tool_result(result);
        assert!(
            not_folded.is_some(),
            "result without parent should not be folded"
        );
    }

    // ---- in-flight running tool rows ----

    fn running_tool(id: &str, name: &str, summary: &str) -> crate::messages::RunningTool {
        crate::messages::RunningTool::new(id, name, summary)
    }

    fn executed_tool(id: &str, name: &str) -> crate::messages::ExecutedTool {
        crate::messages::ExecutedTool {
            tool_use_id: Some(id.to_string()),
            ..crate::messages::ExecutedTool::new(name, format!("{name} done"))
        }
    }

    #[test]
    fn running_tool_is_resolved_in_place_by_its_result() {
        let mut session = test_session();
        session.push_running_tool(running_tool("t1", "Read", "hostname"));

        let idx = 0;
        assert!(matches!(
            session.chat.get(idx),
            Some(Message::ToolRunning(_))
        ));
        assert_eq!(session.turn_rows.running_tool("t1"), Some(idx));

        session.place_tool_result(executed_tool("t1", "Read"));

        // Upgraded in place: same length, same slot, now a completed response,
        // and the index map is cleared.
        assert_eq!(session.chat.len(), 1, "no new row is appended");
        assert!(matches!(
            session.chat.get(idx),
            Some(Message::ToolResponse(_))
        ));
        assert!(!session.turn_rows.has_running_tools());
    }

    #[test]
    fn tool_result_without_a_running_row_is_appended() {
        let mut session = test_session();
        session.place_tool_result(executed_tool("x", "Bash"));
        assert_eq!(session.chat.len(), 1);
        assert!(matches!(
            session.chat.get(0),
            Some(Message::ToolResponse(_))
        ));
    }

    #[test]
    fn finalize_running_tools_stops_a_dangling_spinner() {
        let mut session = test_session();
        session.push_running_tool(running_tool("t1", "Bash", "sleep 5"));
        assert!(matches!(session.chat.get(0), Some(Message::ToolRunning(_))));

        // An interrupted turn ends with no result for the tool; finalize turns
        // the spinner into a static completed row.
        session.finalize_running_tools();
        assert!(matches!(
            session.chat.get(0),
            Some(Message::ToolResponse(_))
        ));
        assert!(!session.turn_rows.has_running_tools());
    }

    // ---- edge case: silent failures ----

    #[test]
    fn subagent_output_nonexistent_task_no_panic() {
        let mut session = test_session();
        // Should silently do nothing — no matching task_id in indices
        session.update_subagent_output("nonexistent-id", "output");
        assert!(session.chat.is_empty());
    }

    #[test]
    fn complete_subagent_nonexistent_task_no_panic() {
        let mut session = test_session();
        session.complete_subagent("nonexistent-id", "result");
        assert!(session.chat.is_empty());
    }

    #[test]
    fn fold_tool_result_nonexistent_parent_returns_result() {
        let mut session = test_session();
        let result = crate::messages::ExecutedTool {
            parent_task_id: Some("nonexistent-task".to_string()),
            ..crate::messages::ExecutedTool::new("Read", "42 lines")
        };
        // Parent doesn't exist — should return the result unfolded
        let not_folded = session.fold_tool_result(result);
        assert!(
            not_folded.is_some(),
            "result with nonexistent parent should not be folded"
        );
    }

    #[test]
    fn session_manager_touch_nonexistent_no_panic() {
        let mut mgr = SessionManager::new();
        let id = mgr.new_session(PathBuf::from("/tmp"), AiMode::Chat, BackendType::OpenAI);
        // Touch a non-existent ID — should be a silent no-op
        mgr.touch(999);
        // Assert on the raw order, not on `sessions_ordered()`: that projection
        // is `order.iter().filter_map(|id| sessions.get(id))`, so a bogus id
        // pushed into `order` is filtered straight back out and the corruption
        // this guards against is invisible through it.
        assert_eq!(mgr.session_ids(), vec![id]);
    }

    #[test]
    fn session_manager_delete_active_clears_active() {
        let mut mgr = SessionManager::new();
        let id = mgr.new_session(PathBuf::from("/tmp"), AiMode::Chat, BackendType::OpenAI);
        // id should be active after creation
        assert_eq!(mgr.active_id(), Some(id));
        mgr.delete_session(id);
        // After deleting the only (active) session, both active and get should be gone
        assert!(mgr.active_id().is_none());
        assert!(mgr.get(id).is_none());
        assert!(mgr.is_empty());
    }

    // ---- session manager tests ----

    #[test]
    fn session_manager_create_and_get() {
        let mut mgr = SessionManager::new();
        let id = mgr.new_session(PathBuf::from("/tmp"), AiMode::Agentic, BackendType::Claude);
        let session = mgr.get(id).expect("session should exist after creation");
        assert_eq!(session.id, id);
        assert_eq!(session.ai_mode, AiMode::Agentic);
        assert!(mgr.get_mut(id).is_some());
        assert_eq!(mgr.active_id(), Some(id));
    }

    #[test]
    fn session_manager_delete() {
        let mut mgr = SessionManager::new();
        let id1 = mgr.new_session(PathBuf::from("/tmp"), AiMode::Chat, BackendType::OpenAI);
        let id2 = mgr.new_session(PathBuf::from("/tmp"), AiMode::Chat, BackendType::OpenAI);
        assert_eq!(mgr.len(), 2);
        mgr.delete_session(id1);
        assert!(mgr.get(id1).is_none());
        assert!(mgr.get(id2).is_some());
        assert_eq!(mgr.len(), 1);
    }

    #[test]
    fn session_manager_ordering() {
        let mut mgr = SessionManager::new();
        let id1 = mgr.new_session(PathBuf::from("/tmp"), AiMode::Chat, BackendType::OpenAI);
        let _id2 = mgr.new_session(PathBuf::from("/tmp"), AiMode::Chat, BackendType::OpenAI);
        let id3 = mgr.new_session(PathBuf::from("/tmp"), AiMode::Chat, BackendType::OpenAI);

        // Most recent (first in order) should be last created
        let ordered = mgr.sessions_ordered();
        assert_eq!(ordered[0].id, id3);

        // Touch id1 to make it most recent
        mgr.touch(id1);
        let ordered = mgr.sessions_ordered();
        assert_eq!(ordered[0].id, id1);

        // Verify all three are still present
        assert_eq!(ordered.len(), 3);
    }

    #[test]
    fn chat_id_cache_refreshes_after_touch_without_manual_rebuild() {
        let mut mgr = SessionManager::new();
        let id1 = mgr.new_session(PathBuf::from("/tmp/one"), AiMode::Chat, BackendType::OpenAI);
        let id2 = mgr.new_session(PathBuf::from("/tmp/two"), AiMode::Chat, BackendType::OpenAI);

        assert_eq!(mgr.chat_ids(), &[id2, id1]);

        mgr.touch(id1);
        assert_eq!(mgr.chat_ids(), &[id1, id2]);
    }

    #[test]
    fn host_group_cache_refreshes_after_get_mut_hostname_change() {
        let mut mgr = SessionManager::new();
        let id = mgr.new_session(
            PathBuf::from("/tmp/work"),
            AiMode::Agentic,
            BackendType::Claude,
        );

        {
            let session = mgr.get_mut(id).expect("session should exist");
            session.details.hostname = "remote-a".to_string();
        }

        let groups = mgr.host_groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].hostname, "remote-a");
    }

    #[test]
    fn pending_placeholder_group_uses_requested_cwd() {
        let mut mgr = SessionManager::new();
        let requested_cwd = PathBuf::from("/srv/project");
        mgr.new_pending_placeholder(
            requested_cwd.clone(),
            "remote-a".to_string(),
            BackendType::Claude,
            "spawn-1".to_string(),
            None,
        );

        let groups = mgr.host_groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].hostname, "remote-a");
        // A placeholder has no persisted project, so its cwd forms its own
        // single-workspace project keyed by the cwd itself.
        assert_eq!(groups[0].project_groups.len(), 1);
        let cwd_groups = &groups[0].project_groups[0].cwd_groups;
        assert_eq!(cwd_groups.len(), 1);
        assert_eq!(cwd_groups[0].cwd, requested_cwd);
        assert_eq!(cwd_groups[0].display_cwd, "/srv/project");
    }

    #[test]
    fn rebuild_groups_groups_hosts_cwds_and_sessions_deterministically() {
        let mut mgr = SessionManager::new();

        let local_zulu =
            create_grouped_session(&mut mgr, "", "/work/alpha", "Zulu task", AiMode::Agentic);
        let local_alpha =
            create_grouped_session(&mut mgr, "", "/work/alpha", "Alpha task", AiMode::Agentic);
        let remote_beta = create_grouped_session(
            &mut mgr,
            "beta-host",
            "/srv/backend",
            "Beta host task",
            AiMode::Agentic,
        );
        let remote_zulu = create_grouped_session(
            &mut mgr,
            "zulu-host",
            "/srv/api",
            "Zulu host task",
            AiMode::Agentic,
        );
        let chat_id = create_grouped_session(&mut mgr, "", "/chat/ignored", "Chat", AiMode::Chat);

        mgr.rebuild_groups();

        let groups = mgr.host_groups();
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].hostname, "");
        assert_eq!(groups[1].hostname, "beta-host");
        assert_eq!(groups[2].hostname, "zulu-host");

        // Non-git cwds each become their own single-workspace project.
        let local_group = &groups[0];
        assert_eq!(local_group.project_groups.len(), 1);
        let local_cwds = &local_group.project_groups[0].cwd_groups;
        assert_eq!(local_cwds.len(), 1);
        assert_eq!(local_cwds[0].display_cwd, "/work/alpha");
        assert_eq!(local_cwds[0].session_ids, vec![local_alpha, local_zulu]);

        assert_eq!(
            groups[1].project_groups[0].cwd_groups[0].session_ids,
            vec![remote_beta]
        );
        assert_eq!(
            groups[2].project_groups[0].cwd_groups[0].session_ids,
            vec![remote_zulu]
        );

        assert_eq!(
            mgr.visual_order(&CollapseState::new()),
            vec![local_alpha, local_zulu, remote_beta, remote_zulu, chat_id]
        );
    }

    #[test]
    fn rebuild_groups_sorts_multiple_projects_within_a_host() {
        let mut mgr = SessionManager::new();

        let alpha_first = create_grouped_session(
            &mut mgr,
            "remote-a",
            "/srv/alpha",
            "Alpha first",
            AiMode::Agentic,
        );
        let zeta_only = create_grouped_session(
            &mut mgr,
            "remote-a",
            "/srv/zeta",
            "Zeta only",
            AiMode::Agentic,
        );
        let alpha_second = create_grouped_session(
            &mut mgr,
            "remote-a",
            "/srv/alpha",
            "Alpha second",
            AiMode::Agentic,
        );

        mgr.rebuild_groups();

        // Two distinct non-git cwds → two single-workspace projects, sorted by
        // slug (basename): "alpha" before "zeta".
        let groups = mgr.host_groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].hostname, "remote-a");
        let projects = &groups[0].project_groups;
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].slug, "alpha");
        assert_eq!(projects[0].cwd_groups[0].display_cwd, "/srv/alpha");
        assert_eq!(projects[1].slug, "zeta");
        assert_eq!(projects[1].cwd_groups[0].display_cwd, "/srv/zeta");
        assert_eq!(
            projects[0].cwd_groups[0].session_ids,
            vec![alpha_first, alpha_second]
        );
        assert_eq!(projects[1].cwd_groups[0].session_ids, vec![zeta_only]);
        assert_eq!(
            mgr.visual_order(&CollapseState::new()),
            vec![alpha_first, alpha_second, zeta_only]
        );
    }

    /// Sessions on two boards' cards and one with no card, spread over two
    /// hosts and cwds, for board grouping.
    struct BoardFixture {
        mgr: SessionManager,
        /// On `headway:alpha/…`: a later card, then an earlier one (remote).
        alpha: [SessionId; 2],
        /// On `headway:beta/…`, by issue url rather than title.
        beta: SessionId,
        no_card: SessionId,
        chat: SessionId,
    }

    fn board_fixture() -> BoardFixture {
        let mut mgr = SessionManager::new();
        let no_card = create_grouped_session(&mut mgr, "", "/work/a", "scratch", AiMode::Agentic);
        let alpha_late = create_grouped_session(
            &mut mgr,
            "",
            "/work/b",
            "headway:alpha/jade-knot-lark",
            AiMode::Agentic,
        );
        let beta = create_grouped_session(&mut mgr, "", "/work/a", "beta work", AiMode::Agentic);
        mgr.get_mut(beta).unwrap().details.issue_url =
            Some("headway:beta/crane-drift-oak".to_string());
        let alpha_early = create_grouped_session(
            &mut mgr,
            "remote-a",
            "/srv/a",
            "headway:alpha/able-bench-coil",
            AiMode::Agentic,
        );
        mgr.get_mut(alpha_early).unwrap().source = SessionSource::Remote;
        let chat = create_grouped_session(&mut mgr, "", "/chat", "Chat", AiMode::Chat);
        for card in [
            "headway:alpha/jade-knot-lark",
            "headway:beta/crane-drift-oak",
            "headway:alpha/able-bench-coil",
        ] {
            let board = card["headway:".len()..].split('/').next().unwrap();
            let label = if board == "alpha" { "Alpha" } else { "Beta" };
            mgr.card_titles
                .store(card, CardLookup::card(card).in_group(board, label), 0.0);
        }
        mgr.rebuild_groups();
        BoardFixture {
            mgr,
            alpha: [alpha_early, alpha_late],
            beta,
            no_card,
            chat,
        }
    }

    /// Group grouping lists the cards' groups by label, then the sessions
    /// with no card; a group's sessions sort by card, whatever host or cwd
    /// they run in, and only a remote one names where it runs.
    #[test]
    fn outline_groups_group_by_card_group_with_no_card_last() {
        let mut f = board_fixture();
        let groups = f.mgr.outline_groups();
        let keys: Vec<&str> = groups.iter().map(|g| g.key.as_str()).collect();
        assert_eq!(keys, ["alpha", "beta", ""]);
        let labels: Vec<&str> = groups.iter().map(|g| g.label.as_str()).collect();
        assert_eq!(labels, ["Alpha", "Beta", ""]);
        assert_eq!(groups[0].session_ids, f.alpha);
        assert_eq!(groups[1].session_ids, [f.beta]);
        assert_eq!(groups[2].session_ids, [f.no_card]);
        assert_eq!(groups[0].rows[0].elsewhere.as_deref(), Some("remote-a"));
        assert_eq!(groups[0].rows[1].elsewhere, None);
    }

    /// Ctrl+J / K walks the board groups' rows in board grouping, skipping a
    /// collapsed board, then the chats; folder grouping is untouched.
    #[test]
    fn visual_order_follows_board_grouping_and_board_collapse() {
        use crate::grouping::Grouping;
        let mut f = board_fixture();
        let mut collapse = CollapseState::new();
        let folder = f.mgr.visual_order(&collapse);

        collapse.set_grouping(Grouping::BOARD_EPIC);
        let [early, late] = f.alpha;
        assert_eq!(
            f.mgr.visual_order(&collapse),
            [early, late, f.beta, f.no_card, f.chat]
        );

        collapse.toggle_group("alpha");
        assert_eq!(f.mgr.visual_order(&collapse), [f.beta, f.no_card, f.chat]);
        collapse.toggle_group("");
        assert_eq!(f.mgr.visual_order(&collapse), [f.beta, f.chat]);

        collapse.set_grouping(Grouping::PROJECT_WORKSPACE);
        assert_eq!(f.mgr.visual_order(&collapse), folder);
    }

    /// A child session with no card of its own still nests under the session
    /// that spawned it, on that session's board, not under "No card".
    #[test]
    fn outline_groups_keep_a_child_under_its_parent() {
        use agentium_core::session_events::SessionRelation;
        use agentium_core::wordid::session_ref;
        let mut f = board_fixture();
        let [_, parent] = f.alpha;
        let child =
            create_grouped_session(&mut f.mgr, "", "/work/b", "which crate?", AiMode::Agentic);
        let parent_ref = session_ref(
            f.mgr
                .get(parent)
                .unwrap()
                .agentic
                .as_ref()
                .unwrap()
                .event_session_id(),
        );
        let s = f.mgr.get_mut(child).unwrap();
        s.details.parent_session = Some(parent_ref);
        s.details.relation = SessionRelation::Child;
        f.mgr.rebuild_groups();

        let groups = f.mgr.outline_groups();
        let alpha = &groups[0];
        let at = alpha.session_ids.iter().position(|&id| id == child);
        assert_eq!(at, Some(2), "the child follows its parent");
        assert_eq!(alpha.rows[2].place.depth, 1);
        assert_eq!(groups[2].session_ids, [f.no_card]);
    }

    /// The epic [`epic_fixture`]'s subissue cards are under.
    const ALPHA_EPIC: &str = "headway:alpha/epic-oval-tide";

    /// Record that `card` is a subissue of `parent` on board `alpha`, as a
    /// card lookup would.
    fn store_parent(mgr: &mut SessionManager, card: &str, parent: &str) {
        let lookup = crate::card_titles::CardLookup {
            outline: Some(notedeck::Outline {
                parent: Some(parent.to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        }
        .in_group("alpha", "Alpha");
        mgr.card_titles.store(card, lookup, 0.0);
    }

    /// Sessions on board `alpha`: two on subissues of [`ALPHA_EPIC`], one on
    /// the epic card itself, and one on a card with no parent.
    struct EpicFixture {
        mgr: SessionManager,
        /// On the epic card itself.
        setup: SessionId,
        /// On subissues of the epic, by card ref.
        subs: [SessionId; 2],
        /// On a card with no parent.
        loose: SessionId,
    }

    fn epic_fixture() -> EpicFixture {
        let mut mgr = SessionManager::new();
        let add = |mgr: &mut SessionManager, title: &str| {
            create_grouped_session(mgr, "", "/work/a", title, AiMode::Agentic)
        };
        let loose = add(&mut mgr, "headway:alpha/able-loose-card");
        let sub_b = add(&mut mgr, "headway:alpha/sub-bee-card");
        let setup = add(&mut mgr, ALPHA_EPIC);
        let sub_a = add(&mut mgr, "headway:alpha/sub-ant-card");
        mgr.card_titles.store(
            "headway:alpha/able-loose-card",
            CardLookup::card("Loose").in_group("alpha", "Alpha"),
            0.0,
        );
        store_parent(&mut mgr, "headway:alpha/sub-ant-card", ALPHA_EPIC);
        store_parent(&mut mgr, "headway:alpha/sub-bee-card", ALPHA_EPIC);
        let epic = crate::card_titles::CardLookup {
            title: Some("Alpha epic".to_owned()),
            outline: Some(notedeck::Outline {
                parts: Some(notedeck::Progress { done: 1, total: 3 }),
                ..Default::default()
            }),
            ..Default::default()
        }
        .in_group("alpha", "Alpha");
        mgr.card_titles.store(ALPHA_EPIC, epic, 0.0);
        mgr.rebuild_groups();
        EpicFixture {
            mgr,
            setup,
            subs: [sub_a, sub_b],
            loose,
        }
    }

    /// Inside a board, the sessions on an epic's subissues group under the
    /// epic, headed by its title and progress, with the session on the epic
    /// card itself first; a card with no parent follows the epics.
    #[test]
    fn outline_groups_group_a_groups_sessions_by_epic() {
        let mut f = epic_fixture();
        let groups = f.mgr.outline_groups();
        assert_eq!(groups.len(), 1);
        let alpha = &groups[0];
        assert_eq!(alpha.key, "alpha");
        assert_eq!(alpha.epics.len(), 1);
        let epic = &alpha.epics[0];
        assert_eq!(epic.epic, ALPHA_EPIC);
        assert_eq!(epic.label(), "Alpha epic");
        assert_eq!(epic.progress.as_deref(), Some("1/3"));
        let [sub_a, sub_b] = f.subs;
        assert_eq!(epic.session_ids, [f.setup, sub_a, sub_b]);
        assert_eq!(epic.rows.len(), 3);
        assert_eq!(alpha.session_ids, [f.loose]);
        let all: Vec<SessionId> = alpha.all_session_ids().collect();
        assert_eq!(all, [f.setup, sub_a, sub_b, f.loose]);
    }

    /// Ctrl+J / K walks an epic's rows before the board's loose ones, and
    /// skips a collapsed epic, which folds under its own board only.
    #[test]
    fn visual_order_follows_epics_and_skips_a_collapsed_one() {
        use crate::grouping::Grouping;
        let mut f = epic_fixture();
        let [sub_a, sub_b] = f.subs;
        let mut collapse = CollapseState::new();
        collapse.set_grouping(Grouping::BOARD_EPIC);
        assert_eq!(
            f.mgr.visual_order(&collapse),
            [f.setup, sub_a, sub_b, f.loose]
        );

        collapse.toggle_epic("beta", ALPHA_EPIC);
        assert_eq!(f.mgr.visual_order(&collapse).len(), 4, "another board's");
        collapse.toggle_epic("alpha", ALPHA_EPIC);
        assert_eq!(f.mgr.visual_order(&collapse), [f.loose]);
    }

    /// A successor chain on the epic's subissues lists under the epic as
    /// one run, not split across groups.
    #[test]
    fn a_chain_lists_under_its_epic_once() {
        use agentium_core::session_events::SessionRelation;
        use agentium_core::wordid::session_ref;
        let mut f = epic_fixture();
        let [first, _] = f.subs;
        let next = create_grouped_session(
            &mut f.mgr,
            "",
            "/work/a",
            "headway:alpha/sub-cod-card",
            AiMode::Agentic,
        );
        store_parent(&mut f.mgr, "headway:alpha/sub-cod-card", ALPHA_EPIC);
        let first_ref = session_ref(
            f.mgr
                .get(first)
                .unwrap()
                .agentic
                .as_ref()
                .unwrap()
                .event_session_id(),
        );
        let s = f.mgr.get_mut(next).unwrap();
        s.details.parent_session = Some(first_ref);
        s.details.relation = SessionRelation::Successor;
        f.mgr.rebuild_groups();

        let groups = f.mgr.outline_groups();
        let alpha = &groups[0];
        assert_eq!(alpha.epics.len(), 1, "the chain joins the epic's group");
        let epic = &alpha.epics[0];
        let chain = epic.chains.first().expect("the chain is a span");
        assert_eq!(epic.chains.len(), 1);
        assert_eq!(&epic.session_ids[chain.start..chain.end], [first, next]);
        let listed = alpha.all_session_ids().filter(|&id| id == next).count();
        assert_eq!(listed, 1, "each link is listed once");
        assert_eq!(alpha.session_ids, [f.loose]);
    }

    /// An epic renamed on its board heads its group with the new title once
    /// the lookup that saw it regroups the list.
    #[test]
    fn an_epic_title_change_regroups() {
        let mut f = epic_fixture();
        let renamed = crate::card_titles::CardLookup {
            title: Some("Alpha, renamed".to_owned()),
            ..Default::default()
        };
        assert!(f.mgr.card_titles.store(ALPHA_EPIC, renamed, 1.0));
        f.mgr.lineage_changed();
        let epic = &f.mgr.outline_groups()[0].epics[0];
        assert_eq!(epic.label(), "Alpha, renamed");
        assert_eq!(epic.progress, None);
    }

    /// A group renamed (a board's title edited) heads its sessions with the
    /// new label, and a card that moved to another group (another board)
    /// lists under that one, once the lookup that saw it regroups the list.
    #[test]
    fn a_group_relabel_or_move_regroups() {
        let mut f = board_fixture();
        let [early, late] = f.alpha;
        let card = "headway:alpha/able-bench-coil";
        for on_alpha in [card, "headway:alpha/jade-knot-lark"] {
            let relabelled = CardLookup::card(on_alpha).in_group("alpha", "Alpha, renamed");
            assert!(f.mgr.card_titles.store(on_alpha, relabelled, 1.0));
        }
        f.mgr.lineage_changed();
        assert_eq!(f.mgr.outline_groups()[0].label, "Alpha, renamed");

        let moved = CardLookup::card(card).in_group("beta", "Beta");
        assert!(f.mgr.card_titles.store(card, moved, 2.0));
        f.mgr.lineage_changed();
        let groups = f.mgr.outline_groups();
        assert_eq!(groups[0].key, "alpha");
        assert_eq!(groups[0].session_ids, [late]);
        assert_eq!(groups[1].key, "beta");
        assert!(groups[1].session_ids.contains(&early));
    }

    /// Groups list by label, not key: a board titled to sort first lists
    /// first whatever its slug.
    #[test]
    fn outline_groups_sort_by_label() {
        let mut f = board_fixture();
        for card in [
            "headway:beta/crane-drift-oak",
            "headway:alpha/jade-knot-lark",
            "headway:alpha/able-bench-coil",
        ] {
            let (key, label) = if card.contains("beta") {
                ("beta", "Aardvark")
            } else {
                ("alpha", "Zebra")
            };
            f.mgr
                .card_titles
                .store(card, CardLookup::card(card).in_group(key, label), 1.0);
        }
        f.mgr.lineage_changed();
        let keys: Vec<&str> = f
            .mgr
            .outline_groups()
            .iter()
            .map(|g| g.key.as_str())
            .collect();
        assert_eq!(keys, ["beta", "alpha", ""]);
    }

    #[test]
    fn visual_order_skips_collapsed_hosts_and_cwds_but_keeps_chats() {
        let mut mgr = SessionManager::new();

        // Two sessions in /work/a so the cwd is collapsible (single-session
        // cwds always stay visible regardless of collapse state).
        let _local_a1 =
            create_grouped_session(&mut mgr, "", "/work/a", "Local A1", AiMode::Agentic);
        let _local_a2 =
            create_grouped_session(&mut mgr, "", "/work/a", "Local A2", AiMode::Agentic);
        let local_b = create_grouped_session(&mut mgr, "", "/work/b", "Local B", AiMode::Agentic);
        let remote_a = create_grouped_session(
            &mut mgr,
            "remote-a",
            "/srv/keep",
            "Remote A",
            AiMode::Agentic,
        );
        let _remote_b = create_grouped_session(
            &mut mgr,
            "remote-b",
            "/srv/hide",
            "Remote B",
            AiMode::Agentic,
        );
        let chat_id = create_grouped_session(&mut mgr, "", "/chat/ignored", "Chat", AiMode::Chat);

        mgr.rebuild_groups();

        let mut collapse = CollapseState::new();
        collapse.toggle_cwd("", std::path::Path::new("/work/a"));
        collapse.toggle_host("remote-b");

        assert_eq!(
            mgr.visual_order(&collapse),
            vec![local_b, remote_a, chat_id]
        );
    }

    #[test]
    fn visual_order_keeps_single_session_cwd_visible_even_if_marked_collapsed() {
        let mut mgr = SessionManager::new();

        // Only one session in /work/solo — its cwd cannot be collapsed in the
        // UI (no folder header is rendered), so a stale `is_cwd_collapsed`
        // entry must not hide it from keyboard navigation.
        let solo = create_grouped_session(&mut mgr, "", "/work/solo", "Solo", AiMode::Agentic);

        mgr.rebuild_groups();

        let mut collapse = CollapseState::new();
        collapse.toggle_cwd("", std::path::Path::new("/work/solo"));

        assert_eq!(mgr.visual_order(&collapse), vec![solo]);
    }

    /// Set an explicit shared project on a session, simulating two worktrees of
    /// one repo (which resolve to the same `project_root` but different cwds).
    fn set_project(mgr: &mut SessionManager, id: SessionId, root: &str, slug: &str) {
        let session = mgr.get_mut(id).expect("session should exist");
        session.details.project_root = Some(PathBuf::from(root));
        session.details.project_slug = Some(slug.to_string());
    }

    #[test]
    fn worktrees_of_one_repo_group_under_a_single_project() {
        let mut mgr = SessionManager::new();
        // Main checkout and a linked worktree: different cwds, same repo root.
        let main = create_grouped_session(&mut mgr, "", "/dev/repo", "Main", AiMode::Agentic);
        let wt = create_grouped_session(
            &mut mgr,
            "",
            "/dev/repo-feature",
            "Feature",
            AiMode::Agentic,
        );
        set_project(&mut mgr, main, "/dev/repo", "repo");
        set_project(&mut mgr, wt, "/dev/repo", "repo");
        mgr.rebuild_groups();

        let groups = mgr.host_groups();
        assert_eq!(groups.len(), 1);
        // Both sessions land under ONE project with two workspaces (not two
        // scattered top-level cwd groups) — the whole point of the redesign.
        let projects = &groups[0].project_groups;
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].slug, "repo");
        assert_eq!(projects[0].cwd_groups.len(), 2);
        assert!(
            !projects[0].is_flat(),
            "a two-workspace project is not flat"
        );

        // Collapsing the project hides both workspaces from keyboard nav.
        let mut collapse = CollapseState::new();
        collapse.toggle_project("", std::path::Path::new("/dev/repo"));
        assert!(mgr.visual_order(&collapse).is_empty());
    }

    #[test]
    fn single_session_workspace_in_project_stays_visible_when_marked_collapsed() {
        let mut mgr = SessionManager::new();
        // A multi-workspace (non-flat) project: one workspace has a single
        // session (renders inline, no folder), the other has two (a folder).
        let main = create_grouped_session(&mut mgr, "", "/dev/repo", "Main", AiMode::Agentic);
        let feat_a = create_grouped_session(
            &mut mgr,
            "",
            "/dev/repo-feature",
            "Feature A",
            AiMode::Agentic,
        );
        let feat_b = create_grouped_session(
            &mut mgr,
            "",
            "/dev/repo-feature",
            "Feature B",
            AiMode::Agentic,
        );
        for id in [main, feat_a, feat_b] {
            set_project(&mut mgr, id, "/dev/repo", "repo");
        }
        mgr.rebuild_groups();
        assert!(!mgr.host_groups()[0].project_groups[0].is_flat());

        // Marking the single-session workspace collapsed must NOT hide it — it
        // has no folder UI to collapse (mirrors the flat single-session rule).
        let mut collapse = CollapseState::new();
        collapse.toggle_cwd("", std::path::Path::new("/dev/repo"));
        assert_eq!(
            mgr.visual_order(&collapse),
            vec![main, feat_a, feat_b],
            "single-session workspace stays visible; folder still expanded"
        );

        // Collapsing the multi-session workspace hides just its two sessions.
        collapse.toggle_cwd("", std::path::Path::new("/dev/repo-feature"));
        assert_eq!(mgr.visual_order(&collapse), vec![main]);
    }

    #[test]
    fn single_workspace_at_root_is_flat() {
        let mut mgr = SessionManager::new();
        let id = create_grouped_session(&mut mgr, "", "/dev/repo", "Only", AiMode::Agentic);
        set_project(&mut mgr, id, "/dev/repo", "repo");
        mgr.rebuild_groups();

        let projects = &mgr.host_groups()[0].project_groups;
        assert_eq!(projects.len(), 1);
        assert!(
            projects[0].is_flat(),
            "one workspace at the repo root renders flush"
        );
    }

    // ---- the generic section tree ----

    /// `mgr`'s section tree for `grouping`.
    fn tree_for(mgr: &mut SessionManager, grouping: crate::grouping::Grouping) -> &SectionTree {
        mgr.set_grouping(grouping);
        mgr.section_tree()
    }

    /// Every session of the host → project → cwd tree, in its draw order.
    fn host_tree_order(mgr: &mut SessionManager) -> Vec<SessionId> {
        mgr.host_groups()
            .iter()
            .flat_map(|h| &h.project_groups)
            .flat_map(|p| &p.cwd_groups)
            .flat_map(|c| c.session_ids.iter().copied())
            .collect()
    }

    /// Board / Epic lists the board grouping's sections and rows in the
    /// order the card tree does, headers and folds included.
    #[test]
    fn section_tree_board_epic_matches_the_card_tree() {
        use crate::collapse_state::{section_key, sub_section_key};
        use crate::grouping::{GroupBy, Grouping};
        let mut f = board_fixture();
        let card_tree: Vec<Vec<SessionId>> = f
            .mgr
            .outline_groups()
            .iter()
            .map(|g| g.all_session_ids().collect())
            .collect();
        let tree = tree_for(&mut f.mgr, Grouping::BOARD_EPIC);
        let values: Vec<&str> = tree.sections.iter().map(|s| s.value.as_str()).collect();
        assert_eq!(values, ["alpha", "beta", ""]);
        let labels: Vec<&str> = tree.sections.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["Alpha", "Beta", "No card"]);
        let sections: Vec<Vec<SessionId>> = tree
            .sections
            .iter()
            .map(|s| s.all_session_ids().collect())
            .collect();
        assert_eq!(sections, card_tree);
        assert!(tree.sections.iter().all(|s| s.header == Header::Shown));
        assert_eq!(
            tree.sections[0].collapse_key,
            section_key(GroupBy::Board, "alpha")
        );

        // No card is a subissue here: each board's rows sit in its headerless
        // "No epic" sub-section, the remote one naming its host.
        let alpha = &tree.sections[0];
        let [loose] = alpha.subsections.as_slice() else {
            panic!("one sub-section");
        };
        assert_eq!(loose.header, Header::Hidden);
        assert_eq!(loose.label, "No epic");
        assert_eq!(
            loose.collapse_key,
            sub_section_key(&alpha.collapse_key, GroupBy::Epic, "")
        );
        assert_eq!(loose.rows.rows[0].elsewhere.as_deref(), Some("remote-a"));
        assert_eq!(loose.rows.rows[1].elsewhere, None);
    }

    /// Inside a board, an epic's section is headed by its title and
    /// progress, holds the session on the epic card first, and folds under
    /// the key an epic fold was saved by; the loose card follows.
    #[test]
    fn section_tree_epics_match_the_card_tree() {
        use crate::grouping::Grouping;
        let mut f = epic_fixture();
        let [sub_a, sub_b] = f.subs;
        let tree = tree_for(&mut f.mgr, Grouping::BOARD_EPIC);
        let [alpha] = tree.sections.as_slice() else {
            panic!("one board");
        };
        let [epic, loose] = alpha.subsections.as_slice() else {
            panic!("the epic, then the rest");
        };
        assert_eq!(epic.value, ALPHA_EPIC);
        assert_eq!(epic.label, "Alpha epic");
        assert_eq!(epic.trailing.as_deref(), Some("1/3"));
        assert_eq!(epic.header, Header::Shown);
        assert_eq!(epic.rows.session_ids, [f.setup, sub_a, sub_b]);
        assert_eq!(loose.rows.session_ids, [f.loose]);

        let mut collapse = CollapseState::new();
        collapse.toggle_epic("alpha", ALPHA_EPIC);
        assert!(collapse.is_section_collapsed(&epic.collapse_key));
    }

    /// Epic as the top level gathers the epic's sessions from every board,
    /// the epic card's own session first, and "No epic" last.
    #[test]
    fn section_tree_by_epic_lists_no_epic_last() {
        use crate::grouping::{GroupBy, Grouping};
        let mut f = epic_fixture();
        let [sub_a, sub_b] = f.subs;
        let grouping = Grouping {
            by: GroupBy::Epic,
            sub: GroupBy::None,
        };
        let tree = tree_for(&mut f.mgr, grouping);
        let labels: Vec<&str> = tree.sections.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["Alpha epic", "No epic"]);
        assert_eq!(tree.sections[0].rows.session_ids, [f.setup, sub_a, sub_b]);
        assert_eq!(tree.sections[1].rows.session_ids, [f.loose]);
    }

    /// Host / Project lists sessions in the folder tree's order, and a row
    /// names no host its section already says.
    #[test]
    fn section_tree_host_project_matches_the_host_tree() {
        use crate::grouping::{GroupBy, Grouping};
        let mut mgr = SessionManager::new();
        for (host, cwd, title) in [
            ("", "/work/alpha", "Zulu task"),
            ("", "/work/alpha", "Alpha task"),
            ("", "/work/beta", "Beta task"),
            ("beta-host", "/srv/backend", "Beta host task"),
            ("zulu-host", "/srv/api", "Zulu host task"),
        ] {
            create_grouped_session(&mut mgr, host, cwd, title, AiMode::Agentic);
        }
        create_grouped_session(&mut mgr, "", "/chat", "Chat", AiMode::Chat);
        let folder = host_tree_order(&mut mgr);
        let grouping = Grouping {
            by: GroupBy::Host,
            sub: GroupBy::Project,
        };
        let tree = tree_for(&mut mgr, grouping);
        let order: Vec<SessionId> = tree.all_session_ids().collect();
        assert_eq!(order, folder);
        let labels: Vec<&str> = tree.sections.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["Local", "beta-host", "zulu-host"]);
        let projects: Vec<&str> = tree.sections[0]
            .subsections
            .iter()
            .map(|s| s.label.as_str())
            .collect();
        assert_eq!(projects, ["alpha", "beta"]);
        let named = tree
            .sections
            .iter()
            .flat_map(|s| &s.subsections)
            .flat_map(|s| &s.rows.rows)
            .filter(|r| r.elsewhere.is_some())
            .count();
        assert_eq!(named, 0, "the host level names every row's host");
    }

    /// Project / Workspace on one host lists sessions in the folder tree's
    /// order: worktrees of one repo under one project, a multi-session
    /// workspace with a header, a lone session's inline.
    #[test]
    fn section_tree_project_workspace_matches_the_host_tree() {
        use crate::grouping::Grouping;
        let mut mgr = SessionManager::new();
        let main = create_grouped_session(&mut mgr, "", "/dev/repo", "Main", AiMode::Agentic);
        let feat_a =
            create_grouped_session(&mut mgr, "", "/dev/repo-feat", "Feat A", AiMode::Agentic);
        let feat_b =
            create_grouped_session(&mut mgr, "", "/dev/repo-feat", "Feat B", AiMode::Agentic);
        for id in [main, feat_a, feat_b] {
            set_project(&mut mgr, id, "/dev/repo", "repo");
        }
        let other = create_grouped_session(&mut mgr, "", "/dev/other", "Other", AiMode::Agentic);
        let folder = host_tree_order(&mut mgr);

        let tree = tree_for(&mut mgr, Grouping::PROJECT_WORKSPACE);
        let order: Vec<SessionId> = tree.all_session_ids().collect();
        assert_eq!(order, folder);
        let [other_project, repo] = tree.sections.as_slice() else {
            panic!("two projects");
        };
        assert_eq!(other_project.label, "other");
        assert_eq!(repo.label, "repo");
        assert_eq!(repo.header, Header::Shown);
        let headers: Vec<Header> = repo.subsections.iter().map(|s| s.header).collect();
        assert_eq!(headers, [Header::Inline, Header::Shown]);
        assert_eq!(repo.subsections[0].label, "/dev/repo");
        assert_eq!(repo.subsections[1].rows.session_ids, [feat_a, feat_b]);

        // A project whose only workspace is its root draws no workspace
        // header, whatever its session count.
        assert_eq!(other_project.subsections.len(), 1);
        assert_eq!(other_project.subsections[0].header, Header::Hidden);
        assert_eq!(other_project.subsections[0].rows.session_ids, [other]);
    }

    /// With no host level, a remote session's row names its host, and a
    /// local one's names nothing.
    #[test]
    fn section_tree_names_a_remote_host_under_project_workspace() {
        use crate::grouping::Grouping;
        let mut mgr = SessionManager::new();
        let local = create_grouped_session(&mut mgr, "monad", "/dev/a", "Local", AiMode::Agentic);
        let remote = create_grouped_session(&mut mgr, "hydra", "/dev/a", "Remote", AiMode::Agentic);
        mgr.get_mut(remote).unwrap().source = SessionSource::Remote;
        let tree = tree_for(&mut mgr, Grouping::PROJECT_WORKSPACE);
        let rows = &tree.sections[0].subsections[0].rows;
        assert_eq!(rows.session_ids, [local, remote]);
        assert_eq!(rows.rows[0].elsewhere, None);
        assert_eq!(rows.rows[1].elsewhere.as_deref(), Some("hydra"));
    }

    /// A child spawned in another worktree nests under its parent and
    /// names its cwd, which its workspace section doesn't say.
    #[test]
    fn section_tree_names_a_child_in_another_workspace() {
        use crate::grouping::Grouping;
        use agentium_core::session_events::SessionRelation;
        use agentium_core::wordid::session_ref;
        let mut mgr = SessionManager::new();
        let parent = create_grouped_session(&mut mgr, "", "/dev/repo", "Parent", AiMode::Agentic);
        let child = create_grouped_session(&mut mgr, "", "/dev/repo-wt", "Child", AiMode::Agentic);
        let parent_ref = session_ref(
            mgr.get(parent)
                .unwrap()
                .agentic
                .as_ref()
                .unwrap()
                .event_session_id(),
        );
        let s = mgr.get_mut(child).unwrap();
        s.details.parent_session = Some(parent_ref);
        s.details.relation = SessionRelation::Child;
        for id in [parent, child] {
            set_project(&mut mgr, id, "/dev/repo", "repo");
        }
        let tree = tree_for(&mut mgr, Grouping::PROJECT_WORKSPACE);
        let rows = &tree.sections[0].subsections[0].rows;
        assert_eq!(rows.session_ids, [parent, child]);
        assert_eq!(rows.rows[1].place.depth, 1);
        assert_eq!(rows.rows[1].elsewhere.as_deref(), Some("/dev/repo-wt"));
    }

    /// No grouping is one headerless section listing every agent session
    /// once, and no chat.
    #[test]
    fn section_tree_ungrouped_is_one_flat_section() {
        use crate::grouping::{GroupBy, Grouping};
        let mut f = board_fixture();
        let grouping = Grouping {
            by: GroupBy::None,
            sub: GroupBy::None,
        };
        let tree = tree_for(&mut f.mgr, grouping);
        let [flat] = tree.sections.as_slice() else {
            panic!("one section");
        };
        assert_eq!(flat.header, Header::Hidden);
        assert!(flat.subsections.is_empty());
        let mut ids = flat.rows.session_ids.clone();
        ids.sort_unstable();
        let mut agents = vec![f.alpha[0], f.alpha[1], f.beta, f.no_card];
        agents.sort_unstable();
        assert_eq!(ids, agents);
        assert!(!ids.contains(&f.chat));
    }

    /// Every grouping pair lists every agent session exactly once, children
    /// and chains included, with no empty section.
    #[test]
    fn every_grouping_pair_lists_each_session_once() {
        use crate::grouping::{GroupBy, Grouping};
        use agentium_core::session_events::SessionRelation;
        use agentium_core::wordid::session_ref;
        let mut f = epic_fixture();
        let remote =
            create_grouped_session(&mut f.mgr, "hydra", "/srv/x", "Remote", AiMode::Agentic);
        f.mgr.get_mut(remote).unwrap().source = SessionSource::Remote;
        let child = create_grouped_session(&mut f.mgr, "", "/work/b", "Child", AiMode::Agentic);
        let parent_ref = session_ref(
            f.mgr
                .get(f.loose)
                .unwrap()
                .agentic
                .as_ref()
                .unwrap()
                .event_session_id(),
        );
        let s = f.mgr.get_mut(child).unwrap();
        s.details.parent_session = Some(parent_ref);
        s.details.relation = SessionRelation::Child;
        create_grouped_session(&mut f.mgr, "", "/chat", "Chat", AiMode::Chat);
        let mut agents: Vec<SessionId> = f
            .mgr
            .iter()
            .filter(|s| s.ai_mode == AiMode::Agentic)
            .map(|s| s.id)
            .collect();
        agents.sort_unstable();

        for by in GroupBy::ALL {
            for sub in GroupBy::ALL {
                let tree = tree_for(&mut f.mgr, Grouping { by, sub });
                let mut listed: Vec<SessionId> = tree.all_session_ids().collect();
                listed.sort_unstable();
                assert_eq!(listed, agents, "{by} / {sub}");
                for section in &tree.sections {
                    assert!(section.all_session_ids().next().is_some(), "{by} / {sub}");
                    for subsection in &section.subsections {
                        assert!(!subsection.rows.session_ids.is_empty(), "{by} / {sub}");
                    }
                }
            }
        }
    }

    /// Setting the grouping regroups on the next read; setting the same one
    /// keeps the cache.
    #[test]
    fn set_grouping_regroups_only_on_a_change() {
        use crate::grouping::{GroupBy, Grouping};
        let mut f = board_fixture();
        assert_eq!(
            tree_for(&mut f.mgr, Grouping::BOARD_EPIC).sections[0].by,
            GroupBy::Board
        );
        f.mgr.set_grouping(Grouping::BOARD_EPIC);
        assert!(
            !f.mgr.host_groups_dirty,
            "an unchanged grouping keeps the cache"
        );
        assert_eq!(
            tree_for(&mut f.mgr, Grouping::PROJECT_WORKSPACE).sections[0].by,
            GroupBy::Project
        );
    }

    // ---- compact_intent / take_compact_and_proceed tests ----

    #[test]
    fn take_compact_and_proceed_none_returns_false() {
        let mut session = test_session();
        // Agentic session starts with compact_intent = None
        assert!(!session.take_compact_and_proceed());
        assert!(session.chat.is_empty());
    }

    #[test]
    fn take_compact_and_proceed_waiting_for_stream_end_returns_false() {
        let mut session = test_session();
        session.agentic.as_mut().unwrap().compact_intent =
            Some(CompactIntent::ProceedAfterStreamEnd);
        assert!(!session.take_compact_and_proceed());
        assert!(session.chat.is_empty());
    }

    #[test]
    fn take_compact_and_proceed_waiting_for_compaction_returns_false() {
        let mut session = test_session();
        session.agentic.as_mut().unwrap().compact_intent =
            Some(CompactIntent::ProceedAfterCompaction);
        assert!(!session.take_compact_and_proceed());
        assert!(session.chat.is_empty());
    }

    #[test]
    fn take_compact_and_proceed_ready_returns_true_and_pushes_message() {
        let mut session = test_session();
        session.agentic.as_mut().unwrap().compact_intent = Some(CompactIntent::ReadyToProceed);

        assert!(session.take_compact_and_proceed());

        // Should have pushed a user "Proceed" message
        assert_eq!(session.chat.len(), 1);
        assert!(matches!(session.chat[0], Message::User(ref s) if s.text.contains("Proceed")));

        // State should be reset to None
        assert_eq!(session.agentic.as_ref().unwrap().compact_intent, None);
    }

    #[test]
    fn take_compact_and_proceed_only_fires_once() {
        let mut session = test_session();
        session.agentic.as_mut().unwrap().compact_intent = Some(CompactIntent::ReadyToProceed);

        assert!(session.take_compact_and_proceed());
        // Second call should return false — state was consumed
        assert!(!session.take_compact_and_proceed());
        // Only one "Proceed" message
        assert_eq!(session.chat.len(), 1);
    }

    #[test]
    fn compact_and_proceed_full_lifecycle() {
        let mut session = test_session();
        let agentic = session.agentic.as_mut().unwrap();

        // 1. User clicks "Compact & Approve" → ProceedAfterStreamEnd
        agentic.compact_intent = Some(CompactIntent::ProceedAfterStreamEnd);
        assert!(!session.take_compact_and_proceed());

        // 2. Stream ends → caller dispatches compact, sets ProceedAfterCompaction
        let agentic = session.agentic.as_mut().unwrap();
        assert_eq!(
            agentic.compact_intent,
            Some(CompactIntent::ProceedAfterStreamEnd)
        );
        agentic.compact_intent = Some(CompactIntent::ProceedAfterCompaction);
        assert!(!session.take_compact_and_proceed());

        // 3. Compaction completes → advance to ReadyToProceed
        let agentic = session.agentic.as_mut().unwrap();
        agentic.compact_intent = Some(CompactIntent::ReadyToProceed);

        // 4. Compact stream ends → take_compact_and_proceed fires → sends "Proceed"
        assert!(session.take_compact_and_proceed());
        assert!(
            matches!(session.chat.last(), Some(Message::User(ref s)) if s.text.contains("Proceed"))
        );

        // 5. State is back to None
        assert_eq!(session.agentic.as_ref().unwrap().compact_intent, None);
    }

    #[test]
    fn is_compacting_derived_from_compact_intent() {
        let mut session = test_session();
        let agentic = session.agentic.as_mut().unwrap();

        // None → not compacting
        agentic.compact_intent = None;
        assert!(!agentic.is_compacting());

        // Manual → compacting
        agentic.compact_intent = Some(CompactIntent::Manual);
        assert!(agentic.is_compacting());

        // ProceedAfterStreamEnd → not yet compacting (waiting for stream end)
        agentic.compact_intent = Some(CompactIntent::ProceedAfterStreamEnd);
        assert!(!agentic.is_compacting());

        // ProceedAfterCompaction → compacting
        agentic.compact_intent = Some(CompactIntent::ProceedAfterCompaction);
        assert!(agentic.is_compacting());

        // ReadyToProceed → compaction finished, not compacting
        agentic.compact_intent = Some(CompactIntent::ReadyToProceed);
        assert!(!agentic.is_compacting());
    }
}
