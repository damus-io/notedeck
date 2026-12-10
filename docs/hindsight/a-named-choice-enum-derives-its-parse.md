# A named-choice enum derives its names, parse and error

A menu dimension (`ALL`, `name`, `label`, `Display`, a `FromStr` with
aliases and its `Unknown…` error) is written out by hand, ~70 lines per enum.

- headway:dave/express-curve-mom — Dave's `GroupBy` (crates/notedeck_dave/src/grouping.rs) copies headway's `query::GroupBy` scaffolding line for line, `UnknownGroupBy` included, since the two crates can't share the enum and nothing generic holds the pattern
