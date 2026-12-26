use std::time::{Duration, Instant};

/// Rate-limits Picture Loss Indication (PLI / keyframe) requests so a burst of
/// viewer requests cannot flood the hardware encoder with IDR frames.
#[derive(Debug, Clone)]
pub struct PliThrottler {
    min_interval: Duration,
    last_fired: Option<Instant>,
}

impl PliThrottler {
    pub const fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_fired: None,
        }
    }

    /// Returns `true` and records `now` if a keyframe request is permitted;
    /// returns `false` if another keyframe was fired within `min_interval`.
    pub fn should_fire(&mut self, now: Instant) -> bool {
        match self.last_fired {
            None => {
                self.last_fired = Some(now);
                true
            }
            Some(prev) if now.saturating_duration_since(prev) >= self.min_interval => {
                self.last_fired = Some(now);
                true
            }
            Some(_) => false,
        }
    }

    /// Reset throttle state (for example, when transitioning to a new session).
    pub const fn reset(&mut self) {
        self.last_fired = None;
    }

    pub const fn min_interval(&self) -> Duration {
        self.min_interval
    }
}

#[cfg(test)]
mod tests;
