//! LEDBAT Congestion Control (BEP 29)
//!
//! This module implements the Low Extra Delay Background Transport (LEDBAT)
//! congestion control algorithm used by uTP. LEDBAT is designed to yield
//! to other traffic by maintaining low queuing delay.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Target delay in microseconds (100ms as per BEP 29)
pub const TARGET_DELAY_US: u32 = 100_000;

/// Maximum congestion window size (1MB)
pub const MAX_CWND: u32 = 1_000_000;

/// Minimum congestion window size (150 bytes - one minimum packet)
pub const MIN_CWND: u32 = 150;

/// Initial congestion window size (2 * MSS)
pub const INITIAL_CWND: u32 = 3000;

/// Maximum Segment Size (approximate)
pub const MSS: u32 = 1400;

/// Base delay history window duration (2 minutes)
const BASE_DELAY_HISTORY_DURATION: Duration = Duration::from_secs(120);

/// Number of base delay samples to keep
const BASE_DELAY_HISTORY_SIZE: usize = 13;

/// `timestamp_diff_us` of a peer that has not measured a delay yet (BEP 29).
/// Some implementations, including older versions of this one, send 0.
pub(super) const NO_DELAY_SAMPLE: u32 = 0x7fff_ffff;

/// RTT assumed until the first sample (microseconds)
const INITIAL_RTT_US: u32 = 1_000_000;

/// Retransmission timeout until the first RTT sample (microseconds, BEP 29)
const INITIAL_RTO_US: u32 = 1_000_000;

/// Upper limit for the backed-off timeout and for RTT samples (microseconds)
const MAX_RTO_US: u32 = 60_000_000;

/// LEDBAT gain parameter (1/TARGET_DELAY per BEP 29)
const GAIN: f64 = 1.0;

/// Whether delay `a` is below `b`. Delays include the offset between the two
/// hosts' clocks and are modulo 2^32, so they have to be compared like
/// sequence numbers.
fn delay_less(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

/// Window used to track delay samples
#[derive(Debug, Clone)]
struct DelayHistory {
    /// Circular buffer of (start, minimum delay) for consecutive slices of
    /// `window_duration`
    samples: VecDeque<(Instant, u32)>,
    /// Maximum size
    max_size: usize,
    /// Duration to keep samples
    window_duration: Duration,
}

impl DelayHistory {
    fn new(max_size: usize, window_duration: Duration) -> Self {
        Self {
            samples: VecDeque::with_capacity(max_size),
            max_size,
            window_duration,
        }
    }

    fn add_sample(&mut self, now: Instant, delay_us: u32) {
        // Remove old samples
        while let Some(&(ts, _)) = self.samples.front() {
            if now.duration_since(ts) > self.window_duration {
                self.samples.pop_front();
            } else {
                break;
            }
        }

        // One entry per slice of the window, not per sample: a full window of
        // packets produces hundreds of samples per round trip.
        let slice = self.window_duration / self.max_size as u32;
        if let Some((start, min)) = self.samples.back_mut() {
            if now.duration_since(*start) < slice {
                if delay_less(delay_us, *min) {
                    *min = delay_us;
                }
                return;
            }
        }

        // Add new sample
        if self.samples.len() >= self.max_size {
            self.samples.pop_front();
        }
        self.samples.push_back((now, delay_us));
    }

    fn min(&self) -> Option<u32> {
        self.samples
            .iter()
            .map(|(_, d)| *d)
            .reduce(|min, d| if delay_less(d, min) { d } else { min })
    }
}

/// LEDBAT congestion controller state
#[derive(Debug)]
pub struct LedbatController {
    /// Current congestion window (bytes)
    cwnd: u32,

    /// Slow start threshold
    ssthresh: u32,

    /// Base delay history (minimum delays over time windows)
    base_delay_history: DelayHistory,

    /// Current delay filter (most recent delay samples)
    current_delay_filter: VecDeque<u32>,

    /// Number of bytes in flight (sent but not acknowledged)
    bytes_in_flight: u32,

    /// RTT estimate (microseconds)
    rtt_us: u32,

    /// RTT variance (microseconds)
    rtt_var_us: u32,

    /// Retransmission timeout (microseconds)
    rto_us: u32,

    /// Whether in slow start phase
    in_slow_start: bool,

    /// Last time we got an ACK
    last_ack_time: Option<Instant>,

    /// Configured window ceiling (defaults to MAX_CWND)
    max_cwnd: u32,

    /// Configured LEDBAT target delay (defaults to TARGET_DELAY_US)
    target_delay_us: u32,
}

impl Default for LedbatController {
    fn default() -> Self {
        Self::new()
    }
}

impl LedbatController {
    /// Create a new LEDBAT controller
    pub fn new() -> Self {
        Self {
            cwnd: INITIAL_CWND,
            ssthresh: MAX_CWND,
            base_delay_history: DelayHistory::new(
                BASE_DELAY_HISTORY_SIZE,
                BASE_DELAY_HISTORY_DURATION,
            ),
            current_delay_filter: VecDeque::with_capacity(8),
            bytes_in_flight: 0,
            rtt_us: INITIAL_RTT_US,
            rtt_var_us: 0,
            rto_us: INITIAL_RTO_US,
            in_slow_start: true,
            last_ack_time: None,
            max_cwnd: MAX_CWND,
            target_delay_us: TARGET_DELAY_US,
        }
    }

    /// Configure the window ceiling and LEDBAT target delay (from UtpConfig)
    pub fn set_params(&mut self, max_cwnd: u32, target_delay_us: u32) {
        self.max_cwnd = max_cwnd.max(MIN_CWND);
        self.target_delay_us = target_delay_us.max(1_000);
        self.cwnd = self.cwnd.min(self.max_cwnd);
    }

    /// Get current congestion window
    pub fn cwnd(&self) -> u32 {
        self.cwnd
    }

    /// Get bytes in flight
    pub fn bytes_in_flight(&self) -> u32 {
        self.bytes_in_flight
    }

    /// Get available window (how many bytes we can send)
    pub fn available_window(&self) -> u32 {
        self.cwnd.saturating_sub(self.bytes_in_flight)
    }

    /// Check if we can send more data
    pub fn can_send(&self) -> bool {
        self.bytes_in_flight < self.cwnd
    }

    /// Get RTT estimate in microseconds
    pub fn rtt_us(&self) -> u32 {
        self.rtt_us
    }

    /// Get retransmission timeout in microseconds
    pub fn rto_us(&self) -> u32 {
        self.rto_us
    }

    /// Get RTO as Duration
    pub fn rto(&self) -> Duration {
        Duration::from_micros(self.rto_us as u64)
    }

    /// Record that bytes were sent
    pub fn on_send(&mut self, bytes: u32) {
        self.bytes_in_flight += bytes;
    }

    /// Process an acknowledgment
    ///
    /// # Arguments
    /// * `bytes_acked` - Number of bytes acknowledged
    /// * `delay_us` - One-way delay sample in microseconds (from timestamp_diff)
    /// * `rtt_us` - Round-trip time sample in microseconds
    pub fn on_ack(&mut self, bytes_acked: u32, delay_us: u32, rtt_us: Option<u32>) {
        let now = Instant::now();
        self.last_ack_time = Some(now);
        self.bytes_in_flight = self.bytes_in_flight.saturating_sub(bytes_acked);

        // Update RTT estimate
        if let Some(sample_rtt) = rtt_us {
            self.update_rtt(sample_rtt);
        } else if self.rtt_us != INITIAL_RTT_US {
            // A retransmitted packet got through: the next timeout is not a
            // consecutive one.
            self.reset_backoff();
        }

        if delay_us == 0 || delay_us == NO_DELAY_SAMPLE {
            // Says nothing about the path, least of all a base delay of 0
            self.adjust_window(bytes_acked, 0);
            return;
        }

        // Update delay estimates
        self.base_delay_history.add_sample(now, delay_us);

        // Current delay filter - keep last few samples
        if self.current_delay_filter.len() >= 8 {
            self.current_delay_filter.pop_front();
        }
        self.current_delay_filter.push_back(delay_us);

        // Calculate base delay (minimum observed over long window)
        let base_delay = self.base_delay_history.min().unwrap_or(delay_us);

        // Current delay is the most recent sample
        // (could also use exponential moving average)
        let current_delay = delay_us;

        // Calculate queuing delay (how much delay is due to queuing vs propagation)
        // The base is never above the current sample, which it includes.
        let queuing_delay = current_delay.wrapping_sub(base_delay);

        // LEDBAT window adjustment
        self.adjust_window(bytes_acked, queuing_delay);
    }

    /// Adjust congestion window based on LEDBAT algorithm
    fn adjust_window(&mut self, bytes_acked: u32, queuing_delay_us: u32) {
        if self.in_slow_start {
            // Slow start: exponential increase
            if queuing_delay_us < self.target_delay_us {
                self.cwnd += bytes_acked;
            } else {
                // Exit slow start
                self.in_slow_start = false;
                self.ssthresh = self.cwnd;
            }
        } else {
            // LEDBAT congestion avoidance
            // off_target = (TARGET_DELAY - queuing_delay) / TARGET_DELAY
            // cwnd += GAIN * off_target * bytes_acked * MSS / cwnd

            let target = self.target_delay_us;
            let off_target = if queuing_delay_us < target {
                (target - queuing_delay_us) as f64 / target as f64
            } else {
                -((queuing_delay_us - target) as f64 / target as f64)
            };

            let cwnd_delta =
                (GAIN * off_target * bytes_acked as f64 * MSS as f64 / self.cwnd as f64) as i32;

            if cwnd_delta >= 0 {
                self.cwnd = self.cwnd.saturating_add(cwnd_delta as u32);
            } else {
                self.cwnd = self.cwnd.saturating_sub(cwnd_delta.unsigned_abs());
            }
        }

        // Clamp window
        self.cwnd = self.cwnd.clamp(MIN_CWND, self.max_cwnd);
    }

    /// Update RTT estimate using Jacobson/Karels algorithm
    fn update_rtt(&mut self, sample_rtt_us: u32) {
        let sample_rtt_us = sample_rtt_us.min(MAX_RTO_US);
        if self.rtt_us == INITIAL_RTT_US {
            // First sample
            self.rtt_us = sample_rtt_us;
            self.rtt_var_us = sample_rtt_us / 2;
        } else {
            // SRTT = (1 - alpha) * SRTT + alpha * sample
            // RTTVAR = (1 - beta) * RTTVAR + beta * |SRTT - sample|
            // alpha = 1/8, beta = 1/4
            let diff = sample_rtt_us.abs_diff(self.rtt_us);

            self.rtt_var_us = self.rtt_var_us * 3 / 4 + diff / 4;
            self.rtt_us = self.rtt_us * 7 / 8 + sample_rtt_us / 8;
        }

        self.reset_backoff();
    }

    /// Set the RTO from the RTT estimate, undoing any exponential backoff
    pub(super) fn reset_backoff(&mut self) {
        self.rto_us = if self.rtt_us == INITIAL_RTT_US {
            INITIAL_RTO_US
        } else {
            // RTO = SRTT + 4 * RTTVAR (minimum 500ms)
            (self.rtt_us + 4 * self.rtt_var_us).max(500_000)
        };
    }

    /// `bytes` in flight have been lost on the way.
    pub fn on_left_flight(&mut self, bytes: u32) {
        self.bytes_in_flight = self.bytes_in_flight.saturating_sub(bytes);
    }

    /// How old a packet has to be before acknowledgments of later ones mean
    /// that it is lost, not just overtaken: a round trip plus its usual
    /// variation, at most twice the round trip. Without this, jitter alone
    /// would keep halving the window.
    pub fn reordering_timeout(&self) -> Duration {
        if self.rtt_us == INITIAL_RTT_US {
            return Duration::ZERO; // nothing measured yet
        }
        let variation = (4 * self.rtt_var_us).clamp(self.rtt_us / 4, self.rtt_us);
        Duration::from_micros(u64::from(self.rtt_us + variation))
    }

    /// Handle a loss that later acknowledgments revealed: data still gets
    /// through, so halving the window is enough.
    pub fn on_packet_lost(&mut self) {
        self.cwnd = (self.cwnd / 2).max(MIN_CWND);
        self.ssthresh = self.cwnd;
        self.in_slow_start = false;
    }

    /// Handle a loss noticed only by a timeout: nothing gets through
    pub fn on_loss(&mut self) {
        // Multiplicative decrease
        self.ssthresh = (self.cwnd / 2).max(MIN_CWND);
        self.cwnd = MIN_CWND;
        self.in_slow_start = false;
    }

    /// Handle retransmission timeout
    pub fn on_timeout(&mut self) {
        self.on_loss();
        // Double RTO on timeout (exponential backoff)
        self.rto_us = (self.rto_us * 2).min(MAX_RTO_US);
    }

    #[cfg(test)]
    pub(super) fn set_cwnd(&mut self, cwnd: u32) {
        self.cwnd = cwnd;
        self.in_slow_start = false;
    }

    /// Reset for new connection
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_initial_state() {
        let ctrl = LedbatController::new();
        assert_eq!(ctrl.cwnd(), INITIAL_CWND);
        assert!(ctrl.can_send());
        assert!(ctrl.in_slow_start);
    }

    #[test]
    fn test_slow_start() {
        let mut ctrl = LedbatController::new();

        // Low delay - should increase window
        ctrl.on_ack(1000, 10_000, Some(50_000)); // 10ms delay, 50ms RTT
        assert!(ctrl.cwnd() > INITIAL_CWND);
        assert!(ctrl.in_slow_start);
    }

    #[test]
    fn test_exit_slow_start() {
        let mut ctrl = LedbatController::new();

        // First establish a base delay with low-delay sample
        ctrl.on_ack(1000, 10_000, Some(50_000)); // 10ms delay
        assert!(ctrl.in_slow_start); // Should still be in slow start

        // Now send high delay - queuing delay = 110ms - 10ms = 100ms = TARGET_DELAY
        // Plus a bit more to exceed threshold
        ctrl.on_ack(1000, TARGET_DELAY_US + 20_000, Some(200_000)); // 120ms delay
        assert!(!ctrl.in_slow_start);
    }

    #[test]
    fn test_on_loss() {
        let mut ctrl = LedbatController::new();
        ctrl.cwnd = 100_000;

        ctrl.on_loss();

        assert_eq!(ctrl.ssthresh, 50_000);
        assert_eq!(ctrl.cwnd, MIN_CWND);
        assert!(!ctrl.in_slow_start);
    }

    #[test]
    fn test_window_bounds() {
        let mut ctrl = LedbatController::new();
        ctrl.cwnd = MAX_CWND;

        // Try to increase beyond max
        ctrl.on_ack(10_000, 1000, Some(10_000));
        assert!(ctrl.cwnd() <= MAX_CWND);

        // Loss should not go below min
        ctrl.on_loss();
        assert!(ctrl.cwnd() >= MIN_CWND);
    }

    #[test]
    fn test_rtt_update() {
        let mut ctrl = LedbatController::new();

        ctrl.update_rtt(100_000); // First sample 100ms
        assert_eq!(ctrl.rtt_us, 100_000);

        ctrl.update_rtt(120_000); // Second sample 120ms
                                  // Should be somewhere between 100 and 120ms
        assert!(ctrl.rtt_us > 100_000 && ctrl.rtt_us < 120_000);
    }

    /// BEP 29 doubles the timeout for consecutive timeouts. Retransmitted
    /// packets give no RTT sample, so waiting for one let separate losses add
    /// up to waits of many seconds.
    #[test]
    fn test_acked_retransmission_ends_rto_backoff() {
        let mut ctrl = LedbatController::new();
        ctrl.on_timeout();
        let backed_off = ctrl.rto();
        ctrl.on_ack(1400, 10_000, None);
        assert_eq!(
            ctrl.rto(),
            backed_off,
            "without an RTT estimate the longer timeout is the best guess"
        );

        ctrl.on_ack(1400, 10_000, Some(50_000));
        let rto = ctrl.rto();
        ctrl.on_timeout();
        ctrl.on_timeout();
        assert_eq!(ctrl.rto(), rto * 4);
        ctrl.on_ack(1400, 10_000, None);
        assert_eq!(ctrl.rto(), rto);
    }

    /// A sample can span a system suspend.
    #[test]
    fn test_huge_rtt_sample_does_not_overflow() {
        let mut ctrl = LedbatController::new();
        ctrl.on_ack(1400, 10_000, Some(u32::MAX));
        ctrl.on_ack(1400, 10_000, Some(u32::MAX));
        assert!(ctrl.rto() >= Duration::from_secs(60));
    }

    /// Take the controller out of slow start with a window worth shrinking.
    fn avoidance_controller() -> LedbatController {
        let mut ctrl = LedbatController::new();
        ctrl.in_slow_start = false;
        ctrl.cwnd = 100_000;
        ctrl
    }

    /// The base delay is a two-minute minimum. Keeping only the last 13
    /// samples made a standing queue its own baseline after 13 ACKs, so the
    /// controller never yielded.
    #[test]
    fn test_standing_queue_keeps_shrinking_window() {
        let mut ctrl = avoidance_controller();
        ctrl.on_ack(1400, 10_000, None);
        for _ in 0..50 {
            ctrl.on_ack(1400, 500_000, None);
        }
        let before = ctrl.cwnd();
        ctrl.on_ack(1400, 500_000, None);
        assert!(
            ctrl.cwnd() < before,
            "490ms of queuing must shrink the window ({} -> {})",
            before,
            ctrl.cwnd()
        );
    }

    /// 0 and 0x7fffffff mean "no measurement yet", not a base delay of 0.
    #[test]
    fn test_missing_delay_sample_is_not_a_base_delay() {
        for missing in [0x7fff_ffff, 0] {
            let mut ctrl = LedbatController::new();
            ctrl.on_ack(20, missing, Some(50_000));
            // Clocks 3000s apart, no queuing at all.
            ctrl.on_ack(1400, 3_000_000_000, Some(50_000));
            assert!(ctrl.in_slow_start, "sample {:#x} became the base", missing);
        }
    }

    /// The timestamp difference is modulo 2^32: with clock skew close to the
    /// path delay, samples straddle zero.
    #[test]
    fn test_delay_samples_wrap_around_zero() {
        let mut ctrl = avoidance_controller();
        let below_zero = 0u32.wrapping_sub(500);
        ctrl.on_ack(1400, 500, None);
        ctrl.on_ack(1400, below_zero, None);
        ctrl.on_ack(1400, 500, None);
        assert!(
            ctrl.cwnd() >= 100_000,
            "1ms of jitter collapsed the window to {}",
            ctrl.cwnd()
        );
    }

    /// The delay comes straight from the peer's packet; an absurd one must
    /// not overflow the window arithmetic.
    #[test]
    fn test_huge_delay_does_not_overflow() {
        let mut ctrl = avoidance_controller();
        ctrl.set_params(MAX_CWND, 1_000);
        ctrl.on_ack(1400, 1, None);
        ctrl.cwnd = MIN_CWND;
        ctrl.on_ack(1400, 2_000_000_000, None);
        assert_eq!(ctrl.cwnd(), MIN_CWND);
    }
}
