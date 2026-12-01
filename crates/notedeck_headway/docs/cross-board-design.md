# Headway cross-board edges: one fold, per-card authority

Status: design (spike headway:headway/nut-uphold-donor). Not implemented.

## Motivation

Real work crosses boards. The HLS-video work spans damus-ios, damus-api and
notepush, and headway can't express it:

- `link`/`move-board` refuse ("a card's history is sealed to the board it was
  created on").
- `parent`, `block` and `relate` refuse ("card refs name different boards"),
  although `relate`'s help says "May cross boards".

The workaround, headway:damus-ios/unveil-asthma-plug, is an umbrella card whose
description is a hand-maintained index of `headway:<board>/<word-id>` refs.
Status in it drifts, and it gets none of the derived machinery: no rollup, no
work-order, no `ready`, no `next --in`. That is the same pain the subissues
design fixed for a single board (`subissues-design.md`).

The spike asked whether this needs a new concept: an "initiative" or "project"
container whose members are cards on any board. It doesn't. A project is an
epic whose subissues happen to sit on several boards. The whole feature reduces
to **making the existing edges work across boards**: parent, block and relate.
Container, `seq`, `ready` and `next --in` then work unchanged.

## Why it fails today

Cross-board edges worked before boards were sealed. `subissues-design.md` says
relations are "board-agnostic", and for plaintext boards they still are.
`fold_board` walks every event the author wrote into one `BoardReducer`, and
`finalize()` returns every board. Edges between those boards resolve because
both endpoints are in the same reducer.

Sealing split that apart. A shared board folds alone (`fold_shared_board`,
`crates/headway/src/event.rs`). It gathers only by its own coordinate and its
own card ids, and it trusts only rumors sealed under its own team key
(`team_sealed`). That trust is what lets the reducer run in `Authority::TeamKey`
mode, where any keyholder may amend any card. The mode is set once for the whole
reducer, so the reducer is only sound when it holds exactly one board's rumors.
Every cross-board edge therefore has an endpoint the fold can't see. The fold
drops edges it can't resolve (`current_blockers`/`current_related` doc comments),
and the CLI refuses them up front (`Command::selector_board`,
`crates/headway_cli/src/main.rs`).

## Design

### 1. Authority per card, not per fold

An overlay counts only if it is authorised by **the board that owns the card it
amends**:

- **Sealed card** (its kind-1621 issue is a rumor sealed under channel K): an
  overlay about it counts only if it is also a rumor sealed under K, or under
  another channel of the same board coordinate (a board can hold several
  channels after rotation; `teams::board_channel_pubkeys`).
- **Plaintext card**: the existing `Authority::Owner` rule applies, so the card
  author or the board owner may amend it.

`team_sealed` already reads the seal off a note (`rumor_receiver_pubkey`). The
change is that `parse` keeps it on each parsed event, and the reducer compares it
against the seal of the card's issue at resolve time, instead of trusting the
whole walk. Every overlay already names exactly one card (`d`/`e` = the card),
so "the card it amends" is always defined:

| overlay | the card it amends | authorised by that card's board |
| --- | --- | --- |
| relation (30621) | the child | child's board |
| blockers (30624) | the blocked card | blocked card's board |
| related (30625) | the endpoint in `d` | that endpoint's board |
| sequence (30622) | the sequenced card | that card's board |
| placement (30620) | the placed card on that board | the board in its `d` |

This closes the hole a naive merge would open: a member of board A can't seal
an edit under A's key that rewrites a card on board B.

### 2. One fold over every readable board

Fold every board the reader can read into **one** reducer:

- the author-scoped fold of their own plaintext boards (`fold_board`, as today);
- plus phase A and phase B of every joined shared board (`fold_shared_board`'s
  fan-out, as today), all into the same reducer instead of one reducer per board.

Phase B already gathers by card id. With all boards in one walk, an edge's two
endpoints are both present whenever the reader can read both boards. `ingest` is
commutative and idempotent, so feeding all of them into one reducer is sound.

Cost: the GUI already keeps every readable board folded
(`BoardCache::all_boards` plus `poll_shared`, `crates/notedeck_headway/src/lib.rs`),
so the work is already being done. It just lands in N reducers instead of one.
A full `nd headway show --all --json` (33 boards, 3,272 live cards, every card's
description and comments serialised) takes about 1.2 s end to end. A
single-board command, which already does a full author fold, takes about 0.09 s.
Measure the merged fold with puffin before landing it, and keep
`crates/notedeck_columns/tests/frame_alloc.rs` green.

### 3. Lift the refusals

`parent`, `block`, `relate` (and their inverses) resolve each ref on its own
board, then write the edge **on the card it amends**, sealed into that card's
board channel (table above):

- `parent <api-card> <ios-epic>` writes the relation on the API card, sealed
  into damus-api. The writer needs damus-api's key; they already need it to edit
  that card.
- `block <ios-gate> --on <api-card>` writes the blocker set on the iOS gate,
  sealed into damus-ios.
- `relate` writes on the first card's board. Its help ("May cross boards")
  becomes true. No separate bug card is needed.

`selector_board`'s same-board rule goes away for these commands. `link` and
`move-board` stay refused (see below).

### 4. Show where a card lives

Once edges cross boards, a chip, subissue row, blocker or related row can name a
card on another board. Render its board slug when it differs from the board
being viewed, e.g. `damus-api/velvet-hat-struggle` (CLI) or a muted
`damus-api ·` prefix on the chip (GUI). `locate_card_in_boards` already returns
the card's `board_id`, so this is a comparison, not new resolution. Clicking
opens the card on its own board.

## What a reader sees

The design doesn't change what a reader can decrypt. It only joins what they
already can.

- **Reads both boards**: the edge resolves fully. Subissue rollup, `seq`,
  `ready` and `next --in` span boards with no further change. `next --in
  unveil-asthma-plug` yields the ready leaves of both the iOS epic and the API
  epic, in work-order.
- **Reads only the parent's board**: the relation lives on the child's board,
  so they don't see the child at all. The parent shows fewer subissues. This is
  inherent: the child's existence is sealed to its board.
- **Reads only the blocked card's board**: the blocker set names an id they
  can't resolve. Today such edges are dropped, which would make the card look
  unblocked. Instead, keep the edge as **unresolved** and count it as blocking,
  so `ready` stays conservative. Render it as `blocked by a card on a board you
  can't read`.
- **Reads only one end of a relate**: the edge shows on the side whose board
  stores it, as an unresolved "see also" with its hex id. It never affects
  `ready`.

Archived and deleted cards are unchanged from the single-board rules. Archived
counts as done or cleared (`SubissueView`), and deleted disappears from its
parent's list. A card whose board is unshared from the reader drops out of their
fold and behaves as unreadable.

Privacy: an edge stored on board A names a card id on board B, so A's readers
learn that the id exists. They learn no title or content. That is the same
exposure `related` and `blockers` already accept.

## Projects and initiatives

No new noun is needed. A **project** is an epic whose subissues sit on several
boards; unveil-asthma-plug becomes one by parenting the damus-api epic
(headway:damus-api/tonight-retire-risk) under it. An **initiative**, in Linear's
sense of a group of projects, is a card whose children are project epics. It
nests for free, because subissues already nest. A label (`project`) is enough if
we want to filter for them.

## Out of scope

- **`link` / `move-board` across sealed boards.** These place a card's *issue*
  onto another board, which means re-sealing the issue into another channel and
  gathering by placement. That is the schema change in
  headway:headway/series-high-praise. Edges don't move issues, so they don't
  need it.
- **Writing an edge without the amended card's board key.** You can't parent
  someone else's card into your epic unless you can edit that card. That matches
  the single-board rule.

## Rejected alternatives

- **A project container holding a list of refs** (a new snapshot kind on the
  project card, resolved by each reader). It works without touching the fold,
  but it adds a noun, a kind and two verbs. It also loses backlinks: the member's
  board never learns it is in a project. And it duplicates subissues with a
  parent-side list, which `subissues-design.md` rejected for losing concurrent
  appends.
- **A project as its own board, with `link`ed cards.** Blocked by sealing
  (`target_can_read_card`); it needs series-high-praise.
- **Merging boards into one reducer under `TeamKey`.** Lets any board's members
  rewrite any other board's cards. Per-card authority (section 1) is what makes
  the merge safe.
- **Replicating or mirroring member state into the parent's board.** That is a
  sync layer, and it goes stale.

## Phased plan

Each phase stands alone and can land and be reverted independently.

1. **Per-card seal authority.** `parse` keeps the rumor's receiver key; the
   reducer authorises each overlay against its card's issue seal (or the owner
   rule for plaintext). Behaviour is unchanged for today's single-board folds.
   Tests: a member of board A forging an overlay on a B card is dropped in a
   merged walk; rotation channels of one board still count.
2. **One fold.** `BoardCache` and the tools/CLI fold own boards plus every
   joined shared board into one reducer. Keep `reduce_delta`. Measure with
   puffin and keep the frame-alloc ratchet green.
3. **Cross-board parent, block, relate.** Drop the `selector_board` refusal;
   resolve each ref on its own board; write the edge sealed into the amended
   card's board. Keep unresolved blockers as blocking. Fix the `relate` help.
4. **Board-qualified refs.** CLI rows and GUI chips show the board slug for
   cards on another board, and a click opens them there.
5. **Dogfood.** Parent tonight-retire-risk under unveil-asthma-plug, add the
   real cross-board gates as `block` edges, and trim the description index to
   prose. This is the acceptance test.
