# One kittest harness builder that installs notedeck's fonts

A snapshot drawing a glyph egui's fonts lack panics on its first pass unless it
installs notedeck's fonts there and skips drawing, a guard each suite copies.

- headway:dave/among-unusual-hazard — ~4 min: two docker snapshot runs panicked on "No glyph for ↑"; setup_fonts after build was too late, so copied widget_tests' cumulative_pass_nr() == 0 guard into the render closure
- headway:notedeck/ice-basket-taxi — ~2 min: the keys.rs unit harness drew the issue list for the first time and panicked on "No glyph for ←"; added `notedeck::fonts::setup_fonts` to `list_harness` by hand
- headway:notedeck/invite-rubber-mind — ~2 min: notedeck_testing's own text-lookup unit harness panicked "No glyph for B" (a bare `Harness::new_ui` has no fonts at all), and setup_fonts after build did not help; copied the pass-0 guard a third time
- headway:notedeck/gift-drill-coin — 35 bare snapshot harnesses drew on egui's gray style; kittest takes no context before its first frame (only eframe gets one), so `with_notedeck_style` installs notedeck's style after build and runs again, and slash_popup still keeps its pass-0 font guard; finding the bare ones took a throwaway scanner over every harness site
- headway:headway/maze-exclude-edit — ~2 min: two bare Dave session-list harnesses panicked "No glyph for 🤖" once a board group carried an emoji (egui's NotoEmoji-Regular subset lacks it); wrapped both in `with_notedeck_style` by hand
