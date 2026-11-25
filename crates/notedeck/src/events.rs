//! The host's event bus: where triggers come from.
//!
//! Anything can emit an [`Event`]. An app registers [`EventSource`]s at
//! startup ([`App::event_sources`](crate::App::event_sources)), the way it
//! registers its tools, and the host starts each one for the selected account.
//! A source writes what it sees into an [`EventSink`], from any thread, and
//! the sink wakes the host. The host keeps what arrives on its [`EventBus`]
//! until the one consumer (Dave, matching events against its specs'
//! triggers) [`drain`](EventBus::drain)s it from
//! [`AppContext::events`](crate::AppContext::events).
//!
//! ```text
//!  App::event_sources ─▶ EventBus::register
//!                           │ run_for(account)   (every tick; restarts on switch)
//!                           ▼
//!  source thread ◀─ SourceCtx { ndb, account, sink, stop }
//!       │ sink.emit(Event)            ext/<name> (nd socket) ─ external_sink().emit
//!       ▼                                       │
//!  channel ──────────── pump (every tick) ◀─────┘
//!                           ▼
//!                  pending (bounded, oldest dropped)
//!                           ▼
//!                  ctx.events.drain()  ─▶ Dave
//! ```
//!
//! The host knows no kind of event, only sources by name; what an event means
//! is between its source and the triggers that bind to it.
//!
//! **Lifecycle.** Sources run for one account at a time. When the selected
//! account changes the host stops every source (their [`StopSignal`] trips),
//! drops what they emitted that nobody drained, and starts them again for the
//! new account. An event a stopped run emits late is dropped too, so the
//! consumer never sees one account's event while another is selected. Events
//! from an [external sink](EventBus::external_sink) belong to no run and
//! survive a switch.

use std::collections::VecDeque;
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use nostrdb::Ndb;
use nostrdb_net::Pubkey;
use serde::Serialize;

use crate::Waker;

pub use agentium_core::events::{is_source_name, Event};

/// How many undrained events the bus keeps before it drops the oldest.
pub const DEFAULT_CAPACITY: usize = 1024;

/// Which start of the sources an event came from, so the bus can drop what a
/// stopped run emits after it was stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// From outside the registered sources (the nd socket): no account run,
    /// kept across account switches.
    External,
    /// From the sources started for one account; the number counts starts.
    Run(u64),
}

/// An event on its way through the bus, with where it came from.
struct Emitted {
    origin: Origin,
    event: Event,
}

/// Where a source writes its events. Cheap to clone, and `Send`, so a worker
/// thread or a tokio task holds one; [`emit`](Self::emit) queues the event on
/// the host's bus and wakes the host to deliver it.
#[derive(Clone)]
pub struct EventSink {
    tx: Sender<Emitted>,
    origin: Origin,
    waker: Waker,
}

/// The bus a sink writes to is gone: the host shut down. A source seeing this
/// should end, since nothing will read what it emits again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusClosed;

impl std::fmt::Display for BusClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the event bus is closed")
    }
}

impl std::error::Error for BusClosed {}

impl EventSink {
    /// Queue `event` on the host's bus and wake the host. Never blocks.
    pub fn emit(&self, event: Event) -> Result<(), BusClosed> {
        self.tx
            .send(Emitted {
                origin: self.origin,
                event,
            })
            .map_err(|_| BusClosed)?;
        self.waker.wake();
        Ok(())
    }
}

impl std::fmt::Debug for EventSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventSink")
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

/// Who can cause a source's events, which decides what a trigger bound to it
/// may be given (card 7 of the triggers epic reads it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// Only the account itself: a card it filed coming due, a cron it set up.
    Owner,
    /// Anyone who can reach the account: a DM, a mention.
    Anyone,
}

/// One key a source puts in its events' [`meta`](Event::meta), and what it
/// holds, so a spec author knows what a trigger can match and fill a prompt
/// with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MetaField {
    /// The meta key, e.g. `label`.
    pub name: String,
    /// What its values are, e.g. "the card's labels".
    pub description: String,
}

/// What a source is: what `nd events sources` lists, and what Dave reads to
/// decide how to dispatch its events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EventSourceSpec {
    /// Its name, `<app>/<name>` (see [`is_source_name`]), e.g.
    /// `headway/card_due`. What a trigger's `source` names.
    pub name: String,
    /// What it emits and when, for a person or model reading the list.
    pub description: String,
    /// The meta keys its events carry.
    pub meta: Vec<MetaField>,
    /// Whether every host of the account sees the same events (a card coming
    /// due is seen by each notedeck syncing the board), so Dave claims an
    /// event before acting on it; `false` when only this host sees it.
    pub shared: bool,
    /// Who can cause its events.
    pub cause: Cause,
}

/// Trips when the host stops a source: the selected account changed, or the
/// host shut down. A source's thread waits on it between polls and ends once
/// it trips.
pub struct StopSignal {
    /// Never sent on: the host holds the sender and drops it to stop, which
    /// disconnects this.
    rx: Receiver<()>,
}

impl StopSignal {
    /// Whether the host has stopped this source.
    pub fn is_stopped(&self) -> bool {
        matches!(self.rx.try_recv(), Err(TryRecvError::Disconnected))
    }

    /// Sleep up to `timeout`, returning early if stopped. `true` while the
    /// source should keep running, so a polling source loops on
    /// `while stop.wait(interval) { … }`.
    pub fn wait(&self, timeout: Duration) -> bool {
        match self.rx.recv_timeout(timeout) {
            Err(RecvTimeoutError::Timeout) | Ok(()) => true,
            Err(RecvTimeoutError::Disconnected) => false,
        }
    }

    /// Block until stopped, for a source whose work happens elsewhere (a
    /// subscription's callback) and whose thread only holds it open.
    pub fn wait_stopped(&self) {
        while self.rx.recv().is_ok() {}
    }
}

/// What a source is started with: everything it may read, for one account,
/// and where to write.
pub struct SourceCtx {
    /// The host's nostrdb, to query and subscribe to.
    pub ndb: Ndb,
    /// The account this run is for: its events are this account's.
    pub account: Pubkey,
    /// Where its events go.
    pub sink: EventSink,
    /// Trips when this run ends; the source must end with it.
    pub stop: StopSignal,
}

/// A source an app registers: its [`spec`](Self::spec) and how to start it.
pub struct EventSource {
    /// What it is.
    pub spec: EventSourceSpec,
    /// Starts one run: called on the UI thread, so it must return at once,
    /// spawning a thread or task for any waiting it does. Called again for
    /// each account the host switches to.
    start: Box<dyn Fn(SourceCtx)>,
}

impl EventSource {
    /// A source named by `spec`, started by `start` (see [`SourceCtx`]).
    pub fn new(spec: EventSourceSpec, start: impl Fn(SourceCtx) + 'static) -> Self {
        Self {
            spec,
            start: Box::new(start),
        }
    }
}

/// Why [`EventBus::register`] refused a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterError {
    /// Its name isn't `<app>/<name>` (see [`is_source_name`]).
    BadName(String),
    /// Another source already goes by its name.
    Duplicate(String),
}

impl std::fmt::Display for RegisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadName(name) => write!(f, "event source name {name:?} is not <app>/<name>"),
            Self::Duplicate(name) => write!(f, "event source {name:?} is already registered"),
        }
    }
}

impl std::error::Error for RegisterError {}

/// The sources running for one account.
struct Running {
    account: Pubkey,
    /// What their sinks stamp on their events.
    run: u64,
    /// Kept so a source registered while running can start for this account.
    ndb: Ndb,
    /// Dropped to stop them: every [`StopSignal`] of this run disconnects.
    _stop: Sender<()>,
    /// Cloned into each [`StopSignal`] of this run.
    stop_rx: Receiver<()>,
}

/// The host's event bus: the registered sources, which account they run for,
/// and the events they emitted that the consumer hasn't drained yet. See the
/// [module docs](self).
pub struct EventBus {
    tx: Sender<Emitted>,
    rx: Receiver<Emitted>,
    waker: Waker,
    sources: Vec<EventSource>,
    pending: VecDeque<Emitted>,
    capacity: usize,
    running: Option<Running>,
    /// How many runs have started, so each gets its own number.
    runs: u64,
}

impl EventBus {
    /// An empty bus whose sinks wake the host through `waker`, keeping up to
    /// [`DEFAULT_CAPACITY`] undrained events.
    pub fn new(waker: Waker) -> Self {
        Self::with_capacity(waker, DEFAULT_CAPACITY)
    }

    /// An empty bus keeping up to `capacity` undrained events (at least one).
    pub fn with_capacity(waker: Waker, capacity: usize) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        Self {
            tx,
            rx,
            waker,
            sources: Vec::new(),
            pending: VecDeque::new(),
            capacity: capacity.max(1),
            running: None,
            runs: 0,
        }
    }

    /// Add `source`. If sources are already running for an account, it starts
    /// for that account now; otherwise with the rest on the next
    /// [`run_for`](Self::run_for).
    pub fn register(&mut self, source: EventSource) -> Result<(), RegisterError> {
        let name = &source.spec.name;
        if !is_source_name(name) {
            return Err(RegisterError::BadName(name.clone()));
        }
        if self.spec(name).is_some() {
            return Err(RegisterError::Duplicate(name.clone()));
        }
        if let Some(running) = &self.running {
            self.start(&source, running);
        }
        self.sources.push(source);
        Ok(())
    }

    /// The registered sources' specs, in registration order.
    pub fn sources(&self) -> impl Iterator<Item = &EventSourceSpec> {
        self.sources.iter().map(|source| &source.spec)
    }

    /// The spec of the source named `name`, if one is registered.
    pub fn spec(&self, name: &str) -> Option<&EventSourceSpec> {
        self.sources().find(|spec| spec.name == name)
    }

    /// The account the sources are running for, if any.
    pub fn account(&self) -> Option<&Pubkey> {
        self.running.as_ref().map(|running| &running.account)
    }

    /// A sink for events from outside the registered sources (the nd socket):
    /// they belong to no account run, so they survive an account switch.
    pub fn external_sink(&self) -> EventSink {
        self.sink(Origin::External)
    }

    /// Run the sources for `account`, or for none. The host calls this every
    /// tick with the selected account; it does nothing unless that changed.
    /// On a change it stops the running sources, drops their undrained
    /// events, and starts every source for the new account.
    #[profiling::function]
    pub fn run_for(&mut self, ndb: &Ndb, account: Option<&Pubkey>) {
        if self.account() == account {
            return;
        }
        self.stop();
        let Some(account) = account else {
            return;
        };
        self.runs += 1;
        let (stop, stop_rx) = crossbeam_channel::bounded(0);
        let running = Running {
            account: *account,
            run: self.runs,
            ndb: ndb.clone(),
            _stop: stop,
            stop_rx,
        };
        for source in &self.sources {
            self.start(source, &running);
        }
        self.running = Some(running);
    }

    /// Stop the running sources, if any, and drop what they emitted that
    /// wasn't drained.
    pub fn stop(&mut self) {
        let Some(running) = self.running.take() else {
            return;
        };
        let stale = Origin::Run(running.run);
        drop(running);
        self.pending.retain(|emitted| emitted.origin != stale);
    }

    /// Move what the sinks sent into the pending queue, dropping events from
    /// stopped runs and, past the capacity, the oldest. The host calls this
    /// every tick so an undrained bus stays bounded; [`drain`](Self::drain)
    /// calls it too.
    #[profiling::function]
    pub fn pump(&mut self) {
        let current = self
            .running
            .as_ref()
            .map(|running| Origin::Run(running.run));
        while let Ok(emitted) = self.rx.try_recv() {
            if emitted.origin != Origin::External && Some(emitted.origin) != current {
                tracing::debug!(
                    "dropping {} event {:?} from a stopped run",
                    emitted.event.source,
                    emitted.event.key
                );
                continue;
            }
            if self.pending.len() >= self.capacity {
                if let Some(oldest) = self.pending.pop_front() {
                    tracing::warn!(
                        "event bus full ({} undrained): dropping {} event {:?}",
                        self.capacity,
                        oldest.event.source,
                        oldest.event.key
                    );
                }
            }
            self.pending.push_back(emitted);
        }
    }

    /// Take every event emitted so far, oldest first.
    pub fn drain(&mut self) -> impl Iterator<Item = Event> + '_ {
        self.pump();
        self.pending.drain(..).map(|emitted| emitted.event)
    }

    /// How many events are waiting to be drained (as of the last
    /// [`pump`](Self::pump)).
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// Whether no event is waiting (as of the last [`pump`](Self::pump)).
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// A sink stamping its events with `origin`.
    fn sink(&self, origin: Origin) -> EventSink {
        EventSink {
            tx: self.tx.clone(),
            origin,
            waker: self.waker.clone(),
        }
    }

    /// Start one run of `source` for `running`'s account.
    fn start(&self, source: &EventSource, running: &Running) {
        tracing::debug!("starting event source {}", source.spec.name);
        (source.start)(SourceCtx {
            ndb: running.ndb.clone(),
            account: running.account,
            sink: self.sink(Origin::Run(running.run)),
            stop: StopSignal {
                rx: running.stop_rx.clone(),
            },
        });
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::test_util::TempNdb;

    const WAIT: Duration = Duration::from_secs(5);

    /// A spec named `name`, with nothing else to say.
    fn spec(name: &str) -> EventSourceSpec {
        EventSourceSpec {
            name: name.to_owned(),
            description: "a test source".to_owned(),
            meta: vec![MetaField {
                name: "account".to_owned(),
                description: "the run's account, hex".to_owned(),
            }],
            shared: false,
            cause: Cause::Owner,
        }
    }

    /// An event from `source` keyed `key`.
    fn event(source: &str, key: &str) -> Event {
        Event {
            source: source.to_owned(),
            key: key.to_owned(),
            content: String::new(),
            meta: BTreeMap::new(),
        }
    }

    /// What the fake source reports from its thread.
    enum Report {
        /// A run started, for this account (hex).
        Started(String),
        /// A run's thread ended, for this account (hex).
        Exited(String),
    }

    /// A source like a real one: each run spawns a thread that emits one
    /// `test/tick` event naming its account, then waits on its stop signal
    /// and reports when its thread ends.
    fn fake_source(reports: Sender<Report>) -> EventSource {
        EventSource::new(spec("test/tick"), move |ctx: SourceCtx| {
            let reports = reports.clone();
            std::thread::spawn(move || {
                let account = ctx.account.hex();
                let mut tick = event("test/tick", "first");
                tick.meta
                    .insert("account".to_owned(), vec![account.clone()]);
                ctx.sink.emit(tick).expect("bus open");
                let _ = reports.send(Report::Started(account.clone()));
                ctx.stop.wait_stopped();
                let _ = reports.send(Report::Exited(account));
            });
        })
    }

    /// The account each drained event names.
    fn drained_accounts(bus: &mut EventBus) -> Vec<String> {
        bus.drain()
            .map(|event| event.meta["account"][0].clone())
            .collect()
    }

    /// A registered source starts when the bus runs for an account; its event
    /// wakes the host and is what the consumer drains.
    #[test]
    fn a_started_source_emits_and_the_consumer_drains_it() {
        let TempNdb { ndb, dir: _dir } = TempNdb::new();
        let wakes = Arc::new(AtomicUsize::new(0));
        let waker = {
            let wakes = wakes.clone();
            Waker::new(move || {
                wakes.fetch_add(1, Ordering::SeqCst);
            })
        };
        let mut bus = EventBus::new(waker);
        let (reports, reported) = crossbeam_channel::unbounded();
        bus.register(fake_source(reports)).expect("register");
        assert!(
            bus.drain().next().is_none(),
            "nothing runs before an account"
        );

        let alice = Pubkey::new([1; 32]);
        bus.run_for(&ndb, Some(&alice));
        assert!(matches!(
            reported.recv_timeout(WAIT),
            Ok(Report::Started(_))
        ));

        assert_eq!(drained_accounts(&mut bus), vec![alice.hex()]);
        assert!(wakes.load(Ordering::SeqCst) >= 1, "emitting wakes the host");
        assert!(bus.drain().next().is_none(), "a drain takes it once");

        // Same account again: nothing restarts.
        bus.run_for(&ndb, Some(&alice));
        assert!(reported.recv_timeout(Duration::from_millis(50)).is_err());
    }

    /// Switching accounts ends the old run's thread, drops its undrained
    /// events, and starts the source again for the new account.
    #[test]
    fn an_account_switch_stops_the_source_and_starts_it_for_the_new_account() {
        let TempNdb { ndb, dir: _dir } = TempNdb::new();
        let mut bus = EventBus::new(Waker::noop());
        let (reports, reported) = crossbeam_channel::unbounded();
        bus.register(fake_source(reports)).expect("register");

        let alice = Pubkey::new([1; 32]);
        let bob = Pubkey::new([2; 32]);
        bus.run_for(&ndb, Some(&alice));
        assert!(matches!(reported.recv_timeout(WAIT), Ok(Report::Started(a)) if a == alice.hex()));
        bus.pump();
        assert_eq!(bus.len(), 1, "alice's event is pending, undrained");

        bus.run_for(&ndb, Some(&bob));
        let mut exited = None;
        let mut started = None;
        while exited.is_none() || started.is_none() {
            match reported.recv_timeout(WAIT).expect("a report") {
                Report::Exited(account) => exited = Some(account),
                Report::Started(account) => started = Some(account),
            }
        }
        assert_eq!(exited, Some(alice.hex()), "alice's thread ended");
        assert_eq!(started, Some(bob.hex()), "bob's run started");
        assert_eq!(drained_accounts(&mut bus), vec![bob.hex()]);

        // No account: bob's run ends too.
        bus.run_for(&ndb, None);
        assert!(matches!(reported.recv_timeout(WAIT), Ok(Report::Exited(b)) if b == bob.hex()));

        // Dropping the bus (the host shutting down) ends a run as well.
        bus.run_for(&ndb, Some(&alice));
        assert!(matches!(
            reported.recv_timeout(WAIT),
            Ok(Report::Started(_))
        ));
        drop(bus);
        assert!(matches!(reported.recv_timeout(WAIT), Ok(Report::Exited(_))));
    }

    /// An event a run emits after it was stopped never reaches the consumer;
    /// an external one does, across a switch.
    #[test]
    fn a_stopped_runs_late_event_is_dropped_but_external_ones_survive() {
        let TempNdb { ndb, dir: _dir } = TempNdb::new();
        let mut bus = EventBus::new(Waker::noop());
        let kept: Rc<RefCell<Option<EventSink>>> = Rc::default();
        {
            let kept = kept.clone();
            bus.register(EventSource::new(spec("test/late"), move |ctx| {
                *kept.borrow_mut() = Some(ctx.sink);
            }))
            .expect("register");
        }
        let external = bus.external_sink();

        bus.run_for(&ndb, Some(&Pubkey::new([1; 32])));
        let alices = kept.borrow_mut().take().expect("started for alice");
        external.emit(event("ext/cron", "before")).expect("open");
        bus.run_for(&ndb, Some(&Pubkey::new([2; 32])));

        alices.emit(event("test/late", "late")).expect("open");
        external.emit(event("ext/cron", "after")).expect("open");
        let keys: Vec<String> = bus.drain().map(|event| event.key).collect();
        assert_eq!(keys, vec!["before", "after"]);
    }

    /// Past its capacity the bus drops the oldest undrained events.
    #[test]
    fn a_full_bus_drops_the_oldest() {
        let mut bus = EventBus::with_capacity(Waker::noop(), 3);
        let sink = bus.external_sink();
        for key in ["1", "2", "3", "4", "5"] {
            sink.emit(event("ext/cron", key)).expect("open");
        }
        let keys: Vec<String> = bus.drain().map(|event| event.key).collect();
        assert_eq!(keys, vec!["3", "4", "5"]);
    }

    /// A source needs an `<app>/<name>` name nobody else has; one registered
    /// while running starts at once.
    #[test]
    fn register_checks_names_and_starts_late_sources() {
        let TempNdb { ndb, dir: _dir } = TempNdb::new();
        let mut bus = EventBus::new(Waker::noop());
        let started = Rc::new(Cell::new(0));
        let source = |name: &str| {
            let started = started.clone();
            EventSource::new(spec(name), move |_ctx| started.set(started.get() + 1))
        };

        assert_eq!(
            bus.register(source("tick")).unwrap_err(),
            RegisterError::BadName("tick".to_owned())
        );
        bus.register(source("test/tick")).expect("register");
        assert_eq!(
            bus.register(source("test/tick")).unwrap_err(),
            RegisterError::Duplicate("test/tick".to_owned())
        );
        assert_eq!(started.get(), 0);

        bus.run_for(&ndb, Some(&Pubkey::new([1; 32])));
        assert_eq!(started.get(), 1);
        bus.register(source("test/late")).expect("register");
        assert_eq!(started.get(), 2, "starts for the running account");
        let names: Vec<&str> = bus.sources().map(|spec| spec.name.as_str()).collect();
        assert_eq!(names, vec!["test/tick", "test/late"]);
    }
}
