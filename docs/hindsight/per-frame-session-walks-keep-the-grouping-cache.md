# Per-frame session walks keep the grouping cache

Dave's per-frame `iter_mut` loops dirty the session list's grouping cache every
frame, so a regroup-only-on-change check is only ever seen in a unit test.

- headway:dave/dizzy-whisper-dust — ~4 min: built the status pass to regroup only on a status change, then found `Dave::settle_publishes` and the git-status poll in lib.rs walk `SessionManager::iter_mut` every frame and dirty the cache first; the restraint is proved only in `status_change_regroups_only_when_grouped_by_status`
