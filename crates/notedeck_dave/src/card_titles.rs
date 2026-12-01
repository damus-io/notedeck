//! The current titles of the cards session titles refer to.
//!
//! A session titled `headway:<board>/<word-id>` is listed under its card's
//! title.
//! Getting that title folds the card's board and returns an owned `String`
//! ([`KindRendererRegistry::title`](notedeck::KindRendererRegistry::title)), too
//! much to do for every row every frame. So each lookup is kept here with the
//! revision of what it read
//! ([`AppRegistries::reference_revision`](notedeck::AppRegistries::reference_revision)),
//! and the list looks a ref up again only once that revision moves: a card
//! renamed on its board shows the next frame, and an unchanged one is never
//! looked up twice. A ref whose parser or renderer can't say when it changed
//! is looked up again every [`UNVERSIONED_REFRESH_SECS`] instead.
//!
//! Each lookup also keeps the card's [`Outline`]: its parent card, which
//! groups a successor chain under its epic, and the group it lives in (its
//! board), which the list's group grouping lists it under. Having an outline
//! is also what makes a ref a card at all (see [`CardTitles::is_card`]): Dave knows no
//! card scheme, so a session titled by any reference is looked up here, and
//! only one whose kind renderer places it in an outline is treated as a card.
//!
//! The Cmd-K search reads the same titles, so a session is found by its
//! card's title (see [`search`](crate::search)).

use std::collections::HashMap;

use nostrdb::NoteKey;
use notedeck::{
    AppRegistries, Outline, OutlineGroup, ReferenceLookup, ReferenceResolveCtx, ReferenceRevision,
};

/// How long a lookup of a ref nothing versions is kept before it is looked
/// up again. Such a ref's parser or renderer can't say when its answer
/// changed (none of the registered ones that offer a title is like that), so
/// this bounds how stale it gets without looking it up every frame.
pub const UNVERSIONED_REFRESH_SECS: f64 = 30.0;

/// Card titles by card ref, as last looked up.
#[derive(Default)]
pub struct CardTitles {
    by_ref: HashMap<String, CardTitle>,
}

/// One ref's last lookup.
struct CardTitle {
    /// The card's title, or `None` when the ref didn't resolve (its card isn't
    /// in the local db yet), kept so a miss isn't retried every frame either.
    title: Option<String>,
    /// The card's place in its outline, `None` when the ref didn't resolve.
    outline: Option<Outline>,
    /// The note the ref resolved to, which the revision check reads.
    note: Option<NoteKey>,
    /// The revision of what the lookup read; `None` when it can't be told,
    /// and then `checked_at` decides.
    revision: Option<ReferenceRevision>,
    /// When it was looked up, in egui input time.
    checked_at: f64,
}

impl CardTitles {
    /// The title last looked up for `card_ref`, if it resolved.
    pub fn get(&self, card_ref: &str) -> Option<&str> {
        self.by_ref.get(card_ref)?.title.as_deref()
    }

    /// Whether the lookup kept for `card_ref` still holds at `now`: nothing it
    /// read has changed since, by `revision` (asked with the key of the note
    /// it resolved to, see
    /// [`AppRegistries::reference_revision`](notedeck::AppRegistries::reference_revision)),
    /// or, for a lookup nothing versions, it was made within
    /// [`UNVERSIONED_REFRESH_SECS`]. A lookup "after" `now` (a fresh egui
    /// context restarts its clock) doesn't hold.
    pub fn is_current(
        &self,
        card_ref: &str,
        now: f64,
        revision: impl FnOnce(Option<NoteKey>) -> Option<ReferenceRevision>,
    ) -> bool {
        let Some(kept) = self.by_ref.get(card_ref) else {
            return false;
        };
        match kept.revision {
            Some(at) => revision(kept.note) == Some(at),
            None => (0.0..UNVERSIONED_REFRESH_SECS).contains(&(now - kept.checked_at)),
        }
    }

    /// Whether the lookup kept for `card_ref` still holds at `now`, checked
    /// through `registries` (see [`is_current`](Self::is_current)).
    pub fn is_current_in(
        &self,
        registries: &AppRegistries,
        ctx: &ReferenceResolveCtx,
        card_ref: &str,
        now: f64,
    ) -> bool {
        self.is_current(card_ref, now, |note| {
            registries.reference_revision(card_ref, ctx, note)
        })
    }

    /// Look `card_ref` up through `registries` and [`store`](Self::store) it,
    /// unless the lookup kept for it still holds (see
    /// [`is_current`](Self::is_current)). Returns whether what it found
    /// changed, as `store` does.
    pub fn refresh(
        &mut self,
        registries: &AppRegistries,
        ctx: &ReferenceResolveCtx,
        card_ref: &str,
        now: f64,
    ) -> bool {
        if self.is_current_in(registries, ctx, card_ref, now) {
            return false;
        }
        self.store(card_ref, CardLookup::of(registries, ctx, card_ref), now)
    }

    /// Whether `reference` has been looked up, whatever the lookup found.
    pub fn looked_up(&self, reference: &str) -> bool {
        self.by_ref.contains_key(reference)
    }

    /// Whether `reference` names a card, as last looked up: it resolved to a
    /// note whose kind renderer placed it in an outline (see
    /// [`KindRendererRegistry::outline`](notedeck::KindRendererRegistry::outline)).
    /// A reference to something with no outline — a session, a profile, a
    /// note — isn't one, nor is one not looked up yet or that didn't resolve.
    pub fn is_card(&self, reference: &str) -> bool {
        self.by_ref
            .get(reference)
            .is_some_and(|kept| kept.outline.is_some())
    }

    /// The ref of the card `card_ref`'s card is a subissue of, as last looked up.
    pub fn parent(&self, card_ref: &str) -> Option<&str> {
        self.by_ref
            .get(card_ref)?
            .outline
            .as_ref()?
            .parent
            .as_deref()
    }

    /// The group `card_ref`'s card lives in (its board), as last looked up.
    pub fn group(&self, card_ref: &str) -> Option<&OutlineGroup> {
        self.by_ref.get(card_ref)?.outline.as_ref()?.group.as_ref()
    }

    /// How many of `card_ref`'s card's own subissues are done, as last
    /// looked up, when it has any.
    pub fn parts(&self, card_ref: &str) -> Option<notedeck::Progress> {
        self.by_ref.get(card_ref)?.outline.as_ref()?.parts
    }

    /// Record a lookup of `card_ref` made at `now`. Returns whether it found
    /// a title or outline other than what was kept, so the caller regroups: a
    /// card's parent links successor chains, and its group (a card moved
    /// boards, or its board was renamed) is what it is listed under (see
    /// [`SessionManager::lineage_changed`](crate::session::SessionManager::lineage_changed)).
    /// A lookup that only moved the revision changed nothing shown.
    pub fn store(&mut self, card_ref: &str, lookup: CardLookup, now: f64) -> bool {
        let CardLookup {
            title,
            outline,
            note,
            revision,
        } = lookup;
        match self.by_ref.get_mut(card_ref) {
            Some(entry) => {
                let changed = entry.title != title || entry.outline != outline;
                entry.title = title;
                entry.outline = outline;
                entry.note = note;
                entry.revision = revision;
                entry.checked_at = now;
                changed
            }
            None => {
                self.by_ref.insert(
                    card_ref.to_owned(),
                    CardTitle {
                        title,
                        outline,
                        note,
                        revision,
                        checked_at: now,
                    },
                );
                true
            }
        }
    }
}

/// What one lookup of a card ref found.
#[derive(Default)]
pub struct CardLookup {
    /// The card's title, `None` when the ref didn't resolve.
    pub title: Option<String>,
    /// Its outline, `None` when the ref didn't resolve or its kind has none.
    pub outline: Option<Outline>,
    /// The note the ref resolved to, `None` when it didn't.
    pub note: Option<NoteKey>,
    /// The revision of what the lookup read, `None` when it can't be told.
    pub revision: Option<ReferenceRevision>,
}

impl CardLookup {
    /// The current title and outline of what `card_ref` names, through the
    /// registered reference parsers and the kind renderer of the note it
    /// resolves to (see [`AppRegistries::lookup_reference`] and
    /// [`KindRendererRegistry::title`](notedeck::KindRendererRegistry::title)),
    /// with the revision of what that read. Empty when it doesn't resolve.
    pub fn of(registries: &AppRegistries, ctx: &ReferenceResolveCtx, card_ref: &str) -> Self {
        let renderers = &registries.kind_renderers;
        let ReferenceLookup {
            value,
            note,
            revision,
        } = registries.lookup_reference(card_ref, ctx, |card| CardLookup {
            title: renderers.title(ctx.ndb, ctx.txn, card, None),
            outline: renderers.outline(ctx.ndb, ctx.txn, card, None),
            ..CardLookup::default()
        });
        CardLookup {
            note,
            revision,
            ..value.unwrap_or_default()
        }
    }

    /// A lookup that found `title` and a top-level outline: a card with no
    /// parent and no subissues, which nothing versions.
    pub fn card(title: &str) -> Self {
        CardLookup {
            outline: Some(Outline::default()),
            ..CardLookup::titled(title)
        }
    }

    /// This lookup with its card placed in the group keyed `key`, labelled
    /// `label` (a headway card on a board), as a renderer's outline would
    /// place it; gives it a top-level outline if it had none.
    #[cfg(test)]
    pub fn in_group(mut self, key: &str, label: &str) -> Self {
        let outline = self.outline.get_or_insert_with(Outline::default);
        outline.group = Some(OutlineGroup {
            key: key.to_owned(),
            label: label.to_owned(),
            emoji: None,
        });
        self
    }

    /// This lookup with its card's group given `emoji` (a board's), as a
    /// renderer's outline would carry it. Call after [`in_group`](Self::in_group).
    #[cfg(test)]
    pub fn with_group_emoji(mut self, emoji: &str) -> Self {
        let group = self
            .outline
            .as_mut()
            .and_then(|o| o.group.as_mut())
            .expect("in_group first");
        group.emoji = Some(emoji.to_owned());
        self
    }

    /// A lookup that found `title` and nothing else, and that nothing
    /// versions.
    pub fn titled(title: &str) -> Self {
        CardLookup {
            title: Some(title.to_owned()),
            ..CardLookup::default()
        }
    }
}

/// Whether `reference` resolves, through `registries`, to a note whose kind
/// renderer places it in an outline: what makes a reference a card (see
/// [`CardTitles::is_card`]), asked once, without keeping the lookup. For a
/// caller that sifts a run of text rather than a session list.
pub fn has_outline(registries: &AppRegistries, ctx: &ReferenceResolveCtx, reference: &str) -> bool {
    let renderers = &registries.kind_renderers;
    registries
        .lookup_reference(reference, ctx, |note| {
            renderers.outline(ctx.ndb, ctx.txn, note, None).is_some()
        })
        .value
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A revision a stand-in parser and renderer report.
    fn rev(resolve: u64, read: Option<u64>) -> Option<ReferenceRevision> {
        Some(ReferenceRevision { resolve, read })
    }

    /// A lookup that found `title`, read at `revision`.
    fn versioned(title: &str, revision: Option<ReferenceRevision>) -> CardLookup {
        CardLookup {
            revision,
            ..CardLookup::titled(title)
        }
    }

    #[test]
    fn a_versioned_lookup_holds_until_its_revision_moves() {
        let mut titles = CardTitles::default();
        let r = "headway:dave/tone-grief-hour";
        assert!(
            !titles.is_current(r, 10.0, |_| rev(1, Some(1))),
            "never looked up"
        );
        titles.store(r, versioned("UT5: the HUD", rev(1, Some(1))), 10.0);
        assert_eq!(titles.get(r), Some("UT5: the HUD"));
        assert!(
            titles.is_current(r, 10.0 + 3600.0, |_| rev(1, Some(1))),
            "time alone never stales a versioned lookup"
        );
        assert!(
            !titles.is_current(r, 10.0, |_| rev(2, Some(1))),
            "resolve moved"
        );
        assert!(
            !titles.is_current(r, 10.0, |_| rev(1, Some(2))),
            "read moved"
        );
        assert!(
            !titles.is_current(r, 10.0, |_| None),
            "no longer versioned: look again"
        );
    }

    #[test]
    fn the_revision_check_is_asked_about_the_note_it_resolved_to() {
        let mut titles = CardTitles::default();
        let r = "headway:dave/tone-grief-hour";
        let note = NoteKey::new(42);
        titles.store(
            r,
            CardLookup {
                note: Some(note),
                ..versioned("UT5", rev(1, Some(1)))
            },
            0.0,
        );
        assert!(titles.is_current(r, 0.0, |asked| {
            assert_eq!(asked, Some(note));
            rev(1, Some(1))
        }));
    }

    #[test]
    fn an_unversioned_lookup_is_current_for_its_window_then_stale() {
        let mut titles = CardTitles::default();
        let r = "agentium:tone-grief-hour";
        let unversioned = |_| panic!("an unversioned lookup is never checked by revision");
        titles.store(r, CardLookup::titled("first"), 10.0);
        assert!(titles.is_current(r, 10.0 + UNVERSIONED_REFRESH_SECS - 0.1, unversioned));
        assert!(!titles.is_current(r, 10.0 + UNVERSIONED_REFRESH_SECS, unversioned));
        // A clock that went backwards (a fresh egui context) looks it up again.
        assert!(!titles.is_current(r, 9.0, unversioned));
    }

    #[test]
    fn a_miss_is_kept_but_has_no_title() {
        let mut titles = CardTitles::default();
        let r = "headway:dave/tone-grief-hour";
        titles.store(r, CardLookup::titled("old"), 0.0);
        titles.store(r, versioned_miss(rev(3, None)), 1.0);
        assert_eq!(titles.get(r), None);
        assert!(titles.is_current(r, 1.5, |_| rev(3, None)));
        assert!(
            !titles.is_current(r, 1.5, |_| rev(4, None)),
            "the card may have arrived"
        );
    }

    /// A lookup that resolved to nothing, read at `revision`.
    fn versioned_miss(revision: Option<ReferenceRevision>) -> CardLookup {
        CardLookup {
            revision,
            ..CardLookup::default()
        }
    }

    #[test]
    fn a_store_says_when_what_it_found_changed() {
        let mut titles = CardTitles::default();
        let r = "headway:dave/tone-grief-hour";
        let under = |parent: Option<&str>| CardLookup {
            title: Some("UT5".into()),
            outline: Some(Outline {
                parent: parent.map(str::to_owned),
                ..Outline::default()
            }),
            ..CardLookup::default()
        };
        assert!(titles.store(r, under(None), 0.0), "first lookup");
        assert!(!titles.store(r, under(None), 0.5), "same again");
        assert!(titles.store(r, under(Some("headway:dave/epic")), 1.0));
        assert_eq!(titles.parent(r), Some("headway:dave/epic"));
        assert!(!titles.store(r, under(Some("headway:dave/epic")), 2.0));
        assert!(
            !titles.store(
                r,
                CardLookup {
                    revision: rev(9, Some(9)),
                    ..under(Some("headway:dave/epic"))
                },
                3.0
            ),
            "a new revision alone changed nothing shown"
        );
        assert!(
            titles.store(r, CardLookup::titled("UT5"), 3.0),
            "lost its outline"
        );
        assert_eq!(titles.parent(r), None);
    }

    /// A card moved to another group, or its group renamed, is a change the
    /// caller regroups for; the group reads back as last stored.
    #[test]
    fn a_store_says_when_a_cards_group_changed() {
        let mut titles = CardTitles::default();
        let r = "headway:dave/tone-grief-hour";
        let on = |key: &str, label: &str| CardLookup {
            outline: Some(Outline {
                group: Some(OutlineGroup {
                    key: key.to_owned(),
                    label: label.to_owned(),
                    emoji: None,
                }),
                ..Outline::default()
            }),
            ..CardLookup::card("UT5")
        };
        titles.store(r, on("dave", "Dave"), 0.0);
        assert_eq!(titles.group(r).map(|g| g.label.as_str()), Some("Dave"));
        assert!(!titles.store(r, on("dave", "Dave"), 1.0), "same group");
        assert!(titles.store(r, on("dave", "Agent"), 2.0), "renamed");
        let decorated = on("dave", "Agent").with_group_emoji("🤖");
        assert!(titles.store(r, decorated, 2.5), "given an emoji");
        assert_eq!(
            titles.group(r).map(|g| g.header()).as_deref(),
            Some("🤖 Agent")
        );
        assert!(titles.store(r, on("ux", "UX"), 3.0), "moved boards");
        assert_eq!(titles.group(r).map(|g| g.key.as_str()), Some("ux"));
        titles.store(r, CardLookup::card("UT5"), 4.0);
        assert_eq!(titles.group(r), None, "a card in no group");
    }
}
