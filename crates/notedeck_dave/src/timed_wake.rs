//! Waking Dave at a set time when nothing else will.

use std::time::Instant;

/// One wake of the host scheduled for a set time, so work that becomes due
/// later (a snapshot held back by its interval, a publish's commit deadline)
/// runs even if no input or note wakes Dave first.
///
/// The wake comes from a sleeping thread rather than a repaint request,
/// because the headless host has no egui context to ask. Holds when the
/// pending wake fires, so a burst of requests spawns one thread.
#[derive(Debug, Default)]
pub(crate) struct TimedWake {
    /// When the wake already scheduled fires, if one is.
    at: Option<Instant>,
}

impl TimedWake {
    /// Wake Dave at `at`, unless a wake already scheduled fires by then.
    /// `name` names the sleeping thread. A time already past schedules
    /// nothing: the caller is awake now, and a thread per frame for a deadline
    /// it couldn't act on would spin.
    pub fn schedule(&mut self, waker: &notedeck::Waker, at: Instant, name: &str) {
        let now = Instant::now();
        if at <= now
            || self
                .at
                .is_some_and(|pending| pending > now && pending <= at)
        {
            return;
        }
        self.at = Some(at);
        let sleep = at.saturating_duration_since(now);
        let waker = waker.clone();
        let spawned = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                std::thread::sleep(sleep);
                waker.wake();
            });
        if let Err(err) = spawned {
            tracing::warn!("failed to schedule a {name} wake: {err}");
            self.at = None;
        }
    }
}
