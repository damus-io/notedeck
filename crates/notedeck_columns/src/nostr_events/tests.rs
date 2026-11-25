//! The two sources end to end on a host's [`EventBus`]: a NIP-17 DM gift
//! wrapped to the account and unwrapped by nostrdb becomes one `nostr/dm`
//! event, a mention one `nostr/mention` event, and an old DM, the account's
//! own DM and a note not tagging the account become none. Plus what a
//! trigger with a sender list and `session: {per: "chat"}` makes of them.

use std::time::{Duration, Instant};

use agentium_core::agent_spec::{Trigger, TriggerSession};
use nostr::nips::nip44;
use nostrdb::NoteBuilder;
use nostrdb_net::FullKeypair;
use notedeck::{EventBus, Waker};
use notedeck_testing::fixtures::TempNdb;

use super::*;

/// How long a test waits for an event it expects.
const DEADLINE: Duration = Duration::from_secs(10);

/// How long a test waits for events it expects not to come, after the ones
/// it does expect have.
const SETTLE: Duration = Duration::from_millis(300);

/// A host's db holding `account`'s key, so nostrdb unwraps the gift wraps
/// addressed to it, and a bus running both sources for it.
struct Host {
    bus: EventBus,
    db: TempNdb,
}

impl Host {
    fn new(account: &FullKeypair) -> Self {
        let db = TempNdb::new();
        db.ndb.add_key(&account.secret_key.secret_bytes());
        let mut bus = EventBus::new(Waker::noop());
        for source in event_sources() {
            bus.register(source).unwrap();
        }
        bus.run_for(&db.ndb, Some(&account.pubkey));
        Self { bus, db }
    }

    /// Ingest `note` as if a relay sent it.
    fn ingest(&self, note: &Note) {
        let json = note.json().unwrap();
        self.db
            .ndb
            .process_event(&format!(r#"["EVENT","test",{json}]"#))
            .unwrap();
    }

    /// Every event drained until `n` have arrived, then whatever else comes
    /// within [`SETTLE`].
    fn events(&mut self, n: usize) -> Vec<Event> {
        let deadline = Instant::now() + DEADLINE;
        let mut events: Vec<Event> = Vec::new();
        while events.len() < n {
            assert!(Instant::now() < deadline, "only {events:#?} arrived");
            std::thread::sleep(Duration::from_millis(20));
            self.bus.pump();
            events.extend(self.bus.drain());
        }
        std::thread::sleep(SETTLE);
        self.bus.pump();
        events.extend(self.bus.drain());
        events
    }
}

/// Seconds since the epoch, `ago` seconds back.
fn at(ago: u64) -> u64 {
    unix_now() - ago
}

/// A NIP-17 DM from `sender` to `to` (each a `p`), created `ago` seconds
/// back, gift wrapped (rumor, seal, wrap) for `recipient`.
fn dm(
    sender: &FullKeypair,
    to: &[&Pubkey],
    recipient: &Pubkey,
    text: &str,
    ago: u64,
) -> Note<'static> {
    let mut rumor = NoteBuilder::new()
        .kind(DM_KIND as u32)
        .content(text)
        .created_at(at(ago));
    for p in to {
        rumor = rumor.start_tag().tag_str("p").tag_str(&p.hex());
    }
    let rumor = rumor
        .sign(&sender.secret_key.secret_bytes())
        .build()
        .unwrap()
        .json()
        .unwrap();
    let recipient_pk = nostr::PublicKey::from_slice(recipient.bytes()).unwrap();
    let sealed = nip44::encrypt(
        &sender.secret_key,
        &recipient_pk,
        &rumor,
        nip44::Version::V2,
    )
    .unwrap();
    let seal = NoteBuilder::new()
        .kind(13)
        .content(&sealed)
        .created_at(at(ago))
        .sign(&sender.secret_key.secret_bytes())
        .build()
        .unwrap()
        .json()
        .unwrap();
    let ephemeral = FullKeypair::generate();
    let wrapped = nip44::encrypt(
        &ephemeral.secret_key,
        &recipient_pk,
        &seal,
        nip44::Version::V2,
    )
    .unwrap();
    NoteBuilder::new()
        .kind(1059)
        .content(&wrapped)
        .created_at(at(ago))
        .start_tag()
        .tag_str("p")
        .tag_str(&recipient.hex())
        .sign(&ephemeral.secret_key.secret_bytes())
        .build()
        .unwrap()
}

/// A text note by `author` tagging each of `mentions`, replying to `root`
/// when given.
fn text_note(
    author: &FullKeypair,
    mentions: &[&Pubkey],
    root: Option<&[u8; 32]>,
    text: &str,
) -> Note<'static> {
    let mut note = NoteBuilder::new()
        .kind(TEXT_NOTE_KIND as u32)
        .content(text)
        .created_at(at(0));
    if let Some(root) = root {
        note = note
            .start_tag()
            .tag_str("e")
            .tag_id(root)
            .tag_str("")
            .tag_str("root");
    }
    for p in mentions {
        note = note.start_tag().tag_str("p").tag_str(&p.hex());
    }
    note.sign(&author.secret_key.secret_bytes())
        .build()
        .unwrap()
}

/// A DM wrapped to the account becomes one `nostr/dm` event: its text, keyed
/// by the rumor's id, with the sender as hex. An hour-and-more-old DM, and a
/// DM the account sent (NIP-17 wraps a copy to the sender), become none.
#[test]
fn a_dm_to_the_account_is_one_event_and_an_old_or_own_one_is_none() {
    let me = FullKeypair::generate();
    let alice = FullKeypair::generate();
    let mut host = Host::new(&me);

    host.ingest(&dm(
        &alice,
        &[&me.pubkey],
        &me.pubkey,
        "old news",
        LOOKBACK.as_secs() + 600,
    ));
    host.ingest(&dm(&me, &[&alice.pubkey], &me.pubkey, "my own", 0));
    host.ingest(&dm(&alice, &[&me.pubkey], &me.pubkey, "hi there", 0));

    let events = host.events(1);
    assert_eq!(events.len(), 1, "{events:#?}");
    let event = &events[0];
    assert_eq!(event.source, DM_SOURCE);
    assert_eq!(event.content, "hi there");
    assert_eq!(event.meta["from"], [alice.pubkey.hex()]);
    let note = NoteId::from_bech(&event.meta["note"][0]).unwrap();
    assert_eq!(event.key, note.hex());
    assert!(event.meta["ref"][0].starts_with("nostr:nevent1"));
    assert_eq!(
        NoteId::from_nevent_bech(event.meta["ref"][0].strip_prefix("nostr:").unwrap()),
        Some(note)
    );
    assert_eq!(event.meta["chat"][0].len(), 64);
}

/// A DM already in the db when the source starts, from within the
/// lookback, is emitted on start: a host restarted just after it arrived
/// still fires it.
#[test]
fn a_recent_dm_held_before_the_start_is_emitted_once() {
    let me = FullKeypair::generate();
    let alice = FullKeypair::generate();
    let db = TempNdb::new();
    db.ndb.add_key(&me.secret_key.secret_bytes());
    let wrap = dm(&alice, &[&me.pubkey], &me.pubkey, "while you were out", 60);
    let json = wrap.json().unwrap();
    let sub = db.ndb.subscribe(&[dm_filter(&me.pubkey, 0)]).unwrap();
    db.ndb
        .process_event(&format!(r#"["EVENT","test",{json}]"#))
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    runtime
        .block_on(db.ndb.wait_for_notes_within(sub, 1, DEADLINE))
        .expect("the DM unwrapped");

    let mut bus = EventBus::new(Waker::noop());
    bus.register(dm_source()).unwrap();
    bus.run_for(&db.ndb, Some(&me.pubkey));
    let mut host = Host { bus, db };
    let events = host.events(1);
    assert_eq!(events.len(), 1, "{events:#?}");
    assert_eq!(events[0].content, "while you were out");
}

/// A note tagging the account becomes one `nostr/mention` event naming its
/// thread's root; a note tagging someone else, and the account's own note
/// tagging itself, become none.
#[test]
fn a_mention_is_one_event_and_a_note_not_tagging_the_account_is_none() {
    let me = FullKeypair::generate();
    let alice = FullKeypair::generate();
    let bob = FullKeypair::generate();
    let mut host = Host::new(&me);
    let root = [7u8; 32];

    host.ingest(&text_note(&alice, &[&bob.pubkey], None, "not about you"));
    host.ingest(&text_note(&me, &[&me.pubkey], None, "note to self"));
    host.ingest(&text_note(&alice, &[&me.pubkey], Some(&root), "hey @me"));

    let events = host.events(1);
    assert_eq!(events.len(), 1, "{events:#?}");
    let event = &events[0];
    assert_eq!(event.source, MENTION_SOURCE);
    assert_eq!(event.content, "hey @me");
    assert_eq!(event.meta["from"], [alice.pubkey.hex()]);
    assert_eq!(event.meta["thread"], [NoteId::new(root).to_bech().unwrap()]);
}

/// A thread's first note is its own root.
#[test]
fn a_mention_starting_a_thread_is_its_own_root() {
    let me = FullKeypair::generate();
    let alice = FullKeypair::generate();
    let note = text_note(&alice, &[&me.pubkey], None, "gm @me");
    let event = mention_event(&note, &me.pubkey).unwrap();
    assert_eq!(event.meta["thread"], event.meta["note"]);
}

/// Every message of a conversation names one `chat`, whoever sent it, and a
/// conversation with someone else another; a trigger allowing only alice,
/// one session per chat, fires on her messages, each feeding her chat's
/// session, and not on carol's. (To the trigger only: Dave's per-session
/// routing of these is `spec_triggers`' own test.)
#[test]
fn an_allowlisted_per_chat_trigger_binds_each_conversation_to_one_session() {
    let me = FullKeypair::generate();
    let alice = FullKeypair::generate();
    let carol = FullKeypair::generate();
    let builder = |from: &FullKeypair, to: &Pubkey, text: &str| {
        NoteBuilder::new()
            .kind(DM_KIND as u32)
            .content(text)
            .created_at(at(0))
            .start_tag()
            .tag_str("p")
            .tag_str(&to.hex())
            .sign(&from.secret_key.secret_bytes())
            .build()
            .unwrap()
    };
    let first = dm_event(&builder(&alice, &me.pubkey, "one"), &me.pubkey).unwrap();
    let second = dm_event(&builder(&alice, &me.pubkey, "two"), &me.pubkey).unwrap();
    let theirs = dm_event(&builder(&carol, &me.pubkey, "spam"), &me.pubkey).unwrap();
    // My reply in alice's conversation names it too, though it's no event.
    let mine = builder(&me, &alice.pubkey, "reply");
    assert!(dm_event(&mine, &me.pubkey).is_none());
    assert_eq!(conversation_id(&mine), first.meta["chat"][0]);

    assert_eq!(first.meta["chat"], second.meta["chat"]);
    assert_ne!(first.meta["chat"], theirs.meta["chat"]);

    let trigger = Trigger {
        source: DM_SOURCE.to_owned(),
        r#match: Default::default(),
        from: Some(vec![alice.pubkey.hex()]),
        session: TriggerSession::Per("chat".to_owned()),
        prompt: "{from} says {content}".to_owned(),
    };
    trigger.validate().unwrap();
    assert!(trigger.matches(&first));
    assert!(trigger.matches(&second));
    assert!(!trigger.matches(&theirs), "carol isn't on the list");
}

/// Both sources say anyone can cause them and that every host sees them.
#[test]
fn both_sources_are_shared_and_caused_by_anyone() {
    for source in event_sources() {
        assert_eq!(source.spec.cause, Cause::Anyone, "{}", source.spec.name);
        assert!(source.spec.shared, "{}", source.spec.name);
        assert!(source.spec.meta.iter().any(|f| f.name == "from"));
    }
}
