# notedeck_headway's lib tests are red on the tip

`headway_tools_are_the_notedeck_toolset` fails in `Catalog::build` before any
change, so each card has to show the red test isn't theirs.

- headway:headway/friend-raven-pond — traced UnknownApp into agentium-core's catalog to show the failure was outside the diff, instead of a green -p notedeck_headway run
- headway:dave/oval-letter-hotel — read this file and skipped the trace: headway_tools_are_the_notedeck_toolset was the only red one, and the diff doesn't reach the tool catalog
- headway:dave/latin-lady-tobacco — the same one red test in a 303-test run; read this file instead of tracing it
