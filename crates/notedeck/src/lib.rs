#![deny(clippy::disallowed_methods)]

pub mod abbrev;
mod account;
mod app;
mod args;
pub mod async_loader;
mod author_outbox;
pub mod command;
pub mod contacts;
mod context;
pub mod debouncer;
mod error;
pub mod events;
pub mod filter;
pub mod fonts;
mod frame_history;
pub mod fuzzy;
pub mod highlight;
pub mod i18n;
mod imgcache;
pub mod jobs;
mod jump;
mod keypair_tokens;
pub mod kind_renderer;
pub mod media;
mod muted;
pub mod name;
pub mod nav;
pub mod navigator;
pub mod network;
pub mod nip05;
mod nip51_set;
pub mod note;
mod notecache;
mod oneshot_api;
mod open_uri;
mod options;
mod persist;
pub mod platform;
mod private_sync;
pub mod profile;
pub mod prune;
mod publish;
pub mod realtime_cache;
pub mod reference;
pub mod registries;
mod relay_limits;
mod relay_resolver;
pub mod relayspec;
mod remote_api;
mod remote_data;
mod render3d;
mod result;
mod route;
mod runtime;
mod scoped_subs;
pub mod search;
mod setup;
pub mod sound;
pub mod storage;
mod style;
mod style_cache;
#[cfg(feature = "snapshot-testing")]
pub mod test_harness;
#[cfg(test)]
pub(crate) mod test_util;
pub mod theme;
mod time;
mod timecache;
pub mod timed_serializer;
pub mod tokens;
pub mod tool;
mod tool_remote;
pub mod ui;
mod unknowns;
#[cfg(feature = "auto-update")]
pub mod updater;
mod urls;
mod user_account;
mod waker;
mod wallet;
mod zaps;

#[cfg(test)]
mod test_utils;

pub use account::accounts::{giftwrap_sub_identity, AccountData, Accounts};
pub use account::contacts::{ContactState, IsFollowing};
pub use account::private_relay_set::{
    is_envelope_kind, PrivateRelay, PrivateRelayRole, PrivateRelaySet, PrivateRelayTargets,
};
pub use account::relay::{
    construct_nip65_relays_note, construct_private_relay_list_note, RelayAction,
};
pub use account::FALLBACK_PUBKEY;
pub use app::{
    App, AppAction, AppActionQueue, AppResponse, Notedeck, NotedeckRemoteConfig, ReplyingCall,
    TabNotifications, UiToolAnswer, UiToolPending, UiToolReply,
};
pub use args::{Args, ParsedArgs};
pub use async_loader::{worker_count, AsyncLoader};
pub use command::{CommandAction, CommandItem};
pub use context::{AppContext, SoftKeyboardContext};
pub use enostr::FullHistoryConfig;
pub use enostr::RelayRoutingPreference;
pub use error::{show_one_error_message, Error, FilterError, ZapError};
pub use events::{EventBus, EventSource};
pub use filter::{FilterState, UnifiedSubscription};
pub use fonts::NamedFontFamily;
pub use highlight::{Highlight, HighlightAddress, HighlightSource, HIGHLIGHT_KIND};
pub use i18n::{CacheStats, FluentArgs, FluentValue, LanguageIdentifier, Localization};
pub use imgcache::{
    Animation, GifState, GifStateMap, ImageFrame, Images, LatestTexture, MediaCache,
    MediaCacheType, TextureFrame, TextureState, TexturesCache,
};
pub use jobs::{
    deliver_completed_media_job, run_media_job_pre_action, JobCache, JobPool, MediaJobSender,
    MediaJobs,
};
pub use jump::{JumpLocation, JumpTarget};
pub use kind_renderer::{
    open_on_click, resolve_ref, InlineChrome, Interaction, KindRenderRequest, KindRenderResponse,
    KindRenderer, KindRendererRegistry, Outline, OutlineGroup, Progress, RenderContext,
};
pub use media::{
    update_imeta_blurhashes, ImageMetadata, ImageType, MediaAction, ObfuscationType,
    PixelDimensions, PointDimensions, RenderableMedia,
};
pub use muted::{MuteFun, Muted};
pub use name::NostrName;
pub use nav::{nav_frame, DragResponse, NavFrameResponse, NavStack, NavStackEvent};
pub use navigator::{AppId, NavPass, NavRequest, NavTransition, Navigator, RoutePredicate};
pub use nip05::{Nip05Cache, Nip05Status};
pub use nip51_set::{create_nip51_set, Nip51Set, Nip51SetCache};
pub use note::{
    builder_from_note, construct_people_list_note, contact_list_change, get_p_tags, reaction_note,
    send_mute_event, send_people_list_event, send_report_event, send_unmute_event,
    BroadcastContext, ContextSelection, NoteAction, NoteContext, NoteContextSelection, NoteDetail,
    NoteRef, NoteSender, ReportTarget, ReportType, RootIdError, RootNoteId, RootNoteIdBuf,
    ScrollInfo, SentNote, ZapAction,
};
pub use notecache::{CachedNote, NoteCache};
pub use oneshot_api::OneshotApi;
pub use open_uri::OpenUri;
pub use options::NotedeckOptions;
pub use persist::*;
pub use private_sync::{
    fan_out_event_frame, fan_out_routed_event_frame, fan_out_unseen_notes, write_private_note,
    HostPrivateSync, PrivateChannels, PrivateRelaySync, PrivateWriteError,
};
pub use profile::*;
pub use publish::{AccountsPublishApi, ExplicitPublishApi, PublishApi};
pub use realtime_cache::{FoldedViews, PollResponse, RealtimeCache, RealtimeCacheStats, Reducer};
pub use reference::{
    reference_note_action, NostrRefParser, ReferenceMatch, ReferenceParser,
    ReferenceParserRegistry, ReferenceResolveCtx, ResolvedRef,
};
pub use registries::{AppRegistries, ReferenceLookup, ReferenceRevision};
pub use relay_resolver::RelaySetResolver;
pub use relayspec::RelaySpec;
pub use remote_api::{RelayInspectApi, RelayInspectEntry, RemoteApi};
pub use render3d::Renderer3d;
pub use result::Result;
pub use route::{DrawerRouter, ReplacementType, Router};
pub use runtime::RuntimeThreadBudget;
pub use scoped_subs::{
    ClearSubResult, EnsureSubResult, ScopedSubApi, ScopedSubIdentity, ScopedSubsState,
    SetSubResult, SubConfig, SubKey, SubKeyBuilder, SubOwnerKey, SubRelayPolicy, SubScope,
};
pub(crate) use scoped_subs::{ScopedSubCommand, ScopedSubFact, ScopedSubRuntime};
pub use scoped_subs::{ScopedSubLiveReadiness, ScopedSubReadiness, ScopedSubRelayEoseStatus};
pub use search::{HitPreview, SearchHit, SearchHits, SearchQuery, SearchScope};
pub use storage::{AccountStorage, DataPath, DataPathType, Directory};
pub use style::NotedeckTextStyle;
pub use style_cache::StyleCache;
pub use theme::ColorTheme;
pub use time::{
    is_future_timestamp, relative_time, render_relative_time, time_ago_between, time_ago_since,
    time_format, unix_time_secs, RelativeTime, RelativeTimeCache, TimePart, TimeUnit,
    MAX_FUTURE_NOTE_SKEW_SECS,
};
pub use timecache::TimeCached;
pub use tool::{
    note_to_simple, AppTool, ArgDrift, Emitter, EventSink, Finished, ModelReach, PendingCall,
    QueryCall, RegisteredTool, Rendered, SimpleNote, SlowTool, Started, StreamJob, StreamMode,
    StreamTool, ToolArg, ToolArgType, ToolCall, ToolContext, ToolEntry, ToolInvocation, ToolJob,
    ToolKind, ToolOutcome, ToolOwner, ToolRegistry, ToolSpec, ToolUpdate, UiToolEntry,
    SAVE_KEYMAP_TOOL,
};
pub use tool_remote::{FetchEnd, RelayFetch, ToolRemote};
pub use unknowns::{
    get_unknown_note_ids, unknown_id_send, NoteRefsUnkIdAction, SingleUnkIdAction, UnknownIds,
};
pub use urls::{supported_mime_hosted_at_url, SupportedMimeType, UrlMimes};
pub use user_account::UserAccount;
pub use waker::Waker;
pub use wallet::{
    get_current_wallet, get_current_wallet_mut, get_wallet_for, GlobalWallet, Wallet, WalletError,
    WalletType, WalletUIState, ZapWallet,
};
pub use zaps::{
    get_current_default_msats, AnyZapState, DefaultZapError, DefaultZapMsats, InvoiceRejection,
    NoteZapTarget, NoteZapTargetOwned, PendingDefaultZapState, ZapTarget, ZapTargetOwned,
    ZappingError,
};

/// Create a [`egui_kittest::wgpu::WgpuTestRenderer`] that only uses software
/// rasterizers (e.g. lavapipe / swiftshader). This gives deterministic
/// snapshot output regardless of host GPU hardware.
///
/// Requires `VK_ICD_FILENAMES` to point at the lavapipe ICD JSON before the
/// process starts (the Vulkan loader caches ICDs on first use, so `set_var`
/// from within the process is too late). On NixOS this is handled by
/// shell.nix via `LAVAPIPE_ICD`; use `scripts/snapshot-test` to run.
/// On standard Linux distros, install `mesa-vulkan-drivers` (or equivalent)
/// and the ICD is auto-discovered.
///
/// Panics at adapter selection time if no CPU adapter is available, unless
/// [`SNAPSHOT_PREVIEW_ENV`] is set.
#[cfg(feature = "snapshot-testing")]
pub fn software_renderer() -> egui_kittest::wgpu::WgpuTestRenderer {
    egui_kittest::wgpu::WgpuTestRenderer::from_render_state(software_render_state())
}

/// Set (to anything) to let [`software_renderer`] fall back to the host's GPU
/// adapter when there is no CPU one, for `scripts/snapshot-test --preview`.
///
/// The renders are for looking at, not for checking: a GPU draws different
/// pixels from the lavapipe that recorded the references. CI never sets it.
#[cfg(feature = "snapshot-testing")]
pub const SNAPSHOT_PREVIEW_ENV: &str = "SNAPSHOT_PREVIEW";

/// The software-rasterized [`egui_wgpu::RenderState`] behind
/// [`software_renderer`], for a test that also needs the device itself: build
/// a [`Renderer3d`] on it and hand the same state to
/// [`WgpuTestRenderer::from_render_state`](egui_kittest::wgpu::WgpuTestRenderer::from_render_state),
/// so textures the app registers are the ones the snapshot samples.
///
/// Same requirements and panics as [`software_renderer`].
#[cfg(feature = "snapshot-testing")]
pub fn software_render_state() -> egui_wgpu::RenderState {
    use egui_wgpu::wgpu;
    use std::sync::Arc;

    let mut setup = egui_wgpu::WgpuSetupCreateNew::without_display_handle();

    setup
        .instance_descriptor
        .backends
        .remove(wgpu::Backends::BROWSER_WEBGPU);

    let preview = std::env::var_os(SNAPSHOT_PREVIEW_ENV).is_some();
    setup.native_adapter_selector = Some(Arc::new(move |adapters, _surface| {
        let cpu = adapters
            .iter()
            .find(|a| a.get_info().device_type == wgpu::DeviceType::Cpu);
        // A preview has no lavapipe to ask for (a Mac without Docker), so it
        // takes whatever the host has. Its pixels differ from the references,
        // which is why scripts/snapshot-test --preview never compares them.
        let gpu = || adapters.first().filter(|_| preview);
        cpu.or_else(gpu).cloned().ok_or_else(|| {
            "No CPU adapter found — install a software rasterizer \
             (e.g. lavapipe/swiftshader) for deterministic snapshots. \
             On NixOS, run via: scripts/snapshot-test"
                .to_owned()
        })
    }));

    egui_kittest::wgpu::create_render_state(
        egui_wgpu::WgpuSetup::CreateNew(setup),
        egui_wgpu::RendererOptions::PREDICTABLE,
    )
}

// export libs
pub use enostr;
pub use nostrdb;

pub use sound::{hover_entered, state_entered, SoundEffect, SoundManager};
pub use zaps::Zaps;
