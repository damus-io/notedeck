# One BoardView builder for tests

Tests across three crates build `BoardView` as a struct literal, so a new field
breaks every one of them and each has to be patched by hand or by script.

- headway:headway/neutral-cruel-public — adding `BoardView::deleted` broke 8 hand-built test literals in 8 files (headway, headway_cli, notedeck_headway); wrote a throwaway script that read rustc's E0063 locations and inserted `deleted: false`
- headway:headway/pilot-mind-secret — wrote two more 20-field `CardView` literals plus `BoardView`/`ColumnView` fixtures (query.rs, list.rs) copied from grep.rs/traversal.rs; a shared `CardView`/`BoardView` test builder in headway would have been one line each
- headway:cashflow/right-gain-gym — ~2 min: a 21-field `CardView` literal in `cashflow::board_progress` tests just to hand `completed_at` an activity list
- headway:personal/narrow-bargain-rapid — wrote `ReviewView` and `ReviewSourceView` literals in two test modules (review.rs, review_walk.rs) to hand a walk test a record with and without sources; a review-record builder beside the CardView one would have been a line each
- headway:notedeck/year-circle-release — wrote a fifth 21-field `CardView` literal plus a `BoardView`/`ColumnView` and a `ReviewView` in `headway::render` tests to pin the text `headway show` and `nd headway show` share
- headway:dave/bar-inject-train — ~2 min: a sixth 21-field `CardView` literal plus a two-column `BoardView` in `notedeck_dave::spec_triggers` tests, just to hand `due_reviews` labels and due dates
- headway:ux-feedback/shadow-camera-vendor — ~3 min: `CardView::description_attachments` broke 13 hand-built `CardView` literals in 4 crates (headway, cashflow, notedeck_headway, notedeck_dave); patched by a throwaway script keyed off rustc's E0063 lines
- headway:headway/maze-exclude-edit — ~2 min: `BoardView::emoji` broke 17 hand-built `BoardView` literals in 2 crates (headway, notedeck_headway) plus 6 `BoardSummary` ones; patched by a throwaway script keyed off rustc's E0063 lines
