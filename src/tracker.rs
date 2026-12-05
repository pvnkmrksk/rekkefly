use crate::{
    config::{Config, Method, Point, PrimaryEdge, Sector},
    frame::GrayFrame,
    math::{angle_to, atan2_f32, sin_cos_f32, wrap_angle_f32},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

pub const NAMES: [&str; 4] = ["Left wing", "Right wing", "Head", "Abdomen"];

pub fn wrap_angle(a: f32) -> f32 {
    wrap_angle_f32(a)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PartState {
    pub enabled: bool,
    /// Signed relative angle; wings positive toward the head.
    pub angle_rad: Option<f32>,
    pub image_angle_rad: Option<f32>,
    /// The primary edge first, then the others by strength. No edges means
    /// the measurement is invalid.
    pub angles_rad: Vec<f32>,
    pub gradients: Vec<f32>,
    pub radius_px: Option<f32>,
    pub intensity: f32,
    pub strength: f32,
    /// Strongest available score before the user threshold, for live tuning.
    #[serde(default)]
    pub peak_gradient: f32,
    pub coverage: f32,
    #[serde(skip)]
    pub profile: Vec<f32>,
    /// What the robust detector ranks edges on: the median level across
    /// radial bands after thin features (legs, antennae) are removed.
    #[serde(skip)]
    pub filtered: Vec<f32>,
    #[serde(skip)]
    pub image_angles: Vec<f32>,
}

impl PartState {
    fn reset_disabled(&mut self) {
        self.enabled = false;
        self.angle_rad = None;
        self.image_angle_rad = None;
        self.angles_rad.clear();
        self.gradients.clear();
        self.radius_px = None;
        self.intensity = 0.0;
        self.strength = 0.0;
        self.peak_gradient = 0.0;
        self.coverage = 0.0;
        self.profile.clear();
        self.filtered.clear();
        self.image_angles.clear();
    }

    fn reset_for(&mut self, bins: usize, max_edges: usize, intensity: f32, coverage: f32) {
        self.enabled = true;
        self.angle_rad = None;
        self.image_angle_rad = None;
        self.angles_rad.clear();
        if self.angles_rad.capacity() < max_edges {
            self.angles_rad.reserve(max_edges - self.angles_rad.len());
        }
        self.gradients.clear();
        if self.gradients.capacity() < max_edges {
            self.gradients.reserve(max_edges - self.gradients.len());
        }
        self.image_angles.clear();
        if self.image_angles.capacity() < max_edges {
            self.image_angles
                .reserve(max_edges - self.image_angles.len());
        }
        self.profile.clear();
        if self.profile.capacity() < bins {
            self.profile.reserve(bins);
        }
        self.filtered.clear();
        self.radius_px = None;
        self.intensity = intensity;
        self.strength = 0.0;
        self.peak_gradient = 0.0;
        self.coverage = coverage;
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Measurement {
    pub schema_version: u32,
    pub instance: String,
    pub sequence: u64,
    /// Host receive time, not a hardware exposure timestamp.
    pub timestamp_ns: u64,
    pub elapsed_ns: u64,
    pub width: u32,
    pub height: u32,
    pub capture_fps: f32,
    pub processing_us: f32,
    pub background_subtracted: bool,
    pub left: PartState,
    pub right: PartState,
    pub head: PartState,
    pub abdomen: PartState,
    pub left_minus_right_rad: Option<f32>,
    pub left_plus_right_rad: Option<f32>,
}

/// How pixel values are read: raw, inverted (dark insect on a light
/// background) or as the absolute difference from a saved background. The
/// transform is applied while sampling, so no full-frame copy is ever made.
#[derive(Clone, Copy)]
enum Pixels<'a> {
    Raw(&'a [u8]),
    Inverted(&'a [u8]),
    Difference(&'a [u8], &'a [u8]),
}

#[inline(always)]
fn bilinear(a: f32, b: f32, c: f32, d: f32, wx: f32, wy: f32) -> f32 {
    // Difference form preserves uniform pixels exactly, even at threshold zero.
    let top = a + (b - a) * wx;
    let bot = c + (d - c) * wx;
    top + (bot - top) * wy
}

/// Three-bin box smoothing, then a central difference over ±2 bins, with
/// the window clipped at the profile ends. Writes into preallocated slices.
fn smooth_gradient_into(profile: &[f32], smooth: &mut Vec<f32>, out: &mut Vec<f32>) {
    let n = profile.len();
    smooth.clear();
    smooth.resize(n, 0.0);
    for (i, value) in smooth.iter_mut().enumerate() {
        let lo = i.saturating_sub(1);
        let hi = (i + 1).min(n - 1);
        let mut sum = 0.0;
        for v in &profile[lo..=hi] {
            sum += *v;
        }
        *value = sum / (hi - lo + 1) as f32;
    }
    out.clear();
    out.reserve(n);
    for i in 0..n {
        out.push(smooth[(i + 2).min(n - 1)] - smooth[i.saturating_sub(2)]);
    }
}

#[cfg(test)]
fn smooth_gradient(profile: &[f32]) -> Vec<f32> {
    let (mut smooth, mut out) = (Vec::new(), Vec::new());
    smooth_gradient_into(profile, &mut smooth, &mut out);
    out
}

#[inline]
fn median(values: &mut [f32]) -> f32 {
    values.sort_unstable_by(f32::total_cmp);
    let m = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[m - 1] + values[m]) * 0.5
    } else {
        values[m]
    }
}

// Flat grayscale opening removes short bright pulses without attenuating a
// broad, low shoulder. Edge samples are replicated beyond the profile ends.
// Van Herk/Gil-Werman: three comparisons per bin for any window width.
fn envelope_into(
    profile: &[f32],
    radius: usize,
    minimum: bool,
    padded: &mut Vec<f32>,
    forward: &mut Vec<f32>,
    backward: &mut Vec<f32>,
    out: &mut Vec<f32>,
) {
    let n = profile.len();
    if radius == 0 || n == 0 {
        out.clear();
        out.extend_from_slice(profile);
        return;
    }
    let w = 2 * radius + 1;
    let pick = |a: f32, b: f32| if minimum { a.min(b) } else { a.max(b) };
    let m = n + 2 * radius;
    padded.clear();
    padded.reserve(m);
    for i in 0..m {
        padded.push(profile[i.saturating_sub(radius).min(n - 1)]);
    }
    forward.clear();
    forward.extend_from_slice(padded);
    backward.clear();
    backward.extend_from_slice(padded);
    for i in 1..m {
        if i % w != 0 {
            forward[i] = pick(forward[i - 1], padded[i]);
        }
    }
    for i in (0..m - 1).rev() {
        if (i + 1) % w != 0 {
            backward[i] = pick(backward[i + 1], padded[i]);
        }
    }
    out.clear();
    out.reserve(n);
    for j in 0..n {
        out.push(pick(backward[j], forward[j + w - 1]));
    }
}

fn remove_spikes_into(
    profile: &[f32],
    radius: usize,
    padded: &mut Vec<f32>,
    forward: &mut Vec<f32>,
    backward: &mut Vec<f32>,
    eroded: &mut Vec<f32>,
    opened: &mut Vec<f32>,
) {
    if radius == 0 {
        opened.clear();
        opened.extend_from_slice(profile);
        return;
    }
    envelope_into(profile, radius, true, padded, forward, backward, eroded);
    envelope_into(eroded, radius, false, padded, forward, backward, opened);
}

#[cfg(test)]
fn envelope(profile: &[f32], radius: usize, minimum: bool) -> Vec<f32> {
    let (mut p, mut f, mut b, mut out) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    envelope_into(profile, radius, minimum, &mut p, &mut f, &mut b, &mut out);
    out
}

#[derive(Clone, Copy)]
struct Sample {
    /// Top-left pixel index; `OUTSIDE` lies beyond the image.
    index: u32,
    wx: f32,
    wy: f32,
}

const OUTSIDE: u32 = u32::MAX;

/// Preallocated reusable buffers for zero-allocation steady-state tracking.
struct Scratch {
    sums: Vec<f32>,
    counts: Vec<u32>,
    weighted: Vec<f32>,
    band_sums: Vec<f32>,
    band_counts: Vec<u32>,
    profile: Vec<f32>,
    radii: Vec<f32>,
    bands: [Vec<f32>; 8],
    padded: Vec<f32>,
    forward: Vec<f32>,
    backward: Vec<f32>,
    eroded: Vec<f32>,
    opened: Vec<f32>,
    smooth: Vec<f32>,
    band_gradients: [Vec<f32>; 8],
    band_levels: [Vec<f32>; 8],
    gradient: Vec<f32>,
    level: Vec<f32>,
    cum_level: Vec<f64>,
    cum_valid: Vec<u32>,
    candidates: Vec<usize>,
    peaks: Vec<(usize, f32)>,
    selected: Vec<usize>,
}

impl Scratch {
    fn with_capacity(bins: usize) -> Self {
        let b = bins.max(16);
        Self {
            sums: Vec::with_capacity(b),
            counts: Vec::with_capacity(b),
            weighted: Vec::with_capacity(b),
            band_sums: Vec::with_capacity(b * 8),
            band_counts: Vec::with_capacity(b * 8),
            profile: Vec::with_capacity(b),
            radii: Vec::with_capacity(b),
            bands: std::array::from_fn(|_| Vec::with_capacity(b)),
            padded: Vec::with_capacity(b * 3 + 4),
            forward: Vec::with_capacity(b * 3 + 4),
            backward: Vec::with_capacity(b * 3 + 4),
            eroded: Vec::with_capacity(b),
            opened: Vec::with_capacity(b),
            smooth: Vec::with_capacity(b),
            band_gradients: std::array::from_fn(|_| Vec::with_capacity(b)),
            band_levels: std::array::from_fn(|_| Vec::with_capacity(b)),
            gradient: Vec::with_capacity(b),
            level: Vec::with_capacity(b),
            cum_level: Vec::with_capacity(b + 1),
            cum_valid: Vec::with_capacity(b + 1),
            candidates: Vec::with_capacity(b),
            peaks: Vec::with_capacity(b),
            selected: Vec::with_capacity(8),
        }
    }

    fn reserve_bins(&mut self, bins: usize) {
        if self.sums.capacity() < bins {
            *self = Self::with_capacity(bins);
        }
    }
}

/// Precomputed bilinear sampling positions and filter metadata for one annular
/// sector, stored bin-major: all radii of bin 0, then bin 1, and so on.
struct PolarGrid {
    samples: Vec<Sample>,
    /// Radius of each radial sample, pixels.
    radius: Vec<f32>,
    /// Precomputed `(cos(angle), sin(angle))` per angular bin.
    cos_sin: Vec<(f32, f32)>,
    /// Exact count of in-bounds radial samples per bin.
    in_bounds: Vec<u16>,
    /// Sum of in-bounds radii per bin (for O(1) inverted centroid radii).
    radius_sums: Vec<f32>,
    /// Mean sector coverage in `[0, 1]`.
    coverage_mean: f32,
    /// Precomputed footprint validity (`>= 90%` coverage across filter reach).
    valid_bins: Vec<bool>,
    /// Radial band boundaries (`0..=band_count`).
    band_edges: [usize; 9],
    /// Per-band morphological opening radii (inner bands scaled for constant-width legs).
    spike_radii: [usize; 8],
    band_count: usize,
    bins: usize,
    radial: usize,
    width: usize,
}

impl PolarGrid {
    fn new(s: &Sector, width: u32, height: u32, bins: usize, radial: usize) -> Self {
        if width < 2
            || height < 2
            || bins < 2
            || radial == 0
            || (width as u64) * (height as u64) >= OUTSIDE as u64
        {
            return Self {
                samples: Vec::new(),
                radius: Vec::new(),
                cos_sin: Vec::new(),
                in_bounds: Vec::new(),
                radius_sums: Vec::new(),
                coverage_mean: 0.0,
                valid_bins: Vec::new(),
                band_edges: [0; 9],
                spike_radii: [0; 8],
                band_count: 0,
                bins,
                radial,
                width: width as usize,
            };
        }
        let radius: Vec<f32> = (0..radial)
            .map(|r| {
                s.inner_radius
                    + (s.outer_radius - s.inner_radius) * (r as f32 + 0.5) / radial as f32
            })
            .collect();
        let mut samples = Vec::with_capacity(bins * radial);
        let mut cos_sin = Vec::with_capacity(bins);
        let mut in_bounds = Vec::with_capacity(bins);
        let mut radius_sums = Vec::with_capacity(bins);
        let mut total_in_bounds = 0u64;
        let max_x = (width - 1) as f32;
        let max_y = (height - 1) as f32;
        for b in 0..bins {
            let a = (s.start_deg + s.span_deg * b as f32 / (bins - 1) as f32).to_radians();
            let (sin_a, cos_a) = sin_cos_f32(a);
            cos_sin.push((cos_a, sin_a));
            let mut count = 0u16;
            let mut r_sum = 0.0f32;
            for &r in &radius {
                let px = s.hinge.x + r * cos_a;
                let py = s.hinge.y + r * sin_a;
                if px >= 0.0 && py >= 0.0 && px < max_x && py < max_y {
                    let x = px.floor() as usize;
                    let y = py.floor() as usize;
                    samples.push(Sample {
                        index: (y * width as usize + x) as u32,
                        wx: px - x as f32,
                        wy: py - y as f32,
                    });
                    count += 1;
                    r_sum += r;
                } else {
                    samples.push(Sample {
                        index: OUTSIDE,
                        wx: 0.0,
                        wy: 0.0,
                    });
                }
            }
            in_bounds.push(count);
            radius_sums.push(r_sum);
            total_in_bounds += count as u64;
        }
        let coverage_mean = total_in_bounds as f32 / (bins as f32 * radial as f32);
        let mut grid = Self {
            samples,
            radius,
            cos_sin,
            in_bounds,
            radius_sums,
            coverage_mean,
            valid_bins: Vec::with_capacity(bins),
            band_edges: [0; 9],
            spike_radii: [0; 8],
            band_count: 0,
            bins,
            radial,
            width: width as usize,
        };
        grid.update_filter_metadata(s);
        grid
    }

    fn update_filter_metadata(&mut self, s: &Sector) {
        if self.samples.is_empty() {
            return;
        }
        self.band_count = if s.method == Method::WingBlur {
            self.radial.min(8)
        } else {
            0
        };
        self.band_edges = [0; 9];
        if self.band_count > 0 {
            for k in 0..=self.band_count {
                self.band_edges[k] = k * self.radial / self.band_count;
            }
        }
        let bin_deg = s.span_deg / (self.bins - 1) as f32;
        let base_spike_radius = if s.method == Method::WingBlur && s.spike_width_deg > 0.0 {
            ((s.spike_width_deg / bin_deg).ceil() as usize / 2).min(self.bins)
        } else {
            0
        };
        self.spike_radii = [0; 8];
        if self.band_count > 0 && s.spike_width_deg > 0.0 {
            let r_mid = 0.5 * (s.inner_radius + s.outer_radius);
            let r_ref = 0.75 * r_mid;
            for band in 0..self.band_count {
                let lo = self.band_edges[band];
                let hi = self.band_edges[band + 1];
                let r_band = if hi > lo {
                    0.5 * (self.radius[lo] + self.radius[hi - 1])
                } else {
                    r_mid
                };
                // Constant-pixel-width legs subtend larger angles close to the hinge;
                // limit widening to the innermost bands so narrow wing bases survive
                // the 8-band median.
                let scale = if r_band > 1e-3 {
                    (r_ref / r_band).clamp(1.0, 1.5)
                } else {
                    1.5
                };
                self.spike_radii[band] =
                    ((s.spike_width_deg * scale / bin_deg).ceil() as usize / 2).min(self.bins);
            }
        }

        // A bin is measurable only if its whole filter footprint is inside the
        // image (>= 90% radial coverage, checked in exact integers).
        let reach = 2 + base_spike_radius * 2;
        self.valid_bins.clear();
        self.valid_bins.resize(self.bins, false);
        let mut bad_prefix = [0u16; 2049];
        let use_heap = self.bins >= bad_prefix.len();
        if use_heap {
            let mut bad = vec![0usize; self.bins + 1];
            for i in 0..self.bins {
                bad[i + 1] = bad[i] + usize::from(!self.bin_covered(i));
            }
            for i in 0..self.bins {
                let lo = i.saturating_sub(reach);
                let hi = (i + reach).min(self.bins - 1);
                self.valid_bins[i] = bad[hi + 1] == bad[lo];
            }
        } else {
            for i in 0..self.bins {
                bad_prefix[i + 1] = bad_prefix[i] + u16::from(!self.bin_covered(i));
            }
            for i in 0..self.bins {
                let lo = i.saturating_sub(reach);
                let hi = (i + reach).min(self.bins - 1);
                self.valid_bins[i] = bad_prefix[hi + 1] == bad_prefix[lo];
            }
        }
    }

    /// Exact integer check equivalent to `in_bounds / radial >= 0.9`.
    #[inline(always)]
    fn bin_covered(&self, b: usize) -> bool {
        self.in_bounds[b] as usize * 10 >= self.radial * 9
    }

    #[inline(always)]
    fn accumulate<F: Fn(usize, f32, f32) -> f32>(
        &self,
        value: F,
        need_radii: bool,
        bands: usize,
        scratch: &mut Scratch,
    ) {
        let bins = self.bins;
        scratch.sums.clear();
        scratch.sums.resize(bins, 0.0);
        scratch.counts.clear();
        scratch.counts.resize(bins, 0);
        scratch.weighted.clear();
        if need_radii {
            scratch.weighted.resize(bins, 0.0);
        }
        scratch.band_sums.clear();
        scratch.band_counts.clear();
        if bands > 0 {
            scratch.band_sums.resize(bins * bands, 0.0);
            scratch.band_counts.resize(bins * bands, 0);
        }
        for (b, bin) in self.samples.chunks_exact(self.radial).enumerate() {
            if bands == 0 && !need_radii {
                let (mut sum, mut count) = (0.0f32, 0u32);
                for s in bin {
                    if s.index != OUTSIDE {
                        sum += value(s.index as usize, s.wx, s.wy);
                        count += 1;
                    }
                }
                scratch.sums[b] = sum;
                scratch.counts[b] = count;
                continue;
            }
            for band in 0..bands.max(1) {
                let (lo, hi) = if bands == 0 {
                    (0, self.radial)
                } else {
                    (self.band_edges[band], self.band_edges[band + 1])
                };
                let (mut sum, mut count, mut w) = (0.0f32, 0u32, 0.0f32);
                for (s, &r) in bin[lo..hi].iter().zip(&self.radius[lo..hi]) {
                    if s.index != OUTSIDE {
                        let v = value(s.index as usize, s.wx, s.wy);
                        sum += v;
                        if need_radii {
                            w += v * r;
                        }
                        count += 1;
                    }
                }
                scratch.sums[b] += sum;
                scratch.counts[b] += count;
                if need_radii {
                    scratch.weighted[b] += w;
                }
                if bands > 0 {
                    scratch.band_sums[b * bands + band] = sum;
                    scratch.band_counts[b * bands + band] = count;
                }
            }
        }
    }

    fn profiles(&self, pixels: Pixels, need_radii: bool, bands: usize, scratch: &mut Scratch) {
        let w = self.width;
        match pixels {
            Pixels::Raw(p) | Pixels::Inverted(p) => self.accumulate(
                |i, wx, wy| {
                    let q = &p[i..i + w + 2];
                    bilinear(
                        q[0] as f32,
                        q[1] as f32,
                        q[w] as f32,
                        q[w + 1] as f32,
                        wx,
                        wy,
                    )
                },
                need_radii,
                bands,
                scratch,
            ),
            Pixels::Difference(p, b) => self.accumulate(
                |i, wx, wy| {
                    let (q, r) = (&p[i..i + w + 2], &b[i..i + w + 2]);
                    let d = |k: usize| q[k].abs_diff(r[k]) as f32;
                    bilinear(d(0), d(1), d(w), d(w + 1), wx, wy)
                },
                need_radii,
                bands,
                scratch,
            ),
        }
        if let Pixels::Inverted(_) = pixels {
            // mean(255 − v) = 255 − mean(v): invert the sums, not every pixel.
            for (b, sum) in scratch.sums.iter_mut().enumerate() {
                let n = scratch.counts[b] as f32;
                if need_radii {
                    scratch.weighted[b] = 255.0 * self.radius_sums[b] - scratch.weighted[b];
                }
                *sum = 255.0 * n - *sum;
            }
            for (sum, &n) in scratch.band_sums.iter_mut().zip(&scratch.band_counts) {
                *sum = 255.0 * n as f32 - *sum;
            }
        }
        scratch.profile.clear();
        scratch.profile.reserve(self.bins);
        for (&s, &n) in scratch.sums.iter().zip(&scratch.counts) {
            scratch
                .profile
                .push(if n > 0 { s / (n as f32 * 255.0) } else { 0.0 });
        }
        scratch.radii.clear();
        if need_radii {
            scratch.radii.reserve(self.bins);
            for (&w_sum, &s) in scratch.weighted.iter().zip(&scratch.sums) {
                scratch.radii.push(if s > 0.0 { w_sum / s } else { 0.0 });
            }
        }
        for band in 0..bands {
            let row = &mut scratch.bands[band];
            row.clear();
            row.reserve(self.bins);
            for b in 0..self.bins {
                let k = b * bands + band;
                let n = scratch.band_counts[k];
                row.push(if n > 0 {
                    scratch.band_sums[k] / (n as f32 * 255.0)
                } else {
                    0.0
                });
            }
        }
    }

    /// Median signed derivative across radial bands, after limiting contrast
    /// and removing narrow angular pulses per band. Also writes the median
    /// filtered level above each band's background into `scratch.level`.
    fn consensus_gradient(&self, contrast_cap: f32, scratch: &mut Scratch) {
        let count = self.band_count;
        let bins = self.bins;
        for band in 0..count {
            let baseline = scratch.bands[band]
                .iter()
                .enumerate()
                .filter(|&(b, _)| self.bin_covered(b) && scratch.band_counts[b * count + band] > 0)
                .map(|(_, &v)| v)
                .fold(f32::INFINITY, f32::min);
            let cap = baseline + contrast_cap;
            for value in &mut scratch.bands[band] {
                *value = value.min(cap);
            }
            remove_spikes_into(
                &scratch.bands[band],
                self.spike_radii[band],
                &mut scratch.padded,
                &mut scratch.forward,
                &mut scratch.backward,
                &mut scratch.eroded,
                &mut scratch.opened,
            );
            let lvl = &mut scratch.band_levels[band];
            lvl.clear();
            lvl.reserve(bins);
            for &v in &scratch.opened {
                lvl.push((v - baseline).max(0.0));
            }
            smooth_gradient_into(
                &scratch.opened,
                &mut scratch.smooth,
                &mut scratch.band_gradients[band],
            );
        }
        scratch.gradient.clear();
        scratch.gradient.reserve(bins);
        scratch.level.clear();
        scratch.level.reserve(bins);
        for i in 0..bins {
            let mut g_vals = [0.0f32; 8];
            let mut l_vals = [0.0f32; 8];
            for band in 0..count {
                g_vals[band] = scratch.band_gradients[band][i];
                l_vals[band] = scratch.band_levels[band][i];
            }
            scratch.gradient.push(median(&mut g_vals[..count]));
            scratch.level.push(median(&mut l_vals[..count]));
        }
    }
}

pub struct Tracker {
    config: Config,
    width: u32,
    height: u32,
    invalid_geometry: bool,
    grids: [PolarGrid; 4],
    scratch: Mutex<Scratch>,
}

impl Tracker {
    pub fn update(&mut self, config: &Config) {
        self.invalid_geometry = Self::geometry_invalid(config, self.width, self.height);
        for i in 0..4 {
            let old = self.config.sectors()[i];
            let new = config.sectors()[i];
            if old.hinge != new.hinge
                || old.start_deg != new.start_deg
                || old.span_deg != new.span_deg
                || old.inner_radius != new.inner_radius
                || old.outer_radius != new.outer_radius
                || self.config.tracking.angle_bins != config.tracking.angle_bins
                || self.config.tracking.radial_samples != config.tracking.radial_samples
            {
                self.grids[i] = PolarGrid::new(
                    new,
                    self.width,
                    self.height,
                    config.tracking.angle_bins,
                    config.tracking.radial_samples,
                );
            } else if old.method != new.method || old.spike_width_deg != new.spike_width_deg {
                self.grids[i].update_filter_metadata(new);
            }
        }
        if let Ok(mut scratch) = self.scratch.lock() {
            scratch.reserve_bins(config.tracking.angle_bins);
        }
        self.config = config.clone();
    }

    fn geometry_invalid(config: &Config, width: u32, height: u32) -> bool {
        width < 2
            || height < 2
            || (width as u64) * (height as u64) >= OUTSIDE as u64
            || config.tracking.angle_bins < 2
            || config.tracking.radial_samples == 0
    }

    pub fn new(config: &Config, width: u32, height: u32) -> Self {
        let invalid_geometry = Self::geometry_invalid(config, width, height);
        let grids = config.sectors().map(|s| {
            PolarGrid::new(
                s,
                width,
                height,
                config.tracking.angle_bins,
                config.tracking.radial_samples,
            )
        });
        Self {
            config: config.clone(),
            width,
            height,
            invalid_geometry,
            grids,
            scratch: Mutex::new(Scratch::with_capacity(config.tracking.angle_bins)),
        }
    }

    /// Track a frame into a caller-supplied `Measurement`, reusing all internal
    /// and output `Vec` capacities so steady-state tracking performs zero heap
    /// allocations.
    pub fn process_into(
        &self,
        raw: &GrayFrame,
        background: Option<&GrayFrame>,
        elapsed_ns: u64,
        out: &mut Measurement,
    ) -> Result<()> {
        ensure!(
            !self.invalid_geometry,
            "Invalid tracker dimensions or polar grid configuration"
        );
        ensure!(
            raw.width == self.width && raw.height == self.height,
            "Camera resolution changed; restart acquisition with matching configuration"
        );
        ensure!(
            raw.pixels.len() == self.width as usize * self.height as usize,
            "Frame buffer size does not match tracker dimensions"
        );
        let clock = std::time::Instant::now();
        let subtract = self.config.tracking.subtract_background;
        let pixels = if subtract {
            let bg = background.ok_or_else(|| {
                anyhow::anyhow!("Background subtraction requested but no reference is loaded")
            })?;
            ensure!(
                bg.width == raw.width
                    && bg.height == raw.height
                    && bg.pixels.len() == raw.pixels.len(),
                "Background dimensions differ from camera frame"
            );
            Pixels::Difference(&raw.pixels, &bg.pixels)
        } else if self.config.tracking.dark_on_light {
            Pixels::Inverted(&raw.pixels)
        } else {
            Pixels::Raw(&raw.pixels)
        };

        {
            let mut scratch = self
                .scratch
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.track_into(0, pixels, &mut scratch, &mut out.left);
            self.track_into(1, pixels, &mut scratch, &mut out.right);
            self.track_into(2, pixels, &mut scratch, &mut out.head);
            self.track_into(3, pixels, &mut scratch, &mut out.abdomen);
        }

        out.schema_version = 1;
        out.instance.clear();
        out.instance.push_str(&self.config.instance);
        out.sequence = raw.sequence;
        out.timestamp_ns = raw.timestamp_ns;
        out.elapsed_ns = elapsed_ns;
        out.width = raw.width;
        out.height = raw.height;
        out.capture_fps = 0.0;
        out.processing_us = clock.elapsed().as_secs_f32() * 1e6;
        out.background_subtracted = subtract;
        out.left_minus_right_rad = out
            .left
            .angle_rad
            .zip(out.right.angle_rad)
            .map(|(l, r)| l - r);
        out.left_plus_right_rad = out
            .left
            .angle_rad
            .zip(out.right.angle_rad)
            .map(|(l, r)| l + r);
        Ok(())
    }

    pub fn process(
        &self,
        raw: &GrayFrame,
        background: Option<&GrayFrame>,
        elapsed_ns: u64,
    ) -> Result<Measurement> {
        let mut out = Measurement::default();
        self.process_into(raw, background, elapsed_ns, &mut out)?;
        Ok(out)
    }

    fn track_into(
        &self,
        index: usize,
        pixels: Pixels,
        scratch: &mut Scratch,
        state: &mut PartState,
    ) {
        let s = self.config.sectors()[index];
        if !s.enabled {
            state.reset_disabled();
            return;
        }
        let grid = &self.grids[index];
        let bands = grid.band_count;
        grid.profiles(pixels, s.method == Method::Centroid, bands, scratch);
        let coverage = grid.coverage_mean;
        let intensity = scratch.profile.iter().sum::<f32>() / grid.bins as f32;
        state.reset_for(grid.bins, s.max_edges, intensity, coverage);

        let origin = self.origin(index);
        let sense = self.sense(index);
        let relative = |a: f32| wrap_angle(a - origin) * sense;

        match s.method {
            Method::Edge | Method::WingBlur => {
                if s.method == Method::WingBlur {
                    grid.consensus_gradient(s.contrast_cap, scratch);
                } else {
                    smooth_gradient_into(
                        &scratch.profile,
                        &mut scratch.smooth,
                        &mut scratch.gradient,
                    );
                }
                let bins = grid.bins;
                state.peak_gradient = (0..bins)
                    .filter(|&i| grid.valid_bins[i])
                    .map(|i| scratch.gradient[i].abs())
                    .fold(0.0, f32::max);

                scratch.candidates.clear();
                for i in 0..bins {
                    if !grid.valid_bins[i] {
                        continue;
                    }
                    let g = scratch.gradient[i].abs();
                    if g <= 1e-7 || g < s.threshold {
                        continue;
                    }
                    let left_ok = i == 0 || g >= scratch.gradient[i - 1].abs();
                    let right_ok = i + 1 == bins
                        || g > scratch.gradient[i + 1].abs()
                        || (g == scratch.gradient[i + 1].abs() && !grid.valid_bins[i + 1]);
                    if left_ok && right_ok {
                        scratch.candidates.push(i);
                    }
                }
                // A clipped/monotonic signal may have its peak beside an invalid bin.
                if scratch.candidates.is_empty()
                    && let Some(i) = (0..bins)
                        .filter(|&i| {
                            grid.valid_bins[i]
                                && scratch.gradient[i].abs() > 1e-7
                                && scratch.gradient[i].abs() >= s.threshold
                        })
                        .max_by(|&a, &b| {
                            scratch.gradient[a]
                                .abs()
                                .total_cmp(&scratch.gradient[b].abs())
                                .then_with(|| b.cmp(&a))
                        })
                {
                    scratch.candidates.push(i);
                }

                if s.method == Method::WingBlur {
                    let bin_deg = s.span_deg / (bins - 1) as f32;
                    let window = ((s.spike_width_deg * 4.0)
                        .clamp(12.0, 45.0)
                        .min(s.span_deg / 3.0)
                        / bin_deg)
                        .round()
                        .max(2.0) as usize;
                    let half_window = (window / 2).max(2);

                    // Prefix sums in f64 give O(1) shoulder queries with zero cancellation.
                    scratch.cum_level.clear();
                    scratch.cum_valid.clear();
                    scratch.cum_level.push(0.0);
                    scratch.cum_valid.push(0);
                    let (mut sl, mut sv) = (0.0f64, 0u32);
                    for i in 0..bins {
                        if grid.bin_covered(i) {
                            sl += scratch.level[i] as f64;
                            sv += 1;
                        }
                        scratch.cum_level.push(sl);
                        scratch.cum_valid.push(sv);
                    }

                    let shoulder_at = |i: usize, win: usize, s_ref: &Scratch| -> f32 {
                        let a_lo = (i + 1).min(bins);
                        let a_hi = (i + 1 + win).min(bins);
                        let b_lo = i.saturating_sub(win);
                        let b_hi = i;
                        let na = s_ref.cum_valid[a_hi] - s_ref.cum_valid[a_lo];
                        let nb = s_ref.cum_valid[b_hi] - s_ref.cum_valid[b_lo];
                        let after = if na > 0 {
                            ((s_ref.cum_level[a_hi] - s_ref.cum_level[a_lo]) / na as f64) as f32
                        } else {
                            0.0
                        };
                        let before = if nb > 0 {
                            ((s_ref.cum_level[b_hi] - s_ref.cum_level[b_lo]) / nb as f64) as f32
                        } else {
                            0.0
                        };
                        let complete = (na.min(nb) as f32 * 2.0 / win as f32).min(1.0);
                        complete
                            * if s_ref.gradient[i] > 0.0 {
                                after - before
                            } else {
                                before - after
                            }
                    };

                    // Dual-scale shoulder rescues narrow 30 fps strobed wings on uneven
                    // illumination ramps while preserving wide-window blur dominance.
                    let floor = 1e-3 * s.contrast_cap;
                    let score_peak = |i: usize, s_ref: &Scratch| -> f32 {
                        let full = shoulder_at(i, window, s_ref);
                        let short = shoulder_at(i, half_window, s_ref);
                        let sh = full.max(0.40 * short).max(0.0);
                        s_ref.gradient[i].abs() * (sh + floor)
                    };

                    scratch.candidates.sort_unstable_by(|a, b| {
                        scratch.gradient[*b]
                            .abs()
                            .total_cmp(&scratch.gradient[*a].abs())
                            .then_with(|| a.cmp(b))
                    });

                    let same_unimodal_lobe = |i: usize, j: usize, grad: &[f32]| -> bool {
                        let (lo, hi) = if i < j { (i, j) } else { (j, i) };
                        let sign = grad[i];
                        let p_min = grad[i].abs().min(grad[j].abs());
                        let mut valley = p_min;
                        for &g in &grad[lo..=hi] {
                            if g * sign <= 0.0 {
                                return false;
                            }
                            valley = valley.min(g.abs());
                        }
                        valley >= 0.25 * p_min
                    };

                    // Collapse quantization ripples on a single ramp to its steepest
                    // inflection point, while splitting distinct peaks separated by a
                    // deep valley (< 0.5 * min(p1, p2)) so an adjacent sharp leg cannot
                    // swallow a nearby wing edge before shoulder scoring.
                    scratch.peaks.clear();
                    for idx in 0..scratch.candidates.len() {
                        let i = scratch.candidates[idx];
                        if scratch
                            .peaks
                            .iter()
                            .all(|&(j, _)| !same_unimodal_lobe(i, j, &scratch.gradient))
                        {
                            let sc = score_peak(i, scratch);
                            scratch.peaks.push((i, sc));
                        }
                    }

                    scratch.peaks.sort_unstable_by(|(a, sa), (b, sb)| {
                        sb.total_cmp(sa)
                            .then_with(|| {
                                scratch.gradient[*b]
                                    .abs()
                                    .total_cmp(&scratch.gradient[*a].abs())
                            })
                            .then_with(|| a.cmp(b))
                    });
                    scratch.candidates.clear();
                    scratch
                        .candidates
                        .extend(scratch.peaks.iter().map(|&(i, _)| i));
                    if state.filtered.capacity() < bins {
                        state.filtered.reserve(bins);
                    }
                    state.filtered.extend_from_slice(&scratch.level);
                } else {
                    scratch.candidates.sort_unstable_by(|a, b| {
                        scratch.gradient[*b]
                            .abs()
                            .total_cmp(&scratch.gradient[*a].abs())
                            .then_with(|| a.cmp(b))
                    });
                }

                let polarity = match s.primary_edge {
                    PrimaryEdge::Strongest => None,
                    PrimaryEdge::TowardHead => Some(-sense),
                    PrimaryEdge::TowardTail => Some(sense),
                };
                // Reject tiny numerical ripples (< 5% of peak_gradient, capped below real
                // 1-gray-level edges) when threshold == 0.
                let polarity_floor = s.threshold.max((0.05 * state.peak_gradient).min(2e-4));
                let by_polarity = polarity.and_then(|sign| {
                    scratch.candidates.iter().position(|&i| {
                        scratch.gradient[i] * sign > 0.0
                            && scratch.gradient[i].abs() >= polarity_floor
                    })
                });
                if let Some(k) = by_polarity {
                    let i = scratch.candidates.remove(k);
                    scratch.candidates.insert(0, i);
                }

                scratch.selected.clear();
                for &i in &scratch.candidates {
                    let same_lobe = scratch.selected.iter().any(|&j| {
                        scratch.gradient[i] * scratch.gradient[j] > 0.0
                            && scratch.gradient[i.min(j)..=i.max(j)]
                                .iter()
                                .all(|x| x * scratch.gradient[i] > 0.0)
                    });
                    if !same_lobe && scratch.selected.iter().all(|&j| j.abs_diff(i) > 4) {
                        // Three-point parabolic sub-bin refinement across valid neighbors.
                        let delta = if i > 0
                            && i + 1 < bins
                            && grid.valid_bins[i - 1]
                            && grid.valid_bins[i + 1]
                        {
                            let gm = scratch.gradient[i - 1].abs();
                            let g0 = scratch.gradient[i].abs();
                            let gp = scratch.gradient[i + 1].abs();
                            let denom = gm - 2.0 * g0 + gp;
                            if denom < -1e-12 {
                                (0.5 * (gm - gp) / denom).clamp(-0.5, 0.5)
                            } else {
                                0.0
                            }
                        } else {
                            0.0
                        };
                        let a = (s.start_deg + s.span_deg * (i as f32 + delta) / (bins - 1) as f32)
                            .to_radians();
                        state.image_angles.push(a);
                        state.angles_rad.push(relative(a));
                        state.gradients.push(scratch.gradient[i]);
                        scratch.selected.push(i);
                        if scratch.selected.len() == s.max_edges {
                            break;
                        }
                    }
                }

                if !state.image_angles.is_empty() {
                    let selected = match s.primary_edge {
                        PrimaryEdge::Strongest => 0,
                        _ if by_polarity.is_some() => 0,
                        // No edge of that polarity: choose the outermost one and
                        // rotate it to index 0 so ZMQ `angles_rad[0]` matches `angle_rad`.
                        PrimaryEdge::TowardHead => {
                            state
                                .angles_rad
                                .iter()
                                .enumerate()
                                .max_by(|(ia, a), (ib, b)| a.total_cmp(b).then_with(|| ib.cmp(ia)))
                                .unwrap()
                                .0
                        }
                        PrimaryEdge::TowardTail => {
                            state
                                .angles_rad
                                .iter()
                                .enumerate()
                                .min_by(|(ia, a), (ib, b)| a.total_cmp(b).then_with(|| ia.cmp(ib)))
                                .unwrap()
                                .0
                        }
                    };
                    if selected > 0 {
                        state.image_angles[..=selected].rotate_right(1);
                        state.angles_rad[..=selected].rotate_right(1);
                        state.gradients[..=selected].rotate_right(1);
                    }
                    state.image_angle_rad = Some(state.image_angles[0]);
                    state.angle_rad = Some(state.angles_rad[0]);
                    state.strength = state.gradients[0].abs();
                }
            }
            Method::Centroid => {
                let mut baseline = f32::INFINITY;
                let mut peak = 0.0_f32;
                let mut any_covered = false;
                for (i, &p) in scratch.profile.iter().enumerate() {
                    if grid.bin_covered(i) {
                        any_covered = true;
                        baseline = baseline.min(p);
                        peak = peak.max(p);
                    }
                }
                let contrast = if any_covered {
                    (peak - baseline).max(0.0)
                } else {
                    0.0
                };
                state.peak_gradient = contrast;
                let mut x = 0.0f32;
                let mut y = 0.0f32;
                let mut mass = 0.0f32;
                let mut radius = 0.0f32;
                for (i, &p) in scratch.profile.iter().enumerate() {
                    if !grid.bin_covered(i) {
                        continue;
                    }
                    let weight = (p - baseline - s.threshold).max(0.0);
                    let (cos_a, sin_a) = grid.cos_sin[i];
                    x += weight * cos_a;
                    y += weight * sin_a;
                    mass += weight;
                    radius += weight * scratch.radii[i];
                }
                if mass > 0.0 && contrast >= s.threshold && (x * x + y * y) > 1e-12 {
                    let a = atan2_f32(y, x);
                    state.image_angle_rad = Some(a);
                    state.angle_rad = Some(relative(a));
                    state.angles_rad.push(relative(a));
                    state.image_angles.push(a);
                    state.radius_px = Some(radius / mass);
                    state.strength = contrast;
                }
            }
        }
        state.profile.extend_from_slice(&scratch.profile);
    }

    fn origin(&self, index: usize) -> f32 {
        match index {
            0 | 1 => {
                // Kinefly's wing zero is outward perpendicular to the body
                // midline, even when asymmetric hinges are not level.
                let hinge = self.config.sectors()[index].hinge;
                let tail = self.config.tail;
                let dx = self.config.head.x - tail.x;
                let dy = self.config.head.y - tail.y;
                let t = ((hinge.x - tail.x) * dx + (hinge.y - tail.y) * dy) / (dx * dx + dy * dy);
                angle_to(
                    Point {
                        x: tail.x + t * dx,
                        y: tail.y + t * dy,
                    },
                    hinge,
                )
            }
            2 => angle_to(self.config.tail, self.config.head),
            _ => angle_to(self.config.head, self.config.tail),
        }
    }

    fn sense(&self, index: usize) -> f32 {
        if index >= 2 {
            return 1.0;
        }
        let f = Point {
            x: self.config.head.x - self.config.tail.x,
            y: self.config.head.y - self.config.tail.y,
        };
        let w = Point {
            x: self.config.tracking.right.hinge.x - self.config.tracking.left.hinge.x,
            y: self.config.tracking.right.hinge.y - self.config.tracking.left.hinge.y,
        };
        let handedness = (f.x * w.y - f.y * w.x).signum();
        if index == 0 { handedness } else { -handedness }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::sin_f32;

    #[test]
    fn fast_envelope_matches_a_direct_window_scan() {
        let profile: Vec<f32> = (0..97).map(|i| sin_f32((i * 37 % 23) as f32)).collect();
        for radius in [1, 2, 5, 13, 60] {
            for minimum in [true, false] {
                let direct: Vec<f32> = (0..profile.len())
                    .map(|i| {
                        let lo = i.saturating_sub(radius);
                        let hi = (i + radius).min(profile.len() - 1);
                        let w = profile[lo..=hi].iter().copied();
                        if minimum {
                            w.fold(f32::INFINITY, f32::min)
                        } else {
                            w.fold(f32::NEG_INFINITY, f32::max)
                        }
                    })
                    .collect();
                assert_eq!(envelope(&profile, radius, minimum), direct);
            }
        }
    }

    #[test]
    fn smooth_gradient_is_zero_for_constant_profiles() {
        assert!(smooth_gradient(&[0.42; 64]).iter().all(|&g| g == 0.0));
    }
}
