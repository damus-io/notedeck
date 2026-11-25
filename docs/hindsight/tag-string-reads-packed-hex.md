# A tag's string reader reads packed hex back

nostrdb packs a 64-hex tag value into an id `Tag::get_str` can't read, so each
reader of free-form tag values must know to fall back to `get_id`.

- headway:dave/worth-poet-fiction — a spec record whose trigger `from` named a hex pubkey (what the nostr sources emit) failed to load; found by a round-trip experiment, fixed with `owned_value` in agent_spec/record.rs
