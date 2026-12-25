//! Fixed-window RPM state for one rate-limit identity.
//!
//! The count and window start live together behind a single per-key mutex, so
//! rollover, admission, recording, and snapshots observe one consistent
//! window. Rejected admission is a read-only decision: there is no increment
//! followed by a rollback that could land in the next window.

use std::time::{Duration, Instant};

#[derive(Debug)]
pub(crate) struct RpmWindow {
    count: u64,
    start: Instant,
}

impl RpmWindow {
    pub(crate) fn new(start: Instant) -> Self {
        Self { count: 0, start }
    }

    /// Start a fresh window when `window` has elapsed since `start`.
    ///
    /// Uses `>=` so the retry deadline and the admission boundary agree:
    /// `retry_after` is `None` exactly when a new admission can roll over.
    fn roll(&mut self, now: Instant, window: Duration) -> bool {
        if now.saturating_duration_since(self.start) >= window {
            self.count = 0;
            self.start = now;
            true
        } else {
            false
        }
    }

    /// Atomically roll over if expired, then admit only when the current
    /// window has capacity. A rejection never modifies the count.
    pub(crate) fn try_admit(&mut self, now: Instant, window: Duration, limit: u64) -> (bool, u64) {
        self.roll(now, window);
        if self.count < limit {
            self.count = self.count.saturating_add(1);
            (true, self.count)
        } else {
            (false, self.count)
        }
    }

    /// Check capacity without recording a request.
    pub(crate) fn is_admissible(&mut self, now: Instant, window: Duration, limit: u64) -> bool {
        self.roll(now, window);
        self.count < limit
    }

    /// Roll over an expired window before counting an explicitly recorded
    /// request, so the request belongs to the new window.
    pub(crate) fn record(&mut self, now: Instant, window: Duration) {
        self.roll(now, window);
        self.count = self.count.saturating_add(1);
    }

    /// Snapshot the count of the window active at `now`.
    pub(crate) fn count(&mut self, now: Instant, window: Duration) -> u64 {
        self.roll(now, window);
        self.count
    }

    /// Advisory time until the active window resets, derived from the same
    /// state as admission. This is read-only and never rolls the window.
    pub(crate) fn retry_after(
        &self,
        now: Instant,
        window: Duration,
        limit: u64,
    ) -> Option<Duration> {
        let elapsed = now.saturating_duration_since(self.start);
        let remaining = window.saturating_sub(elapsed);
        (self.count >= limit && !remaining.is_zero()).then_some(remaining)
    }

    pub(crate) fn is_expired(&self, now: Instant, window: Duration) -> bool {
        now.saturating_duration_since(self.start) >= window
    }

    #[cfg(test)]
    pub(crate) fn set_start(&mut self, start: Instant) {
        self.start = start;
    }

    #[cfg(test)]
    pub(crate) fn set_count(&mut self, count: u64) {
        self.count = count;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier, Mutex};

    const W: Duration = Duration::from_secs(60);

    #[test]
    fn record_on_expired_window_rolls_before_counting() {
        let t0 = Instant::now();
        let mut window = RpmWindow::new(t0);
        window.record(t0, W);
        assert_eq!(window.count(t0, W), 1);

        let later = t0 + W + Duration::from_secs(5);
        window.record(later, W);
        assert_eq!(
            window.count(later, W),
            1,
            "the record after rollover must belong to the new window"
        );
        assert_eq!(
            window.count(t0 + W + Duration::from_secs(6), W),
            1,
            "the new window starts at the rollover instant"
        );
        assert_eq!(window.count(t0 + W + W + Duration::from_secs(6), W), 0);
    }

    #[test]
    fn admission_and_retry_after_agree_on_exact_boundary() {
        let t0 = Instant::now();
        let mut window = RpmWindow::new(t0);
        assert_eq!(window.try_admit(t0, W, 1), (true, 1));

        let just_before = t0 + W - Duration::from_nanos(1);
        assert_eq!(
            window.retry_after(just_before, W, 1),
            Some(Duration::from_nanos(1))
        );
        assert_eq!(window.try_admit(just_before, W, 1), (false, 1));
        assert_eq!(window.count(just_before, W), 1);

        let boundary = t0 + W;
        assert_eq!(window.retry_after(boundary, W, 1), None);
        assert_eq!(window.try_admit(boundary, W, 1), (true, 1));
        assert_eq!(window.retry_after(boundary, W, 1), Some(W));
        assert_eq!(window.try_admit(boundary, W, 1), (false, 1));
    }

    #[test]
    fn rejected_admission_never_increments_or_underflows() {
        let t0 = Instant::now();
        let mut window = RpmWindow::new(t0);
        assert_eq!(window.try_admit(t0, W, 2), (true, 1));
        assert_eq!(window.try_admit(t0, W, 2), (true, 2));
        for _ in 0..10 {
            assert_eq!(window.try_admit(t0, W, 2), (false, 2));
        }
        assert_eq!(window.count(t0, W), 2);

        let mut zero = RpmWindow::new(t0);
        for now in [t0, t0 + W, t0 + W + Duration::from_secs(1)] {
            assert_eq!(zero.try_admit(now, W, 0), (false, 0));
            assert_eq!(zero.count(now, W), 0);
        }
    }

    #[test]
    fn record_and_admission_saturate_without_overflow() {
        let t0 = Instant::now();
        let mut window = RpmWindow::new(t0);
        window.set_count(u64::MAX - 1);
        window.record(t0, W);
        assert_eq!(window.count(t0, W), u64::MAX);
        window.record(t0, W);
        assert_eq!(window.count(t0, W), u64::MAX);
        assert_eq!(
            window.try_admit(t0, W, u64::from(u32::MAX)),
            (false, u64::MAX)
        );
        assert_eq!(window.count(t0, W), u64::MAX);
    }

    #[test]
    fn retry_after_is_read_only_and_expires_without_reset() {
        let t0 = Instant::now();
        let mut window = RpmWindow::new(t0);
        window.set_count(7);
        assert_eq!(
            window.retry_after(t0 + W + Duration::from_secs(5), W, 1),
            None
        );
        assert_eq!(
            window.count(t0, W),
            7,
            "snapshotting metadata must not reset the window"
        );
        // Inspect the old window before count() rolls it forward.
        assert!(!window.is_expired(t0 + W - Duration::from_nanos(1), W));
        assert!(window.is_expired(t0 + W, W));
        assert_eq!(window.count(t0 + W, W), 0);
        assert!(!window.is_expired(t0 + W, W));
        assert!(window.is_expired(t0 + W + W, W));
    }

    #[test]
    fn simultaneous_boundary_admission_never_over_admits_or_rolls_back() {
        let t0 = Instant::now();
        let before = t0 + W - Duration::from_millis(1);
        let boundary = t0 + W;
        for _ in 0..128 {
            let state = Arc::new(Mutex::new(RpmWindow::new(t0)));
            assert_eq!(state.lock().unwrap().try_admit(t0, W, 1), (true, 1));
            let barrier = Arc::new(Barrier::new(2));

            let old_window = {
                let state = Arc::clone(&state);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    state.lock().unwrap().try_admit(before, W, 1)
                })
            };
            let new_window = {
                let state = Arc::clone(&state);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    state.lock().unwrap().try_admit(boundary, W, 1)
                })
            };

            let old_window = old_window.join().unwrap();
            let new_window = new_window.join().unwrap();
            assert_eq!(old_window, (false, 1));
            assert_eq!(new_window, (true, 1));
            assert_eq!(state.lock().unwrap().count(boundary, W), 1);
        }
    }
}
