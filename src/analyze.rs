//! Track a whole video as fast as possible and summarise it: the engine of
//! `rekkefly track` and of the MCP `track_video` tool.
use crate::{
    config::{Config, Method, PrimaryEdge, SourceConfig},
    frame::GrayFrame,
    source,
    synth::{Scene, SceneOptions},
    tracker::{Measurement, Tracker},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Instant,
};

#[derive(Clone, Debug, Default)]
pub struct TrackOptions {
    /// Stop after this many frames.
    pub frames: Option<u64>,
    /// Use this detector for both wings instead of the config's.
    pub method: Option<Method>,
    /// Write one row per frame: angles in degrees and processing time.
    pub csv: Option<PathBuf>,
    /// Write every full measurement as JSON lines (the UDP format).
    pub jsonl: Option<PathBuf>,
    /// Use the video's own markers (a `.toml` beside it, or the Bogong moth
    /// example's) instead of the config's.
    pub video_markers: bool,
}

/// Angles over a run, in degrees.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct AngleStats {
    /// Frames with a measurement.
    pub valid: u64,
    pub mean: Option<f64>,
    pub sd: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

/// Running mean, spread and range of an angle, in degrees, using Welford's
/// numerically stable online recurrence.
#[derive(Default)]
pub struct Accumulator {
    n: u64,
    mean: f64,
    m2: f64,
    min: f64,
    max: f64,
}

impl Accumulator {
    /// Add an angle in radians; `None` (no measurement) is skipped.
    pub fn add(&mut self, value: Option<f32>) {
        let Some(v) = value.map(|v| v.to_degrees() as f64) else {
            return;
        };
        if self.n == 0 {
            (self.min, self.max) = (v, v);
        } else {
            self.min = self.min.min(v);
            self.max = self.max.max(v);
        }
        self.n += 1;
        let delta = v - self.mean;
        self.mean += delta / self.n as f64;
        let delta2 = v - self.mean;
        self.m2 += delta * delta2;
    }

    pub fn stats(&self) -> AngleStats {
        if self.n == 0 {
            return AngleStats::default();
        }
        let variance = (self.m2 / self.n as f64).max(0.0);
        let round = |v: f64| (v * 100.0).round() / 100.0;
        AngleStats {
            valid: self.n,
            mean: Some(round(self.mean)),
            sd: Some(round(variance.sqrt())),
            min: Some(round(self.min)),
            max: Some(round(self.max)),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Timing {
    /// Frames per second for the whole run, decoding included.
    pub frames_per_second: f64,
    pub seconds: f64,
    /// Tracking time per frame, microseconds.
    pub mean_us: f64,
    pub p99_us: f64,
    pub max_us: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Summary {
    pub video: String,
    pub frames: u64,
    pub width: u32,
    pub height: u32,
    /// The detectors used for the left and right wings.
    pub method: [Method; 2],
    /// Whether the video's own markers were used.
    pub video_markers: bool,
    pub timing: Timing,
    pub left: AngleStats,
    pub right: AngleStats,
    pub left_minus_right: AngleStats,
    pub head: AngleStats,
    pub abdomen: AngleStats,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub csv: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jsonl: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
struct RecordedFrameStamp {
    segment: u32,
    frame_in_segment: u32,
    sequence: u64,
    timestamp_ns: u64,
}

/// Load hardware frame timestamps from a sibling `frames.jsonl` when `video`
/// is a recorded take segment (`video-NNNN.avi` or single-segment `frames.jsonl`).
fn load_segment_stamps(video: &Path) -> Option<(u64, Vec<RecordedFrameStamp>)> {
    let resolved = video
        .canonicalize()
        .ok()
        .unwrap_or_else(|| video.to_path_buf());
    let stamps_path = resolved.parent()?.join("frames.jsonl");
    let file = std::fs::File::open(stamps_path).ok()?;
    let mut all = Vec::new();
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(stamp) = serde_json::from_str::<RecordedFrameStamp>(trimmed) else {
            // Stop cleanly on a crash-truncated final JSON line while keeping
            // all earlier complete stamps.
            break;
        };
        all.push(stamp);
    }
    if all.is_empty() {
        return None;
    }
    let stem = resolved.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let target_segment = if let Some(rest) = stem.strip_prefix("video-") {
        rest.parse::<u32>().ok()?
    } else if stem == "video" || all.iter().all(|s| s.segment == 0) {
        0
    } else {
        return None;
    };
    let origin_ns = all.iter().map(|s| s.timestamp_ns).min()?;
    let mut seg: Vec<RecordedFrameStamp> = all
        .into_iter()
        .filter(|s| s.segment == target_segment)
        .collect();
    if seg.is_empty() {
        return None;
    }
    seg.sort_by_key(|s| s.frame_in_segment);
    Some((origin_ns, seg))
}

/// The config that `track` uses for `video`: `config` (or the defaults) with
/// the video as its source, its own markers if asked, and `method`.
pub fn video_config(
    video: &Path,
    config: Option<&Config>,
    options: &TrackOptions,
) -> Result<(Config, bool)> {
    // Relative to here, not to the config's folder.
    let video = &video
        .canonicalize()
        .with_context(|| format!("Video {}", video.display()))?;
    let mut c = config.cloned().unwrap_or_default();
    let (mut width, mut height, mut fps) = c.source.dimensions();
    // Without a config, track at the video's own size and rate.
    if config.is_none()
        && crate::avi::is_avi(video)
        && let Ok(reader) = crate::avi::AviReader::open(video)
    {
        let info = reader.info();
        (width, height) = (info.width, info.height);
        fps = (info.fps.round() as u32).max(1);
    }
    c.source = SourceConfig::Video {
        path: video.to_string_lossy().into_owned(),
        width,
        height,
        fps,
        repeat: false,
        realtime: false,
    };
    if config.is_none() {
        // The default markers, scaled to the video's size.
        c = c.with_geometry_of(&Config::default()).unwrap_or(c);
    }
    let mut own = false;
    if options.video_markers
        && let Some(markers) = source::sample_config(video).and_then(|e| c.with_geometry_of(&e))
    {
        c = markers;
        own = true;
    }
    if let Some(method) = options.method {
        c.tracking.left.method = method;
        c.tracking.right.method = method;
    }
    c.validate()?;
    Ok((c, own))
}

/// Track every frame of `video`. `config_path` resolves the background and
/// relative paths; the config file itself is never written.
pub fn track(
    video: &Path,
    config: Option<&Config>,
    config_path: &Path,
    options: &TrackOptions,
) -> Result<Summary> {
    ensure!(
        video.is_file(),
        "Video file does not exist: {}",
        video.display()
    );
    ensure!(
        options.frames.is_none_or(|n| n > 0),
        "frames must be positive"
    );
    let (config, own) = video_config(video, config, options)?;
    let (w, h, _) = config.source.dimensions();
    let background = if config.tracking.subtract_background {
        let path = config.resolve(config_path, &config.tracking.background_path);
        Some(GrayFrame::load(&path).with_context(|| format!("Background {}", path.display()))?)
    } else {
        None
    };
    let segment_stamps = load_segment_stamps(video);
    let child: source::ChildControl = Arc::new(Mutex::new(None));
    let mut opened = source::open(&config, config_path, child)?.source;
    let tracker = Tracker::new(&config, w, h);
    let mut csv = options
        .csv
        .as_deref()
        .map(|p| {
            std::fs::File::create(p)
                .map(std::io::BufWriter::new)
                .with_context(|| format!("Create {}", p.display()))
        })
        .transpose()?;
    if let Some(out) = &mut csv {
        writeln!(
            out,
            "frame,seconds,left_deg,right_deg,left_minus_right_deg,left_plus_right_deg,head_deg,abdomen_deg,processing_us"
        )?;
    }
    let mut jsonl = options
        .jsonl
        .as_deref()
        .map(|p| {
            std::fs::File::create(p)
                .map(std::io::BufWriter::new)
                .with_context(|| format!("Create {}", p.display()))
        })
        .transpose()?;
    let fps = config.source.dimensions().2.max(1) as f64;
    let stop = AtomicBool::new(false);
    let start = Instant::now();
    let mut stats: [Accumulator; 5] = Default::default();
    let mut times = Vec::new();
    let mut frames = 0u64;
    let mut m = Measurement::default();
    let degrees = |v: Option<f32>| {
        v.map(|v| format!("{:.3}", v.to_degrees()))
            .unwrap_or_default()
    };
    while options.frames.is_none_or(|n| frames < n) {
        let Some(mut frame) = opened.next_frame(&stop)? else {
            break;
        };
        let (frame_col, elapsed_ns, seconds_col) = if let Some((origin_ns, stamps)) =
            &segment_stamps
            && let Some(stamp) = stamps.get(frames as usize)
        {
            frame.sequence = stamp.sequence;
            frame.timestamp_ns = stamp.timestamp_ns;
            let elapsed = stamp.timestamp_ns.saturating_sub(*origin_ns);
            (stamp.sequence, elapsed, elapsed as f64 / 1e9)
        } else {
            let secs = frames as f64 / fps;
            let elapsed = (secs * 1e9).round() as u64;
            (frames, elapsed, secs)
        };
        tracker.process_into(&frame, background.as_ref(), elapsed_ns, &mut m)?;
        for (s, v) in stats.iter_mut().zip([
            m.left.angle_rad,
            m.right.angle_rad,
            m.left_minus_right_rad,
            m.head.angle_rad,
            m.abdomen.angle_rad,
        ]) {
            s.add(v);
        }
        times.push(m.processing_us);
        if let Some(out) = &mut csv {
            writeln!(
                out,
                "{frame_col},{seconds_col:.4},{},{},{},{},{},{},{:.1}",
                degrees(m.left.angle_rad),
                degrees(m.right.angle_rad),
                degrees(m.left_minus_right_rad),
                degrees(m.left_plus_right_rad),
                degrees(m.head.angle_rad),
                degrees(m.abdomen.angle_rad),
                m.processing_us
            )?;
        }
        if let Some(out) = &mut jsonl {
            serde_json::to_writer(&mut *out, &m)?;
            out.write_all(b"\n")?;
        }
        frames += 1;
    }
    ensure!(
        frames > 0,
        "No frames could be read from {}",
        video.display()
    );
    if let Some(out) = &mut csv {
        out.flush()?;
    }
    if let Some(out) = &mut jsonl {
        out.flush()?;
    }
    let seconds = start.elapsed().as_secs_f64();
    let mean = times.iter().map(|&t| t as f64).sum::<f64>() / times.len() as f64;
    times.sort_by(f32::total_cmp);
    let p99 = times[((times.len() - 1) as f64 * 0.99).round() as usize] as f64;
    let round = |v: f64| (v * 10.0).round() / 10.0;
    let [left, right, left_minus_right, head, abdomen] = stats.map(|s| s.stats());
    Ok(Summary {
        video: video.to_string_lossy().into_owned(),
        frames,
        width: w,
        height: h,
        method: [config.tracking.left.method, config.tracking.right.method],
        video_markers: own,
        timing: Timing {
            frames_per_second: round(frames as f64 / seconds.max(1e-9)),
            seconds: (seconds * 1000.0).round() / 1000.0,
            mean_us: round(mean),
            p99_us: round(p99),
            max_us: round(*times.last().unwrap() as f64),
        },
        left,
        right,
        left_minus_right,
        head,
        abdomen,
        csv: options.csv.clone(),
        jsonl: options.jsonl.clone(),
    })
}

#[derive(Clone, Debug, Serialize)]
pub struct Benchmark {
    pub frames: u64,
    pub width: u32,
    pub height: u32,
    pub angle_bins: usize,
    pub radial_samples: usize,
    pub sectors: usize,
    /// Tracking time per frame, microseconds.
    pub mean_us: f64,
    pub frames_per_second: f64,
}

/// Time the tracker on a fixed synthetic frame; acquires no camera.
/// Includes foreground preparation and tracking; excludes acquisition,
/// GUI, serialization and output.
pub fn benchmark(config: &Config, count: u64) -> Result<Benchmark> {
    ensure!(count > 0, "Benchmark frame count must be positive");
    let (w, h, fps) = config.source.dimensions();
    let demo = source::DemoSource::new(w, h, fps, 1.0);
    let raw = demo.render(0.031, 0);
    let bg = demo.blank_frame();
    let tracker = Tracker::new(config, w, h);
    let mut m = Measurement::default();
    for _ in 0..20 {
        tracker.process_into(&raw, Some(&bg), 0, &mut m)?;
        std::hint::black_box(&m);
    }
    let start = Instant::now();
    for _ in 0..count {
        tracker.process_into(&raw, Some(&bg), 0, &mut m)?;
        std::hint::black_box(&m);
    }
    let seconds = start.elapsed().as_secs_f64();
    Ok(Benchmark {
        frames: count,
        width: w,
        height: h,
        angle_bins: config.tracking.angle_bins,
        radial_samples: config.tracking.radial_samples,
        sectors: config.sectors().iter().filter(|s| s.enabled).count(),
        mean_us: (seconds * 1e7 / count as f64).round() / 10.0,
        frames_per_second: (count as f64 / seconds).round(),
    })
}

/// Options for offline synthetic ground-truth detector evaluation.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SyntheticEvalOptions {
    pub frames: u64,
    pub width: u32,
    pub height: u32,
    pub method: Option<Method>,
    pub subtract_background: bool,
    pub scenario: Option<String>,
    pub noise: Option<f32>,
}

impl Default for SyntheticEvalOptions {
    fn default() -> Self {
        Self {
            frames: 120,
            width: 640,
            height: 480,
            method: None,
            subtract_background: false,
            scenario: None,
            noise: None,
        }
    }
}

fn error_percentiles(values: &mut [f32]) -> Value {
    if values.is_empty() {
        return json!({
            "median_deg": Value::Null,
            "p95_deg": Value::Null,
            "p99_deg": Value::Null,
            "max_deg": Value::Null,
        });
    }
    values.sort_by(f32::total_cmp);
    let round3 = |v: f32| ((v as f64) * 1000.0).round() / 1000.0;
    let at = |q: f64| values[((values.len() - 1) as f64 * q).round() as usize];
    json!({
        "median_deg": round3(at(0.50)),
        "p95_deg": round3(at(0.95)),
        "p99_deg": round3(at(0.99)),
        "max_deg": round3(*values.last().unwrap()),
    })
}

/// Evaluate detector accuracy and speed against deterministic synthetic
/// intrusion scenarios with known leading-edge ground truth.
pub fn evaluate_synthetic(config: Option<&Config>, options: &SyntheticEvalOptions) -> Value {
    try_evaluate_synthetic(config, options).unwrap_or_else(|e| json!({ "error": format!("{e:#}") }))
}

/// Fallible variant of [`evaluate_synthetic`] validating scenario names.
pub fn try_evaluate_synthetic(
    config: Option<&Config>,
    options: &SyntheticEvalOptions,
) -> Result<Value> {
    let frames = options.frames.clamp(1, 10_000);
    let (default_w, default_h) = config
        .map(|c| {
            let (w, h, _) = c.source.dimensions();
            (w, h)
        })
        .unwrap_or((options.width, options.height));
    let width = if options.width == 640 && config.is_some() {
        default_w
    } else {
        options.width
    }
    .clamp(64, 4096);
    let height = if options.height == 480 && config.is_some() {
        default_h
    } else {
        options.height
    }
    .clamp(64, 4096);
    let mut base = SceneOptions::default();
    if let Some(n) = options.noise.filter(|v| v.is_finite()) {
        base.noise = n.clamp(0.0, 64.0);
    }
    let full_suite: [(&str, &str, SceneOptions, bool); 6] = [
        (
            "clean_flight",
            "clean",
            SceneOptions {
                antennae: false,
                legs: false,
                leg_kicks: false,
                ..base.clone()
            },
            false,
        ),
        ("legs_and_kicks", "legs_kicks", base.clone(), false),
        (
            "antennae_in_sector",
            "antennae",
            SceneOptions {
                leg_kicks: false,
                ..base.clone()
            },
            true,
        ),
        (
            "front_legs_reaching",
            "reaching_legs",
            SceneOptions {
                reaching_legs: true,
                ..base.clone()
            },
            true,
        ),
        (
            "faint_wings_and_legs",
            "faint_wings",
            SceneOptions {
                wing_contrast: 0.06,
                ..base.clone()
            },
            true,
        ),
        (
            "noisy_faint_reaching",
            "noisy_faint_reaching",
            SceneOptions {
                wing_contrast: 0.07,
                noise: options.noise.unwrap_or(3.0).clamp(0.0, 64.0),
                reaching_legs: true,
                ..base
            },
            true,
        ),
    ];

    let selected: Vec<(String, SceneOptions, bool)> = match options
        .scenario
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
    {
        None => full_suite
            .into_iter()
            .map(|(canonical, _, opts, wide)| (canonical.to_owned(), opts, wide))
            .collect(),
        Some(req) => {
            let matched: Vec<_> = full_suite
                .into_iter()
                .filter(|(canonical, alias, _, _)| *canonical == req || *alias == req)
                .map(|(_, _, opts, wide)| (req.to_owned(), opts, wide))
                .collect();
            ensure!(
                !matched.is_empty(),
                "Unknown scenario {req:?}; choose clean, legs_kicks, antennae, reaching_legs, faint_wings, noisy_faint_reaching, or all"
            );
            matched
        }
    };

    let mut all_wing_errors = Vec::new();
    let mut all_lr_errors = Vec::new();
    let mut all_times_us = Vec::new();
    let mut total_wrong = 0usize;
    let mut total_missing = 0usize;
    let suite_len = selected.len();
    let mut scenario_rows = Vec::with_capacity(suite_len);
    let wall_start = Instant::now();
    let mut used_methods = [Method::WingBlur; 2];

    for (name, scene_opts, wide) in selected {
        let scene = Scene::new(width, height, scene_opts);
        let mut c = config.cloned().unwrap_or_else(Config::demo);
        if config.is_none() {
            scene.configure(&mut c);
            let scale = width as f32 / 640.0;
            let reach = if wide { 100.0 } else { 85.0 };
            for (i, s) in [&mut c.tracking.left, &mut c.tracking.right]
                .into_iter()
                .enumerate()
            {
                s.enabled = true;
                s.start_deg = if i == 0 { 135.0 } else { -reach };
                s.span_deg = 45.0 + reach;
                s.inner_radius = 55.0 * scale;
                s.outer_radius = 185.0 * scale;
                if let Some(method) = options.method {
                    s.method = method;
                }
                s.threshold = 0.0;
                s.max_edges = 2;
                s.primary_edge = PrimaryEdge::Strongest;
            }
            c.tracking.head.enabled = false;
            c.tracking.abdomen.enabled = false;
        } else if let Some(method) = options.method {
            c.tracking.left.method = method;
            c.tracking.right.method = method;
        }
        c.tracking.subtract_background = options.subtract_background;
        used_methods = [c.tracking.left.method, c.tracking.right.method];

        let tracker = Tracker::new(&c, width, height);
        let background = options.subtract_background.then(|| scene.empty());
        let mut wing_errors = Vec::with_capacity(frames as usize * 2);
        let mut lr_errors = Vec::with_capacity(frames as usize);
        let mut times_us = Vec::with_capacity(frames as usize);
        let mut stats: [Accumulator; 3] = Default::default();
        let mut missing = 0usize;
        let mut m = Measurement::default();
        let scenario_start = Instant::now();

        for k in 0..frames {
            let t = k as f32 / 30.0;
            let raw = scene.render(t, k);
            let truth = scene.truth(t);
            let elapsed_ns = (k * 1_000_000_000) / 30;
            if tracker
                .process_into(&raw, background.as_ref(), elapsed_ns, &mut m)
                .is_err()
            {
                missing += 2;
                continue;
            }
            times_us.push(m.processing_us);
            stats[0].add(m.left.angle_rad);
            stats[1].add(m.right.angle_rad);
            stats[2].add(m.left_minus_right_rad);
            for (wing, part) in [&m.left, &m.right].into_iter().enumerate() {
                match part.angle_rad {
                    Some(a) => wing_errors.push((a - truth.front[wing]).abs().to_degrees()),
                    None => missing += 1,
                }
            }
            if let Some(lr) = m.left_minus_right_rad {
                let truth_lr = truth.front[0] - truth.front[1];
                lr_errors.push((lr - truth_lr).abs().to_degrees());
            }
        }
        let scenario_secs = scenario_start.elapsed().as_secs_f64();

        let wrong = wing_errors.iter().filter(|&&e| e > 4.0).count() + missing;
        total_wrong += wrong;
        total_missing += missing;
        all_wing_errors.extend_from_slice(&wing_errors);
        all_lr_errors.extend_from_slice(&lr_errors);
        all_times_us.extend_from_slice(&times_us);

        let wing_pct = error_percentiles(&mut wing_errors);
        let lr_pct = error_percentiles(&mut lr_errors);
        let round1 = |v: f64| (v * 10.0).round() / 10.0;
        let (mean_us, p99_us, max_us) = if times_us.is_empty() {
            (0.0, 0.0, 0.0)
        } else {
            let mean = times_us.iter().map(|&u| u as f64).sum::<f64>() / times_us.len() as f64;
            times_us.sort_by(f32::total_cmp);
            let p99 = times_us[((times_us.len() - 1) as f64 * 0.99).round() as usize] as f64;
            let max = *times_us.last().unwrap() as f64;
            (round1(mean), round1(p99), round1(max))
        };
        let [left_stats, right_stats, lr_stats] = stats.map(|s| s.stats());
        scenario_rows.push(json!({
            "scenario": name,
            "frames": frames,
            "wing_samples": frames * 2,
            "wing_observations": frames * 2,
            "wrong_over_4_deg": wrong,
            "missing": missing,
            "median_error_deg": wing_pct["median_deg"],
            "p95_error_deg": wing_pct["p95_deg"],
            "worst_error_deg": wing_pct["max_deg"],
            "wing_error_deg": wing_pct,
            "left_minus_right_error_deg": lr_pct,
            "mean_processing_us": mean_us,
            "timing": Timing {
                frames_per_second: round1(frames as f64 / scenario_secs.max(1e-9)),
                seconds: (scenario_secs * 1000.0).round() / 1000.0,
                mean_us,
                p99_us,
                max_us,
            },
            "angles_deg": {
                "left": left_stats,
                "right": right_stats,
                "left_minus_right": lr_stats,
            },
        }));
    }

    let elapsed_s = wall_start.elapsed().as_secs_f64();
    let total_frames = frames * suite_len as u64;
    let round1 = |v: f64| (v * 10.0).round() / 10.0;
    let timing = if all_times_us.is_empty() {
        json!({
            "mean_us": 0.0,
            "p99_us": 0.0,
            "max_us": 0.0,
            "frames_per_second": 0.0,
        })
    } else {
        let mean = all_times_us.iter().map(|&t| t as f64).sum::<f64>() / all_times_us.len() as f64;
        all_times_us.sort_by(f32::total_cmp);
        let p99 = all_times_us[((all_times_us.len() - 1) as f64 * 0.99).round() as usize] as f64;
        let max = *all_times_us.last().unwrap() as f64;
        json!({
            "mean_us": round1(mean),
            "p99_us": round1(p99),
            "max_us": round1(max),
            "frames_per_second": round1(total_frames as f64 / elapsed_s.max(1e-9)),
        })
    };

    Ok(json!({
        "mode": "synthetic_ground_truth",
        "frames_per_scenario": frames,
        "total_frames": total_frames,
        "width": width,
        "height": height,
        "method": used_methods,
        "subtract_background": options.subtract_background,
        "wrong_over_4_deg": total_wrong,
        "missing": total_missing,
        "wing_error_deg": error_percentiles(&mut all_wing_errors),
        "left_minus_right_error_deg": error_percentiles(&mut all_lr_errors),
        "timing": timing,
        "scenarios": scenario_rows,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::avi::{AviWriter, VideoFormat};

    #[test]
    fn welford_accumulator_has_zero_spread_on_large_constant_stream() {
        let mut acc = Accumulator::default();
        let angle = 42.125_f32.to_radians();
        for _ in 0..100_000 {
            acc.add(Some(angle));
        }
        acc.add(None);
        let stats = acc.stats();
        assert_eq!(stats.valid, 100_000);
        assert_eq!(stats.sd, Some(0.0));
        assert_eq!(stats.mean, Some(42.13));
        assert_eq!(stats.min, Some(42.13));
        assert_eq!(stats.max, Some(42.13));
    }

    #[test]
    fn track_replays_frames_jsonl_timestamps_across_segments_and_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let scene = Scene::new(160, 120, SceneOptions::default());
        let seg1 = dir.path().join("video-0001.avi");
        let mut writer = AviWriter::create(&seg1, 160, 120, 30, 1, VideoFormat::Raw).unwrap();
        for k in 0..3 {
            let f = scene.render(k as f32 / 30.0, k);
            writer.write(&f.pixels).unwrap();
        }
        writer.finish().unwrap();

        // Segment 0 started at 10.0s; segment 1 has frames at +1.0s, +1.25s (dropped gap), +1.30s.
        let stamps = [
            json!({"segment": 0, "frame_in_segment": 0, "sequence": 0, "timestamp_ns": 10_000_000_000u64}),
            json!({"segment": 1, "frame_in_segment": 0, "sequence": 30, "timestamp_ns": 11_000_000_000u64}),
            json!({"segment": 1, "frame_in_segment": 1, "sequence": 37, "timestamp_ns": 11_250_000_000u64}),
            json!({"segment": 1, "frame_in_segment": 2, "sequence": 39, "timestamp_ns": 11_300_000_000u64}),
        ];
        let mut jf = std::fs::File::create(dir.path().join("frames.jsonl")).unwrap();
        for s in stamps {
            writeln!(jf, "{s}").unwrap();
        }

        let csv_path = dir.path().join("out.csv");
        let jsonl_path = dir.path().join("out.jsonl");
        let opts = TrackOptions {
            csv: Some(csv_path.clone()),
            jsonl: Some(jsonl_path.clone()),
            ..Default::default()
        };
        let summary = track(&seg1, None, &dir.path().join("unused.toml"), &opts).unwrap();
        assert_eq!(summary.frames, 3);

        let csv_text = std::fs::read_to_string(&csv_path).unwrap();
        let rows: Vec<&str> = csv_text.lines().skip(1).collect();
        assert_eq!(rows.len(), 3);
        assert!(rows[0].starts_with("30,1.0000,"), "row 0: {}", rows[0]);
        assert!(rows[1].starts_with("37,1.2500,"), "row 1: {}", rows[1]);
        assert!(rows[2].starts_with("39,1.3000,"), "row 2: {}", rows[2]);

        let json_rows: Vec<Value> = std::fs::read_to_string(&jsonl_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(json_rows[0]["sequence"], 30);
        assert_eq!(json_rows[0]["timestamp_ns"], 11_000_000_000u64);
        assert_eq!(json_rows[0]["elapsed_ns"], 1_000_000_000u64);
        assert_eq!(json_rows[1]["sequence"], 37);
        assert_eq!(json_rows[1]["elapsed_ns"], 1_250_000_000u64);
    }

    #[test]
    fn evaluate_synthetic_reports_zero_wrong_for_wing_blur() {
        let opts = SyntheticEvalOptions {
            frames: 15,
            width: 320,
            height: 240,
            method: Some(Method::WingBlur),
            subtract_background: false,
            ..Default::default()
        };
        let report = evaluate_synthetic(None, &opts);
        assert_eq!(report["wrong_over_4_deg"], 0, "{report}");
        assert_eq!(report["missing"], 0, "{report}");
        assert_eq!(report["scenarios"].as_array().unwrap().len(), 6);
        assert!(report["wing_error_deg"]["median_deg"].as_f64().unwrap() < 1.0);
        assert!(report["timing"]["mean_us"].as_f64().unwrap() > 0.0);
    }
}
