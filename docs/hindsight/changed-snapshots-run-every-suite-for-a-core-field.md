# snapshot-test --changed runs every suite when notedeck core changes

A field on a `notedeck` struct that two crates read reruns every crate's suite,
so a card waits out a timeout and reruns the two that read it with `-p=`.

- headway:dave/oval-letter-hotel — 10 min: `--changed --debug` timed out building and running every crate's suite for `Outline::group`, which only Dave and headway read; reran as `-p=notedeck_dave` and `-p=notedeck_headway`
