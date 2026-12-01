//! Which cards [`due_events`] emits and what each event says, that the
//! butler's own trigger binds to exactly its labelled card's event, and the
//! source end to end: started on a host's [`EventBus`] for a live account,
//! it emits its own board's due card and not a shared board's.

use std::time::{Duration, Instant};

use agentium_core::agent_spec::builtin;
use headway::event::{BoardView, CardView, ColumnView, Priority};
use nostrdb_net::{FullKeypair, NoteId};
use notedeck::{EventBus, Waker};
use serde_json::json;

use super::*;
use crate::tools::tests::live::bare;

fn date(s: &str) -> Date {
    Date::parse(s).unwrap()
}

/// A card `n` with `labels` and an optional due date.
fn card(n: u8, labels: &[&str], due: Option<&str>) -> CardView {
    CardView {
        id: NoteId::new([n; 32]),
        author: [0; 32],
        title: format!("idea {n}"),
        description: String::new(),
        description_attachments: Vec::new(),
        labels: labels.iter().map(|l| l.to_string()).collect(),
        priority: Priority::None,
        due: due.map(date),
        estimate: None,
        rank: String::new(),
        seq: None,
        placed_at: 0,
        created_at: 0,
        updated_at: 0,
        comments: Vec::new(),
        reviews: Vec::new(),
        activity: Vec::new(),
        parent: None,
        subissues: Vec::new(),
        blocked_by: Vec::new(),
        blocks: Vec::new(),
        related: Vec::new(),
    }
}

/// A board `ideas` with a Todo column and a terminal Done column.
fn board(todo: Vec<CardView>, done: Vec<CardView>) -> BoardView {
    let column = |id: &str, terminal, cards| ColumnView {
        id: id.to_string(),
        name: id.to_string(),
        terminal,
        cards,
    };
    BoardView {
        id: "ideas".to_string(),
        author: [0; 32],
        title: "Ideas".to_string(),
        description: String::new(),
        created_at: 0,
        columns: vec![column("todo", false, todo), column("done", true, done)],
        archived: Vec::new(),
        deleted: false,
        emoji: None,
    }
}

/// A card whose date arrived (today or before), outside a terminal column,
/// is one event, labelled or not; a future date, no date, or a terminal
/// column is none. The event is keyed by card and date and says what a
/// trigger matches and a prompt fills.
#[test]
fn only_a_card_whose_date_arrived_outside_a_terminal_column_is_emitted() {
    let today = date("2026-11-18");
    let boards = [board(
        vec![
            card(1, &["butler", "idea"], Some("2026-11-11")),
            card(2, &["butler"], Some("2026-11-25")),
            card(3, &["butler"], None),
            card(4, &[], Some("2026-11-18")),
        ],
        vec![card(5, &["butler"], Some("2026-11-01"))],
    )];

    let events = due_events(&boards, today);
    let keys: Vec<&str> = events.iter().map(|e| e.key.as_str()).collect();
    assert_eq!(
        keys,
        [
            format!("{}:2026-11-11", NoteId::new([1; 32]).hex()),
            format!("{}:2026-11-18", NoteId::new([4; 32]).hex()),
        ]
    );

    let first = &events[0];
    let card_ref = headway::wordid::card_ref("ideas", &[1; 32]);
    assert_eq!(first.source, CARD_DUE_SOURCE);
    assert_eq!(first.content, "idea 1");
    assert_eq!(first.meta["ref"], [card_ref.as_str()]);
    assert_eq!(first.meta["card"], [card_ref.as_str()]);
    assert_eq!(first.meta["due"], ["2026-11-11"]);
    assert_eq!(first.meta["board"], ["ideas"]);
    assert_eq!(first.meta["label"], ["butler", "idea"]);
    assert!(events[1].meta["label"].is_empty(), "an unlabelled card too");
}

/// The source doesn't know the bindings: the butler's own trigger picks its
/// labelled card out of every due one, and its prompt names the card and
/// its date.
#[test]
fn the_butlers_trigger_binds_to_its_labelled_cards_event_only() {
    let boards = [board(
        vec![
            card(1, &["butler"], Some("2026-11-11")),
            card(2, &["idea"], Some("2026-11-11")),
        ],
        Vec::new(),
    )];
    let butler = builtin::find("butler").unwrap();
    let trigger = butler
        .triggers
        .iter()
        .find(|t| t.source == CARD_DUE_SOURCE)
        .expect("the butler binds to this source");

    let events = due_events(&boards, date("2026-11-18"));
    let matched: Vec<&Event> = events.iter().filter(|e| trigger.matches(e)).collect();
    assert_eq!(matched.len(), 1);
    let card_ref = headway::wordid::card_ref("ideas", &[1; 32]);
    assert_eq!(matched[0].meta["card"], [card_ref.as_str()]);
    let prompt = trigger.prompt_for(matched[0]);
    assert!(prompt.contains(&card_ref), "{prompt}");
    assert!(prompt.contains("2026-11-11"), "{prompt}");
}

/// Every event on `bus` from the source's first scan: waits for the first,
/// then gives the rest of the burst a moment to land.
fn first_scan(bus: &mut EventBus) -> Vec<Event> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut events: Vec<Event> = Vec::new();
    while events.is_empty() {
        assert!(Instant::now() < deadline, "the source never emitted");
        std::thread::sleep(Duration::from_millis(20));
        events.extend(bus.drain());
    }
    std::thread::sleep(Duration::from_millis(200));
    events.extend(bus.drain());
    events
}

/// End to end on a live account: registered on the host's bus and run for
/// the account, the source emits the due card of the account's own board
/// once per scan, and nothing for its future or finished cards or for a due
/// card on a board shared with it. The butler's trigger fires on that one
/// event.
#[test]
fn the_source_emits_its_own_boards_due_card_and_not_a_shared_boards() {
    let mut live = bare();
    live.seed("ideas");
    let due = live.add(json!({
        "board": "ideas",
        "title": "a due idea",
        "labels": ["butler", "idea"],
        "due": "2020-01-01",
    }));
    live.add(json!({
        "board": "ideas",
        "title": "a future idea",
        "labels": ["butler"],
        "due": "2999-01-01",
    }));
    live.add(json!({
        "board": "ideas",
        "title": "a finished idea",
        "labels": ["butler"],
        "due": "2020-01-01",
        "column": "done",
    }));
    let owner = FullKeypair::generate();
    live.shared_with_me(&owner, "theirs");
    let deadline = Instant::now() + Duration::from_secs(10);
    while live
        .call("headway_show_board", json!({ "board": "theirs" }))
        .is_err()
    {
        assert!(Instant::now() < deadline, "the shared board never arrived");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The shared card reads back, so leaving it out is the source's choice.
    live.add(json!({
        "board": "theirs",
        "title": "their due idea",
        "labels": ["butler"],
        "due": "2020-01-01",
    }));

    let ndb = live.notedeck.app_context().ndb.clone();
    let mut bus = EventBus::new(Waker::noop());
    bus.register(card_due_source()).unwrap();
    assert!(bus.spec(CARD_DUE_SOURCE).is_some_and(|spec| spec.shared));
    bus.run_for(&ndb, Some(&live.account.pubkey));

    let events = first_scan(&mut bus);
    assert_eq!(events.len(), 1, "{events:#?}");
    assert_eq!(events[0].meta["ref"], [due.as_str()]);
    assert_eq!(events[0].meta["due"], ["2020-01-01"]);
    assert_eq!(events[0].content, "a due idea");

    let butler = builtin::find("butler").unwrap();
    let fired = butler.triggers.iter().filter(|t| t.matches(&events[0]));
    assert_eq!(fired.count(), 1, "the butler runs on it");
}
