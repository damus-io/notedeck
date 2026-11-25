//! A live notedeck for the tool tests that port the `headway` CLI's e2e
//! cases: signed in as a fresh account with the demo board seeded, calling
//! tools through the registry as `nd` calls them.

use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

/// A notedeck signed in as a fresh account, with the demo board seeded and
/// settled. Bind it for the whole test: the database lives in `_dir`.
pub(crate) struct Live {
    _dir: TempDir,
    pub(crate) notedeck: notedeck::Notedeck,
    pub(crate) account: FullKeypair,
}

/// [`Live`], ready to edit.
pub(crate) fn live() -> Live {
    let mut live = bare();
    let ndb = live.notedeck.app_context().ndb.clone();
    store::seed_demo_board(
        &ndb,
        &live.account.pubkey,
        &live.account.secret_key.secret_bytes(),
        store::BOARD_ID,
        1_700_000_000,
        &mut store::NoPublish,
    );
    settled_view(
        &ndb,
        &live.account.pubkey,
        store::BOARD_ID,
        "the demo board",
        |v| v.columns.iter().map(|c| c.cards.len()).sum::<usize>() == 7,
    );
    live
}

/// A notedeck signed in as a fresh account with no boards at all, for the
/// tests that read every board and count what comes back (see
/// [`Live::seed`]).
pub(crate) fn bare() -> Live {
    let dir = TempDir::new().expect("tmp dir");
    let account = FullKeypair::generate();
    let args: Vec<String> = [
        "notedeck-test",
        "--testrunner",
        "--nsec",
        &account.secret_key.to_secret_hex(),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let notedeck = notedeck::Notedeck::init(&egui::Context::default(), dir.path(), &args);
    Live {
        _dir: dir,
        notedeck,
        account,
    }
}

impl Live {
    /// Seed an empty board `board_id`, with the default columns and no
    /// cards, and wait for it to settle.
    pub(crate) fn seed(&mut self, board_id: &str) {
        let ndb = self.notedeck.app_context().ndb.clone();
        store::seed_board(
            &ndb,
            &self.account.pubkey,
            &self.account.secret_key.secret_bytes(),
            board_id,
            board_id,
            &mut store::NoPublish,
        );
        settled_view(&ndb, &self.account.pubkey, board_id, "a new board", |_| {
            true
        });
    }

    /// A board `slug` that `owner` seals and shares with this account, as a
    /// co-member's board arrives: through a gift-wrapped key-share.
    pub(crate) fn shared_with_me(&mut self, owner: &FullKeypair, slug: &str) {
        let ndb = self.notedeck.app_context().ndb.clone();
        let secret = owner.secret_key.secret_bytes();
        let root = nostrdb_net::sns::derive_board_root(&secret, slug);
        assert!(store::create_shared_board(
            &ndb,
            &owner.pubkey,
            &secret,
            slug,
            "Theirs",
            &root,
            &mut store::NoPublish,
        ));
        assert!(store::share_board(
            &ndb,
            &secret,
            &self.account.pubkey,
            &event::board_address(&owner.pubkey, slug),
            &root,
            &mut store::NoPublish,
        ));
    }

    /// Add a card with the add tool and wait for it to read back: its ref.
    pub(crate) fn add(&mut self, args: serde_json::Value) -> String {
        let added = self.edit("headway_add_card", args);
        let card_ref = added.json["ref"].as_str().unwrap().to_owned();
        self.card_until(&card_ref, "the added card", |_| true);
        card_ref
    }

    /// Call the registered tool `name`, as `nd` would.
    pub(crate) fn call(
        &mut self,
        name: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let mut app = self.notedeck.app_context();
        let mut cx = app.tool_context();
        call_registered(&mut cx, name, args)
    }

    /// Call the edit tool `name` and hand back its ack and the text `nd`
    /// prints for it, failing the test on an error.
    pub(crate) fn edit(&mut self, name: &str, args: serde_json::Value) -> Ack {
        let tool = tools()
            .into_iter()
            .find(|tool| tool.name() == name)
            .unwrap_or_else(|| panic!("{name} is registered"));
        let mut app = self.notedeck.app_context();
        let mut cx = app.tool_context();
        let rendered = tool.call_rendered(&mut cx, &args);
        match rendered.outcome {
            notedeck::ToolOutcome::Data(json) => Ack {
                json,
                text: rendered.text.expect("an edit renders its ack"),
                written: rendered.written.len(),
            },
            notedeck::ToolOutcome::Error(err) => panic!("{name} {args}: {err}"),
            notedeck::ToolOutcome::Intent(_) => panic!("{name} answered with an intent"),
        }
    }

    /// The card `card` as `show <card> --json` prints it, once `ready`
    /// holds of it. Panics after a bounded wait: ingest is async.
    pub(crate) fn card_until(
        &mut self,
        card: &str,
        what: &str,
        ready: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(shown) = self.call("headway_show_card", json!({ "card": card }))
                && ready(&shown[0])
            {
                return shown[0].clone();
            }
            assert!(Instant::now() < deadline, "never settled: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The primary board as `show --json` prints it, once `ready` holds.
    pub(crate) fn board_until(
        &mut self,
        what: &str,
        ready: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let board = self
                .call("headway_show_board", json!({}))
                .expect("the board");
            if ready(&board) {
                return board;
            }
            assert!(Instant::now() < deadline, "never settled: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Every live card on the primary board, in column order.
    pub(crate) fn cards(&mut self) -> Vec<serde_json::Value> {
        let board = self
            .call("headway_show_board", json!({}))
            .expect("the board");
        board["columns"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|col| col["cards"].as_array().unwrap().clone())
            .collect()
    }
}

/// What an edit tool answered: its JSON and the text `nd` prints.
pub(crate) struct Ack {
    pub(crate) json: serde_json::Value,
    pub(crate) text: String,
    /// How many notes it named as written (see
    /// [`notedeck::Rendered::written`]), which `nd`'s answer waits on.
    pub(crate) written: usize,
}

/// The keys of a JSON object, sorted.
pub(crate) fn keys(value: &serde_json::Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

/// A card's labels, sorted.
pub(crate) fn labels(card: &serde_json::Value) -> Vec<&str> {
    let mut labels: Vec<&str> = card["labels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap())
        .collect();
    labels.sort_unstable();
    labels
}

/// Sleep into the next wall-clock second. Every edit of one field on one card
/// is a latest-wins event stamped in whole seconds, so a second edit of the
/// same field in the same second ties with the first and may lose. A person
/// never edits that fast; a test does.
pub(crate) fn next_second() {
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let second = now().as_secs();
    while now().as_secs() == second {
        std::thread::sleep(Duration::from_millis(20));
    }
}
