//! A session's kind-1988 note bookkeeping (headway:notedeck/hammer-evolve-knee,
//! headway:notedeck/cushion-audit-embark, headway:dave/use-snack-body).
//!
//! Every reader and writer of a session's notes goes through [`NoteLedger`],
//! which keeps two questions apart:
//! - **own**: did this host publish the note? A note counts as published
//!   once nostrdb commits it, not when it is handed to nostrdb: ingest only
//!   queues it, and validation, the PNS unwrap and storage run later on
//!   nostrdb's writer thread. Its side effects ran when it was published, so
//!   the poll skips its echo and the outbound fan-out has already sent its
//!   envelope;
//! - **delivered**: has the note been processed, because the poll handed it
//!   over ([`NoteLedger::deliver`]) or a restore installed it as history
//!   ([`NoteLedger::install_history`])?
//!
//! Both are keyed by the [`NoteKey`] nostrdb stored the note under. Only a
//! note still on its way into nostrdb is keyed by its id: it is in flight
//! ([`NoteLedger::publish`]) until its own subscription or the conversation
//! poll shows nostrdb committed it, or until [`COMMIT_DEADLINE`] passes
//! without that and [`NoteLedger::settle`] calls it rejected. The reconcile at
//! rest waits for nothing else to be in flight.
//!
//! A rebuild answers neither question. It folds what the poll has passed,
//! and the one thing it records is which of this host's notes it couldn't
//! show ([`NoteLedger::unshow_unfolded`]), so the poll shows them on arrival.
//! A note the rebuild folds before the poll reaches it is still undelivered,
//! and the poll still processes it.
//!
//! Beside those, the ledger holds how far the poll has got
//! ([`NoteLedger::through`]), which caps what a rebuild folds.

use agentium_core::session_loader::LoadedSession;
use nostrdb::{Ndb, Note, NoteKey, Subscription, Transaction};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// How long a note this host published may stay in flight before
/// [`NoteLedger::settle`] calls it rejected.
///
/// nostrdb commits a note well under a millisecond after it is handed over,
/// so this is a bound, not an estimate: the slack covers a writer busy with a
/// large backfill batch. A note nostrdb refuses (a bad signature, an envelope
/// it can't unwrap, a note it fails to store) never fires its subscription, so
/// silence past this is how a rejection shows; nostrdb's ingest has no call
/// that reports one.
pub(crate) const COMMIT_DEADLINE: Duration = Duration::from_secs(1);

/// A note the conversation poll handed a session: where nostrdb stored it,
/// and its id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Delivered {
    /// Where nostrdb stored the note.
    pub key: NoteKey,
    /// The note's id.
    pub id: [u8; 32],
}

impl Delivered {
    /// The delivery record for a note read from nostrdb. `None` for a note
    /// that has no key, which can't have come through the poll.
    pub fn of(note: &Note) -> Option<Self> {
        Some(Delivered {
            key: note.key()?,
            id: *note.id(),
        })
    }
}

/// What [`NoteLedger::deliver`] made of a note the poll handed over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// Not processed before: the poll processes it.
    New,
    /// The echo of a note this host published. Its side effects already ran
    /// when it was published, so the poll skips it.
    Own,
    /// Delivered before, or installed as history: the poll skips it.
    Again,
}

/// A note this host handed to nostrdb that nostrdb hasn't committed yet.
#[derive(Debug)]
struct InFlight {
    /// When it was handed to nostrdb, which [`COMMIT_DEADLINE`] counts from.
    published: Instant,
    /// A subscription on its id, taken before it was handed over, which fires
    /// when nostrdb commits it. `None` when there is none to wait on: the note
    /// was handed over before the ledger saw it (the engine wrote it), so a
    /// subscription could miss the commit, or nostrdb wouldn't subscribe.
    /// [`NoteLedger::settle`] then looks the note up by id each pass.
    sub: Option<Subscription>,
    /// The last rebuild couldn't fold it, so the poll shows it on arrival.
    unshown: bool,
}

/// What one [`NoteLedger::settle`] pass found.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Settled {
    /// Notes nostrdb committed.
    pub committed: usize,
    /// Notes nostrdb never committed by the deadline: rejected.
    pub rejected: usize,
}

/// Which of a session's notes this host published, which have been processed,
/// which of its own are still on their way into nostrdb, and how far the poll
/// has got.
#[derive(Debug, Default)]
pub(crate) struct NoteLedger {
    /// Notes this host published, once nostrdb committed them, for the life of
    /// the session. A restored session starts with none: what it published
    /// before is history.
    own: HashSet<NoteKey>,
    /// Notes this host handed to nostrdb that it hasn't committed yet, by id.
    in_flight: HashMap<[u8; 32], InFlight>,
    /// Notes that missed [`COMMIT_DEADLINE`]. Kept so one that commits late
    /// after all is still recognised as own when the poll brings it, rather
    /// than processed as a note from another device. Only ever as big as the
    /// session's rejections.
    rejected: HashSet<[u8; 32]>,
    /// Subscriptions of notes the poll's echo settled, left for the next
    /// [`settle`](Self::settle) to drop, since [`deliver`](Self::deliver) has
    /// no ndb to drop them with.
    retired_subs: Vec<Subscription>,
    /// Own notes the last rebuild couldn't fold, because nostrdb hadn't
    /// committed them: the poll treats their arrival as new, so it shows them.
    unshown_own: HashSet<NoteKey>,
    /// Notes the poll handed over, or a restore installed as history.
    delivered: HashSet<NoteKey>,
    /// Newest note the conversation poll has handed this session, or a
    /// restore installed into its chat.
    ///
    /// nostrdb delivers notes in the order it stores them, and a restore
    /// loads only notes the poll has already passed, so every note of this
    /// session stored at or before this key has been through the poll or that
    /// restore. A rebuild folds only up to here: a note stored since is still
    /// on its way through the poll, which runs its side effects (a remote user
    /// message is dispatched and fanned out from there). `None` until the
    /// first note arrives.
    through: Option<NoteKey>,
}

impl NoteLedger {
    /// Hold a note this host just handed to nostrdb at `now` as in flight,
    /// until nostrdb commits it or [`COMMIT_DEADLINE`] passes. `sub` is a
    /// subscription on its id taken before it was handed over, or `None` to
    /// have [`settle`](Self::settle) look the note up instead (see
    /// [`InFlight::sub`]); the ledger drops it once the note settles.
    pub fn publish(&mut self, id: [u8; 32], sub: Option<Subscription>, now: Instant) {
        let note = InFlight {
            published: now,
            sub,
            unshown: false,
        };
        if let Some(replaced) = self.in_flight.insert(id, note) {
            // The same note handed over twice: one subscription is enough.
            self.retired_subs.extend(replaced.sub);
        }
    }

    /// Take nostrdb's word that it committed the in-flight (or rejected)
    /// note `id` at `key`: it is own from now on. Returns whether it was
    /// waiting. Its subscription, if any, is left for [`settle`](Self::settle)
    /// to drop.
    fn commit(&mut self, id: &[u8; 32], key: NoteKey) -> bool {
        let unshown = match self.in_flight.remove(id) {
            Some(note) => {
                self.retired_subs.extend(note.sub);
                note.unshown
            }
            None if self.rejected.remove(id) => false,
            None => return false,
        };
        self.own.insert(key);
        if unshown {
            self.unshown_own.insert(key);
        }
        true
    }

    /// Settle the in-flight notes nostrdb has answered for: one whose
    /// subscription fired, or that nostrdb has stored when looked up by id,
    /// is committed, and one still missing past [`COMMIT_DEADLINE`] is
    /// rejected. A note with a subscription is looked up only at its
    /// deadline (a duplicate of a stored note never fires one); one without
    /// is looked up each pass. Drops the subscriptions of settled notes.
    ///
    /// Run once a frame, before the conversation poll. It never waits: each
    /// subscription is polled, not awaited, and a read transaction is opened
    /// only when a note needs looking up. With nothing in flight it costs two
    /// emptiness checks.
    pub fn settle(&mut self, ndb: &Ndb, now: Instant) -> Settled {
        for sub in self.retired_subs.drain(..) {
            unsubscribe(ndb, sub);
        }
        let mut settled = Settled::default();
        if self.in_flight.is_empty() {
            return settled;
        }

        let mut txn: Option<Transaction> = None;
        let Self {
            own,
            in_flight,
            rejected,
            unshown_own,
            ..
        } = self;
        in_flight.retain(|id, note| {
            let mut key = note
                .sub
                .and_then(|sub| ndb.poll_for_notes(sub, 1).first().copied());
            let overdue = now.saturating_duration_since(note.published) >= COMMIT_DEADLINE;
            if key.is_none() && (note.sub.is_none() || overdue) {
                if txn.is_none() {
                    txn = Transaction::new(ndb).ok();
                }
                let Some(txn) = &txn else {
                    // No read transaction this pass: ask again next pass.
                    return true;
                };
                key = ndb.get_notekey_by_id(txn, id).ok();
            }
            if let Some(key) = key {
                own.insert(key);
                if note.unshown {
                    unshown_own.insert(key);
                }
                settled.committed += 1;
            } else if overdue {
                tracing::error!(
                    note = hex::encode(id),
                    "nostrdb never committed a published note"
                );
                rejected.insert(*id);
                settled.rejected += 1;
            } else {
                return true;
            }
            if let Some(sub) = note.sub {
                unsubscribe(ndb, sub);
            }
            false
        });
        settled
    }

    /// Take a note the poll handed over, and say whether the poll should
    /// process it.
    ///
    /// Whatever it is, its arrival means nostrdb has committed it and the poll
    /// has passed it, so it is delivered and a rebuild may fold it. An
    /// in-flight note of this host's is committed by it, so the poll's echo
    /// and the note's own subscription agree whichever nostrdb fires first.
    /// An own note the last rebuild couldn't show
    /// ([`unshow_unfolded`](Self::unshow_unfolded)) arrives as
    /// [`Delivery::New`], so the poll shows it.
    pub fn deliver(&mut self, note: Delivered) -> Delivery {
        self.commit(&note.id, note.key);
        self.through = self.through.max(Some(note.key));
        let first = self.delivered.insert(note.key);
        if self.own.contains(&note.key) && !self.unshown_own.remove(&note.key) {
            Delivery::Own
        } else if first {
            Delivery::New
        } else {
            Delivery::Again
        }
    }

    /// Whether this host published the note, so the outbound fan-out has
    /// already sent its envelope. A note still in flight, or one that missed
    /// its deadline, is this host's too.
    pub fn is_own(&self, note: Delivered) -> bool {
        self.own.contains(&note.key)
            || self.in_flight.contains_key(&note.id)
            || self.rejected.contains(&note.id)
    }

    /// Every note this host published that nostrdb committed, for the
    /// rebuild's cap exception: one stored past [`through`](Self::through) is
    /// folded anyway when it's in here, since it has no side effect left for
    /// the poll to run.
    pub fn own(&self) -> &HashSet<NoteKey> {
        &self.own
    }

    /// Notes the poll handed over or a restore installed.
    #[cfg(test)]
    pub fn delivered(&self) -> &HashSet<NoteKey> {
        &self.delivered
    }

    /// How many notes this host handed to nostrdb that haven't been rejected:
    /// committed or still in flight.
    #[cfg(test)]
    pub fn published(&self) -> usize {
        self.own.len() + self.in_flight.len()
    }

    /// The ids of every note this host handed to nostrdb that wasn't
    /// rejected: in flight, or committed (read back from `ndb` by key).
    #[cfg(test)]
    pub fn published_ids(&self, ndb: &Ndb) -> HashSet<[u8; 32]> {
        let txn = Transaction::new(ndb).unwrap();
        let committed = self
            .own
            .iter()
            .map(|key| *ndb.get_note_by_key(&txn, *key).unwrap().id());
        self.in_flight.keys().copied().chain(committed).collect()
    }

    /// Note which of this host's notes `loaded`, what a rebuild just showed,
    /// left out. An in-flight note it didn't fold, the poll shows when it
    /// arrives; one it did, the poll skips as its own. A committed own note
    /// it folded is shown, so the poll skips that one too.
    pub fn unshow_unfolded(&mut self, loaded: &LoadedSession) {
        for (id, note) in &mut self.in_flight {
            note.unshown = !loaded.note_ids.contains(id);
        }
        self.unshown_own
            .retain(|key| !loaded.note_keys.contains(key));
    }

    /// Install what a restore loaded as the session's history: its notes are
    /// delivered, so the poll skips them, and [`through`](Self::through)
    /// covers them. A restore loads only notes the poll has passed (see
    /// [`ConversationFeed`](crate::conversation_feed::ConversationFeed)), so
    /// none of them is still to come through the poll. A rebuild never calls
    /// this.
    pub fn install_history(&mut self, loaded: &LoadedSession) {
        self.delivered.extend(loaded.note_keys.iter().copied());
        self.through = self.through.max(loaded.max_key);
    }

    /// When the oldest note still in flight reaches [`COMMIT_DEADLINE`], so
    /// the host can wake to settle it. `None` with nothing in flight.
    pub fn deadline(&self) -> Option<Instant> {
        let oldest = self.in_flight.values().map(|note| note.published).min()?;
        Some(oldest + COMMIT_DEADLINE)
    }

    /// Every note this host handed to nostrdb has settled: committed, or
    /// rejected at its deadline. The reconcile at rest waits for this.
    pub fn all_settled(&self) -> bool {
        self.in_flight.is_empty()
    }

    /// Newest note the poll has handed over or a restore has installed.
    /// `None` until the first.
    pub fn through(&self) -> Option<NoteKey> {
        self.through
    }
}

/// Drop a subscription the ledger took. nostrdb-rs asks for a mutable handle
/// to unsubscribe, which an `Ndb` clone (a refcount bump) gives.
fn unsubscribe(ndb: &Ndb, sub: Subscription) {
    if let Err(err) = ndb.clone().unsubscribe(sub) {
        tracing::warn!("failed to drop a publish's commit subscription: {err:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_config, test_secret_key};
    use agentium_core::session_events::{build_live_event, LiveEventTags, ThreadingState};
    use tempfile::TempDir;

    fn delivered(key: u64, id: u8) -> Delivered {
        Delivered {
            key: NoteKey::new(key),
            id: [id; 32],
        }
    }

    /// What a rebuild loaded, by the ids and keys of the notes it folded.
    fn loaded(ids: &[u8], keys: &[u64]) -> LoadedSession {
        LoadedSession {
            messages: Vec::new(),
            orders: Vec::new(),
            root_note_id: None,
            last_note_id: None,
            permissions: crate::session::PermissionTracker::new(),
            note_ids: ids.iter().map(|id| [*id; 32]).collect(),
            note_keys: keys.iter().copied().map(NoteKey::new).collect(),
            max_order: None,
            max_key: keys.iter().copied().map(NoteKey::new).max(),
            turns: Vec::new(),
        }
    }

    /// A note never processed is new, an own note's echo is own however often
    /// it comes, and any other note delivered before is again; every delivery
    /// advances `through`, never backwards. The echo of an in-flight note is
    /// its commit.
    #[test]
    fn deliver_says_new_own_or_again() {
        let mut ledger = NoteLedger::default();
        ledger.publish([1; 32], None, Instant::now());

        assert_eq!(ledger.deliver(delivered(5, 2)), Delivery::New);
        assert_eq!(ledger.deliver(delivered(3, 1)), Delivery::Own);
        assert!(ledger.all_settled(), "the echo committed the own note");
        assert_eq!(*ledger.own(), HashSet::from([NoteKey::new(3)]));
        assert_eq!(ledger.through(), Some(NoteKey::new(5)), "never backwards");

        assert_eq!(ledger.deliver(delivered(5, 2)), Delivery::Again);
        assert_eq!(ledger.deliver(delivered(3, 1)), Delivery::Own);
        assert_eq!(ledger.deliver(delivered(7, 3)), Delivery::New);
        assert_eq!(ledger.through(), Some(NoteKey::new(7)));
        assert_eq!(
            *ledger.delivered(),
            HashSet::from([3, 5, 7].map(NoteKey::new))
        );
    }

    /// An in-flight note a rebuild couldn't fold is new on arrival, so the
    /// poll shows it; one it folded is own. Neither is delivered by the
    /// rebuild, and a later rebuild that folds the first takes it back off the
    /// unshown.
    #[test]
    fn an_unfolded_own_note_is_new_on_arrival() {
        let mut ledger = NoteLedger::default();
        let now = Instant::now();
        ledger.publish([1; 32], None, now);
        ledger.publish([2; 32], None, now);
        ledger.publish([3; 32], None, now);

        ledger.unshow_unfolded(&loaded(&[2], &[2]));
        assert!(ledger.is_own(delivered(1, 1)), "still the host's own");
        assert!(ledger.delivered().is_empty(), "the rebuild claims nothing");
        ledger.unshow_unfolded(&loaded(&[2, 3], &[2, 3]));

        assert_eq!(ledger.deliver(delivered(1, 1)), Delivery::New);
        assert_eq!(ledger.deliver(delivered(2, 2)), Delivery::Own);
        assert_eq!(ledger.deliver(delivered(3, 3)), Delivery::Own);
        assert_eq!(ledger.through(), Some(NoteKey::new(3)));
    }

    /// A restore's history is delivered and moves `through`; none of it is
    /// own, so its notes would be fanned out by a poll that met them.
    #[test]
    fn installed_history_is_delivered_not_own() {
        let mut ledger = NoteLedger::default();
        ledger.install_history(&loaded(&[4], &[9]));

        assert_eq!(ledger.through(), Some(NoteKey::new(9)));
        assert!(!ledger.is_own(delivered(9, 4)));
        assert_eq!(ledger.deliver(delivered(9, 4)), Delivery::Again);
    }

    /// A fresh ndb in a temp dir, kept alive with it, that unwraps the test
    /// account's PNS notes.
    struct TempNdb {
        _dir: TempDir,
        ndb: Ndb,
    }

    impl TempNdb {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            let ndb = Ndb::new(dir.path().to_str().unwrap(), &test_config()).unwrap();
            // nostrdb unwraps only the PNS envelopes of a key it holds.
            assert!(
                ndb.add_key(&test_secret_key()),
                "ndb must accept the PNS key"
            );
            TempNdb { _dir: dir, ndb }
        }
    }

    /// A signed kind-1988 note, built the way a live row's is.
    fn note(content: &str) -> agentium_core::session_events::BuiltEvent {
        build_live_event(
            content,
            "assistant",
            "ledger-test",
            None,
            LiveEventTags::default(),
            &mut ThreadingState::new(),
            &test_secret_key(),
        )
        .unwrap()
    }

    /// Hand `json` to nostrdb the way the host's private-note path does,
    /// with a subscription on `id` taken first, and hold it as in flight.
    fn publish(ledger: &mut NoteLedger, ndb: &Ndb, id: [u8; 32], json: &str, now: Instant) {
        let sub = ndb
            .subscribe(&[nostrdb::Filter::new().ids([&id]).build()])
            .ok();
        notedeck::write_private_note(ndb, &test_secret_key(), json).unwrap();
        ledger.publish(id, sub, now);
    }

    /// A note nostrdb commits is own by the key it was stored under once its
    /// subscription fires, and its echo through the poll is skipped as own.
    #[tokio::test]
    async fn a_committed_note_is_own_by_its_key() {
        let TempNdb { _dir, ndb } = TempNdb::new();
        let mut ledger = NoteLedger::default();
        let note = note("hello");
        let start = Instant::now();
        publish(&mut ledger, &ndb, note.note_id, &note.note_json, start);
        assert!(!ledger.all_settled(), "in flight until nostrdb commits it");

        // Wait on the commit with a subscription of the test's own (one wait
        // per subscription), then let the ledger poll its own.
        let watch = ndb
            .subscribe(&[nostrdb::Filter::new().ids([&note.note_id]).build()])
            .unwrap();
        let key = {
            let txn = Transaction::new(&ndb).unwrap();
            ndb.get_notekey_by_id(&txn, &note.note_id).ok()
        };
        let key = match key {
            Some(key) => key,
            None => ndb
                .wait_for_notes(watch, 1)
                .await
                .unwrap()
                .into_iter()
                .next()
                .unwrap(),
        };

        assert_eq!(
            ledger.settle(&ndb, start),
            Settled {
                committed: 1,
                rejected: 0
            }
        );
        assert!(ledger.all_settled());
        assert_eq!(*ledger.own(), HashSet::from([key]));
        assert_eq!(
            ledger.deliver(Delivered {
                key,
                id: note.note_id
            }),
            Delivery::Own
        );
    }

    /// A note nostrdb rejects (here, a bad signature) never commits. Past the
    /// deadline it is settled as rejected, so the reconcile at rest isn't held
    /// by it; until then it stays in flight. Were it to commit after all, the
    /// poll would still skip it as this host's.
    #[test]
    fn a_rejected_note_settles_at_the_deadline() {
        let TempNdb { _dir, ndb } = TempNdb::new();
        let mut ledger = NoteLedger::default();
        let note = note("forged");
        let mut event: serde_json::Value = serde_json::from_str(&note.note_json).unwrap();
        event["sig"] = serde_json::Value::String("00".repeat(64));
        let start = Instant::now();
        publish(&mut ledger, &ndb, note.note_id, &event.to_string(), start);

        let early = start + COMMIT_DEADLINE - Duration::from_millis(1);
        assert_eq!(ledger.settle(&ndb, early), Settled::default());
        assert!(!ledger.all_settled(), "silence before the deadline is slow");

        let late = start + COMMIT_DEADLINE;
        assert_eq!(
            ledger.settle(&ndb, late),
            Settled {
                committed: 0,
                rejected: 1
            }
        );
        assert!(ledger.all_settled(), "the reconcile isn't held");
        assert!(ledger.own().is_empty(), "never published");
        assert_eq!(ledger.published(), 0);

        let late_commit = delivered(4, 0);
        let late_commit = Delivered {
            id: note.note_id,
            ..late_commit
        };
        assert!(ledger.is_own(late_commit));
        assert_eq!(ledger.deliver(late_commit), Delivery::Own);
    }
}
