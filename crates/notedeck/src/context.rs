use crate::{
    account::accounts::Accounts, frame_history::FrameHistory, i18n::Localization,
    nip05::Nip05Cache, sound::SoundManager, wallet::GlobalWallet, zaps::ZapVerifier, zaps::Zaps,
    Args, DataPath, Images, JobPool, MediaJobs, NoteCache, RemoteApi, SettingsHandler, UnknownIds,
};
use egui_winit::clipboard::Clipboard;
use nostrdb_net::Pubkey;

use nostrdb::{Ndb, Transaction};

#[cfg(target_os = "android")]
use android_activity::AndroidApp;
use egui::{Pos2, Rect};
// TODO: make this interface more sandboxed

pub struct AppContext<'a> {
    pub ndb: &'a mut Ndb,
    pub img_cache: &'a mut Images,
    pub unknown_ids: &'a mut UnknownIds,
    /// Relay/outbox transport APIs (scoped subs, oneshot, publish, relay inspect).
    pub remote: RemoteApi<'a>,
    pub note_cache: &'a mut NoteCache,
    pub accounts: &'a mut Accounts,
    /// Whether the host's account-wide private-note (PNS kind-1080) sync has
    /// settled — see [`HostPrivateSync`](crate::HostPrivateSync). `true` when
    /// local-only (no private relay) or once the initial NIP-77 history backfill
    /// has reconciled; `false` in the window between (re)declaring the account's
    /// private subscription and its settle. Apps gate work that must not act on a
    /// mid-sync view on this (e.g. dave defers materializing discovered sessions
    /// until it holds, so a `create` whose newer `deleted` revision is still in
    /// flight does not resurrect an already-deleted session).
    pub private_sync_settled: bool,
    pub global_wallet: &'a mut GlobalWallet,
    pub path: &'a DataPath,
    pub args: &'a Args,
    pub settings: &'a mut SettingsHandler,
    pub clipboard: &'a mut Clipboard,
    pub zaps: &'a mut Zaps,
    pub zap_verifier: &'a mut ZapVerifier,
    pub frame_history: &'a mut FrameHistory,
    pub job_pool: &'a mut JobPool,
    pub media_jobs: &'a mut MediaJobs,
    pub nip05_cache: &'a mut Nip05Cache,
    /// Prebuilt `egui::Style` variants — see [`StyleCache`](crate::StyleCache).
    /// UI code that wants a tweaked spacing goes through this instead of
    /// `ui.spacing_mut()`, which deep-clones the whole `Style`.
    pub style_cache: &'a mut crate::StyleCache,
    /// Localized relative timestamps memoised per time bucket — see
    /// [`RelativeTimeCache`](crate::RelativeTimeCache). Per-frame callers use
    /// this instead of [`time_ago_since`](crate::time_ago_since), which
    /// re-formats through Fluent on every call.
    pub time_cache: &'a mut crate::RelativeTimeCache,
    pub i18n: &'a mut Localization,
    pub sound: &'a SoundManager,
    /// Read-only, app-contributed registries for this frame (inline kind
    /// renderers, agent tools). One shared `&'a` handle so a caller can copy it
    /// out before taking a disjoint `&mut self` reborrow such as
    /// [`note_context`](AppContext::note_context) or
    /// [`tool_context`](AppContext::tool_context).
    pub registries: &'a crate::AppRegistries,
    /// Actions raised imperatively this frame (e.g. by a clicked inline
    /// [`KindRenderer`](crate::KindRenderer) widget) for the shell to route after
    /// `render`. Push via [`AppActionQueue::push`](crate::AppActionQueue::push).
    pub app_actions: &'a mut crate::AppActionQueue,
    /// Frame-local navigation request queue. Apps enqueue pushes/replaces/back/
    /// forward here (never touching the real stack); the chrome drains it after
    /// render and applies each request to its global
    /// [`NavStack`](crate::NavStack). See [`Navigator`](crate::Navigator).
    pub navigator: &'a mut crate::Navigator,
    /// SNS channels an app wants the host to sync. An app that owns a channel with
    /// no kind-1082 key-share to discover it from — e.g. the notebook's derived
    /// team-of-one vault — registers its root here each frame via
    /// [`register_team_root`](AppContext::register_team_root); the host's
    /// [`HostPrivateSync`](crate::HostPrivateSync) unions these onto its key-share
    /// roster and owns both directions of the wire from there.
    pub private_channels: &'a mut crate::PrivateChannels,
    /// The host's event bus: what the registered
    /// [`EventSource`](crate::EventSource)s (and, later, the nd socket) have
    /// emitted for the selected account. Its one consumer, Dave, takes them
    /// with [`drain`](crate::EventBus::drain) each update; nobody else should,
    /// since a drained event is gone. See [`events`](crate::events).
    pub events: &'a mut crate::EventBus,
    /// How this app asks the host for another pass — `request_repaint` in the
    /// GUI, a run-loop signal headless. Call [`wake`](AppContext::wake) from an
    /// `update` path that has just produced something to show, and clone it into
    /// a worker or spawned task that will produce something later. Always
    /// present: a host that cannot be woken would sit on completed work.
    pub waker: &'a crate::Waker,
    /// This host's egui context, or `None` when it has no display at all — a
    /// `--headless` run.
    ///
    /// Only for what genuinely needs a window: reading input, the screen rect, a
    /// viewport command, a *delayed* repaint for an animation. To ask for
    /// another pass use [`wake`](AppContext::wake), which always works; to draw,
    /// use the `ui.ctx()` that `render` is given. A `None` here means there is
    /// no window to read, command or animate, so the right response is to skip
    /// the work rather than to fabricate a default.
    pub egui: Option<&'a egui::Context>,
    /// The host's shared 3D renderer, or `None` when the window has no wgpu
    /// backend (headless, glow, most tests). See [`Renderer3d`](crate::Renderer3d).
    pub renderer3d: Option<&'a crate::Renderer3d>,

    #[cfg(target_os = "android")]
    pub android: AndroidApp,
}

#[derive(Debug, Clone)]
pub enum SoftKeyboardContext {
    Virtual,
    Platform { ppp: f32 },
}

impl SoftKeyboardContext {
    pub fn platform(context: &egui::Context) -> Self {
        Self::Platform {
            ppp: context.pixels_per_point(),
        }
    }
}

impl<'a> AppContext<'a> {
    /// Ask the host for another pass, because this app has something new to
    /// show. Shorthand for `self.waker.wake()`; clone [`waker`](Self::waker)
    /// itself for anything that outlives this frame.
    pub fn wake(&self) {
        self.waker.wake();
    }

    /// Ask the host to sync the SNS channel identified by `root`: register it with
    /// nostrdb (so its kind-1081 envelopes auto-unwrap), pull it inbound, and fan
    /// its locally-authored envelopes outbound — the app never touches the wire.
    /// For a channel with no kind-1082 key-share to discover it from (the
    /// notebook's derived team-of-one vault); call each frame the channel is live.
    /// Idempotent.
    pub fn register_team_root(&mut self, root: [u8; 32]) {
        self.private_channels.register_team_root(root);
    }

    /// Borrow the note-rendering dependencies as a [`NoteContext`], for code
    /// that wants to draw notes with notedeck_ui widgets (e.g. `NoteView`).
    ///
    /// This reborrows the relevant fields of the context, so the returned
    /// `NoteContext` holds a mutable borrow of `self` for its lifetime — drop it
    /// before touching other `AppContext` fields. Fields not part of
    /// `NoteContext` (e.g. `registries`) should be copied/read out first.
    pub fn note_context(&mut self) -> crate::NoteContext<'_> {
        crate::NoteContext {
            ndb: self.ndb,
            accounts: self.accounts,
            global_wallet: self.global_wallet,
            img_cache: self.img_cache,
            note_cache: self.note_cache,
            zaps: self.zaps,
            jobs: self.media_jobs.sender(),
            unknown_ids: self.unknown_ids,
            nip05_cache: self.nip05_cache,
            style_cache: self.style_cache,
            time_cache: self.time_cache,
            clipboard: self.clipboard,
            i18n: self.i18n,
            sound: self.sound,
            // `registries` is a shared `&'a` borrow and `app_actions` a disjoint
            // field, so both compose with the mut reborrows above.
            registries: self.registries,
            app_actions: self.app_actions,
        }
    }

    /// Borrow the browser state an agent tool executes against as a
    /// [`ToolContext`](crate::ToolContext), for a backend dispatching a
    /// [`ToolCall`](crate::ToolCall). Like [`note_context`](Self::note_context),
    /// this reborrows the relevant fields, so the returned context holds a
    /// mutable borrow of `self` for its lifetime.
    pub fn tool_context(&mut self) -> crate::ToolContext<'_> {
        crate::ToolContext {
            ndb: self.ndb,
            note_cache: self.note_cache,
            accounts: self.accounts,
            remote: Some(self.remote.tool_remote()),
            comment_signer: None,
            path: Some(self.path),
            written: Vec::new(),
        }
    }

    /// Every tool spec available to a backend: the browser's built-in
    /// [`ToolCall`](crate::ToolCall) set followed by the app-contributed data
    /// tools and UI tools. This is the advertise surface (OpenAI `tools`, MCP
    /// `tools/list`); [`call_tool`](Self::call_tool) is the matching dispatch.
    ///
    /// Each spec carries its [`kind`](crate::ToolSpec::kind). An agent backend
    /// should keep only [`ToolKind::Data`](crate::ToolKind) unless it opts in to
    /// driving the UI.
    pub fn tool_specs(&self) -> Vec<crate::ToolSpec> {
        let mut specs = crate::ToolCall::specs();
        specs.extend(self.registries.tools.specs().cloned());
        specs
    }

    /// Dispatch an agent tool by `name` with raw JSON `args`, over a
    /// [`tool_context`](Self::tool_context). Browser
    /// [`ToolCall`](crate::ToolCall)s take precedence over app tools of the same
    /// name; an unknown name yields [`ToolOutcome::Error`](crate::ToolOutcome).
    /// A UI tool can't run here: it yields an
    /// [`Intent`](crate::ToolOutcome::Intent) carrying
    /// [`AppAction::CallTool`](crate::AppAction::CallTool), for the caller to
    /// hand to the shell.
    pub fn call_tool(&mut self, name: &str, args: &serde_json::Value) -> crate::ToolOutcome {
        // Browser tools are privileged and win on a name clash.
        if crate::ToolCall::specs()
            .iter()
            .any(|spec| spec.name() == name)
        {
            return match crate::ToolCall::parse(name, args) {
                Ok(call) => call.call(&mut self.tool_context()),
                Err(err) => crate::ToolOutcome::Error(err),
            };
        }

        // `registries` is a shared `&'a` borrow, so copying the reference out
        // frees `self` to be mut-borrowed by `tool_context()`.
        let tools = &self.registries.tools;
        tools.call(&mut self.tool_context(), name, args)
    }

    /// Dispatch as [`call_tool`](Self::call_tool) does, with an app data
    /// tool's rendered text beside its value (see
    /// [`AppTool::render`](crate::AppTool::render)), for a caller that prints
    /// to a person. A browser tool renders nothing.
    ///
    /// `comment_signer` is the caller's comment key, from the socket: a tool
    /// that [accepts one](crate::ToolSpec::accepts_comment_signer) signs its
    /// comments with it, and every other tool never sees it.
    ///
    /// A [`SlowTool`](crate::SlowTool)'s work is left
    /// [pending](crate::Started::Pending), for the caller to run off the
    /// render loop.
    pub fn start_tool_rendered(
        &mut self,
        name: &str,
        args: &serde_json::Value,
        comment_signer: Option<&nostrdb_net::FullKeypair>,
    ) -> crate::Started {
        if crate::ToolCall::specs()
            .iter()
            .any(|spec| spec.name() == name)
        {
            return crate::Started::Done(self.call_tool(name, args).into());
        }
        let tools = &self.registries.tools;
        let mut cx = self.tool_context();
        cx.comment_signer = comment_signer;
        tools.start_rendered(&mut cx, name, args)
    }

    /// Start the stream of the streaming app tool `name` with `args` (see
    /// [`StreamTool`](crate::StreamTool)), for the caller to spawn with its
    /// subscriber's [`Emitter`](crate::Emitter). A bad argument, or a name
    /// that doesn't stream, fails here, before anything streams.
    pub fn subscribe_tool(
        &mut self,
        name: &str,
        args: &serde_json::Value,
    ) -> Result<crate::StreamJob, String> {
        let tools = &self.registries.tools;
        tools.subscribe(&mut self.tool_context(), name, args)
    }

    pub fn select_account(&mut self, pubkey: &Pubkey) {
        let txn = Transaction::new(self.ndb).expect("txn");
        self.accounts
            .select_account(pubkey, self.ndb, &txn, &mut self.remote);
    }

    pub fn remove_account(&mut self, pubkey: &Pubkey) -> bool {
        self.accounts
            .remove_account(pubkey, self.ndb, &mut self.remote)
    }

    pub fn process_relay_action(&mut self, action: crate::RelayAction) {
        self.accounts
            .process_relay_action(self.ndb, &mut self.remote, action);
    }

    pub fn soft_keyboard_rect(&self, screen_rect: Rect, ctx: SoftKeyboardContext) -> Option<Rect> {
        match ctx {
            SoftKeyboardContext::Virtual => {
                let height = 400.0;
                skb_rect_from_screen_rect(screen_rect, height)
            }

            #[allow(unused_variables)]
            SoftKeyboardContext::Platform { ppp } => {
                #[cfg(target_os = "android")]
                {
                    use android_activity::InsetType;

                    // not sure why I need this, it seems to be consistently off by some amount of
                    // pixels ?
                    let fudge = 0.0;

                    let inset = self.android.get_window_insets(InsetType::Ime);
                    let height = (inset.bottom as f32 / ppp) - fudge;
                    skb_rect_from_screen_rect(screen_rect, height)
                }

                #[cfg(not(target_os = "android"))]
                {
                    None
                }
            }
        }
    }
}

impl Drop for AppContext<'_> {
    fn drop(&mut self) {
        self.remote.flush();
    }
}

#[inline]
fn skb_rect_from_screen_rect(screen_rect: Rect, height: f32) -> Option<Rect> {
    if height == 0.0 {
        return None;
    }
    let min = Pos2::new(0.0, screen_rect.max.y - height);
    Some(Rect::from_min_max(min, screen_rect.max))
}
