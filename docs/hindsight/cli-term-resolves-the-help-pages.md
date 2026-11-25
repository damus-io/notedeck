# cli_term resolves which help page a command line asks for

headway, agentium and nd each fold `help [cmd]` and `help options` in their own
`Cli::parse`, so every help-surface change is the same edit made three times.

- headway:notedeck/salmon-define-salt — `help options` had to be wired into both parsers, with the same test copied into each
- headway:notedeck/balcony-warm-action — nd's parser re-derived `help`/`help options`/`<cmd> --help` and which flags take a value, a third copy
- headway:cashflow/love-round-vendor — cashflow_cli's args.rs is a fourth copy of nd's parse loop (`help`/`help options`/`<cmd> --help`, globals before and after the command) with its tests copied too
- headway:cashflow/afford-nuclear-grass — ~5 min: a fifth copy, plus nd's `takes_value` and a `Flags` store (last value, repeated values, refuse-per-subcommand) on top, since cli_term checks flag names but never reads a value
- headway:dave/gas-child-solar — ~5 min: `profile set`'s six flags became six arms in agentium's one-bag loop plus a `ProfileEdit` threaded to the parser, and `--model` had to feed both spawn's last-value and profile's repeated list; a shared `Flags` store would have read both
- headway:notedeck/chapter-tank-near — ~10 min: `CommandHelp` was all `&'static`, so a page built from the fetched tool list needed a lifetime on it (six signatures across four CLIs), and `nd <ns> <verb>` reads `help`/`-h`/`--help` a sixth time in `nd_cli/src/commands.rs::resolve`
- headway:dave/snow-sand-age — ~5 min: `nd events emit|sources|tail` is one help entry with one flag list, so `nd_cli/src/events.rs::parse` refuses emit-only flags on the other verbs by hand and re-reads `--meta`'s repeated values out of `values`; cli_term has no sub-verb with flags of its own
