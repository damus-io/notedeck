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
- `session`: `"new"` starts a session per event.
- `prompt`: the session's first message. `{content}` is the event's text and
  `{<key>}` its meta values of that key.

An event fires a trigger once: the spawn is recorded under
`trigger:<spec>:<source>:<event key>`, and a key already spawned never
spawns again, across restarts.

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
