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
//! ([`Trigger::prompt_for`]). `session: {per: …}` triggers feed a
//! conversation's session instead, which isn't built yet: they are skipped.
//!
//! ```text
//!  ctx.events.drain() ─▶ firings(event, shared, specs) ─▶ worker (log read, plan)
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
//! Two halves, so the decision is testable without a host: [`plan`] is pure
//! over the firings, the command log, the host and the clock, and
//! [`TriggerScheduler`] runs it on a worker thread, which reads the log off
//! the frame. The main thread sends the worker each new firing and publishes
//! what it plans ([`Dave::poll_spec_triggers`]). The worker holds a firing
//! until it is spawned or found done, re-planning it every [`TICK`] while a
//! claim settles. Pending firings live only in memory: a restart re-learns
//! them because a shared source re-emits what is still due.
//!
//! [`Dave::poll_spec_triggers`]: crate::Dave::poll_spec_triggers

use std::collections::{BTreeMap, HashMap, HashSet};
use std::thread;
use std::time::Duration;

use agentium_core::agent_spec::{AgentSpec, TriggerSession};
use agentium_core::events::Event;
use agentium_core::session_events::{
    self, AI_SESSION_COMMAND_KIND, TRIGGER_CLAIMANT_TAG, TRIGGER_CLAIM_COMMAND, TRIGGER_KEY_TAG,
};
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

/// A trigger that has fired: one event matched one spec's `session: new`
/// trigger.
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
    /// The session's first message, its placeholders filled.
    pub(crate) prompt: String,
    /// Whether every host of the account sees the event, so the firing is
    /// claimed before it spawns.
    pub(crate) shared: bool,
}

/// Every firing of `event` across `specs`, in their order and their
/// triggers' order. `shared` is whether the event's source is seen by every
/// host of the account. A `per`-conversation trigger is skipped (not built
/// yet).
pub(crate) fn firings(event: &Event, shared: bool, specs: &[AgentSpec]) -> Vec<Firing> {
    let reference = event.meta.get(REF_META).and_then(|values| values.first());
    let mut fired = Vec::new();
    for spec in specs {
        for trigger in &spec.triggers {
            if !trigger.matches(event) {
                continue;
            }
            if let TriggerSession::Per(per) = &trigger.session {
                tracing::debug!(
                    "spec triggers: {} matched {}'s per-{per} trigger, which isn't run yet",
                    event.source,
                    spec.slug
                );
                continue;
            }
            fired.push(Firing {
                key: trigger_key(&spec.slug, event),
                spec: spec.slug.clone(),
                title: reference.cloned().unwrap_or_else(|| spec.slug.clone()),
                issue_url: reference.cloned(),
                prompt: trigger.prompt_for(event),
                shared,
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

/// What the account's command log says about trigger firings: who claimed
/// which, and which have been spawned.
#[derive(Debug, Default)]
pub(crate) struct TriggerLog {
    /// Every claim read.
    pub(crate) claims: Vec<Claim>,
    /// The firings some host has spawned a session for.
    pub(crate) spawned: HashSet<String>,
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
            }
            _ => {}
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
    /// A session was spawned for it already.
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

/// Decide [`Step`] for `firing` on host `me` at `now`: a shared firing runs
/// the claim protocol ([`step`]); a host-local one spawns unless it already
/// has.
pub(crate) fn firing_step(firing: &Firing, me: &str, now: u64, log: &TriggerLog) -> Step {
    if firing.shared {
        return step(&firing.key, me, now, log);
    }
    if log.spawned.contains(&firing.key) {
        Step::Done
    } else {
        Step::Spawn
    }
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
}

/// The actions host `me` takes at `now` for `fired`, given `log`.
pub(crate) fn plan<'a>(
    fired: impl IntoIterator<Item = &'a Firing>,
    log: &TriggerLog,
    me: &str,
    now: u64,
) -> Vec<TriggerAction> {
    fired
        .into_iter()
        .filter_map(|firing| match firing_step(firing, me, now, log) {
            Step::Claim => Some(TriggerAction::Claim {
                key: firing.key.clone(),
            }),
            Step::Spawn => Some(TriggerAction::Spawn(firing.clone())),
            Step::Wait | Step::Done => None,
        })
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

/// The firings the worker holds for one account, by key, until each is
/// spawned or found done.
struct Pending {
    account: Pubkey,
    firings: BTreeMap<String, Firing>,
    /// Claims this worker planned, by key, with when. The main thread
    /// publishes a claim after the plan, so a re-plan before it reaches the
    /// log (a second firing arriving meanwhile) would claim again; until
    /// the log has it, the claim counts as made. Dropped once the log has
    /// it, or after [`SETTLE_SECS`] (it never got out: claim afresh).
    claimed: HashMap<String, u64>,
}

impl Pending {
    /// Take one input: a firing joins (once per key), a new account clears.
    fn take(&mut self, input: Input) {
        match input {
            Input::Watch(account) => {
                self.account = account;
                self.firings.clear();
                self.claimed.clear();
            }
            Input::Fire(firing) => {
                self.firings.entry(firing.key.clone()).or_insert(firing);
            }
        }
    }

    /// Read the log and plan every held firing as host `me`, dropping each
    /// one that is planned to spawn or is already done; claimed and waiting
    /// ones stay for the next tick.
    fn plan(&mut self, ndb: &Ndb, me: &str) -> Vec<TriggerAction> {
        let Ok(txn) = Transaction::new(ndb) else {
            return Vec::new();
        };
        let now = session_events::now_secs();
        let mut log = TriggerLog::load(
            ndb,
            &txn,
            &self.account,
            now.saturating_sub(LOG_LOOKBACK_SECS),
        );
        self.merge_claimed(&mut log, me, now);
        let actions = plan(self.firings.values(), &log, me, now);
        for action in &actions {
            if let TriggerAction::Claim { key } = action {
                self.claimed.insert(key.clone(), now);
            }
        }
        self.firings.retain(|_, firing| {
            matches!(firing_step(firing, me, now, &log), Step::Claim | Step::Wait)
        });
        actions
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
    /// Firings this process already spawned, so a plan computed before the
    /// spawn reached nostrdb can't spawn it again.
    pub(crate) spawned: HashSet<String>,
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
                let mut pending = Pending {
                    account,
                    firings: BTreeMap::new(),
                    claimed: HashMap::new(),
                };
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
            spawned: HashSet::new(),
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

/// Publish one plan as host `me`: each claim, and the spawn of each firing
/// won, skipping a firing this process already spawned (`spawned`, which a
/// spawn joins once it is published).
///
/// A spawn goes out as an ordinary kind-31989 spawn command addressed to
/// `me`, so the host's command poll materializes it like any other: under
/// the firing's spec, titled (and linked to what it is about, when the event
/// names it), in `cwd`, with the trigger key as its idempotency key, which
/// is also what marks the firing done in the command log.
pub(crate) fn publish(
    engine: &agentium_core::Engine,
    me: &str,
    cwd: &str,
    spawned: &mut HashSet<String>,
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
                if spawned.contains(&firing.key) {
                    continue;
                }
                tracing::info!("spec triggers: spawning {}", firing.key);
                let opts = session_events::SpawnOptions {
                    title: Some(&firing.title),
                    prompt: Some(&firing.prompt),
                    idempotency_key: Some(&firing.key),
                    issue_url: firing.issue_url.as_deref(),
                    spec: Some(&firing.spec),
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
                spawned.insert(firing.key);
            }
        }
    }
}

/// Drain `bus` and hand `scheduler` every firing its events cause across
/// `specs`, each marked shared by its source's registered spec (a source
/// with none is host-local).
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
        let shared = bus.spec(&event.source).is_some_and(|s| s.shared);
        for firing in firings(event, shared, &specs) {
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
            &mut scheduler.spawned,
            actions,
        );
    }
}

#[cfg(test)]
mod tests;
