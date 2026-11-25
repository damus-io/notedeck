# A test host runs an app's event source into Dave's spawn

No test links an app's event source with Dave's trigger dispatch, so a
source's emit and Dave's spawn are tested in two halves.

- headway:dave/latin-lady-tobacco — the butler end to end stops at the butler trigger matching headway's emitted event (`notedeck_headway::events` tests); Dave's half is its own `card_due_event` fixture, so a drift in key or meta shape between them goes unseen
- headway:dave/worth-poet-fiction — nostr/dm with a `from` list and `per: chat` is tested to `Trigger::matches` only; that one session per conversation follows rests on spec_triggers' own fixture
