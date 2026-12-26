#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::{Duration, Instant};

use super::*;

/// Default keyframe cooldown exercised across throttle boundary tests.
const COOLDOWN_MS: u64 = 250;

#[test]
fn pli_throttler_enforces_exact_interval_boundary_and_reset() {
    let interval = Duration::from_millis(COOLDOWN_MS);
    let mut throttler = PliThrottler::new(interval);
    assert_eq!(throttler.min_interval(), interval);

    let t0 = Instant::now();
    // First call fires immediately.
    assert!(throttler.should_fire(t0));
    // Same instant and 1ms before interval are suppressed.
    assert!(!throttler.should_fire(t0));
    assert!(!throttler.should_fire(t0 + Duration::from_millis(COOLDOWN_MS - 1)));
    // Exact interval boundary fires.
    let t1 = t0 + interval;
    assert!(throttler.should_fire(t1));
    // Suppressed again right after t1.
    assert!(!throttler.should_fire(t1 + Duration::from_millis(10)));
    // Reset allows immediate firing again.
    throttler.reset();
    assert!(throttler.should_fire(t1 + Duration::from_millis(10)));
}
