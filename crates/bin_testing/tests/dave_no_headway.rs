//! Dave never depends on the headway crates.
//!
//! Dave reaches cards through notedeck's generic seams: the reference
//! registry (`ReferenceParser`, `KindRenderer::title` / `outline` /
//! `revision`, read through `CardTitles`) for what a card is called and
//! where it sits, and the event sources (`App::event_sources`) for what
//! triggers a spec. A direct `headway` dependency is how it last grew a
//! board scan and a `headway:` regex, so this refuses one in any of
//! `notedeck_dave`'s dependency tables, target-gated ones included, and
//! under any rename (`foo = { package = "headway" }`).
//!
//! It reads `crates/notedeck_dave/Cargo.toml` directly rather than asking
//! cargo, which is slow and takes the package lock. A transitive edge
//! (Dave's tests host `notedeck_chrome`, which links headway beside it) is
//! fine: the rule is about what Dave's own code can name.
//!
//! `cargo test -p bin_testing --test dave_no_headway`

use std::path::Path;

/// The crates Dave must not depend on.
const FORBIDDEN: &[&str] = &["headway", "notedeck_headway"];

/// The dependency tables Cargo reads, at the top level of a manifest or
/// under `[target.'cfg(..)']`.
const DEP_TABLES: &[&str] = &["dependencies", "dev-dependencies", "build-dependencies"];

/// One dependency on a forbidden crate, and where the manifest declares it.
struct Offender {
    /// The table it sits in, e.g. `dev-dependencies` or
    /// `target.'cfg(unix)'.dependencies`.
    table: String,
    /// The key it is declared under.
    key: String,
    /// The package it resolves to.
    package: String,
}

/// The package a dependency entry resolves to: its `package` key when it
/// renames one, else the key itself.
fn package_of<'a>(key: &'a str, entry: &'a toml::Value) -> &'a str {
    entry
        .get("package")
        .and_then(toml::Value::as_str)
        .unwrap_or(key)
}

/// Every forbidden dependency in the dependency tables of `table`, which is
/// either the manifest root or one `[target.*]` entry, labelled `prefix`.
fn scan_tables(table: &toml::Table, prefix: &str, found: &mut Vec<Offender>) {
    for name in DEP_TABLES {
        let Some(deps) = table.get(*name).and_then(toml::Value::as_table) else {
            continue;
        };
        for (key, entry) in deps {
            let package = package_of(key, entry);
            if !FORBIDDEN.contains(&package) {
                continue;
            }
            found.push(Offender {
                table: format!("{prefix}{name}"),
                key: key.clone(),
                package: package.to_owned(),
            });
        }
    }
}

/// Every forbidden dependency anywhere in the manifest `text`.
fn offenders(text: &str) -> Vec<Offender> {
    let manifest: toml::Table = text.parse().expect("Cargo.toml parses");
    let mut found = Vec::new();
    scan_tables(&manifest, "", &mut found);

    let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) else {
        return found;
    };
    for (cfg, table) in targets {
        let Some(table) = table.as_table() else {
            continue;
        };
        scan_tables(table, &format!("target.'{cfg}'."), &mut found);
    }
    found
}

#[test]
fn dave_does_not_depend_on_headway() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../notedeck_dave/Cargo.toml");
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));

    let report: Vec<String> = offenders(&text)
        .iter()
        .map(|o| format!("[{}] {} -> {}", o.table, o.key, o.package))
        .collect();
    assert!(
        report.is_empty(),
        "Dave reaches cards through notedeck's reference registry and event \
         sources, never the headway crate. crates/notedeck_dave/Cargo.toml \
         depends on it:\n  {}",
        report.join("\n  ")
    );
}

/// The scan sees every table and rename it claims to, so a passing run
/// above means the manifest is clean rather than that the scan is blind.
#[test]
fn the_scan_catches_every_spelling() {
    let manifest = r#"
[dependencies]
headway = { workspace = true }
serde = "1"

[dev-dependencies]
cards = { package = "notedeck_headway", path = "../notedeck_headway" }

[build-dependencies]
notedeck_headway = { workspace = true }

[target.'cfg(unix)'.dependencies]
headway = "0.1"
"#;
    let mut got: Vec<String> = offenders(manifest)
        .iter()
        .map(|o| format!("{} {} {}", o.table, o.key, o.package))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            "build-dependencies notedeck_headway notedeck_headway",
            "dependencies headway headway",
            "dev-dependencies cards notedeck_headway",
            "target.'cfg(unix)'.dependencies headway headway",
        ]
    );
}
