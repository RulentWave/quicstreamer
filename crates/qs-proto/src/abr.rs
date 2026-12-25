use std::collections::HashMap;
use std::time::{Duration, Instant};

use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewerNetStats {
    /// Smoothed RTT in milliseconds, or `None` if no Pong sample has been measured yet.
    pub rtt_ms: Option<u32>,
    /// Combined loss in permille (0..=1000).
    pub loss_permille: u16,
    /// Reserved inter-arrival jitter telemetry (not currently used for rate cuts).
    pub jitter_ms: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbrConfig {
    pub min_kbps: u32,
    pub max_kbps: u32,
    pub start_kbps: u32,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AbrConfigError {
    #[error("min_kbps must be > 0")]
    ZeroMin,
    #[error("min_kbps ({min}) exceeds max_kbps ({max})")]
    MinGreaterThanMax { min: u32, max: u32 },
}

impl Default for AbrConfig {
    fn default() -> Self {
        Self {
            min_kbps: 1_500,
            max_kbps: 14_000,
            start_kbps: 6_000,
        }
    }
}

impl AbrConfig {
    pub fn new(min_kbps: u32, max_kbps: u32, start_kbps: u32) -> Result<Self, AbrConfigError> {
        if min_kbps == 0 {
            return Err(AbrConfigError::ZeroMin);
        }
        if min_kbps > max_kbps {
            return Err(AbrConfigError::MinGreaterThanMax {
                min: min_kbps,
                max: max_kbps,
            });
        }
        Ok(Self {
            min_kbps,
            max_kbps,
            start_kbps: start_kbps.clamp(min_kbps, max_kbps),
        })
    }
}

struct ViewerState {
    stats: ViewerNetStats,
    baseline_rtt_ms: Option<f64>,
    last_seen: Instant,
    stats_fresh: bool,
}

/// Multi-viewer AIMD adaptive bitrate controller targeting the slowest/congested
/// active viewer down to `config.min_kbps`.
pub struct AbrController {
    config: AbrConfig,
    target_kbps: u32,
    last_applied_kbps: u32,
    last_decrease: Option<Instant>,
    viewers: HashMap<u32, ViewerState>,
}

const VIEWER_STALE_TIMEOUT: Duration = Duration::from_secs(3);
const FRESH_INCREASE_WINDOW: Duration = Duration::from_millis(1_200);
const INCREASE_COOLDOWN: Duration = Duration::from_secs(2);
const LOSS_CONGESTION_PERMILLE: u16 = 30; // 3.0%
const LOSS_CLEAR_PERMILLE: u16 = 5; // 0.5%
const RTT_CONGESTION_DELTA_MS: f64 = 45.0;
const RTT_CLEAR_DELTA_MS: f64 = 20.0;
const DECREASE_FACTOR: f64 = 0.80;
const INCREASE_STEP_KBPS: u32 = 400;
const APPLY_HYSTERESIS_KBPS: u32 = 250;

impl AbrController {
    pub fn new(config: AbrConfig) -> Self {
        let min = config.min_kbps.max(1);
        let max = config.max_kbps.max(min);
        let clamped_start = config.start_kbps.clamp(min, max);
        Self {
            config: AbrConfig {
                min_kbps: min,
                max_kbps: max,
                start_kbps: clamped_start,
            },
            target_kbps: clamped_start,
            last_applied_kbps: clamped_start,
            last_decrease: None,
            viewers: HashMap::new(),
        }
    }

    pub fn current_kbps(&self) -> u32 {
        self.last_applied_kbps
    }

    pub fn update_viewer(&mut self, viewer_id: u32, stats: ViewerNetStats, now: Instant) {
        let entry = self.viewers.entry(viewer_id).or_insert(ViewerState {
            stats,
            baseline_rtt_ms: stats.rtt_ms.map(f64::from),
            last_seen: now,
            stats_fresh: true,
        });
        if let Some(rtt_u32) = stats.rtt_ms {
            let rtt = f64::from(rtt_u32);
            entry.baseline_rtt_ms = Some(match entry.baseline_rtt_ms {
                None => rtt,
                Some(b) if rtt < b => rtt,
                Some(b) => b + (rtt - b) * 0.01,
            });
        }
        entry.stats = stats;
        entry.last_seen = now;
        entry.stats_fresh = true;
    }

    pub fn remove_viewer(&mut self, viewer_id: u32) {
        self.viewers.remove(&viewer_id);
    }

    pub fn step(&mut self, now: Instant) -> Option<u32> {
        self.viewers
            .retain(|_, v| now.saturating_duration_since(v.last_seen) <= VIEWER_STALE_TIMEOUT);
        if self.viewers.is_empty() {
            return None;
        }

        // Only trigger a multiplicative decrease when a fresh congested sample arrived.
        let congested = self.viewers.values().any(|v| {
            if !v.stats_fresh {
                return false;
            }
            let rtt_congested = match (v.stats.rtt_ms, v.baseline_rtt_ms) {
                (Some(rtt), Some(base)) => f64::from(rtt) > base + RTT_CONGESTION_DELTA_MS,
                _ => false,
            };
            v.stats.loss_permille >= LOSS_CONGESTION_PERMILLE || rtt_congested
        });

        let any_fresh = self.viewers.values().any(|v| v.stats_fresh);
        let all_clear = any_fresh
            && self.viewers.values().all(|v| {
                let recently_seen =
                    now.saturating_duration_since(v.last_seen) <= FRESH_INCREASE_WINDOW;
                let rtt_clear = match (v.stats.rtt_ms, v.baseline_rtt_ms) {
                    (Some(rtt), Some(base)) => f64::from(rtt) <= base + RTT_CLEAR_DELTA_MS,
                    _ => true,
                };
                recently_seen && v.stats.loss_permille <= LOSS_CLEAR_PERMILLE && rtt_clear
            });

        for v in self.viewers.values_mut() {
            v.stats_fresh = false;
        }

        if congested {
            let floored = ((self.target_kbps as f64) * DECREASE_FACTOR).floor() as u32;
            let next = if floored == self.target_kbps && self.target_kbps > self.config.min_kbps {
                self.target_kbps - 1
            } else {
                floored
            };
            self.target_kbps = next.clamp(self.config.min_kbps, self.config.max_kbps);
            self.last_decrease = Some(now);
        } else if all_clear
            && self
                .last_decrease
                .is_none_or(|t| now.saturating_duration_since(t) >= INCREASE_COOLDOWN)
        {
            self.target_kbps = self
                .target_kbps
                .saturating_add(INCREASE_STEP_KBPS)
                .min(self.config.max_kbps);
        }

        let hit_boundary = (self.target_kbps == self.config.min_kbps
            || self.target_kbps == self.config.max_kbps)
            && self.target_kbps != self.last_applied_kbps;
        if self.target_kbps.abs_diff(self.last_applied_kbps) >= APPLY_HYSTERESIS_KBPS
            || hit_boundary
        {
            self.last_applied_kbps = self.target_kbps;
            return Some(self.target_kbps);
        }
        None
    }
}

/// Coalesces and rate-limits PLI keyframe requests across multiple viewers.
#[derive(Debug, Clone)]
pub struct PliThrottler {
    min_interval: Duration,
    new_viewer_interval: Duration,
    last_sent: Option<Instant>,
}

impl Default for PliThrottler {
    fn default() -> Self {
        Self::new(Duration::from_millis(350), Duration::from_millis(150))
    }
}

impl PliThrottler {
    pub fn new(min_interval: Duration, new_viewer_interval: Duration) -> Self {
        Self {
            min_interval,
            new_viewer_interval,
            last_sent: None,
        }
    }

    pub fn should_trigger(&mut self, now: Instant, is_new_viewer: bool) -> bool {
        let interval = if is_new_viewer {
            self.new_viewer_interval
        } else {
            self.min_interval
        };
        if let Some(last) = self.last_sent
            && now.saturating_duration_since(last) < interval
        {
            return false;
        }
        self.last_sent = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_abr_config_and_converges_at_low_bitrate() {
        assert_eq!(AbrConfig::new(0, 1000, 500), Err(AbrConfigError::ZeroMin));
        assert_eq!(
            AbrConfig::new(2000, 1000, 1500),
            Err(AbrConfigError::MinGreaterThanMax {
                min: 2000,
                max: 1000
            })
        );

        let mut abr = AbrController::new(AbrConfig::new(1, 10, 2).unwrap());
        let t0 = Instant::now();
        abr.update_viewer(
            1,
            ViewerNetStats {
                rtt_ms: Some(20),
                loss_permille: 50,
                jitter_ms: 1,
            },
            t0,
        );
        assert_eq!(abr.step(t0), Some(1));
        assert_eq!(abr.current_kbps(), 1);
    }

    #[test]
    fn ignores_unmeasured_none_rtt_and_does_not_repeat_cut_on_stale_sample() {
        let mut abr = AbrController::new(AbrConfig::new(1_500, 10_000, 6_000).unwrap());
        let t0 = Instant::now();

        // First report has unmeasured RTT (None); second reports steady 60ms RTT.
        abr.update_viewer(
            1,
            ViewerNetStats {
                rtt_ms: None,
                loss_permille: 0,
                jitter_ms: 0,
            },
            t0,
        );
        assert_eq!(abr.step(t0), Some(6_400));

        let t1 = t0 + Duration::from_millis(500);
        abr.update_viewer(
            1,
            ViewerNetStats {
                rtt_ms: Some(60),
                loss_permille: 0,
                jitter_ms: 1,
            },
            t1,
        );
        assert_eq!(abr.step(t1), Some(6_800));

        // A single congested sample causes at most ONE decrease across repeated steps.
        let t2 = t1 + Duration::from_millis(500);
        abr.update_viewer(
            1,
            ViewerNetStats {
                rtt_ms: Some(60),
                loss_permille: 50,
                jitter_ms: 2,
            },
            t2,
        );
        let first_cut = abr.step(t2);
        assert!(first_cut.is_some());
        assert_eq!(abr.step(t2 + Duration::from_millis(500)), None);
        assert_eq!(abr.step(t2 + Duration::from_millis(1000)), None);

        // A single healthy sample must NOT ramp bitrate upward across repeated silent steps.
        let t3 = t2 + Duration::from_secs(5);
        abr.update_viewer(
            1,
            ViewerNetStats {
                rtt_ms: Some(60),
                loss_permille: 0,
                jitter_ms: 1,
            },
            t3,
        );
        assert!(abr.step(t3).is_some());
        assert_eq!(abr.step(t3 + Duration::from_millis(500)), None);
        assert_eq!(abr.step(t3 + Duration::from_millis(1000)), None);
    }

    #[test]
    fn aimd_decreases_on_loss_and_respects_floor_and_cap() {
        let cfg = AbrConfig::new(1_500, 10_000, 6_000).unwrap();
        let mut abr = AbrController::new(cfg);
        let t0 = Instant::now();

        abr.update_viewer(
            1,
            ViewerNetStats {
                rtt_ms: Some(25),
                loss_permille: 50,
                jitter_ms: 4,
            },
            t0,
        );
        abr.update_viewer(
            2,
            ViewerNetStats {
                rtt_ms: Some(20),
                loss_permille: 0,
                jitter_ms: 1,
            },
            t0,
        );
        assert_eq!(abr.step(t0), Some(4_800));

        for i in 1..20 {
            let t = t0 + Duration::from_millis(500 * i);
            abr.update_viewer(
                1,
                ViewerNetStats {
                    rtt_ms: Some(120),
                    loss_permille: 100,
                    jitter_ms: 10,
                },
                t,
            );
            let _ = abr.step(t);
        }
        assert_eq!(abr.current_kbps(), 1_500);

        let t_clear = t0 + Duration::from_secs(15);
        abr.update_viewer(
            1,
            ViewerNetStats {
                rtt_ms: Some(20),
                loss_permille: 0,
                jitter_ms: 1,
            },
            t_clear,
        );
        abr.update_viewer(
            2,
            ViewerNetStats {
                rtt_ms: Some(20),
                loss_permille: 0,
                jitter_ms: 1,
            },
            t_clear,
        );
        assert_eq!(abr.step(t_clear), Some(1_900));
    }

    #[test]
    fn pli_throttler_coalesces_and_allows_new_viewer_faster() {
        let mut p = PliThrottler::new(Duration::from_millis(400), Duration::from_millis(150));
        let t0 = Instant::now();
        assert!(p.should_trigger(t0, false));
        assert!(!p.should_trigger(t0 + Duration::from_millis(100), false));
        assert!(!p.should_trigger(t0 + Duration::from_millis(100), true));
        assert!(p.should_trigger(t0 + Duration::from_millis(160), true));
        assert!(!p.should_trigger(t0 + Duration::from_millis(400), false));
        assert!(p.should_trigger(t0 + Duration::from_millis(570), false));
    }
}
