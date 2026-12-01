//! Small shared formatting helpers for rendering comment threads, used by both
//! the text the headway tools render for `nd headway` and the egui board
//! (`notedeck_headway`) so the two present authors and timestamps identically.

use nostrdb_net::Pubkey;

/// A short, recognisable stand-in for a comment author: the first 12 hex chars
/// of their pubkey. There's no profile lookup at this layer, so this is just a
/// stable handle.
pub fn short_author(author: &[u8; 32]) -> String {
    Pubkey::new(*author).hex().chars().take(12).collect()
}

thread_local! {
    /// When set, [`rel_time`] measures against this instant instead of the
    /// wall clock. See [`freeze_now`].
    static FROZEN_NOW: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Freeze [`rel_time`]'s idea of "now" for the current thread. Snapshot tests
/// pin it to the same instant they seed the board with, so relative times
/// render identically on every run; the egui test harness drives the app on
/// the test's own thread, so freezing there covers everything it draws.
pub fn freeze_now(now: u64) {
    FROZEN_NOW.set(Some(now));
}

/// The calendar day due dates are measured against: this host's local day,
/// or, under [`freeze_now`], the UTC day of the frozen instant, so a snapshot
/// marks the same cards overdue on every host whatever its timezone.
pub fn today() -> crate::event::Date {
    match FROZEN_NOW.get() {
        Some(now) => crate::event::Date::of_unix_utc(now),
        None => crate::event::Date::today_local(),
    }
}

/// Now, in unix seconds: the wall clock, or under [`freeze_now`] the frozen
/// instant. What [`rel_time`] measures against, and what the store stamps a
/// write with, so a frozen thread writes and renders on one clock.
pub fn now() -> u64 {
    FROZEN_NOW.get().unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    })
}

/// A coarse "x ago" rendering of a unix timestamp for the comment thread.
pub fn rel_time(created_at: u64) -> String {
    let secs = now().saturating_sub(created_at);
    match secs {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86399 => format!("{}h ago", secs / 3600),
        86400..=604_799 => format!("{}d ago", secs / 86400),
        _ => format!("{}w ago", secs / 604_800),
    }
}
