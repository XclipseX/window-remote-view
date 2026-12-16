//! Clock-drift compensator for asynchronous Android <-> Windows 48 kHz audio clocks.
//!
//! Combines:
//! - A first-order low-pass filter on buffer fill level (`τ ≈ 20 s`) to ignore short-term
//!   network jitter while tracking genuine crystal clock skew.
//! - An ultra-slow PI controller clamping the resampling ratio strictly to
//!   `0.9995..=1.0005` (±500 ppm) so pitch shifts are imperceptible.
//! - A zero-allocation 4-point Cubic (Catmull-Rom) micro-resampler processing 48 kHz mono
//!   `f32` frames without heap allocations or external crate dependencies.

/// Minimum allowed resampling ratio (-500 ppm).
pub const MIN_DRIFT_RATIO: f64 = 0.9995;
/// Maximum allowed resampling ratio (+500 ppm).
pub const MAX_DRIFT_RATIO: f64 = 1.0005;
/// Low-pass filter time constant in seconds (`τ ≈ 20 s`).
pub const LPF_TAU_SECS: f64 = 20.0;
/// Nominal frame duration in seconds (10 ms @ 48 kHz).
pub const NOMINAL_FRAME_DT_SECS: f64 = 0.01;

/// Clock-drift PI controller + zero-allocation 4-point Catmull-Rom cubic micro-resampler.
#[derive(Debug, Clone)]
pub struct DriftCompensator {
    target_fill: f64,
    filtered_fill: f64,
    initialized: bool,
    integral: f64,
    ratio: f64,
    kp: f64,
    ki: f64,
    tau_secs: f64,
    /// Last 4 input samples `[x[n-3], x[n-2], x[n-1], x[n]]` for zero-alloc cubic continuity.
    history: [f32; 4],
    /// Fractional read cursor relative to the start of the current input frame.
    phase: f64,
}

impl DriftCompensator {
    /// Creates a new compensator targeting `target_fill` (in jitter-buffer frames, e.g. `1.5`).
    pub fn new(target_fill: f64) -> Self {
        let target = target_fill.max(0.5);
        Self {
            target_fill: target,
            filtered_fill: target,
            initialized: false,
            integral: 0.0,
            ratio: 1.0,
            kp: 0.00025,
            ki: 0.000004,
            tau_secs: LPF_TAU_SECS,
            history: [0.0; 4],
            phase: 0.0,
        }
    }

    /// Updates the target buffer fill level (e.g. when switching between USB and Wi-Fi).
    pub fn set_target_fill(&mut self, target_fill: f64) {
        self.target_fill = target_fill.max(0.5);
    }

    /// Resets filter, integrator, and interpolation state (e.g. after source failover).
    pub fn reset(&mut self) {
        self.filtered_fill = self.target_fill;
        self.initialized = false;
        self.integral = 0.0;
        self.ratio = 1.0;
        self.history = [0.0; 4];
        self.phase = 0.0;
    }

    /// Current clamped resampling ratio (`0.9995..=1.0005`).
    pub fn ratio(&self) -> f64 {
        self.ratio
    }

    /// Current low-pass filtered buffer fill level.
    pub fn filtered_fill(&self) -> f64 {
        self.filtered_fill
    }

    /// Feeds an instantaneous buffer fill observation (in frames) spaced by `dt_secs`
    /// and updates the PI-controlled resampling ratio.
    ///
    /// Positive error (`filtered_fill > target_fill`, buffer growing) produces `ratio > 1.0`
    /// (consume input slightly faster). Negative error produces `ratio < 1.0`.
    pub fn update_fill(&mut self, current_fill: f64, dt_secs: f64) -> f64 {
        let fill = if current_fill.is_finite() {
            current_fill.max(0.0)
        } else {
            self.target_fill
        };
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs.min(1.0)
        } else {
            NOMINAL_FRAME_DT_SECS
        };

        if !self.initialized {
            self.filtered_fill = fill;
            self.initialized = true;
        } else {
            let alpha = dt / (self.tau_secs + dt);
            self.filtered_fill += alpha * (fill - self.filtered_fill);
        }

        let err = self.filtered_fill - self.target_fill;
        let max_offset = MAX_DRIFT_RATIO - 1.0; // 0.0005
        let next_integral = (self.integral + err * dt).clamp(
            -max_offset / self.ki,
            max_offset / self.ki,
        );
        self.integral = next_integral;

        let raw_ratio = 1.0 + self.kp * err + self.ki * self.integral;
        self.ratio = raw_ratio.clamp(MIN_DRIFT_RATIO, MAX_DRIFT_RATIO);
        self.ratio
    }

    /// Resamples one mono `f32` input frame into caller-provided `output` slice using
    /// zero-allocation 4-point Catmull-Rom cubic interpolation at the current `ratio`.
    ///
    /// Returns the number of output samples written to `output`.
    pub fn process_frame(&mut self, input: &[f32], output: &mut [f32]) -> usize {
        if input.is_empty() || output.is_empty() {
            return 0;
        }
        let n = input.len();
        let step = self.ratio.clamp(MIN_DRIFT_RATIO, MAX_DRIFT_RATIO);
        let mut out_idx = 0usize;

        // Virtual indexed sample space:
        //   idx -3 => history[0]
        //   idx -2 => history[1]
        //   idx -1 => history[2]
        //   idx  0 => history[3]  (last sample of previous frame)
        //   idx  1..=n => input[idx - 1]
        // We interpolate at `pos = 1.0 + phase` so `y0, y1, y2, y3` around `floor(pos)` always
        // have valid neighbors up to `n - 1` (requiring `floor(pos) + 2 <= n` => `phase < n - 1`).
        // Using `pos = phase` over `[0..n)` with neighbor clamping at the right boundary keeps
        // exact 1:1 throughput at `ratio == 1.0` with zero latency shift.
        let sample_at = |i: isize, hist: &[f32; 4], inp: &[f32]| -> f32 {
            if i < 0 {
                let h_idx = (4 + i).clamp(0, 3) as usize;
                sanitize(hist[h_idx])
            } else {
                let u = (i as usize).min(inp.len() - 1);
                sanitize(inp[u])
            }
        };

        while self.phase < n as f64 && out_idx < output.len() {
            let base = self.phase.floor() as isize;
            let t = (self.phase - base as f64) as f32;

            let y0 = sample_at(base - 1, &self.history, input);
            let y1 = sample_at(base, &self.history, input);
            let y2 = sample_at(base + 1, &self.history, input);
            let y3 = sample_at(base + 2, &self.history, input);

            output[out_idx] = catmull_rom(y0, y1, y2, y3, t);
            out_idx += 1;
            self.phase += step;
        }

        self.phase -= n as f64;
        if self.phase < 0.0 || !self.phase.is_finite() {
            self.phase = 0.0;
        }

        // Update 4-sample history with the tail of `input`.
        if n >= 4 {
            self.history[0] = sanitize(input[n - 4]);
            self.history[1] = sanitize(input[n - 3]);
            self.history[2] = sanitize(input[n - 2]);
            self.history[3] = sanitize(input[n - 1]);
        } else {
            for &s in input {
                self.history[0] = self.history[1];
                self.history[1] = self.history[2];
                self.history[2] = self.history[3];
                self.history[3] = sanitize(s);
            }
        }

        out_idx
    }
}

#[inline]
fn sanitize(s: f32) -> f32 {
    if s.is_finite() {
        s.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// 4-point Catmull-Rom cubic interpolation at fractional offset `t in [0.0, 1.0]`.
#[inline]
fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    let out = ((c3 * t + c2) * t + c1) * t + c0;
    sanitize(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_clamps_strictly_within_500_ppm() {
        let mut dc = DriftCompensator::new(2.0);
        // Extreme sustained overfill -> clamped to MAX_DRIFT_RATIO (1.0005).
        for _ in 0..50_000 {
            let r = dc.update_fill(20.0, NOMINAL_FRAME_DT_SECS);
            assert!(
                (MIN_DRIFT_RATIO..=MAX_DRIFT_RATIO).contains(&r),
                "ratio {r} escaped ±500 ppm"
            );
        }
        assert!((dc.ratio() - MAX_DRIFT_RATIO).abs() < 1e-12);

        // Extreme sustained underfill -> clamped to MIN_DRIFT_RATIO (0.9995).
        for _ in 0..50_000 {
            let r = dc.update_fill(0.0, NOMINAL_FRAME_DT_SECS);
            assert!(
                (MIN_DRIFT_RATIO..=MAX_DRIFT_RATIO).contains(&r),
                "ratio {r} escaped ±500 ppm"
            );
        }
        assert!((dc.ratio() - MIN_DRIFT_RATIO).abs() < 1e-12);
    }

    #[test]
    fn pi_controller_converges_on_synthetic_clock_drift() {
        // Simulate +200 ppm sender clock (producer pushes 1.0002 frames per nominal consumer frame).
        let mut dc = DriftCompensator::new(2.0);
        let mut fill = 2.0f64;
        for _ in 0..12_000 {
            let ratio = dc.update_fill(fill, NOMINAL_FRAME_DT_SECS);
            fill = (fill + 1.0002 - ratio).max(0.0);
        }
        assert!(
            (dc.ratio() - 1.0002).abs() < 0.00015,
            "expected ratio near 1.0002, got {}",
            dc.ratio()
        );
        assert!(
            (fill - 2.0).abs() < 0.5,
            "expected fill to stabilize near 2.0, got {fill}"
        );
    }

    #[test]
    fn cubic_resampler_zero_nan_and_no_clipping() {
        let mut dc = DriftCompensator::new(1.5);
        // Drive ratio to +500 ppm.
        for _ in 0..10_000 {
            dc.update_fill(10.0, NOMINAL_FRAME_DT_SECS);
        }
        let mut out = [0.0f32; 512];
        let mut total_out = 0usize;
        for f in 0..100 {
            let mut inp = [0.0f32; 480];
            for (i, s) in inp.iter_mut().enumerate() {
                let idx = (f * 480 + i) as f32;
                *s = (idx * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0).sin() * 0.95;
            }
            let n = dc.process_frame(&inp, &mut out);
            assert!((479..=481).contains(&n), "unexpected output frame size {n}");
            for &y in &out[..n] {
                assert!(y.is_finite(), "NaN/Inf detected");
                assert!((-1.0..=1.0).contains(&y), "sample clipped out of bounds: {y}");
            }
            total_out += n;
        }
        // At +500 ppm (ratio = 1.0005), 48,000 input samples should yield ~47,976 output samples.
        assert!(
            (47_960..=47_990).contains(&total_out),
            "expected ~47976 samples at +500 ppm, got {total_out}"
        );
    }
}
