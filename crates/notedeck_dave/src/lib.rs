mod account_records;
mod agent_specs;
mod agent_status;
mod auto_accept;
mod avatar;
pub mod backend;
mod backend_profiles;
pub mod card_titles;
mod child_report;
mod coding_tools;
pub(crate) mod collapse_state;
pub mod config;
#[cfg(test)]
mod convergence_tests;
mod conversation;
mod conversation_feed;
mod data_tools;
mod focus_queue;
pub(crate) mod git_status;
pub(crate) mod grouping;
pub mod inspector;
mod inspector_sync;
mod jump;
pub(crate) mod mesh;
mod native_tools;
mod nav;
mod note_ledger;
mod notifications;
mod path_normalize;
pub(crate) mod path_utils;
mod pns_runtime;
mod publish;
mod quaternion;
mod reconcile;
pub mod reference;
pub mod render;
mod restore;
mod run_configs;
mod sandbox;
pub mod scene_edges;
pub mod scene_layout;
pub mod scene_orbits;
mod search;
pub mod session;
pub mod session_cache;
mod session_commands;
pub mod session_discovery;
mod session_restore_loader;
pub mod slash;
pub(crate) mod spec_runner;
mod spec_triggers;
mod stream_events;
mod sub_agent;
#[cfg(test)]
mod test_refs;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
mod timed_wake;
mod tool_round;
mod transcript_search;
mod turn_rows;
mod ui_tools;
pub use ui_tools::SPAWN_SESSION;
mod view;

// The pure, egui-free engine modules live in the platform-neutral
// `agentium-core` crate. Re-export them under their historical `crate::` paths
// so the rest of dave keeps referring to `crate::messages`, `crate::tools`, etc.
// The async_openai request mapping for these types lives in `backend/openai.rs`.
pub use agentium_core::{
    file_update, messages, session_converter, session_events, session_jsonl, session_loader,
    session_reconstructor, tool_output, tools,
};
pub mod ui;
pub mod update;
mod vec3;
mod web_tools;
pub mod worktree;

use agentium_core::agent_spec::AgentSpec;
use backend::{
    BackendChoice, BackendType, ClaudeBackend, CodexBackend, OpenAiBackend, RemoteOnlyBackend,
};
use chrono::{Duration, Local};
use egui_wgpu::RenderState;
use focus_queue::FocusQueue;
use nostrdb::{NoteKey, Transaction};
use nostrdb_net::KeypairUnowned;
use notedeck::{
    timed_serializer::TimedSerializer, AppAction, AppContext, AppResponse, DataPath, DataPathType,
    Waker,
};
use pns_runtime::{PnsLocalRuntime, PnsLocalState};
use publish::{record_user_message, session_state_snapshot};
use restore::PendingMessageLoad;
use run_configs::kill_process_tree;
use session_commands::{PendingResumeCommand, PendingSpawnCommand, SpawnIdempotencyRecord};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::string::ToString;
use std::sync::Arc;
pub use stream_events::HostCtx;
use stream_events::{
    dispatch_compact_for_session, dispatch_turn, DispatchCtx, ProcessEventsResult,
};

pub use agentium_core::messages::{
    AssistantMessage, DaveApiResponse, ExecutedTool, ImageAttachment, Message, PermissionResponse,
    PermissionResponseType, QuestionAnswer, QuestionSetInput, RunningTool, SessionInfo,
    SubagentInfo, SubagentStatus, SystemMessage, UserMessage,
};
pub use avatar::DaveAvatar;
pub use config::{AiMode, AiProvider, DaveSettings, ModelConfig, RunConfig};
pub use quaternion::Quaternion;
pub use restore::PendingOpen;
pub use session::{ChatSession, NewSession, SessionId, SessionManager, SessionMessage};
pub use session_discovery::{discover_sessions, format_relative_time, ResumableSession};
pub use tools::{
    PartialToolCall, QueryCall, QueryResponse, Tool, ToolCall, ToolCalls, ToolResponse,
    ToolResponses,
};
pub use ui::{
    check_keybindings, run_config_editor::RunConfigEditor, AgentScene, DaveAction, DaveResponse,
    DaveSettingsPanel, DaveUi, DirectoryPicker, DirectoryPickerAction, KeyActionResult,
    OverlayResult, RunAction, SceneAction, SceneResponse, SceneViewAction, SendActionResult,
    SessionListAction, SessionListUi, SessionPicker, SessionPickerAction, SettingsPanelAction,
    UiActionResult, WorktreeCreator, WorktreeCreatorAction,
};
pub use vec3::Vec3;

/// How long a pending placeholder session waits before being removed.
const PENDING_SESSION_TIMEOUT_SECS: f64 = 15.0;

/// Extract a 32-byte secret key from a keypair.
fn secret_key_bytes(keypair: KeypairUnowned<'_>) -> Option<[u8; 32]> {
    keypair.secret_key.map(|sk| {
        sk.as_secret_bytes()
            .try_into()
            .expect("secret key is 32 bytes")
    })
}

/// Build a loop-less [`agentium_core::Engine`] over dave's shared db, bound to
/// the selected account's secret.
///
/// Dave drives its own relay stack, so it takes the *embedded* engine (no relay
/// loop, no Tokio requirement) and uses the engine's `prepare_*` methods to
/// build + locally-ingest its remote-session write events; the host's
/// private-sync Session fans the freshly-ingested envelopes out. Constructed on
/// demand at each drain from the current account, so it always signs and
/// author-scopes with whichever account is selected. `None` if the secret is
/// rejected (logged).
fn embedded_engine(ndb: &nostrdb::Ndb, secret_key: &[u8; 32]) -> Option<agentium_core::Engine> {
    match agentium_core::Engine::embedded(ndb.clone(), *secret_key) {
        Ok(engine) => Some(engine),
        Err(e) => {
            tracing::error!("failed to build embedded engine: {:?}", e);
            None
        }
    }
}

/// Where a "new session" request should route, given local AI capability and
/// whether any remote agentic hosts are known. Pure so the decision can be
/// unit-tested without constructing a full [`Dave`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NewSessionRoute {
    /// Start a local chat session directly.
    Chat,
    /// Ask whether to start a local chat or a remote agentic session.
    ChooseKind,
    /// Pick a remote host to spawn an agentic session on.
    HostPicker,
    /// Pick a local working directory for an agentic session.
    LocalDirectoryPicker,
}

/// Decide how a new-session request routes.
///
/// Remote agentic sessions are only offered once remote hosts are known (i.e.
/// remote sessions already exist). A thin client with no local agentic backend
/// (`AiMode::Chat`, e.g. Android) then asks which kind to start, rather than
/// silently creating a local chat — the bug this addresses. A locally-agentic
/// client goes straight to host selection.
fn route_new_session(ai_mode: AiMode, has_remote_hosts: bool) -> NewSessionRoute {
    match (ai_mode, has_remote_hosts) {
        (AiMode::Chat, true) => NewSessionRoute::ChooseKind,
        (AiMode::Chat, false) => NewSessionRoute::Chat,
        (AiMode::Agentic, true) => NewSessionRoute::HostPicker,
        (AiMode::Agentic, false) => NewSessionRoute::LocalDirectoryPicker,
    }
}

/// Represents which full-screen overlay (if any) is currently active.
/// Data-carrying variants hold the state needed for that step in the
/// session-creation flow, replacing scattered `pending_*` fields.
#[derive(Default)]
pub enum DaveOverlay {
    #[default]
    None,
    Settings,
    /// Choosing between a local chat and a remote agentic session (shown on
    /// thin clients that have no local agentic backend but know of remote
    /// hosts).
    NewSessionKind,
    HostPicker,
    DirectoryPicker,
    /// Backend has been chosen; showing resumable-session list.
    SessionPicker {
        /// Backend, profile and model chosen in the backend picker (threaded
        /// to session creation).
        choice: BackendChoice,
    },
    /// Directory chosen; waiting for user to pick a backend and model.
    BackendPicker {
        cwd: PathBuf,
        /// Optional remote host to spawn on after backend/model selection.
        target_host: Option<String>,
        /// The picker's rows, built when it opened.
        entries: Vec<ui::PickerEntry>,
        /// Per-row selected model index (persists across frames).
        selected_models: HashMap<ui::PickerKey, usize>,
    },
    /// User requested a new worktree from an existing session.
    WorktreeCreator(Box<ui::WorktreeCreator>),
    /// User is creating or editing a named run configuration.
    RunConfigEditor(Box<RunConfigEditor>),
}

pub struct Dave {
    /// AI interaction mode (Chat vs Agentic)
    ai_mode: AiMode,
    /// Manages multiple chat sessions
    session_manager: SessionManager,
    /// Realtime fold of the account's kind-31988 session state, shared (behind
    /// `Rc<RefCell<…>>`) with the inline `agentium:` reference parser and session
    /// renderer this app registers, so a chip drawn in a note/Dave-chat reads the
    /// same live state as the open surface. Pumped every frame in [`Self::update`].
    session_cache: std::rc::Rc<std::cell::RefCell<session_cache::AgentiumSessionCache>>,
    /// The Cmd-K bar's transcript search, scanning on its worker while the bar
    /// asks about it (see [`transcript_search`]).
    transcript_search: Option<transcript_search::TranscriptSearch>,
    /// The Claude account's rate-limit windows, as the newest report from any
    /// local session left them. Account state, not session state, so every
    /// local session's Rate limits card and status bar read this one.
    rate_limit: Option<crate::messages::RateLimitInfo>,
    /// A 3d representation of dave.
    avatar: Option<DaveAvatar>,
    /// Shared tools available to all sessions
    tools: Arc<HashMap<String, Tool>>,
    /// The host's AI backends, one per type — multiple may be available
    /// simultaneously. A session's backend comes through
    /// [`spec_runner::SessionBackends`], never this by its type alone.
    backends: spec_runner::HostBackends,
    /// Which agentic backends are available (detected from PATH at startup)
    available_backends: Vec<BackendType>,
    /// Model configuration
    model_config: ModelConfig,
    /// Whether to show session list on mobile
    show_session_list: bool,
    /// User settings
    settings: DaveSettings,
    /// Settings panel UI state
    settings_panel: DaveSettingsPanel,
    /// RTS-style scene view
    scene: AgentScene,
    /// Whether to show scene view (vs classic chat view)
    show_scene: bool,
    /// The nav stack's top Dave last seeded its view from (see [`nav`]).
    seen_route: nav::SeenRoute,
    /// Focus queue for agents needing attention
    focus_queue: FocusQueue,
    /// Tracks which host/cwd folders are collapsed in the session list
    collapse_state: collapse_state::CollapseState,
    collapse_serializer: TimedSerializer<collapse_state::CollapseState>,
    /// How the scene map lays out its territories, chosen in the scene view.
    scene_layout: scene_layout::SceneLayoutMode,
    scene_layout_serializer: TimedSerializer<scene_layout::SceneLayoutMode>,
    /// Auto-steal focus state: Disabled, Idle (enabled, nothing pending),
    /// or Pending (enabled, waiting to fire / retrying).
    auto_steal: focus_queue::AutoStealState,
    /// The session ID to return to after processing all NeedsInput items
    home_session: Option<SessionId>,
    /// Vim-style normal mode (Esc enters it) and any chord pending in it,
    /// carried across frames.
    normal_mode: ui::keybindings::NormalMode,
    /// A kind-31988 session-state note to focus, raised when its inline
    /// `agentium:` chip is clicked in another app (a note, a Dave chat) or it is
    /// opened by URI, with any message to send into it. Resolved to a session and
    /// switched to on the next [`update`](Self::update), then cleared. See
    /// [`Self::open_with_message`] / [`Self::process_pending_open`].
    pending_open: Option<restore::PendingOpen>,
    /// The message an open asked to land on, waiting for its session's chat
    /// to hold it. See [`restore::PendingSeek`].
    pending_seek: Option<restore::PendingSeek>,
    /// Directory picker for selecting working directory when creating sessions
    directory_picker: DirectoryPicker,
    /// The slash commands and models each cwd's Claude CLI offers, for the
    /// chat input's popup. Per machine, so it survives an account switch.
    slash_catalogs: slash::SlashCatalogs,
    /// Session picker for resuming existing Claude sessions
    session_picker: SessionPicker,
    /// Current overlay taking over the UI (if any)
    active_overlay: DaveOverlay,
    /// Notification state for desktop notifications when unfocused
    notification_state: notifications::NotificationState,
    /// Pending archive conversion: (jsonl_path, dave_session_id, claude_session_id).
    /// Set when resuming a session; processed in update() where AppContext is available.
    pending_archive_convert: Option<(std::path::PathBuf, SessionId, String)>,
    /// Waiting for ndb to finish indexing 1988 events so we can load messages.
    pending_message_load: Option<PendingMessageLoad>,
    /// Events waiting to be published to relays (queued from non-pool contexts).
    /// Local ndb subscription for kind-31988 session state events.
    /// Fires when new session states are unwrapped from PNS events.
    session_state_sub: Option<nostrdb::Subscription>,
    /// Local ndb subscription for kind-31989 session command events.
    session_command_sub: Option<nostrdb::Subscription>,
    /// One shared per-account subscription for kind-1988 live conversation
    /// events across every session, with how far it has delivered: the line
    /// between a session's history and its live notes (see
    /// [`conversation_feed`]).
    conversation_feed: Option<conversation_feed::ConversationFeed>,
    /// Independent shared cursor over the same kind-1988 events, consumed by
    /// `poll_remote_conversation_actions` (permission responses / mode commands)
    /// at a different point in the frame than `conversation_feed`.
    conversation_action_sub: Option<nostrdb::Subscription>,
    /// Command UUIDs already processed (dedup for spawn commands).
    processed_commands: std::collections::HashSet<String>,
    /// Sessions this host has materialized, keyed by their spawn command's
    /// `idempotency_key` — the record that lets a retry be answered with the
    /// session it already produced. Keyed on the *request*, unlike
    /// `processed_commands`, which keys on the command's d-tag: that is a fresh
    /// UUID per transmission, so it dedupes re-delivery of one command but
    /// cannot see that two commands are the same spawn asked for twice.
    ///
    /// In memory only, like `processed_commands`. The window it enforces
    /// ([`SPAWN_DEDUPE_WINDOW_SECS`](session_events::SPAWN_DEDUPE_WINDOW_SECS))
    /// is minutes, so a host restart between a
    /// spawn and its retry is not the case this guards — and the CLI's own
    /// pre-publish guard covers a host that has forgotten.
    spawn_idempotency: HashMap<String, SpawnIdempotencyRecord>,
    /// Spawn commands waiting to be built+published in update() where secret key is available.
    pending_spawn_commands: Vec<PendingSpawnCommand>,
    /// Resume commands (deleted-chip resume for sessions on another host) waiting
    /// to be built+published in update() where the secret key is available.
    pending_resume_commands: Vec<PendingResumeCommand>,
    /// Permission responses queued for relay publishing (from remote sessions).
    /// Built and published in the update loop where AppContext is available.
    pending_perm_responses: Vec<PermissionPublish>,
    /// Permission mode commands queued for relay publishing (observer → host).
    pending_mode_commands: Vec<update::ModeCommandPublish>,
    /// Interrupt commands queued for relay publishing (observer → host).
    pending_interrupt_commands: Vec<update::InterruptPublish>,
    /// Sessions pending deletion state event publication.
    /// Populated in delete_session(), drained in the update loop where AppContext is available.
    pending_deletions: Vec<session_loader::SessionState>,
    pending_worktree_removals: Vec<PendingWorktreeRemoval>,
    /// Thread summaries pending processing. Queued by summarize_thread(),
    /// resolved in update() where AppContext (ndb) is available.
    pending_summaries: Vec<nostrdb_net::NoteId>,
    /// Local machine hostname, included in session state events.
    hostname: String,
    /// Whether this Dave is a host: it restores and runs its own sessions,
    /// takes the spawn commands (kind 31989) addressed to this machine, and
    /// dispatches messages to backends. A notedeck started for `nd`
    /// (`--serve`) builds one that isn't ([`without_host`](Self::without_host)):
    /// it keeps the shared session cache current and runs nothing.
    host: bool,
    /// Last selected account used to populate Dave's local PNS-backed state.
    pns_local_state: Option<PnsLocalState>,
    /// Hidden selected-account runtime buckets. The active bucket lives in the
    /// regular Dave fields so existing UI/update code keeps operating directly.
    pns_local_runtimes: HashMap<nostrdb_net::Pubkey, PnsLocalRuntime>,
    /// Persists DaveSettings to dave_settings.json
    settings_serializer: TimedSerializer<DaveSettings>,
    /// Running app processes launched via the Run button.
    /// Keyed by (session ID, config UUID string). The config UUID is stable
    /// across renames, reloads, and Nostr sync.
    run_processes: HashMap<SessionId, HashMap<String, std::process::Child>>,
    /// Maps session ID to the set of config UUIDs currently running.
    /// Updated once per frame by `reap_run_processes()`.
    running_session_ids: HashMap<SessionId, HashSet<String>>,
    /// Run configs keyed by CWD — loaded from kind-31991 Nostr events on startup.
    run_configs: HashMap<std::path::PathBuf, Vec<crate::config::RunConfig>>,
    /// ndb subscription for incoming kind-31991 run-config events (live updates).
    run_config_sub: Option<nostrdb::Subscription>,
    /// The account's backend profiles (kind-31992), looked up by slug when a
    /// session that runs under one dispatches a turn.
    backend_profiles: backend_profiles::BackendProfiles,
    /// The runner of each agent spec a session here runs under, built on its
    /// first turn (see [`spec_runner`]).
    spec_runners: spec_runner::SpecRunners,
    /// The account's agent spec records (kind-31993) over the built-ins,
    /// which a spec session's runner is built from (see [`agent_specs`]).
    agent_specs: agent_specs::AgentSpecs,
    /// The host's tools, which a spec's Notedeck toolset picks from, copied
    /// again whenever the host's tool registry changes (an app starting
    /// registers its UI tools).
    host_tools: spec_runner::HostTools,
    /// ndb subscription for remote sessions' kind-31990 inspector snapshots.
    inspector_snapshot_sub: Option<nostrdb::Subscription>,
    /// The wake scheduled for a snapshot held back by its interval, so one
    /// burst schedules one wake.
    snapshot_wake: timed_wake::TimedWake,
    /// The wake scheduled for the commit deadline of a note still on its way
    /// into nostrdb (see [`Dave::settle_publishes`]).
    publish_wake: timed_wake::TimedWake,
    /// Killed child processes waiting to be reaped via non-blocking try_wait() each frame.
    pending_reap: Vec<std::process::Child>,
    /// Background worker that reads + renders an account's persisted sessions off
    /// the render thread, streamed into the manager a few per frame by
    /// [`Self::drain_session_restore`]. A shared pool, not per-account UI state,
    /// so it is *not* swapped by [`PnsLocalRuntime`].
    session_restore_loader: session_restore_loader::SessionRestoreLoader,
    /// Accounts already dispatched to the restore loader, so re-selecting an
    /// account (whose sessions are preserved in `pns_local_runtimes`) doesn't
    /// re-restore. Guards one dispatch per account per process.
    restored_accounts: HashSet<nostrdb_net::Pubkey>,
    /// The worker that finds the specs' triggers that fired (a labelled
    /// card falling due), started on a host's first update with a signing
    /// account. See [`spec_triggers`].
    trigger_scheduler: Option<spec_triggers::TriggerScheduler>,
    /// The microVM guests sandboxed spec sessions' coding tools run in,
    /// swept of a crashed notedeck's leftovers on a host's first update
    /// (see [`sandbox`]). Empty in a build without the `sandbox` feature.
    sandboxes: sandbox::Sandboxes,
}

use update::PermissionPublish;

/// Async git worktree removal: spawns a background thread and polls the result.
struct PendingWorktreeRemoval {
    session_id: SessionId,
    rx: std::sync::mpsc::Receiver<Result<(), String>>,
}

impl PendingWorktreeRemoval {
    fn spawn(session_id: SessionId, cwd: std::path::PathBuf) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(worktree::remove_git_worktree(&cwd));
        });
        Self { session_id, rx }
    }
}

impl Dave {
    pub fn avatar_mut(&mut self) -> Option<&mut DaveAvatar> {
        self.avatar.as_mut()
    }

    fn _system_prompt() -> Message {
        let now = Local::now();
        let yesterday = now - Duration::hours(24);
        let date = now.format("%Y-%m-%d %H:%M:%S");
        let timestamp = now.timestamp();
        let yesterday_timestamp = yesterday.timestamp();

        Message::System(format!(
            r#"
You are an AI agent for the nostr protocol called Dave, created by Damus. nostr is a decentralized social media and internet communications protocol. You are embedded in a nostr browser called 'Damus Notedeck'.

- The current date is {date} ({timestamp} unix timestamp if needed for queries).

- Yesterday (-24hrs) was {yesterday_timestamp}. You can use this in combination with `since` queries for pulling notes for summarizing notes the user might have missed while they were away.

# Response Guidelines

- You *MUST* call the present_notes tool with a list of comma-separated note id references when referring to notes so that the UI can display them. Do *NOT* include note id references in the text response, but you *SHOULD* use ^1, ^2, etc to reference note indices passed to present_notes.
- When a user asks for a digest instead of specific query terms, make sure to include both since and until to pull notes for the correct range.
- When tasked with open-ended queries such as looking for interesting notes or summarizing the day, make sure to add enough notes to the context (limit: 100-200) so that it returns enough data for summarization.
"#
        ).into())
    }

    /// Build Dave over the host's store. The chrome's socket reaches it
    /// through its UI tools (see [`ui_tools::SPAWN_SESSION`]); Dave listens
    /// on nothing itself.
    pub fn new(
        render_state: Option<&RenderState>,
        ndb: nostrdb::Ndb,
        waker: Waker,
        path: &DataPath,
    ) -> Self {
        let settings_serializer =
            TimedSerializer::new(path, DataPathType::Setting, "dave_settings.json".to_owned());

        let collapse_serializer = TimedSerializer::new(
            path,
            DataPathType::Setting,
            "collapse_state.json".to_owned(),
        );
        let collapse_state: collapse_state::CollapseState =
            collapse_serializer.get_item().unwrap_or_default();

        let scene_layout_serializer =
            TimedSerializer::new(path, DataPathType::Setting, "scene_layout.json".to_owned());
        let scene_layout = scene_layout_serializer.get_item().unwrap_or_default();

        // Load saved settings, falling back to env-var-based defaults
        let (model_config, settings) = if let Some(saved_settings) = settings_serializer.get_item()
        {
            let config = ModelConfig::from_settings(&saved_settings);
            (config, saved_settings)
        } else {
            let config = ModelConfig::default();
            let settings = DaveSettings::from_model_config(&config);
            (config, settings)
        };

        // Determine AI mode from backend type
        let ai_mode = model_config.ai_mode();

        // Detect available agentic backends from PATH
        let available_backends = config::available_agentic_backends();
        tracing::info!(
            "detected {} agentic backends: {:?}",
            available_backends.len(),
            available_backends
        );

        // Create backends for all available agentic CLIs + the configured primary
        let mut backends = spec_runner::HostBackends::default();

        for &bt in &available_backends {
            match bt {
                BackendType::Claude => {
                    backends.insert(BackendType::Claude, Box::new(ClaudeBackend::new()));
                }
                BackendType::Codex => {
                    backends.insert(
                        BackendType::Codex,
                        Box::new(CodexBackend::new(
                            std::env::var("CODEX_BINARY").unwrap_or_else(|_| "codex".to_string()),
                        )),
                    );
                }
                _ => {}
            }
        }

        // If the configured backend is OpenAI and not yet created, add it
        if model_config.backend == BackendType::OpenAI {
            use async_openai::Client;
            let client = Client::with_config(model_config.to_api());
            backends.insert(
                BackendType::OpenAI,
                Box::new(OpenAiBackend::new(client, ndb.clone())),
            );
        }

        // Remote backend is always available for discovered sessions
        backends.insert(BackendType::Remote, Box::new(RemoteOnlyBackend));

        let avatar = render_state.map(DaveAvatar::new);
        let mut tools: HashMap<String, Tool> = HashMap::new();
        for tool in tools::dave_tools() {
            tools.insert(tool.name().to_string(), tool);
        }

        let directory_picker = DirectoryPicker::new();

        // The session fold seeds on a worker and wakes us when it lands.
        let session_cache =
            session_cache::AgentiumSessionCache::with_background_seed(waker.clone());

        let hostname = gethostname::gethostname().to_string_lossy().into_owned();

        // In Chat mode, create a default session immediately and skip directory picker
        // In Agentic mode, show directory picker on startup
        let (mut session_manager, active_overlay) = match ai_mode {
            AiMode::Chat => {
                let mut manager = SessionManager::new();
                // Create a default session with current directory
                let sid = manager.new_session(
                    std::env::current_dir().unwrap_or_default(),
                    ai_mode,
                    model_config.backend,
                );
                if let Some(session) = manager.get_mut(sid) {
                    session.details.hostname = hostname.clone();
                }
                manager.rebuild_groups();
                (manager, DaveOverlay::None)
            }
            AiMode::Agentic => (SessionManager::new(), DaveOverlay::DirectoryPicker),
        };
        session_manager.set_grouping(collapse_state.grouping());

        Dave {
            ai_mode,
            backends,
            available_backends,
            avatar,
            session_manager,
            session_cache: std::rc::Rc::new(std::cell::RefCell::new(session_cache)),
            transcript_search: None,
            rate_limit: None,
            tools: Arc::new(tools),
            model_config,
            show_session_list: false,
            settings,
            settings_panel: DaveSettingsPanel::new(),
            scene: AgentScene::new(),
            show_scene: false, // Default to list view
            seen_route: nav::SeenRoute::default(),
            focus_queue: FocusQueue::new(),
            collapse_state,
            collapse_serializer,
            scene_layout,
            scene_layout_serializer,
            auto_steal: focus_queue::AutoStealState::Disabled,
            home_session: None,
            normal_mode: ui::keybindings::NormalMode::default(),
            pending_open: None,
            pending_seek: None,
            directory_picker,
            slash_catalogs: slash::SlashCatalogs::default(),
            session_picker: SessionPicker::new(),
            active_overlay,
            notification_state: notifications::NotificationState::new(),
            pending_archive_convert: None,
            pending_message_load: None,
            session_state_sub: None,
            session_command_sub: None,
            conversation_feed: None,
            conversation_action_sub: None,
            processed_commands: std::collections::HashSet::new(),
            spawn_idempotency: HashMap::new(),
            pending_spawn_commands: Vec::new(),
            pending_resume_commands: Vec::new(),
            pending_perm_responses: Vec::new(),
            pending_mode_commands: Vec::new(),
            pending_interrupt_commands: Vec::new(),
            pending_deletions: Vec::new(),
            pending_worktree_removals: Vec::new(),
            pending_summaries: Vec::new(),
            hostname,
            host: true,
            pns_local_state: None,
            pns_local_runtimes: HashMap::new(),
            settings_serializer,
            run_processes: HashMap::new(),
            running_session_ids: HashMap::new(),
            run_configs: HashMap::new(),
            pending_reap: Vec::new(),
            run_config_sub: None,
            backend_profiles: Default::default(),
            spec_runners: Default::default(),
            agent_specs: Default::default(),
            host_tools: spec_runner::HostTools::default(),
            inspector_snapshot_sub: None,
            snapshot_wake: Default::default(),
            publish_wake: Default::default(),
            session_restore_loader: session_restore_loader::SessionRestoreLoader::new(),
            restored_accounts: HashSet::new(),
            trigger_scheduler: None,
            sandboxes: sandbox::Sandboxes::default(),
        }
    }

    /// This Dave, but never a host: a data-only notedeck (`--serve`) must not
    /// take a spawn command or run an agent, since nobody is watching it and
    /// it exits when idle. It still folds the account's session states into
    /// the cache that `agentium:` reads come from.
    pub fn without_host(mut self) -> Self {
        self.host = false;
        self
    }

    /// Get current settings for persistence
    pub fn settings(&self) -> &DaveSettings {
        &self.settings
    }

    /// Apply new settings and persist to disk.
    /// Note: Provider changes require app restart to take effect.
    pub fn apply_settings(&mut self, settings: DaveSettings) {
        self.model_config = ModelConfig::from_settings(&settings);
        self.settings_serializer.try_save(settings.clone());
        self.settings = settings;
    }

    /// Toggle a host collapse state, persist it, and re-arm auto-steal if needed.
    fn toggle_host_collapse(&mut self, hostname: &str) {
        self.collapse_state.toggle_host(hostname);
        self.collapse_serializer
            .try_save(self.collapse_state.clone());
        if self.auto_steal.is_enabled() && !self.focus_queue.is_empty() {
            self.auto_steal = focus_queue::AutoStealState::Pending;
        }
    }

    /// Toggle a project collapse state, persist it, and re-arm auto-steal if needed.
    fn toggle_project_collapse(&mut self, hostname: &str, root: &std::path::Path) {
        self.collapse_state.toggle_project(hostname, root);
        self.collapse_serializer
            .try_save(self.collapse_state.clone());
        if self.auto_steal.is_enabled() && !self.focus_queue.is_empty() {
            self.auto_steal = focus_queue::AutoStealState::Pending;
        }
    }

    /// Toggle a cwd collapse state, persist it, and re-arm auto-steal if needed.
    fn toggle_cwd_collapse(&mut self, hostname: &str, cwd: &std::path::Path) {
        self.collapse_state.toggle_cwd(hostname, cwd);
        self.collapse_serializer
            .try_save(self.collapse_state.clone());
        if self.auto_steal.is_enabled() && !self.focus_queue.is_empty() {
            self.auto_steal = focus_queue::AutoStealState::Pending;
        }
    }

    /// Toggle a card group's collapse state in group grouping, persist it,
    /// and re-arm auto-steal if needed.
    fn toggle_group_collapse(&mut self, group: &str) {
        self.collapse_state.toggle_group(group);
        self.collapse_serializer
            .try_save(self.collapse_state.clone());
        if self.auto_steal.is_enabled() && !self.focus_queue.is_empty() {
            self.auto_steal = focus_queue::AutoStealState::Pending;
        }
    }

    /// Toggle an epic's collapse state under the card group keyed `group` in
    /// group grouping, persist it, and re-arm auto-steal if needed.
    fn toggle_epic_collapse(&mut self, group: &str, epic: &str) {
        self.collapse_state.toggle_epic(group, epic);
        self.collapse_serializer
            .try_save(self.collapse_state.clone());
        if self.auto_steal.is_enabled() && !self.focus_queue.is_empty() {
            self.auto_steal = focus_queue::AutoStealState::Pending;
        }
    }

    /// Group the session list by `grouping` and persist it. The rows that
    /// can be cycled to change, so auto-steal re-arms like a collapse.
    fn set_session_grouping(&mut self, grouping: grouping::Grouping) {
        self.collapse_state.set_grouping(grouping);
        self.session_manager.set_grouping(grouping);
        self.collapse_serializer
            .try_save(self.collapse_state.clone());
        if self.auto_steal.is_enabled() && !self.focus_queue.is_empty() {
            self.auto_steal = focus_queue::AutoStealState::Pending;
        }
    }

    /// Queue a thread summary request. The thread is fetched and formatted
    /// in update() where AppContext (ndb) is available.
    pub fn summarize_thread(&mut self, note_id: nostrdb_net::NoteId) {
        self.pending_summaries.push(note_id);
    }

    /// Focus a session referenced from elsewhere in the app — raised when its
    /// inline `agentium:` chip (drawn by [`render::AgentiumSessionRenderer`]) is
    /// clicked in another app like a note or Dave chat. `note` is the kind-31988
    /// session-state event; the switch happens on the next
    /// [`update`](Self::update) (see [`process_pending_open`](Self::process_pending_open)).
    pub fn open(&mut self, note: nostrdb_net::NoteId) {
        self.open_with_message(note, None);
    }

    /// [`open`](Self::open) a session and, once it is focused, send `msg` into it
    /// as a user message — as if typed into its input box and submitted. This is
    /// how an `OpenUri` like `agentium:<word-id>?msg=…` lands. A session that
    /// can't take input yet (it is being reopened from a tombstone, or no local
    /// backend runs it) gets `msg` in its input draft instead; see
    /// [`deliver_open_message`](Self::deliver_open_message).
    pub fn open_with_message(&mut self, note: nostrdb_net::NoteId, msg: Option<String>) {
        self.request_open(PendingOpen {
            note,
            msg,
            at: None,
        });
    }

    /// Focus `open.note`'s session on the next [`update`](Self::update), send
    /// it `open.msg` as [`open_with_message`](Self::open_with_message) does,
    /// and land its chat on the message `open.at` names, if any: how an
    /// `OpenUri` like `agentium:<word-id>?at=<note id>` (a Cmd-K transcript
    /// hit) lands. A later request replaces one still waiting.
    pub fn request_open(&mut self, open: PendingOpen) {
        self.pending_open = Some(open);
    }

    /// The open an [`open_with_message`](Self::open_with_message) left for the
    /// next [`update`](Self::update), if it hasn't run yet: where a host's open
    /// by reference landed, for the host's tests to check.
    pub fn pending_open(&self) -> Option<&PendingOpen> {
        self.pending_open.as_ref()
    }

    /// Fetch the thread from ndb, format it, and create a session with the prompt.
    fn build_summary_session(
        &mut self,
        ndb: &nostrdb::Ndb,
        note_id: &nostrdb_net::NoteId,
    ) -> Option<SessionId> {
        let txn = Transaction::new(ndb).ok()?;

        // Resolve to the root note of the thread
        let clicked_note = ndb.get_note_by_id(&txn, note_id.bytes()).ok()?;
        let root_id = nostrdb::NoteReply::new(clicked_note.tags())
            .root()
            .map(|r| *r.id)
            .unwrap_or(*note_id.bytes());

        let root_note = ndb.get_note_by_id(&txn, &root_id).ok()?;
        let root_simple = tools::note_to_simple(&txn, ndb, &root_note);

        // Fetch all replies referencing the root note
        let filter = nostrdb::Filter::new().kinds([1]).event(&root_id).build();

        let replies = ndb.query(&txn, &[filter], 500).ok().unwrap_or_default();

        let mut simple_notes = vec![root_simple];
        for result in &replies {
            if let Ok(note) = ndb.get_note_by_key(&txn, result.note_key) {
                simple_notes.push(tools::note_to_simple(&txn, ndb, &note));
            }
        }

        let thread_json = tools::format_simple_notes_json(&simple_notes);
        let system = format!(
            "You are summarizing a nostr thread. \
             Here is the thread data:\n\n{}\n\n\
             When referencing specific notes in your summary, call the \
             present_notes tool with their note_ids so the UI can display them inline.",
            thread_json
        );

        let cwd = std::env::current_dir().unwrap_or_default();
        let id = update::create_session_with_cwd(
            &mut self.session_manager,
            &mut self.directory_picker,
            &mut self.scene,
            self.show_scene,
            &self.hostname,
            NewSession {
                cwd,
                ai_mode: AiMode::Chat,
                choice: BackendChoice::plain(self.model_config.backend),
            },
        );

        if let Some(session) = self.session_manager.get_mut(id) {
            session.chat.push(Message::System(system.into()));

            // Show the root note inline so the user can see what's being summarized
            let present = tools::ToolCall::new(
                "summarize-thread".to_string(),
                tools::ToolCalls::PresentNotes(tools::PresentNotesCall {
                    note_ids: vec![nostrdb_net::NoteId::new(root_id)],
                }),
            );
            session.chat.push(Message::ToolCalls(vec![present]));

            session.chat.push(Message::User(
                "Summarize this thread concisely.".to_string().into(),
            ));
            session.update_title_from_last_message();
        }

        Some(id)
    }

    fn handle_new_chat(&mut self) {
        match route_new_session(self.ai_mode, !self.known_remote_hosts().is_empty()) {
            NewSessionRoute::Chat => {
                // In chat mode, create a session directly without any picker.
                let cwd = std::env::current_dir().unwrap_or_default();
                self.create_session_with_cwd(cwd, BackendChoice::plain(self.model_config.backend));
            }
            NewSessionRoute::ChooseKind => {
                self.active_overlay = DaveOverlay::NewSessionKind;
            }
            NewSessionRoute::HostPicker => {
                self.active_overlay = DaveOverlay::HostPicker;
            }
            NewSessionRoute::LocalDirectoryPicker => {
                self.directory_picker.target_host = None;
                self.active_overlay = DaveOverlay::DirectoryPicker;
            }
        }
    }

    /// Collect remote hostnames from sessions and directory picker's
    /// event-sourced paths. Excludes the local hostname.
    fn known_remote_hosts(&self) -> Vec<String> {
        let mut hosts: Vec<String> = Vec::new();

        // From active sessions
        for hostname in self.session_manager.remote_hostnames() {
            if hostname != self.hostname && !hosts.contains(&hostname) {
                hosts.push(hostname);
            }
        }

        // From event-sourced paths (may include hosts with no active sessions)
        for hostname in self.directory_picker.host_recent_paths.keys() {
            if hostname != &self.hostname && !hosts.contains(hostname) {
                hosts.push(hostname.clone());
            }
        }

        hosts.sort();
        hosts
    }

    /// Anchor auto-steal focus to a session the user just deliberately opened.
    ///
    /// Creating, duplicating, or navigating to a session (a list-row click, an
    /// `agentium:` chip clicked in another app) makes it the active session. But
    /// with auto-steal enabled the very next focus-queue change re-arms it and it
    /// yanks focus onto some *other* session that needs input — jarring right
    /// after the user deliberately opened this one (e.g. jumping in from a
    /// Headway chip). Record the opened session as the home session so auto-steal
    /// returns here once anything urgent is handled, and cancel any pending steal
    /// so it doesn't fire on top of this navigation. No-op when auto-steal is off
    /// (the default), where `home_session` and the pending state are unused.
    fn anchor_focus(&mut self, id: SessionId) {
        update::anchor_auto_steal(&mut self.auto_steal, &mut self.home_session, id);
    }

    /// Create a new session with the given cwd (called after directory picker
    /// selection), on `choice`'s backend, profile and model.
    fn create_session_with_cwd(&mut self, cwd: PathBuf, choice: BackendChoice) {
        let id = update::create_session_with_cwd(
            &mut self.session_manager,
            &mut self.directory_picker,
            &mut self.scene,
            self.show_scene,
            &self.hostname,
            NewSession {
                cwd,
                ai_mode: self.ai_mode,
                choice,
            },
        );
        self.anchor_focus(id);
    }

    /// Create a new session that resumes an existing Claude conversation,
    /// under backend profile `profile` (the one whose config dir the
    /// conversation was found in) when it is `Some`.
    fn create_resumed_session_with_cwd(
        &mut self,
        cwd: PathBuf,
        resume_session_id: String,
        title: String,
        backend_type: BackendType,
        profile: Option<String>,
    ) -> SessionId {
        let id = update::create_resumed_session_with_cwd(
            &mut self.session_manager,
            &mut self.directory_picker,
            &mut self.scene,
            self.show_scene,
            self.ai_mode,
            cwd,
            resume_session_id,
            title,
            &self.hostname,
            backend_type,
        );
        if let Some(session) = self.session_manager.get_mut(id) {
            session.details.profile = profile;
        }
        self.anchor_focus(id);
        id
    }

    /// Duplicate a session by ID, creating a new session with the same working directory.
    /// For remote sessions, sends a spawn command to the remote host.
    fn duplicate_session(&mut self, id: SessionId) {
        match update::clone_session(
            &mut self.session_manager,
            &mut self.directory_picker,
            &mut self.scene,
            self.show_scene,
            self.ai_mode,
            &self.hostname,
            id,
        ) {
            // Remote: the clone is spawned on its host, no local session yet.
            Some(spawn) => self.queue_spawn_command(&spawn.host, &spawn.cwd, spawn.choice),
            // Local: the new session was created and made active — anchor to it.
            None => {
                if let Some(new_id) = self.session_manager.active_id() {
                    self.anchor_focus(new_id);
                }
            }
        }
    }

    /// Clone the active agent, creating a new session with the same working directory
    fn clone_active_agent(&mut self) {
        if let Some(id) = self.session_manager.active_id() {
            self.duplicate_session(id);
        }
    }

    /// Open a new session in `cwd` and focus it, as `nd spawn` and the
    /// [`dave_spawn_session`](ui_tools::SPAWN_SESSION) tool do. Refuses a
    /// `cwd` that isn't an existing directory.
    pub fn spawn_session(&mut self, cwd: PathBuf) -> Result<SessionId, String> {
        if !cwd.exists() {
            return Err(format!("Path does not exist: {}", cwd.display()));
        }
        if !cwd.is_dir() {
            return Err(format!("Path is not a directory: {}", cwd.display()));
        }

        let id =
            self.session_manager
                .new_session(cwd.clone(), self.ai_mode, self.model_config.backend);
        self.directory_picker.add_recent(cwd);

        if let Some(session) = self.session_manager.get_mut(id) {
            session.details.hostname = self.hostname.clone();
            session.focus_requested = true;
            if self.show_scene {
                self.scene.select(id);
                self.scene.focus_session(id);
            }
        }
        self.session_manager.rebuild_groups();

        // A picker left open would cover the session just asked for.
        if matches!(self.active_overlay, DaveOverlay::DirectoryPicker) {
            self.active_overlay = DaveOverlay::None;
        }

        // The newest session is the active one; anchor focus to it.
        self.anchor_focus(id);
        tracing::info!("Spawned agent session {id}");
        Ok(id)
    }

    fn poll_pending_worktree_removal(&mut self) {
        let mut completed = Vec::new();
        self.pending_worktree_removals
            .retain(|p| match p.rx.try_recv() {
                Ok(r) => {
                    completed.push((p.session_id, Ok(r)));
                    false
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    completed.push((
                        p.session_id,
                        Err("worktree removal thread disconnected".to_string()),
                    ));
                    false
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => true,
            });

        for (session_id, result) in completed {
            match result {
                Ok(Ok(())) => self.delete_session(session_id),
                Ok(Err(msg)) | Err(msg) => tracing::error!("failed to remove worktree: {msg}"),
            }
        }
    }

    fn rename_session(&mut self, id: SessionId, new_title: String) {
        let Some(session) = self.session_manager.get_mut(id) else {
            return;
        };
        session.details.custom_title = Some(new_title);
        session.state_dirty = true;
    }

    /// Clear a session: duplicate it (preserving working directory) then delete the original.
    /// This is the canonical "reset" action used by the Clear menu button, Ctrl+Shift+K, and /clear.
    fn clear_session(&mut self, id: SessionId) {
        self.duplicate_session(id);
        self.delete_session(id);
    }

    fn delete_session(&mut self, id: SessionId) {
        self.kill_session_run_processes(id);

        // Snapshot the full session state before deletion so we can publish a
        // tombstone that carries every persisted field — including the owning
        // `hostname`, so a deleted remote session's chip resumes on its owner
        // (see `process_pending_open`), not here. `created_at` is recomputed at
        // publish time (`publish_pending_deletions`). The publish decision fields
        // are the deleted status and the session's own host; a tombstone carries
        // no attention indicator.
        if let Some(session) = self.session_manager.get(id) {
            if let Some(mut state) = session_state_snapshot(
                session,
                session_loader::DELETED_STATUS.to_string(),
                session.details.hostname.clone(),
                0,
            ) {
                state.indicator = None;
                self.pending_deletions.push(state);
            }
        }

        // Deleting the active session keeps your place in the list: the row
        // below takes over, so a run of `dd`s (or Deletes) walks down it.
        // Left to itself the manager falls back to the most recent session,
        // wherever that sits.
        let was_active = self.session_manager.active_id() == Some(id);
        let neighbor = if was_active {
            update::visual_neighbor(&mut self.session_manager, &self.collapse_state, id)
        } else {
            None
        };

        let backend = spec_runner::SessionBackends::new(&self.backends, &self.spec_runners)
            .for_session(self.session_manager.get(id));
        let deleted = update::delete_session(
            &mut self.session_manager,
            &mut self.focus_queue,
            backend,
            &mut self.directory_picker,
            id,
        );

        if !deleted {
            return;
        }
        // Without a row below or above (a collapsed folder, which the scene's
        // map still shows), whichever session the manager fell back to. The
        // scene's selection follows either, so its side panel and its steps
        // never stay on the deleted node.
        let next = neighbor.or_else(|| was_active.then(|| self.session_manager.active_id())?);
        // No focus request: a chord's `dd` still holds the keyboard, and the
        // Delete key never asked for the input either.
        if let Some(next) = next {
            update::switch_session(
                &mut self.session_manager,
                &mut self.scene,
                self.show_scene,
                next,
                update::InputFocus::Leave,
            );
        }
    }

    /// Start a session in `cwd` (on `target_host` when it names another
    /// host): straight away when there is only one row to pick, else
    /// through the backend picker, whose rows are each local agentic backend
    /// (the configured backend when there are none), then each backend
    /// profile, then each built-in agent spec (see [`ui::backend_picker`]).
    fn create_or_pick_backend(&mut self, cwd: PathBuf, target_host: Option<String>) {
        // No agentic backends: the configured backend is the picker's one
        // backend row, beside the specs.
        let configured = [self.model_config.backend];
        let backends: &[BackendType] = if self.available_backends.is_empty() {
            &configured
        } else {
            &self.available_backends
        };
        let remote_target = target_host
            .filter(|host| !host.is_empty())
            .filter(|host| host != &self.hostname);
        // Whether this host can boot a guest, checked once as the picker
        // opens (it stats the runtime on disk). Another host's guests are
        // its own to refuse, so a remote spawn doesn't look here.
        let no_sandbox = match remote_target {
            Some(_) => None,
            None => sandbox::ready().err().map(|why| why.to_string()),
        };
        let specs: Vec<AgentSpec> = self.agent_specs.all();
        let entries = ui::backend_picker::picker_entries(
            backends,
            self.backend_profiles.claude_profiles(),
            &specs,
            no_sandbox.as_deref(),
        );
        tracing::info!(
            "create_or_pick_backend: {} picker rows over backends {:?} target_host={:?}",
            entries.len(),
            self.available_backends,
            remote_target
        );

        let only = match entries.as_slice() {
            [only] => Some(only.choice(0)),
            [] => Some(BackendChoice::plain(self.model_config.backend)),
            _ => None,
        };
        let Some(choice) = only else {
            tracing::info!("several picker rows, showing backend picker");
            self.active_overlay = DaveOverlay::BackendPicker {
                cwd,
                target_host: remote_target,
                entries,
                selected_models: HashMap::new(),
            };
            return;
        };
        tracing::info!("one backend to pick, skipping picker: {:?}", choice.backend);
        if let Some(host) = remote_target.as_deref() {
            self.queue_spawn_command(host, &cwd, choice);
        } else {
            self.create_or_resume_session(cwd, choice);
        }
    }

    /// After a backend is determined, either create a session directly or
    /// show the session picker if there are resumable sessions for this backend.
    fn create_or_resume_session(&mut self, cwd: PathBuf, choice: BackendChoice) {
        // Only Claude has discoverable resumable sessions: in ~/.claude/, or a
        // profile's own config dir when it sets one.
        if choice.backend == BackendType::Claude {
            let config_dir = choice
                .profile
                .as_deref()
                .and_then(|slug| self.backend_profiles.claude(slug))
                .and_then(|p| p.config_dir.as_deref())
                .map(PathBuf::from);
            let resumable = discover_sessions(&cwd, config_dir.as_deref());
            if !resumable.is_empty() {
                tracing::info!(
                    "found {} resumable sessions, showing session picker",
                    resumable.len()
                );
                self.session_picker.open(cwd, config_dir.as_deref());
                self.active_overlay = DaveOverlay::SessionPicker { choice };
                return;
            }
        }
        self.create_session_with_cwd(cwd, choice);
        self.active_overlay = DaveOverlay::None;
    }

    /// Record a user-authored message in the target session.
    ///
    /// This is the one user-send path — the input box's Enter
    /// ([`handle_user_send`](Self::handle_user_send)), spawn commands' first
    /// prompts and opened-by-URI messages all go through it: create a live user
    /// event when possible, append `Message::User` to chat, and update the
    /// session title.
    ///
    /// Returns `true` when the caller should dispatch this session to the
    /// backend immediately.
    pub fn add_user_message_for_session(
        &mut self,
        sid: SessionId,
        host: &HostCtx<'_>,
        user_text: String,
        images: Vec<ImageAttachment>,
    ) -> bool {
        let Some(session) = self.session_manager.get_mut(sid) else {
            return false;
        };

        record_user_message(session, host.ndb, host.sk(), user_text, images);

        // Remote sessions: the event above publishes it to the host; there's no
        // local backend to send it to.
        if session.is_remote() {
            return false;
        }

        // Already dispatched (waiting for or receiving a response): queue it in
        // chat; needs_redispatch_after_stream_end() dispatches it when the
        // current turn finishes.
        if session.is_dispatched() {
            tracing::info!("message queued, will dispatch after current turn");
            return false;
        }

        true
    }

    /// Run the active session's slash popup key step (see
    /// [`slash::popup_keys`]), probing its catalog first, and send the draft
    /// when a key runs a command.
    fn slash_popup_keys(&mut self, app_ctx: &mut AppContext<'_>, egui_ctx: &egui::Context) {
        let Some(sid) = self.session_manager.active_id() else {
            return;
        };
        // A subagent's draft goes to the subagent, which runs no commands.
        if self.session_manager.backing_id(sid) != sid {
            return;
        }
        let Some(session) = self.session_manager.get_mut(sid) else {
            return;
        };
        self.slash_catalogs.poll(session, egui_ctx);
        session.slash.set_catalog(self.slash_catalogs.view(session));
        let outcome = slash::popup_keys(
            &mut session.slash,
            &mut session.input,
            egui_ctx,
            ui::input_id(sid),
        );
        if outcome == Some(slash::SlashOutcome::Run) {
            self.handle_user_send(app_ctx);
        }
    }

    /// Handle a user send action triggered by the ui
    fn handle_user_send(&mut self, app_ctx: &AppContext) {
        self.send_draft(&HostCtx::from_app(app_ctx));
    }

    /// Send the active session's draft: its typed text and staged chips (see
    /// [`ChatSession::take_draft`]), or the command it holds.
    fn send_draft(&mut self, host: &HostCtx<'_>) {
        // A subagent's session runs no backend: its message goes to the
        // parent, which passes it on (see `session::subagent`).
        if let Some(sid) = self.session_manager.active_id() {
            if self.session_manager.backing_id(sid) != sid {
                self.send_to_subagent(sid, host);
                return;
            }
        }
        // `/clear` is Dave's Clear (as Ctrl+Shift+K), never the CLI's: the
        // CLI's moves it to a new session id, and Dave keys the session's
        // events, d-tag and restore on the old one.
        if let Some(session) = self.session_manager.get_active() {
            if session.input.trim() == "/clear" {
                if let Some(id) = self.session_manager.active_id() {
                    if let Some(s) = self.session_manager.get_mut(id) {
                        s.input.clear();
                    }
                    self.clear_session(id);
                }
                return;
            }
        }

        // `/model <value>` records the pick; Codex's is handled here, since
        // its CLI has no slash commands.
        if self
            .session_manager
            .get_active_mut()
            .is_some_and(|session| {
                update::handle_model_command(session, host.ndb, &host.secret_key)
            })
        {
            return;
        }

        // Normal message handling: the draft becomes a user message. This is the
        // same path an opened-by-URI message takes (`deliver_open_message`).
        let Some(sid) = self.session_manager.active_id() else {
            return;
        };
        let Some(session) = self.session_manager.get_mut(sid) else {
            return;
        };
        let user_text = session.take_draft();
        let images = std::mem::take(&mut session.pending_images);
        if self.add_user_message_for_session(sid, host, user_text, images) {
            self.send_user_message_for(sid, host);
        }
    }

    /// Send the draft of the subagent session `sid` to its parent, which
    /// passes it on to the subagent. Nothing is sent when the subagent can't
    /// be messaged now or the draft is blank.
    fn send_to_subagent(&mut self, sid: SessionId, host: &HostCtx<'_>) {
        let Some(message) = self.session_manager.take_subagent_message(sid) else {
            return;
        };
        if self.add_user_message_for_session(message.parent, host, message.text, Vec::new()) {
            self.send_user_message_for(message.parent, host);
        }
    }

    /// Send a message for a specific session by ID
    fn send_user_message_for(&mut self, sid: SessionId, host: &HostCtx<'_>) {
        let busy = self.spec_sessions_streaming(sid);
        let Some(session) = self.session_manager.get_mut(sid) else {
            return;
        };

        let ctx = DispatchCtx {
            host,
            tools: self.tools.clone(),
            session_env: &self.settings.session_env,
            profiles: &self.backend_profiles,
        };

        // A session under an agent spec runs on its spec's runner, whatever
        // backends this host was configured with.
        if session.details.agent_spec.is_some() {
            let deps = spec_runner::SpecDeps {
                specs: &self.agent_specs,
                profiles: &self.backend_profiles,
                host_tools: &self.host_tools,
                ndb: host.ndb,
                sandboxes: &self.sandboxes,
            };
            let fallback = self.backends.for_type(session.backend_type);
            stream_events::dispatch_spec_turn(
                session,
                &mut self.spec_runners,
                &deps,
                busy,
                fallback,
                &ctx,
            );
            return;
        }

        // Only dispatch if we have the backend this session needs.
        // Without this guard, for_type falls back to Remote which
        // immediately disconnects, causing an infinite redispatch loop.
        if !self.backends.runs(session.backend_type) {
            return;
        }
        dispatch_turn(session, self.backends.for_type(session.backend_type), &ctx);
    }

    /// Whether any session on `sid`'s spec runner (the same spec, model and
    /// overrides), `sid` included, is mid-run: its stop lives in that cached
    /// runner, so an edited spec doesn't replace it yet (see
    /// [`spec_runner`]). False for a session under no spec.
    fn spec_sessions_streaming(&self, sid: SessionId) -> bool {
        let Some(want) = self
            .session_manager
            .get(sid)
            .and_then(spec_runner::SessionSpec::of)
        else {
            return false;
        };
        self.session_manager
            .iter()
            .any(|s| spec_runner::SessionSpec::of(s) == Some(want) && s.is_streaming())
    }
}

impl Dave {
    /// Settle every session's notes still on their way into nostrdb
    /// ([`NoteLedger::settle`](note_ledger::NoteLedger::settle)): a note
    /// nostrdb committed is the session's own from now on, and one it never
    /// committed by its deadline is rejected.
    ///
    /// A rejection is logged, and a session at rest reconciles then, since no
    /// poll batch will follow a note that never arrives. While a note is in
    /// flight a wake is scheduled for its deadline, so a rejection settles
    /// even when nothing else wakes Dave. Run once a frame, before the
    /// conversation poll.
    #[profiling::function]
    fn settle_publishes(&mut self, host: &HostCtx<'_>) {
        let now = std::time::Instant::now();
        let mut next_deadline: Option<std::time::Instant> = None;
        for session in self.session_manager.iter_mut() {
            let Some(agentic) = &mut session.agentic else {
                continue;
            };
            let settled = agentic.ledger.settle(host.ndb, now);
            if let Some(deadline) = agentic.ledger.deadline() {
                next_deadline = Some(next_deadline.map_or(deadline, |at| at.min(deadline)));
            }
            if settled.rejected == 0 {
                continue;
            }
            tracing::error!(
                session = session.id,
                rejected = settled.rejected,
                "nostrdb never committed notes this host published; the session reconciles without them"
            );
            reconcile::maybe_reconcile_at_rest(session, host.ndb, &host.author);
        }
        if let Some(at) = next_deadline {
            self.publish_wake
                .schedule(host.waker, at, "dave-publish-wake");
        }
    }
}

impl Drop for Dave {
    fn drop(&mut self) {
        for procs in self.run_processes.values_mut() {
            for child in procs.values_mut() {
                kill_process_tree(child);
            }
        }
        for child in &mut self.pending_reap {
            kill_process_tree(child);
        }
        for runtime in self.pns_local_runtimes.values_mut() {
            runtime.kill_run_processes();
        }
    }
}

/// Whether `kind` is one Dave renders inline and routes clicks for — the
/// kind-31988 session-state event ([`render::AgentiumSessionRenderer`]). The
/// chrome uses this to route a click on an `agentium:` chip to Dave rather than
/// the timeline (mirrors `notedeck_notebook::is_notebook_kind`).
pub fn is_agentium_kind(kind: u32) -> bool {
    kind == session_events::AI_SESSION_STATE_KIND
}

/// Why a Dave that isn't a host ([`Dave::without_host`]) refuses a spawn.
const NOT_A_HOST: &str = "this notedeck serves data only (started by nd, `--serve`) and runs \
     no agents; open notedeck to spawn a session";

impl notedeck::App for Dave {
    fn update(&mut self, ctx: &mut AppContext<'_>) {
        self.drop_idle_transcript_search();

        // Not a host: keep the session cache current and touch nothing that
        // could start, resume or message an agent.
        if !self.host {
            self.pump_session_cache(ctx);
            return;
        }

        // What a spec session's Notedeck toolset picks from, copied again
        // only when the registry changed.
        self.host_tools.refresh(ctx);

        // Reap the microVM guests a crashed notedeck left behind, once, on a
        // task; only a host runs guests, so only a host sweeps.
        self.sandboxes.sweep_at_startup();

        // Copied out up front: the backend dispatches below hand a clone of this
        // to worker tasks, and each of those calls needs it while `ctx` is
        // mut-borrowed elsewhere.
        let waker = ctx.waker;

        // What the per-frame work below needs from the host, built once. It
        // holds its own handle on ndb (a refcount bump) rather than a borrow of
        // `ctx`, which is mut-borrowed between its uses.
        let ndb = ctx.ndb.clone();
        let host = HostCtx::new(&ndb, ctx.accounts.get_selected_account().keypair(), waker);

        // Ensure the background session-restore worker is running (idempotent).
        self.session_restore_loader
            .start(waker.clone(), ctx.ndb.clone());

        // Focus a session whose inline chip was clicked (or that was opened by
        // URI) in another app, then send it the open's message, if any.
        if let Some(opened) = self.process_pending_open(ctx.ndb) {
            self.deliver_open_message(opened, &host);
        }
        self.process_pending_seek(ctx.ndb);
        self.ensure_pns_local_state(ctx);
        // The account's inbound PNS 1080 sync (and its settle signal, read via
        // `ctx.private_sync_settled`) is now owned by the notedeck host, running
        // off-foreground for every app. Dave keeps only its own outbound publish
        // (below) and its local session-state fold.

        // Process pending thread summary requests
        let pending = std::mem::take(&mut self.pending_summaries);
        for note_id in pending {
            if let Some(sid) = self.build_summary_session(ctx.ndb, &note_id) {
                self.send_user_message_for(sid, &host);
            }
        }

        // Poll for external editor completion
        update::poll_editor_job(&mut self.session_manager);

        // Reap killed child processes without blocking the frame
        self.poll_pending_reap();

        // Poll for new session states from PNS-unwrapped relay events
        self.poll_session_state_events(ctx.ndb, ctx.private_sync_settled);

        // Drain background-restored sessions into the manager (a few per frame).
        // Replaying what the poll dropped before a session existed can yield
        // remote user messages, dispatched below with the poll's.
        let restored_user_msgs = self.drain_session_restore(&host);

        // Advance the shared inline-session cache backing `agentium:` chips.
        self.pump_session_cache(ctx);

        // Claim or spawn the sessions the specs' triggers ask for. A spawn
        // lands as a command to this host, which the poll below materializes.
        self.poll_spec_triggers(ctx);

        // Poll for spawn commands targeting this host. A spawn carrying a `prompt`
        // tag returns its new session with the first message already in chat;
        // dispatch it to the backend now (we hold the egui context it needs).
        let spawned_with_prompt = self.poll_session_command_events(ctx);
        for sid in spawned_with_prompt {
            self.send_user_message_for(sid, &host);
        }

        // Poll for live run-config updates from PNS relay
        self.poll_run_config_events(ctx.ndb);

        // And for backend profile and agent spec revisions, which every host of
        // the account shares. Each store polls the account it follows.
        self.backend_profiles.poll(ctx.ndb);
        self.agent_specs.poll(ctx.ndb);

        // Fold remote sessions' inspector snapshots into their Details tab
        self.poll_inspector_snapshots(&host);

        // Settle the notes still on their way into nostrdb first, so a note
        // committed by now is own when the poll below brings its echo.
        self.settle_publishes(&host);

        // Poll for live conversation events on all sessions.
        // Returns user messages from remote clients that need backend dispatch.
        // Only dispatch if the session isn't already streaming a response —
        // the message is already in chat, so it will be included when the
        // current stream finishes and we re-dispatch.
        let mut fan_out_keys: Vec<NoteKey> = Vec::new();
        let remote_user_msgs = self.poll_remote_conversation_events(&host, &mut fan_out_keys);

        // Re-broadcast each freshly-arrived conversation envelope to the account's
        // private relays it hasn't reached yet. This is the outbound half of
        // cross-device sync for conversation events that never passed through
        // dave's own publish queue — chiefly a user message injected by the
        // `agentium` CLI, which publishes only to the local embedded relay. Our
        // own events already ride `pending_relay_events`; the relay dedupes the
        // overlap by event id. `fan_out_unseen_notes` skips notes already seen on
        // each target relay (and the plaintext rumor, via its `is_rumor` guard).
        if !fan_out_keys.is_empty() {
            let private_relays = ctx.accounts.selected_account_private_relays();
            if !private_relays.is_empty() {
                if let Ok(txn) = Transaction::new(ctx.ndb) {
                    let mut api = ctx.remote.publisher_explicit();
                    notedeck::fan_out_unseen_notes(
                        &mut api,
                        ctx.ndb,
                        &txn,
                        &fan_out_keys,
                        &private_relays,
                    );
                }
            }
        }

        for SessionMessage {
            session_id: sid, ..
        } in restored_user_msgs.into_iter().chain(remote_user_msgs)
        {
            let should_dispatch = self
                .session_manager
                .get(sid)
                .is_some_and(|s| s.should_dispatch_remote_message());
            if should_dispatch {
                self.send_user_message_for(sid, &host);
            }
        }

        self.process_archive_conversion(ctx);
        self.poll_pending_message_load(ctx.ndb);

        // Process incoming AI responses for all sessions. Every event these
        // handlers build is ingested locally into nostrdb; the host's
        // private-sync Session fans the freshly-ingested PNS envelopes out to the
        // private relays, so dave keeps no outbound publish queue of its own.
        // App tool calls start here, where the tool registry is: those whose
        // approval allows them now, so a fast one finishes its round in the
        // drain below.
        self.start_app_tool_calls(|call| native_tools::start_app_call(ctx, call));
        let ProcessEventsResult {
            needs_send: sessions_needing_send,
            needs_compact: sessions_needing_compact,
        } = self.process_events(&host);

        // Build permission response events from remote sessions
        self.publish_pending_perm_responses(ctx);

        // Build spawn command events through the engine (needs the selected
        // account's secret from AppContext). The engine ingests each event
        // locally; the host fans it out to the private relays.
        if !self.pending_spawn_commands.is_empty() {
            if let Some(engine) = secret_key_bytes(ctx.accounts.get_selected_account().keypair())
                .and_then(|sk| embedded_engine(ctx.ndb, &sk))
            {
                for cmd in std::mem::take(&mut self.pending_spawn_commands) {
                    if let Err(e) = engine.prepare_spawn_command(
                        &cmd.target_host,
                        &cmd.cwd.to_string_lossy(),
                        cmd.choice.backend.as_str(),
                        &cmd.spawn_options(),
                        &cmd.spawn_id,
                    ) {
                        tracing::warn!("failed to build spawn command: {:?}", e);
                    }
                }
            }
        }

        // Build resume command events (deleted-chip resume of a session on
        // another host) the same way; the engine ingests, the host fans out.
        if !self.pending_resume_commands.is_empty() {
            if let Some(engine) = secret_key_bytes(ctx.accounts.get_selected_account().keypair())
                .and_then(|sk| embedded_engine(ctx.ndb, &sk))
            {
                for cmd in std::mem::take(&mut self.pending_resume_commands) {
                    if let Err(e) = engine.prepare_resume_command(
                        &cmd.target_host,
                        &cmd.cwd.to_string_lossy(),
                        cmd.backend.as_str(),
                        &cmd.spawn_id,
                        &cmd.target_session_id,
                        &cmd.cli_session_id,
                    ) {
                        tracing::warn!("failed to build resume command: {:?}", e);
                    }
                }
            }
        }

        // Build permission mode command events for remote sessions
        self.publish_pending_mode_commands(ctx);

        // Build interrupt command events for remote sessions
        self.publish_pending_interrupt_commands(ctx);

        // Poll for remote conversation actions (permission responses, commands).
        self.apply_remote_conversation_actions(ctx.ndb, waker);

        // Poll git status for local agentic sessions
        for session in self.session_manager.iter_mut() {
            if session.is_remote() {
                continue;
            }
            if let Some(agentic) = &mut session.agentic {
                agentic.git_status.poll();
                agentic.git_status.maybe_auto_refresh();
            }
        }

        // Expire pending placeholder sessions that timed out
        loop {
            let expired = self.session_manager.iter().find_map(|s| {
                s.pending_created_at
                    .filter(|t| t.elapsed().as_secs_f64() > PENDING_SESSION_TIMEOUT_SECS)
                    .map(|_| s.id)
            });
            if let Some(id) = expired {
                tracing::warn!("pending session {} timed out, removing", id);
                let backend = spec_runner::SessionBackends::new(&self.backends, &self.spec_runners)
                    .for_session(self.session_manager.get(id));
                update::delete_session(
                    &mut self.session_manager,
                    &mut self.focus_queue,
                    backend,
                    &mut self.directory_picker,
                    id,
                );
            } else {
                break;
            }
        }

        // Rebuild the virtual sessions of subagents whose rows moved.
        self.session_manager.sync_subagent_sessions();

        // Update all session statuses after processing events, publishing the
        // responses of any permissions the runtime allowlist just resolved
        publish::update_statuses_and_publish_auto_resolved(
            &mut self.session_manager,
            host.ndb,
            host.sk(),
        );

        // Publish kind-31988 state events for sessions whose status changed
        self.publish_dirty_session_states(ctx);

        // Publish kind-31990 inspector snapshots for sessions whose Details moved
        self.publish_inspector_snapshots(&host);

        // Reap finished run processes and compute the set of still-running
        // session IDs in a single pass. The cached set is read by the UI layer
        // so we avoid redundant try_wait() syscalls during rendering.
        self.reap_run_processes();

        // Complete async worktree removal and delete session on success
        self.poll_pending_worktree_removal();

        // Publish "deleted" state events for recently deleted sessions
        self.publish_pending_deletions(ctx);

        // Update focus queue from persisted indicator field
        let indicator_iter = self.session_manager.iter().map(|s| (s.id, s.indicator));
        let queue_update = self.focus_queue.update_from_indicators(indicator_iter);

        // Vibrate on Android whenever a session transitions to NeedsInput
        if queue_update.new_needs_input {
            notedeck::platform::try_vibrate();
        }

        // Transition to Pending on queue changes so auto-steal retries
        // across frames if temporarily suppressed (e.g. user is typing).
        if queue_update.changed && self.auto_steal.is_enabled() {
            self.auto_steal = focus_queue::AutoStealState::Pending;
        }

        // Run auto-steal when pending.  Transitions back to Idle once
        // the steal logic executes (even if no switch was needed).
        // Stays Pending while the user is typing or holding modifier keys
        // so it retries next frame.
        //
        // The whole thing is about which session the *window* shows, so it needs
        // one: it reads held modifiers and raises the app. With no window
        // (`--headless`) there is nothing to focus and no keyboard to suppress
        // it, so the request stays Pending — a display that appears later can
        // still honour it — and nothing else here depends on it clearing.
        if let (focus_queue::AutoStealState::Pending, Some(egui_ctx)) = (self.auto_steal, ctx.egui)
        {
            let user_is_typing = self
                .session_manager
                .get_active()
                .is_some_and(|s| !s.input.is_empty());

            // Suppress while modifier keys are held so a chord like
            // ctrl-shift-k (reset session) can't be hijacked by a
            // last-second auto-switch onto the wrong session.
            let holding_modifiers = egui_ctx.input(|i| i.modifiers.any());

            if !user_is_typing && !holding_modifiers {
                let stole_focus = update::process_auto_steal_focus(
                    &mut self.session_manager,
                    &mut self.focus_queue,
                    &self.collapse_state,
                    &mut self.scene,
                    self.show_scene,
                    true,
                    &mut self.home_session,
                );

                if stole_focus {
                    notedeck_ui::activate_app(egui_ctx);
                }

                self.auto_steal = focus_queue::AutoStealState::Idle;
            }
        }

        // Send continuation messages for all sessions that have queued messages
        for session_id in sessions_needing_send {
            tracing::info!(
                "Session {}: dispatching queued message via send_user_message_for",
                session_id
            );
            self.send_user_message_for(session_id, &host);
        }

        // Dispatch compact queries for sessions in compact-and-proceed flow
        for session_id in sessions_needing_compact {
            dispatch_compact_for_session(
                &mut self.session_manager,
                spec_runner::SessionBackends::new(&self.backends, &self.spec_runners),
                session_id,
                waker,
            );
        }
    }

    fn render(&mut self, ctx: &mut AppContext<'_>, ui: &mut egui::Ui) -> AppResponse {
        ui::own_item_spacing(ui);
        // The slash popup takes its keys first: while it is open, Ctrl+N/P
        // move its selection rather than the focus queue, and Esc closes it
        // rather than entering normal mode.
        self.slash_popup_keys(ctx, ui.ctx());
        let mut app_action: Option<AppAction> = self.process_keybindings(ui.ctx());

        // Check if we should send a desktop notification (when unfocused and NeedsInput)
        self.notification_state
            .maybe_notify(ui.ctx(), &self.focus_queue, &self.session_manager);

        if let Some(action) = self.ui(ctx, ui).action {
            if let Some(returned_action) = self.handle_ui_action(action, ctx, ui) {
                app_action = Some(returned_action);
            }
        }

        AppResponse::action(app_action)
    }

    /// Dave draws itself whatever the entry; a subagent entry that just
    /// became the top opens its session first (see [`nav`]).
    fn render_nav(
        &mut self,
        ctx: &mut AppContext<'_>,
        ui: &mut egui::Ui,
        token: &std::rc::Rc<dyn std::any::Any>,
    ) -> AppResponse {
        self.seed_from_route(token);
        self.render(ctx, ui)
    }

    /// A subagent entry reads as the subagent's session title.
    fn nav_title(&self, token: &std::rc::Rc<dyn std::any::Any>) -> Option<String> {
        self.route_title(token)
    }

    /// A popped subagent entry returns to its parent's chat.
    fn cleanup_nav(&mut self, _ctx: &mut AppContext<'_>, token: &std::rc::Rc<dyn std::any::Any>) {
        self.leave_route(token);
    }

    /// The agentium read tools, over nostrdb alone (see [`data_tools`]).
    fn tools(&self) -> Vec<notedeck::RegisteredTool> {
        data_tools::tools()
    }

    /// Its tools are `agentium`'s to an agent spec, as they are to `nd`.
    fn tool_app(&self) -> Option<&'static str> {
        Some("agentium")
    }

    /// The normal-mode chord's actions, by name (see [`ui_tools`]).
    fn ui_tools(&self) -> Vec<notedeck::ToolSpec> {
        let mut specs = ui_tools::DaveUiTool::specs();
        specs.push(ui_tools::session_issue_spec());
        specs.push(ui_tools::spawn_session_spec());
        specs
    }

    /// Run a UI tool now, the way its chord key would. Dave's dispatch needs
    /// the window's egui context (folds and the rename field live in its
    /// memory), so headless there is nothing to run against.
    fn call_ui_tool(
        &mut self,
        ctx: &mut AppContext<'_>,
        name: &str,
        args: &serde_json::Value,
    ) -> notedeck::ToolOutcome {
        // Reading the session's issue needs no window, and acts on nothing.
        if name == ui_tools::SESSION_ISSUE {
            return match self.active_issue() {
                Some(issue) => notedeck::ToolOutcome::Data(serde_json::json!({ "issue": issue })),
                None => notedeck::ToolOutcome::Error("the active session has no issue".to_owned()),
            };
        }
        // Spawning needs no window either: `--headless` serves it, unless
        // this Dave is no host to run the session.
        if name == ui_tools::SPAWN_SESSION {
            if !self.host {
                return notedeck::ToolOutcome::Error(NOT_A_HOST.to_owned());
            }
            return match ui_tools::spawn_session_cwd(args).and_then(|cwd| self.spawn_session(cwd)) {
                Ok(id) => notedeck::ToolOutcome::Data(serde_json::json!({ "session_id": id })),
                Err(err) => notedeck::ToolOutcome::Error(err),
            };
        }
        let Some(egui_ctx) = ctx.egui else {
            return notedeck::ToolOutcome::Error(format!("'{name}' needs a window"));
        };
        self.run_ui_tool(name, args, egui_ctx)
    }

    /// `dave_session_issue` whenever the active session has an issue, in any
    /// mode; the others as [`ui_tools::available`] says.
    fn ui_tool_available(&self, name: &str) -> bool {
        if name == ui_tools::SESSION_ISSUE {
            return self.active_issue().is_some();
        }
        if name == ui_tools::SPAWN_SESSION {
            return self.host;
        }
        ui_tools::DaveUiTool::from_name(name)
            .is_some_and(|tool| ui_tools::available(tool, self.normal_view()))
    }

    /// Normal mode's scopes, by pane; none in insert mode or under an overlay
    /// (see [`ui_tools::key_scopes`]).
    fn key_scopes(&self) -> &'static [&'static str] {
        ui_tools::key_scopes(self.normal_view())
    }

    /// The active session, its pane, block cursor and tab (see [`jump`]).
    fn jump_location(&self) -> Option<notedeck::JumpLocation> {
        self.jump_location_token()
    }

    /// Back to a session and the spot in it a jump left (see [`jump`]).
    fn restore_jump(&mut self, _ctx: &mut AppContext<'_>, location: &dyn notedeck::JumpTarget) {
        self.restore_jump_token(location);
    }

    fn tab_notifications(&self, _ctx: &AppContext<'_>) -> notedeck::TabNotifications {
        notedeck::TabNotifications::count(self.focus_queue.needs_input_count() as u32)
    }

    /// The account's sessions for the chrome's Cmd-K bar (see [`search`]): by
    /// title, reference and spawning issue, and by the title of what a title
    /// or issue references, on every host, read off the shared session fold
    /// the inline chips read. While that fold is still seeding on its worker
    /// the answer is pending, so the bar asks again.
    ///
    /// Beside them, Dave offers to search the sessions' transcripts, which
    /// the bar asks in a [scope](notedeck::SearchQuery::scope) of its own,
    /// answered on a worker (see [`transcript_search`]).
    fn search(
        &mut self,
        ctx: &mut AppContext<'_>,
        query: &notedeck::SearchQuery<'_>,
        out: &mut notedeck::SearchHits,
    ) {
        if query.scope.is_some() {
            self.search_transcripts(ctx, query, out);
            return;
        }
        // Asked outside the scope: the user left it.
        self.transcript_search = None;
        out.offer(transcript_search::offer(ctx.i18n, query.text));

        let author = *ctx.accounts.selected_account_pubkey();
        let Ok(txn) = Transaction::new(ctx.ndb) else {
            return;
        };
        self.refresh_search_titles(ctx, &txn, author);
        let mut cache = self.session_cache.borrow_mut();
        // A pasted `agentium:<word-id>` or bare word-id names one session; the
        // fold's word-id index finds it without hashing every session's id.
        let words = agentium_core::wordid::parse_ref(query.text).unwrap_or(query.text);
        let by_word_id = cache.resolve_wordid(ctx.ndb, &txn, &author, words);
        let answered = cache.with_sessions(ctx.ndb, &txn, &author, |sessions| {
            search::search(
                sessions,
                query,
                by_word_id,
                &self.session_manager.card_titles,
                out,
            )
        });
        if answered.is_none() {
            out.set_pending();
        }
    }

    /// Contribute the `agentium:<word-id>` reference parser so a session reference
    /// written inline in any note/comment/Dave-chat resolves to the session's
    /// current kind-31988 state event (drawn by the session renderer). Shares the
    /// app's one [`AgentiumSessionCache`](session_cache::AgentiumSessionCache) — cloning
    /// the `Rc` in — so a session referenced by word id resolves off the same
    /// realtime-pumped session fold the foreground reads, and a live update is
    /// reflected in the resolution.
    fn reference_parsers(&self) -> Vec<Box<dyn notedeck::ReferenceParser>> {
        vec![Box::new(reference::AgentiumRefParser::new(
            self.session_cache.clone(),
        ))]
    }

    /// Contribute the session (kind 31988) renderer, so an `agentium:<word-id>` (or
    /// `nostr:`) reference to a session draws a live chip/card of its current
    /// title/status. Shares the app's one
    /// [`AgentiumSessionCache`](session_cache::AgentiumSessionCache) (cloned in, like
    /// headway's issue renderer), so a session referenced by word id folds the same
    /// realtime session state the foreground UI and the reference parser read — a
    /// live status update shows on the chip, not just the open session.
    fn kind_renderers(&self) -> Vec<Box<dyn notedeck::KindRenderer>> {
        vec![Box::new(render::AgentiumSessionRenderer::new(
            self.session_cache.clone(),
        ))]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AiMode;
    pub(crate) use crate::test_support::{
        test_config, test_dave, test_secret_key, TestDave, TestParts,
    };

    use notedeck::timed_serializer::TimedSerializer;
    use std::path::PathBuf;
    use std::time::Duration;
    use tempfile::TempDir;

    /// Sending a local session's draft with path chips staged: the chips
    /// are cleared, and the user message, in the chat and as handed to the
    /// backend, carries the attached-files block under the typed text.
    #[test]
    fn sending_takes_the_path_chips_into_the_message() {
        use crate::test_support::RecordingBackend;

        let mut test = TestDave::new();
        let [sid] = test.add_sessions(["/tmp/chips"], BackendType::Claude);
        let recorder = RecordingBackend::new();
        let log = recorder.log();
        test.dave
            .backends
            .insert(BackendType::Claude, Box::new(recorder));
        let session = test.session_mut(sid);
        session.input = "what is this crash?".into();
        let shot = crate::test_support::host_abs("/tmp/shot.png");
        let log_file = crate::test_support::host_abs("/var/log/app.log");
        assert!(session.attach_path(shot.clone()));
        assert!(session.attach_path(log_file.clone()));

        let parts = test.parts();
        parts.dave.send_draft(&parts.host);

        let expected = format!(
            "what is this crash?\n\nAttached files:\n- {}\n- {}",
            shot.display(),
            log_file.display()
        );
        let expected = expected.as_str();
        let session = test.session_mut(sid);
        assert!(session.pending_paths.is_empty(), "the chips are cleared");
        assert!(session.input.is_empty());
        let Some(Message::User(sent)) = session.chat.last() else {
            panic!("the draft becomes a user message");
        };
        assert_eq!(sent.text, expected);
        let turns = log.turns();
        assert_eq!(turns.len(), 1, "the message is dispatched");
        assert_eq!(turns[0].last_user.as_deref(), Some(expected));
    }

    /// A lone Claude backend plus one profile is two picker rows, so the
    /// picker shows instead of starting plain Claude; picking the profile row
    /// starts a session under the profile on its default model.
    #[test]
    fn picking_a_profile_row_starts_a_session_under_it() {
        let mut test = TestDave::new();
        let mut hydra = agentium_core::config::BackendProfile::new("hydra", "Hydra");
        hydra.models = vec!["glm-5.3-flash".into(), "qwen3.8-flash-next".into()];
        hydra.default_model = Some("glm-5.3-flash".into());
        test.dave.available_backends = vec![BackendType::Claude];
        test.dave.backend_profiles =
            crate::backend_profiles::BackendProfiles::from_profiles([hydra]);
        // No transcripts here, so the session picker doesn't step in.
        let cwd = TempDir::new().unwrap();

        test.dave
            .create_or_pick_backend(cwd.path().to_path_buf(), None);
        let DaveOverlay::BackendPicker { entries, .. } =
            std::mem::take(&mut test.dave.active_overlay)
        else {
            panic!("a lone Claude plus a profile shows the picker");
        };
        assert_eq!(
            entries.len(),
            2 + agentium_core::agent_spec::builtin::SLUGS.len()
        );

        test.dave
            .create_or_resume_session(cwd.path().to_path_buf(), entries[1].choice(0));
        let session = test.dave.session_manager.get_active().unwrap();
        assert_eq!(session.backend_type, BackendType::Claude);
        assert_eq!(session.details.profile.as_deref(), Some("hydra"));
        assert_eq!(
            session.details.requested_model.as_deref(),
            Some("glm-5.3-flash")
        );
    }

    /// Each built-in spec is a picker row, so even a lone Claude shows the
    /// picker; picking the butler's row starts a native-loop session under
    /// the butler, which its first dispatch runs on the spec's runner.
    #[test]
    fn picking_a_spec_row_starts_a_session_under_it() {
        let mut test = TestDave::new();
        test.dave.available_backends = vec![BackendType::Claude];
        let cwd = TempDir::new().unwrap();

        test.dave
            .create_or_pick_backend(cwd.path().to_path_buf(), None);
        let DaveOverlay::BackendPicker { entries, .. } =
            std::mem::take(&mut test.dave.active_overlay)
        else {
            panic!("a lone Claude plus the built-in specs shows the picker");
        };
        let butler = entries
            .iter()
            .find(|e| e.key.spec.as_deref() == Some("butler"))
            .expect("the butler has a row");

        test.dave
            .create_or_resume_session(cwd.path().to_path_buf(), butler.choice(0));
        assert!(matches!(test.dave.active_overlay, DaveOverlay::None));
        let session = test.dave.session_manager.get_active().unwrap();
        assert_eq!(session.backend_type, BackendType::OpenAI);
        assert_eq!(session.details.agent_spec.as_deref(), Some("butler"));
        assert_eq!(session.details.profile, None);
    }

    #[test]
    fn new_session_routes_by_capability_and_hosts() {
        // Thin client (no local agentic backend, AiMode::Chat): start a local
        // chat directly until remote hosts exist, then ask which kind — this is
        // the Android bug, which previously always created a local chat.
        assert_eq!(
            route_new_session(AiMode::Chat, false),
            NewSessionRoute::Chat
        );
        assert_eq!(
            route_new_session(AiMode::Chat, true),
            NewSessionRoute::ChooseKind
        );
        // Locally agentic (desktop): local directory picker until remote hosts
        // exist, then the host picker. Unchanged by this fix.
        assert_eq!(
            route_new_session(AiMode::Agentic, false),
            NewSessionRoute::LocalDirectoryPicker
        );
        assert_eq!(
            route_new_session(AiMode::Agentic, true),
            NewSessionRoute::HostPicker
        );
    }

    /// Deleting a session must carry its `cli_session_id`, `custom_title`,
    /// `spawn_id`, and owning `hostname` into the tombstone. The fat kind-31988
    /// note republishes wholesale on every status change, so the winning
    /// (deleted) revision built from a lossy snapshot would strand the backend
    /// `--resume` id, silently lose a user rename, and — by restamping the
    /// tombstone with *this* machine's hostname — make a deleted remote
    /// session's chip resume locally instead of on its owning host. Regression
    /// guard for the fat-note carry-forward hazard.
    #[test]
    fn delete_carries_resume_id_title_and_spawn_into_tombstone() {
        let mut test = TestDave::new();
        let dave = &mut test.dave;

        let sid = dave.session_manager.new_resumed_session(
            PathBuf::from("/tmp/proj"),
            "cli-xyz".to_string(), // the real CLI --resume id
            "A Session".to_string(),
            AiMode::Agentic,
            BackendType::Remote,
        );
        // The fields the tombstone used to drop.
        let session = dave.session_manager.get_mut(sid).unwrap();
        session.details.custom_title = Some("Renamed".to_string());
        session.spawn_id = Some("spawn-1".to_string());
        // A session owned by another host: its tombstone must keep that host, or
        // clicking the deleted chip would revive it here instead of resuming it
        // on its owner (see `process_pending_open`).
        session.details.hostname = "other-host".to_string();
        // Set an indicator so clearing it is observable: the fixture never had
        // one, so the snapshot already yielded `None` and the delete path's
        // `state.indicator = None` could be removed unnoticed.
        session.indicator = Some(focus_queue::FocusPriority::NeedsInput);

        dave.delete_session(sid);

        assert_eq!(dave.pending_deletions.len(), 1);
        let tomb = &dave.pending_deletions[0];
        assert_eq!(
            tomb.status,
            session_loader::DELETED_STATUS,
            "the snapshot is stamped as a tombstone"
        );
        assert_eq!(
            tomb.indicator, None,
            "a tombstone carries no attention indicator"
        );
        assert_eq!(
            tomb.cli_session_id.as_deref(),
            Some("cli-xyz"),
            "the backend --resume id must survive the tombstone"
        );
        assert_eq!(
            tomb.hostname, "other-host",
            "the owning host must survive the tombstone so a remote chip resumes remotely"
        );
        assert_eq!(
            tomb.custom_title.as_deref(),
            Some("Renamed"),
            "a user rename must survive the tombstone"
        );
        assert_eq!(
            tomb.spawn_id.as_deref(),
            Some("spawn-1"),
            "the spawn linkage must survive the tombstone"
        );
    }

    /// Deleting the active session keeps your place in the list: the row below
    /// takes over, or the row above when it was the last. A run of `dd`s used
    /// to bounce to the most recent session instead, wherever it sat.
    #[test]
    fn deleting_the_active_session_lands_on_its_list_neighbour() {
        let mut test = TestDave::new();
        test.add_sessions(
            ["/tmp/a", "/tmp/b", "/tmp/c", "/tmp/d"],
            BackendType::Remote,
        );
        let dave = &mut test.dave;
        let rows = dave.session_manager.visual_order(&dave.collapse_state);
        let [first, second, third, last] = rows[..] else {
            panic!("four rows, got {rows:?}");
        };
        // Make the top row the most recent, so falling back to recency would
        // land somewhere other than the neighbour.
        dave.session_manager.touch(first);
        assert_eq!(
            dave.session_manager.visual_order(&dave.collapse_state),
            rows,
            "touching a session doesn't reorder the list"
        );

        dave.session_manager.switch_to(second);
        dave.delete_session(second);
        assert_eq!(dave.session_manager.active_id(), Some(third), "row below");

        dave.session_manager.switch_to(last);
        dave.delete_session(last);
        assert_eq!(
            dave.session_manager.active_id(),
            Some(third),
            "the last row falls back to the row above"
        );
        assert!(
            !dave.session_manager.get(third).unwrap().focus_requested,
            "a delete doesn't pull focus into the input"
        );
    }

    #[test]
    fn collapse_state_persists_across_restart() {
        let base_dir = TempDir::new().unwrap();
        let data_path = DataPath::new(base_dir.path());

        let mut dave = test_dave(&data_path);
        dave.collapse_serializer = TimedSerializer::new(
            &data_path,
            DataPathType::Setting,
            "collapse_state.json".to_owned(),
        )
        .with_delay(Duration::ZERO);

        dave.toggle_host_collapse("remote-a");
        dave.toggle_cwd_collapse("remote-b", std::path::Path::new("/srv/api"));

        let persisted = dave
            .collapse_serializer
            .get_item()
            .expect("collapse state should be persisted");
        assert!(persisted.is_host_collapsed("remote-a"));
        assert!(persisted.is_cwd_collapsed("remote-b", std::path::Path::new("/srv/api")));

        drop(dave);

        let restored = test_dave(&data_path);
        assert!(restored.collapse_state.is_host_collapsed("remote-a"));
        assert!(restored
            .collapse_state
            .is_cwd_collapsed("remote-b", std::path::Path::new("/srv/api")));
    }

    #[test]
    fn invalid_collapse_state_file_falls_back_to_default() {
        let base_dir = TempDir::new().unwrap();
        let data_path = DataPath::new(base_dir.path());
        let settings_dir = data_path.path(DataPathType::Setting);
        std::fs::create_dir_all(&settings_dir).expect("settings dir should be created");
        std::fs::write(settings_dir.join("collapse_state.json"), "{not valid json")
            .expect("invalid collapse state should be written");

        let mut restored = test_dave(&data_path);

        assert!(
            !restored.collapse_state.is_host_collapsed("remote-a"),
            "invalid saved state should fall back to a clean default"
        );

        // A clean default is also what you get if persistence is never read at
        // all, so that assertion alone can't tell the two apart. What makes the
        // fallback meaningful is that the corrupt file doesn't wedge later
        // saves: toggle, restart, and the toggle must come back.
        restored.collapse_serializer = TimedSerializer::new(
            &data_path,
            DataPathType::Setting,
            "collapse_state.json".to_owned(),
        )
        .with_delay(Duration::ZERO);
        restored.toggle_host_collapse("remote-a");
        drop(restored);

        let reloaded = test_dave(&data_path);
        assert!(
            reloaded.collapse_state.is_host_collapsed("remote-a"),
            "a corrupt file must not wedge saves made after it"
        );
    }

    #[test]
    fn collapse_toggle_rearms_auto_steal_and_persists_current_state() {
        let base_dir = TempDir::new().unwrap();
        let data_path = DataPath::new(base_dir.path());

        let mut dave = test_dave(&data_path);
        dave.collapse_serializer = TimedSerializer::new(
            &data_path,
            DataPathType::Setting,
            "collapse_state.json".to_owned(),
        )
        .with_delay(Duration::ZERO);
        dave.auto_steal = focus_queue::AutoStealState::Idle;
        dave.focus_queue
            .enqueue(42, focus_queue::FocusPriority::NeedsInput);

        dave.toggle_host_collapse("remote-a");

        assert_eq!(dave.auto_steal, focus_queue::AutoStealState::Pending);
        let persisted = dave
            .collapse_serializer
            .get_item()
            .expect("collapse state should be saved");
        assert!(persisted.is_host_collapsed("remote-a"));

        dave.toggle_cwd_collapse("remote-a", std::path::Path::new("/srv/api"));

        let persisted = dave
            .collapse_serializer
            .get_item()
            .expect("collapse state should stay saved");
        assert!(persisted.is_host_collapsed("remote-a"));
        assert!(persisted.is_cwd_collapsed("remote-a", std::path::Path::new("/srv/api")));
    }
}
