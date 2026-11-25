//! Stand-ins for headway's card reference parser and renderer, which Dave
//! doesn't load (or depend on), for tests that need a session's `headway:`
//! ref to resolve to a card with a title and an outline.

/// Stands in for headway's `headway:` parser, which Dave doesn't load:
/// the one card ref it knows resolves to its seeded kind-1621 note.
pub(crate) struct StubCardParser {
    pub card: std::rc::Rc<std::cell::RefCell<Option<CardNote>>>,
}

/// The card [`StubCardParser`] resolves: its ref and its note.
pub(crate) struct CardNote {
    pub card_ref: String,
    pub note: nostrdb_net::NoteId,
}

impl notedeck::ReferenceParser for StubCardParser {
    fn id(&self) -> &'static str {
        "headway"
    }

    fn find(&self, text: &str) -> Option<std::ops::Range<usize>> {
        find_scheme(text, "headway:")
    }

    fn resolve(
        &self,
        matched: &str,
        _ctx: &notedeck::ReferenceResolveCtx,
    ) -> Option<notedeck::ResolvedRef> {
        let card = self.card.borrow();
        let card = card.as_ref().filter(|c| c.card_ref == matched)?;
        Some(notedeck::ResolvedRef::note(card.note))
    }
}

/// The leftmost `scheme` in `text` and the run of `[a-z0-9/-]` after it, as
/// a stand-in parser's whole grammar: enough to find `headway:<board>/<word-id>`
/// in prose without the headway crate, which Dave doesn't depend on. A scheme
/// with nothing after it isn't a match.
pub(crate) fn find_scheme(text: &str, scheme: &str) -> Option<std::ops::Range<usize>> {
    let start = text.find(scheme)?;
    let body = &text[start + scheme.len()..];
    let len = body
        .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '/' || c == '-'))
        .unwrap_or(body.len());
    (len > 0).then(|| start..start + scheme.len() + len)
}

/// Stands in for headway's card renderer: the note's content is the
/// card's title, which its chip shows beside a status glyph, and every note
/// it draws is a card with a place in an outline, at the top.
pub(crate) struct StubCardRenderer;

impl notedeck::KindRenderer for StubCardRenderer {
    fn id(&self) -> &'static str {
        "test.card"
    }

    fn name(&self) -> &'static str {
        "Test card"
    }

    fn kinds(&self) -> &'static [u32] {
        &[1621]
    }

    fn render(
        &self,
        ui: &mut egui::Ui,
        _note_context: &mut notedeck::NoteContext,
        req: &notedeck::KindRenderRequest,
    ) -> notedeck::KindRenderResponse {
        let theme = notedeck::ColorTheme::current(ui.ctx());
        let response =
            notedeck_ui::inline_chip(ui, &theme, req.note.content(), req.chrome, |ui, size| {
                ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
            });
        notedeck::open_on_click(ui, response, req)
    }

    fn title(
        &self,
        _ndb: &nostrdb::Ndb,
        _txn: &nostrdb::Transaction,
        note: &nostrdb::Note,
    ) -> Option<String> {
        Some(note.content().to_owned())
    }

    fn outline(
        &self,
        _ndb: &nostrdb::Ndb,
        _txn: &nostrdb::Transaction,
        _note: &nostrdb::Note,
    ) -> Option<notedeck::Outline> {
        Some(notedeck::Outline::default())
    }
}

/// Sign a kind-1621 card note titled `title` with `secret` and ingest it into
/// `ndb` as a client write, returning what [`StubCardParser`] needs to
/// resolve `card_ref` to it. Ingest is async: the caller waits for it.
pub(crate) fn ingest_card(
    ndb: &nostrdb::Ndb,
    secret: &[u8; 32],
    card_ref: &str,
    title: &str,
) -> CardNote {
    let note = nostrdb::NoteBuilder::new()
        .kind(1621)
        .content(title)
        .created_at(1_700_000_000)
        .sign(secret)
        .build()
        .expect("note");
    let frame = nostrdb_net::ClientMessage::event(&note)
        .expect("event")
        .to_json()
        .expect("json");
    ndb.process_event_with(&frame, nostrdb::IngestMetadata::new().client(true))
        .expect("ingest");
    CardNote {
        card_ref: card_ref.to_owned(),
        note: nostrdb_net::NoteId::new(*note.id()),
    }
}
