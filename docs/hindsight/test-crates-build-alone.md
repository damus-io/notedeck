# every crate's tests build under its own -p

Nothing checks a crate's tests build without a sibling unifying a feature in,
so a CI step that runs that crate alone breaks, and the next session pays.

- headway:notedeck/because-busy-interest — ~2 min: `cargo check -p notedeck_messages --tests` failed on `notedeck::test_harness` in notedeck_testing (headway:notedeck/energy-menu-taxi); gated with `--features notedeck/snapshot-testing` instead
