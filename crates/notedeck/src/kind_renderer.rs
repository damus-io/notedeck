//! A registry of pluggable renderers for nostr events, keyed by event kind.
//!
//! A `nostr:` reference embedded in some text (a notebook note, a chat message,
//! …) resolves to a single nostr event — an `nevent`/`note` points straight at
//! one, and an `naddr` resolves to the canonical replaceable event for its
//! coordinate. The surface that wants to display it doesn't know how to render
//! every kind, so it looks one up here: each [`KindRenderer`] declares the
//! [`kinds`](KindRenderer::kinds) it handles and draws the resolved note inline.
//!
//! There can be **several** renderers for the same kind (e.g. two different
//! takes on a kind-1 note). Each renderer carries a stable [`id`](KindRenderer::id)
//! so a per-kind default can be remembered in settings; without a stored choice
//! the first-registered renderer for the kind wins. Renderer impls live in the
//! crates that own the data (e.g. headway renderers in `notedeck_headway`) and
//! are registered at app startup, keeping this crate free of those dependencies.

use std::borrow::Cow;
use std::collections::HashMap;

use nostrdb::{Filter, Ndb, Note, Transaction};
use nostrdb_net::NoteId;

use crate::NoteContext;

/// Resolve a bech32 `nostr:` entity to a concrete note: `nevent`/`note` point
/// straight at one, `naddr` resolves to the latest replaceable event for its
/// coordinate (see this module's docs). Returns `None` for an unparseable ref,
/// an unhandled prefix, or an entity not yet in `ndb`.
///
/// The shared resolver behind every inline `nostr:` reference — text surfaces
/// (the notebook, chat, …) call this and then hand the note to the
/// [`KindRenderer`] for its kind.
pub fn resolve_ref<'a>(ndb: &Ndb, txn: &'a Transaction, bech: &str) -> Option<Note<'a>> {
    if bech.starts_with("nevent1") {
        let id = NoteId::from_nevent_bech(bech)?;
        ndb.get_note_by_id(txn, id.bytes()).ok()
    } else if bech.starts_with("note1") {
        let id = NoteId::from_bech(bech)?;
        ndb.get_note_by_id(txn, id.bytes()).ok()
    } else if bech.starts_with("naddr1") {
        use nostr::nips::nip19::FromBech32;
        let coord = nostr::nips::nip01::Coordinate::from_bech32(bech).ok()?;
        let author = coord.public_key.to_bytes();
        let filter = Filter::new()
            .authors([&author])
            .kinds([coord.kind.as_u16() as u64])
            .tags([coord.identifier.as_str()], 'd')
            .limit(1)
            .build();
        ndb.query(txn, &[filter], 1)
            .ok()?
            .into_iter()
            .next()
            .map(|r| r.note)
    } else {
        None
    }
}

/// What a [`KindRenderer`] produced this frame: the drawn [`egui::Response`] and
/// an optional [`AppAction`](crate::AppAction) for the shell to route.
///
/// A renderer draws a *clickable* inline widget, so beyond the response it can
/// signal intent — most commonly "open this entity in the app that owns it" when
/// clicked (see [`with_action`](Self::with_action)). The caller pushes any action
/// onto [`AppContext::app_actions`](crate::AppContext::app_actions).
pub struct KindRenderResponse {
    /// The egui response covering what the renderer drew.
    pub response: egui::Response,
    /// An action raised this frame (e.g. the widget was clicked), or `None`.
    pub action: Option<crate::AppAction>,
}

impl KindRenderResponse {
    /// A response that only drew, raising no action.
    pub fn new(response: egui::Response) -> Self {
        Self {
            response,
            action: None,
        }
    }

    /// A response carrying an action to route (e.g. raised on click).
    pub fn with_action(response: egui::Response, action: Option<crate::AppAction>) -> Self {
        Self { response, action }
    }
}

/// Wrap an inline widget's [`egui::Response`] so clicking it opens the drawn entity
/// in the app that owns it — the shared click-to-open behaviour every inline
/// [`KindRenderer`] wants, so no impl re-derives it.
///
/// Senses clicks over the drawn area, shows a pointer cursor on hover, and on a
/// click emits [`AppAction::Note`](crate::AppAction::Note) carrying the request's
/// note id. The shell routes that action to the owning app (it sniffs the note's
/// kind to pick the destination), just as it does for a clicked note anywhere else.
///
/// Honors [`req.interaction`](KindRenderRequest::interaction): under
/// [`Interaction::Inert`] it senses nothing and raises nothing, so a click on the
/// widget reaches whatever the surface laid out beneath it.
pub fn open_on_click(
    ui: &egui::Ui,
    response: egui::Response,
    req: &KindRenderRequest,
) -> KindRenderResponse {
    if req.interaction == Interaction::Inert {
        return KindRenderResponse::new(response);
    }
    let response = response.interact(egui::Sense::click());
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let action = response
        .clicked()
        .then(|| crate::AppAction::Note(crate::NoteAction::note(NoteId::new(*req.note.id()))));
    KindRenderResponse::with_action(response, action)
}

/// Where an inline reference is being drawn, so a [`KindRenderer`] can pick a
/// shape for the *same* entity — a compact chip in flowing prose versus a full
/// card as a block embed.
///
/// Advisory: a renderer that doesn't specialize a given context just draws its
/// default shape. `#[non_exhaustive]` so new contexts (a hover tooltip, …)
/// can be added without breaking existing impls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum RenderContext {
    /// Inline within a run of flowing text: draw a compact, single-line
    /// representation that doesn't break the paragraph. The **default**, so a
    /// reference is unobtrusive unless a surface asks for more.
    #[default]
    Inline,
    /// A block embed that owns its own line/box: draw the richest useful preview
    /// (e.g. a full card).
    Embed,
    /// The surface is dedicated entirely to this one entity: draw its *complete*
    /// content (a full document render), not a preview. Distinct from
    /// [`Embed`](Self::Embed), which previews a reference sitting inside another
    /// document's flow — here the reference *is* the whole surface (a canvas
    /// note-embed node, say), so there is nothing to truncate for.
    Full,
    /// One row of a list of entities, like the Cmd-K bar's search hits: the
    /// entity's compact shape, a line or two tall, never a full card. The
    /// list frames the row and takes its click, so it is drawn with
    /// [`InlineChrome::Bare`] and [`Interaction::Inert`]. A renderer whose
    /// [`Inline`](Self::Inline) shape is already one line draws that; one
    /// whose inline shape is a whole preview (a kind-1 note) draws a
    /// smaller one here.
    Row,
}

/// How much framing an inline widget draws around itself — a render hint the
/// surface passes alongside the [`RenderContext`].
///
/// Advisory, like the context: a renderer that draws no frame anyway ignores it.
/// Separate from the context because it's orthogonal to *which* shape is drawn —
/// a chip is still a chip, only without its pill. `#[non_exhaustive]` so other
/// framings can be added without breaking existing impls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum InlineChrome {
    /// A filled, outlined pill that sets the reference apart from the prose
    /// around it. The **default**.
    #[default]
    Pill,
    /// No background, outline or side padding: the icon and text alone, for a
    /// surface that already frames the reference — a list row whose title *is*
    /// the reference, where a pill would be a box drawn inside a box.
    Bare,
}

/// Whether an inline widget takes clicks — a render hint the surface passes
/// alongside the [`RenderContext`] and [`InlineChrome`].
///
/// Separate from the chrome because framing and clicks are separate questions:
/// a bare chip in prose still opens its entity, while a list row whose title is
/// the reference means its own thing by a click (switch to that row) and needs
/// the widget to stay out of the way. [`open_on_click`] reads it, so a renderer
/// that wraps its response with that helper honors it for free.
/// `#[non_exhaustive]` so other behaviours can be added without breaking
/// existing impls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Interaction {
    /// Clicking the widget opens the entity in the app that owns it. The
    /// **default**.
    #[default]
    Open,
    /// The widget only draws: it senses no clicks and raises no action, so the
    /// click falls through to the surface beneath it.
    Inert,
}

/// The inputs for one [`KindRenderer::render`] call: the resolved note, a
/// transaction to read it (and any events folded off it) within, the
/// [`RenderContext`] hinting which shape to draw, the [`InlineChrome`] hinting
/// how to frame it, and the [`Interaction`] hinting whether it takes clicks.
///
/// Bundled into a struct so the render signature stays stable as inputs grow
/// (rather than churning every impl each time one is added).
pub struct KindRenderRequest<'a, 'txn> {
    /// A live read transaction the note was resolved from.
    pub txn: &'a Transaction,
    /// The resolved note to draw. Addressable references (`naddr`) arrive as the
    /// canonical replaceable event for their coordinate, so a renderer can
    /// recover author/`d`-tag from the note itself (and fold further events off
    /// it if it needs to, e.g. a board).
    pub note: &'a Note<'txn>,
    /// The surrounding context, hinting which shape to draw. Advisory.
    pub context: RenderContext,
    /// Whether an inline shape draws its pill background. Advisory.
    pub chrome: InlineChrome,
    /// Whether the widget takes clicks. Honored by [`open_on_click`].
    pub interaction: Interaction,
}

/// Renders a nostr entity of one or more kinds inline.
pub trait KindRenderer {
    /// Stable identifier used to persist the per-kind default choice in settings.
    /// Must be unique across registered renderers (e.g. `"headway.issue"`).
    fn id(&self) -> &'static str;

    /// Human-readable label shown in the renderer picker.
    fn name(&self) -> &'static str;

    /// The event kinds this renderer can draw.
    fn kinds(&self) -> &'static [u32];

    /// Draw the resolved note described by `req`, returning the
    /// [`KindRenderResponse`] covering what was drawn plus any action raised
    /// (e.g. "open me in my host app" on click).
    ///
    /// The [`NoteContext`] carries the dependencies a full renderer needs (ndb,
    /// caches, accounts, i18n, …) so a renderer can reuse rich widgets like
    /// notedeck_ui's `NoteView`; `note_context.ndb` is the db the note was
    /// resolved from. Honor [`req.context`](KindRenderRequest::context) to pick a
    /// shape, or ignore it to always draw the same one.
    fn render(
        &self,
        ui: &mut egui::Ui,
        note_context: &mut NoteContext,
        req: &KindRenderRequest,
    ) -> KindRenderResponse;

    /// The plain-text title of the entity `note` stands for, current as of
    /// `txn` — for a surface that lays the title out itself (splits it, wraps
    /// it, puts it in a hover card) instead of drawing this renderer's widget.
    /// `None` when the kind has no title or it can't be resolved; the default
    /// for renderers that don't offer one.
    ///
    /// Resolving can fold events and the result is owned, so a caller that
    /// shows it every frame looks it up when what it shows changes and keeps
    /// the text, rather than calling this per frame.
    fn title(&self, ndb: &Ndb, txn: &Transaction, note: &Note) -> Option<String> {
        let _ = (ndb, txn, note);
        None
    }

    /// Where the entity `note` stands for sits in an outline, current as of
    /// `txn`: the entity it is part of, how far along its own parts are, and
    /// the container it lives in (a card's parent card, its subissues, and its
    /// board). `None` when the kind has no such structure; the default. Costs what [`title`](Self::title) costs,
    /// so a per-frame caller keeps the result the same way.
    fn outline(&self, ndb: &Ndb, txn: &Transaction, note: &Note) -> Option<Outline> {
        let _ = (ndb, txn, note);
        None
    }

    /// Which revision of its data [`title`](Self::title) and
    /// [`outline`](Self::outline) read for `note`, as of `txn`: a number that
    /// moves whenever their answer could have changed and holds while it
    /// can't. This is the key a caller keeps their result under, so it looks
    /// them up again only when it moves. Must cost far less than a lookup
    /// (a renderer folding a board reports its fold cache's revision, see
    /// [`RealtimeCache::revision`](crate::RealtimeCache::revision)).
    ///
    /// `None`, the default, means the renderer can't tell, and a caller keeping
    /// the text has to look again on its own schedule. A renderer that offers a
    /// title should offer this too.
    fn revision(&self, ndb: &Ndb, txn: &Transaction, note: &Note) -> Option<u64> {
        let _ = (ndb, txn, note);
        None
    }
}

/// An entity's place in an outline (see [`KindRenderer::outline`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outline {
    /// A reference to the entity this one is part of, in the form the
    /// registered [reference parsers](crate::ReferenceParser) resolve (a parent
    /// card's `headway:<board>/<word-id>`), or `None` at the top.
    pub parent: Option<String>,
    /// How many of the entity's own parts are done, or `None` when it has none.
    pub parts: Option<Progress>,
    /// The container the entity lives in (a card's board), or `None` when it
    /// is in none. A caller grouping entities groups by its
    /// [`key`](OutlineGroup::key) without knowing what kind of container it is.
    pub group: Option<OutlineGroup>,
}

/// The container an entity lives in (see [`Outline::group`]): for a headway
/// card, the board it is on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutlineGroup {
    /// Stable and opaque: what a caller groups, sorts ties and remembers a
    /// collapsed group by. It holds while the container is renamed (a board's
    /// id, not its title).
    pub key: String,
    /// What a header over the group shows (the board's title).
    pub label: String,
    /// A glyph a header shows before the [`label`](Self::label) so groups
    /// tell apart at a glance (the board's emoji), or `None` for none.
    pub emoji: Option<String>,
}

impl OutlineGroup {
    /// What a header over the group shows: the [`emoji`](Self::emoji), a
    /// space, then the [`label`](Self::label) (`🚀 Launch`), or the bare
    /// label when there is no emoji. Borrowed unless there is one to join.
    pub fn header(&self) -> Cow<'_, str> {
        match &self.emoji {
            Some(emoji) => Cow::Owned(format!("{emoji} {}", self.label)),
            None => Cow::Borrowed(&self.label),
        }
    }
}

/// `done` of `total` parts finished.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
}

/// A set of [`KindRenderer`]s indexed by the kinds they handle.
#[derive(Default)]
pub struct KindRendererRegistry {
    /// Registration order is the fallback order within a kind.
    renderers: Vec<Box<dyn KindRenderer>>,
    /// kind -> indices into `renderers`, in registration order. Many per kind.
    by_kind: HashMap<u32, Vec<usize>>,
}

impl KindRendererRegistry {
    /// Register a renderer, indexing it under every kind it declares.
    pub fn register(&mut self, renderer: Box<dyn KindRenderer>) {
        let idx = self.renderers.len();
        for &kind in renderer.kinds() {
            self.by_kind.entry(kind).or_default().push(idx);
        }
        self.renderers.push(renderer);
    }

    /// All renderers registered for `kind`, in registration order.
    pub fn renderers_for(&self, kind: u32) -> impl Iterator<Item = &dyn KindRenderer> {
        self.by_kind
            .get(&kind)
            .into_iter()
            .flatten()
            .map(|&i| self.renderers[i].as_ref())
    }

    /// Look up a renderer by its stable [`id`](KindRenderer::id).
    pub fn by_id(&self, id: &str) -> Option<&dyn KindRenderer> {
        self.renderers
            .iter()
            .map(|r| r.as_ref())
            .find(|r| r.id() == id)
    }

    /// Pick the renderer to use for `kind`: the `chosen_id` default if it is set
    /// and registered for this kind, otherwise the first one registered for the
    /// kind. `None` if nothing handles the kind.
    pub fn default_for(&self, kind: u32, chosen_id: Option<&str>) -> Option<&dyn KindRenderer> {
        if let Some(id) = chosen_id {
            if let Some(r) = self.renderers_for(kind).find(|r| r.id() == id) {
                return Some(r);
            }
        }
        self.renderers_for(kind).next()
    }

    /// The title of the entity `note` stands for, from the renderer
    /// [`default_for`](Self::default_for) its kind picks (see
    /// [`KindRenderer::title`]). `None` if nothing handles the kind or the
    /// renderer offers no title.
    pub fn title(
        &self,
        ndb: &Ndb,
        txn: &Transaction,
        note: &Note,
        chosen_id: Option<&str>,
    ) -> Option<String> {
        self.default_for(note.kind(), chosen_id)?
            .title(ndb, txn, note)
    }

    /// The outline of the entity `note` stands for, from the renderer
    /// [`default_for`](Self::default_for) its kind picks (see
    /// [`KindRenderer::outline`]).
    pub fn outline(
        &self,
        ndb: &Ndb,
        txn: &Transaction,
        note: &Note,
        chosen_id: Option<&str>,
    ) -> Option<Outline> {
        self.default_for(note.kind(), chosen_id)?
            .outline(ndb, txn, note)
    }

    /// The revision of what [`title`](Self::title) and
    /// [`outline`](Self::outline) read for `note`, from the same renderer
    /// they pick (see [`KindRenderer::revision`]). `None` if nothing handles
    /// the kind or the renderer can't tell.
    pub fn revision(
        &self,
        ndb: &Ndb,
        txn: &Transaction,
        note: &Note,
        chosen_id: Option<&str>,
    ) -> Option<u64> {
        self.default_for(note.kind(), chosen_id)?
            .revision(ndb, txn, note)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Stub {
        id: &'static str,
        kinds: &'static [u32],
    }

    impl KindRenderer for Stub {
        fn id(&self) -> &'static str {
            self.id
        }
        fn name(&self) -> &'static str {
            self.id
        }
        fn kinds(&self) -> &'static [u32] {
            self.kinds
        }
        fn render(
            &self,
            ui: &mut egui::Ui,
            _note_context: &mut NoteContext,
            _req: &KindRenderRequest,
        ) -> KindRenderResponse {
            KindRenderResponse::new(ui.label("stub"))
        }
    }

    #[test]
    fn default_and_fallback() {
        let mut reg = KindRendererRegistry::default();
        reg.register(Box::new(Stub {
            id: "a",
            kinds: &[1, 1621],
        }));
        reg.register(Box::new(Stub {
            id: "b",
            kinds: &[1],
        }));

        // Two renderers registered for kind 1, one for 1621.
        assert_eq!(reg.renderers_for(1).count(), 2);
        assert_eq!(reg.renderers_for(1621).count(), 1);
        assert_eq!(reg.renderers_for(9999).count(), 0);

        // No choice -> first registered for the kind.
        assert_eq!(reg.default_for(1, None).unwrap().id(), "a");
        // Valid choice honored.
        assert_eq!(reg.default_for(1, Some("b")).unwrap().id(), "b");
        // Choice not registered for this kind -> fall back to first.
        assert_eq!(reg.default_for(1, Some("nope")).unwrap().id(), "a");
        // Unknown kind -> nothing.
        assert!(reg.default_for(9999, None).is_none());
    }
}
