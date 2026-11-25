# Triggers: starting an agent from an event

A spec runs on its own when an **event** it binds to arrives. Dave knows no
kind of event: an app or a script emits one under a **source** name, and a
spec's `triggers` list says which sources (and which of their events) start
a session under it.

```text
headway/card_due  (headway, every 300 s) ─┐
ext/<name>        (nd events emit)       ─┼─▶ host EventBus ─▶ Dave: match the
                                          │                     account's specs'
                                          │                     triggers, spawn
nd events tail  ◀── every event that passes
```

The trigger types live in `crates/agentium-core/src/agent_spec/trigger.rs`,
the bus in `crates/notedeck/src/events.rs`, and the dispatcher in
`crates/notedeck_dave/src/spec_triggers.rs`.

## A trigger

```json
"triggers": [{
  "source": "ext/backup",
  "match": {"status": ["failed"]},
  "session": "new",
  "prompt": "The nightly backup on {host} failed:\n\n{content}\n\nFind out why and say what to fix."
}]
```

- `source`: the event source, `<app>/<name>`. `nd events sources` lists the
  ones the running notedeck knows.
- `match`: each key's values must all be among the event's meta values of
  that key. Left out, every event of the source matches.
- `from`: the senders whose events fire it (see *Events anyone can cause*).
  Each of the event's `from` meta values must be one of these. Never empty
  and never `"*"`. Leave it out to take every sender.
- `session`: `"new"` starts a session per event; `{"per": "<meta key>"}`
  holds a conversation per value of that key (see below).
- `prompt`: the session's first message. `{content}` is the event's text and
  `{<key>}` its meta values of that key.

An event fires a trigger once: the spawn is recorded under
`trigger:<spec>:<source>:<event key>`, and a key already spawned never
spawns again, across restarts.

## Conversations: `session: {per: <meta key>}`

A `per` trigger is a chat thread with the agent. Events with the same value
for the meta key go to one ongoing session instead of spawning one each:

```json
"triggers": [{
  "source": "ext/chat",
  "session": {"per": "thread"},
  "prompt": "{from} says:\n\n{content}"
}]
```

```text
event (thread=alice) ─▶ no session holds chatter:ext/chat:alice ─▶ spawn it, carrying the conversation
event (thread=alice) ─▶ agentium:… holds it                    ─▶ send the prompt into it as a user message
event (thread=bob)   ─▶ no session holds chatter:ext/chat:bob   ─▶ spawn a second session
```

- **The conversation** is `<spec>:<source>:<value>`. The spawned session
  records it on its kind-31988 state (the `conversation` tag), so every
  host, and a restarted one, finds the session for the next event.
- **Later events** are sent the way `nd agentium send` sends: a `user`
  message, queued if the agent is mid-turn. For a shared source (every host
  sees the event) only the session's own host sends it; a host-local event
  (an `nd events emit`) is sent from the host that got it, wherever the
  session runs.
- **Once per event.** The first event rides the spawn (keyed
  `trigger:<spec>:<source>:<event key>`, like a `new` firing); each later one
  is stamped on its message with that key (the `trigger_key` tag), and a key
  already in the session's messages isn't sent again, across restarts.
- **One session per conversation.** Events that arrive while the session is
  still being spawned wait for it and are sent in the order they came.
- **Deleted.** Delete the session and the conversation's next event starts a
  new one.
- An event without the meta key names no conversation, so the trigger
  doesn't fire on it.

## Events anyone can cause

`nd events sources` says who can cause each source's events: `owner` (a card
the account filed coming due, a cron of its own) or `anyone` (a DM, a
mention, an `ext/` source emitted `--anyone`). A trigger on an `anyone`
source lets a stranger put words in front of the agent, so for those events:

- **A door.** The trigger fires only if it names its senders
  (`"from": ["<sender>", …]`) or its spec reads no private data: no
  `notedeck` and no `coding` toolset, so no boards and no shell either. A
  refused trigger never fires. Each refusal is a warning in notedeck's log,
  naming the spec and source.
- **The event is data.** Every value the event fills into the prompt is
  fenced, `<event-data source="nostr/dm">…</event-data>`, under a notice
  that fenced text is quoted from the event and isn't the user's instruction.
  The fence is a label, not a boundary: the door and the spec's policy are
  what keep the user's data out of reach.
- **Manual mode.** The session it spawns starts in Manual, so every gated
  tool asks you, whatever the host's default. No event can answer a
  permission request.

```json
"triggers": [{
  "source": "nostr/dm",
  "from": ["<alice's hex pubkey>"],
  "session": {"per": "from"},
  "prompt": "A DM from {from}:\n\n{content}"
}]
```

A source the running notedeck doesn't know counts as `anyone`. An `ext/`
source is forgotten on restart until its next emit, and until then its
events are treated as anyone's.

## External events: any script is a trigger

`nd events emit` puts an event on the running notedeck's bus under an
`ext/<name>` source. Only `ext/` names can be emitted from outside, so a
script can't pass for an app's source, and no app can register one. The
request is the socket's own (protocol v3), not a tool, so no model can emit
the events that start agents.

A spec bound to `ext/backup`, set with `nd agentium spec set backup-watch
--file backup-watch.json`:

```json
{
  "slug": "backup-watch",
  "model": {"provider": "anthropic", "model": "claude-sonnet-5-5"},
  "prompt": "You look into failed backups and file a headway card saying what broke.",
  "toolsets": [{"kind": "notedeck", "apps": ["headway"]}],
  "budget": {"max_steps": 20, "max_cost_cents": 50, "timeout_secs": 600},
  "triggers": [{
    "source": "ext/backup",
    "match": {"status": ["failed"]},
    "session": "new",
    "prompt": "The nightly backup on {host} failed:\n\n{content}"
  }]
}
```

And the cron line that emits to it, the backup's log as the event's text:

```cron
30 3 * * * backup.sh > /tmp/backup.log 2>&1 || nd events emit --source ext/backup --meta host=$(hostname) --meta status=failed - < /tmp/backup.log
```

- **Keys.** Left out, every emit gets a fresh key, so each is its own
  occurrence. Give `--key` when a repeat should fire once: a git hook re-run
  on the same commit, `--key $(git rev-parse HEAD)`.
- **Who caused it.** The socket is the user's own, so an emit is the
  owner's. A script forwarding other people's messages passes `--anyone`,
  which marks its source as caused by anyone from then on (it never goes back
  to the owner's).
- **Host-local.** An external event is seen only by the notedeck it was sent
  to, so it spawns there at once, with no claim among hosts.
- **Notedeck must be running.** An emit never starts one (the headless one nd
  starts runs no agents) and exits 2 when none is running, which a script can
  tell from a refused event (exit 1).

`nd events tail` follows every event passing the bus as it arrives, the
apps' and the external ones, so you can see what would trigger before
writing the spec.
