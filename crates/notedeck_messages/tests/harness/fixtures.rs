//! Fixture builders and raw NostrDB preload helpers for Messages end-to-end tests.

use std::time::Instant;

use nostr::{
    event::{EventBuilder, Kind, Tag},
    nips::nip44,
    util::JsonUtil,
};
use nostrdb::{Note, NoteBuilder, Transaction};
use nostrdb_net::FullKeypair;
use notedeck::unix_time_secs;
use notedeck_messages::nip17::{participant_dm_relay_list_filter, OsRng};

// Re-export general fixtures from the shared harness.
pub use notedeck_testing::fixtures::{nostr_pubkey, seed_local_profile_metadata, test_config};

use super::{DeviceHarness, TEST_TIMEOUT};

/// Seeds a local-only kind `10050` DM relay-list note through the app's real path.
///
/// Uses a future timestamp so the seeded list always supersedes any default
/// relay list that `relay_ensure` might publish during device initialization.
pub fn seed_local_dm_relay_list(device: &mut DeviceHarness, account: &FullKeypair, relay: &str) {
    let future_ts = Some(notedeck::unix_time_secs() as u64 + 600);
    seed_local_dm_relay_list_with_relays(device, account, &[relay], future_ts);
}

/// Seeds a local-only kind `10050` DM relay-list note with explicit relay URLs and timestamp.
///
/// The note is both stored locally in NDB and published to the device's relays.
pub fn seed_local_dm_relay_list_with_relays(
    device: &mut DeviceHarness,
    account: &FullKeypair,
    relays: &[&str],
    created_at: Option<u64>,
) {
    seed_local_dm_relay_list_ndb_only_with_relays(device, account, relays, created_at);

    let note = build_dm_relay_list_note(account, relays, created_at);
    let app_ctx = &mut device.state_mut().notedeck.app_context();
    let mut publisher = app_ctx.remote.publisher();
    publisher.accounts_write().publish_note(&note);
}

/// Seeds a kind `10050` DM relay-list note into NDB only (no relay publish).
///
/// Useful when a test needs to control relay routing without the relay list
/// propagating to other participants via the network.
///
/// Polls NDB until the note is indexed and queryable. This prevents a race
/// where `relay_ensure` runs on the next `step()` before NDB's async writer
/// has committed the seeded note, causing it to publish a default relay list
/// that overwrites the test seed.
pub fn seed_local_dm_relay_list_ndb_only_with_relays(
    device: &mut DeviceHarness,
    account: &FullKeypair,
    relays: &[&str],
    created_at: Option<u64>,
) {
    let note = build_dm_relay_list_note(account, relays, created_at);
    let expected_created_at = note.created_at();
    let note_json = note.json().expect("dm relay list note json");
    let app_ctx = &mut device.state_mut().notedeck.app_context();
    app_ctx
        .ndb
        .process_client_event(&note_json)
        .expect("ingest local dm relay list");

    // Poll until the note is visible in NDB. process_client_event is async
    // (writes to a pipeline processed by a background thread), so the note
    // may not be queryable immediately.
    let filter = participant_dm_relay_list_filter(&account.pubkey);
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        let txn = Transaction::new(app_ctx.ndb).expect("txn");
        if let Ok(results) = app_ctx.ndb.query(&txn, std::slice::from_ref(&filter), 1) {
            if results
                .first()
                .is_some_and(|r| r.note.created_at() >= expected_created_at)
            {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "seeded dm relay list for {} not visible in NDB after {:?}",
            account.pubkey,
            TEST_TIMEOUT
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Builds a valid kind `1059` giftwrap with an explicit wrapper timestamp.
pub fn build_backdated_giftwrap_note(
    sender: &FullKeypair,
    recipient: &FullKeypair,
    message: &str,
    wrap_created_at: u64,
) -> Note<'static> {
    let rumor_json = EventBuilder::new(Kind::PrivateDirectMessage, message)
        .tags([Tag::public_key(nostr_pubkey(&recipient.pubkey))])
        .build(nostr_pubkey(&sender.pubkey))
        .as_json();

    let recipient_pk = nostr_pubkey(&recipient.pubkey);
    let mut rng = OsRng;
    let encrypted_rumor = nip44::encrypt_with_rng(
        &mut rng,
        &sender.secret_key,
        &recipient_pk,
        &rumor_json,
        nip44::Version::V2,
    )
    .expect("encrypt rumor");

    let seal_json = NoteBuilder::new()
        .kind(13)
        .content(&encrypted_rumor)
        .created_at(unix_time_secs())
        .sign(&sender.secret_key.secret_bytes())
        .build()
        .expect("seal note")
        .json()
        .expect("seal note json");

    let wrap_keys = FullKeypair::generate();
    let encrypted_seal = nip44::encrypt_with_rng(
        &mut rng,
        &wrap_keys.secret_key,
        &recipient_pk,
        &seal_json,
        nip44::Version::V2,
    )
    .expect("encrypt seal");

    NoteBuilder::new()
        .kind(1059)
        .content(&encrypted_seal)
        .created_at(wrap_created_at)
        .start_tag()
        .tag_str("p")
        .tag_str(&recipient.pubkey.hex())
        .sign(&wrap_keys.secret_key.secret_bytes())
        .build()
        .expect("giftwrap note")
}

/// Builds a signed kind `10050` DM relay-list note with explicit relay URLs and timestamp.
fn build_dm_relay_list_note(
    account: &FullKeypair,
    relays: &[&str],
    created_at: Option<u64>,
) -> Note<'static> {
    let mut builder = NoteBuilder::new().kind(10050).content("");
    if let Some(created_at) = created_at {
        builder = builder.created_at(created_at);
    }
    for relay in relays {
        builder = builder.start_tag().tag_str("relay").tag_str(relay);
    }

    builder
        .sign(&account.secret_key.secret_bytes())
        .build()
        .expect("dm relay list note")
}
