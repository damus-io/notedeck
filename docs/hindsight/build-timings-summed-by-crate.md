# Build timings summed by crate and test binary

`cargo --timings` writes one HTML page of 800+ units, so which crate's test
binaries cost the build takes a hand-written parser of its embedded UNIT_DATA.

- headway:notedeck/agent-together-escape — ~5 min: wrote a python reader for the `--timings` HTML to sum the units by crate and split lib, unit-test and integration-test binaries, three times over (headway edit loop, a line-tables-only target, the whole workspace)
