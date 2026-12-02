//! Full-app harness utilities for Messages end-to-end tests.
//!
//! Delegates generic device management, stepping, and UI helpers to
//! `notedeck_testing` and layers messages-specific functionality on top.

pub mod fixtures;
pub mod ui;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use nostrdb::Transaction;
use nostrdb_net::FullKeypair;
use notedeck::{giftwrap_sub_identity, ScopedSubReadiness};
use notedeck_messages::{
    nip17::{conversation_filter, parse_chat_message},
    MessagesApp,
};
use tempfile::TempDir;

// Re-export everything from the shared harness that tests use directly.
pub use notedeck_testing::device::DeviceHarness;
pub use notedeck_testing::fixtures::publish_note_via_device;
pub use notedeck_testing::stepping::{step_device_frames, step_device_group};

pub use notedeck_testing::{init_tracing, LocalRelayExt};

/// Maximum time any polling loop will wait before failing.
///
/// Generous enough for slow CI runners. Tests exit as soon as the
/// condition is met, so fast machines aren't penalized.
pub const TEST_TIMEOUT: Duration = Duration::from_secs(120);

/// App factory that installs the Messages app on a device.
fn messages_app_factory() -> notedeck_testing::AppFactory {
    Box::new(|notedeck, _ctx| {
        notedeck.set_app(MessagesApp::new());
    })
}

/// Creates one full Messages device against a fresh temporary data directory.
pub fn build_messages_device(relay: &str, account: &FullKeypair) -> DeviceHarness {
    build_messages_device_with_relays(&[relay], account)
}

/// Creates one full Messages device against a fresh tempdir with multiple relays.
pub fn build_messages_device_with_relays(relays: &[&str], account: &FullKeypair) -> DeviceHarness {
    let tmpdir = TempDir::new().expect("tmpdir");
    build_messages_device_in_tmpdir_with_relays(relays, account, tmpdir)
}

/// Creates one full Messages device backed by an already-prepared tempdir with multiple relays.
pub fn build_messages_device_in_tmpdir_with_relays(
    relays: &[&str],
    account: &FullKeypair,
    tmpdir: TempDir,
) -> DeviceHarness {
    notedeck_testing::device::build_device_in_tmpdir_with_relays(
        relays,
        account,
        tmpdir,
        messages_app_factory(),
    )
}

// ---------------------------------------------------------------------------
// Messages-specific helpers
// ---------------------------------------------------------------------------

/// Returns the visible local chat messages for the selected account on one device.
pub fn local_chat_messages(device: &mut DeviceHarness) -> BTreeSet<String> {
    let app_ctx = device.state_mut().notedeck.app_context();
    let me = *app_ctx.accounts.selected_account_pubkey();
    let filters = conversation_filter(&me);
    let txn = Transaction::new(app_ctx.ndb).expect("txn");
    let results = app_ctx
        .ndb
        .query(&txn, &filters, 1024)
        .expect("query local chat messages");

    results
        .into_iter()
        .filter_map(|result| parse_chat_message(&result.note).map(|msg| msg.message.to_owned()))
        .collect()
}

/// Waits until one device can observe the expected local message set from durable state.
///
/// Use this only when all relevant relay writes are already durable and no sender
/// device needs to keep stepping to flush its outbox.
pub fn wait_for_device_messages(
    device: &mut DeviceHarness,
    expected: &BTreeSet<String>,
    timeout: Duration,
    context: &str,
) {
    wait_for_device_messages_impl(device, expected, timeout, context, &mut []);
}

/// Waits until a single device matches the expected local message set.
///
/// Any `senders` are stepped each iteration so their outbox continues
/// flushing while the primary device polls for incoming messages.
pub fn wait_for_device_messages_while_flushing(
    device: &mut DeviceHarness,
    expected: &BTreeSet<String>,
    timeout: Duration,
    context: &str,
    senders: &mut [&mut DeviceHarness],
) {
    wait_for_device_messages_impl(device, expected, timeout, context, senders);
}

/// Implements the shared polling loop behind the single-device wait helpers.
fn wait_for_device_messages_impl(
    device: &mut DeviceHarness,
    expected: &BTreeSet<String>,
    timeout: Duration,
    context: &str,
    senders: &mut [&mut DeviceHarness],
) {
    let deadline = Instant::now() + timeout;

    loop {
        device.step();
        for sender in senders.iter_mut() {
            sender.step();
        }

        let actual = local_chat_messages(device);
        if actual == *expected {
            return;
        }

        assert!(
            Instant::now() < deadline,
            "timed out waiting for {context}; expected {:?}, actual {:?}",
            expected,
            actual
        );

        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Waits until every borrowed device matches the expected local message set.
pub fn wait_for_device_group_messages(
    devices: &mut [&mut DeviceHarness],
    expected: &BTreeSet<String>,
    timeout: Duration,
    context: &str,
) {
    wait_for_device_group_messages_impl(devices, expected, timeout, context, &mut []);
}

/// Implements the shared polling loop behind the borrowed-group wait helpers.
fn wait_for_device_group_messages_impl(
    devices: &mut [&mut DeviceHarness],
    expected: &BTreeSet<String>,
    timeout: Duration,
    context: &str,
    senders: &mut [&mut DeviceHarness],
) {
    let deadline = Instant::now() + timeout;

    loop {
        step_device_group(devices);
        for sender in senders.iter_mut() {
            sender.step();
        }

        if devices
            .iter_mut()
            .all(|device| local_chat_messages(device) == *expected)
        {
            return;
        }

        assert!(
            Instant::now() < deadline,
            "timed out waiting for {context}; expected {:?}, actual {:?}",
            expected,
            devices
                .iter_mut()
                .map(|device| local_chat_messages(device))
                .collect::<Vec<BTreeSet<String>>>()
        );

        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Returns `true` when a device's giftwrap subscription is live with ALL relays at EOSE.
pub fn device_giftwrap_sub_ready(device: &mut DeviceHarness) -> bool {
    let app_ctx = &mut device.state_mut().notedeck.app_context();
    let status = app_ctx
        .remote
        .scoped_subs(app_ctx.accounts)
        .sub_readiness(giftwrap_sub_identity());
    matches!(
        status,
        ScopedSubReadiness::Live(live) if live.relay_eose.all_eosed
    )
}

/// Steps all devices until every one has its giftwrap subscription live with EOSE, or panics on timeout.
pub fn wait_for_device_giftwrap_subs_ready(devices: &mut [&mut DeviceHarness], timeout: Duration) {
    let deadline = Instant::now() + timeout;

    loop {
        for device in devices.iter_mut() {
            device.step();
        }

        if devices.iter_mut().all(|d| device_giftwrap_sub_ready(d)) {
            return;
        }

        assert!(
            Instant::now() < deadline,
            "timed out waiting for giftwrap subscriptions to reach EOSE on all devices"
        );

        std::thread::sleep(Duration::from_millis(20));
    }
}
