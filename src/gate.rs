//! How busy the incoming searches are right now. The background walks check this between their items and step aside while a search is being answered, so an answer is never queued behind a walk that is mid-page.

use std::sync::atomic::{AtomicUsize, Ordering};

static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Called when a search starts being answered.
pub fn search_started() {
    IN_FLIGHT.fetch_add(1, Ordering::Relaxed);
}

/// Called when a search stops being answered.
pub fn search_finished() {
    IN_FLIGHT.fetch_sub(1, Ordering::Relaxed);
}

/// True while at least one search is being answered.
pub fn search_in_flight() -> bool {
    IN_FLIGHT.load(Ordering::Relaxed) > 0
}

/// Counts down when dropped, whatever way the request ends.
pub struct SearchGuard;

impl SearchGuard {
    pub fn new() -> Self {
        search_started();
        SearchGuard
    }
}

impl Drop for SearchGuard {
    fn drop(&mut self) {
        search_finished();
    }
}
