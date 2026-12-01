//! Every snapshot a test takes has its png committed.
//!
//! A test's `harness.snapshot("name")` with no `tests/snapshots/name.png` in
//! git fails only in the lavapipe suite (`scripts/snapshot-test`), where it
//! reads like any other changed render. So it lands unnoticed, and the next
//! session's `--update` records the png as if the change were its own.
//!
//! This parses the sources of every crate with a `tests/snapshots` directory
//! and reads the snapshot names it can see: a `.snapshot("name")` call, and a
//! call to a helper that passes one of its parameters on as the name, made
//! with a string literal in that place (`snap(&mut harness, "name")`). It then
//! fails on each name with no `<name>.png` in the index, so a png recorded but
//! not yet `git add`ed fails too. A name built at run time (`format!`, a loop
//! over a table) isn't seen.
//!
//! Run it with `cargo test -p bin_testing --test snapshot_pngs`.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use syn::visit::Visit;

/// The workspace root, where git runs.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the workspace root exists")
}

/// Every crate directory under `crates/` that keeps snapshot pngs.
fn snapshot_crates(root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(root.join("crates"))
        .expect("the workspace has a crates directory")
        .map(|entry| entry.expect("a readable entry").path())
        .filter(|path| path.join("tests/snapshots").is_dir())
        .collect();
    out.sort();
    out
}

/// Every `.rs` under a crate's `src` and `tests`.
fn sources(krate: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.expect("a readable entry").path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(&krate.join("src"), &mut out);
    walk(&krate.join("tests"), &mut out);
    out.sort();
    out
}

/// A function that hands one of its parameters to `.snapshot(..)` as the
/// snapshot's name.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct Helper {
    /// The function's name.
    name: String,
    /// Which argument at a call site is the name, not counting `self`.
    arg: usize,
}

/// One snapshot name a source file takes.
#[derive(Debug, PartialEq, Eq)]
struct Taken {
    /// Where, as `<file>:<line>`.
    at: String,
    /// The snapshot's name, the png's path under `tests/snapshots` less `.png`.
    name: String,
}

/// The method kittest's `Harness` takes a snapshot with.
const SNAPSHOT: &str = "snapshot";

/// The plain identifier `expr` is, through `&` and parentheses, if it is one.
fn ident_of(mut expr: &syn::Expr) -> Option<String> {
    loop {
        match expr {
            syn::Expr::Reference(r) => expr = &r.expr,
            syn::Expr::Paren(p) => expr = &p.expr,
            syn::Expr::Path(p) => return p.path.get_ident().map(|i| i.to_string()),
            _ => return None,
        }
    }
}

/// The string literal `expr` is, through `&` and parentheses, if it is one.
fn literal_of(mut expr: &syn::Expr) -> Option<&syn::LitStr> {
    loop {
        match expr {
            syn::Expr::Reference(r) => expr = &r.expr,
            syn::Expr::Paren(p) => expr = &p.expr,
            syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(s),
                ..
            }) => return Some(s),
            _ => return None,
        }
    }
}

/// The `.snapshot(<ident>)` calls in a function body, by the identifier.
#[derive(Default)]
struct SnapshotIdents(BTreeSet<String>);

impl<'ast> Visit<'ast> for SnapshotIdents {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if call.method == SNAPSHOT {
            if let Some(ident) = call.args.first().and_then(ident_of) {
                self.0.insert(ident);
            }
        }
        syn::visit::visit_expr_method_call(self, call);
    }
}

/// The helpers in a file: each function whose body snapshots under the name
/// one of its parameters holds.
#[derive(Default)]
struct Helpers(BTreeSet<Helper>);

impl Helpers {
    /// Record `sig` as a helper if `block` snapshots under one of its params.
    fn consider(&mut self, sig: &syn::Signature, block: &syn::Block) {
        let mut idents = SnapshotIdents::default();
        idents.visit_block(block);
        let typed = sig.inputs.iter().filter_map(|input| match input {
            syn::FnArg::Typed(typed) => Some(typed),
            syn::FnArg::Receiver(_) => None,
        });
        for (arg, typed) in typed.enumerate() {
            let syn::Pat::Ident(pat) = &*typed.pat else {
                continue;
            };
            if idents.0.contains(&pat.ident.to_string()) {
                self.0.insert(Helper {
                    name: sig.ident.to_string(),
                    arg,
                });
            }
        }
    }
}

impl<'ast> Visit<'ast> for Helpers {
    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        self.consider(&item.sig, &item.block);
        syn::visit::visit_item_fn(self, item);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.consider(&item.sig, &item.block);
        syn::visit::visit_impl_item_fn(self, item);
    }
}

/// The snapshot names a file takes with a literal, directly or through one of
/// `helpers`.
struct Names<'h> {
    file: &'h str,
    helpers: &'h BTreeSet<Helper>,
    taken: Vec<Taken>,
}

impl Names<'_> {
    /// Record the literal at `arg` of a call to `name`, if `name` is
    /// `.snapshot` (when `method`) or one of the helpers.
    fn call<'a>(
        &mut self,
        name: &str,
        method: bool,
        mut args: impl Iterator<Item = &'a syn::Expr>,
    ) {
        let arg = if method && name == SNAPSHOT {
            0
        } else {
            match self.helpers.iter().find(|h| h.name == name) {
                Some(helper) => helper.arg,
                None => return,
            }
        };
        let Some(lit) = args.nth(arg).and_then(literal_of) else {
            return;
        };
        self.taken.push(Taken {
            at: format!("{}:{}", self.file, lit.span().start().line),
            name: lit.value(),
        });
    }
}

impl<'ast> Visit<'ast> for Names<'_> {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.call(&call.method.to_string(), true, call.args.iter());
        syn::visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = &*call.func {
            if let Some(last) = path.path.segments.last() {
                self.call(&last.ident.to_string(), false, call.args.iter());
            }
        }
        syn::visit::visit_expr_call(self, call);
    }
}

/// A crate's sources, parsed, each with its path relative to the workspace.
struct Parsed {
    file: String,
    ast: syn::File,
}

/// Every snapshot name the parsed sources take with a literal. Helpers are
/// gathered across all of them first, since a suite's helpers often live in
/// a shared `tests/common` module.
fn snapshot_names(files: &[Parsed]) -> Vec<Taken> {
    let mut helpers = Helpers::default();
    for parsed in files {
        helpers.visit_file(&parsed.ast);
    }
    let mut taken = Vec::new();
    for parsed in files {
        let mut names = Names {
            file: &parsed.file,
            helpers: &helpers.0,
            taken: Vec::new(),
        };
        names.visit_file(&parsed.ast);
        taken.append(&mut names.taken);
    }
    taken
}

/// The snapshot names whose png is in the index under `krate`'s
/// `tests/snapshots`.
fn committed(root: &Path, krate: &Path) -> BTreeSet<String> {
    let dir = krate.join("tests/snapshots");
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z", "--"])
        .arg(&dir)
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git ls-files failed");
    let prefix = dir
        .strip_prefix(root)
        .expect("the crate is in the workspace")
        .to_string_lossy()
        .replace('\\', "/");
    out.stdout
        .split(|b| *b == 0)
        .filter_map(|path| std::str::from_utf8(path).ok())
        .filter_map(|path| path.strip_prefix(&prefix)?.strip_prefix('/'))
        .filter_map(|path| path.strip_suffix(".png"))
        .map(str::to_owned)
        .collect()
}

/// Parse every source under `krate`, naming each relative to `root`.
fn parse_crate(root: &Path, krate: &Path) -> Vec<Parsed> {
    sources(krate)
        .into_iter()
        .map(|path| {
            let file = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .display()
                .to_string();
            let text = std::fs::read_to_string(&path).expect("a readable source file");
            let ast = syn::parse_file(&text).unwrap_or_else(|e| panic!("{file} parses: {e}"));
            Parsed { file, ast }
        })
        .collect()
}

#[test]
fn every_snapshot_has_its_png_committed() {
    let root = root();
    let krates = snapshot_crates(&root);
    assert!(
        krates.len() > 3,
        "found {} crates with tests/snapshots, not a workspace",
        krates.len()
    );

    let mut seen = 0;
    let mut missing = String::new();
    for krate in &krates {
        let have = committed(&root, krate);
        for taken in snapshot_names(&parse_crate(&root, krate)) {
            seen += 1;
            if !have.contains(&taken.name) {
                let _ = writeln!(missing, "  {} {}", taken.at, taken.name);
            }
        }
    }
    assert!(
        seen > 100,
        "the scanner read {seen} snapshot names in the workspace, far fewer than it takes"
    );
    assert!(
        missing.is_empty(),
        "snapshots taken with no png in git:\n{missing}\n\
         Record each with `scripts/snapshot-test --update -p=<crate> <test name>` and \
         `git add` the png in the commit that adds the snapshot. Without it the lavapipe \
         suite fails as if a render had changed, and the next session to `--update` \
         records it as its own."
    );
}

#[test]
fn the_scanner_sees_planted_snapshots() {
    // A scanner that matched nothing would pass in silence forever.
    let planted = r#"
        fn direct(harness: &mut H) {
            harness.snapshot("direct");
            harness.snapshot(&"by_ref");
        }
        fn snap(harness: &mut H, name: &str) {
            harness.run();
            harness.snapshot(name);
        }
        fn uses_helper(harness: &mut H) {
            snap(harness, "through_helper");
            common::snap(harness, "through_path");
            snap(harness, &format!("built_{}", 1));
        }
        struct S;
        impl S {
            fn shot(&mut self, name: &str) { self.harness.snapshot(name) }
        }
        fn method_helper(s: &mut S) {
            s.shot("through_method");
        }
        fn other(cache: &C) {
            cache.snapshot(id);
            cache.load("not_a_snapshot");
        }
    "#;
    let files = [Parsed {
        file: "planted.rs".to_owned(),
        ast: syn::parse_file(planted).expect("the planted file parses"),
    }];
    let got: Vec<String> = snapshot_names(&files)
        .into_iter()
        .map(|t| format!("{} {}", t.at, t.name))
        .collect();
    let want = [
        "planted.rs:3 direct",
        "planted.rs:4 by_ref",
        "planted.rs:11 through_helper",
        "planted.rs:12 through_path",
        "planted.rs:20 through_method",
    ];
    assert_eq!(
        got, want,
        "the scanner stopped finding snapshot names, or started finding things that are not"
    );
}
