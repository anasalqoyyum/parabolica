//! 4x oversampled true-peak ceiling safeguard for ReplayGain playback.
//!
//! When all samples and 4x Catmull-Rom interpolated intersample peaks are at or below the ceiling,
//! the limiter holds exact unity gain (`1.0`) and passes samples through unchanged. When an
//! intersample or sample peak exceeds the ceiling, a short lookahead envelope smoothly attenuates
//! ahead of the peak so neither output samples nor 4x interpolated true peaks exceed the ceiling.

use std::collections::VecDeque;

use parabolica_domain::format::PcmSample;

/// Release time constant for smooth recovery after a peak event.
const RELEASE_SECONDS: f64 = 0.05;
/// Lookahead window length (~2 ms, clamped to 16..=128 frames).
const LOOKAHEAD_SECONDS: f64 = 0.002;

#[derive(Debug)]
pub struct TruePeakLimiter {
    channels: usize,
    ceiling: f64,
    lookahead: usize,
    release_coeff: f64,
    /// Interleaved lookahead FIFO storing `channels` samples per frame.
    queue: VecDeque<PcmSample>,
    /// Per-frame target gain (<= 1.0) aligned with `queue`.
    targets: VecDeque<f64>,
    /// Previous 3 frames per channel for 4-point Catmull-Rom 4x oversampling.
    history: Vec<[f64; 3]>,
    gain: f64,
    interventions: u64,
}

impl TruePeakLimiter {
    pub fn new(channels: usize, sample_rate: u32, ceiling_linear: f64) -> Self {
        let channels = channels.max(1);
        let ceiling = if ceiling_linear.is_finite() && ceiling_linear > 0.0 {
            ceiling_linear
        } else {
            1.0
        };
        let lookahead =
            ((f64::from(sample_rate) * LOOKAHEAD_SECONDS).round() as usize).clamp(16, 128);
        let release_frames = (f64::from(sample_rate) * RELEASE_SECONDS).max(1.0);
        let release_coeff = (-1.0 / release_frames).exp();
        Self {
            channels,
            ceiling,
            lookahead,
            release_coeff,
            queue: VecDeque::with_capacity((lookahead + 1) * channels),
            targets: VecDeque::with_capacity(lookahead + 1),
            history: vec![[0.0; 3]; channels],
            gain: 1.0,
            interventions: 0,
        }
    }

    pub fn ceiling(&self) -> f64 {
        self.ceiling
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn set_ceiling(&mut self, ceiling_linear: f64) {
        if ceiling_linear.is_finite() && ceiling_linear > 0.0 {
            self.ceiling = ceiling_linear;
        }
    }

    pub fn interventions(&self) -> u64 {
        self.interventions
    }

    /// Process interleaved `f64` PCM frames, appending delayed output frames to `out`.
    pub fn process(&mut self, input: &[PcmSample], out: &mut Vec<PcmSample>) {
        for frame in input.chunks_exact(self.channels) {
            let frame_peak = self.measure_frame_true_peak(frame);
            let required_gain = if frame_peak > self.ceiling {
                // Leave a tiny safety margin (1e-6) against floating-point rounding on output.
                ((self.ceiling * (1.0 - 1e-6)) / frame_peak).clamp(0.0, 1.0)
            } else {
                1.0
            };

            self.queue.extend(frame.iter().copied());
            self.targets.push_back(required_gain);

            // Hold `required_gain` across the entire 4-point Catmull-Rom stencil (x0..=x3) so the
            // interpolated true peak scales identically by `required_gain`, and ramp smoothly across
            // the lookahead frames preceding the stencil.
            if required_gain < 1.0 {
                self.apply_envelope(required_gain, 4);
            }

            if self.targets.len() > self.lookahead {
                self.emit_one(out);
            }
        }
    }

    /// Drain all remaining buffered lookahead frames without dropping samples.
    pub fn flush(&mut self, out: &mut Vec<PcmSample>) {
        // Measure trailing interpolation against zero across the final 3 buffered frames and apply
        // protection across that contributing stencil and its lookahead ramp.
        let tail_peak = self.measure_tail_true_peak();
        if tail_peak > self.ceiling && !self.targets.is_empty() {
            let required = ((self.ceiling * (1.0 - 1e-6)) / tail_peak).clamp(0.0, 1.0);
            self.apply_envelope(required, 3);
        }
        while !self.targets.is_empty() {
            self.emit_one(out);
        }
        self.history.fill([0.0; 3]);
        self.gain = 1.0;
    }

    fn apply_envelope(&mut self, required_gain: f64, stencil_frames: usize) {
        if required_gain >= 1.0 || self.targets.is_empty() {
            return;
        }
        let len = self.targets.len();
        let hold_start = len.saturating_sub(stencil_frames);
        let ramp_start = hold_start.saturating_sub(self.lookahead.saturating_sub(stencil_frames));
        let span = (hold_start - ramp_start).max(1) as f64;
        for (index, target) in self.targets.iter_mut().enumerate().skip(ramp_start) {
            let desired = if index >= hold_start {
                required_gain
            } else {
                let frac = ((index - ramp_start) as f64) / span;
                1.0 - (1.0 - required_gain) * frac
            };
            if desired < *target {
                *target = desired;
            }
        }
    }

    fn emit_one(&mut self, out: &mut Vec<PcmSample>) {
        let Some(target) = self.targets.pop_front() else {
            return;
        };
        if target < self.gain {
            self.gain = target;
            self.interventions = self.interventions.saturating_add(1);
        } else if self.gain < 1.0 {
            self.gain = target - (target - self.gain) * self.release_coeff;
            if (1.0 - self.gain).abs() < 1e-9 && target >= 1.0 {
                self.gain = 1.0;
            }
        }
        if self.gain == 1.0 {
            for _ in 0..self.channels {
                if let Some(sample) = self.queue.pop_front() {
                    out.push(sample);
                }
            }
        } else {
            for _ in 0..self.channels {
                if let Some(sample) = self.queue.pop_front() {
                    out.push(sample * self.gain);
                }
            }
        }
    }

    fn measure_frame_true_peak(&mut self, frame: &[PcmSample]) -> f64 {
        let mut peak = 0.0_f64;
        for (ch, &x3) in frame.iter().enumerate() {
            let [x0, x1, x2] = self.history[ch];
            peak = peak.max(x3.abs()).max(x2.abs());
            // 4x Catmull-Rom cubic interpolation between x1 and x2 (t = 0.25, 0.5, 0.75).
            for t in [0.25_f64, 0.5, 0.75] {
                peak = peak.max(catmull_rom(x0, x1, x2, x3, t).abs());
            }
            self.history[ch] = [x1, x2, x3];
        }
        peak
    }

    fn measure_tail_true_peak(&self) -> f64 {
        let mut peak = 0.0_f64;
        for &[x0, x1, x2] in &self.history {
            peak = peak.max(x2.abs());
            for t in [0.25_f64, 0.5, 0.75] {
                peak = peak.max(catmull_rom(x0, x1, x2, 0.0, t).abs());
                peak = peak.max(catmull_rom(x1, x2, 0.0, 0.0, t).abs());
            }
        }
        peak
    }
}

/// Four-point Catmull-Rom cubic interpolation between `p1` and `p2` at `t in [0, 1]`.
fn catmull_rom(p0: f64, p1: f64, p2: f64, p3: f64, t: f64) -> f64 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * p1)
        + (-p0 + p2) * t
        + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
        + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compute the maximum 4x Catmull-Rom true peak across an interleaved signal.
    fn measure_true_peak(samples: &[f64], channels: usize) -> f64 {
        let mut hist = vec![[0.0_f64; 3]; channels];
        let mut peak = 0.0_f64;
        for frame in samples.chunks_exact(channels) {
            for (ch, &x3) in frame.iter().enumerate() {
                let [x0, x1, x2] = hist[ch];
                peak = peak.max(x3.abs()).max(x2.abs());
                for t in [0.25, 0.5, 0.75] {
                    peak = peak.max(catmull_rom(x0, x1, x2, x3, t).abs());
                }
                hist[ch] = [x1, x2, x3];
            }
        }
        peak
    }

    #[test]
    fn passes_signal_below_ceiling_bit_identically() {
        let mut limiter = TruePeakLimiter::new(2, 48_000, 1.0);
        let input: Vec<f64> = (0..1000)
            .flat_map(|i| {
                let s = 0.4 * (2.0 * std::f64::consts::PI * 440.0 * i as f64 / 48_000.0).sin();
                [s, -s]
            })
            .collect();
        let mut out = Vec::new();
        limiter.process(&input, &mut out);
        limiter.flush(&mut out);
        assert_eq!(out.len(), input.len());
        assert_eq!(out, input);
        assert_eq!(limiter.interventions(), 0);
    }

    #[test]
    fn limits_intersample_peak_to_ceiling() {
        // Classic Nyquist/4 intersample-peak signal: samples stay at +/-0.95 (below 1.0),
        // while the true peak reaches ~1.34 (well above 1.0).
        let ceiling = 10_f64.powf(-1.0 / 20.0); // -1.0 dBFS (~0.8913)
        let mut limiter = TruePeakLimiter::new(1, 48_000, ceiling);
        let pattern = [0.95, 0.95, -0.95, -0.95];
        let mut input = vec![0.0; 128];
        for i in 0..256 {
            input.push(pattern[i % 4]);
        }
        input.extend(vec![0.0; 128]);
        assert!(measure_true_peak(&input, 1) > 1.0);

        let mut out = Vec::new();
        limiter.process(&input, &mut out);
        limiter.flush(&mut out);
        assert_eq!(out.len(), input.len());
        assert!(limiter.interventions() > 0);
        let max_sample = out.iter().map(|s| s.abs()).fold(0.0_f64, f64::max);
        let max_tp = measure_true_peak(&out, 1);
        assert!(
            max_sample <= ceiling + 1e-5,
            "max_sample={max_sample} > {ceiling}"
        );
        assert!(max_tp <= ceiling + 1e-4, "max_tp={max_tp} > {ceiling}");
    }

    #[test]
    fn flush_protects_tail_intersample_peak_across_stencil() {
        let measure_with_tail = |samples: &[f64]| {
            let mut padded = samples.to_vec();
            padded.extend_from_slice(&[0.0, 0.0]);
            measure_true_peak(&padded, 1)
        };

        // Short signal ending on an intersample peak against trailing silence.
        let mut limiter = TruePeakLimiter::new(1, 48_000, 1.0);
        let input = [0.0_f64, 1.0, 1.0];
        let mut out = Vec::new();
        limiter.process(&input, &mut out);
        limiter.flush(&mut out);
        assert_eq!(out.len(), input.len());
        let peak = measure_with_tail(&out);
        assert!(peak <= 1.0 + 1e-5, "tail true peak {peak} > 1.0: {out:?}");

        // Longer track ending on an intersample peak after steady samples.
        let mut limiter = TruePeakLimiter::new(1, 48_000, 0.9);
        let mut long_input = vec![0.25_f64; 200];
        long_input.extend_from_slice(&[0.0, 0.9, 0.9]);
        let mut long_out = Vec::new();
        limiter.process(&long_input, &mut long_out);
        limiter.flush(&mut long_out);
        assert_eq!(long_out.len(), long_input.len());
        let long_peak = measure_with_tail(&long_out);
        assert!(
            long_peak <= 0.9 + 1e-5,
            "long tail true peak {long_peak} > 0.9"
        );
    }
}
