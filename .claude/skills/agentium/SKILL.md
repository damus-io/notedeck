---
name: agentium
description: Query and control Dave agentic sessions from the command line via `nd agentium` (the agentium tools of the running notedeck, crates/notedeck_dave/src/data_tools), and find your OWN session's agentium: reference. Use when an agent running inside a Dave session needs its own ref (e.g. for a headway done-comment), to list sibling sessions, spawn or steer one, or to pull another session's detail or full conversation transcript — e.g. "what's my agentium ref", "list the running agent sessions", "show sessions in this cwd", "read session X's transcript".
---

# Agentium sessions from the command line: `nd agentium`

`nd agentium <command>` runs one of the running notedeck's agentium tools over
its local socket (see the `nd` skill). They read and control **Dave agentic
sessions** — the Claude/Codex sessions Dave spawns — by folding their
kind-31988 session-state events out of the notedeck's own nostrdb, and they
publish control commands (spawn, send, interrupt, …) as that notedeck's
account. The tools live in `crates/notedeck_dave/src/data_tools/` (reads in
`mod.rs`, control in `control.rs`, streams in `stream.rs`, profiles in
`profile.rs`, agent specs in `spec.rs`); the session model is in `crates/agentium-core`.

Sessions are **PNS-encrypted to their owner**, so the tools only ever see the
sessions of the notedeck's own account.

## Running it

```bash
nd agentium list                         # nd on PATH (scripts/install-clis)
cargo run -q -p nd_cli -- agentium list  # or from a checkout
```

With no notedeck running, nd starts a data-only headless one itself. That one
is **never a Dave host**: it reads and publishes, but a spawn it sends is run
by whichever Dave host the target names, not by it.

`nd agentium --help` lists the commands; `nd agentium <command> --help` prints
that command's own arguments and the tool it runs, and `nd help options` the
options every run takes and the exit codes. Every command takes `--json`,
`--pager`/`--no-pager` and `--color <auto|always|never>`.

`agentium <command>` still works through a shim (`scripts/shims/nd-shim`) that
runs `nd agentium <command>`, but type `nd agentium` in anything new.

## Identity, and there is no sync step

There is no login and no `--relay`/`--db`/`--nsec`: the notedeck answering the
socket is the identity, and its nostrdb is the store, kept current by its own
relay sync. A read answers from what that notedeck already has, so there is no
`--no-sync` (the shim drops it) and no per-call reconcile to wait for. To work
against a private notedeck, point `NOTEDECK_SOCKET` at its socket.

## The `agentium:` reference

Every session has a stable, sayable reference of the form
`agentium:<word-word-word>` (three BIP-39 words), e.g.
`agentium:maple-river-canyon`. It uses a `:` scheme (not a `#` sigil) so it
survives nostrdb tokenization and needs no shell quoting. The word-id is a
one-way hash of the session's stable id (its kind-31988 `d`-tag, the field
`claude_session_id` in JSON) — so you can derive the URI from the id but **not**
the id back from the words. Quote the `agentium:` URI when referring a human to a
session; keep the raw id when you need to match a session programmatically.

To derive it yourself, `nd agentium id <d-tag…>` prints each d-tag's
`agentium:` ref. It computes the hash and reads nothing, so it also works on a
d-tag read out of some other store, e.g.
`ndb -d <datapath>/db query --kind 31988`.

## Finding your OWN session ref

An agent running **inside** a Dave session (Claude or Codex backend) has its own
identity exported into its environment by `notedeck_dave` when the backend is
spawned:

- **`AGENTIUM_SESSION`** — the sayable `agentium:<word-id>` URI. This is the ref
  to quote into a headway done-comment or any human-facing note.
- **`AGENTIUM_SESSION_ID`** — the raw, lossless session id (the kind-31988
  `d`-tag). Use this when you need to match your row deterministically in
  `list --json`.

So the reliable, one-line way to get your own ref is just:

```bash
echo "$AGENTIUM_SESSION"        # -> agentium:maple-river-canyon
```

If `$AGENTIUM_SESSION` is unset (e.g. an older Dave build that predates the env
export), fall back to matching your raw id in the machine-readable listing:

```bash
# deterministic: match on the raw id
nd agentium list --json | jq -r \
  --arg id "$AGENTIUM_SESSION_ID" \
  '.[] | select(.claude_session_id == $id) | .agentium_uri'

# last resort with neither var set — filter by cwd/host and eyeball the row
# (ambiguous when several sessions share a cwd, so prefer the env vars):
nd agentium list --json --cwd "$PWD" --host "$(hostname)"

# or derive it straight from the raw id
nd agentium id "$AGENTIUM_SESSION_ID"
```

## `list` — read sessions

`list` prints this identity's sessions, newest first, grouped by host. Filters
are case-insensitive substring matches (except `--status`, which is exact):

```bash
nd agentium list                          # human-readable, grouped by host
nd agentium list --status working         # idle|working|needs_input|error|done|pending
nd agentium list --cwd notedeck           # sessions whose working dir contains "notedeck"
nd agentium list --host mbp --backend claude
nd agentium list --json                   # machine-readable; the raw session set
```

`--json` emits an array of objects, each the folded `SessionState` plus an added
`agentium_uri` field. Useful fields:

| field                | meaning                                                        |
|----------------------|----------------------------------------------------------------|
| `agentium_uri`       | the sayable `agentium:<word-id>` ref                           |
| `claude_session_id`  | the stable kind-31988 `d`-tag (matches `$AGENTIUM_SESSION_ID`) |
| `title`              | session title                                                  |
| `cwd`                | working directory                                              |
| `status`             | idle / working / needs_input / error / done / pending         |
| `hostname`           | host the session runs on                                       |
| `backend`            | claude / codex / …                                             |
| `cli_session_id`     | the backend CLI's own session id (for `--resume`); may be null |

Note the id distinction: `claude_session_id` is agentium's own stable identity
(what the word-id hashes), **not** the backend CLI's session id — that's
`cli_session_id`, a separate value used for resuming the underlying CLI.

## `watch` — live dashboard of every session

`watch` is `list` kept live: one flat row per session (status, title, host, cwd,
backend, mode, last activity), sessions waiting on the user first
(needs_input > working > error > pending > idle > done, then most recently
active), under a count per status. Last activity counts streamed messages, not
only status changes. It takes the `list` filters and `--deleted`/`--all`.

```bash
nd agentium watch                         # redraws in place on a terminal until Ctrl-C
nd agentium watch --once                  # one frame, then exit — use this from an agent
nd agentium watch --status needs_input    # only the sessions waiting on someone
nd agentium watch --jsonl                 # one JSON line per status change, for a script
```

On a terminal it takes over the screen; into a pipe it prints each changed
frame in full, separated by a blank line. `--jsonl` instead streams one
`{from, to, last_activity, session}` line per status change (the statuses when
it starts are the baseline and print nothing), which is what a script that
waits for a session to finish wants. Lines clip to `$COLUMNS` (else the
terminal width); piped frames aren't clipped. **An agent should use `--once`**
(or `list --json` for machine-readable output) — a bare `watch` never exits.

## Selecting a session

`show`, `log`, `resume`, `send`, `interrupt`, `approve`/`deny`, `mode`,
`link`/`unlink` and `rename` take a **session selector** —
any of: the raw `claude_session_id` (d-tag), the `cli_session_id`, an
`agentium:<word-id>` ref (with or without the `agentium:` prefix), a unique id
prefix, or a unique title substring. For `show`, `log` and `rename` the
selector is **optional** and defaults to `$AGENTIUM_SESSION`, so an agent
running inside a session can address itself (the other commands that act on a
session always require an explicit selector):

```bash
nd agentium show                    # this session (via $AGENTIUM_SESSION)
nd agentium log agentium:maple-river-canyon
nd agentium show "Fix relay reconnect"   # unique title substring
```

Selectors resolve across live **and** soft-deleted sessions, so a durable
`agentium:` ref still reads after its session was closed.

## `show` — session detail

`show` prints one session's detail: its kind-31988 state, the run-configs on its
host+cwd, its latest token usage, and a conversation summary (message count +
every pending permission request, each with the 8-digit id `approve`/`deny
--request` takes). `--json` emits the structured detail object, with pending
requests under `conversation.pending_permissions`.

```bash
nd agentium show                          # detail for the current session
nd agentium show maple-river-canyon --json
```

## `log` — conversation transcript

`log` prints one session's full conversation, **one entry per message, in
order** (millisecond wall-clock — the display order Dave itself uses). This is
the command for pulling context out of another session. Named after `git log`,
and like it, long output is paged.

```bash
nd agentium log                           # this session's transcript
nd agentium log maple-river-canyon        # another session's transcript
nd agentium log X --role user,assistant   # only the human turns + Dave's replies
nd agentium log X -n 20                    # just the last 20 messages
nd agentium log X --tools                 # include tool_call/tool_result (folded by default)
nd agentium log X --json                  # structured, role-tagged message objects
nd agentium log X --jsonl                 # raw reconstructed claude-code JSONL
nd agentium log X --follow                # print the tail, then stream new messages
nd agentium log X -n 20 -f                # last 20, then follow (like `tail -n 20 -f`)
```

Flags:

| flag                       | effect                                                         |
|----------------------------|----------------------------------------------------------------|
| `--role <r[,r…]>`          | keep only these roles (comma-separated and/or repeatable); one of `user`, `assistant`, `tool_call`, `tool_result`, `permission_request`, `subagent`, `system`, `error`, `compaction`, `todo` |
| `--last <n>`, `-n <n>`     | only the last `n` messages (after other filters); with `--follow`, sizes the initial tail |
| `--tools` / `--no-tools`   | show or fold (default) `tool_call`/`tool_result` messages. A transcript is mostly tool noise, so `log` reads as the human conversation until `--tools` asks for the rest |
| `--json`                   | one role-tagged JSON object per message (a lossy display view). With `--follow`, streamed newline-delimited (one object per new message) |
| `--jsonl`                  | raw reconstructed claude-code JSONL from the kind-1989 archive (the lossless source, in original `seq` order — a different axis than the display stream) |
| `--follow`, `-f`           | after the tail, keep streaming each new message as it lands (and status changes, e.g. `-> needs_input`) until Ctrl-C. Conflicts with `--pager`/`--jsonl` (a live stream can't be paged or reconstructed from the point-in-time archive) |
| `--color auto\|always\|never` | ANSI color; `auto` (default) follows the sink. Use `always` to keep color when piping into your own pager (e.g. `\| less -SR`) |
| `--pager` / `--no-pager`   | force/disable paging. Default: page when stdout is a terminal (never for `--follow`) |

The pager command is `$AGENTIUM_PAGER`, then `$PAGER`, else `less -R`. When
scripting (parsing output), prefer `--json`/`--jsonl`; piping to a non-terminal
already disables the pager and color automatically. `--follow` is `tail -f` for a
session's transcript — the streaming *mode* of `log`, not a separate command.

## `grep` — search message text across sessions

`grep <pattern>` searches every session the `list` filters select — **deleted
ones included** — and prints each matching line under its session's `agentium:`
ref, status (`● Working`, `○ Idle`, `⊘ Deleted`, … — the same glyphs and colors
`list` uses) and title. This is the command for
"which session was it where I…" — the one that answers across the whole corpus
instead of one transcript.

```bash
nd agentium grep "resize hook"                       # every session, live or deleted
nd agentium grep -i terminal --cwd Shipwright        # case-insensitive, one tree
nd agentium grep '\bTODO\b' --role assistant         # a regex, over Dave's replies only
nd agentium grep -i panic --tools                    # search tool call/result text too
nd agentium grep -i wgpu --json                      # matches grouped under each session
```

The pattern is a **regex** (Rust `regex` syntax); `-i`/`--ignore-case` folds case.
An unparseable pattern fails immediately, before anything is searched.

Which sessions are searched: the same filters `list` takes — `--cwd`, `--host`,
`--status`, `--backend` — except that, unlike `list`, deleted sessions are
searched by default (`--deleted` narrows to only those; `--all` is accepted and
changes nothing; `--status <s>` keeps one status, so it also drops deleted).
Which *messages* are searched: the same filters `log` takes — `--role`,
`--tools`, `--last`. So `--role assistant` searches only Dave's replies, and
`--cwd foo` searches every session (live or closed) in that tree. Tool
traffic is folded by default here too, which matters more than in `log`: a
`tool_result`'s searched text is its one-line render summary, never its full
output, so tool hits are mostly the command line that happened to mention the
word. Pass `--tools` when you do want those.

Matching is per line, like `grep`, over the same rendered body `log` prints, and
`--json` emits one object per matching session: the session's `list --json`
fields (so `agentium_uri` feeds straight back into `log`/`send`) plus a `matches`
array of `{role, text}`.

**Prefer this over a shell loop.** The obvious hand-rolled equivalent —

```bash
for s in $(nd agentium list --json | jq -r '.[].agentium_uri'); do nd agentium log "$s" | grep -i term; done
```

— makes one call per session, and each `log` renders a whole transcript just
to throw most of it away. `grep` reads every session from one transaction in
the notedeck and sends back only the matching lines. `--status <s>` (e.g.
`--status working`) keeps the search to live sessions, which is far faster on
a corpus of thousands of closed ones.

## `resume` — reopen a closed session

`resume <session>` reopens a closed (even soft-deleted) session on its host so a
new message drives its backend again, reviving its `agentium:` ref in place. It
needs a session whose backend actually started (a non-empty `cli_session_id`).

```bash
nd agentium resume maple-river-canyon
```

## `send` — send a message to a session

`send <session> <text…>` publishes a `user` message onto a **live** session's
conversation so its running agent (local *or* remote) picks it up over relay
sync, then reports the resulting event id. This is the first write command — the
way to steer another session from the shell.

```bash
nd agentium send maple-river-canyon run the tests and fix any failures
nd agentium send maple-river-canyon "keep the exact  spacing"   # quote to preserve it
nd agentium send maple-river-canyon hi --json                   # {"session","event_id"}
nd agentium send --immediate maple-river-canyon stop, read this  # send, then interrupt its turn
```

`--immediate` redirects a running agent: it sends the message, then interrupts
the session's in-flight turn, so the agent stops and reads the message now
instead of when the turn ends. That replaces `nd agentium send <s> "…" &&
nd agentium interrupt <s>`. Only a session whose status is `working` or
`needs_input` is interrupted; an idle one isn't, since the message alone starts
its turn and an interrupt would abort it. `--json` adds `"interrupted": true|false`.

Notes:

- The selector is **required** — unlike `show`/`log` there is no
  `$AGENTIUM_SESSION` default, because the first word would be ambiguous against
  the message text. Pass an explicit selector (any form `list` accepts).
- The message is the remaining words **joined with single spaces**, so short
  prompts need no quoting; quote a single argument to preserve exact spacing.
  Empty/whitespace-only text is rejected.
- Only **live** sessions can be sent to. A soft-deleted session has no backend
  reading its conversation, so `send` refuses and points you at `resume` — reopen
  it first, then send.
- Sent from inside a session (`$AGENTIUM_SESSION` set), the message carries
  that session's ref as a `from-session` tag, and Dave shows it as a violet
  "from <sender>" card rather than a message a person typed. From your own
  shell it carries none.
- `--json` emits `{ "session": "agentium:…", "event_id": "<64-hex>" }`; the plain
  output is `sent to <agentium:ref> (event <hex8>…)`.

## `spawn` — create a new session on a host

`spawn` tells a (local or remote) Dave **host** to create a fresh session, then —
with `--wait` — blocks until that host answers with the new session's kind-31988
state and prints its durable `agentium:` ref. This is how you start a *new*
session you can then drive with `send`. The host must be a running `notedeck_dave`
on the target host; with none running, nothing answers and the wait times out —
but note the command is published *before* the wait, so a timeout is not proof
nothing was created (see **Retrying a spawn is safe** below).

```bash
nd agentium spawn                                   # sibling in this session's own host+cwd
nd agentium spawn --host mbp --cwd ~/dev/notedeck --wait   # print the new agentium: ref
nd agentium spawn --title "Fix the parser" --wait   # give it an explicit, sticky title
nd agentium spawn --host mbp --cwd ~/proj --prompt "run the tests" --wait
nd agentium spawn --permission-mode plan --prompt "design the migration" --wait  # plan first
nd agentium spawn --title headway:dave/<word-id> --issue-url headway:dave/<word-id> --wait  # a card's session
nd agentium spawn --successor --prompt-file <scratchpad>/task.md --ref   # hand your work on; prints just the ref
nd agentium spawn --child --prompt "check the build on mbp" --wait   # a helper that reports back to you
nd agentium spawn --host mbp --cwd ~/proj --wait --json    # {spawn_id,host,session}
nd agentium spawn --host mbp --cwd ~/proj --wait --wait-timeout 60   # give a slow host longer
ref=$(nd agentium spawn --title "Fix the parser" --prompt-file <scratchpad>/task.md --ref)   # capture the ref
```

**Anything longer than a short one-liner goes in a file.** Write the prompt with
the Write tool (into your scratchpad), then pass its path to `--prompt-file`.
Don't compose a prompt in the shell: no heredocs, no `echo`/`printf` pipelines,
no multi-line `--prompt`. Above all, **never put a heredoc inside `$(...)`**.
macOS's `/bin/bash` is 3.2, which finds the end of a `$(...)` by matching parens
and doesn't skip heredoc bodies, quoted delimiter or not. The first stray `)` in
the prompt (a `1)` list item) or apostrophe ends the substitution, the session
gets the prompt cut there, and the rest of the prompt runs as shell, backticked
commands included. A file that nd reads is never parsed by the shell, and
it stays behind as a record of what the session was told. To capture the ref,
use `--ref`, so the `$(...)` holds nothing but the one command.

After a spawn with a prompt, check the stderr receipt (`prompt: <n> bytes, <m>
lines, last line: "…"`) names your file's last line, and that
`nd agentium log "$ref" --role user -n 1 --no-pager` shows the message ending with
it. The `handoff` skill has the recovery for a cut prompt.

Flags:

- `--host <name>` / `--cwd <path>` / `--backend claude|codex` — the spawn target.
  **Omitted, they default to the current session's own state**
  (`$AGENTIUM_SESSION`), so a bare `nd agentium spawn` starts a sibling in the same
  worktree on the same host. `--backend` falls back to `claude`. Outside a
  session they default to this machine and the current directory (a relative
  `--cwd` is taken from the current directory too).
- `--model <id>` / `--profile <slug>` — the model the new session starts on, as
  the backend names it (`opus`, a full id), and the backend profile it runs
  under (see `profile` below). The profile defaults to the current session's
  unless `--backend` is given.
- `--title <text>` — an explicit, **sticky** session title. Without it the title
  derives from (and churns with) the first message; `--title` lands in the
  session's `custom_title` so it shows immediately and survives later messages.
  For a session working a headway card, the title is the card's full ref
  (`--title headway:<board>/<word-id>`): Dave's session list draws a ref title
  as the card's inline chip, so the row shows the card's live title, not a copy
  that goes stale when the card is renamed.
- `--wait` — block (bounded) until the host answers with the new session's state,
  then print its `agentium:` ref. Without it you only get the provisional
  `spawn_id` (the session doesn't exist yet). The bound defaults to 30s (a
  backgrounded Dave host answers on its own frame cadence, so a slow spawn can
  take ~20s); override it per run with `--wait-timeout <secs>` or
  `$AGENTIUM_SPAWN_WAIT`. After 8s a one-time `still waiting…` note prints on
  **stderr** (stdout/`--json` stays clean for scripting).
- `--wait-timeout <secs>` — override the `--wait` bound for this run (flag beats
  `$AGENTIUM_SPAWN_WAIT` beats the 30s default). Handy when a host is known slow
  (bump it) or you want a snappier failure against a host you expect to be up.
- `--ref` — print only the new session's `agentium:` ref on stdout, so
  `ref=$(nd agentium spawn … --ref)` captures it with no `jq`. **Implies `--wait`**.
  When the host doesn't answer in time it prints nothing on stdout and exits
  non-zero, naming the `spawn_id`; the command (and any prompt) was still
  published, so check `list` before spawning again. Exclusive with `--json`.
- `--prompt <text>` — deliver `<text>` as the session's first `user` message once
  it's up. The prompt rides the spawn command and the host delivers it, so it
  lands even if the wait times out. **Implies `--wait`**, only to report the ref.
  Keep it for short, plain one-liners; anything else goes in `--prompt-file`.
- `--permission-mode <mode>` — the permission mode the new session's agent
  **starts in**, instead of the host's default: `default` (aka `manual`) | `plan`
  | `accept_edits` | `auto` | `bypass`. Aliases are normalized, so `acceptEdits`
  and `accept-edits` both work; an unknown mode is rejected before anything is
  published. Use `plan` when the new session should investigate and get approval
  before writing code. **Asking for a mode in the prompt does not work** — the
  session's backend has already launched by the time it reads its first message,
  so this flag is the only way to choose the starting mode. (`bypass` does no
  safety checking at all; it exists here because a spawn is the one moment a
  backend's mode is chosen, but reach for it deliberately.) To change the mode of
  an *already running* session, use `nd agentium mode` (below) or Dave's
  Ctrl+M.
- `--issue-url <uri>` — the issue the new session **works**, as a URI —
  `headway:<board>/<word-id>` for a headway card. It rides the spawn command and
  the host records it verbatim on the session's kind-31988 state (tag
  `issue_url`), so every observer sees it: `show` prints it as an `issue` line,
  `list --json`/`show --json` carry it as `issue_url`, and pressing **`s`** on the
  session in Dave's normal mode opens the card (the reverse of headway's `s`,
  which jumps from a card to its session). A value with no `scheme:` is rejected
  before publishing — a bare word-id names no board, so it couldn't be opened.
  **Pass it whenever the session works a headway card** (`/handoff` and
  `/autowork` do). A resumed session keeps the issue its state already carries;
  to link (or unlink) a session after it was spawned, use `link` below.
- `--child` / `--successor` — how the new session **relates to the one spawning
  it**. Run from inside a session, every spawn records that session's ref as the
  new one's `parent-session`; these add a `relation` beside it: `child` (it works
  for you and messages its result back: each turn it finishes at rest, with
  nothing queued, arrives as a `from-session` message carrying that turn's final
  text, cut at 4000 chars, and wakes you; nothing blocks while you wait), `successor` (it carries your work on, as
  a handoff does; nobody waits for its result). Neither leaves the relation
  `none`: started by you, nothing more. The two are exclusive. Both ride the spawn
  command onto the new session's kind-31988 state (tags `parent-session`,
  `relation`), so `show` prints `parent`/`relation` lines and `list --json`/`show
  --json` carry `parent_session`/`relation`. From a plain shell no parent is
  recorded. `/handoff` and `/autowork` pass `--successor`.
- `--prompt-file <path>` — the escaping-free alternative to `--prompt`, and the
  default for any real task prompt: read the first message from a file the Write
  tool made (see the file rule above). It resolves into the same first message as
  `--prompt` (so it likewise **implies `--wait`**), trims trailing whitespace, and
  is **mutually exclusive** with `--prompt`. `-` reads stdin, which is a trap:
  feeding stdin is how a heredoc creeps back in, so pass a path.
- `--idempotency-key <k>` / `--allow-duplicate` — duplicate control; see
  **Retrying a spawn is safe** below. You rarely pass either: the key is derived
  for you, and `--allow-duplicate` is only for deliberately starting a second
  session the guard would refuse.

Output: plain, no `--wait` → `spawn command sent to <host> (spawn <id8>…)`; with
`--wait` → `spawned <agentium:ref> on <host> (spawn <id8>…)`. `--ref` prints the
bare `agentium:` ref. `--json` emits `{ "spawn_id", "host", "session" }` **on one
line**; `session` is null until `--wait` resolves it. With a prompt, a receipt line
goes to **stderr** either way: `prompt: <n> bytes, <m> lines, last line: "…"`. On a `--wait`
timeout the command was still published, so the session may well exist; the error
names the `spawn_id`. See **Retrying a spawn is safe** below before re-running.

### Retrying a spawn is safe — but check `list` first

`spawn` publishes the command **before** it starts waiting, so a `--wait` timeout
means "we didn't see the answer in time", **not** "nothing was created". A slow
host still materializes the session, and still delivers a `--prompt` (which rides
the command). Re-running on a timeout is how you end up with two agents in one
worktree.

So on a timeout, look before you leap:

```bash
nd agentium list --cwd /path/to/worktree      # did the session actually appear?
```

Two defences also stand behind you:

- A spawn that repeats a recent one — same host, cwd and `--title`, within ten
  minutes — is **refused before publishing**, naming the session it would have
  duplicated plus how to follow it. Untitled spawns aren't guarded (there is
  nothing to compare), so they lean on the second defence.
- Every spawn carries an `idempotency_key` derived from the request itself
  (host+cwd+backend+title+prompt+mode+issue). A host that has already materialized a
  session for that key **answers the repeat with that session** instead of
  creating another, and does not re-deliver its prompt. Pass
  `--idempotency-key <k>` to name the request yourself when you have a better
  notion of identity (a job id, say).

`--allow-duplicate` opts out of both — use it when you really do want a second
session in the same worktree. Neither defence helps against an old `agentium`
client or an old Dave host, so checking `list` stays the habit.

**Don't add `tail -1`/`head -1`/`read -r` to a `--json` pipeline.** `spawn --json`
and `send --json` each emit one record on one line, so `| jq -r .session` is all
you need; against an older build that pretty-printed, those filters turn a
*successful* spawn into an empty string — which reads as a failure and invites
exactly the retry described above.

## `interrupt` — abort a session's in-flight turn

`interrupt <session>` aborts whatever turn/tool loop a **live** session is
running on its host — the CLI companion to pressing Esc in Dave. It publishes a
kind-1988 interrupt command the host applies to its backend (the same
`client.interrupt()` mechanism as the local Esc), then returns.

```bash
nd agentium interrupt maple-river-canyon
```

Notes:

- The selector is **required** (a specific session to interrupt); pass any form
  `list` accepts. There is no `$AGENTIUM_SESSION` default.
- Only **live** sessions can be interrupted. A soft-deleted session has no
  running backend, so `interrupt` refuses and points you at `resume`.
- Fire-and-forget: it reports `interrupt sent to <agentium:ref>`. The session
  drops back to idle once the host publishes its next state event after the turn
  aborts (watch it with `log --follow`).

## `approve` / `deny` — answer a pending permission request

`approve <session>` / `deny <session>` answer a **live** session's pending
permission request — the CLI companion to the allow/deny buttons in Dave. By
default they answer the **newest** pending request; `show` lists every pending
one with an 8-digit id, and `--request <id-prefix>` picks another.

```bash
nd agentium show maple-river-canyon            # "pending permissions" lists ids
nd agentium approve maple-river-canyon
nd agentium deny maple-river-canyon --request 3f2a9c1e --message "use rg instead"
nd agentium deny maple-river-canyon --interrupt   # deny AND stop the turn
```

Notes:

- `--message <text>` rides with the decision and the agent sees it (a deny
  reason, or a note with an approve). `--interrupt` is deny-only.
- An `AskUserQuestion` request can be denied but **not approved** — approving
  one means sending its answers, which a bare approve can't. Answer it in Dave.
- Nothing pending (or a `--request` prefix that matches none, or several) is an
  error, listing what is pending.
- **No ack.** The host matches the answer against the requests it holds in
  memory. If it restarted since the request was made, the answer is silently
  ignored and the request keeps showing as pending.
- `--json` prints one line: `{session, event_id, perm_id, tool_name, decision,
  interrupt}`.

## `mode` — change a session's permission mode

`mode <session> <mode>` switches a **live** session's permission mode on its
host — the CLI companion to Ctrl+M in Dave. Modes: `default` (aka `manual`) |
`plan` | `accept_edits` | `auto` | `bypass`; aliases like `acceptEdits` are
normalized before publishing, and an unknown mode is refused (the host would
otherwise quietly fall back to `default`).

```bash
nd agentium mode maple-river-canyon plan
```

## `link` / `unlink` — set a session's card after the fact

`link <session> <issue-url>` links a **live** session to the issue it works —
`spawn --issue-url` for a session that was spawned without it (or by an older
`agentium`). `unlink <session>` clears the link. Either way `show` and Dave's
`s` follow the new value.

```bash
nd agentium link agentium:maple-river-canyon headway:dave/<word-id>
nd agentium unlink agentium:maple-river-canyon
```

- Only the session's **host** writes its state, so this publishes a kind-1988
  `set_issue` command the host applies and republishes. `link` then waits up to
  10s for that republish and reports `linked <ref> to <issue>` only once it
  lands. With no answer it **fails**: the host is offline (it applies the
  command when it next syncs) or runs a Dave build from before `link` (which
  ignores it — rebuild the host).
- The URL is checked like `--issue-url`: a bare word-id is refused.
- Linking to the issue it already has publishes nothing and says `(already)`.
- A deleted session is refused (no host republishes it); `resume` it first.
- `--json`: one line `{session, issue_url, event_id, unchanged}`.

## `rename` — title a session

`rename [<session>] <title>` sets a **live** session's title: its sticky
`custom_title`, the same name a rename in Dave gives it, which later messages
don't replace. The session defaults to your own (`$AGENTIUM_SESSION`), so a
lone argument is the title.

```bash
nd agentium rename headway:dave/<word-id>                   # this session
nd agentium rename "$AGENTIUM_SESSION" headway:dave/<word-id>
nd agentium rename agentium:maple-river-canyon "Fix the relay reconnect"
nd agentium rename agentium:maple-river-canyon ""            # clear the title
```

- **Starting work on a card mid-session?** Title the session with the card's
  full ref and link it, so Dave's session list draws the row as the card's live
  chip and `show` names the card:
  `nd agentium rename "$AGENTIUM_SESSION" headway:<board>/<word-id>` then
  `nd agentium link "$AGENTIUM_SESSION" headway:<board>/<word-id>`. A session
  spawned with `--title`/`--issue-url` for the card has both already.
- An **empty** (or all-space) title clears the name, so the session shows the
  title derived from its conversation again.
- Like `link`, it publishes a kind-1988 `set_title` command the host applies and
  republishes, waits up to 10s for that republish, and **fails** when none
  comes: the host is offline (it applies the command when it next syncs) or runs
  a Dave build from before `rename` (which ignores it — rebuild the host).
- Renaming to the title it already has publishes nothing and says `(already)`.
- A deleted session is refused; `resume` it first.
- `--json`: one line `{session, title, event_id, unchanged}`; `title` is null
  when cleared.

## `config` — manage run configs

A run config is what Dave's per-session run bar launches: a named shell command
(`cargo run`, say) registered for one host + working directory, run there with
`sh -c`. It is **not** a session template — `spawn` doesn't take one.

```bash
nd agentium config                      # = config list: every host, grouped host → cwd
nd agentium config list --host macbook  # --host/--cwd narrow (substring)
nd agentium config show 1a2b3c4d        # by id prefix (the 8-char id list prints) or exact name
nd agentium config add --name build --command "cargo build"   # on this session's host+cwd
nd agentium config add --name serve --command "npm start" --host macbook --cwd /home/u/app
nd agentium config edit build --command "cargo build --release"   # same id, new revision
nd agentium config rm build
```

- `add` places the config on `--host`/`--cwd` (exact values here, not
  substrings), each defaulting to the current session's (`$AGENTIUM_SESSION`);
  with neither it errors. `--name`/`--command` are trimmed and must be
  non-empty.
- A selector matching more than one config (a name used on two hosts, say)
  errors with the candidates; narrow with `--host`/`--cwd` or pass more id.
- Dave shows a config only on its own host, in a session whose cwd is exactly
  the config's. `rm` of a config that is running there kills its process.
- `--json`: `list` is a flat array of `{id, name, command, host, cwd,
  updated_at}`, `show` one such object; `add`/`edit`/`rm` print one line
  `{action, event_id, config}`.

## `profile` — backend profiles

A backend profile is a named env overlay on the Claude backend (its own
`CLAUDE_CONFIG_DIR`, models, env vars, secrets), one account-wide kind-31992
event per profile; `spawn --profile <slug>` picks one.

```bash
nd agentium profile list
nd agentium profile show work
nd agentium profile set work --label Work --model opus --default-model opus --env FOO=bar
nd agentium profile set work --unset FOO
nd agentium profile secret set work ANTHROPIC_AUTH_TOKEN --value-file - < token
nd agentium profile secret rm work ANTHROPIC_AUTH_TOKEN
nd agentium profile rm work
```

Nothing they print carries a secret's value. Give a secret with `--value-file
-` and pipe it in, so it never lands on a command line or in shell history; at
a terminal there is no hidden prompt, so the value would echo.

## `spec` — agent specs

An agent spec configures the native loop a `spawn --spec <slug>` session runs:
model, prompt, toolsets, policy, budget. Notedeck ships built-ins (`butler`,
`researcher`); the account's own kind-31993 record of a slug replaces the
built-in of that slug on every host, from the spec's next turn.

```bash
nd agentium spec list
nd agentium spec show butler --json | jq .spec > butler.json   # the shape --file takes
nd agentium spec set butler --model qwen3 --provider local      # override one field of the built-in
nd agentium spec set butler --prompt-file prompt.md
nd agentium spec set scout --file scout.json                    # a new spec, whole
nd agentium spec rm butler                                      # back to the built-in
```

`set` validates before it publishes, so a spec that mixes private boards with
web egress is refused. A running session picks up the edit on its next turn,
unless another session under the same spec is mid-run.

## Command surface

`list`, `watch`, `show`, `log` (incl. `log --follow`), `grep`, `spawn`, `send`,
`resume`, `interrupt`, `approve`/`deny`, `mode`, `link`/`unlink`, `config`,
`profile`, `spec`, `id`. `nd agentium <command> --help` is the reference for each.

`nd spawn [<dir>]` (no `agentium`) is a different command: it opens a Dave
session in the running notedeck's own window, with no prompt or title. Use
`nd agentium spawn` to start a session on any host, with a prompt.
