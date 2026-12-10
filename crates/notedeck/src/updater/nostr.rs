use nostrdb::{Filter, Ndb, Note, Transaction};
use tracing::{debug, info, warn};

use super::ReleaseInfo;

/// NIP-82 Software Release event kind
const RELEASE_KIND: u64 = 30063;

/// NIP-82 Software Asset event kind
const ASSET_KIND: u64 = 3063;

/// The app identifier used in NIP-82 "i" tags
pub const APP_ID: &str = "com.damus.notedeck";

/// Default trusted release signing pubkey:
/// npub15xjw5qhgqv9nzlj73jqhenrqe0gh4j2un37lx4he7ll4wtspca5qn4yaw7
/// (a1a4ea02e8030b317e5e8c817ccc60cbd17ac95c9c7df356f9f7ff572e01c768).
/// The updater only installs releases signed by this key.
pub const DEFAULT_RELEASE_PUBKEY: [u8; 32] = [
    0xa1, 0xa4, 0xea, 0x02, 0xe8, 0x03, 0x0b, 0x31, 0x7e, 0x5e, 0x8c, 0x81, 0x7c, 0xcc, 0x60, 0xcb,
    0xd1, 0x7a, 0xc9, 0x5c, 0x9c, 0x7d, 0xf3, 0x56, 0xf9, 0xf7, 0xff, 0x57, 0x2e, 0x01, 0xc7, 0x68,
];

/// Release channels supported by the NIP-82 zapstore convention
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReleaseChannel {
    #[default]
    Main,
    Beta,
    Nightly,
    Dev,
}

impl ReleaseChannel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Beta => "beta",
            Self::Nightly => "nightly",
            Self::Dev => "dev",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "main" => Some(Self::Main),
            "beta" => Some(Self::Beta),
            "nightly" => Some(Self::Nightly),
            "dev" => Some(Self::Dev),
            _ => None,
        }
    }

    /// Parse a channel from the settings string, defaulting to Main
    pub fn from_setting(s: &str) -> Self {
        Self::parse(s).unwrap_or_default()
    }

    /// Derive the release channel from a semver version string.
    /// - No prerelease → Main (e.g. `1.0.0`)
    /// - Prerelease starting with "beta" → Beta (e.g. `1.0.0-beta.1`)
    /// - Prerelease starting with "nightly" → Nightly (e.g. `1.0.0-nightly.20260327`)
    /// - Prerelease starting with "dev" → Dev (e.g. `1.0.0-dev.123`)
    /// - Unknown prerelease → Dev (most permissive)
    pub fn from_version(version: &semver::Version) -> Self {
        if version.pre.is_empty() {
            return Self::Main;
        }
        let pre = version.pre.as_str();
        if pre.starts_with("beta") {
            Self::Beta
        } else if pre.starts_with("nightly") {
            Self::Nightly
        } else if pre.starts_with("dev") {
            Self::Dev
        } else {
            // Unknown prerelease identifiers are treated as dev
            Self::Dev
        }
    }

    /// Whether this channel setting accepts releases from the given channel.
    /// Hierarchy: Dev > Nightly > Beta > Main
    /// e.g. Beta accepts Beta and Main releases, but not Nightly or Dev.
    pub fn accepts(&self, release_channel: ReleaseChannel) -> bool {
        self.tier() >= release_channel.tier()
    }

    fn tier(&self) -> u8 {
        match self {
            Self::Main => 0,
            Self::Beta => 1,
            Self::Nightly => 2,
            Self::Dev => 3,
        }
    }
}

/// Returns the expected asset name for the current platform/arch
pub fn target_asset_name() -> &'static str {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "notedeck-x86_64-linux.tar.gz"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "notedeck-aarch64-linux.tar.gz"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "notedeck-x86_64-macos.tar.gz"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "notedeck-aarch64-macos.tar.gz"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "notedeck-x86_64-windows.zip"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "notedeck-aarch64-windows.zip"
    }
    #[cfg(target_os = "android")]
    {
        "notedeck.apk"
    }
}

/// Returns the platform tag value for the current platform/arch (NIP-82 "f" tag)
pub fn target_platform_tag() -> &'static str {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "macos-x86_64"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-aarch64"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "windows-aarch64"
    }
    #[cfg(target_os = "android")]
    {
        "android-aarch64"
    }
}

/// Build nostrdb filters for NIP-82 release events and asset events from the given pubkey.
/// Returns two filters: one for kind 30063 (releases) and one for kind 3063 (assets).
/// Channel filtering is done client-side via semver prerelease identifiers after
/// parsing the version tag from release events.
pub fn release_filter(pubkey: &[u8; 32]) -> Vec<Filter> {
    vec![
        // Kind 30063: Software Release events filtered by app id.
        // Generous limit so prereleases don't push stable out of results.
        Filter::new()
            .authors([pubkey])
            .kinds([RELEASE_KIND])
            .tags([APP_ID], 'i')
            .limit(200)
            .build(),
        // Kind 3063: Software Asset events (we need these to resolve release references)
        Filter::new()
            .authors([pubkey])
            .kinds([ASSET_KIND])
            .tags([APP_ID], 'i')
            .limit(50)
            .build(),
    ]
}

#[derive(Debug)]
pub enum ReleaseParseError {
    MissingTag(&'static str),
    WrongPlatform { got: String, expected: String },
    InvalidVersion(String),
    NotNewer { current: String, remote: String },
    AssetNotFound,
}

impl std::fmt::Display for ReleaseParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingTag(tag) => write!(f, "missing '{tag}' tag"),
            Self::WrongPlatform { got, expected } => {
                write!(f, "wrong platform: got '{got}', expected '{expected}'")
            }
            Self::InvalidVersion(v) => write!(f, "invalid semver: '{v}'"),
            Self::NotNewer { current, remote } => {
                write!(f, "not newer: current={current}, remote={remote}")
            }
            Self::AssetNotFound => write!(f, "no matching asset event found"),
        }
    }
}

/// Parsed info from a kind 30063 release event (before asset resolution)
struct ReleaseEventInfo {
    version: String,
    asset_event_ids: Vec<[u8; 32]>,
}

/// Parse a NIP-82 kind 30063 (Software Release) event to extract version and asset references.
fn parse_release_event(note: &Note) -> Result<ReleaseEventInfo, ReleaseParseError> {
    let mut version = None;
    let mut asset_event_ids = Vec::new();

    for tag in note.tags() {
        if tag.count() < 2 {
            continue;
        }

        let Some(key) = tag.get_str(0) else {
            continue;
        };

        match key {
            "version" => version = tag.get_str(1).map(|s| s.to_owned()),
            "e" => {
                if let Some(id) = tag.get_id(1) {
                    asset_event_ids.push(*id);
                }
            }
            _ => {}
        }
    }

    let version_str = version.ok_or(ReleaseParseError::MissingTag("version"))?;

    // Only return if newer than current version
    let current_version = env!("CARGO_PKG_VERSION");
    let current = semver::Version::parse(current_version)
        .map_err(|_| ReleaseParseError::InvalidVersion(current_version.to_string()))?;
    let remote = semver::Version::parse(&version_str)
        .map_err(|_| ReleaseParseError::InvalidVersion(version_str.clone()))?;

    if remote <= current {
        return Err(ReleaseParseError::NotNewer {
            current: current_version.to_string(),
            remote: version_str,
        });
    }

    if asset_event_ids.is_empty() {
        return Err(ReleaseParseError::MissingTag("e"));
    }

    Ok(ReleaseEventInfo {
        version: version_str,
        asset_event_ids,
    })
}

/// Parse a NIP-82 kind 3063 (Software Asset) event to extract download info.
///
/// Returns `None` unless the asset is the one this build installs: its `f`
/// platform tag must equal [`target_platform_tag`] **and** its file name must
/// equal [`target_asset_name`]. The name check matters because one release
/// tags several files with the same platform (a macOS `.dmg` next to the
/// `-macos.tar.gz`, Linux `.deb`/`.rpm` next to the tarball), and only the
/// archive is something the installer can unpack. The file name is the
/// `name` tag, falling back to the URL's last path segment.
///
/// Tag values are copied inside the tag loop: a `get_str` borrow can read
/// zeros once the loop is done (see
/// `docs/hindsight/ndb-tag-str-outlives-the-loop.md`).
fn parse_asset_event(note: &Note) -> Option<ReleaseInfo> {
    let mut url = None;
    let mut sha256 = None;
    let mut version = None;
    let mut platform = None;
    let mut name = None;

    for tag in note.tags() {
        if tag.count() < 2 {
            continue;
        }

        let Some(key) = tag.get_str(0) else {
            continue;
        };

        match key {
            "url" => url = tag.get_str(1).map(|s| s.to_owned()),
            "x" => {
                sha256 = tag
                    .get_id(1)
                    .map(hex::encode)
                    .or_else(|| tag.get_str(1).map(|s| s.to_owned()));
            }
            "version" => version = tag.get_str(1).map(|s| s.to_owned()),
            "f" => platform = tag.get_str(1).map(|s| s.to_owned()),
            "name" => name = tag.get_str(1).map(|s| s.to_owned()),
            _ => {}
        }
    }

    // Platform first: it rules out every other OS/arch.
    if platform.as_deref()? != target_platform_tag() {
        return None;
    }

    let url = url?;
    // Use name if present, otherwise derive from URL
    let asset_name =
        name.unwrap_or_else(|| url.rsplit('/').next().unwrap_or("notedeck").to_string());
    if asset_name != target_asset_name() {
        return None;
    }

    Some(ReleaseInfo {
        version: version?,
        asset_url: url,
        asset_name,
        expected_sha256: sha256?,
    })
}

/// Query ndb for the latest release matching our platform that is newer
/// than the currently running version.
///
/// Two-step lookup: find kind 30063 release events, then resolve their
/// "e" tag references to kind 3063 asset events for platform matching.
pub fn find_latest_release(
    ndb: &Ndb,
    txn: &Transaction,
    pubkey: &[u8; 32],
    channel: ReleaseChannel,
) -> Option<ReleaseInfo> {
    let filters = release_filter(pubkey);

    let results = match ndb.query(txn, &filters, 200) {
        Ok(r) => r,
        Err(e) => {
            warn!("failed to query ndb for release events: {e}");
            return None;
        }
    };

    debug!(
        "updater: queried ndb, got {} results (channel={}, platform={})",
        results.len(),
        channel.as_str(),
        target_platform_tag(),
    );

    let mut best: Option<ReleaseInfo> = None;

    // Filter to only kind 30063 release events
    for result in &results {
        if result.note.kind() as u64 != RELEASE_KIND {
            continue;
        }

        let release_info = match parse_release_event(&result.note) {
            Ok(r) => r,
            Err(e) => {
                debug!("updater: skipping release event: {e}");
                continue;
            }
        };

        // Derive channel from semver prerelease and check hierarchy
        let remote_version = match semver::Version::parse(&release_info.version) {
            Ok(v) => v,
            Err(e) => {
                debug!("updater: bad semver '{}': {e}", release_info.version);
                continue;
            }
        };
        let release_ch = ReleaseChannel::from_version(&remote_version);
        if !channel.accepts(release_ch) {
            debug!(
                "updater: channel {} rejects v{} (release channel={})",
                channel.as_str(),
                release_info.version,
                release_ch.as_str(),
            );
            continue;
        }

        // Check if this version is better than our current best
        let dominated = best.as_ref().is_some_and(|b| {
            semver::Version::parse(&b.version)
                .ok()
                .is_some_and(|old| remote_version <= old)
        });

        if dominated {
            debug!(
                "updater: v{} dominated by current best v{}",
                release_info.version,
                best.as_ref().map(|b| b.version.as_str()).unwrap_or("?"),
            );
            continue;
        }

        // Resolve asset references — find a matching platform asset
        let mut found_asset = false;
        for asset_id in &release_info.asset_event_ids {
            let asset_note = ndb
                .get_notekey_by_id(txn, asset_id)
                .ok()
                .and_then(|nk| ndb.get_note_by_key(txn, nk).ok());

            let Some(asset_note) = asset_note else {
                debug!(
                    "updater: asset event {} not found in ndb for v{}",
                    hex::encode(asset_id),
                    release_info.version,
                );
                continue;
            };

            if let Some(asset_info) = parse_asset_event(&asset_note) {
                info!("found release candidate: v{}", release_info.version);
                best = Some(asset_info);
                found_asset = true;
                break;
            } else {
                debug!(
                    "updater: asset {} isn't {} for v{}",
                    hex::encode(asset_id),
                    target_asset_name(),
                    release_info.version,
                );
            }
        }
        if !found_asset {
            debug!(
                "updater: no matching platform asset for v{} ({} asset refs)",
                release_info.version,
                release_info.asset_event_ids.len(),
            );
        }
    }

    if best.is_none() {
        debug!(
            "updater: no suitable release found (current=v{}, channel={})",
            env!("CARGO_PKG_VERSION"),
            channel.as_str(),
        );
    }

    best
}

/// Test helpers for constructing NIP-82 release events, available to other crates
/// when the `snapshot-testing` feature is enabled.
#[cfg(any(test, feature = "snapshot-testing"))]
pub mod test_helpers {
    use super::*;
    use nostrdb::NoteBuilder;

    /// A throwaway secret key for test signing (never used on a relay)
    pub const TEST_SECRET_KEY: [u8; 32] = [
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x01,
    ];

    /// The pubkey corresponding to TEST_SECRET_KEY
    pub const TEST_PUBKEY: [u8; 32] = [
        0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce, 0x87, 0x0b,
        0x07, 0x02, 0x9b, 0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81, 0x5b, 0x16, 0xf8,
        0x17, 0x98,
    ];

    /// A signed kind 3063 (Software Asset) event, framed for ingest.
    pub struct SignedAssetEvent {
        /// The `["EVENT", "test_sub", {…}]` frame.
        pub event: String,
        /// The note id, for a release event to reference.
        pub id: [u8; 32],
    }

    /// Build a properly signed kind 3063 (Software Asset) event.
    ///
    /// `name` is the asset's file name (its `name` tag), as `notedeck_release`
    /// publishes it; the updater only accepts [`target_asset_name`].
    pub fn build_signed_asset_event(
        seckey: &[u8; 32],
        version: &str,
        platform: &str,
        name: &str,
        url: &str,
        sha256: &str,
    ) -> SignedAssetEvent {
        let note = NoteBuilder::new()
            .kind(ASSET_KIND as u32)
            .content("")
            .sign(seckey)
            .start_tag()
            .tag_str("i")
            .tag_str(APP_ID)
            .start_tag()
            .tag_str("url")
            .tag_str(url)
            .start_tag()
            .tag_str("x")
            .tag_str(sha256)
            .start_tag()
            .tag_str("version")
            .tag_str(version)
            .start_tag()
            .tag_str("f")
            .tag_str(platform)
            .start_tag()
            .tag_str("name")
            .tag_str(name)
            .start_tag()
            .tag_str("m")
            .tag_str("application/gzip")
            .start_tag()
            .tag_str("size")
            .tag_str("12345678")
            .build()
            .expect("build asset note");

        let id = *note.id();
        let json = note.json().expect("serialize note to json");
        let event_str = format!(r#"["EVENT", "test_sub", {json}]"#);
        SignedAssetEvent {
            event: event_str,
            id,
        }
    }

    /// Build a properly signed kind 30063 (Software Release) event
    /// referencing the given asset event ids.
    pub fn build_signed_release_event(
        seckey: &[u8; 32],
        version: &str,
        channel: &str,
        asset_ids: &[[u8; 32]],
    ) -> String {
        let d_tag = format!("{APP_ID}@{version}");
        let mut builder = NoteBuilder::new()
            .kind(RELEASE_KIND as u32)
            .content("")
            .sign(seckey)
            .start_tag()
            .tag_str("d")
            .tag_str(&d_tag)
            .start_tag()
            .tag_str("i")
            .tag_str(APP_ID)
            .start_tag()
            .tag_str("version")
            .tag_str(version)
            .start_tag()
            .tag_str("c")
            .tag_str(channel);

        for asset_id in asset_ids {
            builder = builder.start_tag().tag_str("e").tag_id(asset_id);
        }

        let note = builder.build().expect("build release note");
        let json = note.json().expect("serialize note to json");
        format!(r#"["EVENT", "test_sub", {json}]"#)
    }

    /// Construct a kind 3063 (Software Asset) event JSON string for testing.
    /// Uses a dummy sig so `skip_validation` must be enabled on the ndb.
    ///
    /// `name` is the asset's file name (its `name` tag); the updater only
    /// accepts [`target_asset_name`]. The `url` tag is
    /// `https://example.com/download/<name>`.
    pub fn make_asset_event_json(
        id: &str,
        pubkey: &str,
        version: &str,
        platform: &str,
        name: &str,
        sha256: &str,
        created_at: u64,
    ) -> String {
        let url = format!("https://example.com/download/{name}");
        format!(
            r#"["EVENT", "test_sub", {{
                "id": "{id}",
                "pubkey": "{pubkey}",
                "created_at": {created_at},
                "kind": {ASSET_KIND},
                "tags": [
                    ["i", "{APP_ID}"],
                    ["url", "{url}"],
                    ["x", "{sha256}"],
                    ["version", "{version}"],
                    ["f", "{platform}"],
                    ["name", "{name}"],
                    ["m", "application/gzip"],
                    ["size", "12345678"]
                ],
                "content": "",
                "sig": "0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
            }}]"#
        )
    }

    /// Construct a kind 30063 (Software Release) event JSON string for testing.
    /// Uses a dummy sig so `skip_validation` must be enabled on the ndb.
    pub fn make_release_event_json(
        id: &str,
        pubkey: &str,
        version: &str,
        channel: &str,
        asset_event_ids: &[&str],
        created_at: u64,
    ) -> String {
        let d_tag = format!("{APP_ID}@{version}");
        let mut e_tags = String::new();
        for asset_id in asset_event_ids {
            e_tags.push_str(&format!(r#",["e", "{asset_id}"]"#));
        }
        format!(
            r#"["EVENT", "test_sub", {{
                "id": "{id}",
                "pubkey": "{pubkey}",
                "created_at": {created_at},
                "kind": {RELEASE_KIND},
                "tags": [
                    ["d", "{d_tag}"],
                    ["i", "{APP_ID}"],
                    ["version", "{version}"],
                    ["c", "{channel}"]{e_tags}
                ],
                "content": "",
                "sig": "0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
            }}]"#
        )
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::*;
    use super::*;
    use crate::test_util::{test_config, TempNdb};
    use nostrdb::IngestMetadata;

    /// Hex pubkey string for use with make_*_event_json (skip_validation tests)
    const TEST_PUBKEY_HEX: &str =
        "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

    /// A temporary nostrdb that skips signature checks, so tests can ingest
    /// hand-built event JSON.
    fn test_ndb() -> TempNdb {
        TempNdb::with_config(&test_config().skip_validation(true))
    }

    /// The release key's bytes are written out by hand, so pin them to the
    /// npub the releases are signed with: a typo here would make the updater
    /// silently reject every real release.
    #[test]
    fn default_release_pubkey_is_the_release_npub() {
        let npub = "npub15xjw5qhgqv9nzlj73jqhenrqe0gh4j2un37lx4he7ll4wtspca5qn4yaw7";
        let expected = enostr::Pubkey::try_from_bech32_string(npub, true).expect("valid npub");
        assert_eq!(expected.bytes(), &DEFAULT_RELEASE_PUBKEY);
    }

    #[test]
    fn test_target_asset_name_is_valid() {
        let name = target_asset_name();
        assert!(
            name.starts_with("notedeck-"),
            "asset name should start with 'notedeck-'"
        );
        assert!(
            name.ends_with(".tar.gz") || name.ends_with(".zip"),
            "asset name should end with .tar.gz or .zip"
        );
    }

    #[test]
    fn test_target_platform_tag_is_valid() {
        let tag = target_platform_tag();
        let parts: Vec<&str> = tag.split('-').collect();
        assert_eq!(parts.len(), 2, "platform tag should be os-arch: {tag}");
        assert!(
            ["linux", "macos", "windows"].contains(&parts[0]),
            "unexpected OS in platform tag: {tag}"
        );
        assert!(
            ["x86_64", "aarch64"].contains(&parts[1]),
            "unexpected arch in platform tag: {tag}"
        );
    }

    #[test]
    fn test_release_channel_roundtrip() {
        for ch in [
            ReleaseChannel::Main,
            ReleaseChannel::Beta,
            ReleaseChannel::Nightly,
            ReleaseChannel::Dev,
        ] {
            assert_eq!(ReleaseChannel::parse(ch.as_str()), Some(ch));
        }
        assert_eq!(ReleaseChannel::parse("unknown"), None);
    }

    #[test]
    fn test_release_channel_from_version() {
        let v = |s: &str| semver::Version::parse(s).unwrap();
        assert_eq!(
            ReleaseChannel::from_version(&v("1.0.0")),
            ReleaseChannel::Main
        );
        assert_eq!(
            ReleaseChannel::from_version(&v("1.0.0-beta.1")),
            ReleaseChannel::Beta
        );
        assert_eq!(
            ReleaseChannel::from_version(&v("1.0.0-nightly.20260327")),
            ReleaseChannel::Nightly
        );
        assert_eq!(
            ReleaseChannel::from_version(&v("1.0.0-dev.123")),
            ReleaseChannel::Dev
        );
        // Unknown prerelease → Dev
        assert_eq!(
            ReleaseChannel::from_version(&v("1.0.0-rc.1")),
            ReleaseChannel::Dev
        );
    }

    #[test]
    fn test_release_channel_accepts_hierarchy() {
        // Main only accepts Main
        assert!(ReleaseChannel::Main.accepts(ReleaseChannel::Main));
        assert!(!ReleaseChannel::Main.accepts(ReleaseChannel::Beta));

        // Beta accepts Main + Beta
        assert!(ReleaseChannel::Beta.accepts(ReleaseChannel::Main));
        assert!(ReleaseChannel::Beta.accepts(ReleaseChannel::Beta));
        assert!(!ReleaseChannel::Beta.accepts(ReleaseChannel::Nightly));

        // Dev accepts everything
        assert!(ReleaseChannel::Dev.accepts(ReleaseChannel::Main));
        assert!(ReleaseChannel::Dev.accepts(ReleaseChannel::Dev));
    }

    #[test]
    fn test_release_filter_builds() {
        let filters = release_filter(&DEFAULT_RELEASE_PUBKEY);
        assert_eq!(filters.len(), 2, "should have release + asset filters");
    }

    #[tokio::test]
    async fn test_find_latest_release_nip82() {
        let TempNdb { dir: _tmp, ndb } = test_ndb();
        let platform = target_platform_tag();
        let expected_sha = "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890";

        // Asset event id (fake but deterministic)
        let asset_id = "aa00000000000000000000000000000000000000000000000000000000000001";

        // Create asset event (kind 3063)
        let asset_ev = make_asset_event_json(
            asset_id,
            TEST_PUBKEY_HEX,
            "99.0.0",
            platform,
            target_asset_name(),
            expected_sha,
            1700000000,
        );

        // Create release event (kind 30063) referencing the asset
        let release_ev = make_release_event_json(
            "bb00000000000000000000000000000000000000000000000000000000000001",
            TEST_PUBKEY_HEX,
            "99.0.0",
            "main",
            &[asset_id],
            1700000001,
        );

        // Subscribe and ingest both events
        let filter = Filter::new()
            .kinds([RELEASE_KIND, ASSET_KIND])
            .limit(20)
            .build();
        let sub = ndb.subscribe(&[filter]).unwrap();

        ndb.process_event_with(&asset_ev, IngestMetadata::new())
            .unwrap();
        ndb.process_event_with(&release_ev, IngestMetadata::new())
            .unwrap();

        let _ = ndb.wait_for_all_notes(sub, 2).await.unwrap();

        let txn = Transaction::new(&ndb).unwrap();
        let release = find_latest_release(&ndb, &txn, &TEST_PUBKEY, ReleaseChannel::Main)
            .expect("should find a release");

        assert_eq!(release.version, "99.0.0");
        assert_eq!(release.expected_sha256, expected_sha);
        assert_eq!(
            release.asset_url,
            format!("https://example.com/download/{}", target_asset_name())
        );
    }

    #[tokio::test]
    async fn test_find_latest_release_wrong_platform() {
        let TempNdb { dir: _tmp, ndb } = test_ndb();

        // Use a platform that doesn't match
        let wrong_platform = if target_platform_tag().contains("linux") {
            "windows-x86_64"
        } else {
            "linux-x86_64"
        };

        let asset_id = "cc00000000000000000000000000000000000000000000000000000000000001";

        let asset_ev = make_asset_event_json(
            asset_id,
            TEST_PUBKEY_HEX,
            "99.0.0",
            wrong_platform,
            target_asset_name(),
            "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
            1700000000,
        );

        let release_ev = make_release_event_json(
            "dd00000000000000000000000000000000000000000000000000000000000001",
            TEST_PUBKEY_HEX,
            "99.0.0",
            "main",
            &[asset_id],
            1700000001,
        );

        let filter = Filter::new()
            .kinds([RELEASE_KIND, ASSET_KIND])
            .limit(20)
            .build();
        let sub = ndb.subscribe(&[filter]).unwrap();

        ndb.process_event_with(&asset_ev, IngestMetadata::new())
            .unwrap();
        ndb.process_event_with(&release_ev, IngestMetadata::new())
            .unwrap();

        let _ = ndb.wait_for_all_notes(sub, 2).await.unwrap();

        let txn = Transaction::new(&ndb).unwrap();
        let release = find_latest_release(&ndb, &txn, &TEST_PUBKEY, ReleaseChannel::Main);

        assert!(release.is_none(), "should not match wrong platform");
    }

    #[tokio::test]
    async fn test_find_latest_release_picks_highest_version() {
        let TempNdb { dir: _tmp, ndb } = test_ndb();
        let platform = target_platform_tag();

        // Two releases: v98 and v99
        let asset_id_98 = "ee00000000000000000000000000000000000000000000000000000000000001";
        let asset_id_99 = "ee00000000000000000000000000000000000000000000000000000000000002";

        let asset_ev_98 = make_asset_event_json(
            asset_id_98,
            TEST_PUBKEY_HEX,
            "98.0.0",
            platform,
            target_asset_name(),
            "aaaa000000000000000000000000000000000000000000000000000000000000",
            1700000000,
        );
        let asset_ev_99 = make_asset_event_json(
            asset_id_99,
            TEST_PUBKEY_HEX,
            "99.0.0",
            platform,
            target_asset_name(),
            "bbbb000000000000000000000000000000000000000000000000000000000000",
            1700000001,
        );

        let release_ev_98 = make_release_event_json(
            "ff00000000000000000000000000000000000000000000000000000000000001",
            TEST_PUBKEY_HEX,
            "98.0.0",
            "main",
            &[asset_id_98],
            1700000002,
        );
        let release_ev_99 = make_release_event_json(
            "ff00000000000000000000000000000000000000000000000000000000000002",
            TEST_PUBKEY_HEX,
            "99.0.0",
            "main",
            &[asset_id_99],
            1700000003,
        );

        let filter = Filter::new()
            .kinds([RELEASE_KIND, ASSET_KIND])
            .limit(20)
            .build();
        let sub = ndb.subscribe(&[filter]).unwrap();

        ndb.process_event_with(&asset_ev_98, IngestMetadata::new())
            .unwrap();
        ndb.process_event_with(&asset_ev_99, IngestMetadata::new())
            .unwrap();
        ndb.process_event_with(&release_ev_98, IngestMetadata::new())
            .unwrap();
        ndb.process_event_with(&release_ev_99, IngestMetadata::new())
            .unwrap();

        let _ = ndb.wait_for_all_notes(sub, 4).await.unwrap();

        let txn = Transaction::new(&ndb).unwrap();
        let release = find_latest_release(&ndb, &txn, &TEST_PUBKEY, ReleaseChannel::Main)
            .expect("should find a release");

        assert_eq!(release.version, "99.0.0");
        assert_eq!(
            release.expected_sha256,
            "bbbb000000000000000000000000000000000000000000000000000000000000"
        );
    }

    #[tokio::test]
    async fn test_find_latest_release_older_version() {
        let TempNdb { dir: _tmp, ndb } = test_ndb();
        let platform = target_platform_tag();

        let asset_id = "1100000000000000000000000000000000000000000000000000000000000001";

        let asset_ev = make_asset_event_json(
            asset_id,
            TEST_PUBKEY_HEX,
            "0.0.1",
            platform,
            target_asset_name(),
            "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
            1700000000,
        );

        let release_ev = make_release_event_json(
            "2200000000000000000000000000000000000000000000000000000000000001",
            TEST_PUBKEY_HEX,
            "0.0.1",
            "main",
            &[asset_id],
            1700000001,
        );

        let filter = Filter::new()
            .kinds([RELEASE_KIND, ASSET_KIND])
            .limit(20)
            .build();
        let sub = ndb.subscribe(&[filter]).unwrap();

        ndb.process_event_with(&asset_ev, IngestMetadata::new())
            .unwrap();
        ndb.process_event_with(&release_ev, IngestMetadata::new())
            .unwrap();

        let _ = ndb.wait_for_all_notes(sub, 2).await.unwrap();

        let txn = Transaction::new(&ndb).unwrap();
        let release = find_latest_release(&ndb, &txn, &TEST_PUBKEY, ReleaseChannel::Main);

        assert!(
            release.is_none(),
            "should not return older version than current"
        );
    }

    /// The installer `notedeck_release` publishes beside the archive for this
    /// platform, carrying the same `f` tag: a `.dmg` on macOS, a `.deb` on
    /// Linux, an `.exe` on Windows, and on Android a second APK name.
    fn sibling_installer_name() -> &'static str {
        if cfg!(target_os = "macos") {
            "notedeck-aarch64.dmg"
        } else if cfg!(target_os = "windows") {
            "notedeck-x86_64-setup.exe"
        } else if cfg!(target_os = "android") {
            "notedeck-debug.apk"
        } else {
            "notedeck-x86_64.deb"
        }
    }

    /// Ingest one v99 release whose asset refs point at `names` in order,
    /// each with this platform's `f` tag and the given file name, and return
    /// what [`find_latest_release`] picks.
    async fn pick_from_assets(names: &[&str]) -> Option<ReleaseInfo> {
        let TempNdb { dir: _tmp, ndb } = test_ndb();
        let platform = target_platform_tag();

        let ids: Vec<String> = (0..names.len())
            .map(|i| format!("{:064x}", 0x3300 + i))
            .collect();
        let filter = Filter::new()
            .kinds([RELEASE_KIND, ASSET_KIND])
            .limit(20)
            .build();
        let sub = ndb.subscribe(&[filter]).unwrap();

        for (id, name) in ids.iter().zip(names) {
            let asset_ev = make_asset_event_json(
                id,
                TEST_PUBKEY_HEX,
                "99.0.0",
                platform,
                name,
                "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
                1700000000,
            );
            ndb.process_event_with(&asset_ev, IngestMetadata::new())
                .unwrap();
        }

        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let release_ev = make_release_event_json(
            "4400000000000000000000000000000000000000000000000000000000000001",
            TEST_PUBKEY_HEX,
            "99.0.0",
            "main",
            &id_refs,
            1700000001,
        );
        ndb.process_event_with(&release_ev, IngestMetadata::new())
            .unwrap();

        let _ = ndb
            .wait_for_all_notes(sub, names.len() as u32 + 1)
            .await
            .unwrap();

        let txn = Transaction::new(&ndb).unwrap();
        find_latest_release(&ndb, &txn, &TEST_PUBKEY, ReleaseChannel::Main)
    }

    /// A same-platform installer listed before the archive is skipped.
    #[tokio::test]
    async fn test_find_latest_release_skips_installer_listed_first() {
        let release = pick_from_assets(&[sibling_installer_name(), target_asset_name()])
            .await
            .expect("should find the archive");
        assert_eq!(release.asset_name, target_asset_name());
        assert!(release.asset_url.ends_with(target_asset_name()));
    }

    /// Asset order doesn't matter: the archive listed first is picked too.
    #[tokio::test]
    async fn test_find_latest_release_picks_archive_listed_first() {
        let release = pick_from_assets(&[target_asset_name(), sibling_installer_name()])
            .await
            .expect("should find the archive");
        assert_eq!(release.asset_name, target_asset_name());
    }

    /// A release with only the installer offers nothing to install.
    #[tokio::test]
    async fn test_find_latest_release_ignores_lone_installer() {
        let release = pick_from_assets(&[sibling_installer_name()]).await;
        assert!(release.is_none(), "an installer is not an update asset");
    }

    /// Without a `name` tag the file name comes from the URL's last segment.
    #[tokio::test]
    async fn test_parse_asset_event_name_falls_back_to_url() {
        let TempNdb { dir: _tmp, ndb } = test_ndb();
        let id = "5500000000000000000000000000000000000000000000000000000000000001";
        let name_tag = format!(r#"["name", "{}"],"#, target_asset_name());
        let asset_ev = make_asset_event_json(
            id,
            TEST_PUBKEY_HEX,
            "99.0.0",
            target_platform_tag(),
            target_asset_name(),
            "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
            1700000000,
        )
        .replace(&name_tag, "");
        assert!(!asset_ev.contains(r#"["name""#), "name tag stripped");
        let filter = Filter::new().kinds([ASSET_KIND]).limit(5).build();
        let sub = ndb.subscribe(&[filter]).unwrap();
        ndb.process_event_with(&asset_ev, IngestMetadata::new())
            .unwrap();
        let keys = ndb.wait_for_all_notes(sub, 1).await.unwrap();

        let txn = Transaction::new(&ndb).unwrap();
        let note = ndb.get_note_by_key(&txn, keys[0]).unwrap();
        let info = parse_asset_event(&note).expect("URL name should match");
        assert_eq!(info.asset_name, target_asset_name());
    }
}
