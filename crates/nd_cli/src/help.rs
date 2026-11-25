//! `nd`'s help table, laid out by [`cli_term::help`] so its pages read like
//! `headway --help` and `agentium --help`.
//!
//! [`CLI`] is also the list of command names: parsing looks a name up here
//! before dispatching, and holds the run to the flags the command's page
//! lists, so a command or flag can't ship undocumented.

use cli_term::help::{Cli, CommandHelp, GlobalOption};

const TOOLS: &str = "TOOLS";
const SERVE: &str = "SERVE";
const AGENTS: &str = "AGENTS";
const EVENTS: &str = "EVENTS";

/// The whole help surface.
pub const CLI: Cli = Cli {
    bin: "nd",
    about: "list and call the running notedeck's tools over its local socket",
    groups: &[TOOLS, AGENTS, EVENTS, SERVE],
    commands: COMMANDS,
    global_hint: "--version",
};

/// The options every run takes.
pub const GLOBALS: &[GlobalOption] = &[
    GlobalOption {
        flag: "--version",
        summary: "Print nd's version, and the running notedeck's",
        details: "Print nd's own version and, when a notedeck is listening, the version it answers with",
    },
    GlobalOption {
        flag: "--no-start",
        summary: "Exit 2 rather than start a notedeck when none is running",
        details: "When nothing listens on the socket, exit 2 instead of starting a data-only `notedeck --headless --serve`. Goes before an app command (`nd --no-start headway show`). $ND_NO_START=1 does the same",
    },
];

/// What `nd --help` prints after the overview when no notedeck answered: the
/// commands that come from the running notedeck's tools, which a page printed
/// without one can't list.
pub const APPS_HINT: &str = "\
App commands: `nd <app> <command>` runs a tool that declares one, e.g.
`nd headway show <card>`; `nd <app> --help` lists an app's, from the running
notedeck.
";

/// The line after [`APPS_HINT`] saying why the app commands aren't listed,
/// and how to see them.
pub const NOT_RUNNING_NOTE: &str =
    "(no notedeck running: start one, or run `nd <app> --help` to start a data-only one)\n";

/// [`NOT_RUNNING_NOTE`] under `--no-start` / `$ND_NO_START`, when
/// `nd <app> --help` won't start one either.
pub const NOT_RUNNING_NO_START_NOTE: &str =
    "(no notedeck running, and --no-start / $ND_NO_START keeps nd from starting one)\n";

/// What `nd --help` prints after the overview when its APPS section lists
/// the running notedeck's commands.
pub const APPS_PER_COMMAND: &str = "App commands: `nd <app> <cmd> --help`.\n";

/// What `nd help options` prints after the flags: the exit codes and the
/// socket, which hold for every command.
pub const OPTIONS_FOOTER: &str = "\
EXIT CODES:
    0   the call worked (or there was nothing to call)
    1   the tool answered with an error, or the command line was wrong
    2   notedeck isn't running, and nd couldn't start one (or --no-start)

SOCKET:
    $NOTEDECK_SOCKET, else notedeck's per-user socket (the last notedeck to
    start owns it). nd fetches the tool list from it on every run, so it always
    matches the running app.

STARTING NOTEDECK:
    With nothing on the socket, nd starts `notedeck --headless --serve`
    ($NOTEDECK_BIN, else notedeck on PATH) in the background and waits up to
    15s for its tools. That notedeck runs the data apps only and never runs an
    agent; it exits after 10 minutes without a request, or as soon as another
    notedeck takes the socket, and it never takes the socket from one that is
    running. Its output goes beside the socket, in notedeck.log.
";

const COMMANDS: &[CommandHelp] = &[
    CommandHelp {
        name: "tools",
        group: TOOLS,
        summary: "List the running notedeck's tools, or show one",
        usage: &["tools [--json] [<pattern>]", "tools [--json] <name>"],
        details: "\
With no argument, every tool, grouped by category: its name, whether it's a
data tool or drives the window (ui), whether it's read-only (ro), and its
title. A <pattern> keeps the tools whose name, title or description matches
it (a smart-case regex). A <name> that is exactly a tool's prints that tool's
whole description and its arguments.",
        options: &[("--json", "The tool list (or the one tool) as JSON")],
        examples: &["nd tools", "nd tools headway", "nd tools open"],
    },
    CommandHelp {
        name: "call",
        group: TOOLS,
        summary: "Call one of the running notedeck's tools",
        usage: &[
            "call <name> [<value>] [<key>=<value>...] [--json <object> | --json-file <path|->]",
        ],
        details: "\
Each <key>=<value> is read as the type the tool's schema gives <key>: text for
a string, a number, true/false, or JSON for an object or array. A key the tool
doesn't take, or a required one left out, fails before anything is sent, with
the tool's arguments listed. --json (or --json-file) gives the arguments as
one object instead; pairs passed beside it override its keys. A tool whose
only required argument is a string takes it bare, without its <key>=.

A tool's data prints as JSON (indented on a terminal) and exits 0. A tool
that acts on the window prints nothing and exits 0. A tool error goes to
stderr and exits 1.",
        options: &[
            ("--json <object>", "The arguments as one JSON object"),
            (
                "--json-file <path|->",
                "Read that JSON object from a file, or stdin for -",
            ),
        ],
        examples: &[
            "nd call headway_open_review_queue",
            "nd call open headway:notedeck/balcony-warm-action",
            "nd call open reference=headway:notedeck/balcony-warm-action",
            "nd call open --json '{\"reference\":\"agentium:evolve-rule-carry\"}'",
        ],
    },
    CommandHelp {
        name: "spawn",
        group: AGENTS,
        summary: "Open a Dave session in a directory and focus it",
        usage: &["spawn [--json] [<dir>]"],
        details: "\
Opens a new Dave agent session working in <dir> (the current directory when
left out) in the running notedeck, starting Dave if it isn't open, and prints
its id. The directory is resolved and checked here first, so a typo fails
before anything is sent. This calls Dave's dave_spawn_session tool; `agentium
spawn` is the one that reaches another host over the relay.",
        options: &[("--json", "Print the bare session id")],
        examples: &["nd spawn", "nd spawn ~/dev/notedeck", "nd spawn --json ."],
    },
    CommandHelp {
        name: "events",
        group: EVENTS,
        summary: "Emit an event an agent's trigger can bind to, list sources, or tail the bus",
        usage: &[
            "events emit --source ext/<name> [--key <key>] [--meta <k=v>]... [--anyone] [--json] [<content>... | -]",
            "events sources [--json]",
            "events tail [--json]",
        ],
        details: "\
emit puts one event on the running notedeck's event bus, where a spec's
trigger with that source starts an agent session (see notedeck_dave's
docs/triggers.md). Anything that can run nd is a trigger: a cron job, a git
hook, a script watching a chat. The source must be ext/<name>: an app's own
sources can't be emitted from outside. The words after the flags are the
event's text (`-` reads it from stdin), which a trigger's prompt reads as
{content}; each --meta k=v is matched by the trigger and read as {k}. It
prints the key the event went out under.

An event whose key already fired a trigger never fires it again, so give
--key when a repeat should be one occurrence (a hook re-run on one commit:
--key $sha); left out, every emit is a new one. An emit is the owner's: pass
--anyone when someone else may have written it (a forwarded message), which
marks the source so from then on. An emit never starts a notedeck, since the
one nd starts runs no agents: with none running it exits 2.

sources lists the sources a trigger can name: the apps' own, and the ext/
ones emitted under so far. tail follows the events passing the bus as they
arrive, so you can see what would trigger.",
        options: &[
            (
                "--source <ext/name>",
                "The event's source, ext/<name> (emit)",
            ),
            (
                "--key <key>",
                "Name the occurrence; left out, each emit is a new one (emit)",
            ),
            (
                "--meta <k=v>",
                "A meta value; repeat for more, or for a list under one key (emit)",
            ),
            (
                "--anyone",
                "Someone other than you may have caused it (emit)",
            ),
            (
                "--json",
                "Print JSON: the emitted event, the sources, or one event per line",
            ),
        ],
        examples: &[
            "nd events emit --source ext/backup --meta host=monad backup finished",
            "git log -1 --format=%B | nd events emit --source ext/commit --key \"$(git rev-parse HEAD)\" -",
            "nd events sources",
            "nd events tail",
        ],
    },
    CommandHelp {
        name: "mcp",
        group: SERVE,
        summary: "Serve the running notedeck's tools to an MCP client on stdio",
        usage: &["mcp [--ui] [--read-only]"],
        details: "\
Speaks MCP (newline-delimited JSON-RPC) on stdin and stdout until stdin
closes. tools/list is the socket's tool list and tools/call calls the tool,
each over a fresh connection, so the server can start before notedeck does.
A tool's data comes back as JSON text (and structuredContent for an object),
a window action as a short \"done\", and a tool error as an isError result.

Only data tools are exposed unless --ui is passed, so an agent can't drive
the window by default; a hidden tool can't be called by name either.",
        options: &[
            ("--ui", "Also expose the tools that act on the window"),
            ("--read-only", "Expose only the tools that change nothing"),
        ],
        examples: &[
            "claude mcp add notedeck -- nd mcp",
            "claude mcp add notedeck-ui -- nd mcp --ui",
            "nd mcp --read-only",
        ],
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_holds_its_invariants() {
        CLI.check().unwrap();
    }

    #[test]
    fn every_command_is_on_the_overview() {
        let overview = CLI.overview(GLOBALS);
        for cmd in COMMANDS {
            assert!(overview.contains(cmd.name), "{}", cmd.name);
        }
        assert!(overview.contains("--version"));
    }
}
