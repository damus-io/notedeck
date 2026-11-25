//! Headway's event sources: what a board can tell a spec's trigger about.
//!
//! One so far, [`CARD_DUE_SOURCE`]: a card on a board the account owns whose
//! due date has arrived. The butler uses it for its weekly idea review: it
//! labels each idea card `butler` and sets the card's due date to the next
//! review, and when that date arrives its trigger (bound to this source,
//! matching the `butler` label) runs it on the card again.
//!
//! ```text
//!  worker (every POLL, and at once on start)
//!    Roster::read(own account) ─▶ boards::list_boards ─▶ due_events(today)
//!                                                           │ one Event per due card
//!                                                           ▼
//!                                                  ctx.sink.emit ─▶ host's EventBus ─▶ Dave
//! ```
//!
//! **Re-emitted every poll, on purpose.** The source keeps no memory of what
//! it emitted. Dave names a firing by the event's source and
//! [`key`](Event::key) and keeps its once-only ledger in the account's
//! command log, so a repeat is found done there; and a host that restarted
//! before spawning re-learns a pending firing only because the card is still
//! due on the next poll. The key is the card and its due date, so moving the
//! date is a new firing.
//!
//! **Only boards the account owns.** The ledger is per account, so a board
//! shared between two accounts would fire once on each account's hosts. Its
//! owner's hosts are the ones that fire it.

use std::thread;
use std::time::Duration;

use headway::boards::{self, Identity, Roster};
use headway::event::{BoardView, Date};
use nostrdb::Ndb;
use nostrdb_net::Pubkey;
use notedeck::events::{Cause, Event, EventSource, EventSourceSpec, MetaField, SourceCtx};

/// The source a card coming due is emitted on. Its events carry the card's
/// title as content and [`ref`](REF_META), `card`, `due`, `board` and
/// `label` as meta.
pub const CARD_DUE_SOURCE: &str = "headway/card_due";

/// The meta key Dave titles and links a triggered session by: the card's
/// `headway:<board>/<word-id>` ref.
const REF_META: &str = "ref";

/// How often the worker re-reads the boards. A due date is a day, so minutes
/// late is on time.
const POLL: Duration = Duration::from_secs(300);

/// Every source Headway registers with the host
/// ([`App::event_sources`](notedeck::App::event_sources)).
pub fn event_sources() -> Vec<EventSource> {
    vec![card_due_source()]
}

/// The [`CARD_DUE_SOURCE`] source: a worker per account run that emits
/// [`due_events`] for the account's own boards every [`POLL`].
pub fn card_due_source() -> EventSource {
    EventSource::new(card_due_spec(), start_card_due)
}

/// What [`CARD_DUE_SOURCE`] is, for `nd events sources` and for Dave, which
/// claims its events before acting on them since every host syncing the
/// account's boards sees the same card come due.
fn card_due_spec() -> EventSourceSpec {
    let field = |name: &str, description: &str| MetaField {
        name: name.to_owned(),
        description: description.to_owned(),
    };
    EventSourceSpec {
        name: CARD_DUE_SOURCE.to_owned(),
        description: "A card on one of the account's own boards whose due date is today or \
                      earlier, outside a terminal column and not archived. Re-emitted every \
                      five minutes while it stays due; keyed by card and due date."
            .to_owned(),
        meta: vec![
            field(REF_META, "the card's headway:<board>/<word-id> ref"),
            field("card", "the card's headway:<board>/<word-id> ref"),
            field("due", "the due date, YYYY-MM-DD"),
            field("board", "the board's slug"),
            field("label", "each of the card's labels"),
        ],
        shared: true,
        cause: Cause::Owner,
    }
}

/// Start one run: a thread that polls until the host stops it.
fn start_card_due(ctx: SourceCtx) {
    let spawned = thread::Builder::new()
        .name("headway-card-due".to_owned())
        .spawn(move || run_card_due(ctx));
    if let Err(err) = spawned {
        tracing::warn!("{CARD_DUE_SOURCE}: failed to start its worker: {err}");
    }
}

/// The worker: emit what is due now, then every [`POLL`], until the run is
/// stopped or the bus is gone.
fn run_card_due(ctx: SourceCtx) {
    loop {
        for event in scan(&ctx.ndb, &ctx.account, Date::today_local()) {
            if ctx.stop.is_stopped() || ctx.sink.emit(event).is_err() {
                return;
            }
        }
        if !ctx.stop.wait(POLL) {
            return;
        }
    }
}

/// The due events of `account`'s own boards on `today`. Never the boards
/// shared with it (see the [module docs](self)).
#[profiling::function]
pub(crate) fn scan(ndb: &Ndb, account: &Pubkey, today: Date) -> Vec<Event> {
    let roster = Roster::read(ndb, Identity::own(*account));
    due_events(&boards::list_boards(ndb, &roster), today)
}

/// One event per card on `boards` whose due date is `today` or earlier.
/// Archived cards aren't in a column, and a card in a terminal column (an
/// idea killed or finished) is left alone.
pub(crate) fn due_events(boards: &[BoardView], today: Date) -> Vec<Event> {
    let mut events = Vec::new();
    for board in boards {
        for column in &board.columns {
            if board.column_is_terminal(&column.id) {
                continue;
            }
            for card in &column.cards {
                let Some(due) = card.due.filter(|due| *due <= today) else {
                    continue;
                };
                let card_ref = headway::wordid::card_ref(&board.id, card.id.bytes());
                events.push(Event {
                    source: CARD_DUE_SOURCE.to_owned(),
                    key: format!("{}:{due}", card.id.hex()),
                    content: card.title.clone(),
                    meta: [
                        (REF_META.to_owned(), vec![card_ref.clone()]),
                        ("card".to_owned(), vec![card_ref]),
                        ("due".to_owned(), vec![due.to_string()]),
                        ("board".to_owned(), vec![board.id.clone()]),
                        ("label".to_owned(), card.labels.clone()),
                    ]
                    .into(),
                });
            }
        }
    }
    events
}

#[cfg(test)]
mod tests;
