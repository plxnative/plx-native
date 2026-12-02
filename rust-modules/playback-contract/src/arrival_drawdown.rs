//! **Arrival drawdown**: exact Lindley peak-drawdown step over live HLS `.m3u8` publication
//! intervals `(demand_us = dt_pub, supply_us = D_i)` in a bounded sliding window.
//!
//! For a sequence of completed live playlist segment publications in window order:
//!
//! ```text
//! H_i = L_(i-1) + dt_pub_i
//! L_i = max(0, H_i - D_i)
//! W   = max(floor_us, max_i H_i)
//! ```
//!
//! Unlike download conservation (`HlsRecoveryEpoch`, which measures segment transfer cost `A_i` and
//! depends on link speed and segment size), `ArrivalDrawdown` depends strictly on upstream
//! playlist publication timing. Computing `peak_us()` from `L = 0` at the oldest sample in the
//! 64-sample ring guarantees a finite 64-segment memory: any transient outage ages out cleanly as
//! soon as its sample leaves the window, while `floor_us` (`EXT-X-TARGETDURATION`) provides the
//! physical minimum cadence even before the first segment boundary is observed.

/// Storage bound on the arrival-drawdown ring (matching `abr::window::WINDOW_CAPACITY`).
/// Only on-edge live segment publications are stored; raising this changes the lookback horizon,
/// never the runaway of any individual recovery hold.
pub const ARRIVAL_WINDOW_CAPACITY: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DrawdownSample {
    demand_us: u64,
    supply_us: u64,
    reset_before: bool,
}

/// Bounded circular window computing the exact peak Lindley queue drawdown (microseconds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArrivalDrawdown {
    ring: [DrawdownSample; ARRIVAL_WINDOW_CAPACITY],
    head: usize,
    len: usize,
    floor_us: u64,
}

impl Default for ArrivalDrawdown {
    fn default() -> Self {
        Self::new()
    }
}

impl ArrivalDrawdown {
    /// Construct an empty arrival-drawdown window with zero floor.
    pub const fn new() -> Self {
        Self {
            ring: [DrawdownSample {
                demand_us: 0,
                supply_us: 0,
                reset_before: false,
            }; ARRIVAL_WINDOW_CAPACITY],
            head: 0,
            len: 0,
            floor_us: 0,
        }
    }

    /// Set the permanent structural floor (typically `EXT-X-TARGETDURATION` in microseconds).
    pub fn set_floor_us(&mut self, floor_us: u64) {
        self.floor_us = floor_us;
    }

    pub const fn floor_us(&self) -> u64 {
        self.floor_us
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Record a single segment publication step `(demand_us, supply_us)`.
    /// When `reset_before` is `true`, the running Lindley deficit `L` resets to `0` immediately
    /// before this sample (used when an intervening boundary such as a cold anchor, pause, full
    /// queue park, or download-bound catch-up broke on-edge continuity).
    pub fn observe(&mut self, demand_us: u64, supply_us: u64, reset_before: bool) {
        let sample = DrawdownSample {
            demand_us,
            supply_us,
            reset_before,
        };
        if self.len < ARRIVAL_WINDOW_CAPACITY {
            let slot = (self.head + self.len) % ARRIVAL_WINDOW_CAPACITY;
            self.ring[slot] = sample;
            self.len += 1;
        } else {
            self.ring[self.head] = sample;
            self.head = (self.head + 1) % ARRIVAL_WINDOW_CAPACITY;
        }
    }

    /// Record a batch of `durations_us` published together after an inter-publication gap
    /// `demand_us`: the first cut bears `demand_us` (and optional `reset_before`), while the
    /// remaining cuts in the same batch arrive simultaneously (`demand_us = 0`, `reset_before = false`).
    pub fn observe_batch(&mut self, demand_us: u64, durations_us: &[u64], reset_before: bool) {
        let Some((&first, rest)) = durations_us.split_first() else {
            return;
        };
        self.observe(demand_us, first, reset_before);
        for &duration_us in rest {
            self.observe(0, duration_us, false);
        }
    }

    /// Recompute exact peak drawdown from `L = 0` at the oldest sample in the 64-sample ring.
    pub fn peak_us(&self) -> u64 {
        let mut peak = self.floor_us;
        let mut l = 0u64;
        for offset in 0..self.len {
            let sample = self.ring[(self.head + offset) % ARRIVAL_WINDOW_CAPACITY];
            if sample.reset_before {
                l = 0;
            }
            let h = l.saturating_add(sample.demand_us);
            peak = peak.max(h);
            l = h.saturating_sub(sample.supply_us);
        }
        peak
    }

    /// Return `peak_us()` inflated by one playlist-poll quantization margin (`poll_us`) whenever
    /// a non-zero floor or publication peak is present. Because playlist timestamps are quantized
    /// to `LIVE_POLL`, the difference between two growth timestamps can underestimate the true
    /// period by up to `poll_us`; adding `poll_us` guarantees a conservative upper bound.
    pub fn peak_with_poll_margin_us(&self, poll_us: u64) -> u64 {
        let peak = self.peak_us();
        if peak > 0 {
            peak.saturating_add(poll_us)
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: u64 = 1_000_000;

    #[test]
    fn empty_window_respects_permanent_target_duration_floor() {
        let mut d = ArrivalDrawdown::new();
        assert_eq!(d.peak_us(), 0);
        assert_eq!(d.peak_with_poll_margin_us(500_000), 0);

        d.set_floor_us(2 * SEC);
        assert_eq!(d.peak_us(), 2 * SEC);
        assert_eq!(d.peak_with_poll_margin_us(500_000), 2_500_000);
    }

    #[test]
    fn smooth_stream_measures_exact_one_segment_never_two() {
        for cut in [1 * SEC, 2 * SEC, 4 * SEC, 6 * SEC] {
            let mut d = ArrivalDrawdown::new();
            d.set_floor_us(cut);
            for _ in 0..32 {
                d.observe(cut, cut, false);
            }
            assert_eq!(d.peak_us(), cut, "smooth cut={}us must yield 1xD, not 2xD", cut);
        }
    }

    /// Reproduces `events_rtr_v2_later.log`: batches of four 1 s cuts published every 4.0 s on edge.
    /// `W_pub` stays exactly 4.0 s (+ 500 ms poll margin = 4.5 s) regardless of link speed.
    #[test]
    fn rtr_four_second_burst_replay() {
        let mut d = ArrivalDrawdown::new();
        d.set_floor_us(1 * SEC);
        let batch = [1 * SEC; 4];
        for _ in 0..8 {
            d.observe_batch(4 * SEC, &batch, false);
        }
        assert_eq!(d.peak_us(), 4 * SEC);
        assert_eq!(d.peak_with_poll_margin_us(500_000), 4_500_000);
    }

    /// Reproduces `events.log`: alternating batches of 3 s / 4 s cuts with 3–4 s inter-arrival waits.
    #[test]
    fn irregular_live_batches_accumulate_carryover_deficit_without_overblowing() {
        let mut d = ArrivalDrawdown::new();
        d.set_floor_us(1 * SEC);
        // Batch of 4 x 1s after 4s wait (L ends at 0), then 3 x 1s after 4s wait (L ends at 1s),
        // then 3 x 1s after 3s wait (H = 1s + 3s = 4s, L = 1s), then 4 x 1s after 3s wait (H = 4s, L = 0).
        d.observe_batch(4 * SEC, &[1 * SEC; 4], false);
        d.observe_batch(4 * SEC, &[1 * SEC; 3], false);
        assert_eq!(d.peak_us(), 4 * SEC);
        d.observe_batch(3 * SEC, &[1 * SEC; 3], false);
        assert_eq!(d.peak_us(), 4 * SEC);
        d.observe_batch(3 * SEC, &[1 * SEC; 4], false);
        assert_eq!(d.peak_us(), 4 * SEC);
    }

    /// Reproduces `events_bbc_loop.log`: a 16.967 s burst delivering 17 x 1 s cuts.
    #[test]
    fn bbc_seventeen_second_burst_replay() {
        let mut d = ArrivalDrawdown::new();
        d.set_floor_us(2 * SEC);
        let seventeen = [1 * SEC; 17];
        d.observe_batch(16_967_000, &seventeen, true);
        assert_eq!(d.peak_us(), 16_967_000);
        // Following 17 s burst with continuous continuity retains 17 s without inflation.
        d.observe_batch(17 * SEC, &seventeen, false);
        assert_eq!(d.peak_us(), 17 * SEC);
        assert_eq!(d.peak_with_poll_margin_us(500_000), 17_500_000);
    }

    #[test]
    fn poll_quantization_underestimate_is_covered_by_poll_margin() {
        // True period = 4.0 s, quantized to 500 ms polls -> observed difference can be as low as 3.5 s.
        let mut d = ArrivalDrawdown::new();
        d.set_floor_us(1 * SEC);
        d.observe_batch(3_500_000, &[1 * SEC; 4], false);
        assert_eq!(d.peak_us(), 3_500_000);
        assert!(
            d.peak_with_poll_margin_us(500_000) >= 4_000_000,
            "1x LIVE_POLL margin covers the worst-case -poll_us quantization error"
        );
    }

    #[test]
    fn reset_before_breaks_deficit_carryover_across_pauses_or_parks() {
        let mut d = ArrivalDrawdown::new();
        // Batch under-delivered (5 s gap, 3 s supply -> L = 2 s).
        d.observe_batch(5 * SEC, &[1 * SEC; 3], false);
        // User Pause or full-queue park breaks continuity before the next 4 s gap: L resets to 0.
        d.observe_batch(4 * SEC, &[1 * SEC; 4], true);
        assert_eq!(d.peak_us(), 5 * SEC, "must be max(5s, 4s)=5s, not 2s+4s=6s");
    }

    #[test]
    fn transient_outage_evicts_completely_after_sixty_four_segments() {
        let mut d = ArrivalDrawdown::new();
        d.set_floor_us(1 * SEC);
        d.observe(25 * SEC, 1 * SEC, false);
        assert_eq!(d.peak_us(), 25 * SEC);
        for _ in 0..63 {
            d.observe(1 * SEC, 1 * SEC, false);
        }
        assert_eq!(d.peak_us(), 25 * SEC, "still inside the 64-sample window");
        // The 64th healthy sample evicts the 25 s outage completely because peak_us recomputes from L=0.
        d.observe(1 * SEC, 1 * SEC, false);
        assert_eq!(d.peak_us(), 1 * SEC, "outage must vanish completely on eviction");
    }

    #[test]
    fn initial_fast_catchup_never_masks_a_later_burst() {
        let mut d = ArrivalDrawdown::new();
        // 9 cuts immediately available at start -> surplus is never banked below L = 0.
        d.observe_batch(0, &[1 * SEC; 9], false);
        assert_eq!(d.peak_us(), 0);
        d.observe_batch(4 * SEC, &[1 * SEC; 4], false);
        assert_eq!(d.peak_us(), 4 * SEC);
    }
}
