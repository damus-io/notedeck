//! NIP-84 highlights (kind 9802): a passage someone picked out of a source —
//! a nostr note, a long-form article, or a web page — optionally with the
//! text around it and a comment of their own.
//!
//! [`Highlight`] is a borrowed view over a kind-9802 [`Note`]: every field is a
//! slice of the note's content or tags, so reading one parses and copies
//! nothing and is cheap enough to do every frame.
//!
//! The tags it reads, per NIP-84:
//!
//! - `content` — the highlighted text itself.
//! - `["context", "<surrounding text>"]` — the passage the highlight sits in.
//! - `["comment", "<text>"]` — a *quote highlight*'s comment on the passage.
//! - `["e", <id>]` / `["a", "<kind>:<pubkey>:<d>"]` — a nostr source event.
//! - `["r", "<url>"]` — a web source. An `r` (or `e`/`a`) marked `mention`
//!   is something the comment mentions, not the highlight's source.
//!
//! Boris, a NIP-84 reader, opens a highlight's source with the highlights on
//! it. [`Highlight::boris_native_url`] links into the native macOS app (its
//! `boris://` scheme) and [`Highlight::boris_url`] into the web app
//! ([read.withboris.com](https://read.withboris.com)); both use the web app's
//! routes, so one source has the same path in either.

use nostrdb::{Note, Tag};

/// The event kind of a NIP-84 highlight.
pub const HIGHLIGHT_KIND: u32 = 9802;

/// The event kind of a NIP-23 long-form article, the nostr source Boris reads.
const ARTICLE_KIND: u64 = 30023;

/// Where the Boris web reader is served.
const BORIS_ORIGIN: &str = "https://read.withboris.com";

/// The URL scheme the native Boris app claims.
const BORIS_SCHEME: &str = "boris";

/// Whether `note` is a NIP-84 highlight.
pub fn is_highlight(note: &Note) -> bool {
    note.kind() == HIGHLIGHT_KIND
}

/// A borrowed, zero-copy view of a NIP-84 highlight note. Build one with
/// [`Highlight::from_note`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Highlight<'a> {
    /// The highlighted passage (the note's `content`).
    pub text: &'a str,
    /// The surrounding text the passage was taken from, if tagged.
    pub context: Option<&'a str>,
    /// The highlighter's own comment on the passage (a quote highlight).
    pub comment: Option<&'a str>,
    /// Where the passage came from, if tagged.
    pub source: Option<HighlightSource<'a>>,
}

/// Where a highlighted passage came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HighlightSource<'a> {
    /// A specific nostr event, by id (an `e` tag).
    Event(&'a [u8; 32]),
    /// An addressable nostr event (an `a` tag), most often a kind-30023
    /// long-form article.
    Address(HighlightAddress<'a>),
    /// A web page (an `r` tag).
    Url(&'a str),
}

/// The coordinate of an addressable source event: `<kind>:<pubkey>:<d>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HighlightAddress<'a> {
    /// The source event's kind (30023 for a long-form article).
    pub kind: u64,
    /// The source event's author, as the tag wrote it (64 hex chars).
    pub author_hex: &'a str,
    /// The source event's `d` identifier.
    pub identifier: &'a str,
}

impl<'a> HighlightAddress<'a> {
    /// Parse an `a` tag value, `<kind>:<pubkey-hex>:<d-identifier>`. The
    /// identifier may itself contain `:`, so only the first two split.
    pub fn parse(value: &'a str) -> Option<Self> {
        let mut parts = value.splitn(3, ':');
        let kind = parts.next()?.parse().ok()?;
        let author_hex = parts.next()?;
        let identifier = parts.next()?;
        if author_hex.len() != 64 || !author_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(Self {
            kind,
            author_hex,
            identifier,
        })
    }

    /// This coordinate as a bech32 `naddr`, or `None` if its author isn't a
    /// valid pubkey.
    pub fn naddr(&self) -> Option<String> {
        use nostr::nips::nip19::ToBech32;
        let author = nostr::PublicKey::from_hex(self.author_hex).ok()?;
        let kind = nostr::Kind::from(u16::try_from(self.kind).ok()?);
        nostr::nips::nip01::Coordinate::new(kind, author)
            .identifier(self.identifier)
            .to_bech32()
            .ok()
    }

    /// The source author's pubkey bytes, decoded from [`author_hex`](Self::author_hex).
    pub fn author(&self) -> Option<[u8; 32]> {
        let mut out = [0u8; 32];
        hex::decode_to_slice(self.author_hex, &mut out).ok()?;
        Some(out)
    }
}

/// The highlighted passage located inside its [`Highlight::context`]: the
/// text before it and the text after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextSpan<'a> {
    /// The context text leading up to the passage.
    pub before: &'a str,
    /// The context text following the passage.
    pub after: &'a str,
}

impl<'a> Highlight<'a> {
    /// Read `note` as a highlight. `None` if it isn't kind 9802.
    #[profiling::function]
    pub fn from_note(note: &Note<'a>) -> Option<Self> {
        if !is_highlight(note) {
            return None;
        }

        let mut context = None;
        let mut comment = None;
        let mut event_source = None;
        let mut url_source = None;

        for tag in note.tags() {
            if tag.count() < 2 {
                continue;
            }
            let is_mention = tag_marker(&tag) == Some("mention");
            match tag.get_str(0) {
                Some("context") => context = context.or_else(|| non_empty(tag.get_str(1))),
                Some("comment") => comment = comment.or_else(|| non_empty(tag.get_str(1))),
                Some("e") if !is_mention && event_source.is_none() => {
                    event_source = tag.get_id(1).map(HighlightSource::Event);
                }
                Some("a") if !is_mention && event_source.is_none() => {
                    event_source = tag
                        .get_str(1)
                        .and_then(HighlightAddress::parse)
                        .map(HighlightSource::Address);
                }
                Some("r") if !is_mention && url_source.is_none() => {
                    url_source = non_empty(tag.get_str(1)).map(HighlightSource::Url);
                }
                _ => {}
            }
        }

        Some(Self {
            text: note.content(),
            context,
            comment,
            // A nostr source is the more specific one when both are tagged.
            source: event_source.or(url_source),
        })
    }

    /// Whether Boris can open this highlight's source: a web page or a
    /// long-form article, not another nostr event. Allocation-free, so the
    /// UI can ask every frame.
    pub fn opens_in_boris(&self) -> bool {
        match self.source {
            Some(HighlightSource::Url(_)) => true,
            Some(HighlightSource::Address(address)) => address.kind == ARTICLE_KIND,
            Some(HighlightSource::Event(_)) | None => false,
        }
    }

    /// The web Boris page for the source, `https://read.withboris.com/<route>`
    /// (see [`boris_route`](Self::boris_route)); `None` when Boris can't open
    /// it. Allocates: build it on the click, not per frame.
    pub fn boris_url(&self) -> Option<String> {
        Some(format!("{BORIS_ORIGIN}/{}", self.boris_route()?))
    }

    /// The native Boris app's link for the source,
    /// `boris://<route>?highlight=<hex id>`: the web route plus this
    /// highlight's id, so the app can scroll to it. `None` when Boris can't
    /// open it. Allocates, like [`boris_url`](Self::boris_url).
    pub fn boris_native_url(&self, highlight_id: &[u8; 32]) -> Option<String> {
        Some(format!(
            "{BORIS_SCHEME}://{}?highlight={}",
            self.boris_route()?,
            hex::encode(highlight_id)
        ))
    }

    /// The source's route in Boris, shared by the web and native links:
    /// `r/<encodeURIComponent(url)>` for a web page, `a/<naddr>` for a
    /// long-form article.
    fn boris_route(&self) -> Option<String> {
        match self.source? {
            HighlightSource::Url(url) => Some(format!("r/{}", urlencoding::encode(url))),
            HighlightSource::Address(address) if address.kind == ARTICLE_KIND => {
                Some(format!("a/{}", address.naddr()?))
            }
            HighlightSource::Address(_) | HighlightSource::Event(_) => None,
        }
    }

    /// Where the passage sits in its context, when the context is tagged,
    /// actually contains the passage, and says more than the passage alone.
    pub fn context_span(&self) -> Option<ContextSpan<'a>> {
        let context = self.context?;
        if self.text.is_empty() || context.len() <= self.text.len() {
            return None;
        }
        let start = context.find(self.text)?;
        Some(ContextSpan {
            before: &context[..start],
            after: &context[start + self.text.len()..],
        })
    }
}

/// The marker a tag carries in its last slot (`source`, `mention`, …), for the
/// `e`/`a`/`r` shapes NIP-84 uses: `[name, value, relay?, marker?]`.
fn tag_marker<'t>(tag: &Tag<'t>) -> Option<&'t str> {
    if tag.count() < 3 {
        return None;
    }
    let last = tag.get_str(tag.count() - 1)?;
    matches!(last, "source" | "mention" | "author" | "editor").then_some(last)
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempNdb;
    use nostrdb::{Ndb, NoteBuilder, Transaction};

    const SECRET: [u8; 32] = [7; 32];
    const SOURCE_ID: [u8; 32] = [0xab; 32];
    const AUTHOR_HEX: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    fn highlight_builder(text: &str) -> NoteBuilder<'_> {
        NoteBuilder::new().kind(HIGHLIGHT_KIND).content(text)
    }

    /// Sign `builder`, ingest it, and hand `check` the note as nostrdb
    /// stores it — the shape every renderer reads — once it is queryable.
    fn with_ingested(builder: NoteBuilder<'_>, check: impl FnOnce(&Note)) {
        let TempNdb { dir: _tmp, ndb } = TempNdb::new();
        let note = builder.sign(&SECRET).build().expect("note");
        let id = *note.id();
        ndb.process_client_event(&note.json().expect("json"))
            .expect("ingest");
        let stored = wait_for_note(&ndb, &id);
        let txn = Transaction::new(&ndb).expect("txn");
        let note = ndb.get_note_by_key(&txn, stored).expect("stored note");
        check(&note);
    }

    /// Ingest is asynchronous: poll until the note lands.
    fn wait_for_note(ndb: &Ndb, id: &[u8; 32]) -> nostrdb::NoteKey {
        for _ in 0..200 {
            let txn = Transaction::new(ndb).expect("txn");
            if let Ok(key) = ndb.get_notekey_by_id(&txn, id) {
                return key;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("note never became queryable");
    }

    #[test]
    fn non_highlight_kinds_are_not_read() {
        with_ingested(NoteBuilder::new().kind(1).content("hello"), |note| {
            assert_eq!(Highlight::from_note(note), None);
        });
    }

    #[test]
    fn reads_text_context_comment_and_url_source() {
        let builder = highlight_builder("the passage")
            .start_tag()
            .tag_str("context")
            .tag_str("before the passage after")
            .start_tag()
            .tag_str("comment")
            .tag_str("so true")
            .start_tag()
            .tag_str("r")
            .tag_str("https://example.com/post");

        with_ingested(builder, |note| {
            let h = Highlight::from_note(note).expect("highlight");
            assert_eq!(h.text, "the passage");
            assert_eq!(h.context, Some("before the passage after"));
            assert_eq!(h.comment, Some("so true"));
            assert_eq!(
                h.source,
                Some(HighlightSource::Url("https://example.com/post"))
            );
            assert_eq!(
                h.context_span(),
                Some(ContextSpan {
                    before: "before ",
                    after: " after",
                })
            );
        });
    }

    /// A nostr source wins over a URL, and a `mention`-marked tag (something
    /// the comment cites) is never taken as the source.
    #[test]
    fn prefers_nostr_source_and_skips_mentions() {
        let builder = highlight_builder("x")
            .start_tag()
            .tag_str("r")
            .tag_str("https://mentioned.example")
            .tag_str("mention")
            .start_tag()
            .tag_str("r")
            .tag_str("https://source.example")
            .start_tag()
            .tag_str("e")
            .tag_id(&SOURCE_ID);

        with_ingested(builder, |note| {
            let h = Highlight::from_note(note).expect("highlight");
            assert_eq!(h.source, Some(HighlightSource::Event(&SOURCE_ID)));
        });
    }

    /// With only a `mention`-marked URL, there is no source at all.
    #[test]
    fn a_mentioned_url_alone_is_not_a_source() {
        let builder = highlight_builder("x")
            .start_tag()
            .tag_str("r")
            .tag_str("https://mentioned.example")
            .tag_str("mention");

        with_ingested(builder, |note| {
            let h = Highlight::from_note(note).expect("highlight");
            assert_eq!(h.source, None);
        });
    }

    #[test]
    fn reads_article_address_source() {
        let a = format!("30023:{AUTHOR_HEX}:my:article");
        let builder = highlight_builder("x").start_tag().tag_str("a").tag_str(&a);

        with_ingested(builder, |note| {
            let h = Highlight::from_note(note).expect("highlight");
            let Some(HighlightSource::Address(addr)) = h.source else {
                panic!("expected an address source, got {:?}", h.source);
            };
            assert_eq!(addr.kind, 30023);
            assert_eq!(addr.identifier, "my:article");
            assert_eq!(addr.author(), Some([0x11; 32]));
        });
    }

    #[test]
    fn rejects_malformed_addresses() {
        assert_eq!(HighlightAddress::parse("30023:nothex:d"), None);
        assert_eq!(
            HighlightAddress::parse(&format!("kind:{AUTHOR_HEX}:d")),
            None
        );
        assert_eq!(HighlightAddress::parse(AUTHOR_HEX), None);
    }

    /// A web source opens on Boris's `/r/` route with the URL encoded as one
    /// path segment, as Boris's own `encodeURIComponent` link does.
    #[test]
    fn boris_opens_a_web_source_by_its_encoded_url() {
        let h = Highlight {
            text: "x",
            context: None,
            comment: None,
            source: Some(HighlightSource::Url("https://example.com/a b?c=d&e")),
        };
        assert!(h.opens_in_boris());
        assert_eq!(
            h.boris_url().as_deref(),
            Some("https://read.withboris.com/r/https%3A%2F%2Fexample.com%2Fa%20b%3Fc%3Dd%26e")
        );
    }

    /// The native link uses the web route under `boris://`, with the
    /// highlight's id so the app can scroll to it.
    #[test]
    fn boris_native_link_mirrors_the_web_route() {
        let h = Highlight {
            text: "x",
            context: None,
            comment: None,
            source: Some(HighlightSource::Url("https://example.com/a b")),
        };
        let id = [0xcd; 32];
        assert_eq!(
            h.boris_native_url(&id).as_deref(),
            Some(
                "boris://r/https%3A%2F%2Fexample.com%2Fa%20b?highlight=\
                 cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd"
            )
        );
        let note = Highlight {
            source: Some(HighlightSource::Event(&SOURCE_ID)),
            ..h
        };
        assert_eq!(note.boris_native_url(&id), None);
    }

    /// An article opens on Boris's `/a/` route by its naddr, which decodes
    /// back to the tagged coordinate.
    #[test]
    fn boris_opens_an_article_source_by_its_naddr() {
        use nostr::nips::nip19::FromBech32;

        let author = nostr::Keys::generate().public_key();
        let h = Highlight {
            text: "x",
            context: None,
            comment: None,
            source: Some(HighlightSource::Address(HighlightAddress {
                kind: ARTICLE_KIND,
                author_hex: &author.to_hex(),
                identifier: "my-article",
            })),
        };
        assert!(h.opens_in_boris());

        let url = h.boris_url().expect("article link");
        let naddr = url
            .strip_prefix("https://read.withboris.com/a/")
            .expect("article route");
        let coord = nostr::nips::nip01::Coordinate::from_bech32(naddr).expect("naddr");
        assert_eq!(coord.kind.as_u16(), 30023);
        assert_eq!(coord.public_key, author);
        assert_eq!(coord.identifier, "my-article");
    }

    /// Boris has no page for a plain nostr note or a non-article address.
    #[test]
    fn boris_has_no_page_for_other_sources() {
        let note = Highlight {
            text: "x",
            context: None,
            comment: None,
            source: Some(HighlightSource::Event(&SOURCE_ID)),
        };
        let other_address = Highlight {
            source: Some(HighlightSource::Address(HighlightAddress {
                kind: 30402,
                author_hex: AUTHOR_HEX,
                identifier: "listing",
            })),
            ..note
        };
        for h in [
            note,
            other_address,
            Highlight {
                source: None,
                ..note
            },
        ] {
            assert!(!h.opens_in_boris());
            assert_eq!(h.boris_url(), None);
        }
    }

    /// No span when the context doesn't contain the passage or adds nothing.
    #[test]
    fn context_span_needs_a_containing_context() {
        let unrelated = Highlight {
            text: "passage",
            context: Some("something else entirely"),
            comment: None,
            source: None,
        };
        assert_eq!(unrelated.context_span(), None);

        let same = Highlight {
            context: Some("passage"),
            ..unrelated
        };
        assert_eq!(same.context_span(), None);
    }
}
