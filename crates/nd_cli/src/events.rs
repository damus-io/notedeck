//! `nd events`: put an event on the running notedeck's bus, where an agent's
//! trigger may bind to it, list the sources a trigger can name, or follow
//! the events passing the bus.
//!
//! These are the socket's own event requests (protocol v3,
//! [`Request::EmitEvent`] and its siblings), not tools: no model can reach
//! them, so no agent can emit the events that start agents.
//!
//! An emit never starts a notedeck: the one nd starts runs no agents, so the
//! event would trigger nothing. With none running it exits 2, which a cron
//! job can tell from a refused event (exit 1).

use crate::output::{Output, print_json};
use crate::start::{Reach, Start};
use crate::{Failure, NOT_RUNNING, answer};
use notedeck_ipc::{EventCause, Reply, Request, SourceInfo, StreamMode};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Read;

/// What `nd events` was asked to do.
#[derive(Debug, PartialEq)]
pub enum Events {
    /// `nd events emit`.
    Emit(Emit),
    /// `nd events sources [--json]`.
    Sources { json: bool },
    /// `nd events tail [--json]`.
    Tail { json: bool },
}

/// `nd events emit`'s event, read off the command line.
#[derive(Debug, PartialEq)]
pub struct Emit {
    /// `--source ext/<name>`.
    pub source: String,
    /// `--key`; absent, notedeck makes a fresh one.
    pub key: Option<String>,
    /// Each `--meta k=v`, a repeated key's values in order.
    pub meta: BTreeMap<String, Vec<String>>,
    /// `--anyone`: someone other than the owner may have caused it.
    pub anyone: bool,
    /// Where the event's text comes from.
    pub content: Content,
    /// `--json`: print what notedeck answered as JSON.
    pub json: bool,
}

/// Where an emitted event's text comes from.
#[derive(Debug, PartialEq)]
pub enum Content {
    /// The words after the flags, joined by spaces.
    Words(String),
    /// `-`: stdin, without its trailing newline.
    Stdin,
}

/// The parts of the command line `nd events` reads, already split by the
/// help table's flags.
pub struct Line<'a> {
    pub positionals: Vec<String>,
    pub flags: &'a [String],
    pub values: &'a [(String, String)],
}

/// Read `nd events <verb> …`.
pub fn parse(line: Line) -> Result<Events, String> {
    let Line {
        positionals,
        flags,
        values,
    } = line;
    let mut positionals = positionals.into_iter();
    let verb = positionals
        .next()
        .ok_or("`events` needs a command: emit, sources or tail (see `nd events --help`)")?;
    let has = |flag: &str| flags.iter().any(|f| f == flag);
    let json = has("--json");
    let emit_only = ["--source", "--key", "--meta", "--anyone"];
    if verb != "emit" {
        if let Some(flag) = flags.iter().find(|f| emit_only.contains(&f.as_str())) {
            return Err(format!("`events {verb}` doesn't take {flag}"));
        }
        if positionals.next().is_some() {
            return Err(format!("`events {verb}` takes no arguments"));
        }
    }
    match verb.as_str() {
        "sources" => Ok(Events::Sources { json }),
        "tail" => Ok(Events::Tail { json }),
        "emit" => {
            let value = |flag: &str| values.iter().find(|(f, _)| f == flag).map(|(_, v)| v);
            let source = value("--source")
                .ok_or("`events emit` needs --source ext/<name>")?
                .clone();
            let mut meta: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (_, pair) in values.iter().filter(|(f, _)| f == "--meta") {
                let (key, value) = pair
                    .split_once('=')
                    .filter(|(key, _)| !key.is_empty())
                    .ok_or_else(|| format!("--meta takes key=value, not '{pair}'"))?;
                meta.entry(key.to_owned())
                    .or_default()
                    .push(value.to_owned());
            }
            let words: Vec<String> = positionals.collect();
            let content = match words.as_slice() {
                [dash] if dash == "-" => Content::Stdin,
                _ => Content::Words(words.join(" ")),
            };
            Ok(Events::Emit(Emit {
                source,
                key: value("--key").cloned(),
                meta,
                anyone: has("--anyone"),
                content,
                json,
            }))
        }
        other => Err(format!(
            "`events` has no command '{other}': emit, sources or tail"
        )),
    }
}

/// Run `events` against `reach`.
pub fn run(events: Events, reach: &Reach) -> Result<(), Failure> {
    match events {
        Events::Emit(emit) => run_emit(emit),
        Events::Sources { json } => sources(reach, json),
        Events::Tail { json } => crate::stream::follow(
            reach,
            Request::TailEvents,
            StreamMode::Append,
            Output {
                json,
                ..Output::default()
            },
        ),
    }
}

/// `nd events emit`: send the event to the running notedeck, never one nd
/// starts, and print the key it went out under.
fn run_emit(emit: Emit) -> Result<(), Failure> {
    let Emit {
        source,
        key,
        meta,
        anyone,
        content,
        json,
    } = emit;
    let content = match content {
        Content::Words(words) => words,
        Content::Stdin => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|e| Failure::new(format!("reading stdin: {e}")))?;
            text.truncate(text.trim_end_matches(['\n', '\r']).len());
            text
        }
    };
    let request = Request::EmitEvent {
        source,
        key,
        content,
        meta,
        cause: match anyone {
            true => EventCause::Anyone,
            false => EventCause::Owner,
        },
    };
    let reply = answer(&Reach::new(Start::Never), request).map_err(|failure| {
        if failure.code != NOT_RUNNING {
            return failure;
        }
        Failure {
            code: NOT_RUNNING,
            message: "notedeck isn't running, so nothing would see the event (an emit never \
                      starts one: the notedeck nd starts runs no agents)"
                .to_owned(),
        }
    })?;
    let Reply::Emitted { emitted } = reply else {
        return Err(Failure::new(
            "notedeck answered an emit with something other than the emitted event",
        ));
    };
    match json {
        true => print_json(&serde_json::to_value(&emitted).expect("serializes")),
        false => println!("{}", emitted.key),
    }
    Ok(())
}

/// `nd events sources`.
fn sources(reach: &Reach, json: bool) -> Result<(), Failure> {
    let Reply::Sources { sources } = answer(reach, Request::ListSources)? else {
        return Err(Failure::new(
            "notedeck answered list_sources without a source list",
        ));
    };
    match json {
        true => print_json(&serde_json::to_value(&sources).expect("serializes")),
        false => print!("{}", listing(&sources)),
    }
    Ok(())
}

/// What `nd events sources` prints: one line per source (name, whether
/// every host sees it, who causes it, what it is), its meta keys under it,
/// and closing lines saying `ext/*` is open and what a trigger on an
/// `anyone` source needs to fire.
fn listing(sources: &[SourceInfo]) -> String {
    let width = sources.iter().map(|s| s.name.len()).max().unwrap_or(0);
    let mut out = String::new();
    for source in sources {
        let reach = match source.shared {
            true => "shared",
            false => "local",
        };
        let cause = match source.cause {
            EventCause::Owner => "owner",
            EventCause::Anyone => "anyone",
        };
        let _ = writeln!(
            out,
            "{:width$}  {reach:6}  {cause:6}  {}",
            source.name, source.description
        );
        for field in &source.meta {
            let _ = writeln!(
                out,
                "{:width$}    {}: {}",
                "", field.name, field.description
            );
        }
    }
    if !sources.is_empty() {
        out.push('\n');
    }
    out.push_str(
        "ext/<name> is open: `nd events emit --source ext/<name>` emits under any such name \
         (local, the owner's unless --anyone).\n",
    );
    out.push_str(
        "A trigger on an anyone source fires only if it names its senders (\"from\") or its \
         spec reads no private data; what it fires is quoted as untrusted and starts in Manual \
         mode.\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use notedeck_ipc::MetaInfo;

    fn parse_words(words: &[&str], values: &[(&str, &str)]) -> Result<Events, String> {
        let flags: Vec<String> = words
            .iter()
            .filter(|w| w.starts_with("--"))
            .map(|w| w.to_string())
            .chain(values.iter().map(|(f, _)| f.to_string()))
            .collect();
        let values: Vec<(String, String)> = values
            .iter()
            .map(|(f, v)| (f.to_string(), v.to_string()))
            .collect();
        parse(Line {
            positionals: words
                .iter()
                .filter(|w| !w.starts_with("--"))
                .map(|w| w.to_string())
                .collect(),
            flags: &flags,
            values: &values,
        })
    }

    /// An emit reads its source, key, repeated meta and words; `-` alone is
    /// stdin.
    #[test]
    fn emit_reads_its_flags_and_content() {
        let events = parse_words(
            &["emit", "--anyone", "backup", "done"],
            &[
                ("--source", "ext/backup"),
                ("--key", "nightly-1"),
                ("--meta", "host=monad"),
                ("--meta", "host=titan"),
                ("--meta", "ok=yes=really"),
            ],
        )
        .unwrap();
        assert_eq!(
            events,
            Events::Emit(Emit {
                source: "ext/backup".to_owned(),
                key: Some("nightly-1".to_owned()),
                meta: BTreeMap::from([
                    (
                        "host".to_owned(),
                        vec!["monad".to_owned(), "titan".to_owned()]
                    ),
                    ("ok".to_owned(), vec!["yes=really".to_owned()]),
                ]),
                anyone: true,
                content: Content::Words("backup done".to_owned()),
                json: false,
            })
        );
        let Ok(Events::Emit(stdin)) = parse_words(&["emit", "-"], &[("--source", "ext/x")]) else {
            panic!("an emit");
        };
        assert_eq!((stdin.content, stdin.key), (Content::Stdin, None));
    }

    #[test]
    fn bad_lines_are_refused() {
        let err = |words: &[&str], values: &[(&str, &str)]| parse_words(words, values).unwrap_err();
        assert!(err(&[], &[]).contains("needs a command"));
        assert!(err(&["emit"], &[]).contains("needs --source"));
        assert!(
            err(&["emit"], &[("--source", "ext/x"), ("--meta", "nokey")]).contains("key=value")
        );
        assert!(err(&["emit"], &[("--source", "ext/x"), ("--meta", "=v")]).contains("key=value"));
        assert!(err(&["tail"], &[("--source", "ext/x")]).contains("doesn't take --source"));
        assert!(err(&["sources", "x"], &[]).contains("no arguments"));
        assert!(err(&["fire"], &[]).contains("no command 'fire'"));
        assert_eq!(
            parse_words(&["tail", "--json"], &[]),
            Ok(Events::Tail { json: true })
        );
    }

    #[test]
    fn the_listing_lines_up_and_says_ext_is_open() {
        let sources = [
            SourceInfo {
                name: "headway/card_due".to_owned(),
                description: "a card's review date arrived".to_owned(),
                meta: vec![MetaInfo {
                    name: "label".to_owned(),
                    description: "the card's labels".to_owned(),
                }],
                shared: true,
                cause: EventCause::Owner,
                external: false,
            },
            SourceInfo {
                name: "ext/chat".to_owned(),
                description: "emitted over the nd socket".to_owned(),
                meta: Vec::new(),
                shared: false,
                cause: EventCause::Anyone,
                external: true,
            },
        ];
        assert_eq!(
            listing(&sources),
            "\
headway/card_due  shared  owner   a card's review date arrived
                    label: the card's labels
ext/chat          local   anyone  emitted over the nd socket

ext/<name> is open: `nd events emit --source ext/<name>` emits under any such name (local, the owner's unless --anyone).
A trigger on an anyone source fires only if it names its senders (\"from\") or its spec reads no private data; what it fires is quoted as untrusted and starts in Manual mode.
"
        );
        assert!(listing(&[]).starts_with("ext/<name> is open"));
    }
}
