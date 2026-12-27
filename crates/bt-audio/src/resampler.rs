/// 4-tap Catmull-Rom cubic Hermite stereo resampler for real-time audio.
///
/// Pure sans-IO and allocation-free so it can run inside the `cpal` audio
/// callback while tracking continuous drift-compensation ratios.
#[derive(Clone, Debug)]
pub struct HermiteResampler {
    history: [[f32; 2]; 4],
    primed_count: u8,
    frac: f64,
}

impl Default for HermiteResampler {
    fn default() -> Self {
        Self::new()
    }
}

impl HermiteResampler {
    /// Creates an unprimed resampler.
    pub fn new() -> Self {
        Self {
            history: [[0.0; 2]; 4],
            primed_count: 0,
            frac: 0.0,
        }
    }

    /// Clears the 4-tap history and fractional phase so priming starts fresh.
    pub fn reset(&mut self) {
        self.history = [[0.0; 2]; 4];
        self.primed_count = 0;
        self.frac = 0.0;
    }

    /// Returns `true` once 3 input frames have primed the 4-tap window.
    pub fn is_primed(&self) -> bool {
        self.primed_count == 3
    }

    /// Computes the next resampled stereo frame at `ratio = in_rate / out_rate`.
    ///
    /// Returns `None` if input underflows while priming or advancing the window,
    /// preserving internal state without corrupting fractional phase.
    pub fn next_frame<F: FnMut() -> Option<[f32; 2]>>(
        &mut self,
        ratio: f64,
        mut pop_input: F,
    ) -> Option<[f32; 2]> {
        let ratio = if ratio.is_finite() { ratio } else { 1.0 }.clamp(0.05, 8.0);

        while self.primed_count < 3 {
            let frame = pop_input()?;
            match self.primed_count {
                0 => {
                    self.history[0] = frame;
                    self.history[1] = frame;
                }
                1 => self.history[2] = frame,
                2 => self.history[3] = frame,
                _ => unreachable!(),
            }
            self.primed_count += 1;
        }

        while self.frac >= 1.0 {
            let next = pop_input()?;
            self.history[0] = self.history[1];
            self.history[1] = self.history[2];
            self.history[2] = self.history[3];
            self.history[3] = next;
            self.frac -= 1.0;
        }

        let t = self.frac as f32;
        let out = [
            hermite_sample(
                self.history[0][0],
                self.history[1][0],
                self.history[2][0],
                self.history[3][0],
                t,
            ),
            hermite_sample(
                self.history[0][1],
                self.history[1][1],
                self.history[2][1],
                self.history[3][1],
                t,
            ),
        ];
        self.frac += ratio;
        Some(out)
    }
}

#[inline]
fn hermite_sample(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    ((c3 * t + c2) * t + c1) * t + c0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::f64::consts::TAU;

    fn sine_stereo(
        in_rate: u32,
        num_frames: usize,
        freq_l: f64,
        freq_r: f64,
    ) -> VecDeque<[f32; 2]> {
        (0..num_frames)
            .map(|i| {
                let t = i as f64 / in_rate as f64;
                [
                    (TAU * freq_l * t).sin() as f32,
                    (TAU * freq_r * t).sin() as f32,
                ]
            })
            .collect()
    }

    fn peak_dft_bin(samples: &[f32]) -> usize {
        let n = samples.len();
        let half = n / 2;
        let mut best_bin = 0;
        let mut best_mag_sq = -1.0_f64;
        for k in 1..half {
            let mut re = 0.0_f64;
            let mut im = 0.0_f64;
            for (i, &x) in samples.iter().enumerate() {
                let angle = TAU * (k as f64) * (i as f64) / (n as f64);
                re += (x as f64) * angle.cos();
                im -= (x as f64) * angle.sin();
            }
            let mag_sq = re * re + im * im;
            if mag_sq > best_mag_sq {
                best_mag_sq = mag_sq;
                best_bin = k;
            }
        }
        best_bin
    }

    #[test]
    fn unity_ratio_passes_samples_through_exactly() {
        let mut resampler = HermiteResampler::new();
        assert!(!resampler.is_primed());

        let input: Vec<[f32; 2]> = (0..64)
            .map(|i| [i as f32 * 0.01 - 0.3, -(i as f32) * 0.015 + 0.5])
            .collect();
        let mut queue: VecDeque<[f32; 2]> = input.iter().copied().collect();

        // Resampler needs 2 lookahead frames beyond the output index.
        let mut outputs = Vec::new();
        for _ in 0..(input.len() - 2) {
            let frame = resampler
                .next_frame(1.0, || queue.pop_front())
                .expect("expected output frame while input available");
            assert!(resampler.is_primed());
            outputs.push(frame);
        }

        assert_eq!(outputs.len(), input.len() - 2);
        for (idx, (out, expected)) in outputs.iter().zip(input.iter()).enumerate() {
            assert!(
                (out[0] - expected[0]).abs() < 1e-6,
                "L mismatch at {idx}: got {}, expected {}",
                out[0],
                expected[0]
            );
            assert!(
                (out[1] - expected[1]).abs() < 1e-6,
                "R mismatch at {idx}: got {}, expected {}",
                out[1],
                expected[1]
            );
        }
    }

    #[test]
    fn resamples_44100_to_48000_48000_to_44100_and_44100_to_96000_preserving_tone() {
        let cases = [(44_100_u32, 48_000_u32), (48_000, 44_100), (44_100, 96_000)];
        let freq_l = 440.0_f64;
        let freq_r = 1_000.0_f64;

        for (in_rate, out_rate) in cases {
            let mut resampler = HermiteResampler::new();
            let in_frames = (in_rate as usize / 10) + 16;
            let out_frames = out_rate as usize / 10;
            let mut queue = sine_stereo(in_rate, in_frames, freq_l, freq_r);
            let ratio = in_rate as f64 / out_rate as f64;

            let mut out_l = Vec::with_capacity(out_frames);
            let mut out_r = Vec::with_capacity(out_frames);
            let mut sq_err_l = 0.0_f64;
            let mut sq_err_r = 0.0_f64;

            for n in 0..out_frames {
                let frame = resampler
                    .next_frame(ratio, || queue.pop_front())
                    .unwrap_or_else(|| panic!("underflow at frame {n} for {in_rate}->{out_rate}"));
                assert!(frame[0].is_finite() && frame[1].is_finite());

                let t = n as f64 / out_rate as f64;
                let ideal_l = (TAU * freq_l * t).sin();
                let ideal_r = (TAU * freq_r * t).sin();
                sq_err_l += (frame[0] as f64 - ideal_l).powi(2);
                sq_err_r += (frame[1] as f64 - ideal_r).powi(2);

                out_l.push(frame[0]);
                out_r.push(frame[1]);
            }

            let rms_l = (sq_err_l / out_frames as f64).sqrt();
            let rms_r = (sq_err_r / out_frames as f64).sqrt();
            assert!(
                rms_l < 0.02,
                "{in_rate}->{out_rate} L RMS error too high: {rms_l}"
            );
            assert!(
                rms_r < 0.02,
                "{in_rate}->{out_rate} R RMS error too high: {rms_r}"
            );

            let expected_bin_l = (freq_l * out_frames as f64 / out_rate as f64).round() as usize;
            let expected_bin_r = (freq_r * out_frames as f64 / out_rate as f64).round() as usize;
            let peak_l = peak_dft_bin(&out_l);
            let peak_r = peak_dft_bin(&out_r);

            assert!(
                peak_l.abs_diff(expected_bin_l) <= 1,
                "{in_rate}->{out_rate} L peak bin {peak_l} != {expected_bin_l}"
            );
            assert!(
                peak_r.abs_diff(expected_bin_r) <= 1,
                "{in_rate}->{out_rate} R peak bin {peak_r} != {expected_bin_r}"
            );
        }
    }

    #[test]
    fn continuous_rate_modulation_stays_smooth_and_finite() {
        let mut resampler = HermiteResampler::new();
        let mut queue = sine_stereo(44_100, 6_000, 440.0, 1_000.0);
        let base_ratio = 44_100.0_f64 / 48_000.0_f64;

        let mut prev: Option<[f32; 2]> = None;
        for i in 0..4_800 {
            let ratio = base_ratio * (1.0 + 0.005 * (TAU * (i as f64) / 600.0).sin());
            let frame = resampler
                .next_frame(ratio, || queue.pop_front())
                .unwrap_or_else(|| panic!("unexpected underflow at output {i}"));
            assert!(frame[0].is_finite() && frame[1].is_finite());

            if let Some(p) = prev {
                assert!(
                    (frame[0] - p[0]).abs() < 0.2,
                    "L jump too large at {i}: {} -> {}",
                    p[0],
                    frame[0]
                );
                assert!(
                    (frame[1] - p[1]).abs() < 0.2,
                    "R jump too large at {i}: {} -> {}",
                    p[1],
                    frame[1]
                );
            }
            prev = Some(frame);
        }
    }

    #[test]
    fn underflow_returns_none_and_recovers_after_reset() {
        let mut resampler = HermiteResampler::new();

        // Underflow mid-priming (only 2 frames provided, 3 needed).
        let mut partial_queue = VecDeque::from([[0.1_f32, -0.1], [0.2, -0.2]]);
        assert_eq!(
            resampler.next_frame(1.0, || partial_queue.pop_front()),
            None
        );
        assert!(!resampler.is_primed());

        // Providing the 3rd frame completes priming and yields the first sample.
        let mut third = VecDeque::from([[0.3_f32, -0.3]]);
        let first = resampler.next_frame(1.0, || third.pop_front());
        assert!(resampler.is_primed());
        assert_eq!(first, Some([0.1, -0.1]));
        // `frac` is now 1.0; next call needs a new frame, so empty queue returns None
        // without corrupting `frac`.
        assert_eq!(resampler.next_frame(1.0, || None), None);
        assert!(resampler.is_primed());

        // Once another frame arrives, advancing consumes the pending integer step cleanly.
        let mut next = VecDeque::from([[0.4_f32, -0.4]]);
        let second = resampler.next_frame(1.0, || next.pop_front());
        assert_eq!(second, Some([0.2, -0.2]));

        // After reset, resampler requires fresh priming and produces valid output.
        resampler.reset();
        assert!(!resampler.is_primed());
        let mut fresh = VecDeque::from([[0.5_f32, -0.5], [0.6, -0.6], [0.7, -0.7], [0.8, -0.8]]);
        let out0 = resampler
            .next_frame(1.0, || fresh.pop_front())
            .expect("should prime and output after reset");
        assert!(resampler.is_primed());
        assert!((out0[0] - 0.5).abs() < 1e-6);
        assert!((out0[1] - (-0.5)).abs() < 1e-6);

        // Non-finite and extreme ratios are sanitized safely without panicking or NaN output.
        let out1 = resampler
            .next_frame(f64::NAN, || fresh.pop_front())
            .expect("NaN ratio should fall back to 1.0");
        assert!(out1[0].is_finite() && out1[1].is_finite());
        assert!((out1[0] - 0.6).abs() < 1e-6);

        let mut default_resampler = HermiteResampler::default();
        assert!(!default_resampler.is_primed());
        let mut ramp: VecDeque<[f32; 2]> = (0..16).map(|i| [i as f32, -(i as f32)]).collect();
        let f_neg = default_resampler
            .next_frame(-5.0, || ramp.pop_front())
            .expect("negative ratio clamps to 0.05");
        assert!(f_neg[0].is_finite() && f_neg[1].is_finite());
        let f_inf = default_resampler
            .next_frame(f64::INFINITY, || ramp.pop_front())
            .expect("infinite ratio falls back to 1.0");
        assert!(f_inf[0].is_finite() && f_inf[1].is_finite());
    }
}
