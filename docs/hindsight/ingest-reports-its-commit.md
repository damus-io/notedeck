# nostrdb ingest reports the committed NoteKey or why it refused

Ingest returns once a note is queued: a writer sees the commit only via an id sub,
and a refusal only as silence past a deadline it has to pick.

- headway:dave/use-snack-body — Dave's ledger subscribes per published note, polls each sub per frame, looks a note up by id at a 1s deadline and calls silence a rejection, plus a timed-wake thread so that deadline fires when nothing else wakes the host
