use crate::opus::SAMPLE_RATE;

/// Maximum rate adjustment in parts-per-million (±500 ppm = ±0.05%, completely inaudible
/// while easily absorbing typical 20–100 ppm crystal mismatches).
pub const DEFAULT_MAX_PPM: f64 = 500.0;

/// Gentle critically-damped PI controller with 1-pole EMA pre-filtering that locks
/// the PipeWire playback stream rate to the remote Roku RTP clock based on SPSC
/// ring buffer fill level.
///
/// Sign convention:
/// - `fill > target` => positive error => `ppm > 0` => `rate > 1.0` (consume slightly faster).
/// - `fill < target` => negative error => `ppm < 0` => `rate < 1.0` (consume slightly slower).
#[derive(Debug, Clone)]
pub struct RateMatchController {
    target_frames: f64,
    sample_rate: f64,
    max_ppm: f64,
    ema_tau_s: f64,
    kp_ppm_per_s: f64,
    ki_ppm_per_s2: f64,
    err_filtered_s: f64,
    integral_ppm: f64,
    current_ppm: f64,
}

impl RateMatchController {
    /// Create a PI controller targeting `target_frames` in the ring buffer.
    ///
    /// Closed-loop tuning:
    /// - Natural frequency `wn = 0.015 rad/s` (~66 s time constant)
    /// - Damping ratio `zeta = 1.2` (overdamped, no oscillation)
    /// - EMA pre-filter `tau = 2.0 s` (smooths out 10 ms arrival sawtooth & brief Wi-Fi dips)
    pub fn new(target_frames: usize) -> Self {
        let wn = 0.015_f64;
        let zeta = 1.2_f64;
        Self {
            target_frames: target_frames as f64,
            sample_rate: SAMPLE_RATE as f64,
            max_ppm: DEFAULT_MAX_PPM,
            ema_tau_s: 2.0,
            kp_ppm_per_s: 2.0 * zeta * wn * 1_000_000.0,
            ki_ppm_per_s2: wn * wn * 1_000_000.0,
            err_filtered_s: 0.0,
            integral_ppm: 0.0,
            current_ppm: 0.0,
        }
    }

    /// Update the controller on a PipeWire processing cycle of `consumed_frames`
    /// with the current ring buffer occupancy `fill_frames`.
    ///
    /// Returns the new rate multiplier (`1.0 + ppm * 1e-6`).
    pub fn update(&mut self, fill_frames: usize, consumed_frames: usize) -> f64 {
        if consumed_frames == 0 {
            return self.rate();
        }

        let dt = consumed_frames as f64 / self.sample_rate;
        let raw_err_s = (fill_frames as f64 - self.target_frames) / self.sample_rate;

        // 1-pole exponential moving average to filter out 20 ms RTP arrival sawtooth.
        let alpha = dt / (self.ema_tau_s + dt);
        self.err_filtered_s += alpha * (raw_err_s - self.err_filtered_s);

        // Conditional-integration PI with anti-windup: do not integrate further into saturation.
        let p_term = self.kp_ppm_per_s * self.err_filtered_s;
        let candidate_integral = (self.integral_ppm + self.ki_ppm_per_s2 * self.err_filtered_s * dt)
            .clamp(-self.max_ppm, self.max_ppm);
        let unsaturated = p_term + candidate_integral;
        let pushing_into_saturation = (unsaturated > self.max_ppm && self.err_filtered_s > 0.0)
            || (unsaturated < -self.max_ppm && self.err_filtered_s < 0.0);
        if !pushing_into_saturation {
            self.integral_ppm = candidate_integral;
        }

        self.current_ppm = (p_term + self.integral_ppm).clamp(-self.max_ppm, self.max_ppm);

        self.rate()
    }

    pub fn current_ppm(&self) -> f64 {
        self.current_ppm
    }

    pub fn rate(&self) -> f64 {
        1.0 + self.current_ppm * 1e-6
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_onto_positive_and_negative_clock_drift_without_underrun() {
        for &true_drift_ppm in &[80.0_f64, -75.0_f64] {
            let target = 2880usize; // 60 ms @ 48 kHz
            let mut ctrl = RateMatchController::new(target);
            let mut fill = target as f64;
            let quantum = 512usize;
            let dt = quantum as f64 / SAMPLE_RATE as f64;

            // Simulate 400 seconds of streaming with constant crystal drift.
            let steps = (400.0 / dt) as usize;
            let mut min_fill = fill;
            let mut max_fill = fill;

            for _ in 0..steps {
                let rate = ctrl.update(fill.round().max(0.0) as usize, quantum);
                // Producer delivers 48000 * (1 + true_drift) frames/s;
                // PipeWire resampler consumes 48000 * rate frames/s.
                let produced = quantum as f64 * (1.0 + true_drift_ppm * 1e-6);
                let consumed = quantum as f64 * rate;
                fill += produced - consumed;
                min_fill = min_fill.min(fill);
                max_fill = max_fill.max(fill);
            }

            assert!(
                (ctrl.current_ppm() - true_drift_ppm).abs() < 2.0,
                "expected ppm near {true_drift_ppm}, got {}",
                ctrl.current_ppm()
            );
            assert!(
                (fill - target as f64).abs() < 48.0,
                "expected fill near {target} frames (±1 ms), got {fill}"
            );
            assert!(min_fill > 960.0, "buffer never came close to underrun");
            assert!(max_fill < 4800.0, "buffer never came close to overrun");
        }
    }

    #[test]
    fn clamps_rate_within_bounded_ppm_without_integral_windup() {
        let mut ctrl = RateMatchController::new(2880);
        // Sustained +60ms overshoot saturates P+I at +max_ppm.
        for _ in 0..5_000 {
            ctrl.update(5760, 512);
        }
        assert!((ctrl.current_ppm() - DEFAULT_MAX_PPM).abs() < 1e-9);
        assert!((ctrl.rate() - (1.0 + DEFAULT_MAX_PPM * 1e-6)).abs() < 1e-12);

        // Once fill returns to target, rate must decay back near 0 ppm quickly
        // (proving the integrator did not wind all the way up to +500 ppm).
        for _ in 0..1_200 {
            ctrl.update(2880, 512);
        }
        assert!(
            ctrl.current_ppm().abs() < 25.0,
            "expected anti-windup recovery near 0 ppm, got {}",
            ctrl.current_ppm()
        );
    }
}
