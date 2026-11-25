//! Columns' event sources: what the account's nostr inbox can tell a spec's
//! trigger about. Two, and anyone can cause either:
//!
//! - [`DM_SOURCE`] (`nostr/dm`): a NIP-17 direct message to the account, as
//!   nostrdb unwraps it (a kind-1059 gift wrap addressed to a registered
//!   account key becomes its kind-14 rumor at ingest).
//! - [`MENTION_SOURCE`] (`nostr/mention`): a kind-1 note tagging the account.
//!
//! ```text
//!  relays ─▶ nostrdb ingest ─(1059 unwrapped)─▶ kind 14 #p me ─┐
//!                                              kind 1  #p me ─┤
//!                                                            ▼
//!  worker per source:  query(since) once, then SubscriptionStream ─▶ dm_event / mention_event
//!                                                                     │ skip own notes
//!                                                                     ▼
//!                                                ctx.sink.emit ─▶ host's EventBus ─▶ Dave
//! ```
//!
//! **Subscribed, not polled.** Each run subscribes in nostrdb and emits as
//! notes are ingested. It first emits what the db already holds from the last
//! [`LOOKBACK`] (subscribing before it reads, so nothing lands in the gap), so
//! a host restarted moments after a DM arrived still sees it. Nothing older:
//! a fresh host syncing months of DMs replays none of them, and a DM that
//! arrives while every host of the account is off for longer than that is
//! never a trigger. The filter's `since` is what drops a late-ingested old
//! note too.
//!
//! **Only what this notedeck already receives.** A source reads nostrdb, not
//! relays. The account's gift wraps are fetched by the host's private sync
//! (notedeck's `private_sync`), so DMs arrive with or without the Messages
//! app open; a mention arrives only while something subscribes to the
//! account's notifications (a notifications column, say).
//!
//! **Keyed by note id**, so a DM is one firing however many hosts of the
//! account see it: both sources are `shared`, and Dave claims an event before
//! acting on it. The account's own notes (a DM it sent, which NIP-17 also
//! wraps to itself; a note tagging itself) are never events.
//!
//! **Senders as hex.** A trigger's `from` list is matched exactly against an
//! event's [`FROM_META`](agentium_core::agent_spec::trigger::FROM_META), and
//! both sources put the sender there as 64 lowercase hex characters, never
//! an npub.

use std::collections::HashSet;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nostrdb::{Filter, Ndb, Note, NoteKey, NoteReply, SubscriptionStream, Transaction};
use nostrdb_net::{NoteId, Pubkey};
use notedeck::events::{Cause, Event, EventSource, EventSourceSpec, MetaField, SourceCtx};
use sha2::{Digest, Sha256};

/// The source a direct message to the account is emitted on.
pub const DM_SOURCE: &str = "nostr/dm";

/// The source a note mentioning the account is emitted on.
pub const MENTION_SOURCE: &str = "nostr/mention";

/// The kind of a NIP-17 direct message (the rumor a gift wrap carries).
const DM_KIND: u64 = 14;

/// The kind of a text note.
const TEXT_NOTE_KIND: u64 = 1;

/// How far before a run's start its notes are still events: long enough to
/// cover a restart, short enough that a fresh host replays no history.
pub const LOOKBACK: Duration = Duration::from_secs(60 * 60);

/// How long a worker waits for notes before it looks at its stop signal
/// again: how late it notices the host stopped it.
const STOP_CHECK: Duration = Duration::from_secs(1);

/// The most notes a run's first read emits, and a stream hands over at once.
const BATCH: u32 = 64;

/// Every source Columns registers with the host
/// ([`App::event_sources`](notedeck::App::event_sources)).
pub fn event_sources() -> Vec<EventSource> {
    vec![dm_source(), mention_source()]
}

/// The [`DM_SOURCE`] source.
pub fn dm_source() -> EventSource {
    note_source(NoteSource {
        spec: dm_spec(),
        thread_name: "nostr-dm-source",
        filter: dm_filter,
        event: dm_event,
    })
}

/// The [`MENTION_SOURCE`] source.
pub fn mention_source() -> EventSource {
    note_source(NoteSource {
        spec: mention_spec(),
        thread_name: "nostr-mention-source",
        filter: mention_filter,
        event: mention_event,
    })
}

/// A source fed by one nostrdb filter: what it is, which notes, and the
/// event each note makes.
struct NoteSource {
    spec: EventSourceSpec,
    /// Its worker thread's name.
    thread_name: &'static str,
    /// The notes, for an account, since a unix time.
    filter: fn(&Pubkey, u64) -> Filter,
    /// The event a note makes for an account, `None` for a note that isn't
    /// one (the account's own).
    event: fn(&Note, &Pubkey) -> Option<Event>,
}

/// An [`EventSource`] that runs `source`'s worker for each account run.
fn note_source(source: NoteSource) -> EventSource {
    let NoteSource {
        spec,
        thread_name,
        filter,
        event,
    } = source;
    let name = spec.name.clone();
    EventSource::new(spec, move |ctx: SourceCtx| {
        let worker = Worker {
            name: name.clone(),
            filter,
            event,
        };
        let spawned = thread::Builder::new()
            .name(thread_name.to_owned())
            .spawn(move || worker.run(ctx));
        if let Err(err) = spawned {
            tracing::warn!("{name}: failed to start its worker: {err}");
        }
    })
}

/// What a running source's thread needs: its name and its note-to-event
/// functions.
struct Worker {
    name: String,
    filter: fn(&Pubkey, u64) -> Filter,
    event: fn(&Note, &Pubkey) -> Option<Event>,
}

impl Worker {
    /// Subscribe, emit what the db already holds since the [`LOOKBACK`],
    /// then emit each note as it is ingested, until the run is stopped or
    /// the bus is gone.
    fn run(self, ctx: SourceCtx) {
        let since = unix_now().saturating_sub(LOOKBACK.as_secs());
        let filter = (self.filter)(&ctx.account, since);
        let sub = match ctx.ndb.subscribe(std::slice::from_ref(&filter)) {
            Ok(sub) => sub,
            Err(err) => {
                tracing::warn!("{}: failed to subscribe: {err}", self.name);
                return;
            }
        };
        // Dropped with this thread, which unsubscribes.
        let mut stream = SubscriptionStream::new(ctx.ndb.clone(), sub).notes_per_await(BATCH);
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
        {
            Ok(runtime) => runtime,
            Err(err) => {
                tracing::warn!("{}: failed to start its runtime: {err}", self.name);
                return;
            }
        };

        // Subscribed first, so a note ingested during this read arrives on
        // the stream too; these keys keep it from being emitted twice.
        let held = self.held(&ctx.ndb, &filter);
        if !self.emit(&ctx, held.iter().copied()) {
            return;
        }
        let held: HashSet<NoteKey> = held.into_iter().collect();

        while !ctx.stop.is_stopped() {
            let keys = match runtime.block_on(stream.wait_for_notes(1, STOP_CHECK)) {
                Ok(keys) => keys,
                Err(nostrdb::Error::WaitTimeout { .. }) => continue,
                Err(err) => {
                    tracing::warn!("{}: its subscription ended: {err}", self.name);
                    return;
                }
            };
            if !self.emit(&ctx, keys.into_iter().filter(|key| !held.contains(key))) {
                return;
            }
        }
    }

    /// The notes `filter` already matches in the db, oldest first.
    fn held(&self, ndb: &Ndb, filter: &Filter) -> Vec<NoteKey> {
        let Ok(txn) = Transaction::new(ndb) else {
            return Vec::new();
        };
        let mut results = match ndb.query(&txn, std::slice::from_ref(filter), BATCH as i32) {
            Ok(results) => results,
            Err(err) => {
                tracing::warn!("{}: failed to read what it holds: {err}", self.name);
                return Vec::new();
            }
        };
        results.sort_by_key(|result| result.note.created_at());
        results.into_iter().map(|result| result.note_key).collect()
    }

    /// Emit the event of each note in `keys`. `false` once the run is
    /// stopped or the bus is gone, when the worker should end.
    fn emit(&self, ctx: &SourceCtx, keys: impl Iterator<Item = NoteKey>) -> bool {
        let Ok(txn) = Transaction::new(&ctx.ndb) else {
            return true;
        };
        for key in keys {
            let Ok(note) = ctx.ndb.get_note_by_key(&txn, key) else {
                continue;
            };
            let Some(event) = (self.event)(&note, &ctx.account) else {
                continue;
            };
            if ctx.stop.is_stopped() || ctx.sink.emit(event).is_err() {
                return false;
            }
        }
        true
    }
}

/// Seconds since the unix epoch.
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// A [`MetaField`] from its name and description.
fn field(name: &str, description: &str) -> MetaField {
    MetaField {
        name: name.to_owned(),
        description: description.to_owned(),
    }
}

/// The meta both sources' events carry: who sent the note and where it is.
fn note_fields() -> Vec<MetaField> {
    vec![
        field(
            "from",
            "the sender's pubkey as 64 lowercase hex characters (not an npub): what a \
             trigger's `from` list names",
        ),
        field("note", "the note's id, note1…"),
        field(
            "ref",
            "the note as nostr:nevent1…, which Dave titles the session by",
        ),
    ]
}

/// What [`DM_SOURCE`] is.
fn dm_spec() -> EventSourceSpec {
    let mut meta = note_fields();
    meta.push(field(
        "chat",
        "the conversation: a hash of its participants (sender, recipients and the \
         account), the same for every message in it. Bind `session: {per: \"chat\"}` for \
         one session per conversation",
    ));
    EventSourceSpec {
        name: DM_SOURCE.to_owned(),
        description: "A NIP-17 direct message to the account from someone else, as it \
                      arrives (or from the last hour, when the host starts). Its content is \
                      the message text; keyed by the message's note id."
            .to_owned(),
        meta,
        shared: true,
        cause: Cause::Anyone,
    }
}

/// What [`MENTION_SOURCE`] is.
fn mention_spec() -> EventSourceSpec {
    let mut meta = note_fields();
    meta.push(field(
        "thread",
        "the thread's root note, note1… (the note itself when it starts one). Bind \
         `session: {per: \"thread\"}` for one session per thread",
    ));
    EventSourceSpec {
        name: MENTION_SOURCE.to_owned(),
        description: "A kind-1 note by someone else tagging the account (`p`), as this \
                      notedeck receives it (or from the last hour, when the host starts): \
                      only while something here subscribes to the account's notifications. \
                      Its content is the note's text; keyed by its note id."
            .to_owned(),
        meta,
        shared: true,
        cause: Cause::Anyone,
    }
}

/// Direct messages to `account` created at or after `since`.
pub(crate) fn dm_filter(account: &Pubkey, since: u64) -> Filter {
    Filter::new()
        .kinds([DM_KIND])
        .pubkeys([account.bytes()])
        .since(since)
        .build()
}

/// Text notes tagging `account` created at or after `since`.
pub(crate) fn mention_filter(account: &Pubkey, since: u64) -> Filter {
    Filter::new()
        .kinds([TEXT_NOTE_KIND])
        .pubkeys([account.bytes()])
        .since(since)
        .build()
}

/// The [`DM_SOURCE`] event of a direct message to `account`; `None` for one
/// `account` sent.
pub(crate) fn dm_event(note: &Note, account: &Pubkey) -> Option<Event> {
    if note.kind() as u64 != DM_KIND || note.pubkey() == account.bytes() {
        return None;
    }
    let mut event = note_event(DM_SOURCE, note);
    event
        .meta
        .insert("chat".to_owned(), vec![conversation_id(note)]);
    Some(event)
}

/// The [`MENTION_SOURCE`] event of a note tagging `account`; `None` for one
/// `account` wrote.
pub(crate) fn mention_event(note: &Note, account: &Pubkey) -> Option<Event> {
    if note.kind() as u64 != TEXT_NOTE_KIND || note.pubkey() == account.bytes() {
        return None;
    }
    let root = NoteReply::new(note.tags())
        .root()
        .map_or(*note.id(), |root| *root.id);
    let mut event = note_event(MENTION_SOURCE, note);
    event
        .meta
        .insert("thread".to_owned(), vec![note_bech(&root)]);
    Some(event)
}

/// The event `source` makes of `note`: keyed by its id, its text as content,
/// and the [`note_fields`] meta.
fn note_event(source: &str, note: &Note) -> Event {
    let from = Pubkey::new(*note.pubkey());
    Event {
        source: source.to_owned(),
        key: hex::encode(note.id()),
        content: note.content().to_owned(),
        meta: [
            ("from".to_owned(), vec![from.hex()]),
            ("note".to_owned(), vec![note_bech(note.id())]),
            ("ref".to_owned(), vec![nevent_ref(note.id(), &from)]),
        ]
        .into(),
    }
}

/// `id` as `note1…`.
fn note_bech(id: &[u8; 32]) -> String {
    NoteId::new(*id)
        .to_bech()
        .unwrap_or_else(|| hex::encode(id))
}

/// `id` by `author` as `nostr:nevent1…`, falling back to `nostr:note1…`.
fn nevent_ref(id: &[u8; 32], author: &Pubkey) -> String {
    use nostr::nips::nip19::{Nip19Event, ToBech32};
    let mut nevent = Nip19Event::new(nostr::EventId::from_byte_array(*id), Vec::<String>::new());
    nevent.author = nostr::PublicKey::from_slice(author.bytes()).ok();
    match nevent.to_bech32() {
        Ok(bech) => format!("nostr:{bech}"),
        Err(_) => format!("nostr:{}", note_bech(id)),
    }
}

/// A direct message's conversation: the sha256 of its participants (the
/// sender and every `p`), sorted and deduplicated, as hex. Every message in a
/// conversation, whoever sent it, names the same set.
pub(crate) fn conversation_id(note: &Note) -> String {
    let mut participants = notedeck::get_p_tags(note);
    participants.push(note.pubkey());
    participants.sort_unstable();
    participants.dedup();
    let mut hasher = Sha256::new();
    for participant in participants {
        hasher.update(participant);
    }
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests;
