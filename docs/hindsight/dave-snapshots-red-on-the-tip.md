# notedeck_dave's ui::tests snapshots are red on the tip

28 of 31 `ui::tests::snapshot_*` pngs (composer, chat times, session tabs,
scene view) fail under `--debug` before any change: each card reruns on a stash.

- headway:dave/express-curve-mom — ~6 min: a stash and a rerun of `ui::tests::snapshot_` on 9218a2c511f4 to show the same 28 failed there; every session_list png matched
- headway:dave/dash-cabin-damage — ~3 min: the same composer / chat / inspector pngs failed under `--debug` beside the 3 session-list pngs the card restyled; told apart by their diff pngs (one ~10px icon at the top of each), not a rerun on the tip
- headway:dave/dizzy-whisper-dust — ~10 min: a second, non-`--debug` `snapshot-test -p=notedeck_dave` run to tell the 30 red composer / chat / inspector pngs from the one Display-menu png the Status chip restyled
