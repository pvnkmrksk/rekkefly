//! Launch several independent rigs from one manifest (`rigs.toml`).
//!
//! Each `[[rigs]]` entry runs as its own process with its own window (or
//! headless), camera, ports, background and recordings. Settings in the
//! manifest (label, serial, device or video, ports, layout) apply to that run;
//! markers and detector settings live in the rig's own config file, which is
//! created from defaults the first time if it does not exist.
use crate::{
    camera::CameraEntry,
    config::{
        Config, Overrides, SourceConfig, atomic_write, camera_source_with_serial, merge_table,
    },
    installation::next_rig,
    lock::ConfigLock,
    recording::safe_name,
    tiling::{
        DEFAULT_GAP, GridSlot, GridSpec, LayoutMode, MAX_GRID_CELLS, MAX_GRID_DIMENSION,
        cascade_offset, default_decorations, default_work_area, plan_slot, square_columns,
    },
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub const VR_BASE_ZMQ_PORT: u16 = 9871;
pub const VR_MAX_RIGS: u16 = 16;

/// Window arrangement for multi-rig GUI launches (`[layout]` in `rigs.toml`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LayoutConfig {
    /// `"grid"` (default), `"cascade"`, or `"free"`.
    pub mode: LayoutMode,
    /// Optional fixed column count (`1..=16`). Auto-computed as `ceil(sqrt(N))` when omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<usize>,
    /// Optional fixed row count (`1..=16`). Auto-computed from `columns` and `N` when omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<usize>,
    /// Target monitor index (`0` = primary).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor: Option<usize>,
    /// Logical spacing in points between adjacent tiles.
    pub gap: f32,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            mode: LayoutMode::Grid,
            columns: None,
            rows: None,
            monitor: None,
            gap: DEFAULT_GAP,
        }
    }
}

impl LayoutConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self, total_slots: usize) -> Result<GridSpec> {
        ensure!(
            self.gap.is_finite() && (0.0..=64.0).contains(&self.gap),
            "layout.gap must be 0–64 logical points"
        );
        if let Some(cols) = self.columns {
            ensure!(
                (1..=MAX_GRID_DIMENSION).contains(&cols),
                "layout.columns must be 1–{MAX_GRID_DIMENSION}"
            );
        }
        if let Some(rows) = self.rows {
            ensure!(
                (1..=MAX_GRID_DIMENSION).contains(&rows),
                "layout.rows must be 1–{MAX_GRID_DIMENSION}"
            );
        }
        if let Some(monitor) = self.monitor {
            ensure!(monitor <= 32, "layout.monitor must be 0–32");
        }
        ensure!(
            (1..=MAX_GRID_CELLS).contains(&total_slots),
            "Rig layout supports 1–{MAX_GRID_CELLS} slots (got {total_slots})"
        );
        match self.mode {
            LayoutMode::Free | LayoutMode::Cascade => Ok(GridSpec::Off),
            LayoutMode::Grid => match (self.columns, self.rows) {
                (None, None) => Ok(GridSpec::Auto),
                (Some(cols), Some(rows)) => {
                    ensure!(
                        cols * rows >= total_slots,
                        "layout grid {cols}x{rows} has {} cells, fewer than {total_slots} rig slot(s)",
                        cols * rows
                    );
                    Ok(GridSpec::Fixed {
                        columns: cols,
                        rows,
                    })
                }
                (Some(cols), None) => {
                    let rows = total_slots.div_ceil(cols);
                    ensure!(
                        rows <= MAX_GRID_DIMENSION,
                        "layout.columns = {cols} requires {rows} rows (max {MAX_GRID_DIMENSION})"
                    );
                    Ok(GridSpec::Fixed {
                        columns: cols,
                        rows,
                    })
                }
                (None, Some(rows)) => {
                    let cols = total_slots.div_ceil(rows);
                    ensure!(
                        cols <= MAX_GRID_DIMENSION,
                        "layout.rows = {rows} requires {cols} columns (max {MAX_GRID_DIMENSION})"
                    );
                    Ok(GridSpec::Fixed {
                        columns: cols,
                        rows,
                    })
                }
            },
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigSet {
    #[serde(default, skip_serializing_if = "LayoutConfig::is_default")]
    pub layout: LayoutConfig,
    pub rigs: Vec<RigEntry>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigEntry {
    /// Name shown in the window title, logs and recording folders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// This rig's config file (markers, detector, background). Defaults to
    /// `<label>.toml` beside the manifest; created if missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<PathBuf>,
    /// Camera: "auto", a number from `rekkefly --list-cameras`, a hardware ID,
    /// a device path, or a unique camera name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Exact USB camera hardware serial number (preferred for multi-rig setups).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    /// Replay this video instead of a camera (relative to the manifest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<PathBuf>,
    /// Explicit 0-based grid tile slot (`0..N`). Assigned sequentially if omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<usize>,
    /// Kinefly-format ZMQ publisher port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zmq_port: Option<u16>,
    /// Local UDP sender port for full measurements.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub udp_port: Option<u16>,
    /// UDP receiver IP:port for full measurements.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub udp_target: Option<String>,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub record: bool,
}

fn enabled() -> bool {
    true
}

/// Parse a `VR1`..`VR16` arena label (case-insensitive), returning `Some(1..=16)`.
pub fn vr_number(label: &str) -> Option<u16> {
    let trimmed = label.trim();
    let tail = trimmed
        .strip_prefix("VR")
        .or_else(|| trimmed.strip_prefix("vr"))
        .or_else(|| trimmed.strip_prefix("Vr"))
        .or_else(|| trimmed.strip_prefix("vR"))?;
    if tail.is_empty() || tail.starts_with('0') {
        return None;
    }
    let n: u16 = tail.parse().ok()?;
    (1..=VR_MAX_RIGS).contains(&n).then_some(n)
}

/// Canonical ZMQ publisher port (`9871..=9886`) for `VR1`..`VR16`.
pub fn vr_zmq_port(number: u16) -> Result<u16> {
    ensure!(
        (1..=VR_MAX_RIGS).contains(&number),
        "VR preset number must be 1–{VR_MAX_RIGS} (got {number})"
    );
    Ok(VR_BASE_ZMQ_PORT + (number - 1))
}

/// Build a canonical `RigEntry` for `VR1`..`VR16` (`ZMQ 9871..9886`, `UDP 5501..5516 -> 5601..5616`).
pub fn vr_preset(number: u16, serial: Option<String>) -> Result<RigEntry> {
    let zmq = vr_zmq_port(number)?;
    if let Some(s) = &serial {
        ensure!(
            crate::camera::validate_serial(s),
            "Invalid camera serial {s:?} for VR{number}"
        );
    }
    let step = number - 1;
    Ok(RigEntry {
        label: Some(format!("VR{number}")),
        config: None,
        device: serial.is_none().then(|| step.to_string()),
        serial,
        video: None,
        slot: Some(step as usize),
        zmq_port: Some(zmq),
        udp_port: Some(5501 + step),
        udp_target: Some(format!("127.0.0.1:{}", 5601 + step)),
        enabled: true,
        record: false,
    })
}

/// Build a complete `RigSet` for `VR1..VR{count}` (`1..=16`) with automatic grid layout.
pub fn vr_preset_set(count: usize) -> Result<RigSet> {
    ensure!(
        (1..=VR_MAX_RIGS as usize).contains(&count),
        "VR preset count must be 1–{VR_MAX_RIGS} (got {count})"
    );
    let rigs = (1..=count as u16)
        .map(|n| vr_preset(n, None))
        .collect::<Result<Vec<_>>>()?;
    Ok(RigSet {
        layout: LayoutConfig::default(),
        rigs,
    })
}

/// One rig ready to start: its config file, effective settings, grid slot and overrides.
#[derive(Clone, Debug)]
pub struct Rig {
    pub path: PathBuf,
    pub config: Config,
    pub overrides: Overrides,
    pub record: bool,
    pub slot: usize,
}

impl RigSet {
    pub fn load(path: &Path) -> Result<Self> {
        toml::from_str(
            &fs::read_to_string(path)
                .with_context(|| format!("Read rig manifest {}", path.display()))?,
        )
        .with_context(|| format!("Parse rig manifest {}", path.display()))
    }

    /// Atomically write `rigs.toml`, preserving existing comments and `[[rigs]]` entry formatting.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let fresh = toml::to_string_pretty(self)?;
        let contents = fs::read_to_string(path)
            .ok()
            .and_then(|old| old.parse::<toml_edit::DocumentMut>().ok())
            .and_then(|mut document| {
                let new = fresh.parse::<toml_edit::DocumentMut>().ok()?;
                merge_table(document.as_table_mut(), new.as_table());
                Some(document.to_string())
            })
            .unwrap_or(fresh);
        atomic_write(path, contents.as_bytes())
            .with_context(|| format!("Save rig manifest {}", path.display()))
    }

    /// Complete preflight before opening cameras or starting any children.
    /// Creates missing rig configs, then rejects any shared camera, port,
    /// label, grid slot, background or log file.
    pub fn resolve(&self, manifest: &Path, demo: bool) -> Result<Vec<Rig>> {
        let needs_cameras = !demo && self.rigs.iter().any(|r| r.enabled && r.video.is_none());
        let live = if needs_cameras {
            crate::camera::list().ok()
        } else {
            None
        };
        self.resolve_inner(manifest, demo, live.as_deref(), true)
    }

    /// Resolve against an explicit list of enumerated `CameraEntry` records (testable offline).
    pub fn resolve_with_cameras(
        &self,
        manifest: &Path,
        demo: bool,
        live_cameras: Option<&[CameraEntry]>,
    ) -> Result<Vec<Rig>> {
        self.resolve_inner(manifest, demo, live_cameras, true)
    }

    /// Resolve without writing missing rig `.toml` files to disk (used by `--dry-run`).
    pub fn resolve_dry_run(&self, manifest: &Path, demo: bool) -> Result<Vec<Rig>> {
        let needs_cameras = !demo && self.rigs.iter().any(|r| r.enabled && r.video.is_none());
        let live = if needs_cameras {
            crate::camera::list().ok()
        } else {
            None
        };
        self.resolve_inner(manifest, demo, live.as_deref(), false)
    }

    fn resolve_inner(
        &self,
        manifest: &Path,
        demo: bool,
        live_cameras: Option<&[CameraEntry]>,
        create_missing: bool,
    ) -> Result<Vec<Rig>> {
        let enabled_rigs: Vec<(usize, &RigEntry)> = self
            .rigs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.enabled)
            .collect();
        ensure!(!enabled_rigs.is_empty(), "No enabled rigs in manifest");

        // Assign unique 0-based grid slots across enabled rigs.
        let mut claimed_slots = HashSet::new();
        for &(index, rig) in &enabled_rigs {
            if let Some(slot) = rig.slot {
                let number = index + 1;
                ensure!(
                    slot < MAX_GRID_CELLS,
                    "Rig {number}: slot {slot} exceeds maximum ({})",
                    MAX_GRID_CELLS - 1
                );
                ensure!(
                    claimed_slots.insert(slot),
                    "Rig {number}: grid slot {slot} is shared by two rigs"
                );
            }
        }
        let mut next_free_slot = 0usize;
        let mut assigned_slots = Vec::with_capacity(enabled_rigs.len());
        for &(_, rig) in &enabled_rigs {
            if let Some(slot) = rig.slot {
                assigned_slots.push(slot);
            } else {
                while claimed_slots.contains(&next_free_slot) {
                    next_free_slot += 1;
                }
                claimed_slots.insert(next_free_slot);
                assigned_slots.push(next_free_slot);
                next_free_slot += 1;
            }
        }
        let total_slots = assigned_slots
            .iter()
            .copied()
            .max()
            .map_or(enabled_rigs.len(), |max_slot| {
                (max_slot + 1).max(enabled_rigs.len())
            });
        let grid_spec = self.layout.validate(total_slots)?;

        let folder = manifest.parent().unwrap_or(Path::new("."));
        let base_folder = if folder.as_os_str().is_empty() {
            Path::new(".")
        } else {
            folder
        };
        let canonical_folder = base_folder.canonicalize().unwrap_or_else(|_| {
            std::env::current_dir()
                .unwrap_or_default()
                .join(base_folder)
        });

        let mut paths = HashSet::new();
        let mut names = HashSet::new();
        let mut udp = HashSet::new();
        let mut zmq = HashSet::new();
        let mut cameras = HashSet::new();
        let mut physical_cameras: HashMap<(usize, String), String> = HashMap::new();
        let mut backgrounds = HashSet::new();
        let mut logs = HashSet::new();
        let mut result = Vec::with_capacity(enabled_rigs.len());

        let os = std::env::consts::OS;
        let cascade_area = default_work_area([1920.0, 1080.0], os);
        let cascade_dec = default_decorations(os);

        for ((index, rig), slot) in enabled_rigs.into_iter().zip(assigned_slots) {
            let number = index + 1;
            ensure!(
                rig.video.is_none() || (rig.device.is_none() && rig.serial.is_none()),
                "Rig {number}: set either device or video, not both"
            );
            if let Some(serial) = &rig.serial {
                ensure!(
                    crate::camera::validate_serial(serial),
                    "Rig {number}: invalid camera serial {serial:?}"
                );
            }
            let relative = match (&rig.config, &rig.label) {
                (Some(config), _) => config.clone(),
                (None, Some(label)) => PathBuf::from(format!("{}.toml", safe_name(label))),
                (None, None) => bail!("Rig {number}: give it a label or a config file"),
            };
            let raw_path = base_folder.join(&relative);
            let seed_rig_config = || {
                let step = rig
                    .label
                    .as_deref()
                    .and_then(vr_number)
                    .map_or(index as u16, |vr| vr - 1);
                let letter = (b'a' + (step as usize % 26) as u8) as char;
                let mut fresh = next_rig(&Config::default(), step, letter);
                if let Some(label) = &rig.label {
                    fresh.instance = label.clone();
                    fresh.tracking.background_path = format!("{}.background.png", safe_name(label));
                }
                fresh
            };
            if !raw_path.exists() && create_missing {
                let fresh = seed_rig_config();
                fresh
                    .save(&raw_path)
                    .with_context(|| format!("Create rig config {}", raw_path.display()))?;
                println!("Created {} for rig {number}", raw_path.display());
            }
            let (path, saved) = if raw_path.exists() {
                let canon = raw_path
                    .canonicalize()
                    .context("Resolve rig configuration")?;
                let loaded = Config::load(&canon).with_context(|| format!("Rig {number}"))?;
                (canon, loaded)
            } else {
                let synthetic = absolute_path(&canonical_folder.join(&relative));
                (synthetic, seed_rig_config())
            };
            ensure!(
                paths.insert(path.clone()),
                "Each rig needs its own config: {}",
                path.display()
            );

            let grid_slot = (self.layout.mode == LayoutMode::Grid)
                .then(|| GridSlot::new(slot, total_slots))
                .transpose()
                .map_err(anyhow::Error::msg)?;
            let cascade_pos = (self.layout.mode == LayoutMode::Cascade)
                .then(|| cascade_offset(slot, cascade_area, [640.0, 480.0], cascade_dec));

            let mut overrides = Overrides {
                label: rig.label.clone(),
                serial: rig.serial.clone(),
                zmq_port: rig.zmq_port,
                udp_port: rig.udp_port,
                udp_target: rig.udp_target.clone(),
                record: rig.record,
                window_position: cascade_pos,
                monitor: self.layout.monitor,
                grid_spec: Some(grid_spec),
                grid_slot,
                grid_gap: Some(self.layout.gap),
                ..Default::default()
            };
            if rig.device.is_some() || rig.serial.is_some() {
                let dev = rig.device.as_deref().unwrap_or("auto");
                overrides.source = Some(camera_source_with_serial(&saved, dev, rig.serial.clone()));
            }
            if let Some(video) = &rig.video {
                let video = base_folder.join(video);
                ensure!(
                    video.is_file(),
                    "Rig {number}: video {} not found",
                    video.display()
                );
                let (width, height, fps) = saved.source.dimensions();
                overrides.source = Some(SourceConfig::Video {
                    path: video.canonicalize()?.to_string_lossy().into_owned(),
                    width,
                    height,
                    fps,
                    repeat: false,
                    realtime: true,
                });
            }
            let config = overrides.apply(&saved);
            config
                .validate()
                .with_context(|| format!("Rig {number} ({})", config.instance))?;
            ensure!(
                names.insert(config.instance.clone()),
                "Two rigs are labelled {}",
                config.instance
            );
            if config.output.enabled {
                let address: std::net::SocketAddr = config.output.bind.parse()?;
                ensure!(
                    udp.insert(address.port()),
                    "Rigs share UDP sender port {}; give each rig its own udp_port",
                    address.port()
                );
            }
            if config.output.zmq_enabled {
                let (_, port) = crate::zmq_output::parse_endpoint(&config.output.zmq_bind)?;
                ensure!(
                    zmq.insert(port),
                    "Rigs share ZMQ port {port}; give each rig its own zmq_port"
                );
            }
            if !demo && let SourceConfig::Camera { device, serial, .. } = &config.source {
                let key = match crate::camera::parse_with_serial(device, serial.as_deref()) {
                    crate::camera::Selector::Auto => "index:0".to_owned(),
                    crate::camera::Selector::Index(i) => format!("index:{i}"),
                    crate::camera::Selector::Serial(s) => format!("serial:{s}"),
                    crate::camera::Selector::Path(p) => {
                        let canon = fs::canonicalize(&p)
                            .map(|c| c.to_string_lossy().into_owned())
                            .unwrap_or(p);
                        format!("path:{canon}")
                    }
                    crate::camera::Selector::Identity(id) => {
                        format!("id:{}", id.to_ascii_lowercase())
                    }
                    crate::camera::Selector::Name(name) => {
                        format!("name:{}", name.to_ascii_lowercase())
                    }
                };
                let shown = serial.as_deref().unwrap_or(device.as_str());
                ensure!(
                    cameras.insert(key),
                    "Rigs share camera {shown}; give each rig its own serial or device (see rekkefly --list-cameras)"
                );

                if let Some(live) = live_cameras.filter(|list| !list.is_empty()) {
                    match crate::camera::select_with_serial(live, device, serial.as_deref()) {
                        Ok(entry) => {
                            let phys_key = (entry.position, entry.id.clone());
                            if let Some(prev) =
                                physical_cameras.insert(phys_key, config.instance.clone())
                            {
                                bail!(
                                    "Rigs {prev} and {} share physical camera {} ({}); give each rig its own serial or device (see rekkefly --list-cameras)",
                                    config.instance,
                                    entry.position,
                                    entry.name
                                );
                            }
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            if msg.contains("ambiguous")
                                || msg.contains("duplicated")
                                || msg.contains("Multiple cameras")
                                || msg.contains("multiple capture")
                            {
                                return Err(err).with_context(|| {
                                    format!("Rig {number} ({})", config.instance)
                                });
                            }
                        }
                    }
                }
            }
            ensure!(
                backgrounds.insert(absolute_path(
                    &config.resolve(&path, &config.tracking.background_path)
                )),
                "Rigs share a background file"
            );
            if !config.output.jsonl_path.is_empty() {
                ensure!(
                    logs.insert(absolute_path(
                        &config.resolve(&path, &config.output.jsonl_path)
                    )),
                    "Rigs share a JSONL output file"
                );
            }
            result.push(Rig {
                path,
                config,
                overrides,
                record: rig.record,
                slot,
            });
        }
        Ok(result)
    }
}

/// Strictly resolve every camera-backed rig in `rigs` against `cameras`, failing
/// loudly if any requested camera is missing, ambiguous, or claimed by two rigs.
pub fn verify_camera_assignments(
    rigs: &[Rig],
    cameras: &[CameraEntry],
) -> Result<Vec<Option<CameraEntry>>> {
    let mut owners: HashMap<(usize, String), String> = HashMap::new();
    let mut resolved = Vec::with_capacity(rigs.len());
    for rig in rigs {
        if let SourceConfig::Camera { device, serial, .. } = &rig.config.source {
            let entry = crate::camera::select_with_serial(cameras, device, serial.as_deref())
                .with_context(|| format!("Rig {}", rig.config.instance))?;
            let key = (entry.position, entry.id.clone());
            if let Some(prev) = owners.insert(key, rig.config.instance.clone()) {
                bail!(
                    "Rigs {prev} and {} share physical camera {} ({}); give each rig its own serial or device",
                    rig.config.instance,
                    entry.position,
                    entry.name
                );
            }
            resolved.push(Some(entry.clone()));
        } else {
            resolved.push(None);
        }
    }
    Ok(resolved)
}

fn absolute_path(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                result.pop();
            }
            std::path::Component::CurDir => {}
            other => result.push(other.as_os_str()),
        }
    }
    result
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LaunchOptions {
    pub headless: bool,
    pub record: bool,
    pub demo: bool,
    pub frames: Option<u64>,
    pub dry_run: bool,
    pub json: bool,
    pub grid: Option<GridSpec>,
    pub window_size: Option<[f32; 2]>,
    pub window_position: Option<[f32; 2]>,
    pub monitor: Option<usize>,
}

fn format_scalar(value: f32) -> String {
    if (value - value.round()).abs() < 1e-3 {
        format!("{}", value.round() as i64)
    } else {
        format!("{value:.1}")
    }
}

/// Command-line arguments that start one rig as a child process.
pub fn child_arguments(rig: &Rig, options: LaunchOptions) -> Vec<String> {
    let mut args = vec![
        "--config".into(),
        rig.path.to_string_lossy().into_owned(),
        "--supervised".into(),
    ];
    let o = &rig.overrides;
    if let Some(label) = &o.label {
        args.extend(["--label".into(), label.clone()]);
    }
    // --demo replaces every rig's source with the simulated fly.
    match &o.source {
        _ if options.demo => {}
        Some(SourceConfig::Camera { device, serial, .. }) => {
            let effective_serial = serial.as_ref().or(o.serial.as_ref());
            if let Some(serial) = effective_serial {
                args.extend(["--serial".into(), serial.clone()]);
                if !device.eq_ignore_ascii_case("auto") {
                    args.extend(["--device".into(), device.clone()]);
                }
            } else {
                args.extend(["--device".into(), device.clone()]);
            }
        }
        Some(SourceConfig::Video { path, .. }) => {
            args.extend(["--video".into(), path.clone()]);
        }
        _ => {
            if let Some(serial) = &o.serial {
                args.extend(["--serial".into(), serial.clone()]);
            }
        }
    }
    if let Some(port) = o.zmq_port {
        args.extend(["--zmq-port".into(), port.to_string()]);
    }
    if let Some(port) = o.udp_port {
        args.extend(["--udp-port".into(), port.to_string()]);
    }
    if let Some(target) = &o.udp_target {
        args.extend(["--udp-target".into(), target.clone()]);
    }
    if !options.headless {
        if let Some(monitor) = options.monitor.or(o.monitor) {
            args.extend(["--monitor".into(), monitor.to_string()]);
        }
        let effective_grid = options.grid.or(o.grid_spec);
        if let Some(spec) = effective_grid {
            args.extend(["--grid".into(), spec.to_string()]);
            if spec != GridSpec::Off {
                let slot = o.grid_slot.unwrap_or(GridSlot {
                    slot: rig.slot,
                    total: (rig.slot + 1).max(1),
                });
                args.extend(["--grid-slot".into(), slot.to_string()]);
            }
        }
        if let Some([w, h]) = options.window_size.or(o.window_size) {
            args.extend([
                "--window-size".into(),
                format!("{}x{}", format_scalar(w), format_scalar(h)),
            ]);
        }
        if let Some([x, y]) = options.window_position.or(o.window_position) {
            args.extend([
                "--window-position".into(),
                format!("{},{}", format_scalar(x), format_scalar(y)),
            ]);
        }
    }
    if options.headless {
        args.push("--headless".into());
    }
    if options.record || rig.record {
        args.push("--record".into());
    }
    if options.demo {
        args.push("--demo".into());
    }
    if let Some(frames) = options.frames {
        args.extend(["--frames".into(), frames.to_string()]);
    }
    args
}

fn summary(config: &Config) -> String {
    let source = match &config.source {
        SourceConfig::Camera { device, serial, .. } => match serial {
            Some(serial) => format!("camera serial:{serial}"),
            None => format!("camera {device}"),
        },
        SourceConfig::Video { path, .. } => format!("video {path}"),
        SourceConfig::Network { url, .. } => format!("stream {url}"),
        SourceConfig::Demo { .. } => "simulated fly".into(),
    };
    let mut outputs = Vec::new();
    if config.output.zmq_enabled {
        outputs.push(format!("ZMQ {}", config.output.zmq_bind));
    }
    if config.output.enabled {
        outputs.push(format!(
            "UDP {} → {}",
            config.output.bind, config.output.target
        ));
    }
    format!("{source} · {}", outputs.join(" · "))
}

fn print_dry_run_plan(
    manifest: &Path,
    set: &RigSet,
    rigs: &[Rig],
    options: LaunchOptions,
) -> Result<()> {
    let os = std::env::consts::OS;
    let work_area = default_work_area([1920.0, 1080.0], os);
    let decorations = default_decorations(os);
    let total_slots = rigs
        .iter()
        .filter_map(|r| r.overrides.grid_slot.map(|s| s.total))
        .max()
        .unwrap_or_else(|| rigs.iter().map(|r| r.slot + 1).max().unwrap_or(rigs.len()));
    let effective_grid = options
        .grid
        .or_else(|| rigs.first().and_then(|r| r.overrides.grid_spec))
        .unwrap_or(GridSpec::Auto);
    let (grid_cols, grid_rows) = effective_grid
        .dimensions(total_slots.max(1))
        .map_or((None, None), |(c, r)| (Some(c), Some(r)));
    let effective_monitor = options.monitor.or(set.layout.monitor);

    let planned: Vec<serde_json::Value> = rigs
        .iter()
        .map(|rig| {
            let slot_spec = GridSlot {
                slot: rig.slot,
                total: total_slots.max(rig.slot + 1),
            };
            let tile = (!options.headless && effective_grid != GridSpec::Off)
                .then(|| plan_slot(work_area, effective_grid, slot_spec, decorations, set.layout.gap))
                .flatten();
            let args = child_arguments(rig, options);
            let (source_kind, source_device, source_serial) = match &rig.config.source {
                _ if options.demo => ("demo", None, None),
                SourceConfig::Camera {
                    device, serial, ..
                } => ("camera", Some(device.as_str()), serial.as_deref()),
                SourceConfig::Video { path, .. } => ("video", Some(path.as_str()), None),
                SourceConfig::Network { url, .. } => ("network", Some(url.as_str()), None),
                SourceConfig::Demo { .. } => ("demo", None, None),
            };
            serde_json::json!({
                "instance": rig.config.instance,
                "config": rig.path,
                "slot": rig.slot,
                "source_kind": source_kind,
                "device": source_device,
                "serial": source_serial,
                "zmq_bind": rig.config.output.zmq_enabled.then_some(rig.config.output.zmq_bind.as_str()),
                "udp_bind": rig.config.output.enabled.then_some(rig.config.output.bind.as_str()),
                "udp_target": rig.config.output.enabled.then_some(rig.config.output.target.as_str()),
                "record": options.record || rig.record,
                "tile": tile,
                "args": args,
            })
        })
        .collect();

    if options.json {
        let doc = serde_json::json!({
            "manifest": manifest,
            "headless": options.headless,
            "demo": options.demo,
            "layout": {
                "mode": if effective_grid == GridSpec::Off {
                    set.layout.mode.to_string()
                } else {
                    "grid".to_string()
                },
                "grid": effective_grid.to_string(),
                "columns": grid_cols.or_else(|| (effective_grid == GridSpec::Auto).then(|| square_columns(total_slots.max(1)))),
                "rows": grid_rows,
                "monitor": effective_monitor,
                "gap": set.layout.gap,
                "reference_work_area": work_area,
            },
            "rigs": planned,
        });
        println!("{}", serde_json::to_string_pretty(&doc)?);
        return Ok(());
    }

    println!(
        "Dry run for {} ({} rig(s), layout: {}{}):",
        manifest.display(),
        rigs.len(),
        if options.headless {
            "headless".to_string()
        } else {
            effective_grid.to_string()
        },
        effective_monitor.map_or(String::new(), |m| format!(", monitor {m}"))
    );
    for rig in rigs {
        let slot_spec = GridSlot {
            slot: rig.slot,
            total: total_slots.max(rig.slot + 1),
        };
        let tile = (!options.headless && effective_grid != GridSpec::Off)
            .then(|| {
                plan_slot(
                    work_area,
                    effective_grid,
                    slot_spec,
                    decorations,
                    set.layout.gap,
                )
            })
            .flatten();
        let mut shown = rig.config.clone();
        if options.demo {
            let (width, height, fps) = shown.source.dimensions();
            shown.source = SourceConfig::Demo {
                width,
                height,
                fps,
                beat_hz: 0.8,
            };
        }
        let geom = tile.map_or_else(
            || format!("slot {}", rig.slot),
            |t| {
                format!(
                    "slot {}/{} ({}×{} @ {},{})",
                    t.slot,
                    total_slots,
                    t.inner_size[0] as i32,
                    t.inner_size[1] as i32,
                    t.outer_pos[0] as i32,
                    t.outer_pos[1] as i32
                )
            },
        );
        println!(
            "  {:<12} {:<28} {} [{}]",
            rig.config.instance,
            geom,
            summary(&shown),
            rig.path.display()
        );
    }
    Ok(())
}

struct Children(Vec<(String, Child)>);
impl Children {
    fn shutdown(&mut self) {
        for (_, child) in &mut self.0 {
            if let Some(mut input) = child.stdin.take() {
                let _ = input.write_all(b"stop\n");
            }
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        for (_, child) in &mut self.0 {
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Err(_) => break,
                    _ => {}
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}
impl Drop for Children {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn launch(manifest: &Path, options: LaunchOptions) -> Result<()> {
    let manifest_set = RigSet::load(manifest)?;
    if options.dry_run {
        let rigs = manifest_set.resolve_dry_run(manifest, options.demo)?;
        return print_dry_run_plan(manifest, &manifest_set, &rigs, options);
    }
    let rigs = manifest_set.resolve(manifest, options.demo)?;
    for rig in &rigs {
        ensure!(
            ConfigLock::try_acquire(&rig.path)?.is_some(),
            "{} ({}) is already open in another Rekkefly window; close it first",
            rig.config.instance,
            rig.path.display()
        );
    }
    if !options.demo
        && rigs
            .iter()
            .any(|r| matches!(r.config.source, SourceConfig::Camera { .. }))
    {
        let cameras = crate::camera::list()?;
        verify_camera_assignments(&rigs, &cameras)?;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    ctrlc::set_handler(move || flag.store(true, Ordering::Relaxed))?;
    let exe = std::env::current_exe()?;
    let mut children = Children(Vec::new());
    for rig in &rigs {
        let child = Command::new(&exe)
            .args(child_arguments(rig, options))
            .stdin(Stdio::piped())
            .spawn()
            .with_context(|| format!("Launch {}", rig.config.instance))?;
        let mut shown = rig.config.clone();
        if options.demo {
            let (width, height, fps) = shown.source.dimensions();
            shown.source = SourceConfig::Demo {
                width,
                height,
                fps,
                beat_hz: 0.8,
            };
        }
        println!(
            "Started {:<12} PID {:<7} {} [{}]",
            rig.config.instance,
            child.id(),
            summary(&shown),
            rig.path.display()
        );
        children.0.push((rig.config.instance.clone(), child));
    }
    println!("Press Ctrl+C to stop every rig.");
    while !children.0.is_empty() && !stop.load(Ordering::Relaxed) {
        let mut index = 0;
        while index < children.0.len() {
            if let Some(status) = children.0[index].1.try_wait()? {
                let (name, _) = children.0.remove(index);
                if !status.success() {
                    bail!("Rig {name} exited with {status}; stopping other rigs");
                }
                println!("Rig {name} finished");
            } else {
                index += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    children.shutdown();
    Ok(())
}
