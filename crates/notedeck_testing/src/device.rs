//! Core device state and builder functions for E2E test harnesses.

use std::path::{Path, PathBuf};

use egui_kittest::{Harness, HarnessBuilder};
use nostr::nips::nip19::ToBech32;
use nostrdb_net::FullKeypair;
use notedeck::{Notedeck, NotedeckRemoteConfig};
use tempfile::TempDir;

/// One fully booted Notedeck host used as a single test device.
///
/// The tempdir stays alive for the lifetime of the app so its on-disk NostrDB
/// remains valid across the entire scenario.
pub struct DeviceState {
    pub notedeck: Notedeck,
    _data_dir: DeviceDataDir,
}

impl Drop for DeviceState {
    fn drop(&mut self) {
        self.notedeck.shutdown_app();
    }
}

pub enum DeviceDataDir {
    Temp {
        /// Keeps the tempdir alive for the lifetime of the device harness.
        _dir: TempDir,
    },
    External,
}

/// Convenience alias for one full test device.
pub type DeviceHarness = Harness<'static, DeviceState>;

/// Shuts down one device deterministically before dropping the harness.
pub fn shutdown_device(device: DeviceHarness) {
    drop(device);
}

impl eframe::App for DeviceState {
    /// Forwarded, so a harness runs what eframe runs: a hidden window's
    /// tick (see `Notedeck`'s `logic`).
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        eframe::App::logic(&mut self.notedeck, ctx, frame);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        eframe::App::ui(&mut self.notedeck, ui, frame);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::App::save(&mut self.notedeck, storage);
    }
}

/// App factory: given a fully initialized `Notedeck` and the egui context,
/// install your app. The egui context is provided so apps that need an
/// `AppContext` (like `Damus`) can obtain one via `notedeck.app_context()`.
pub type AppFactory = Box<dyn FnOnce(&mut Notedeck, &egui::Context) + Send>;

/// Creates one full device against a fresh tempdir with multiple relays.
pub fn build_device_with_relays(
    relays: &[&str],
    account: &FullKeypair,
    app_factory: AppFactory,
) -> DeviceHarness {
    let tmpdir = TempDir::new().expect("tmpdir");
    build_device_in_tmpdir_with_relays(relays, account, tmpdir, app_factory)
}

/// Creates one full device with explicit remote bridge configuration.
pub fn build_device_with_relays_and_remote_config(
    relays: &[&str],
    account: &FullKeypair,
    remote_config: NotedeckRemoteConfig,
    app_factory: AppFactory,
) -> DeviceHarness {
    let tmpdir = TempDir::new().expect("tmpdir");
    let data_dir = tmpdir.path().to_path_buf();
    build_device_with_data_dir(
        device_harness_builder(),
        relays,
        account,
        data_dir,
        DeviceDataDir::Temp { _dir: tmpdir },
        DeviceKeyMode::Full,
        remote_config,
        app_factory,
    )
}

/// Creates one full device backed by an already-prepared tempdir with multiple relays.
pub fn build_device_in_tmpdir_with_relays(
    relays: &[&str],
    account: &FullKeypair,
    tmpdir: TempDir,
    app_factory: AppFactory,
) -> DeviceHarness {
    let data_dir = tmpdir.path().to_path_buf();
    build_device_with_data_dir(
        device_harness_builder(),
        relays,
        account,
        data_dir,
        DeviceDataDir::Temp { _dir: tmpdir },
        DeviceKeyMode::Full,
        NotedeckRemoteConfig::default(),
        app_factory,
    )
}

/// Creates one device with a selected public-only account.
pub fn build_public_device_in_tmpdir_with_relays(
    relays: &[&str],
    account: &FullKeypair,
    tmpdir: TempDir,
    app_factory: AppFactory,
) -> DeviceHarness {
    let data_dir = tmpdir.path().to_path_buf();
    build_device_with_data_dir(
        device_harness_builder(),
        relays,
        account,
        data_dir,
        DeviceDataDir::Temp { _dir: tmpdir },
        DeviceKeyMode::Public,
        NotedeckRemoteConfig::default(),
        app_factory,
    )
}

/// Creates one full device backed by an externally owned data dir.
pub fn build_device_in_path_with_relays(
    relays: &[&str],
    account: &FullKeypair,
    data_dir: &Path,
    app_factory: AppFactory,
) -> DeviceHarness {
    build_device_with_data_dir(
        device_harness_builder(),
        relays,
        account,
        data_dir.to_path_buf(),
        DeviceDataDir::External,
        DeviceKeyMode::Full,
        NotedeckRemoteConfig::default(),
        app_factory,
    )
}

/// The harness configuration every device is built with: a 900x700 window,
/// and short steps so a scenario's waits stay cheap.
///
/// Start from this and add to it to build a device with extra harness
/// settings, e.g. a renderer for a snapshot, via
/// [`build_device_in_tmpdir_with_builder`].
pub fn device_harness_builder() -> HarnessBuilder<DeviceState> {
    Harness::builder()
        .with_size(egui::Vec2::new(900.0, 700.0))
        .with_max_steps(24)
        .with_step_dt(0.05)
}

/// Like [`build_device_in_tmpdir_with_relays`], but built from `builder`
/// rather than [`device_harness_builder`]'s defaults.
///
/// This crate has no renderer, so a test crate that snapshots a device (and
/// enables `egui_kittest`'s `wgpu` feature) passes a builder with its
/// renderer set.
pub fn build_device_in_tmpdir_with_builder(
    builder: HarnessBuilder<DeviceState>,
    relays: &[&str],
    account: &FullKeypair,
    tmpdir: TempDir,
    app_factory: AppFactory,
) -> DeviceHarness {
    let data_dir = tmpdir.path().to_path_buf();
    build_device_with_data_dir(
        builder,
        relays,
        account,
        data_dir,
        DeviceDataDir::Temp { _dir: tmpdir },
        DeviceKeyMode::Full,
        NotedeckRemoteConfig::default(),
        app_factory,
    )
}

enum DeviceKeyMode {
    Full,
    Public,
}

#[allow(clippy::too_many_arguments)]
fn build_device_with_data_dir(
    builder: HarnessBuilder<DeviceState>,
    relays: &[&str],
    account: &FullKeypair,
    data_dir: PathBuf,
    data_dir_guard: DeviceDataDir,
    key_mode: DeviceKeyMode,
    remote_config: NotedeckRemoteConfig,
    app_factory: AppFactory,
) -> DeviceHarness {
    let mut args = vec!["notedeck-test".to_owned(), "--testrunner".to_owned()];
    match key_mode {
        DeviceKeyMode::Full => {
            args.push("--nsec".to_owned());
            args.push(account.secret_key.to_bech32().expect("nsec bech32"));
        }
        DeviceKeyMode::Public => {
            args.push("--pub".to_owned());
            args.push(account.pubkey.npub().expect("npub bech32"));
        }
    }
    for relay in relays {
        args.push("--relay".to_owned());
        args.push((*relay).to_owned());
    }

    // Wrap in Option so we can take() it inside the FnOnce closure
    let mut app_factory = Some(app_factory);

    builder.build_eframe(move |cc| {
        let mut notedeck =
            Notedeck::init_with_remote_config(&cc.egui_ctx, &data_dir, &args, remote_config);

        notedeck.setup(&cc.egui_ctx);
        {
            let app_ref = &mut notedeck.notedeck_ref();
            app_ref.app_ctx.settings.set_animate_nav_transitions(false);
        }

        // App-specific hook: install the app
        if let Some(factory) = app_factory.take() {
            factory(&mut notedeck, &cc.egui_ctx);
        }

        DeviceState {
            notedeck,
            _data_dir: data_dir_guard,
        }
    })
}
