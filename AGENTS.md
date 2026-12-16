# Notedeck Agent Development Overview

This document captures the current architecture, coding conventions, and design patterns across the Notedeck repository to help new agent-driven experiences slot cleanly into the existing codebase.

## Work Tracking

All work is tracked on the **Headway board** via `nd headway`, not GitHub
Issues. See the `headway` skill (`.claude/skills/headway/SKILL.md`) for the full
command reference; the board flows
`Backlog → Todo → In Progress → In Review → Done`. `nd` is notedeck's one CLI
(`nd headway`, `nd agentium`, `nd notebook`; see the `nd` skill). It runs each
command in the notedeck on this machine, starting a headless one when none is
running, and signs as that notedeck's account.

- **Before starting work**: `nd headway show --board <board>` to read the
  board. If a card for the work exists, move it to In Progress: `nd headway move
  <card> --col in-progress`. If none exists, add one: `nd headway add "<title>"
  --board <board> --col in-progress`. Then
  comment on the card that work has begun, and if you are a Dave agentic session
  include your own `agentium:` session ref in that comment (e.g. `nd headway comment
  <card> "starting work (agentium:<word-id>): ..."`) so a reviewer can jump to
  the session transcript for in-progress work, not just finished work. Find your
  ref with `echo "$AGENTIUM_SESSION"` — see the `agentium` skill
  (`.claude/skills/agentium/SKILL.md`) for the fallback when that's unset.
  If you are a Dave agentic session, once the card exists and work on it
  starts in this session, title the session with the card's full ref and link
  it to the card, so Dave's session list draws the row as the card's live chip
  and `nd agentium show` names the card: `nd agentium rename
  "$AGENTIUM_SESSION" headway:<board>/<word-id>` and `nd agentium link
  "$AGENTIUM_SESSION" headway:<board>/<word-id>`. A session spawned for the
  card with `--title`/`--issue-url` has both already; the commands then say
  `(already)`.
- **Task breakdown**: Use one card per unit of work; `desc`/`label` for detail.
- **When done with the work**: Always commit your changes (see Committing
  below), then record the commit on the card with `nd headway review <card>`, run
  from the checkout (add `--explainer <url>` when there is an explainer page).
  It captures the commit, branch, host, repo path and your `agentium:` ref from
  git and `$AGENTIUM_SESSION`, so headway can later show the diff; see `nd headway
  review --help`. Then comment on the card with the commit hash **and its
  title** so the reference survives a rebase (which changes the hash but not the
  title) and future iterations can see what's already been done: `nd headway
  comment <card> "committed <hash> (\"<title>\"): ..."`. Grab the hash-and-title
  form with `git --no-pager show -s --pretty=fixes <commit>` (it prints `Fixes:
  <hash> ("<title>")`; reuse the `<hash> ("<title>")` part). If you are a Dave
  agentic session, also include your own `agentium:` session ref beside the hash
  (e.g. `committed <hash> ("<title>") (agentium:<word-id>): ...`) so a reviewer
  or future iteration can jump straight to the session transcript. Find your ref
  with `echo "$AGENTIUM_SESSION"` — see the `agentium` skill
  (`.claude/skills/agentium/SKILL.md`) for the fallback when that's unset. This
  comment is read in the context of code review and follow-up work, so use it to
  note anything specific that should be tested or interesting things worth
  flagging beyond the commit message that would help someone reviewing the
  implementation. Then move the card to In Review so the change can be tested:
  `nd headway move <card> --col in-review`. Don't leave finished work uncommitted
  or sitting in In Progress. Leave the card in In Review until verified.
- **On completion**: Once the change is verified, move the card to Done:
  `nd headway move <card> --col done`.
- Cards are addressed by their full `headway:<board>/<word-id>` ref or a short
  id prefix (from `show`); always `show` before editing. If nd exits 2, no
  notedeck could be reached or started: tell the user rather than working
  around it.

**What you wanted and worked around goes in `docs/hindsight/`.** A helper you
wrote and deleted, a check that would have caught your miss, a seam the code
lacks: find its file there, or start one, and add one line naming your card and
what it cost you. The file is a `# title`, a blank line, a header, a blank
line, then one `- headway:<board>/<word-id> — <what it cost>` line per card
(the card's own board, e.g. `- headway:notedeck/<word-id> — …`), so a want's
count is its number of lines, and `scripts/hindsight.sh` ranks them. The header
is `Card: headway:<board>/<word-id>` once a card builds the want, then one or
two lines, unlabelled, on what the want is and what going without it costs;
rewrite them only when your line changes that. `/hindsights` fills in the card,
on the `notedeck` board under its `epic,hindsight` card. Search the directory
first: a near-duplicate splits a count that should be one. Two lanes adding to
one file keep both lines. The commit that builds a want deletes its file.
`crates/bin_testing/tests/hindsight.rs` holds the shape; run it with `cargo
test -p bin_testing --test hindsight`.

## Committing

After a change lands, move its Headway card to In Review
(`nd headway move <card> --col in-review`); move it to Done once it's verified.

Every commit must include a Changelog git trailer. For user-facing changes, use `Changelog-{Added,Changed,Fixed,Removed}`. For internal changes (refactors, CI, tooling, docs, etc), use `Changelog-None:`. Examples:

   Changelog-Added: Add new zap metadata stats on notes

Bug fixes

   Changelog-Fixed: Fix a bug with foo's not toggling the bars

Or if there's nothing interesting to note (refactors, etc)

   Changelog-None:

When fixing a bug introduced by another commit, add:

   Fixes: 69007fce5002 ("messages: make profile pictures clickable to open in columns")

You can create this line with `git --no-pager show -s --pretty=fixes <commit>`

Every commit should also record the work it belongs to as git trailers so the
commit itself points back at the board card and, for agentic sessions, the
session transcript:

   Headway: headway:board/word-id
   Agentium: agentium:word-id

Use the full scheme refs (`headway:<board>/<word-id>`, `agentium:<word-id>`),
never a bare word-id or the old hash form. The `Headway:` trailer is the URI of
the card the commit advances; add it to every commit that maps to a card. The
`Agentium:` trailer is only for Dave agentic sessions — find your ref with
`echo "$AGENTIUM_SESSION"` (see the `agentium` skill for the fallback when that's
unset) and omit the trailer entirely when you're not running inside a session.
These trailers are in addition to — not a replacement for — the headway
done-comment described under Work Tracking above.

## Repository Topology

- **`crates/notedeck`** – Core framework: application host (`Notedeck`), shared services (`AppContext`, `Accounts`, caches, persistence, localization).
- **`crates/notedeck_chrome`** – Container UI that boots Notedeck, manages the application switcher/sidebar, and wires apps into the main window.
- **`crates/notedeck_columns`** – Primary “Damus” client: timelines, decks/columns, routing, multi-relay subscription management.
- **`crates/notedeck_ui`** – Reusable egui widgets (`NoteView`, media renderers, profile components) and UI utilities.
- **`crates/notedeck_dave`** – Dave AI assistant showcasing agent-style tooling, streaming responses, and custom rendering.
- **`crates/tokenator`** – Text token utility library used by other crates.

## Core Abstractions & Patterns

### Application Host

- **`App` trait** (`crates/notedeck/src/app.rs`): Apps implement `update(&mut self, &mut AppContext, &mut egui::Ui) -> AppResponse` to drive egui rendering and signal high-level actions (`AppAction` for route changes, chrome toggles, etc.).
- **`Notedeck` struct** (`crates/notedeck/src/app.rs`) owns global resources—NostrDB connection, caches, relay pool, accounts, zaps, localization, clipboard, frame history—and injects them through `AppContext`.
- **`AppContext`** (`crates/notedeck/src/context.rs`) is the dependency hub handed to every app update. It exposes mutable handles to services (database, caches, relay pool, account state, localization, settings, wallet) so apps stay decoupled from the host.
- **`AppResponse`** carries optional actions and drag targets; chrome inspects it to react to app-level intent.

### UI Container & Navigation

- **Chrome shell** (`crates/notedeck_chrome/src/chrome.rs`): wraps multiple `App` instances, draws sidebar navigation, and forwards egui `update` passes to the active app.
- **`NotedeckApp` enum** (`crates/notedeck_chrome/src/app.rs`) defines the shipping app roster (Columns/Damus, Dave, others) and provides constructors for wiring new apps.

### Concurrency & Thread Safety

- **No Mutexes in UI paths**: The render loop must never block. All UI code operates on owned data or uses `Rc<RefCell<>>` for single-threaded interior mutability.
- **Cross-thread sharing**: Prefer share-nothing channels over Mutex-based shared state when building concurrent application features.

### Nostr Data & Networking

- **Database**: `nostrdb::Ndb` is the primary storage/query engine. Transactions are short-lived (`Transaction::new`) and most reads flow through caches.
- **Caches**:
  - `NoteCache` (NIP-10/thread metadata),
  - `Images` (image/GIF cache),
  - `UnknownIds` (tracks pubkeys/notes discovered via tags).
- **Relay management**: `enostr::RelayPool` is shared in `AppContext`. Apps enqueue filters, process `RelayEvent`s, and update timelines.
- **Subscriptions**: Columns crate layers `Subscriptions`, `MultiSubscriber`, and `TimelineCache` to fan out relay queries per column. Unknown IDs are resolved lazily and retried until satisfied.
- **Debouncing & persistence**: `TimedSerializer` + `Debouncer` persist settings/state without hammering the filesystem (`crates/notedeck/src/timed_serializer.rs`).

### UI Composition

- **Immediate-mode UI**: All apps render with `egui`, respecting the host’s `Context` for theming and input.
- **Shared components** (`crates/notedeck_ui`):
  - `NoteView` bundles author header, body, media, and action bar with configurable `NoteOptions`.
  - Profile widgets (`ProfilePic`, `ProfilePreview`), media viewers, mention chips, and timeline helpers keep rendering consistent.
- **Columns-specific layout**: `Damus` app (`crates/notedeck_columns/src/app.rs`) manages decks, per-column routers, timeline hydration, and keyboard navigation. It uses `StripBuilder` and custom panels for multi-column flows.
- **Chrome** handles responsive breakpoints (e.g., `ui::is_narrow`) to switch layouts for mobile widths.

### Async & Background Work

- **Promise-based async** (`poll_promise::Promise`): The dominant pattern for async work. Promises are polled via `promise.ready()` in the render loop—never blocking. Results are consumed when available.
- **`JobPool`** (`crates/notedeck/src/job_pool.rs`): A 2-thread pool for CPU-bound work (e.g., blurhash computation). Returns results via `tokio::sync::oneshot` wrapped in Promises.
- **Tokio tasks**: Network I/O, wallet operations, and relay sync use `tokio::spawn()`. Use `tokio::task::JoinSet` when managing multiple concurrent tasks.
- **Dave async**: Streams AI tokens through channels, spawns tasks with `tokio::spawn`, and updates the UI as chunks arrive—see `crates/notedeck_dave/src/lib.rs`.
- **Relay events**: Columns polls `RelayPool::try_recv()` inside the egui loop, translates network activity into timeline mutations, and schedules follow-up fetches (e.g., `timeline::poll_notes_into_view`).

### Localization, Styling, Persistence

- **Localization**: `tr!`/`tr_plural!` macros (documented in `crates/notedeck/DEVELOPER.md`) normalize strings into Fluent keys. `LocalizationManager` caches translations; locale is saved via `SettingsHandler`.
- **Themes & fonts**: `ColorTheme`, `NamedFontFamily`, and theme builders ensure consistent typography and give dark mode a black (OLED-friendly) ground.
- **Settings & tokens**: `SettingsHandler` stores theme, zoom, locale, and textual toggles; `TokenHandler` persists auth tokens safely.

### Dave Agent Patterns (Template for Future Agents)

- **Structured tool system** (`crates/notedeck_dave/src/tools.rs`): Defines tool metadata, JSON argument parsing, and execution into typed responses. Great reference for agent capabilities (search, present notes).
- **Streaming UI**: Uses `mpsc` channels to surface streaming AI output while continuing to render frames (`crates/notedeck_dave/docs/developer-guide.md`).
- **No app-specific dependencies**: Dave reaches cards through notedeck's reference registry (`ReferenceParser`, `KindRenderer::title`/`outline`) and event sources (`App::event_sources`), never the `headway` crate. `crates/bin_testing/tests/dave_no_headway.rs` fails if `notedeck_dave` depends on it again.
- **Custom rendering**: Demonstrates embedding WebGPU callbacks for 3D avatars while remaining within egui’s lifecycle.

## Coding Conventions & Practices

- Run `cargo fmt --all && cargo clippy` when you're done your work, ensure that all lints are fixed before committing.
- If your change can reach a render, run `scripts/snapshot-test --changed --debug` before committing. It runs only the snapshot suites your uncommitted work can affect (the crates it touches and their dependents) and names each png that no longer matches. Re-record the ones you restyled on purpose in the same commit (`scripts/snapshot-test --update -p=<crate> <test name>`); any other is a regression. A png left stale is one the next card's `--update` rewrites and has to prove isn't its own. A png that fails only under `--debug` is drawn on a wall-clock frame: confirm it without `--debug` before re-recording. On a Mac without Docker, `scripts/snapshot-test --preview -p=<crate>` renders on the host GPU to `<name>.preview.png` beside each png so you can look at a restyle; it compares nothing and a preview is never committed.
- Snapshot pngs are Git LFS objects (`.gitattributes`); `assets/` and the Android mipmaps are not. A session needs git-lfs on PATH to re-record a png (the clean filter turns it into a pointer on `git add`) and to push one (the pre-push hook uploads the object and refuses the push without git-lfs). A raw png staged into a snapshot dir fails `cargo test -p bin_testing --test lfs_snapshots`; `git add --renormalize <path>` fixes it. A lane that re-recorded pngs before the move rebases with `git rebase -X renormalize autowork`.
- Rust 2021, edition-lints are strict; clippy `disallowed_methods` is denied at crate root to enforce API hygiene (`crates/notedeck/src/lib.rs`).
- Prefer module-level organization over monolithic files; each feature (accounts, decks, timelines, media) lives in its own module tree.
- Use `tracing` macros for structured logging and `profiling` scopes where hot paths exist (Columns' relay/event loop).
- Mark performance-critical functions with `#[profiling::function]` for visibility in the puffin profiler.
- UI code embraces egui idioms: builder chains, closures returning `Response`, `ui.vertical`/`horizontal` for layout.
- Tests live alongside modules (e.g., `JobPool`), often using `#[tokio::test]` when async behavior is involved.
- Localization updates: run `python3 scripts/export_source_strings.py` after changing user-facing strings and commit the FTL diff it makes; translators rely on the generated Fluent files. CI's lint job runs it with `--check`, so the committed files always match the source and the diff is only your own strings.

## Integrating New Agents

1. **Prototype as an App**: Implement the `App` trait, using `AppContext` to read from `Ndb`, inspect accounts, and access localization.
2. **Register in Chrome**: Add a variant to `NotedeckApp`, supply icon/label metadata, and hook it into the sidebar.
3. **Leverage shared UI**: Reuse `notedeck_ui` components (note previews, media viewers) for consistency. Compose with `NoteContext` when rendering Nostr events.
4. **Relay access pattern**: Subscribe to the relevant Nostr kinds through `RelayPool`, mirroring Columns’ subscription helpers or Dave’s targeted queries.
5. **State & persistence**: Store lightweight view state in your app struct; use `TimedSerializer` only if persisting user preferences.
6. **Localization & theming**: Wrap strings with `tr!`, respect `ctx.style()` for colors/fonts, and support narrow layouts.

## Reference Material

- `README.md` for project overview and crate map.
- `crates/notedeck/DEVELOPER.md` for core architecture, localization, caching.
- `crates/notedeck_chrome/DEVELOPER.md` for container lifecycle and theming.
- `crates/notedeck_columns/DEVELOPER.md` for timeline/deck architecture.
- `crates/notedeck_dave/docs/*.md` for agent-style tooling and streaming patterns.
- `crates/notedeck_ui/docs/components.md` for reusable widgets.

## Notedeck Coding Patterns

1. Please make all **commits logically distinct**.
2. Please make all **commits standalone** (i.e. so that they can be readily removed tens of commits later without impact the rest of the code).
3. Related to logically distinct code, and standalone commits care must be taken for all **code to be human readable, and reviewable by human developers**.
4. Please set up code for **performance profiling utilizing puffin** (e.g. `cargo run --release --features puffin`).
5. Related to **Puffin & performance profiling**, for code suspected of impacting performance, carefully consider adding performance profiling attributes such as e.g. profiling::function in order to see functions performance in the profiler.
6. **Global variables are not allowed** in this codebase, even if they are thread local. State should be managed in an struct that is passed in as reference.
7. **Inspect notedeck code for reusable components, elements, patterns** etc. before creating new code for both A) notedeck updates, and B) apps built on notedeck.
8.  **Nevernesting** — favor early returns and guard clauses over deeply nested conditionals; simplify control flow by exiting early instead of wrapping logic in multiple layers of `if` statements.
9.  **Do not fudge CI tests**, in order to get a commit or PR to pass. Instead identify the underlying root cause of CI failure, and address that.
10. Before proposing changes, please **review and analyze if a change or upgrade to nostrdb** is beneficial to the change at hand.
11. **Ensure docstring coverage** for any code added, or modified.
12. Run **cargo fmt, cargo clippy, cargo test**.
13. **Do not vendor code**. In cargo.toml replace the existing url with the fork that includes the new code. If vendoring is absolutely necessary you must present the case why no other options are feasible.
14. **Avoid Mutexes** — prefer `poll_promise::Promise` for async results, `Rc<RefCell<>>` for single-threaded interior mutability, or `tokio::sync::RwLock` when cross-thread sharing is truly necessary. Mutexes can cause UI stalls if held across frames.
15. **Per-frame UI constraints** — the UI runs every frame; never block the render loop. Use `Promise::ready()` for non-blocking result checks. Offload CPU-heavy work to `JobPool` or `tokio::spawn()`, returning results via channels or Promises.
16. **Cherry-pick commits** — when incorporating work from other branches or contributors, use `git cherry-pick` to preserve original authorship rather than copying code manually.
17. **Frame-aware animations** — for animations (GIFs, video), track `repaint_at` timestamps and only request repaints when necessary; avoid spinning every frame.
18. **No allocation in ui functions** — this is an immediate-mode UI: every `*_ui` function runs each frame, so don't build `Vec`s, clone collections, or otherwise allocate inside them. Iterate lazily (probe with `.next().is_some()` and re-create the iterator instead of collecting), borrow with `Cow`/`&str` where the common case doesn't need an owned value, and hoist any allocation that's truly needed out of the per-frame path (e.g. into state that's reseeded only when the underlying data changes).

    This rule is measured, not just asserted. `crates/notedeck_columns/tests/frame_alloc.rs`
    drives a populated Columns timeline and counts what one steady-state frame allocates
    on the UI thread, against a budget that was measured rather than chosen. Adding an
    allocation to a per-frame path fails it. The measurement is bit-exact, so the budget
    has no tolerance: if it moves, re-measure and write the new number down.

    Notedeck cannot assert *zero* — egui rebuilds its shape list every pass by design — so
    the check is a ratchet rather than an absolute. `crates/notedeck_testing/src/alloc.rs`
    holds the allocator and the reasoning, including what the per-thread counters
    deliberately cannot see. To find out where a frame's allocations go:

        cargo test -p notedeck_columns --test frame_alloc -- --ignored --nocapture

19. **A group of parameters or return values is a struct with named fields, never a
    tuple.** No `-> (A, B)`, `-> Option<(A, B)>`, `-> impl Iterator<Item = (A, B)>`,
    `fn f(pair: (A, B))`, or `type Foo = (A, B)`. Name the struct for what it holds
    (`Split { rows, cols }`), not `FooArgs`. `crates/bin_testing/tests/signatures.rs`
    fails on one in any crate of the workspace
    (`cargo test -p bin_testing --test signatures`).
20. **A new note kind keeps its data in tags, not JSON in `content`.** Write each
    field as its own tag (`["value", "CAD"]`) with nostrdb's `NoteBuilder`, and read
    it back with `tag.get_str(1)`. The `&str` borrows straight from the note in the
    transaction, so a read parses and copies nothing, and the fields stay visible to
    nostrdb's tag filters. JSON content has to be parsed into owned values on every
    read. `content` is for text a person wrote: a note body, a comment, an article.
    Two traps come with tags. A 64-hex tag value is stored as a 32-byte id, which
    `get_str` and string filters silently miss, so prefix it (`seg:<sha256>`) or read
    it with `get_id`. And read the newest revision of a replaceable kind through
    nostrdb_net's `query_replaceable`, not a hand-rolled fold. `crates/cashflow/src/vault.rs`
    (`Record`, `TagWriter`, `tag_value`) is a worked example.



Use this guide as a launchpad when extending Notedeck with new agents or protocol features. It highlights where to attach new functionality without duplicating existing infrastructure.
