# notedeck_dave's ui::tests snapshots are red on the tip

28 of 31 `ui::tests::snapshot_*` pngs (composer, chat times, session tabs,
scene view) fail under `--debug` before any change: each card reruns on a stash.

- headway:dave/express-curve-mom — ~6 min: a stash and a rerun of `ui::tests::snapshot_` on 9218a2c511f4 to show the same 28 failed there; every session_list png matched
