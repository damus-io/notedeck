//! A string is truncated on a char boundary, never at a raw byte count.
//!
//! `&s[..s.len().min(100)]` reads as a safe preview: the `min` keeps the index
//! in range, so it never panics on a short string. It still panics whenever
//! byte 100 lands inside a multibyte char, which any prompt, note or log line
//! with an emoji or an accent will eventually do.
//!
//! This parses every source file in the workspace, macro arguments included
//! (the crash this guards against was inside a `tracing::debug!`), and fails
//! on a slice whose bound is a byte count clamped to a `len()` with `min`.
//! Snap the bound instead: `&s[..s.floor_char_boundary(100)]` (std's, which
//! clamps to `len()` itself, or `notedeck::abbrev`'s in crates that already
//! use it). A slice of bytes or of a `Vec` has no chars to split; write its
//! clamp as `v.get(..n).unwrap_or(v)`, which this does not read.
//!
//! `len() - n` and `saturating_sub` bounds are not read: in this workspace
//! they are almost all ASCII-suffix trims and `Vec` tails, so they would bury
//! the clamp this exists for. It is a tripwire for one idiom, not a proof;
//! hoisting the clamp into a `let` hides it.
//!
//! Every crate, a new one included, is checked, with no allowlist. Run it
//! with `cargo test -p bin_testing --test str_truncation`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use syn::parse::Parser as _;
use syn::punctuated::Punctuated;
use syn::visit::Visit;

/// The workspace root, so offenders print as `crates/<crate>/src/…`.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the workspace root exists")
}

/// Every crate directory under `crates/`: one holding a `Cargo.toml`.
fn crates(root: &Path) -> Vec<PathBuf> {
    let dir = root.join("crates");
    let mut out: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("the workspace has a crates directory")
        .map(|entry| entry.expect("a readable entry").path())
        .filter(|path| path.join("Cargo.toml").is_file())
        .collect();
    out.sort();
    out
}

/// Every `.rs` under a crate's `src`, `tests`, `examples` and `benches`.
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
    for sub in ["src", "tests", "examples", "benches"] {
        walk(&krate.join(sub), &mut out);
    }
    out.sort();
    out
}

/// Whether `expr` is a `.len()` call, seen through parentheses and casts.
fn is_len(mut expr: &syn::Expr) -> bool {
    loop {
        match expr {
            syn::Expr::Paren(p) => expr = &p.expr,
            syn::Expr::Group(g) => expr = &g.expr,
            syn::Expr::Cast(c) => expr = &c.expr,
            syn::Expr::MethodCall(m) => return m.method == "len" && m.args.is_empty(),
            _ => return false,
        }
    }
}

/// Whether a range bound is a byte count clamped to a `len()`:
/// `x.len().min(n)`, `n.min(x.len())` or `min(x.len(), n)`.
fn is_clamped_to_len(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Paren(p) => is_clamped_to_len(&p.expr),
        syn::Expr::Group(g) => is_clamped_to_len(&g.expr),
        syn::Expr::MethodCall(m) if m.method == "min" => {
            is_len(&m.receiver) || m.args.iter().any(is_len)
        }
        syn::Expr::Call(c) => {
            let syn::Expr::Path(path) = &*c.func else {
                return false;
            };
            path.path.segments.last().is_some_and(|s| s.ident == "min") && c.args.iter().any(is_len)
        }
        _ => false,
    }
}

/// `file:line` for each slice in `text` whose bound is clamped to a `len()`.
fn clamped_slices(file: &str, text: &str) -> Vec<String> {
    struct Finder<'a> {
        file: &'a str,
        found: Vec<String>,
    }
    impl<'ast> Visit<'ast> for Finder<'_> {
        fn visit_expr_index(&mut self, index: &'ast syn::ExprIndex) {
            if let syn::Expr::Range(range) = &*index.index {
                let clamped = [&range.start, &range.end]
                    .into_iter()
                    .flatten()
                    .any(|bound| is_clamped_to_len(bound));
                if clamped {
                    let line = index.bracket_token.span.open().start().line;
                    self.found.push(format!("{}:{line}", self.file));
                }
            }
            syn::visit::visit_expr_index(self, index);
        }
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            // `syn` leaves a macro's arguments as tokens. Most that slice a
            // string are `format!`-shaped (a format string, then exprs), so
            // read them as a comma list; failing that (`tokio::select!`'s
            // `pat = fut => { .. }` arms), read each brace group as a block.
            let parser = Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated;
            match mac.parse_body_with(parser) {
                Ok(args) => args.iter().for_each(|arg| self.visit_expr(arg)),
                Err(_) => self.visit_blocks_in(mac.tokens.clone()),
            }
            syn::visit::visit_macro(self, mac);
        }
    }
    impl Finder<'_> {
        /// Visit every brace group in `tokens` that parses as a block's
        /// statements, and look inside the ones that don't.
        fn visit_blocks_in(&mut self, tokens: proc_macro2::TokenStream) {
            for tree in tokens {
                let proc_macro2::TokenTree::Group(group) = tree else {
                    continue;
                };
                let stmts = (group.delimiter() == proc_macro2::Delimiter::Brace)
                    .then(|| syn::Block::parse_within.parse2(group.stream()).ok())
                    .flatten();
                match stmts {
                    Some(stmts) => stmts.iter().for_each(|stmt| self.visit_stmt(stmt)),
                    None => self.visit_blocks_in(group.stream()),
                }
            }
        }
    }
    let ast = syn::parse_file(text).unwrap_or_else(|e| panic!("{file} does not parse: {e}"));
    let mut finder = Finder {
        file,
        found: Vec::new(),
    };
    finder.visit_file(&ast);
    // A macro body parsed out of its tokens can keep spans the visitor saw
    // already; one line per offender is enough.
    finder.found.dedup();
    finder.found
}

#[test]
fn no_string_is_cut_at_a_clamped_byte_count() {
    let root = root();
    let krates = crates(&root);
    let files: usize = krates.iter().map(|krate| sources(krate).len()).sum();
    assert!(
        files > 20,
        "the scanner found {files} files in the workspace's crates, not a workspace"
    );

    let mut offenders = String::new();
    for krate in &krates {
        for path in sources(krate) {
            let name = path
                .strip_prefix(&root)
                .unwrap_or(&path)
                .display()
                .to_string();
            let text = std::fs::read_to_string(&path).expect("a readable source file");
            for hit in clamped_slices(&name, &text) {
                let _ = writeln!(offenders, "  {hit}");
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "a slice cut at a byte count clamped to len():\n{offenders}\n\
         The clamp keeps the index in range but not on a char boundary, so it panics on the \
         first multibyte char that lands there. Snap the bound instead: \
         `&s[..s.floor_char_boundary(n)]`. If what is sliced is bytes or a Vec, not a str, \
         write the clamp as `v.get(..n).unwrap_or(v)`."
    );
}

#[test]
fn the_scanner_sees_a_planted_clamp() {
    // A scanner that matched nothing would pass in silence forever.
    let planted = r#"
        fn a(s: &str) -> &str { &s[..s.len().min(8)] }
        fn b(s: &str) { tracing::debug!("x {:?}", &s[..s.len().min(100)]); }
        fn c(s: &str) -> &str { &s[..std::cmp::min(s.len(), 8)] }
        fn d(s: &str) -> &str { &s[..8.min(s.len())] }
        async fn e(mut rx: Rx) { tokio::select! { Some(l) = rx.recv() => { warn!("{}", &l[..l.len().min(9)]); } } }
        fn clean(s: &str) -> &str { &s[..s.floor_char_boundary(8)] }
        fn clean_get<T>(v: &[T]) -> &[T] { v.get(..8).unwrap_or(v) }
        fn clean_trim(s: &str) -> &str { &s[..s.len() - 1] }
        fn clean_tail(s: &str) -> &str { &s[s.len().saturating_sub(8)..] }
    "#;
    let hits = clamped_slices("planted.rs", planted);
    let want = [
        "planted.rs:2",
        "planted.rs:3",
        "planted.rs:4",
        "planted.rs:5",
        "planted.rs:6",
    ];
    assert_eq!(
        hits, want,
        "the scanner stopped finding clamped slices, or started finding things that are not"
    );
}
