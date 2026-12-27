/// Configuration parameters for [`JitterController`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JitterConfig {
    pub initial_target_ms: f64,
    pub min_target_ms: f64,
    pub max_target_ms: f64,
    pub prefill_ratio: f64,
    pub underrun_step_ms: f64,
    pub relax_interval_ms: f64,
    pub relax_step_ms: f64,
    pub hard_max_fill_ms: f64,
    pub cold_start_trim_margin_ms: f64,
    pub ema_tau_sec: f64,
    pub kp: f64,
    pub ki: f64,
    pub integral_err_band_ms: f64,
    pub max_integral: f64,
    pub max_rate_delta: f64,
}

impl Default for JitterConfig {
    fn default() -> Self {
        Self {
            initial_target_ms: 60.0,
            min_target_ms: 60.0,
            max_target_ms: 100.0,
            prefill_ratio: 0.85,
            underrun_step_ms: 15.0,
            relax_interval_ms: 30_000.0,
            relax_step_ms: 5.0,
            hard_max_fill_ms: 250.0,
            cold_start_trim_margin_ms: 15.0,
            ema_tau_sec: 0.5,
            kp: 0.00004,
            ki: 0.000003,
            integral_err_band_ms: 20.0,
            max_integral: 0.001,
            max_rate_delta: 0.005,
        }
    }
}

/// Operating mode of the adaptive jitter buffer controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JitterMode {
    Buffering,
    Playing,
}

/// Control decision returned by [`JitterController::update`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JitterUpdate {
    pub mode: JitterMode,
    pub rate_factor: f64,
    pub skip_frames: usize,
    pub cold_start_trim: bool,
}

/// Observable telemetry snapshot of [`JitterController`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JitterSnapshot {
    pub mode: JitterMode,
    pub target_ms: f64,
    pub fill_ms: f64,
    pub fill_ema_ms: f64,
    pub rate_factor: f64,
    pub underruns: u64,
    pub overrun_skips: u64,
}

/// Sans-IO adaptive jitter buffer target and PI clock-drift controller.
pub struct JitterController {
    src_rate: u32,
    config: JitterConfig,
    mode: JitterMode,
    target_ms: f64,
    fill_ema_ms: f64,
    integral: f64,
    rate_factor: f64,
    clean_ms: f64,
    underruns: u64,
    overrun_skips: u64,
}

impl JitterController {
    /// Creates a new controller initialized in [`JitterMode::Buffering`].
    pub fn new(src_rate: u32, config: JitterConfig) -> Self {
        Self {
            src_rate,
            config,
            mode: JitterMode::Buffering,
            target_ms: config.initial_target_ms,
            fill_ema_ms: 0.0,
            integral: 0.0,
            rate_factor: 1.0,
            clean_ms: 0.0,
            underruns: 0,
            overrun_skips: 0,
        }
    }

    /// Resets transient session/flush state while preserving cumulative counters.
    pub fn reset(&mut self) {
        self.mode = JitterMode::Buffering;
        self.target_ms = self.config.initial_target_ms;
        self.fill_ema_ms = 0.0;
        self.integral = 0.0;
        self.rate_factor = 1.0;
        self.clean_ms = 0.0;
    }

    /// Advances the controller state given the current buffered frame count and elapsed time.
    pub fn update(&mut self, buffered_frames: usize, dt_sec: f64) -> JitterUpdate {
        let dt = if dt_sec.is_finite() && dt_sec > 0.0 {
            dt_sec
        } else {
            0.0
        };
        let fill_ms = self.frames_to_ms(buffered_frames);

        match self.mode {
            JitterMode::Buffering => {
                self.rate_factor = 1.0;
                let mut skip_frames = 0;
                let mut cold_start_trim = false;
                if fill_ms >= self.target_ms * self.config.prefill_ratio {
                    self.mode = JitterMode::Playing;
                    let margin = self.config.cold_start_trim_margin_ms.max(0.0);
                    if self.src_rate > 0 && fill_ms > self.target_ms + margin {
                        let target_frames = (self.target_ms * self.src_rate as f64 / 1000.0)
                            .round()
                            .max(0.0) as usize;
                        skip_frames = buffered_frames.saturating_sub(target_frames);
                        if skip_frames > 0 {
                            cold_start_trim = true;
                            self.fill_ema_ms = self.target_ms;
                        } else {
                            self.fill_ema_ms = fill_ms;
                        }
                    } else {
                        self.fill_ema_ms = fill_ms;
                    }
                }
                JitterUpdate {
                    mode: self.mode,
                    rate_factor: self.rate_factor,
                    skip_frames,
                    cold_start_trim,
                }
            }
            JitterMode::Playing => {
                if fill_ms > self.config.hard_max_fill_ms {
                    let target_frames = if self.src_rate == 0 {
                        0
                    } else {
                        (self.target_ms * self.src_rate as f64 / 1000.0)
                            .round()
                            .max(0.0) as usize
                    };
                    let skip_frames = buffered_frames.saturating_sub(target_frames);
                    self.overrun_skips = self.overrun_skips.saturating_add(skip_frames as u64);
                    self.fill_ema_ms = self.target_ms;
                    self.integral = 0.0;
                    self.clean_ms = 0.0;
                    self.rate_factor = 1.0;
                    return JitterUpdate {
                        mode: self.mode,
                        rate_factor: self.rate_factor,
                        skip_frames,
                        cold_start_trim: false,
                    };
                }

                let tau = self.config.ema_tau_sec.max(1e-3);
                let alpha = 1.0 - (-dt / tau).exp();
                self.fill_ema_ms += alpha * (fill_ms - self.fill_ema_ms);

                let err_ms = self.fill_ema_ms - self.target_ms;
                let max_integral = self.config.max_integral.max(0.0);
                let max_rate_delta = self.config.max_rate_delta.max(0.0);
                let p_term = self.config.kp * err_ms;
                let raw_pi = p_term + self.integral;
                let saturating_high = raw_pi >= max_rate_delta && err_ms > 0.0;
                let saturating_low = raw_pi <= -max_rate_delta && err_ms < 0.0;
                if err_ms.abs() <= self.config.integral_err_band_ms
                    && !saturating_high
                    && !saturating_low
                {
                    self.integral = (self.integral + self.config.ki * err_ms * dt)
                        .clamp(-max_integral, max_integral);
                }

                let rate_delta = (p_term + self.integral).clamp(-max_rate_delta, max_rate_delta);
                self.rate_factor = 1.0 + rate_delta;

                self.clean_ms += dt * 1000.0;
                if self.clean_ms >= self.config.relax_interval_ms {
                    self.target_ms = (self.target_ms - self.config.relax_step_ms)
                        .max(self.config.min_target_ms);
                    self.clean_ms = 0.0;
                }

                JitterUpdate {
                    mode: self.mode,
                    rate_factor: self.rate_factor,
                    skip_frames: 0,
                    cold_start_trim: false,
                }
            }
        }
    }

    /// Records an output underrun, raises target latency, and re-enters buffering.
    pub fn on_underrun(&mut self) {
        self.underruns = self.underruns.saturating_add(1);
        self.target_ms = (self.target_ms + self.config.underrun_step_ms)
            .min(self.config.max_target_ms);
        self.mode = JitterMode::Buffering;
        self.integral = 0.0;
        self.rate_factor = 1.0;
        self.clean_ms = 0.0;
    }

    /// Returns a telemetry snapshot for the given buffered frame count.
    pub fn snapshot(&self, buffered_frames: usize) -> JitterSnapshot {
        JitterSnapshot {
            mode: self.mode,
            target_ms: self.target_ms,
            fill_ms: self.frames_to_ms(buffered_frames),
            fill_ema_ms: self.fill_ema_ms,
            rate_factor: self.rate_factor,
            underruns: self.underruns,
            overrun_skips: self.overrun_skips,
        }
    }

    pub fn mode(&self) -> JitterMode {
        self.mode
    }

    pub fn target_ms(&self) -> f64 {
        self.target_ms
    }

    pub fn rate_factor(&self) -> f64 {
        self.rate_factor
    }

    fn frames_to_ms(&self, buffered_frames: usize) -> f64 {
        buffered_frames as f64 * 1000.0 / self.src_rate.max(1) as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC_RATE: u32 = 44_100;

    #[test]
    fn buffering_transitions_to_playing_at_prefill_threshold() {
        let mut ctrl = JitterController::new(SRC_RATE, JitterConfig::default());
        assert_eq!(ctrl.mode(), JitterMode::Buffering);

        // 2_000 frames @ 44.1 kHz = 45.35 ms < 51.0 ms (60 * 0.85)
        let u1 = ctrl.update(2_000, 0.01);
        assert_eq!(u1.mode, JitterMode::Buffering);
        assert_eq!(u1.rate_factor, 1.0);
        assert_eq!(u1.skip_frames, 0);
        assert_eq!(ctrl.mode(), JitterMode::Buffering);

        // 2_300 frames @ 44.1 kHz = 52.15 ms >= 51.0 ms
        let u2 = ctrl.update(2_300, 0.01);
        assert_eq!(u2.mode, JitterMode::Playing);
        assert_eq!(ctrl.mode(), JitterMode::Playing);
    }

    #[test]
    fn underrun_ramps_target_to_100ms_and_clean_playback_relaxes_to_60ms() {
        let mut ctrl = JitterController::new(SRC_RATE, JitterConfig::default());

        let expected_targets = [75.0, 90.0, 100.0, 100.0];
        for expected in expected_targets {
            ctrl.on_underrun();
            assert_eq!(ctrl.mode(), JitterMode::Buffering);
            assert!((ctrl.target_ms() - expected).abs() < 1e-9);
            assert_eq!(ctrl.rate_factor(), 1.0);
        }
        assert_eq!(ctrl.snapshot(0).underruns, 4);

        // Refill past prefill threshold for 100 ms (85 ms = 3_748.5 frames).
        let u = ctrl.update(4_410, 0.01);
        assert_eq!(u.mode, JitterMode::Playing);

        // Clean playback at target_ms for 8 * 30_000 ms should step down 5 ms per interval to 60 ms.
        for _ in 0..8 {
            for _ in 0..3_000 {
                let target_frames = (ctrl.target_ms() * SRC_RATE as f64 / 1000.0).round() as usize;
                ctrl.update(target_frames, 0.01);
            }
        }
        assert!((ctrl.target_ms() - 60.0).abs() < 1e-9);
        assert_eq!(ctrl.snapshot(2_646).underruns, 4);
    }

    #[test]
    fn pi_controller_tracks_positive_and_negative_250ppm_drift_over_30_minutes() {
        for drift_ppm in [250.0_f64, -250.0_f64] {
            let drift_ratio = drift_ppm * 1e-6;
            let mut ctrl = JitterController::new(SRC_RATE, JitterConfig::default());
            let dt = 0.01;
            let total_steps = 180_000; // 1_800 s = 30 minutes
            let mut buffered = 60.0 * SRC_RATE as f64 / 1000.0;

            for _ in 0..total_steps {
                let update = ctrl.update(buffered.round() as usize, dt);
                assert_eq!(update.skip_frames, 0);

                let fill_ms = buffered * 1000.0 / SRC_RATE as f64;
                assert!(
                    (35.0..=85.0).contains(&fill_ms),
                    "drift {drift_ppm} ppm: fill_ms {fill_ms} out of [35.0, 85.0]"
                );

                let delta_frames =
                    (SRC_RATE as f64 * (1.0 + drift_ratio) - SRC_RATE as f64 * update.rate_factor) * dt;
                buffered += delta_frames;
            }

            let expected_rate = 1.0 + drift_ratio;
            let error_ppm = (ctrl.rate_factor() - expected_rate).abs() * 1e6;
            assert!(
                error_ppm < 50.0,
                "drift {drift_ppm} ppm: rate_factor {} error {error_ppm} ppm >= 50 ppm",
                ctrl.rate_factor()
            );

            let snap = ctrl.snapshot(buffered.round() as usize);
            assert_eq!(snap.underruns, 0);
            assert_eq!(snap.overrun_skips, 0);
        }
    }

    #[test]
    fn extreme_overfill_requests_skip_frames_down_to_target_and_clamps_rate_factor() {
        let config = JitterConfig::default();
        let mut ctrl = JitterController::new(SRC_RATE, config);

        // Enter Playing at target (60 ms = 2_646 frames).
        let target_frames = (60.0 * SRC_RATE as f64 / 1000.0).round() as usize;
        assert_eq!(ctrl.update(target_frames, 0.01).mode, JitterMode::Playing);

        // Large sustained positive error below hard_max_fill_ms should clamp rate_factor at 1 + max_rate_delta.
        let high_frames = (240.0 * SRC_RATE as f64 / 1000.0).round() as usize;
        let mut u_clamped = ctrl.update(high_frames, 0.01);
        for _ in 0..500 {
            u_clamped = ctrl.update(high_frames, 0.01);
        }
        assert!(u_clamped.rate_factor <= 1.0 + config.max_rate_delta + 1e-12);
        assert!(u_clamped.rate_factor >= 1.0 - config.max_rate_delta - 1e-12);
        assert!((u_clamped.rate_factor - (1.0 + config.max_rate_delta)).abs() < 1e-9);

        // Extreme overfill: 300 ms (> hard_max_fill_ms 250 ms) requests skipping excess down to target_ms.
        let overfill_frames = (300.0 * SRC_RATE as f64 / 1000.0).round() as usize;
        let u_over = ctrl.update(overfill_frames, 0.01);
        let expected_skip = overfill_frames - target_frames;
        assert_eq!(u_over.skip_frames, expected_skip);
        assert!(u_over.rate_factor <= 1.0 + config.max_rate_delta + 1e-12);
        assert!(u_over.rate_factor >= 1.0 - config.max_rate_delta - 1e-12);

        let snap = ctrl.snapshot(target_frames);
        assert_eq!(snap.overrun_skips, expected_skip as u64);
        assert!((snap.fill_ema_ms - 60.0).abs() < 1e-9);
    }

    #[test]
    fn reset_clears_transient_state_and_guards_invalid_inputs() {
        let mut ctrl = JitterController::new(SRC_RATE, JitterConfig::default());
        ctrl.on_underrun();
        ctrl.update(4_410, 0.01);
        ctrl.update(13_230, 0.01);
        ctrl.reset();

        assert_eq!(ctrl.mode(), JitterMode::Buffering);
        assert!((ctrl.target_ms() - 60.0).abs() < 1e-9);
        assert_eq!(ctrl.rate_factor(), 1.0);
        let snap = ctrl.snapshot(0);
        assert_eq!(snap.fill_ema_ms, 0.0);
        assert_eq!(snap.underruns, 1);
        assert!(snap.overrun_skips > 0);

        // Degenerate src_rate == 0 and non-finite/non-positive dt_sec never yield NaN/Inf.
        let mut zero_rate = JitterController::new(0, JitterConfig::default());
        for dt in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let u = zero_rate.update(100, dt);
            assert!(u.rate_factor.is_finite());
            let s = zero_rate.snapshot(100);
            assert!(s.fill_ms.is_finite());
            assert!(s.fill_ema_ms.is_finite());
        }
    }

    #[test]
    fn cold_start_backlog_trims_to_target_without_incrementing_overrun_skips() {
        let mut ctrl = JitterController::new(SRC_RATE, JitterConfig::default());
        assert_eq!(ctrl.config.cold_start_trim_margin_ms, 15.0);

        // 6_300 frames @ 44.1 kHz (~142.86 ms) > 60.0 + 15.0 ms -> cold-start trim to 2_646 frames (60 ms).
        let u1 = ctrl.update(6_300, 0.01);
        assert_eq!(u1.mode, JitterMode::Playing);
        assert!(u1.cold_start_trim);
        assert_eq!(u1.skip_frames, 6_300 - 2_646);
        assert_eq!(ctrl.snapshot(2_646).overrun_skips, 0);
        assert!((ctrl.snapshot(2_646).fill_ema_ms - 60.0).abs() < 1e-9);

        // Calling again at 68.0 ms (<= 75.0 ms) while Playing does not cold-start trim.
        let frames_68ms = (68.0 * SRC_RATE as f64 / 1000.0).round() as usize;
        let u2 = ctrl.update(frames_68ms, 0.01);
        assert!(!u2.cold_start_trim);
        assert_eq!(u2.skip_frames, 0);

        // Fresh controller entering Playing at 68.0 ms (<= 75.0 ms) does not cold-start trim.
        let mut ctrl2 = JitterController::new(SRC_RATE, JitterConfig::default());
        let u3 = ctrl2.update(frames_68ms, 0.01);
        assert_eq!(u3.mode, JitterMode::Playing);
        assert!(!u3.cold_start_trim);
        assert_eq!(u3.skip_frames, 0);
        assert_eq!(ctrl2.snapshot(frames_68ms).overrun_skips, 0);
    }

    #[test]
    fn pi_anti_windup_freezes_integral_during_large_burst_and_avoids_overshoot() {
        let mut config = JitterConfig::default();
        assert_eq!(config.integral_err_band_ms, 20.0);
        assert_eq!(config.max_integral, 0.001);
        config.ema_tau_sec = 0.001;

        let mut ctrl = JitterController::new(SRC_RATE, config);
        let frames_60ms = (60.0 * SRC_RATE as f64 / 1000.0).round() as usize;
        let frames_120ms = (120.0 * SRC_RATE as f64 / 1000.0).round() as usize;

        assert_eq!(ctrl.update(frames_60ms, 0.01).mode, JitterMode::Playing);

        // Inject 120 ms burst (err_ms = +60 > 20) for 5 s: integral must stay frozen.
        for _ in 0..50 {
            let u = ctrl.update(frames_120ms, 0.1);
            assert!(!u.cold_start_trim);
        }

        // Return to exact 60 ms (err_ms = 0): rate_factor == 1.0 (no integral windup).
        let u_return = ctrl.update(frames_60ms, 0.1);
        assert!(
            (u_return.rate_factor - 1.0).abs() < 1e-12,
            "expected rate_factor == 1.0 without windup, got {}",
            u_return.rate_factor
        );

        // Simulate err_ms = +10 ms until max_integral = 0.001 saturates.
        let frames_70ms = (70.0 * SRC_RATE as f64 / 1000.0).round() as usize;
        let mut u_sat = ctrl.update(frames_70ms, 0.1);
        for _ in 0..500 {
            u_sat = ctrl.update(frames_70ms, 0.1);
        }
        assert!(u_sat.rate_factor <= 1.0 + config.max_rate_delta + 1e-12);
        let expected_p = config.kp * 10.0;
        let expected_rate = 1.0 + (expected_p + config.max_integral).min(config.max_rate_delta);
        assert!(
            (u_sat.rate_factor - expected_rate).abs() < 1e-6,
            "expected saturated integral 0.001 -> rate {expected_rate}, got {}",
            u_sat.rate_factor
        );

        // Return to 60 ms so P-term drops to 0, verifying integral is clamped at 0.001.
        let mut u_settled = ctrl.update(frames_60ms, 0.1);
        for _ in 0..10 {
            u_settled = ctrl.update(frames_60ms, 0.1);
        }
        assert!(
            (u_settled.rate_factor - (1.0 + 0.001)).abs() < 1e-6,
            "expected integral clamped at 0.001 (rate 1.001), got {}",
            u_settled.rate_factor
        );
    }
}
