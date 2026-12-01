# The live rig can minimize or cover its window

A minimized or occluded window runs eframe's `logic`, not `ui`, and the rig
can't put its window there: testing it means xprop, an xterm and a timing loop.

- headway:notedeck/exile-defense-conduct — reproducing `nd` hanging behind a hidden window took a hand-rolled xprop/xterm script and two baseline builds; a `headway-live-rig hide|cover|show` would have made the before/after one command each
