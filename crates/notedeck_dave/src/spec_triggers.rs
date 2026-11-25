//! A spec's triggers, run: spawn a session under a spec when an event one
//! of its [`Trigger`]s binds to arrives.
//!
//! Dave knows no kind of event. Each update it drains the host's
//! [`EventBus`](notedeck::EventBus) and matches every event against the
//! triggers of the account's specs (records over built-ins, from
//! [`AgentSpecs`](crate::agent_specs::AgentSpecs)). A trigger that matches,
//! with `session: new`, is a [`Firing`]: one new session, named by its spec,
//! the event's source and the event's key ([`trigger_key`]). What the
//! session is told is the trigger's prompt, filled from the event
//! ([`Trigger::prompt_for`]).
//!
//! A `session: {per: "<meta key>"}` trigger holds a **conversation** instead,
//! like a chat thread with the agent: events with the same value for that key
//! go to one ongoing session. The conversation is named
//! `<spec>:<source>:<meta value>` ([`conversation_id`]) and rides the
//! session's kind-31988 state (its `conversation` tag), so every host and a
//! restarted one find it. The first event of a conversation spawns the
//! session (carrying the conversation) exactly as a `session: new` firing
//! would; each later one is sent into it as a `user` message
//! ([`TriggerAction::Send`]), the way `nd agentium send` does, stamped with
//! its trigger key so it is delivered once. A conversation whose session was
//! deleted starts a new one. See [`conversation_step`].
//!
//! ```text
//!  ctx.events.drain() ─▶ firings(event, origin, specs) ─▶ worker (log read, plan)
//!                                                              │ TriggerAction
//!                                    publish (claim / spawn) ◀─┘
//! ```
//!
//! **Exactly once per firing, on one host, across restarts.** The trigger
//! key rides the spawn command as its `idempotency_key`, and the account's
//! command log in nostrdb is the only ledger: a key already spawned is done.
//! How a firing gets there depends on its source:
//!
//! - **Host-local** (only this host sees the event, as with one pushed over
//!   the nd socket): spawn at once, unless the log already has the spawn.
//! - **Shared** (every host of the account sees the same event, as with a
//!   card coming due on a synced board): before spawning a host publishes a
//!   claim (a kind-31989 `trigger_claim`, which syncs like any command) and
//!   waits [`SETTLE_SECS`] for the others' claims to arrive. The earliest
//!   claim wins, ties broken by host name, so every host picks the same
//!   winner and only it spawns. A claim older than [`STALE_SECS`] with no
//!   spawn behind it (its host went away) is ignored, and the firing is
//!   claimed afresh.
//!
//! A source with no registered spec (an `ext/…` event from the nd socket) is
//! host-local.
//!
//! **Events anyone can cause.** A source whose events anyone can cause (its
//! spec's [`Cause::Anyone`]: a DM, a mention, an `ext/` source emitted
//! `--anyone`) is a stranger's way to put words in front of an agent. Such an
//! event fires a trigger only if the trigger names its senders, or its spec
//! reads no private data ([`AgentSpec::check_open_trigger`]); a refused
//! trigger never fires, and each refusal is a warning in the log. What it
//! fires is told the event is data ([`Trigger::untrusted_prompt_for`]) and
//! starts in Manual mode, so no gated tool runs unasked whatever the host's
//! default. An event whose source the bus doesn't know (an `ext/` source
//! after a restart, before its next emit) counts as anyone's. An event never
//! answers a permission request: approvals come only from the user.
//!
//! [`Cause::Anyone`]: notedeck::events::Cause::Anyone
//! [`Trigger::untrusted_prompt_for`]: agentium_core::agent_spec::Trigger::untrusted_prompt_for
//!
//! A conversation's later events are sent by the session's own host when
//! the source is shared (every host sees the event; only one may send it),
//! and by the host that saw it when it is host-local (nobody else will).
//! Delivery is once per event: the account's command log holds the spawn
//! that carried the first event, and the session's messages carry each sent
//! event's trigger key ([`TRIGGER_KEY_TAG`]). Between the plan and the store
//! catching up, this process remembers what it published
//! ([`TriggerScheduler::published`]) and which conversations it is spawning.
//!
//! Two halves, so the decision is testable without a host: [`steps`] is pure
//! over the firings, the command log, the host and the clock, and
//! [`TriggerScheduler`] runs it on a worker thread, which reads the log off
//! the frame. The main thread sends the worker each new firing and publishes
//! what it plans ([`Dave::poll_spec_triggers`]). The worker holds a firing
//! until it is spawned or found done, re-planning it every [`TICK`] while a
//! claim settles. Pending firings live only in memory: a restart re-learns
//! them because a shared source re-emits what is still due.
//!
//! [`Dave::poll_spec_triggers`]: crate::Dave::poll_spec_triggers

use std::collections::{HashMap, HashSet};
use std::thread;
use std::time::Duration;

use agentium_core::agent_spec::{AgentSpec, TriggerSession};
use agentium_core::events::Event;
use agentium_core::session_events::{
    self, AI_CONVERSATION_KIND, AI_SESSION_COMMAND_KIND, CONVERSATION_TAG, TRIGGER_CLAIMANT_TAG,
    TRIGGER_CLAIM_COMMAND, TRIGGER_KEY_TAG,
};
use agentium_core::session_loader::{self, SessionState};
use crossbeam_channel as chan;
use nostrdb::{Filter, Ndb, Note, Transaction};
use nostrdb_net::Pubkey;
use notedeck::Waker;

/// What every trigger key starts with, so the command log's trigger spawns
/// can be told from other idempotency keys.
const TRIGGER_KEY_PREFIX: &str = "trigger:";

/// How often the worker re-plans the firings it holds while a claim
/// settles. A fraction of [`SETTLE_SECS`], so a won claim spawns soon after
/// its window closes.
const TICK: Duration = Duration::from_secs(30);

/// How long a host waits after its claim before deciding whether it won,
/// so a claim made on another host at the same moment has time to sync.
pub(crate) const SETTLE_SECS: u64 = 120;

/// How old a claim with no spawn behind it gets before it is ignored: its
/// host claimed and then went away.
pub(crate) const STALE_SECS: u64 = 900;

/// How far back the worker reads the command log for a firing's claims and
/// spawn. An event re-emitted later than this after its spawn (a card left
/// due for a month) fires again.
const LOG_LOOKBACK_SECS: u64 = 30 * 86_400;

/// The most kind-31989 notes one read of the log takes. The read covers only
/// [`LOG_LOOKBACK_SECS`], so this bounds a pathological log, not a normal
/// one.
const LOG_LIMIT: i32 = 4096;

/// The meta key whose value names what a triggered session is about (a
/// `headway/card_due` event sets it to the card's ref): the session's title
/// and issue link. A session for an event without one is titled by its spec.
pub(crate) const REF_META: &str = "ref";

/// The name of one firing: the spec, the event's source and the event's key,
/// so the same occurrence seen twice (on two hosts, after a restart) is one
/// firing, and two specs bound to one event each fire once.
pub(crate) fn trigger_key(spec: &str, event: &Event) -> String {
    format!("{TRIGGER_KEY_PREFIX}{spec}:{}:{}", event.source, event.key)
}

/// The name of the conversation a `session: {per: …}` trigger of `spec`
/// holds for `event`: the spec, the source and the event's `value` for the
/// trigger's meta key. Events naming the same conversation go to one session.
pub(crate) fn conversation_id(spec: &str, event: &Event, value: &str) -> String {
    format!("{spec}:{}:{value}", event.source)
}

/// The session mode a firing anyone could have caused starts in: Manual,
/// where every gated tool asks the user.
const ANYONE_PERMISSION_MODE: &str = "default";

/// What the bus says about an event's source, which decides how its firings
/// run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EventOrigin {
    /// Whether every host of the account sees the event, so a firing is
    /// claimed before it spawns.
    pub(crate) shared: bool,
    /// Whether anyone who can reach the account could have caused it, so a
    /// trigger fires only past [`AgentSpec::check_open_trigger`] and its
    /// prompt quotes the event as untrusted.
    pub(crate) anyone: bool,
}

impl EventOrigin {
    /// The origin of an event from the source `spec` describes; `None`, a
    /// source the bus doesn't know, is host-local and anyone's.
    pub(crate) fn of(spec: Option<&notedeck::events::EventSourceSpec>) -> Self {
        Self {
            shared: spec.is_some_and(|s| s.shared),
            anyone: spec.is_none_or(|s| s.cause == notedeck::events::Cause::Anyone),
        }
    }
}

/// A trigger that has fired: one event matched one spec's trigger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Firing {
    /// [`trigger_key`] of the spec and the event.
    pub(crate) key: String,
    /// The spec to run.
    pub(crate) spec: String,
    /// The session's title: the event's [`REF_META`] value, else the spec.
    pub(crate) title: String,
    /// The session's issue link: the event's [`REF_META`] value, if any.
    pub(crate) issue_url: Option<String>,
    /// The session's first message, its placeholders filled (fenced as
    /// untrusted when [`anyone`](Self::anyone) caused the event).
    pub(crate) prompt: String,
    /// Whether every host of the account sees the event, so the firing is
    /// claimed before it spawns.
    pub(crate) shared: bool,
    /// Whether anyone could have caused the event, so a session it spawns
    /// starts in Manual mode ([`ANYONE_PERMISSION_MODE`]).
    pub(crate) anyone: bool,
    /// The conversation a `session: {per: …}` trigger's firing belongs to
    /// ([`conversation_id`]): sent into its session when one is live, else
    /// spawning it. `None` for a `session: new` firing, which always spawns.
    pub(crate) conversation: Option<String>,
}

/// Every firing of `event` across `specs`, in their order and their
/// triggers' order. `origin` says whether the event's source is seen by
/// every host of the account, and whether anyone could have caused it, in
/// which case a trigger [`AgentSpec::check_open_trigger`] refuses doesn't
/// fire (the refusal is logged) and the prompt quotes the event as
/// untrusted.
///
/// A `session: {per: <key>}` trigger's firing carries its conversation, and
/// is titled `<spec>: <value>` when the event has no [`REF_META`]. An event
/// without the trigger's meta key names no conversation, so that trigger
/// doesn't fire on it.
pub(crate) fn firings(event: &Event, origin: EventOrigin, specs: &[AgentSpec]) -> Vec<Firing> {
    let reference = event.meta.get(REF_META).and_then(|values| values.first());
    let mut fired = Vec::new();
    for spec in specs {
        for trigger in &spec.triggers {
            if !trigger.matches(event) {
                continue;
            }
            if origin.anyone {
                if let Err(refused) = spec.check_open_trigger(trigger) {
                    tracing::warn!(
                        "spec triggers: not firing on {} event {:?}: {refused}",
                        event.source,
                        event.key
                    );
                    continue;
                }
            }
            // The event's value for a `per` trigger's meta key.
            let per_value = match &trigger.session {
                TriggerSession::New => None,
                TriggerSession::Per(per) => {
                    let Some(value) = event.meta.get(per).and_then(|values| values.first()) else {
                        tracing::debug!(
                            "spec triggers: {} event {:?} has no {per} for {}'s conversation",
                            event.source,
                            event.key,
                            spec.slug
                        );
                        continue;
                    };
                    Some(value)
                }
            };
            let title = match (reference, per_value) {
                (Some(reference), _) => reference.clone(),
                (None, Some(value)) => format!("{}: {value}", spec.slug),
                (None, None) => spec.slug.clone(),
            };
            fired.push(Firing {
                key: trigger_key(&spec.slug, event),
                spec: spec.slug.clone(),
                title,
                issue_url: reference.cloned(),
                prompt: match origin.anyone {
                    true => trigger.untrusted_prompt_for(event),
                    false => trigger.prompt_for(event),
                },
                shared: origin.shared,
                anyone: origin.anyone,
                conversation: per_value.map(|value| conversation_id(&spec.slug, event, value)),
            });
        }
    }
    fired
}

/// One host's claim on a firing, read back from the command log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Claim {
    /// The firing claimed.
    pub(crate) key: String,
    /// The host that claimed it.
    pub(crate) host: String,
    /// When, in unix seconds.
    pub(crate) at: u64,
}

/// A spawn command that carried a trigger conversation, read back from the
/// command log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConversationSpawn {
    /// The conversation the spawned session holds.
    pub(crate) conversation: String,
    /// The spawn's id, which the session's kind-31988 state echoes once it
    /// exists.
    pub(crate) spawn_id: String,
    /// When it was sent, in unix seconds.
    pub(crate) at: u64,
}

/// What the account's command log says about trigger firings: who claimed
/// which, and which have been spawned. Beside it, what the session states
/// and messages say about the conversations a held firing belongs to.
#[derive(Debug, Default)]
pub(crate) struct TriggerLog {
    /// Every claim read.
    pub(crate) claims: Vec<Claim>,
    /// The firings some host has spawned a session for.
    pub(crate) spawned: HashSet<String>,
    /// Every spawn that carried a conversation.
    pub(crate) conversation_spawns: Vec<ConversationSpawn>,
    /// The held firings' conversations, read only when one is held
    /// ([`Conversations::load`]).
    pub(crate) conversations: Conversations,
}

impl TriggerLog {
    /// Read the account's kind-31989 notes since `since` (unix seconds).
    pub(crate) fn load(ndb: &Ndb, txn: &Transaction, account: &Pubkey, since: u64) -> Self {
        let filter = Filter::new()
            .kinds([AI_SESSION_COMMAND_KIND as u64])
            .authors([account.bytes()])
            .since(since)
            .limit(LOG_LIMIT as u64)
            .build();
        let mut log = Self::default();
        let Ok(results) = ndb.query(txn, &[filter], LOG_LIMIT) else {
            return log;
        };
        for result in results {
            log.record(&result.note);
        }
        log
    }

    /// Fold one command note in: a claim, a firing's spawn, or neither.
    pub(crate) fn record(&mut self, note: &Note) {
        let tag = |name| session_events::get_tag_value(note, name);
        match tag("command") {
            Some(TRIGGER_CLAIM_COMMAND) => {
                let (Some(key), Some(host)) = (tag(TRIGGER_KEY_TAG), tag(TRIGGER_CLAIMANT_TAG))
                else {
                    return;
                };
                self.claims.push(Claim {
                    key: key.to_string(),
                    host: host.to_string(),
                    at: note.created_at(),
                });
            }
            Some("spawn_session") => {
                if let Some(key) =
                    tag("idempotency_key").filter(|k| k.starts_with(TRIGGER_KEY_PREFIX))
                {
                    self.spawned.insert(key.to_string());
                }
                if let (Some(conversation), Some(spawn_id)) =
                    (tag(CONVERSATION_TAG), tag("spawn_id"))
                {
                    self.conversation_spawns.push(ConversationSpawn {
                        conversation: conversation.to_string(),
                        spawn_id: spawn_id.to_string(),
                        at: note.created_at(),
                    });
                }
            }
            _ => {}
        }
    }
}

/// The live session holding a conversation, from its kind-31988 state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConversationSession {
    /// Its stable id (the state's `d` tag), what a message is sent to.
    pub(crate) session_id: String,
    /// The host running it.
    pub(crate) host: String,
}

/// What the account's session states and messages say about trigger
/// conversations.
#[derive(Debug, Default)]
pub(crate) struct Conversations {
    /// Each conversation's live (not deleted) session; the newest when
    /// there are several.
    pub(crate) live: HashMap<String, ConversationSession>,
    /// Conversations whose session is on its way: a spawn carrying the
    /// conversation, younger than [`STALE_SECS`], whose session hasn't
    /// published a state yet. Also those this process just planned a spawn
    /// for, before the spawn reached the log ([`Pending::spawning`]).
    pub(crate) spawning: HashSet<String>,
    /// The trigger keys already sent into a live session as messages.
    pub(crate) delivered: HashSet<String>,
}

impl Conversations {
    /// Read what the store says about `wanted` conversations: the live
    /// session holding each, the spawns of `log` still on their way, and the
    /// trigger keys each live session's messages since `since` carry.
    pub(crate) fn load(
        ndb: &Ndb,
        txn: &Transaction,
        account: &Pubkey,
        log: &TriggerLog,
        wanted: &HashSet<&str>,
        now: u64,
        since: u64,
    ) -> Self {
        let mut conversations = Self::default();
        let live = session_loader::load_session_states_for_author(ndb, txn, account);
        let deleted = session_loader::load_deleted_session_states_for_author(ndb, txn, account);
        // Every spawn some session (live or deleted) answers; one no state
        // answers is still on its way.
        let answered: HashSet<&str> = live
            .iter()
            .chain(&deleted)
            .filter_map(|state| state.spawn_id.as_deref())
            .collect();
        // Newest first, so the first state of a conversation is its newest.
        for state in &live {
            let Some(conversation) = state.conversation.as_deref() else {
                continue;
            };
            if !wanted.contains(conversation) || conversations.live.contains_key(conversation) {
                continue;
            }
            conversations
                .live
                .insert(conversation.to_owned(), ConversationSession::from(state));
        }
        for spawn in &log.conversation_spawns {
            let on_its_way = wanted.contains(spawn.conversation.as_str())
                && !conversations.live.contains_key(&spawn.conversation)
                && !answered.contains(spawn.spawn_id.as_str())
                && now.saturating_sub(spawn.at) < STALE_SECS;
            if on_its_way {
                conversations.spawning.insert(spawn.conversation.clone());
            }
        }
        for session in conversations.live.values() {
            delivered_keys(
                ndb,
                txn,
                account,
                &session.session_id,
                since,
                &mut conversations.delivered,
            );
        }
        conversations
    }
}

impl From<&SessionState> for ConversationSession {
    fn from(state: &SessionState) -> Self {
        Self {
            session_id: state.claude_session_id.clone(),
            host: state.hostname.clone(),
        }
    }
}

/// Add the trigger key of every message in session `session_id` since
/// `since` that carries one to `into`: the events already sent into it.
fn delivered_keys(
    ndb: &Ndb,
    txn: &Transaction,
    account: &Pubkey,
    session_id: &str,
    since: u64,
    into: &mut HashSet<String>,
) {
    let filter = Filter::new()
        .kinds([AI_CONVERSATION_KIND as u64])
        .authors([account.bytes()])
        .tags([session_id], 'd')
        .since(since)
        .limit(LOG_LIMIT as u64)
        .build();
    let Ok(results) = ndb.query(txn, &[filter], LOG_LIMIT) else {
        return;
    };
    for result in results {
        if let Some(key) = session_events::get_tag_value(&result.note, TRIGGER_KEY_TAG) {
            into.insert(key.to_string());
        }
    }
}

/// What one host should do about one firing, now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Nobody holds a live claim: claim it.
    Claim,
    /// Settling, or another host's claim is live: do nothing yet.
    Wait,
    /// Our claim has settled and won (or the event is ours alone): spawn the
    /// session.
    Spawn,
    /// Send it into its conversation's live session.
    Send,
    /// A session was spawned for it already, or (for a conversation) it was
    /// sent, or another host sends it.
    Done,
}

/// Decide [`Step`] for a shared firing `key` on host `me` at `now`.
pub(crate) fn step(key: &str, me: &str, now: u64, log: &TriggerLog) -> Step {
    if log.spawned.contains(key) {
        return Step::Done;
    }
    let live = log
        .claims
        .iter()
        .filter(|c| c.key == key && now.saturating_sub(c.at) < STALE_SECS);
    let Some(winner) = live
        .clone()
        .min_by(|a, b| (a.at, &a.host).cmp(&(b.at, &b.host)))
    else {
        return Step::Claim;
    };
    // Our earliest live claim: the one the settle window runs from.
    let Some(mine) = live.filter(|c| c.host == me).min_by_key(|c| c.at) else {
        // Another host is on it. If it never spawns, its claim goes stale
        // and the firing is claimed afresh.
        return Step::Wait;
    };
    if now.saturating_sub(mine.at) < SETTLE_SECS {
        return Step::Wait;
    }
    if winner.host == me {
        Step::Spawn
    } else {
        Step::Wait
    }
}

/// Decide [`Step`] for `firing` on host `me` at `now`: a conversation's
/// firing goes by [`conversation_step`]; a shared firing runs the claim
/// protocol ([`step`]); a host-local one spawns unless it already has.
pub(crate) fn firing_step(firing: &Firing, me: &str, now: u64, log: &TriggerLog) -> Step {
    if let Some(conversation) = &firing.conversation {
        return conversation_step(firing, conversation, me, now, log);
    }
    if firing.shared {
        return step(&firing.key, me, now, log);
    }
    if log.spawned.contains(&firing.key) {
        Step::Done
    } else {
        Step::Spawn
    }
}

/// Decide [`Step`] for a firing of `conversation` on host `me` at `now`.
///
/// Delivered already (its spawn or its message is in the store): done. A
/// live session holds the conversation: send it there, if this host runs the
/// session or the event is this host's alone; another host's session gets a
/// shared event from its own host. A session on its way: wait for it. None:
/// spawn one, the way a `session: new` firing does (claiming first when the
/// source is shared).
pub(crate) fn conversation_step(
    firing: &Firing,
    conversation: &str,
    me: &str,
    now: u64,
    log: &TriggerLog,
) -> Step {
    let conversations = &log.conversations;
    if log.spawned.contains(&firing.key) || conversations.delivered.contains(&firing.key) {
        return Step::Done;
    }
    if let Some(session) = conversations.live.get(conversation) {
        return if !firing.shared || session.host == me {
            Step::Send
        } else {
            Step::Done
        };
    }
    if conversations.spawning.contains(conversation) {
        return Step::Wait;
    }
    if firing.shared {
        step(&firing.key, me, now, log)
    } else {
        Step::Spawn
    }
}

/// One firing and what to do about it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Planned<'a> {
    /// The firing.
    pub(crate) firing: &'a Firing,
    /// What host `me` does about it now.
    pub(crate) step: Step,
}

/// [`firing_step`] for each of `fired`, in order, where a conversation's
/// first firing with no session is the only one that may start it: each
/// later firing of that conversation waits, and is sent once the session
/// exists. So two events of one conversation never spawn two sessions.
pub(crate) fn steps<'a>(
    fired: impl IntoIterator<Item = &'a Firing>,
    log: &TriggerLog,
    me: &str,
    now: u64,
) -> Vec<Planned<'a>> {
    let mut starting: HashSet<&str> = HashSet::new();
    fired
        .into_iter()
        .map(|firing| {
            let mut step = firing_step(firing, me, now, log);
            let starts = matches!(step, Step::Claim | Step::Wait | Step::Spawn);
            if let Some(conversation) = firing.conversation.as_deref().filter(|_| starts) {
                if !starting.insert(conversation) {
                    step = Step::Wait;
                }
            }
            Planned { firing, step }
        })
        .collect()
}

/// What the main thread publishes for one firing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TriggerAction {
    /// Publish this host's claim on the firing.
    Claim {
        /// The firing claimed.
        key: String,
    },
    /// Spawn the firing's session on this host.
    Spawn(Firing),
    /// Send the firing's prompt into its conversation's session.
    Send {
        /// The firing delivered.
        firing: Firing,
        /// The session holding its conversation.
        session_id: String,
    },
}

impl TriggerAction {
    /// The action for one planned firing, if it has one.
    fn of(planned: Planned<'_>, log: &TriggerLog) -> Option<Self> {
        let firing = planned.firing;
        match planned.step {
            Step::Claim => Some(Self::Claim {
                key: firing.key.clone(),
            }),
            Step::Spawn => Some(Self::Spawn(firing.clone())),
            Step::Send => {
                let conversation = firing.conversation.as_deref()?;
                let session = log.conversations.live.get(conversation)?;
                Some(Self::Send {
                    firing: firing.clone(),
                    session_id: session.session_id.clone(),
                })
            }
            Step::Wait | Step::Done => None,
        }
    }
}

/// The actions host `me` takes at `now` for `fired`, given `log`: [`steps`]
/// and [`TriggerAction::of`], which the worker runs itself because it also
/// keeps what is waiting ([`Pending::plan`]).
#[cfg(test)]
pub(crate) fn plan<'a>(
    fired: impl IntoIterator<Item = &'a Firing>,
    log: &TriggerLog,
    me: &str,
    now: u64,
) -> Vec<TriggerAction> {
    steps(fired, log, me, now)
        .into_iter()
        .filter_map(|planned| TriggerAction::of(planned, log))
        .collect()
}

/// A plan, for the account it was made for.
pub(crate) struct TriggerPlan {
    /// The account whose log was read.
    pub(crate) account: Pubkey,
    /// What to publish.
    pub(crate) actions: Vec<TriggerAction>,
}

/// What the main thread tells the worker.
enum Input {
    /// The selected account changed: drop what is pending, and read this
    /// account's log from now on.
    Watch(Pubkey),
    /// A new firing to see through.
    Fire(Firing),
}

/// The firings the worker holds for one account, in the order they came,
/// until each is spawned, sent or found done.
struct Pending {
    account: Pubkey,
    /// Held firings, at most one per key, in arrival order, so a
    /// conversation's first event is the one that spawns its session.
    firings: Vec<Firing>,
    /// Conversations this worker planned a spawn for, with when: the spawn
    /// may not be in the log by the next plan, and without this a second
    /// event of the conversation would spawn a second session. Dropped once
    /// the log has the spawn (or the session), or after [`STALE_SECS`].
    spawning: HashMap<String, u64>,
    /// Claims this worker planned, by key, with when. The main thread
    /// publishes a claim after the plan, so a re-plan before it reaches the
    /// log (a second firing arriving meanwhile) would claim again; until
    /// the log has it, the claim counts as made. Dropped once the log has
    /// it, or after [`SETTLE_SECS`] (it never got out: claim afresh).
    claimed: HashMap<String, u64>,
}

impl Pending {
    /// Nothing held yet, for `account`.
    fn new(account: Pubkey) -> Self {
        Self {
            account,
            firings: Vec::new(),
            spawning: HashMap::new(),
            claimed: HashMap::new(),
        }
    }

    /// Take one input: a firing joins (once per key), a new account clears.
    fn take(&mut self, input: Input) {
        match input {
            Input::Watch(account) => {
                self.account = account;
                self.firings.clear();
                self.spawning.clear();
                self.claimed.clear();
            }
            Input::Fire(firing) => {
                if !self.firings.iter().any(|held| held.key == firing.key) {
                    self.firings.push(firing);
                }
            }
        }
    }

    /// Read the log and plan every held firing as host `me`, dropping each
    /// one that is planned to spawn or send, or is already done; claimed
    /// and waiting ones stay for the next tick.
    fn plan(&mut self, ndb: &Ndb, me: &str) -> Vec<TriggerAction> {
        let Ok(txn) = Transaction::new(ndb) else {
            return Vec::new();
        };
        let now = session_events::now_secs();
        let since = now.saturating_sub(LOG_LOOKBACK_SECS);
        let mut log = TriggerLog::load(ndb, &txn, &self.account, since);
        let wanted: HashSet<&str> = self
            .firings
            .iter()
            .filter_map(|firing| firing.conversation.as_deref())
            .collect();
        if !wanted.is_empty() {
            log.conversations =
                Conversations::load(ndb, &txn, &self.account, &log, &wanted, now, since);
        }
        self.merge_spawning(&mut log, now);
        self.merge_claimed(&mut log, me, now);

        let planned = steps(&self.firings, &log, me, now);
        let mut actions = Vec::new();
        let mut keep = HashSet::new();
        for planned in planned {
            if matches!(planned.step, Step::Claim | Step::Wait) {
                keep.insert(planned.firing.key.clone());
            }
            if let (Step::Spawn, Some(conversation)) =
                (planned.step, planned.firing.conversation.as_ref())
            {
                self.spawning.insert(conversation.clone(), now);
            }
            if planned.step == Step::Claim {
                self.claimed.insert(planned.firing.key.clone(), now);
            }
            actions.extend(TriggerAction::of(planned, &log));
        }
        self.firings.retain(|firing| keep.contains(&firing.key));
        actions
    }

    /// Forget each conversation spawn the log or the states have caught up
    /// with, or that went stale, and count the rest as on their way in `log`.
    fn merge_spawning(&mut self, log: &mut TriggerLog, now: u64) {
        let caught_up = |conversation: &str, at: u64| {
            log.conversations.live.contains_key(conversation)
                || log
                    .conversation_spawns
                    .iter()
                    .any(|spawn| spawn.conversation == conversation && spawn.at >= at)
        };
        self.spawning.retain(|conversation, at| {
            !caught_up(conversation, *at) && now.saturating_sub(*at) < STALE_SECS
        });
        log.conversations
            .spawning
            .extend(self.spawning.keys().cloned());
    }

    /// Forget each claim of ours the log has caught up with, or that never
    /// got out within [`SETTLE_SECS`], and count the rest as made in `log`.
    fn merge_claimed(&mut self, log: &mut TriggerLog, me: &str, now: u64) {
        self.claimed.retain(|key, at| {
            let landed = log
                .claims
                .iter()
                .any(|c| &c.key == key && c.host == me && c.at >= *at);
            !landed && now.saturating_sub(*at) < SETTLE_SECS
        });
        log.claims
            .extend(self.claimed.iter().map(|(key, at)| Claim {
                key: key.clone(),
                host: me.to_string(),
                at: *at,
            }));
    }
}

/// The worker thread that reads the command log and plans the firings it
/// is sent, and the main thread's handle on it.
///
/// Started on a host's first update with an account. Re-pointed with
/// [`watch`](Self::watch) when the account changes.
pub(crate) struct TriggerScheduler {
    /// Feeds the worker. Dropping it stops the worker.
    input_tx: Option<chan::Sender<Input>>,
    /// The worker's plans.
    plan_rx: chan::Receiver<TriggerPlan>,
    /// The account the worker plans for.
    account: Pubkey,
    /// Firings this process already spawned or sent, so a plan computed
    /// before the spawn or message reached nostrdb can't publish it again.
    pub(crate) published: HashSet<String>,
    worker: Option<thread::JoinHandle<()>>,
}

impl TriggerScheduler {
    /// Start the worker planning `account`'s firings as host `me`.
    pub(crate) fn start(ndb: Ndb, waker: Waker, me: String, account: Pubkey) -> Option<Self> {
        let (input_tx, input_rx) = chan::unbounded::<Input>();
        let (plan_tx, plan_rx) = chan::unbounded::<TriggerPlan>();
        let worker = thread::Builder::new()
            .name("dave-spec-triggers".to_string())
            .spawn(move || {
                let mut pending = Pending::new(account);
                loop {
                    // Nothing held: sleep until a firing arrives. Something
                    // settling: wake each tick to re-plan it.
                    let input = if pending.firings.is_empty() {
                        input_rx
                            .recv()
                            .map_err(|_| chan::RecvTimeoutError::Disconnected)
                    } else {
                        input_rx.recv_timeout(TICK)
                    };
                    match input {
                        Ok(input) => pending.take(input),
                        Err(chan::RecvTimeoutError::Timeout) => {}
                        Err(chan::RecvTimeoutError::Disconnected) => return,
                    }
                    // Everything sent meanwhile, so one log read plans it all.
                    while let Ok(input) = input_rx.try_recv() {
                        pending.take(input);
                    }
                    if pending.firings.is_empty() {
                        continue;
                    }
                    let actions = pending.plan(&ndb, &me);
                    if actions.is_empty() {
                        continue;
                    }
                    let plan = TriggerPlan {
                        account: pending.account,
                        actions,
                    };
                    if plan_tx.send(plan).is_err() {
                        return;
                    }
                    waker.wake();
                }
            });
        let worker = match worker {
            Ok(worker) => worker,
            Err(err) => {
                tracing::warn!("spec triggers: failed to start its worker: {err}");
                return None;
            }
        };
        Some(Self {
            input_tx: Some(input_tx),
            plan_rx,
            account,
            published: HashSet::new(),
            worker: Some(worker),
        })
    }

    /// Plan for `account` from now on, dropping what was pending for another.
    pub(crate) fn watch(&mut self, account: Pubkey) {
        if self.account == account {
            return;
        }
        self.account = account;
        self.send(Input::Watch(account));
    }

    /// Hand the worker a new firing for the watched account.
    pub(crate) fn fire(&self, firing: Firing) {
        self.send(Input::Fire(firing));
    }

    fn send(&self, input: Input) {
        if let Some(tx) = &self.input_tx {
            let _ = tx.send(input);
        }
    }

    /// The next plan for the watched account, skipping any made for an
    /// account no longer watched.
    pub(crate) fn next_plan(&mut self) -> Option<Vec<TriggerAction>> {
        while let Ok(plan) = self.plan_rx.try_recv() {
            if plan.account == self.account {
                return Some(plan.actions);
            }
        }
        None
    }
}

impl Drop for TriggerScheduler {
    fn drop(&mut self) {
        self.input_tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Publish one plan as host `me`: each claim, the spawn of each firing won
/// and each conversation message, skipping a firing this process already
/// spawned or sent (`published`, which a firing joins once it is out).
///
/// A spawn goes out as an ordinary kind-31989 spawn command addressed to
/// `me`, so the host's command poll materializes it like any other: under
/// the firing's spec, titled (and linked to what it is about, when the event
/// names it), in `cwd`, carrying its conversation if it has one, with the
/// trigger key as its idempotency key, which is also what marks the firing
/// done in the command log.
///
/// A send goes through the engine's
/// [`send_message`](agentium_core::Engine::send_message), as `nd agentium
/// send` does, stamped with the trigger key, which is what marks it done in
/// the session's messages. It is ingested here and the host fans it out, so
/// a session on another host gets it over the relay.
pub(crate) fn publish(
    engine: &agentium_core::Engine,
    me: &str,
    cwd: &str,
    published: &mut HashSet<String>,
    actions: Vec<TriggerAction>,
) {
    for action in actions {
        match action {
            TriggerAction::Claim { key } => {
                tracing::info!("spec triggers: claiming {key}");
                if let Err(err) = engine.prepare_trigger_claim(&key, me) {
                    tracing::warn!("spec triggers: failed to claim {key}: {err:?}");
                }
            }
            TriggerAction::Spawn(firing) => {
                if published.contains(&firing.key) {
                    continue;
                }
                tracing::info!("spec triggers: spawning {}", firing.key);
                let opts = session_events::SpawnOptions {
                    title: Some(&firing.title),
                    prompt: Some(&firing.prompt),
                    idempotency_key: Some(&firing.key),
                    issue_url: firing.issue_url.as_deref(),
                    spec: Some(&firing.spec),
                    conversation: firing.conversation.as_deref(),
                    permission_mode: firing.anyone.then_some(ANYONE_PERMISSION_MODE),
                    ..Default::default()
                };
                let spawn_id = uuid::Uuid::new_v4().to_string();
                if let Err(err) = engine.prepare_spawn_command(
                    me,
                    cwd,
                    crate::backend::BackendType::OpenAI.as_str(),
                    &opts,
                    &spawn_id,
                ) {
                    tracing::warn!("spec triggers: failed to spawn {}: {err:?}", firing.key);
                    continue;
                }
                published.insert(firing.key);
            }
            TriggerAction::Send { firing, session_id } => {
                if published.contains(&firing.key) {
                    continue;
                }
                tracing::info!("spec triggers: sending {} to {session_id}", firing.key);
                let opts = agentium_core::SendOptions {
                    trigger_key: Some(&firing.key),
                    ..Default::default()
                };
                if let Err(err) = engine.send_message(&session_id, &firing.prompt, opts) {
                    tracing::warn!("spec triggers: failed to send {}: {err:?}", firing.key);
                    continue;
                }
                published.insert(firing.key);
            }
        }
    }
}

/// Drain `bus` and hand `scheduler` every firing its events cause across
/// `specs`, each event's [`EventOrigin`] read from its source's registered
/// spec (a source with none is host-local, and anyone's).
pub(crate) fn fire_events(
    bus: &mut notedeck::EventBus,
    specs: &crate::agent_specs::AgentSpecs,
    scheduler: &TriggerScheduler,
) {
    // Collecting an empty drain doesn't allocate, and the specs are only
    // listed when an event came.
    let events: Vec<Event> = bus.drain().collect();
    if events.is_empty() {
        return;
    }
    let specs = specs.all();
    for event in &events {
        let origin = EventOrigin::of(bus.spec(&event.source));
        for firing in firings(event, origin, &specs) {
            scheduler.fire(firing);
        }
    }
}

impl crate::Dave {
    /// Drain the host's events, hand the worker each firing they cause, and
    /// [`publish`] what it plans.
    ///
    /// Dave is the bus's only drainer. Before the account's local state is
    /// known the events wait on the bus; an account without its secret key
    /// can't spawn, so its events are drained and dropped.
    pub(crate) fn poll_spec_triggers(&mut self, ctx: &mut notedeck::AppContext<'_>) {
        let Some(state) = self.pns_local_state.as_ref() else {
            return;
        };
        if !state.has_secret_key {
            for event in ctx.events.drain() {
                tracing::debug!(
                    "spec triggers: dropping {} event {:?}: no secret key to spawn with",
                    event.source,
                    event.key
                );
            }
            return;
        }
        let account = state.account;
        let Some(scheduler) = self.trigger_scheduler.as_mut() else {
            // Started here, fed from the next update on: the events wait.
            self.trigger_scheduler = TriggerScheduler::start(
                ctx.ndb.clone(),
                ctx.waker.clone(),
                self.hostname.clone(),
                account,
            );
            return;
        };
        scheduler.watch(account);

        fire_events(ctx.events, &self.agent_specs, scheduler);

        let Some(actions) = scheduler.next_plan() else {
            return;
        };
        let Some(engine) = crate::secret_key_bytes(ctx.accounts.get_selected_account().keypair())
            .and_then(|sk| crate::embedded_engine(ctx.ndb, &sk))
        else {
            return;
        };
        let cwd = dirs::home_dir()
            .map(|home| home.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".to_string());
        publish(
            &engine,
            &self.hostname,
            &cwd,
            &mut scheduler.published,
            actions,
        );
    }
}

#[cfg(test)]
mod tests;
