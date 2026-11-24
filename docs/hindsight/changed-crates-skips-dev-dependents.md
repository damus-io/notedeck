# scripts/changed-crates follows only what a crate's code depends on

`snapshot-test --changed` runs suites that reach a diff only by dev-dependency,
so a cashflow diff reruns headway's snapshots and their `--debug`-only failure.

- headway:cashflow/help-lesson-season — 6 min: `snapshot-test --changed --debug` ran the six crates downstream of `cashflow`, notedeck_headway's suites among them, though nothing in the diff reaches a headway render; `-p=notedeck_cashflow` was the run that mattered
- headway:headway/will-print-climb — dave's suites ran for a chrome keymap line, reached only through dave's dev-dep on notedeck_chrome
- headway:ux-feedback/elite-zero-woman — ~2.5 min: `--changed --debug` ran notedeck_headway's suites for a Dave-only diff, and their snapshot_switcher_same_slug_boards was red (also without `--debug`), so it took a second run alone to show it isn't this change's
