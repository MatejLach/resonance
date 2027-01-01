//! Acoustic playback timeline estimation for VU meters and streamer playhead tracking.
//!
//! Two clock estimation regimes are supported behind [`PlaybackClockEstimator`]:
//! - High-resolution endpoints (`position_resolution_ms <= 20`, such as Local DACs, Resonance
//!   Bridge, MPD, and SlimProto): a min-RTT-gated 2-state Kalman filter estimating acoustic
//!   position and crystal rate skew (`ppm`) while rejecting Wi-Fi latency spikes and resetting
//!   immediately on seeks or discontinuities.
//! - Quantized endpoints (`position_resolution_ms > 20`, such as 1-second OpenHome/UPnP/Sonos
//!   streamers): causal interval-intersection bounding the true acoustic origin `[lo, hi]`
//!   across successive polls and subtracting known output-buffer reporting lead.

use resonance_core::PlaybackStatus;
use resonance_protocol::RendererClockSample;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const MAX_SKEW_PPM: f64 = 250.0;
const MAX_SKEW_OFFSET: f64 = MAX_SKEW_PPM * 1e-6;
const HIGH_RES_JUMP_RESET_MS: f64 = 300.0;
const RTT_WINDOW_CAP: usize = 12;
const RTT_OUTLIER_MARGIN_MS: u32 = 35;

/// Small causal margin allowing for device-side status caching jitter on UPnP/OpenHome endpoints.
const QUANTIZED_DEVICE_JITTER_MS: f64 = 10.0;
const QUANTIZED_SMALL_DISJOINT_MS: f64 = 80.0;
const QUANTIZED_TIGHT_WIDTH_MS: f64 = 120.0;
const QUANTIZED_SKEW_ANCHOR_CAP: usize = 12;
const QUANTIZED_MIN_ANCHOR_SPACING_MS: f64 = 2_000.0;
const QUANTIZED_MIN_REGRESSION_SPAN_MS: f64 = 8_000.0;

/// Estimated continuous acoustic playback timeline for a zone's solo/coordinator output.
#[derive(Debug, Clone, Copy)]
pub struct AcousticTimeline {
    /// Acoustic speaker-cone playback position (ms) at `at`.
    /// May be temporarily negative during initial output buffer pre-fill.
    pub pos_ms: f64,
    /// Server monotonic instant at which `pos_ms` holds.
    pub at: Instant,
    /// Estimated clock rate skew relative to server monotonic clock, in ppm.
    /// Positive means this renderer plays slightly faster than the server clock.
    pub skew_ppm: f64,
    /// Estimated half-width position uncertainty (ms) at `at`.
    pub uncertainty_ms: f64,
    /// True once monotonic playback advancement has been observed.
    pub advancing: bool,
}

impl AcousticTimeline {
    /// Playout rate multiplier relative to the server monotonic clock.
    pub fn rate(&self) -> f64 {
        1.0 + self.skew_ppm * 1e-6
    }

    /// Project the signed acoustic position (ms) at monotonic instant `t`.
    pub fn pos_at_f64(&self, t: Instant) -> f64 {
        let dt_ms = signed_duration_ms(t, self.at);
        self.pos_ms + dt_ms * self.rate()
    }

    /// Project the clamped non-negative acoustic position (ms) at monotonic instant `t`.
    pub fn pos_at_ms(&self, t: Instant) -> u64 {
        self.pos_at_f64(t).max(0.0).round() as u64
    }

    /// Compute the server monotonic instant at which acoustic output reaches `target_pos_ms`.
    pub fn instant_for_pos(&self, target_pos_ms: f64) -> Instant {
        let rate = self.rate().max(0.5);
        let delta_ms = (target_pos_ms - self.pos_ms) / rate;
        if !delta_ms.is_finite() {
            return self.at;
        }
        if delta_ms >= 0.0 {
            self.at
                .checked_add(Duration::from_secs_f64((delta_ms / 1_000.0).min(86_400.0)))
                .unwrap_or(self.at)
        } else {
            self.at
                .checked_sub(Duration::from_secs_f64(((-delta_ms) / 1_000.0).min(86_400.0)))
                .unwrap_or(self.at)
        }
    }

    /// Estimate uncertainty grown mildly over the elapsed time since `at`.
    pub fn uncertainty_at(&self, t: Instant) -> f64 {
        let elapsed_s = signed_duration_ms(t, self.at).abs() / 1_000.0;
        (self.uncertainty_ms + elapsed_s * 0.12).min(500.0)
    }
}

fn signed_duration_ms(later: Instant, earlier: Instant) -> f64 {
    if later >= earlier {
        later.duration_since(earlier).as_secs_f64() * 1_000.0
    } else {
        -(earlier.duration_since(later).as_secs_f64() * 1_000.0)
    }
}

#[derive(Debug, Clone)]
struct HighResKalman {
    initialized: bool,
    pos_ms: f64,
    rate_offset: f64,
    last_t_ms: f64,
    last_at: Option<Instant>,
    p00: f64,
    p01: f64,
    p11: f64,
    first_raw_pos_ms: u64,
    max_raw_pos_ms: u64,
    advancing: bool,
    samples: u64,
    rtt_window: VecDeque<u32>,
    /// Centre of a floor-quantized reporting bucket (`resolution / 2`).
    quant_center_ms: f64,
    /// Variance of a uniform reporting quantization step (`resolution^2 / 12`).
    quant_var: f64,
    /// Consecutive non-RTT-outlier step-innovation confirmation state.
    step_innov_sign: i8,
    step_innov_count: u8,
}

impl HighResKalman {
    fn new(resolution_ms: u32) -> Self {
        let res = resolution_ms.max(1) as f64;
        Self {
            initialized: false,
            pos_ms: 0.0,
            rate_offset: 0.0,
            last_t_ms: 0.0,
            last_at: None,
            p00: 100.0,
            p01: 0.0,
            p11: (120e-6_f64).powi(2),
            first_raw_pos_ms: 0,
            max_raw_pos_ms: 0,
            advancing: false,
            samples: 0,
            rtt_window: VecDeque::with_capacity(RTT_WINDOW_CAP),
            quant_center_ms: res * 0.5,
            quant_var: res * res / 12.0,
            step_innov_sign: 0,
            step_innov_count: 0,
        }
    }

    fn record_rtt(&mut self, rtt_ms: u32) -> u32 {
        if self.rtt_window.len() >= RTT_WINDOW_CAP {
            self.rtt_window.pop_front();
        }
        self.rtt_window.push_back(rtt_ms);
        self.rtt_window.iter().copied().min().unwrap_or(rtt_ms)
    }

    fn observe(&mut self, t_ms: f64, sample: &RendererClockSample) -> Option<AcousticTimeline> {
        let z = sample.position_ms as f64 + self.quant_center_ms
            - sample.output_buffer_delay_ms as f64;
        let min_rtt = self.record_rtt(sample.rtt_ms);
        let half_rtt = (sample.rtt_ms as f64 * 0.5).max(0.5);
        let r_var = (half_rtt.powi(2) + self.quant_var).max(1.0);

        if !self.initialized {
            self.initialized = true;
            self.pos_ms = z;
            self.rate_offset = 0.0;
            self.last_t_ms = t_ms;
            self.last_at = Some(sample.sampled_at);
            self.p00 = r_var.max(4.0);
            self.p01 = 0.0;
            self.p11 = (150e-6_f64).powi(2);
            self.first_raw_pos_ms = sample.position_ms;
            self.max_raw_pos_ms = sample.position_ms;
            self.advancing = false;
            self.samples = 1;
            self.step_innov_sign = 0;
            self.step_innov_count = 0;
            return self.timeline_for(sample.sampled_at);
        }

        let dt = t_ms - self.last_t_ms;
        if dt < 0.0 {
            return self.timeline_for(self.last_at.unwrap_or(sample.sampled_at));
        }

        let pred_pos = self.pos_ms + dt * (1.0 + self.rate_offset);
        let innovation = z - pred_pos;

        // Reject transient Wi-Fi RTT spikes unless the measurement reflects a genuine seek/jump.
        if self.samples >= 3
            && sample.rtt_ms > min_rtt.saturating_add(RTT_OUTLIER_MARGIN_MS)
            && innovation.abs() < HIGH_RES_JUMP_RESET_MS
        {
            return self.timeline_for(self.last_at.unwrap_or(sample.sampled_at));
        }

        if sample.position_ms > self.first_raw_pos_ms || sample.position_ms > self.max_raw_pos_ms {
            self.advancing = true;
        }
        self.max_raw_pos_ms = self.max_raw_pos_ms.max(sample.position_ms);

        if innovation.abs() > HIGH_RES_JUMP_RESET_MS {
            self.pos_ms = z;
            self.rate_offset = 0.0;
            self.last_t_ms = t_ms;
            self.last_at = Some(sample.sampled_at);
            self.p00 = r_var.max(9.0);
            self.p01 = 0.0;
            self.p11 = (150e-6_f64).powi(2);
            self.samples = 1;
            self.step_innov_sign = 0;
            self.step_innov_count = 0;
            return self.timeline_for(sample.sampled_at);
        }

        if dt <= 0.25 {
            // Near-simultaneous poll: lightly blend position without disturbing rate covariance.
            let s = self.p00 + r_var;
            let k0 = self.p00 / s;
            self.pos_ms += k0 * innovation;
            self.p00 = ((1.0 - k0) * self.p00).max(0.25);
            self.samples += 1;
            return self.timeline_for(self.last_at.unwrap_or(sample.sampled_at));
        }

        let dt_s = dt / 1_000.0;
        let q_pos = 0.02 * dt_s;
        let q_rate = (1.5e-6_f64).powi(2) * dt_s;

        let p00_pred = self.p00 + 2.0 * dt * self.p01 + dt * dt * self.p11 + q_pos;
        let p01_pred = self.p01 + dt * self.p11;
        let p11_pred = self.p11 + q_rate;

        let s = p00_pred + r_var;

        // Detect persistent phase steps (e.g. buffer underrun or USB hiccup) on two consecutive
        // non-outlier samples so we snap cleanly without smearing the step over many polls or
        // corrupting the crystal skew estimate. The 4.5*sigma floor keeps 10-20 ms chunked clocks
        // from false-triggering on quantization sawtooth.
        let step_gate = 8.0_f64.max(4.5 * s.sqrt());
        if self.samples >= 2 && innovation.abs() > step_gate {
            let sign: i8 = if innovation > 0.0 { 1 } else { -1 };
            if self.step_innov_sign == sign && self.step_innov_count >= 1 {
                self.pos_ms = z;
                self.last_t_ms = t_ms;
                self.last_at = Some(sample.sampled_at);
                self.p00 = r_var.max(9.0);
                self.p01 = 0.0;
                self.step_innov_sign = 0;
                self.step_innov_count = 0;
                self.samples += 1;
                return self.timeline_for(sample.sampled_at);
            }
            self.step_innov_sign = sign;
            self.step_innov_count = 1;
            return self.timeline_for(self.last_at.unwrap_or(sample.sampled_at));
        }

        self.step_innov_sign = 0;
        self.step_innov_count = 0;

        let k0 = p00_pred / s;
        let k1 = p01_pred / s;

        self.pos_ms = pred_pos + k0 * innovation;
        self.rate_offset =
            (self.rate_offset + k1 * innovation).clamp(-MAX_SKEW_OFFSET, MAX_SKEW_OFFSET);
        self.last_t_ms = t_ms;
        self.last_at = Some(sample.sampled_at);

        self.p00 = ((1.0 - k0) * p00_pred).max(0.25);
        self.p01 = (1.0 - k0) * p01_pred;
        self.p11 = (p11_pred - k1 * p01_pred).max(1e-12);
        self.samples += 1;

        self.timeline_for(sample.sampled_at)
    }

    fn timeline_for(&self, at: Instant) -> Option<AcousticTimeline> {
        if !self.initialized {
            return None;
        }
        Some(AcousticTimeline {
            pos_ms: self.pos_ms,
            at,
            skew_ppm: self.rate_offset * 1e6,
            uncertainty_ms: self.p00.sqrt().clamp(1.0, 250.0),
            advancing: self.advancing,
        })
    }
}

#[derive(Debug, Clone)]
struct QuantizedInterval {
    resolution_ms: u32,
    initialized: bool,
    origin_lo: f64,
    origin_hi: f64,
    last_t_ms: f64,
    last_at: Option<Instant>,
    skew_ppm: f64,
    consecutive_disjoint: u8,
    first_raw_pos_ms: u64,
    advancing: bool,
    samples: u64,
    skew_anchors: VecDeque<(f64, f64)>,
}

impl QuantizedInterval {
    fn new(resolution_ms: u32) -> Self {
        Self {
            resolution_ms: resolution_ms.max(1),
            initialized: false,
            origin_lo: 0.0,
            origin_hi: 0.0,
            last_t_ms: 0.0,
            last_at: None,
            skew_ppm: 0.0,
            consecutive_disjoint: 0,
            first_raw_pos_ms: 0,
            advancing: false,
            samples: 0,
            skew_anchors: VecDeque::with_capacity(QUANTIZED_SKEW_ANCHOR_CAP),
        }
    }

    fn observe(&mut self, t_ms: f64, sample: &RendererClockSample) -> Option<AcousticTimeline> {
        let q = self.resolution_ms as f64;
        let bucket_start =
            ((sample.position_ms / self.resolution_ms as u64) * self.resolution_ms as u64) as f64;
        let lead = sample.output_buffer_delay_ms as f64;
        let half_rtt = sample.rtt_ms as f64 * 0.5;
        let margin = half_rtt + QUANTIZED_DEVICE_JITTER_MS;

        // Causal interval for t_origin = tau - acoustic_pos(tau), where tau in [t - half_rtt, t + half_rtt]
        // and acoustic_pos(tau) in [bucket_start - lead, bucket_start + q - lead).
        let sample_lo = (t_ms - margin) - (bucket_start + q - lead);
        let sample_hi = (t_ms + margin) - (bucket_start - lead);

        if !self.initialized {
            self.initialized = true;
            self.origin_lo = sample_lo;
            self.origin_hi = sample_hi;
            self.last_t_ms = t_ms;
            self.last_at = Some(sample.sampled_at);
            self.first_raw_pos_ms = sample.position_ms;
            self.advancing = false;
            self.samples = 1;
            return self.timeline();
        }

        if sample.position_ms > self.first_raw_pos_ms {
            self.advancing = true;
        }

        let dt_ms = (t_ms - self.last_t_ms).max(0.0);
        let dt_s = dt_ms / 1_000.0;
        let skew_locked = self.skew_anchors.len() >= 3;
        let drift_budget_ms_per_s = if skew_locked { 0.08 } else { 0.25 };

        // Project the stored origin interval forward using current skew estimate + thermal expansion.
        let expected_origin_shift = -self.skew_ppm * 1e-6 * dt_ms;
        let expand = dt_s * drift_budget_ms_per_s;
        let pred_lo = self.origin_lo + expected_origin_shift - expand;
        let pred_hi = self.origin_hi + expected_origin_shift + expand;
        let pred_width = pred_hi - pred_lo;

        let inter_lo = pred_lo.max(sample_lo);
        let inter_hi = pred_hi.min(sample_hi);
        let mut actively_tightened = false;

        if inter_lo <= inter_hi {
            let new_width = inter_hi - inter_lo;
            actively_tightened = new_width + 0.5 < pred_width;
            let hi_pulled = inter_hi + 0.5 < pred_hi;
            let lo_pushed = inter_lo > pred_lo + 0.5;
            let crushed_width_ms = (2.0 * QUANTIZED_DEVICE_JITTER_MS - 2.0).max(12.0);
            let search_width = (q * 0.11).clamp(1.0, 118.0).max(90.0_f64.min(q * 0.4));
            if hi_pulled && !lo_pushed && new_width < crushed_width_ms {
                self.origin_hi = sample_hi;
                self.origin_lo = (sample_hi - search_width).max(sample_lo);
                self.consecutive_disjoint = 0;
                actively_tightened = false;
            } else if lo_pushed && !hi_pulled && new_width < crushed_width_ms {
                self.origin_lo = sample_lo;
                self.origin_hi = (sample_lo + search_width).min(sample_hi);
                self.consecutive_disjoint = 0;
                actively_tightened = false;
            } else {
                self.origin_lo = inter_lo;
                self.origin_hi = inter_hi;
                self.consecutive_disjoint = 0;
            }
        } else {
            let gap = inter_lo - inter_hi;
            if gap > QUANTIZED_SMALL_DISJOINT_MS || self.consecutive_disjoint >= 1 {
                // Genuine playback seek, stall, or discontinuity: reset cleanly so drift is visible immediately.
                self.origin_lo = sample_lo;
                self.origin_hi = sample_hi;
                self.skew_ppm = 0.0;
                self.skew_anchors.clear();
                self.consecutive_disjoint = 0;
            } else {
                let max_w = (q * 0.4).max(1.0);
                let min_w = 110.0_f64.min(max_w);
                let search_width = (pred_hi - pred_lo).clamp(min_w, max_w);
                if sample_lo > pred_hi {
                    self.origin_lo = sample_lo;
                    self.origin_hi = (sample_lo + search_width + gap).min(sample_hi);
                } else {
                    self.origin_hi = sample_hi;
                    self.origin_lo = (sample_hi - search_width - gap).max(sample_lo);
                }
                self.consecutive_disjoint += 1;
            }
        }

        self.last_t_ms = t_ms;
        self.last_at = Some(sample.sampled_at);
        self.samples += 1;

        let width = self.origin_hi - self.origin_lo;
        // Record regression anchors only when a fresh boundary crossing actively tightened bounds,
        // preventing flat mid-second polls from diluting the crystal skew slope.
        if actively_tightened && width <= QUANTIZED_TIGHT_WIDTH_MS {
            let mid = 0.5 * (self.origin_lo + self.origin_hi);
            let should_push = self
                .skew_anchors
                .back()
                .map(|(prev_t, _)| t_ms - *prev_t >= QUANTIZED_MIN_ANCHOR_SPACING_MS)
                .unwrap_or(true);
            if should_push {
                if self.skew_anchors.len() >= QUANTIZED_SKEW_ANCHOR_CAP {
                    self.skew_anchors.pop_front();
                }
                self.skew_anchors.push_back((t_ms, mid));
                self.recompute_skew_regression();
            }
        }

        self.timeline()
    }

    fn recompute_skew_regression(&mut self) {
        if self.skew_anchors.len() < 2 {
            return;
        }
        let first_t = self.skew_anchors.front().map(|(t, _)| *t).unwrap_or(0.0);
        let last_t = self.skew_anchors.back().map(|(t, _)| *t).unwrap_or(0.0);
        if last_t - first_t < QUANTIZED_MIN_REGRESSION_SPAN_MS {
            return;
        }

        let n = self.skew_anchors.len() as f64;
        let mean_t = self.skew_anchors.iter().map(|(t, _)| *t).sum::<f64>() / n;
        let mean_o = self.skew_anchors.iter().map(|(_, o)| *o).sum::<f64>() / n;

        let mut num = 0.0;
        let mut den = 0.0;
        for &(t, o) in &self.skew_anchors {
            let dt = t - mean_t;
            num += dt * (o - mean_o);
            den += dt * dt;
        }
        if den > 1.0 {
            let slope_origin_per_ms = num / den;
            self.skew_ppm = (-slope_origin_per_ms * 1e6).clamp(-MAX_SKEW_PPM, MAX_SKEW_PPM);
        }
    }

    fn timeline(&self) -> Option<AcousticTimeline> {
        let at = self.last_at?;
        let mid_origin = 0.5 * (self.origin_lo + self.origin_hi);
        let uncertainty = (0.5 * (self.origin_hi - self.origin_lo)).max(1.0);
        Some(AcousticTimeline {
            pos_ms: self.last_t_ms - mid_origin,
            at,
            skew_ppm: self.skew_ppm,
            uncertainty_ms: uncertainty,
            advancing: self.advancing,
        })
    }
}

#[derive(Debug, Clone)]
enum EstimatorMode {
    HighRes(HighResKalman),
    Quantized(QuantizedInterval),
}

/// Adaptive per-zone acoustic playback clock estimator (used for solo/coordinator VU meter tracking).
#[derive(Debug, Clone)]
pub struct PlaybackClockEstimator {
    epoch: Instant,
    resolution_ms: u32,
    mode: EstimatorMode,
}

impl PlaybackClockEstimator {
    pub fn new(resolution_ms: u32) -> Self {
        let res = resolution_ms.max(1);
        let mode = if res <= 20 {
            EstimatorMode::HighRes(HighResKalman::new(res))
        } else {
            EstimatorMode::Quantized(QuantizedInterval::new(res))
        };
        Self {
            epoch: Instant::now(),
            resolution_ms: res,
            mode,
        }
    }

    pub fn resolution_ms(&self) -> u32 {
        self.resolution_ms
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.resolution_ms);
    }

    /// Rebuild the estimator when the renderer's reported position resolution changes (for
    /// example when a precise companion clock is verified or lost). Returns `true` if rebuilt.
    pub fn ensure_resolution(&mut self, resolution_ms: u32) -> bool {
        let res = resolution_ms.max(1);
        if res == self.resolution_ms {
            return false;
        }
        *self = Self::new(res);
        true
    }

    /// Width (ms) of the bounded acoustic origin interval for quantized renderers, or `None`
    /// for high-resolution estimators and before the first sample.
    pub fn quantized_width_ms(&self) -> Option<f64> {
        match &self.mode {
            EstimatorMode::Quantized(q) if q.initialized => Some(q.origin_hi - q.origin_lo),
            _ => None,
        }
    }

    /// Observe a live clock sample. Non-playing samples are ignored without disturbing state.
    pub fn observe(&mut self, sample: &RendererClockSample) -> Option<AcousticTimeline> {
        if sample.status != PlaybackStatus::Playing {
            return self.timeline();
        }
        let t_ms = signed_duration_ms(sample.sampled_at, self.epoch);
        match &mut self.mode {
            EstimatorMode::HighRes(k) => k.observe(t_ms, sample),
            EstimatorMode::Quantized(q) => q.observe(t_ms, sample),
        }
    }

    pub fn timeline(&self) -> Option<AcousticTimeline> {
        match &self.mode {
            EstimatorMode::HighRes(k) => {
                if !k.initialized {
                    return None;
                }
                let at = if k.last_t_ms.is_finite() && k.last_t_ms >= 0.0 {
                    self.epoch
                        .checked_add(Duration::from_secs_f64(
                            (k.last_t_ms / 1_000.0).min(86_400.0 * 365.0),
                        ))
                        .unwrap_or(self.epoch)
                } else {
                    self.epoch
                };
                k.timeline_for(at)
            }
            EstimatorMode::Quantized(q) => q.timeline(),
        }
    }

    pub fn skew_ppm(&self) -> f64 {
        self.timeline().map(|t| t.skew_ppm).unwrap_or(0.0)
    }

    pub fn is_tight_lock(&self) -> bool {
        match &self.mode {
            EstimatorMode::HighRes(k) => k.samples >= 2,
            EstimatorMode::Quantized(q) => {
                q.initialized && (q.origin_hi - q.origin_lo) <= QUANTIZED_TIGHT_WIDTH_MS
            }
        }
    }

    pub fn sample_count(&self) -> u64 {
        match &self.mode {
            EstimatorMode::HighRes(k) => k.samples,
            EstimatorMode::Quantized(q) => q.samples,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_sample(
        pos_ms: u64,
        lead_ms: u32,
        sampled_at: Instant,
        rtt_ms: u32,
    ) -> RendererClockSample {
        RendererClockSample {
            status: PlaybackStatus::Playing,
            position_ms: pos_ms,
            output_buffer_delay_ms: lead_ms,
            sampled_at,
            rtt_ms,
        }
    }

    #[test]
    fn test_high_res_kalman_tracks_crystal_skew_and_rejects_wifi_spike() {
        let mut est = PlaybackClockEstimator::new(1);
        let t0 = Instant::now();
        let true_skew_ppm = 80.0;
        let rate = 1.0 + true_skew_ppm * 1e-6;

        // Feed 25 polls spaced 2 s apart (50 s total) with +80 ppm skew and an injected Wi-Fi spike.
        for i in 0..25 {
            let dt_ms = i as f64 * 2_000.0;
            let at = t0 + Duration::from_millis(dt_ms as u64);
            let true_pos = 1_000.0 + dt_ms * rate;
            let (reported_pos, rtt) = if i == 10 {
                // Simulated 160 ms Wi-Fi RTT spike with +65 ms bogus offset.
                ((true_pos + 65.0).round() as u64, 160)
            } else {
                (true_pos.round() as u64, 2)
            };
            est.observe(&mk_sample(reported_pos, 0, at, rtt));
        }

        let tl = est.timeline().expect("timeline initialized");
        assert!(tl.advancing);
        let err_skew = (tl.skew_ppm - true_skew_ppm).abs();
        assert!(
            err_skew < 15.0,
            "expected Kalman skew estimate near +80 ppm, got {:.2} ppm",
            tl.skew_ppm
        );
        let check_t = t0 + Duration::from_secs(48);
        let true_at_48 = 1_000.0 + 48_000.0 * rate;
        assert!(
            (tl.pos_at_f64(check_t) - true_at_48).abs() < 3.0,
            "position estimate should stay within 3 ms despite Wi-Fi spike"
        );
    }

    #[test]
    fn test_quantized_interval_estimator_accounts_for_volumio_buffer_lead_and_detects_jump() {
        let mut est = PlaybackClockEstimator::new(1_000);
        let t0 = Instant::now();
        let buffer_lead_ms = 500u32;
        // True acoustic playback starts at t0 + 1_500 ms; MPD raw clock runs 500 ms ahead.
        let acoustic_origin_ms = 1_500.0_f64;

        // Poll at 25 ms spacing across the first second transition (raw 950 -> 1050 ms).
        for step in 0..8 {
            let t_ms = 1_925.0 + step as f64 * 25.0;
            let at = t0 + Duration::from_millis(t_ms as u64);
            let true_acoustic = t_ms - acoustic_origin_ms;
            let raw_continuous = true_acoustic + buffer_lead_ms as f64;
            let raw_quantized = ((raw_continuous / 1_000.0).floor().max(0.0) as u64) * 1_000;
            est.observe(&mk_sample(raw_quantized, buffer_lead_ms, at, 4));
        }

        let tl = est.timeline().expect("quantized timeline initialized");
        assert!(tl.advancing);
        assert!(
            est.is_tight_lock(),
            "interval intersection should tighten across 1s edge, uncertainty={:.1}",
            tl.uncertainty_ms
        );
        let check_t = t0 + Duration::from_millis(2_500);
        let expected_acoustic = 2_500.0 - acoustic_origin_ms; // 1_000 ms
        let est_acoustic = tl.pos_at_f64(check_t);
        assert!(
            (est_acoustic - expected_acoustic).abs() < 20.0,
            "estimated acoustic position should subtract 500 ms buffer lead: expected {expected_acoustic}, got {est_acoustic}"
        );

        // Now simulate a sudden 600 ms stall/jump: estimator must immediately unlock rather than
        // ignoring < 2 s jumps.
        let jump_t_ms = 4_200.0;
        let jump_at = t0 + Duration::from_millis(jump_t_ms as u64);
        // Expected raw without stall would be (4200 - 1500 + 500) = 3200 ms (3000);
        // with a 600 ms stall, raw is 2600 ms (2000).
        est.observe(&mk_sample(2_000, buffer_lead_ms, jump_at, 4));
        let after_jump = est.timeline().expect("timeline after jump");
        let after_est = after_jump.pos_at_f64(jump_at);
        assert!(
            (after_est - 2_100.0).abs() < 550.0,
            "estimator should reset promptly on 600 ms stall instead of holding stale lock, got {after_est}"
        );
    }

    #[test]
    fn test_quantized_interval_prime_cadence_estimates_crystal_skew() {
        let mut est = PlaybackClockEstimator::new(1_000);
        let t0 = Instant::now();
        let true_skew_ppm = 60.0;
        let rate = 1.0 + true_skew_ppm * 1e-6;
        let lead = 500u32;

        // Poll at 1,973 ms prime interval for 180 seconds (~90 polls) so poll phase walks across
        // second boundaries repeatedly and tightens bounds enough for skew regression.
        for i in 0..95 {
            let t_ms = 1_000.0 + i as f64 * 1_973.0;
            let at = t0 + Duration::from_millis(t_ms as u64);
            let true_acoustic = (t_ms - 500.0) * rate;
            let raw_q = (((true_acoustic + lead as f64) / 1_000.0).floor().max(0.0) as u64) * 1_000;
            est.observe(&mk_sample(raw_q, lead, at, 2));
        }

        let tl = est.timeline().expect("quantized skew timeline");
        assert!(
            (tl.skew_ppm - true_skew_ppm).abs() < 30.0,
            "expected quantized skew estimate near +60 ppm, got {:.1} ppm",
            tl.skew_ppm
        );
    }

    /// Deterministic pseudo-random fraction in `[0, 1)` for repeatable jitter simulation.
    fn jitter_frac(i: u64) -> f64 {
        let x = i.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        ((x >> 33) % 10_000) as f64 / 10_000.0
    }

    #[test]
    fn test_chunk_quantized_mpd_clock_does_not_inject_sawtooth_skew_or_offset() {
        // MPD `elapsed` advances per decoded chunk (~23 ms at 44.1 kHz / 16-bit stereo), so a
        // precise companion clock is fed as 20 ms resolution. The Kalman estimate must not chase
        // the sawtooth: position error stays within a few ms and skew stays near the truth.
        let t0 = Instant::now();
        let chunk_ms = 1_024.0 * 1_000.0 / 44_100.0;
        let true_skew_ppm = 25.0;
        let rate = 1.0 + true_skew_ppm * 1e-6;
        let lead = 500u32;
        let mut est = PlaybackClockEstimator::new(20);
        let mut max_err = 0.0_f64;
        for i in 0..90u64 {
            let t_ms = 1_000.0 + i as f64 * 2_000.0 + 137.0 * jitter_frac(i);
            let at = t0 + Duration::from_secs_f64(t_ms / 1_000.0);
            let true_raw = 2_000.0 + t_ms * rate;
            let reported = ((true_raw / chunk_ms).floor() * chunk_ms).floor() as u64;
            est.observe(&mk_sample(reported, lead, at, 3));
            if i >= 15 {
                let tl = est.timeline().expect("timeline");
                let err = tl.pos_at_f64(at) - (true_raw - lead as f64);
                max_err = max_err.max(err.abs());
            }
        }
        let tl = est.timeline().expect("timeline");
        assert!(
            max_err <= 8.0,
            "chunk-quantized clock estimate should stay within 8 ms, got {max_err:.2} ms"
        );
        assert!(
            (tl.skew_ppm - true_skew_ppm).abs() < 20.0,
            "skew should stay near +25 ppm, got {:.1} ppm",
            tl.skew_ppm
        );
    }

    #[test]
    fn test_high_res_kalman_snaps_persistent_phase_step_without_corrupting_skew() {
        let mut est = PlaybackClockEstimator::new(1);
        let t0 = Instant::now();
        let true_skew_ppm = 40.0;
        let rate = 1.0 + true_skew_ppm * 1e-6;

        // Warm up steady state over 20 s so covariance is tight.
        for i in 0..11 {
            let dt_ms = i as f64 * 2_000.0;
            let at = t0 + Duration::from_millis(dt_ms as u64);
            let pos = (1_000.0 + dt_ms * rate).round() as u64;
            est.observe(&mk_sample(pos, 0, at, 1));
        }

        // A single spurious +45 ms glitch must not snap or corrupt skew.
        let at_11 = t0 + Duration::from_millis(22_000);
        est.observe(&mk_sample((1_000.0 + 22_000.0 * rate + 45.0).round() as u64, 0, at_11, 1));
        let at_12 = t0 + Duration::from_millis(24_000);
        let tl_normal = est
            .observe(&mk_sample((1_000.0 + 24_000.0 * rate).round() as u64, 0, at_12, 1))
            .unwrap();
        assert!(
            (tl_normal.pos_at_f64(at_12) - (1_000.0 + 24_000.0 * rate)).abs() < 3.0,
            "single spurious glitch must be ignored"
        );

        // Now inject a persistent +45 ms phase step across two consecutive polls.
        let at_13 = t0 + Duration::from_millis(26_000);
        est.observe(&mk_sample((1_000.0 + 26_000.0 * rate + 45.0).round() as u64, 0, at_13, 1));
        let at_14 = t0 + Duration::from_millis(28_000);
        let tl_snapped = est
            .observe(&mk_sample((1_000.0 + 28_000.0 * rate + 45.0).round() as u64, 0, at_14, 1))
            .unwrap();
        let expected_after = 1_000.0 + 28_000.0 * rate + 45.0;
        assert!(
            (tl_snapped.pos_at_f64(at_14) - expected_after).abs() < 2.0,
            "persistent +45 ms step should snap by poll 2, got err={:.1}",
            tl_snapped.pos_at_f64(at_14) - expected_after
        );
        assert!(
            (tl_snapped.skew_ppm - true_skew_ppm).abs() < 25.0,
            "snapping a phase step must preserve skew near +40 ppm, got {:.1}",
            tl_snapped.skew_ppm
        );
    }

    #[test]
    fn test_quantized_estimator_medium_resolution_disjoint_step_never_panics() {
        // Previously panicked with inverted f64::clamp(110.0, q * 0.4) when resolution_ms in 21..=274.
        for resolution_ms in [25u32, 100, 200, 274] {
            let mut est = PlaybackClockEstimator::new(resolution_ms);
            let t0 = Instant::now();
            est.observe(&mk_sample(1_000, 0, t0, 4));
            est.observe(&mk_sample(
                1_000 + resolution_ms as u64,
                0,
                t0 + Duration::from_millis(resolution_ms as u64),
                4,
            ));
            // Force a small disjoint interval (120 ms shift) that exercises the soft-reset branch.
            est.observe(&mk_sample(
                1_000 + resolution_ms as u64 * 2,
                0,
                t0 + Duration::from_millis(resolution_ms as u64 * 2 + 120),
                4,
            ));
            assert!(est.timeline().is_some());
        }
    }

    #[test]
    fn test_acoustic_timeline_non_finite_inputs_no_panic() {
        let now = Instant::now();
        let tl = AcousticTimeline {
            at: now,
            pos_ms: 1_000.0,
            skew_ppm: 0.0,
            uncertainty_ms: 2.0,
            advancing: true,
        };
        assert_eq!(tl.instant_for_pos(f64::NAN), now);
        assert_eq!(tl.instant_for_pos(f64::INFINITY), now);
        assert_eq!(tl.instant_for_pos(f64::NEG_INFINITY), now);
    }
}

