//! A Model Context Protocol server on stdin and stdout, so AI agents and
//! other automation can drive Rekkefly: find cameras, read and edit rig
//! configs, inspect and control live GUI windows as well as headless rigs,
//! read live wing angles, look at what the tracker sees, record takes with
//! finalization verification, and track, evaluate or cut videos.
//!
//! Newline-delimited JSON-RPC 2.0, as the MCP stdio transport specifies.
//! Only protocol messages go to stdout; logs go to stderr.
use crate::{
    analyze::{self, Accumulator, SyntheticEvalOptions, TrackOptions},
    avi::{self, AviReader, VideoFormat},
    clip::{self, ClipOptions},
    config::{
        Config, Method, Overrides, Sector, SourceConfig, atomic_write, camera_source_with_serial,
    },
    control::{self, EndpointReceipt},
    engine::{Engine, StartOptions, State},
    frame::{self, GrayFrame},
    lock::ConfigLock,
    overlay,
    recording::{RecordingMetadata, RecordingStartOptions},
    rigs::RigSet,
    source,
    tiling::{MAX_GRID_DIMENSION, square_columns},
    tracker::{Measurement, PartState, Tracker},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    io::{BufRead, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Newest first. The newest is offered when a client asks for another.
pub const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const INSTRUCTIONS: &str = "Rekkefly tracks the wing angles of tethered insects \
(the new Kinefly). Typical session: list_cameras, list_configs and list_instances; \
start_rig (headless) or connect directly to any running GUI window by its rig label; \
snapshot (with optional include_profiles) to inspect sectors, detected edges and angular \
profiles; update_config to adjust markers or detector parameters live; control_rig for \
pause/resume/step/window_layout; gui_inspect for live GUI surfaces, PNG screenshots and \
UI input; rig_status for live angles and measure for trial statistics; record with \
finalization verification; stop_rig. Offline: track_video, evaluate_tracking and clip_video. \
Wing angles are 0 perpendicular to the body axis and positive toward the head; \
left minus right (L−R) is the usual steering signal.";

struct Rig {
    engine: Engine,
    path: PathBuf,
    overrides: Overrides,
    /// The running configuration: the saved file plus this run's overrides.
    config: Config,
    started: Instant,
    _lock: ConfigLock,
}

pub struct Server {
    /// Where config names without a folder are looked up.
    directory: PathBuf,
    /// Optional explicit directory for live GUI receipt discovery (used by tests).
    discovery_directory: Option<PathBuf>,
    rigs: BTreeMap<String, Rig>,
}

/// What a tool returns: JSON for the caller, optionally an image (`mimeType`, bytes).
struct Output {
    value: Value,
    image: Option<(&'static str, Vec<u8>)>,
}

impl From<Value> for Output {
    fn from(value: Value) -> Self {
        Self { value, image: None }
    }
}

/// Serve until stdin closes, then stop every headless rig started here cleanly.
pub fn serve(input: impl BufRead, mut output: impl Write, directory: PathBuf) -> Result<()> {
    let mut server = Server::new(directory);
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = server.handle_line(&line) {
            serde_json::to_writer(&mut output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
    server.stop_all();
    Ok(())
}

fn error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

impl Server {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            discovery_directory: None,
            rigs: BTreeMap::new(),
        }
    }

    pub fn with_discovery_directory(directory: PathBuf, discovery_directory: PathBuf) -> Self {
        Self {
            directory,
            discovery_directory: Some(discovery_directory),
            rigs: BTreeMap::new(),
        }
    }

    /// One JSON-RPC message or batch in, the reply out (none for notifications).
    pub fn handle_line(&mut self, line: &str) -> Option<Value> {
        match serde_json::from_str::<Value>(line) {
            Ok(Value::Array(batch)) if !batch.is_empty() => {
                let replies: Vec<Value> =
                    batch.into_iter().filter_map(|m| self.handle(m)).collect();
                (!replies.is_empty()).then_some(Value::Array(replies))
            }
            Ok(message) => self.handle(message),
            Err(e) => Some(error(Value::Null, -32700, format!("Parse error: {e}"))),
        }
    }

    fn handle(&mut self, message: Value) -> Option<Value> {
        let Value::Object(message) = message else {
            return Some(error(Value::Null, -32600, "Invalid request"));
        };
        let id = message.get("id").cloned();
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            // A response from the client; this server sends no requests.
            return None;
        };
        let params = message.get("params").cloned().unwrap_or(json!({}));
        let id = id?; // Notifications (initialized, cancelled) need no reply.
        let result = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => self.call(&params),
            "resources/list" => Ok(json!({ "resources": [] })),
            "prompts/list" => Ok(json!({ "prompts": [] })),
            _ => return Some(error(id, -32601, format!("Method not found: {method}"))),
        };
        Some(match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(e) => error(id, -32602, format!("{e:#}")),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let requested = params.get("protocolVersion").and_then(Value::as_str);
        let version = requested
            .filter(|v| PROTOCOL_VERSIONS.contains(v))
            .unwrap_or(PROTOCOL_VERSIONS[0]);
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": {
                "name": "rekkefly",
                "title": "Rekkefly",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "instructions": INSTRUCTIONS,
        })
    }

    /// `tools/call`: unknown tools and arguments are protocol errors; a tool
    /// that fails reports `isError` so the agent can read why and retry.
    fn call(&mut self, params: &Value) -> Result<Value> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .context("tools/call needs a tool name")?;
        let tool = tools()
            .into_iter()
            .find(|t| t["name"] == name)
            .ok_or_else(|| anyhow!("Unknown tool: {name}"))?;
        let args = match params.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(args)) => args.clone(),
            Some(_) => bail!("arguments must be an object"),
        };
        let known = tool["inputSchema"]["properties"]
            .as_object()
            .expect("every tool lists its properties");
        if let Some(unknown) = args.keys().find(|k| !known.contains_key(*k)) {
            bail!(
                "{name} has no argument {unknown:?}; it takes: {}",
                known.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        }
        let result = match name {
            "list_cameras" => self.list_cameras(),
            "list_configs" => self.list_configs(),
            "list_instances" => self.list_instances(),
            "get_config" => self.get_config(&args),
            "update_config" => self.update_config(&args),
            "start_rig" => self.start_rig(&args),
            "launch_rigs" => self.launch_rigs(&args),
            "rig_status" => self.rig_status(&args),
            "control_rig" => self.control_rig(&args),
            "gui_inspect" => self.gui_inspect(&args),
            "measure" => self.measure(&args),
            "stop_rig" => self.stop_rig(&args),
            "record" => self.record(&args),
            "save_background" => self.save_background(&args),
            "snapshot" => self.snapshot(&args),
            "track_video" => self.track_video(&args),
            "evaluate_tracking" => self.evaluate_tracking(&args),
            "clip_video" => self.clip_video(&args),
            "benchmark" => self.benchmark(&args),
            _ => unreachable!("every listed tool is handled"),
        };
        Ok(match result {
            Ok(Output { value, image }) => {
                let mut content = Vec::new();
                if let Some((mime, bytes)) = image {
                    content.push(json!({
                        "type": "image",
                        "mimeType": mime,
                        "data": base64(&bytes),
                    }));
                }
                content.push(json!({
                    "type": "text",
                    "text": serde_json::to_string_pretty(&value)?,
                }));
                let mut result = json!({ "content": content, "isError": false });
                if value.is_object() {
                    result["structuredContent"] = value;
                }
                result
            }
            Err(e) => json!({
                "content": [{ "type": "text", "text": format!("{e:#}") }],
                "isError": true,
            }),
        })
    }

    fn discover_external(&self) -> Vec<EndpointReceipt> {
        match &self.discovery_directory {
            Some(dir) => control::discover_instances_in(dir),
            None => control::discover_instances(),
        }
    }

    fn find_external_by_rig(&self, name: &str) -> Option<EndpointReceipt> {
        let external = self.discover_external();
        external
            .iter()
            .find(|r| r.instance == name)
            .or_else(|| {
                external.iter().find(|r| {
                    r.config_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|stem| stem == name)
                })
            })
            .cloned()
    }

    fn find_external_by_path(&self, path: &Path) -> Option<EndpointReceipt> {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        self.discover_external().into_iter().find(|r| {
            let rp = r
                .config_path
                .canonicalize()
                .unwrap_or_else(|_| r.config_path.clone());
            rp == canonical || r.config_path == path
        })
    }

    /// A config name in the config folder, or a path.
    fn config_path(&self, name: &str) -> PathBuf {
        let path = Path::new(name);
        if path.is_absolute() || name.contains(['/', '\\']) {
            return path.to_path_buf();
        }
        let file = if name.ends_with(".toml") {
            name.to_owned()
        } else {
            format!("{name}.toml")
        };
        self.directory.join(file)
    }

    fn rig(&self, args: &Map<String, Value>) -> Result<(&String, &Rig)> {
        let name = text(args, "rig")?.context("rig is required (see rig_status)")?;
        self.rigs.get_key_value(&name).ok_or_else(|| {
            anyhow!(
                "No rig {name:?} is running here. Running: {}",
                self.running_summary()
            )
        })
    }

    fn running_summary(&self) -> String {
        let mut names: Vec<String> = self.rigs.keys().cloned().collect();
        for ext in self.discover_external() {
            names.push(format!("{} (GUI PID {})", ext.instance, ext.pid));
        }
        if names.is_empty() {
            "none".into()
        } else {
            names.join(", ")
        }
    }

    fn list_cameras(&self) -> Result<Output> {
        let entries = crate::camera::list()?;
        let mut occupied: BTreeMap<usize, String> = BTreeMap::new();
        if !entries.is_empty() {
            for (label, rig) in &self.rigs {
                if rig.engine.is_finished() {
                    continue;
                }
                let st = rig.engine.state();
                if st.source_kind == "camera" && !st.source_fallback {
                    let matched = entries
                        .iter()
                        .find(|c| {
                            (st.camera_hardware_id.is_some()
                                && c.hardware_id == st.camera_hardware_id)
                                || (st.camera_port_id.is_some() && c.port_id == st.camera_port_id)
                                || (st.camera_serial.is_some()
                                    && !c.hardware_id_ambiguous
                                    && c.serial == st.camera_serial)
                        })
                        .map(|c| c.position)
                        .or_else(|| {
                            if let SourceConfig::Camera { device, serial, .. } = &rig.config.source
                                && (!device.trim().eq_ignore_ascii_case("auto")
                                    || serial.as_deref().is_some_and(|s| !s.trim().is_empty()))
                            {
                                crate::camera::select_with_serial(
                                    &entries,
                                    device,
                                    serial.as_deref(),
                                )
                                .ok()
                                .map(|e| e.position)
                            } else {
                                None
                            }
                        });
                    if let Some(pos) = matched {
                        occupied.entry(pos).or_insert_with(|| label.clone());
                    }
                }
            }
            for receipt in self.discover_external() {
                if let Ok(cfg) = Config::load(&receipt.config_path)
                    && let SourceConfig::Camera { device, serial, .. } = &cfg.source
                    && (!device.trim().eq_ignore_ascii_case("auto")
                        || serial.as_deref().is_some_and(|s| !s.trim().is_empty()))
                    && let Ok(entry) =
                        crate::camera::select_with_serial(&entries, device, serial.as_deref())
                {
                    occupied
                        .entry(entry.position)
                        .or_insert_with(|| receipt.instance.clone());
                }
            }
        }
        let cameras: Vec<String> = entries.iter().map(ToString::to_string).collect();
        let devices: Vec<Value> = entries
            .iter()
            .map(|c| {
                json!({
                    "position": c.position,
                    "name": c.name,
                    "id": c.id,
                    "serial": c.serial,
                    "hardware_id": c.hardware_id,
                    "port_id": c.port_id,
                    "hardware_id_ambiguous": c.hardware_id_ambiguous,
                    "backend_index": c.backend_index,
                    "preferred_selector": c.preferred_selector(),
                    "in_use_by": occupied.get(&c.position),
                })
            })
            .collect();
        Ok(json!({
            "cameras": cameras,
            "devices": devices,
            "hint": "Use preferred_selector (a persistent USB serial hardware ID when unique, or USB port ID when duplicated), serial:<SERIAL>, `serial`, the number before the colon, a device path, or a unique camera name.",
        })
        .into())
    }

    fn list_configs(&self) -> Result<Output> {
        let external = self.discover_external();
        let mut configs = Vec::new();
        let mut manifests = Vec::new();
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&self.directory)
            .with_context(|| format!("Read {}", self.directory.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "toml"))
            .collect();
        entries.sort();
        for path in entries {
            if let Ok(set) = RigSet::load(&path) {
                manifests.push(json!({
                    "path": path,
                    "layout": set.layout,
                    "rigs": set.rigs.iter().map(|r| json!({
                        "label": r.label, "config": r.config, "device": r.device,
                        "serial": r.serial, "slot": r.slot, "video": r.video,
                        "zmq_port": r.zmq_port, "udp_port": r.udp_port,
                        "enabled": r.enabled, "record": r.record,
                    })).collect::<Vec<_>>(),
                }));
                continue;
            }
            let name = path.file_stem().unwrap_or_default().to_string_lossy();
            let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
            let running_here = self.rigs.iter().find(|(_, r)| {
                let rp = r.path.canonicalize().unwrap_or_else(|_| r.path.clone());
                rp == canonical || r.path == path
            });
            let live_gui = external.iter().find(|ext| {
                let ep = ext
                    .config_path
                    .canonicalize()
                    .unwrap_or_else(|_| ext.config_path.clone());
                ep == canonical || ext.config_path == path
            });
            let status = if let Some((rig, _)) = running_here {
                format!("running here as {rig}")
            } else if let Some(ext) = live_gui {
                format!("open in GUI as {} (PID {})", ext.instance, ext.pid)
            } else if matches!(ConfigLock::try_acquire(&path), Ok(None)) {
                "open in another Rekkefly".into()
            } else {
                "available".into()
            };
            configs.push(match Config::load(&path) {
                Ok(c) => {
                    let mut entry = json!({
                        "name": name,
                        "path": path,
                        "instance": c.instance,
                        "source": source_summary(&c.source),
                        "zmq": c.output.zmq_enabled.then_some(&c.output.zmq_bind),
                        "udp": c.output.enabled.then_some(&c.output.target),
                        "status": status,
                    });
                    if let Some(ext) = live_gui {
                        entry["live_instance"] = json!({
                            "instance": ext.instance,
                            "pid": ext.pid,
                            "url": ext.url,
                        });
                    }
                    entry
                }
                Err(e) => json!({ "name": name, "path": path, "error": format!("{e:#}") }),
            });
        }
        Ok(json!({
            "directory": self.directory,
            "configs": configs,
            "manifests": manifests,
        })
        .into())
    }

    fn list_instances(&self) -> Result<Output> {
        let mut instances = Vec::new();
        for label in self.rigs.keys() {
            let status = self.status(label);
            let rig = &self.rigs[label];
            instances.push(json!({
                "kind": "headless_mcp",
                "pid": std::process::id(),
                "instance": label,
                "config_path": rig.path,
                "url": Value::Null,
                "remote_control": false,
                "status": status,
            }));
        }
        for receipt in self.discover_external() {
            let status = control::Client::new(receipt.clone())
                .execute("status", json!({}))
                .unwrap_or(Value::Null);
            instances.push(json!({
                "kind": "gui",
                "pid": receipt.pid,
                "instance": receipt.instance,
                "config_path": receipt.config_path,
                "url": receipt.url,
                "listen_address": receipt.listen_address,
                "remote_control": receipt.remote_control,
                "started_unix_ms": receipt.started_unix_ms,
                "status": status,
            }));
        }
        Ok(json!({ "instances": instances }).into())
    }

    fn get_config(&self, args: &Map<String, Value>) -> Result<Output> {
        let name = text(args, "config")?.context("config is required")?;
        let path = self.config_path(&name);
        if let Some(receipt) = self
            .find_external_by_path(&path)
            .or_else(|| self.find_external_by_rig(&name))
            && let Ok(live) = control::Client::new(receipt).execute("get_config", json!({}))
        {
            return Ok(live.into());
        }
        let config = Config::load(&path)?;
        let toml = std::fs::read_to_string(&path)?;
        Ok(json!({ "path": path, "config": config, "toml": toml }).into())
    }

    fn update_config(&mut self, args: &Map<String, Value>) -> Result<Output> {
        let config_arg = text(args, "config")?.context("config is required")?;
        let path = self.config_path(&config_arg);
        let changes = args
            .get("changes")
            .and_then(Value::as_object)
            .context("changes must be an object of the fields to change")?;

        // If a live GUI window owns this config, apply directly through its HTTP control
        // bridge so the GUI's in-memory state, Engine, Undo history, and Autosaver stay synced!
        if let Some(receipt) = self
            .find_external_by_path(&path)
            .or_else(|| self.find_external_by_rig(&config_arg))
        {
            let reply = control::Client::new(receipt)
                .execute("update_config", json!({ "changes": changes, "save": true }))?;
            return Ok(reply.into());
        }

        let create = flag(args, "create")?.unwrap_or(false);
        let old = if path.is_file() {
            Config::load(&path)?
        } else {
            ensure!(
                create,
                "{} does not exist; pass create: true to start from the defaults",
                path.display()
            );
            Config {
                instance: path
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into(),
                ..Config::default()
            }
        };
        let mut value = serde_json::to_value(&old)?;
        // A new source kind replaces the old source instead of merging with it.
        if let (Some(new), Some(current)) = (
            changes.get("source").and_then(Value::as_object),
            value.get_mut("source"),
        ) && new
            .get("kind")
            .is_some_and(|k| Some(k) != current.get("kind"))
        {
            let mut source = Map::new();
            for key in ["width", "height", "fps"] {
                if let Some(v) = current.get(key) {
                    source.insert(key.into(), v.clone());
                }
            }
            *current = Value::Object(source);
        }
        merge(&mut value, &Value::Object(changes.clone()));
        let new: Config = serde_json::from_value(value).context("The changed config")?;
        new.validate()?;
        new.save(&path)?;
        let mut note = format!("Saved {}", path.display());
        let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
        if let Some(rig) = self.rigs.values_mut().find(|r| {
            let rp = r.path.canonicalize().unwrap_or_else(|_| r.path.clone());
            rp == canonical || r.path == path
        }) {
            let running = rig.overrides.apply(&new);
            if rig.engine.state().example.is_some() {
                note += "; this rig tracks a video with its own markers, so restart it to use the config's";
            } else {
                match rig.engine.update(&running) {
                    Ok(()) => {
                        rig.config = running;
                        note += "; applied to the running rig";
                    }
                    Err(e) => note += &format!("; restart the rig to apply: {e:#}"),
                }
            }
        }
        Ok(json!({ "path": path, "config": new, "note": note }).into())
    }

    fn start_rig(&mut self, args: &Map<String, Value>) -> Result<Output> {
        let (path, lock) = match text(args, "config")? {
            Some(name) => {
                let path = self.config_path(&name);
                ensure!(
                    path.is_file(),
                    "{} does not exist (list_configs shows the configs; update_config with create: true makes one)",
                    path.display()
                );
                let lock = ConfigLock::acquire(&path)?;
                (path, lock)
            }
            None => crate::installation::free_config(&self.directory.join("camera-a.toml"))?,
        };
        let saved = if path.is_file() {
            Config::load(&path)?
        } else {
            Config::default()
        };
        let serial = text(args, "serial")?;
        if let Some(s) = &serial {
            ensure!(
                crate::camera::validate_serial(s),
                "serial must be 1–256 trimmed characters without '#' or control characters"
            );
        }
        let mut overrides = Overrides {
            label: text(args, "label")?,
            serial: serial.clone(),
            zmq_port: port(args, "zmq_port")?,
            udp_port: port(args, "udp_port")?,
            udp_target: text(args, "udp_target")?,
            record: flag(args, "record")?.unwrap_or(false),
            ..Default::default()
        };
        let video = text(args, "video")?;
        let device = text(args, "device")?;
        let demo = flag(args, "demo")?.unwrap_or(false);
        let (width, height, fps) = saved.source.dimensions();
        ensure!(
            !(serial.is_some() && (video.is_some() || demo)),
            "serial cannot be combined with video or demo"
        );
        match (device, serial, &video, demo) {
            (Some(dev), ser, None, false) => {
                overrides.source = Some(camera_source_with_serial(&saved, &dev, ser));
            }
            (None, Some(ser), None, false) => {
                overrides.source = Some(camera_source_with_serial(&saved, "auto", Some(ser)));
            }
            (None, None, Some(video), false) => {
                let video = Path::new(video)
                    .canonicalize()
                    .with_context(|| format!("Video {video}"))?;
                overrides.source = Some(SourceConfig::Video {
                    path: video.to_string_lossy().into_owned(),
                    width,
                    height,
                    fps,
                    repeat: flag(args, "loop")?.unwrap_or(false),
                    realtime: !flag(args, "fast")?.unwrap_or(false),
                });
            }
            (None, None, None, true) => {
                overrides.source = Some(SourceConfig::Demo {
                    width,
                    height,
                    fps,
                    beat_hz: 0.8_f32.min(fps as f32 / 4.0),
                })
            }
            (None, None, None, false) => {}
            _ => bail!("Give at most one of camera (device/serial), video and demo"),
        }
        let limit = count(args, "frames")?;
        let wait = number(args, "wait_seconds")?
            .unwrap_or(5.0)
            .clamp(0.0, 60.0);
        let label = self.start(path, saved, overrides, lock, limit, video.is_some())?;
        self.settle(&label, wait);
        Ok(self.status(&label).into())
    }

    fn start(
        &mut self,
        path: PathBuf,
        saved: Config,
        overrides: Overrides,
        lock: ConfigLock,
        limit: Option<u64>,
        video_markers: bool,
    ) -> Result<String> {
        let config = overrides.apply(&saved);
        config.validate()?;
        let label = config.instance.clone();
        ensure!(
            !self.rigs.contains_key(&label),
            "A rig labelled {label:?} is already running; give this one another label"
        );
        let options = StartOptions {
            limit,
            video_markers,
            ..Default::default()
        };
        let engine = Engine::start_with(config.clone(), path.clone(), options)?;
        self.rigs.insert(
            label.clone(),
            Rig {
                engine,
                path,
                overrides,
                config,
                started: Instant::now(),
                _lock: lock,
            },
        );
        Ok(label)
    }

    /// Wait until a rig shows its first frame or stops, at most `seconds`.
    fn settle(&self, label: &str, seconds: f64) {
        let deadline = Instant::now() + Duration::from_secs_f64(seconds);
        while let Some(rig) = self.rigs.get(label) {
            let state = rig.engine.state();
            if state.latest.is_some() || state.finished || Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn launch_rigs(&mut self, args: &Map<String, Value>) -> Result<Output> {
        let manifest = self.config_path(&text(args, "manifest")?.unwrap_or("rigs".into()));
        let demo = flag(args, "demo")?.unwrap_or(false);
        let record = flag(args, "record")?.unwrap_or(false);
        let limit = count(args, "frames")?;
        let rigs = RigSet::load(&manifest)?.resolve(&manifest, demo)?;
        ensure!(
            !rigs.is_empty(),
            "{} has no enabled rigs",
            manifest.display()
        );
        let mut locks = Vec::new();
        for rig in &rigs {
            locks.push(ConfigLock::acquire(&rig.path)?);
        }
        let mut started = Vec::new();
        for (rig, lock) in rigs.into_iter().zip(locks) {
            let saved = Config::load(&rig.path)?;
            let mut overrides = rig.overrides.clone();
            overrides.record |= record || rig.record;
            if demo {
                let (width, height, fps) = saved.source.dimensions();
                overrides.source = Some(SourceConfig::Demo {
                    width,
                    height,
                    fps,
                    beat_hz: 0.8_f32.min(fps as f32 / 4.0),
                });
            }
            let video = matches!(overrides.source, Some(SourceConfig::Video { .. }));
            match self.start(rig.path, saved, overrides, lock, limit, video) {
                Ok(label) => started.push(label),
                Err(e) => {
                    for label in started {
                        if let Some(rig) = self.rigs.remove(&label) {
                            rig.engine.wait();
                        }
                    }
                    return Err(e);
                }
            }
        }
        for label in &started {
            self.settle(label, 5.0);
        }
        let rigs: Vec<Value> = started.iter().map(|l| self.status(l)).collect();
        Ok(json!({ "manifest": manifest, "rigs": rigs }).into())
    }

    fn status(&self, label: &str) -> Value {
        let Some(rig) = self.rigs.get(label) else {
            return Value::Null;
        };
        let state = rig.engine.state();
        let m = state.latest.as_ref().map(|s| &s.measurement);
        json!({
            "rig": label,
            "session_id": state.session_id,
            "mode": "headless",
            "config": rig.path,
            "source": state.source,
            "source_kind": state.source_kind,
            "source_fallback": state.source_fallback,
            "camera_serial": state.camera_serial,
            "camera_hardware_id": state.camera_hardware_id,
            "camera_port_id": state.camera_port_id,
            "running": !rig.engine.is_finished(),
            "paused": state.paused,
            "message": state.message,
            "error": state.error,
            "command_error": state.command_error,
            "camera_reconnect_error": state.camera_reconnect_error,
            "frames": state.frames,
            "frames_skipped": state.frames_skipped,
            "seconds": (rig.started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
            "fps": m.map(|m| (m.capture_fps * 10.0).round() / 10.0),
            "processing_us": m.map(|m| m.processing_us.round()),
            "angles_deg": m.map(angles),
            "own_markers": state.example.is_some(),
            "recording": {
                "active": state.recording.active,
                "finalized": state.recording.finalized,
                "take_id": state.recording.take_id,
                "control_stop_id": state.recording.control_stop_id,
                "frames_accepted": state.recording.accepted,
                "frames_written": state.recording.written,
                "megabytes": (state.recording.bytes as f64 / 1e4).round() / 100.0,
                "directory": state.recording.directory,
                "metadata": state.recording.metadata,
                "capture_pause_count": state.recording.capture_pause_count,
                "camera_disconnect_count": state.recording.camera_disconnect_count,
                "error": state.recording.error,
            },
            "recording_finalizations": state.recording_finalizations,
            "outputs": {
                "zmq": rig.config.output.zmq_enabled.then_some(&rig.config.output.zmq_bind),
                "zmq_subscribers": state.zmq_subscribers,
                "udp_target": rig.config.output.enabled.then_some(&rig.config.output.target),
                "udp_dropped": state.udp_dropped,
                "zmq_dropped": state.zmq_dropped,
                "output_error": state.output_error,
            },
        })
    }

    fn rig_status(&self, args: &Map<String, Value>) -> Result<Output> {
        if let Some(name) = text(args, "rig")? {
            if self.rigs.contains_key(&name) {
                return Ok(self.status(&name).into());
            }
            if let Some(receipt) = self.find_external_by_rig(&name) {
                return Ok(control::Client::new(receipt)
                    .execute("status", json!({}))?
                    .into());
            }
            bail!(
                "No rig {name:?} is running here or in a live GUI window. Running: {}",
                self.running_summary()
            );
        }
        let mut rigs: Vec<Value> = self.rigs.keys().map(|l| self.status(l)).collect();
        for receipt in self.discover_external() {
            if let Ok(live) = control::Client::new(receipt).execute("status", json!({})) {
                rigs.push(live);
            }
        }
        Ok(json!({ "rigs": rigs }).into())
    }

    fn control_rig(&mut self, args: &Map<String, Value>) -> Result<Output> {
        let command = text(args, "command")?.context("command is required")?;
        let cmd_args = args
            .get("args")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        ensure!(cmd_args.is_object(), "args must be an object");

        // `arrange_grid` across all live GUI windows when rig is omitted or "all".
        let rig_name = text(args, "rig")?;
        if command == "arrange_grid" && rig_name.as_deref().is_none_or(|r| r == "all") {
            let external = self.discover_external();
            ensure!(
                !external.is_empty(),
                "No live Rekkefly GUI windows were discovered to arrange"
            );
            let count = external.len();
            let cols = cmd_args
                .get("columns")
                .and_then(Value::as_u64)
                .map(|c| c.clamp(1, MAX_GRID_DIMENSION as u64) as usize)
                .unwrap_or_else(|| square_columns(count));
            let rows = cmd_args
                .get("rows")
                .and_then(Value::as_u64)
                .map(|r| r.clamp(1, MAX_GRID_DIMENSION as u64) as usize)
                .unwrap_or_else(|| count.div_ceil(cols));
            let gap = cmd_args.get("gap").and_then(Value::as_f64);
            let monitor = cmd_args.get("monitor").and_then(Value::as_u64);
            let mut arranged = Vec::new();
            for (slot, receipt) in external.into_iter().enumerate() {
                let mut grid_obj = json!({
                    "columns": cols,
                    "rows": rows,
                    "slot": slot,
                    "total": count,
                });
                if let Some(g) = gap {
                    grid_obj["gap"] = json!(g);
                }
                if let Some(m) = monitor {
                    grid_obj["monitor"] = json!(m);
                }
                let status = control::Client::new(receipt.clone())
                    .execute("window_layout", json!({ "grid": grid_obj }))?;
                arranged.push(json!({
                    "instance": receipt.instance,
                    "pid": receipt.pid,
                    "slot": slot,
                    "status": status,
                }));
            }
            return Ok(json!({
                "columns": cols,
                "rows": rows,
                "arranged": arranged,
            })
            .into());
        }

        let name = rig_name
            .context("rig is required (or use command=\"arrange_grid\" for all GUI windows)")?;
        if let Some(rig) = self.rigs.get(&name) {
            let wait_paused = |target: bool| {
                let deadline = Instant::now() + Duration::from_secs(2);
                while rig.engine.state().paused != target && Instant::now() < deadline {
                    if rig.engine.is_finished() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            match command.as_str() {
                "pause" => {
                    rig.engine.pause(true)?;
                    wait_paused(true);
                }
                "resume" | "start" => {
                    rig.engine.pause(false)?;
                    wait_paused(false);
                }
                "stop" => rig.engine.stop(),
                "step" => {
                    let step_count = match cmd_args.get("frames").filter(|v| !v.is_null()) {
                        Some(v) => v.as_u64().context("step frames must be an integer >= 1")?,
                        None => 1,
                    };
                    if !rig.engine.state().paused {
                        rig.engine.pause(true)?;
                        wait_paused(true);
                    }
                    let before = rig.engine.state().frames;
                    rig.engine.step_frames(step_count)?;
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while rig.engine.state().frames < before + step_count
                        && Instant::now() < deadline
                    {
                        if rig.engine.is_finished() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                "load_background" => rig.engine.load_background()?,
                "retry_camera" => rig.engine.retry_camera()?,
                "window_layout" | "arrange_grid" | "set_view" => {
                    bail!("{command} applies only to live GUI windows, and {name:?} is headless")
                }
                other => bail!("Unsupported control_rig command: {other}"),
            }
            return Ok(self.status(&name).into());
        }

        if let Some(receipt) = self.find_external_by_rig(&name) {
            let mapped = if command == "arrange_grid" {
                "window_layout"
            } else {
                command.as_str()
            };
            let reply = control::Client::new(receipt).execute(mapped, cmd_args)?;
            return Ok(reply.into());
        }

        bail!(
            "No rig {name:?} is running here or in a live GUI window. Running: {}",
            self.running_summary()
        )
    }

    fn gui_inspect(&self, args: &Map<String, Value>) -> Result<Output> {
        let action =
            text(args, "action")?.context("action is required (surfaces, screenshot, or ui)")?;
        let receipt = match text(args, "rig")? {
            Some(name) => self.find_external_by_rig(&name).ok_or_else(|| {
                anyhow!(
                    "No live GUI window {name:?} found. Discovered: {}",
                    self.running_summary()
                )
            })?,
            None => {
                let mut all = self.discover_external();
                ensure!(
                    !all.is_empty(),
                    "No live Rekkefly GUI windows found (launch Rekkefly with a window first)"
                );
                ensure!(
                    all.len() == 1,
                    "Multiple GUI windows are open ({}); pass `rig` to select one",
                    all.iter()
                        .map(|r| r.instance.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                all.remove(0)
            }
        };
        let client = control::Client::new(receipt);
        match action.as_str() {
            "surfaces" => Ok(client.surfaces()?.into()),
            "screenshot" => {
                let save = text(args, "path")?.map(PathBuf::from);
                let (png, meta) = client.screenshot(save.as_deref())?;
                Ok(Output {
                    value: meta,
                    image: Some(("image/png", png)),
                })
            }
            "ui" => {
                let ui_args = args
                    .get("ui")
                    .cloned()
                    .context("ui object is required when action=\"ui\"")?;
                ensure!(ui_args.is_object(), "ui must be a JSON object");
                Ok(client.ui(ui_args)?.into())
            }
            other => bail!("action must be surfaces, screenshot or ui, not {other:?}"),
        }
    }

    /// Every frame of a running rig for `seconds`, summarised.
    fn measure(&self, args: &Map<String, Value>) -> Result<Output> {
        let (label, rig) = self.rig(args)?;
        let seconds = number(args, "seconds")?.unwrap_or(5.0);
        ensure!(
            seconds > 0.0 && seconds <= 600.0,
            "seconds must be more than 0 and at most 600"
        );
        let receiver = rig.engine.subscribe(65_536)?;
        let path = text(args, "csv")?;
        let mut csv = path
            .as_ref()
            .map(|p| {
                std::fs::File::create(p)
                    .map(std::io::BufWriter::new)
                    .with_context(|| format!("Create {p}"))
            })
            .transpose()?;
        if let Some(out) = &mut csv {
            writeln!(
                out,
                "sequence,timestamp_ns,left_deg,right_deg,left_minus_right_deg,head_deg,abdomen_deg,processing_us"
            )?;
        }
        let deadline = Instant::now() + Duration::from_secs_f64(seconds);
        let mut stats: [Accumulator; 5] = Default::default();
        let (mut frames, mut skipped, mut previous) = (0u64, 0u64, None::<u64>);
        let (mut first, mut last) = (None, 0u64);
        let mut processing = 0.0_f64;
        let deg = |a: Option<f32>| {
            a.map(|a| format!("{:.3}", a.to_degrees()))
                .unwrap_or_default()
        };
        while let Some(wait) = deadline.checked_duration_since(Instant::now()) {
            let Ok(m) = receiver.recv_timeout(wait) else {
                if rig.engine.is_finished() {
                    break;
                }
                continue;
            };
            if let Some(p) = previous {
                skipped += m.sequence.saturating_sub(p + 1);
            }
            previous = Some(m.sequence);
            first.get_or_insert(m.timestamp_ns);
            last = m.timestamp_ns;
            frames += 1;
            processing += m.processing_us as f64;
            for (s, v) in stats.iter_mut().zip([
                m.left.angle_rad,
                m.right.angle_rad,
                m.left_minus_right_rad,
                m.head.angle_rad,
                m.abdomen.angle_rad,
            ]) {
                s.add(v);
            }
            if let Some(out) = &mut csv {
                writeln!(
                    out,
                    "{},{},{},{},{},{},{},{:.1}",
                    m.sequence,
                    m.timestamp_ns,
                    deg(m.left.angle_rad),
                    deg(m.right.angle_rad),
                    deg(m.left_minus_right_rad),
                    deg(m.head.angle_rad),
                    deg(m.abdomen.angle_rad),
                    m.processing_us
                )?;
            }
        }
        if let Some(out) = &mut csv {
            out.flush()?;
        }
        ensure!(
            frames > 0,
            "No frames arrived in {seconds} s; check rig_status"
        );
        let span = last.saturating_sub(first.unwrap_or(last)) as f64 / 1e9;
        let [left, right, left_minus_right, head, abdomen] = stats.map(|s| s.stats());
        Ok(json!({
            "rig": label,
            "frames": frames,
            "skipped_frames": skipped,
            "seconds": (span * 1000.0).round() / 1000.0,
            "fps": if span > 0.0 { ((frames - 1) as f64 / span * 10.0).round() / 10.0 } else { 0.0 },
            "processing_us": (processing / frames as f64).round(),
            "angles_deg": {
                "left": left, "right": right, "left_minus_right": left_minus_right,
                "head": head, "abdomen": abdomen,
            },
            "csv": path,
        })
        .into())
    }

    fn stop_rig(&mut self, args: &Map<String, Value>) -> Result<Output> {
        if let Some(name) = text(args, "rig")?
            && !self.rigs.contains_key(&name)
            && let Some(receipt) = self.find_external_by_rig(&name)
        {
            let stopped = control::Client::new(receipt).execute("stop", json!({}))?;
            return Ok(json!({ "stopped": [stopped] }).into());
        }
        let labels: Vec<String> = if args.contains_key("rig") {
            vec![self.rig(args)?.0.clone()]
        } else {
            self.rigs.keys().cloned().collect()
        };
        let mut stopped = Vec::new();
        for label in labels {
            let Some(rig) = self.rigs.get(&label) else {
                continue;
            };
            rig.engine.stop();
            let deadline = Instant::now() + Duration::from_secs(20);
            while !rig.engine.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let status = self.status(&label);
            if let Some(rig) = self.rigs.remove(&label) {
                rig.engine.wait();
            }
            stopped.push(status);
        }
        Ok(json!({ "stopped": stopped }).into())
    }

    pub fn stop_all(&mut self) {
        for (_, rig) in std::mem::take(&mut self.rigs) {
            rig.engine.wait();
        }
    }

    fn record(&mut self, args: &Map<String, Value>) -> Result<Output> {
        let name = text(args, "rig")?.context("rig is required")?;
        let enabled = flag(args, "enabled")?.context("enabled is required")?;
        let dir_arg = text(args, "directory")?.map(|d| {
            let p = PathBuf::from(d);
            if p.is_absolute() {
                p
            } else {
                std::env::current_dir().unwrap_or_default().join(p)
            }
        });
        let stop_request_id = text(args, "stop_request_id")?;
        let encoding = text(args, "format")?.or(text(args, "encoding")?);
        let metadata = args.get("recording_metadata").cloned();
        let parsed_metadata = metadata
            .as_ref()
            .filter(|v| !v.is_null())
            .map(RecordingMetadata::parse_flexible)
            .transpose()?;
        let format_override = match encoding.as_deref() {
            None | Some("configured") => None,
            Some("mjpeg") => Some(VideoFormat::Mjpeg),
            Some("png") => Some(VideoFormat::Png),
            Some("raw") => Some(VideoFormat::Raw),
            Some(other) => {
                bail!("format/encoding must be configured, mjpeg, png or raw, not {other:?}")
            }
        };

        // 1. Headless rig inside this MCP server.
        if self.rigs.contains_key(&name) {
            if enabled {
                let start_options = RecordingStartOptions {
                    format_override: format_override
                        .or_else(|| dir_arg.is_some().then_some(VideoFormat::Mjpeg)),
                    raw: true,
                    metadata: parsed_metadata.clone(),
                };
                let rig = self.rigs.get(&name).unwrap();
                if let Some(dir) = &dir_arg {
                    rig.engine
                        .record_to_with_options(dir.clone(), start_options)?;
                } else {
                    rig.engine.record_with_options(true, start_options)?;
                }
                let deadline = Instant::now() + Duration::from_secs(15);
                loop {
                    let state = rig.engine.state();
                    if let Some(err) = &state.recording.error {
                        bail!("{err}");
                    }
                    if let Some(cmd_err) = &state.command_error {
                        bail!("{cmd_err}");
                    }
                    if state.recording.active && (state.recording.accepted > 0 || state.paused) {
                        if let (Some(meta), Some(take_dir)) =
                            (&metadata, state.recording.directory.as_ref())
                        {
                            let sidecar = take_dir.join("recording_metadata.json");
                            if !sidecar.exists()
                                && let Ok(bytes) = serde_json::to_vec_pretty(meta)
                            {
                                let _ = atomic_write(&sidecar, &bytes);
                            }
                        }
                        break;
                    }
                    ensure!(
                        Instant::now() < deadline,
                        "Timed out waiting for recording to accept its first frame"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            } else {
                let rig = self.rigs.get(&name).unwrap();
                if let (Some(dir), Some(req_id)) = (&dir_arg, &stop_request_id) {
                    rig.engine.stop_recording_if(dir.clone(), req_id.clone())?;
                } else {
                    rig.engine.record(false)?;
                }
                let deadline = Instant::now() + Duration::from_secs(15);
                loop {
                    let state = rig.engine.state();
                    if let Some(err) = &state.recording.error {
                        bail!("{err}");
                    }
                    if !state.recording.active
                        && (state.recording.finalized || state.recording.accepted == 0)
                        && state.recording.accepted == state.recording.written
                    {
                        break;
                    }
                    ensure!(
                        Instant::now() < deadline,
                        "Timed out waiting for recording finalization to drain"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            return Ok(self.status(&name).into());
        }

        // 2. Live external GUI window via HTTP control bridge.
        if let Some(receipt) = self.find_external_by_rig(&name) {
            let client = control::Client::new(receipt);
            if enabled {
                let mut req = Map::new();
                if let Some(dir) = &dir_arg {
                    req.insert(
                        "directory".into(),
                        Value::String(dir.to_string_lossy().into_owned()),
                    );
                }
                if let Some(enc) = &encoding {
                    req.insert("recording_tuning".into(), json!({ "encoding": enc }));
                }
                if let Some(meta) = &parsed_metadata {
                    req.insert("recording_metadata".into(), serde_json::to_value(meta)?);
                }
                client.execute("record_start", Value::Object(req))?;
                let deadline = Instant::now() + Duration::from_secs(15);
                loop {
                    let status = client.execute("status", json!({}))?;
                    if let Some(err) = status["recording"]["error"].as_str() {
                        bail!("{err}");
                    }
                    let active = status["recording"]["active"].as_bool() == Some(true);
                    let accepted = status["recording"]["frames_accepted"].as_u64().unwrap_or(0);
                    let paused = status["paused"].as_bool() == Some(true);
                    if active && (accepted > 0 || paused) {
                        if let (Some(meta), Some(take_dir)) = (
                            &metadata,
                            status["recording"]["directory"].as_str().map(PathBuf::from),
                        ) {
                            let sidecar = take_dir.join("recording_metadata.json");
                            if !sidecar.exists()
                                && let Ok(bytes) = serde_json::to_vec_pretty(meta)
                            {
                                let _ = atomic_write(&sidecar, &bytes);
                            }
                        }
                        return Ok(status.into());
                    }
                    ensure!(
                        Instant::now() < deadline,
                        "Timed out waiting for GUI recording to accept its first frame"
                    );
                    std::thread::sleep(Duration::from_millis(25));
                }
            } else {
                let mut req = Map::new();
                if let (Some(dir), Some(req_id)) = (&dir_arg, &stop_request_id) {
                    req.insert(
                        "expected_directory".into(),
                        Value::String(dir.to_string_lossy().into_owned()),
                    );
                    req.insert("stop_request_id".into(), Value::String(req_id.clone()));
                }
                client.execute("record_stop", Value::Object(req))?;
                let deadline = Instant::now() + Duration::from_secs(15);
                loop {
                    let status = client.execute("status", json!({}))?;
                    if let Some(err) = status["recording"]["error"].as_str() {
                        bail!("{err}");
                    }
                    let active = status["recording"]["active"].as_bool() == Some(true);
                    let finalized = status["recording"]["finalized"].as_bool() == Some(true);
                    let accepted = status["recording"]["frames_accepted"].as_u64().unwrap_or(0);
                    let written = status["recording"]["frames_written"].as_u64().unwrap_or(0);
                    if !active && (finalized || accepted == 0) && accepted == written {
                        return Ok(status.into());
                    }
                    ensure!(
                        Instant::now() < deadline,
                        "Timed out waiting for GUI recording finalization"
                    );
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }

        bail!(
            "No rig {name:?} is running here or in a live GUI window. Running: {}",
            self.running_summary()
        )
    }

    fn save_background(&self, args: &Map<String, Value>) -> Result<Output> {
        let name = text(args, "rig")?.context("rig is required")?;
        if let Some(rig) = self.rigs.get(&name) {
            rig.engine.save_background()?;
            let path = rig
                .config
                .resolve(&rig.path, &rig.config.tracking.background_path);
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut message = String::new();
            while Instant::now() < deadline {
                message = rig.engine.state().message;
                if [
                    "Background saved",
                    "Save background",
                    "Background capture is off",
                ]
                .iter()
                .any(|m| message.starts_with(m))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            ensure!(message.starts_with("Background saved"), "{message}");
            return Ok(json!({ "rig": name, "background": path, "message": message }).into());
        }

        if let Some(receipt) = self.find_external_by_rig(&name) {
            let client = control::Client::new(receipt);
            client.execute("save_background", json!({}))?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let status = client.execute("status", json!({}))?;
                let msg = status["message"].as_str().unwrap_or("");
                if msg.starts_with("Background saved") {
                    return Ok(json!({ "rig": name, "message": msg, "status": status }).into());
                }
                if msg.starts_with("Save background")
                    || msg.starts_with("Background capture is off")
                {
                    bail!("{msg}");
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            bail!("Timed out waiting for GUI background capture");
        }

        bail!(
            "No rig {name:?} is running here or in a live GUI window. Running: {}",
            self.running_summary()
        )
    }

    fn snapshot(&self, args: &Map<String, Value>) -> Result<Output> {
        let width = count(args, "width")?.unwrap_or(640).clamp(64, 4096) as u32;
        let include_profiles = flag(args, "include_profiles")?.unwrap_or(false);
        let difference = flag(args, "difference")?.unwrap_or(false);

        if let Some(name) = text(args, "rig")? {
            if let Some(rig) = self.rigs.get(&name) {
                let state: State = rig.engine.state();
                let latest = state
                    .latest
                    .clone()
                    .context("No frame yet; check rig_status")?;
                let config = state.example.clone().unwrap_or_else(|| rig.config.clone());
                let display_frame = if difference {
                    latest
                        .foreground
                        .as_deref()
                        .cloned()
                        .unwrap_or_else(|| (*latest.frame).clone())
                } else {
                    (*latest.frame).clone()
                };
                return build_snapshot_output(
                    &display_frame,
                    &config,
                    &latest.measurement,
                    json!({ "rig": name, "frames": state.frames }),
                    width,
                    include_profiles,
                );
            }
            if let Some(receipt) = self.find_external_by_rig(&name) {
                let mut reply = control::Client::new(receipt).execute(
                    "snapshot",
                    json!({
                        "width": width,
                        "include_profiles": include_profiles,
                        "difference": difference,
                    }),
                )?;
                let jpeg = reply
                    .get_mut("image")
                    .and_then(Value::as_object_mut)
                    .and_then(|img| img.remove("jpeg_base64"))
                    .and_then(|v| v.as_str().map(control::decode_base64))
                    .transpose()?;
                return Ok(Output {
                    value: reply,
                    image: jpeg.map(|bytes| ("image/jpeg", bytes)),
                });
            }
            bail!(
                "No rig {name:?} is running here or in a live GUI window. Running: {}",
                self.running_summary()
            );
        }

        let video = PathBuf::from(
            text(args, "video")?.context("give rig (a running rig) or video (a file)")?,
        );
        let (config, path) = self.optional_config(args)?;
        let options = TrackOptions {
            video_markers: config.is_none(),
            ..Default::default()
        };
        let (config, own) = analyze::video_config(&video, config.as_ref(), &options)?;
        let index = count(args, "frame")?.unwrap_or(0);
        let (frame, measurement) = frame_of(&config, &path, index, difference)?;
        build_snapshot_output(
            &frame,
            &config,
            &measurement,
            json!({ "video": video, "frame": index, "own_markers": own }),
            width,
            include_profiles,
        )
    }

    /// A config given by name or path, and the path that resolves its files.
    fn optional_config(&self, args: &Map<String, Value>) -> Result<(Option<Config>, PathBuf)> {
        match text(args, "config")? {
            Some(name) => {
                let path = self.config_path(&name);
                Ok((Some(Config::load(&path)?), path))
            }
            None => Ok((None, self.directory.join("unused.toml"))),
        }
    }

    fn track_video(&self, args: &Map<String, Value>) -> Result<Output> {
        let video = PathBuf::from(text(args, "video")?.context("video is required")?);
        let (config, path) = self.optional_config(args)?;
        let method = parse_method_arg(text(args, "method")?.as_deref())?;
        let options = TrackOptions {
            frames: count(args, "frames")?,
            method,
            csv: text(args, "csv")?.map(PathBuf::from),
            jsonl: text(args, "jsonl")?.map(PathBuf::from),
            video_markers: flag(args, "video_markers")?.unwrap_or(config.is_none()),
        };
        let summary = analyze::track(&video, config.as_ref(), &path, &options)?;
        Ok(serde_json::to_value(summary)?.into())
    }

    fn evaluate_tracking(&self, args: &Map<String, Value>) -> Result<Output> {
        let method = parse_method_arg(text(args, "method")?.as_deref())?;
        if let Some(video) = text(args, "video")? {
            let video = PathBuf::from(video);
            let (config, path) = self.optional_config(args)?;
            let options = TrackOptions {
                frames: count(args, "frames")?,
                method,
                csv: text(args, "csv")?.map(PathBuf::from),
                jsonl: text(args, "jsonl")?.map(PathBuf::from),
                video_markers: flag(args, "video_markers")?.unwrap_or(config.is_none()),
            };
            let summary = analyze::track(&video, config.as_ref(), &path, &options)?;
            return Ok(json!({
                "mode": "video",
                "summary": summary,
            })
            .into());
        }

        // Deterministic synthetic ground-truth evaluation across intrusion scenarios.
        let (base_config, _) = self.optional_config(args)?;
        let (default_w, default_h) = base_config
            .as_ref()
            .map(|c| {
                let (w, h, _) = c.source.dimensions();
                (w, h)
            })
            .unwrap_or((640, 480));
        let eval_options = SyntheticEvalOptions {
            frames: count(args, "frames")?.unwrap_or(180).clamp(1, 10_000),
            width: default_w,
            height: default_h,
            method: Some(method.unwrap_or(Method::WingBlur)),
            subtract_background: flag(args, "subtract_background")?.unwrap_or(true),
            scenario: Some(text(args, "scenario")?.unwrap_or_else(|| "legs_kicks".into())),
            noise: number(args, "noise")?.map(|n| n as f32),
        };
        let report = analyze::try_evaluate_synthetic(base_config.as_ref(), &eval_options)?;
        Ok(report.into())
    }

    fn clip_video(&self, args: &Map<String, Value>) -> Result<Output> {
        let input = PathBuf::from(text(args, "input")?.context("input is required")?);
        let output = PathBuf::from(text(args, "output")?.context("output is required")?);
        let format = match text(args, "format")?.as_deref() {
            None | Some("mjpeg") => VideoFormat::Mjpeg,
            Some("png") => VideoFormat::Png,
            Some("raw") => VideoFormat::Raw,
            Some(other) => bail!("format is mjpeg, png or raw, not {other:?}"),
        };
        let quality = count(args, "quality")?.unwrap_or(90);
        ensure!((1..=100).contains(&quality), "quality must be 1–100");
        let options = ClipOptions {
            start: number(args, "start")?.unwrap_or(0.0),
            duration: number(args, "duration")?,
            format,
            quality: quality as u8,
            every: count(args, "every")?.unwrap_or(1).min(u32::MAX as u64) as u32,
        };
        let s = clip::clip(&input, &output, &options)?;
        Ok(json!({
            "output": output, "frames": s.frames, "width": s.width, "height": s.height,
            "fps": s.fps, "megabytes": (s.bytes as f64 / 1e4).round() / 100.0,
        })
        .into())
    }

    fn benchmark(&self, args: &Map<String, Value>) -> Result<Output> {
        let (config, _) = self.optional_config(args)?;
        let frames = count(args, "frames")?.unwrap_or(2000).clamp(1, 1_000_000);
        let result = analyze::benchmark(&config.unwrap_or_default(), frames)?;
        Ok(serde_json::to_value(result)?.into())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn parse_method_arg(value: Option<&str>) -> Result<Option<Method>> {
    match value {
        None => Ok(None),
        Some("robust" | "wing_blur") => Ok(Some(Method::WingBlur)),
        Some("classic" | "edge") => Ok(Some(Method::Edge)),
        Some("centroid") => Ok(Some(Method::Centroid)),
        Some(other) => bail!("method is robust, classic or centroid, not {other:?}"),
    }
}

fn build_snapshot_output(
    frame: &GrayFrame,
    config: &Config,
    measurement: &Measurement,
    mut value: Value,
    width: u32,
    include_profiles: bool,
) -> Result<Output> {
    let jpeg = overlay::render(frame, config, Some(measurement))
        .fit_width(width)
        .to_jpeg(85)?;
    value["angles_deg"] = angles(measurement);
    value["edges_deg"] = json!({
        "left": measurement.left.angles_rad.iter().map(|a| round(a.to_degrees())).collect::<Vec<_>>(),
        "right": measurement.right.angles_rad.iter().map(|a| round(a.to_degrees())).collect::<Vec<_>>(),
    });
    if include_profiles {
        let part_json = |p: &PartState, s: &Sector| {
            json!({
                "enabled": p.enabled,
                "threshold": s.threshold,
                "peak_gradient": p.peak_gradient,
                "strength": p.strength,
                "coverage": p.coverage,
                "gradients": p.gradients,
                "profile": p.profile,
                "filtered": p.filtered,
            })
        };
        value["profiles"] = json!({
            "left": part_json(&measurement.left, &config.tracking.left),
            "right": part_json(&measurement.right, &config.tracking.right),
            "head": part_json(&measurement.head, &config.tracking.head),
            "abdomen": part_json(&measurement.abdomen, &config.tracking.abdomen),
        });
    }
    value["image"] = json!({
        "width": frame.width,
        "height": frame.height,
        "legend": "Magenta dot head, cyan dot tail; red sector left wing, green right wing; bold line = reported edge, thin = other edges found.",
    });
    Ok(Output {
        value,
        image: Some(("image/jpeg", jpeg)),
    })
}

/// Standard base64 with padding, for image content.
fn base64(bytes: &[u8]) -> String {
    control::encode_base64(bytes)
}

fn round(v: f32) -> f64 {
    (v as f64 * 100.0).round() / 100.0
}

fn angles(m: &Measurement) -> Value {
    let deg = |a: Option<f32>| a.map(|a| round(a.to_degrees()));
    json!({
        "left": deg(m.left.angle_rad),
        "right": deg(m.right.angle_rad),
        "left_minus_right": deg(m.left_minus_right_rad),
        "left_plus_right": deg(m.left_plus_right_rad),
        "head": deg(m.head.angle_rad),
        "abdomen": deg(m.abdomen.angle_rad),
    })
}

fn source_summary(source: &SourceConfig) -> String {
    let (w, h, fps) = source.dimensions();
    let what = match source {
        SourceConfig::Camera { device, serial, .. } => match serial {
            Some(s) if !s.trim().is_empty() => format!("camera serial:{}", s.trim()),
            _ => format!("camera {device}"),
        },
        SourceConfig::Video { path, .. } => format!("video {path}"),
        SourceConfig::Network { url, .. } => format!("stream {url}"),
        SourceConfig::Demo { .. } => "simulated fly".into(),
    };
    format!("{what}, {w}×{h} @ {fps} fps")
}

/// Seek directly to `index` in an AVI without decoding intermediate frames,
/// then track that single frame (falling back to FFmpeg sequential read only for non-AVI containers).
fn frame_of(
    config: &Config,
    path: &Path,
    index: u64,
    difference: bool,
) -> Result<(GrayFrame, Measurement)> {
    let (w, h, _) = config.source.dimensions();
    let raw_frame = if let SourceConfig::Video {
        path: video_path, ..
    } = &config.source
    {
        let resolved = config.resolve(path, video_path);
        if avi::is_avi(&resolved) {
            let mut reader = AviReader::open(&resolved)?;
            let skipped = reader.skip(index)?;
            ensure!(
                skipped == index,
                "The video has fewer than {} frames",
                index + 1
            );
            let mut chunk = Vec::new();
            let mut pixels = Vec::new();
            ensure!(
                reader.next_frame(&mut chunk, &mut pixels)?,
                "The video has fewer than {} frames",
                index + 1
            );
            let info = reader.info();
            let fitted = frame::fit(pixels, (info.width, info.height), w, h)?;
            GrayFrame::new(w, h, fitted, 0, index)?
        } else {
            sequential_frame_of(config, path, index)?
        }
    } else {
        sequential_frame_of(config, path, index)?
    };

    let bg_file = config.resolve(path, &config.tracking.background_path);
    let background = if config.tracking.subtract_background {
        Some(
            GrayFrame::load(&bg_file)
                .with_context(|| format!("Background {}", bg_file.display()))?,
        )
    } else if difference && bg_file.is_file() {
        GrayFrame::load(&bg_file).ok()
    } else {
        None
    };

    let measurement = Tracker::new(config, w, h).process(
        &raw_frame,
        if config.tracking.subtract_background {
            background.as_ref()
        } else {
            None
        },
        0,
    )?;
    let display_frame = if difference
        && let Some(bg) = &background
        && bg.width == raw_frame.width
        && bg.height == raw_frame.height
    {
        raw_frame.difference(bg)?
    } else {
        raw_frame
    };
    Ok((display_frame, measurement))
}

fn sequential_frame_of(config: &Config, path: &Path, index: u64) -> Result<GrayFrame> {
    let child: source::ChildControl = Default::default();
    let mut opened = source::open(config, path, child)?.source;
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut frame = None;
    for _ in 0..=index {
        frame = Some(
            opened
                .next_frame(&stop)?
                .with_context(|| format!("The video has fewer than {} frames", index + 1))?,
        );
    }
    Ok(frame.expect("at least one frame was read"))
}

/// RFC 7386 JSON merge patch: objects merge, anything else replaces.
fn merge(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(target), Value::Object(patch)) => {
            for (key, value) in patch {
                if value.is_null() {
                    target.remove(key);
                } else {
                    merge(target.entry(key.clone()).or_insert(Value::Null), value);
                }
            }
        }
        (target, patch) => *target = patch.clone(),
    }
}

fn text(args: &Map<String, Value>, key: &str) -> Result<Option<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => bail!("{key} must be a string, not {other}"),
    }
}

fn flag(args: &Map<String, Value>, key: &str) -> Result<Option<bool>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(other) => bail!("{key} must be true or false, not {other}"),
    }
}

fn number(args: &Map<String, Value>, key: &str) -> Result<Option<f64>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|v| v.is_finite())
            .map(Some)
            .with_context(|| format!("{key} must be a number")),
    }
}

fn count(args: &Map<String, Value>, key: &str) -> Result<Option<u64>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .with_context(|| format!("{key} must be a whole number ≥ 0")),
    }
}

fn port(args: &Map<String, Value>, key: &str) -> Result<Option<u16>> {
    count(args, key)?
        .map(|p| {
            u16::try_from(p)
                .ok()
                .filter(|p| *p > 0)
                .context(format!("{key} must be 1–65535"))
        })
        .transpose()
}

/// Every tool, with a JSON Schema for its arguments.
pub fn tools() -> Vec<Value> {
    let string = |d: &str| json!({"type": "string", "description": d});
    let boolean = |d: &str| json!({"type": "boolean", "description": d});
    let integer = |d: &str| json!({"type": "integer", "minimum": 0, "description": d});
    let number = |d: &str| json!({"type": "number", "minimum": 0, "description": d});
    let rig = string(
        "A running headless or GUI rig's label (or config name), as rig_status / list_instances lists it.",
    );
    let config = string(
        "A config name in the config folder (camera-a, bogong-moth) or a path to a .toml file.",
    );
    let tool = |name: &str,
                title: &str,
                description: &str,
                properties: Value,
                required: &[&str],
                read_only: bool,
                destructive: bool| {
        json!({
            "name": name,
            "title": title,
            "description": description,
            "inputSchema": {
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false,
            },
            "annotations": {
                "title": title,
                "readOnlyHint": read_only,
                "destructiveHint": destructive,
                "idempotentHint": read_only,
                "openWorldHint": false,
            },
        })
    };
    vec![
        tool(
            "list_cameras",
            "List cameras",
            "Cameras this computer can open, returning both display strings (`cameras`) and structured `devices` with USB serial numbers, persistent hardware IDs, port IDs, duplicate-serial flags (`hardware_id_ambiguous`), occupancy (`in_use_by`), backend indices and `preferred_selector`.",
            json!({}),
            &[],
            true,
            false,
        ),
        tool(
            "list_configs",
            "List rig configs",
            "Every rig config (.toml) in the config folder with its camera or video, outputs and whether it is running headless or open in a live GUI window, plus rig manifests (rigs.toml).",
            json!({}),
            &[],
            true,
            false,
        ),
        tool(
            "list_instances",
            "List live Rekkefly instances",
            "Discover all running Rekkefly GUI windows and headless MCP rigs on this computer, with their PID, instance label, config path, live control URL and current status.",
            json!({}),
            &[],
            true,
            false,
        ),
        tool(
            "get_config",
            "Read a config",
            "A rig config as JSON (every field) and as its commented TOML file, reading live in-memory state if open in a GUI window.",
            json!({"config": config}),
            &["config"],
            true,
            false,
        ),
        tool(
            "update_config",
            "Change a config",
            "Change fields of a rig config and save it (comments in the file are kept). `changes` is a JSON merge patch on the get_config JSON, for example {\"tracking\": {\"left\": {\"spike_width_deg\": 6}}} or {\"head\": {\"x\": 320, \"y\": 170}}. Invalid values are rejected and nothing is written. Applies immediately to any headless or live GUI rig running this config without overwrite races.",
            json!({"config": config, "changes": {"type": "object", "description": "The fields to change, nested as in get_config."},
                   "create": boolean("Create the config from the defaults if it does not exist (default false).")}),
            &["config", "changes"],
            false,
            true,
        ),
        tool(
            "start_rig",
            "Start a rig",
            "Start tracking headless with a config and publish its outputs (Kinefly ZMQ, UDP). Give a camera `serial` or `device`, a `video` file or `demo` to override the config's source for this run only; the other overrides apply to this run only too. Returns the rig's status once it shows its first frame (or fails).",
            json!({"config": string("A config name or path. Default: the next free rig config (camera-a, camera-b, …)."),
                   "device": string("Camera for this run: auto, a hardware ID or number from list_cameras, a device path or unique name."),
                   "serial": string("Exact USB hardware serial number for this run."),
                   "video": string("Track this video file for this run (AVI natively; other formats need FFmpeg). Uses the video's own markers if it has them."),
                   "demo": boolean("Track the simulated fly for this run."),
                   "label": string("Label (instance name) for this run; also the rig's id here."),
                   "zmq_port": integer("Publish Kinefly ZMQ on this TCP port for this run."),
                   "udp_port": integer("Send UDP measurements from this local port for this run."),
                   "udp_target": string("Send UDP measurements to this IP:port for this run."),
                   "record": boolean("Record video from the start."),
                   "fast": boolean("With a video: as fast as possible instead of at its frame rate."),
                   "loop": boolean("With a video: play it in a loop."),
                   "frames": integer("Stop after this many frames."),
                   "wait_seconds": number("How long to wait for the first frame (default 5).")}),
            &[],
            false,
            false,
        ),
        tool(
            "launch_rigs",
            "Start every rig in a manifest",
            "Start every enabled rig in a rig manifest (rigs.toml): each with its own label, camera or video and ports. All or none: if one cannot start, the others are stopped again.",
            json!({"manifest": string("Manifest name or path (default rigs)."),
                   "demo": boolean("Use the simulated fly for every rig (to test ports and labels)."),
                   "record": boolean("Record every rig."),
                   "frames": integer("Stop each rig after this many frames.")}),
            &[],
            false,
            false,
        ),
        tool(
            "rig_status",
            "Rig status and live angles",
            "Status of one running headless or GUI rig (or all): frames, frame rate, tracking time, latest wing angles in degrees (left, right, L−R, head, abdomen), recording progress/finalizations and outputs.",
            json!({"rig": rig.clone()}),
            &[],
            true,
            false,
        ),
        tool(
            "control_rig",
            "Control a running rig or GUI window",
            "Send an operational command (pause, resume, start, stop, step, retry_camera, load_background, window_layout, arrange_grid, or set_view) to a running headless or GUI rig, or arrange_grid across all open GUI windows.",
            json!({"rig": rig.clone(),
                   "command": {"type": "string", "enum": ["pause", "resume", "start", "stop", "step", "retry_camera", "load_background", "window_layout", "arrange_grid", "set_view"], "description": "Operational command to run."},
                   "args": {"type": "object", "description": "Optional arguments (e.g. {size: [640, 480], position: [0, 28], grid: {columns: 2, rows: 2, slot: 0}} or {diagnostics: true, overlays: true})."}}),
            &["command"],
            false,
            false,
        ),
        tool(
            "gui_inspect",
            "Inspect or drive a live GUI window",
            "Inspect native GUI viewport surfaces (`action = \"surfaces\"`), capture the rendered window as a PNG (`action = \"screenshot\"`), or inject synthetic clicks/drags/keys (`action = \"ui\"`).",
            json!({"rig": rig.clone(),
                   "action": {"type": "string", "enum": ["surfaces", "screenshot", "ui"], "description": "GUI inspection or interaction action."},
                   "path": string("With action=\"screenshot\": optional file path to also write the PNG."),
                   "ui": {"type": "object", "description": "With action=\"ui\": {action: \"click\"|\"move\"|\"press\"|\"release\"|\"drag\"|\"scroll\"|\"key\"|\"text\", x, y, to_x, to_y, button, key, text, ctrl, shift, alt, command}."}}),
            &["action"],
            false,
            false,
        ),
        tool(
            "measure",
            "Measure a rig for a while",
            "Collect every frame of a running rig for some seconds and summarise each angle in degrees (frames measured, mean, spread, minimum, maximum), for example the mean L−R of a trial. skipped_frames counts gaps in the camera's frame numbers. Optionally writes every frame to a CSV. Blocks for `seconds`.",
            json!({"rig": rig.clone(),
                   "seconds": number("How long to measure (default 5, at most 600)."),
                   "csv": string("Also write every frame here (degrees).")}),
            &["rig"],
            true,
            false,
        ),
        tool(
            "stop_rig",
            "Stop a rig",
            "Stop a rig (or every headless rig started here if none is named), finishing any recording, and return its final status.",
            json!({"rig": rig.clone()}),
            &[],
            false,
            false,
        ),
        tool(
            "record",
            "Start or stop recording",
            "Start or stop recording a running headless or GUI rig, waiting up to 15 s for the first accepted frame on start and for complete writer finalization (`accepted == written`) on stop.",
            json!({"rig": rig.clone(),
                   "enabled": boolean("true starts, false stops."),
                   "directory": string("Optional target directory for an owned take (start) or expected directory (stop)."),
                   "format": {"type": "string", "enum": ["configured", "mjpeg", "png", "raw"], "description": "Optional recording codec override."},
                   "encoding": {"type": "string", "enum": ["configured", "mjpeg", "png", "raw"], "description": "Alias for format (MATREX VR recording_tuning compatibility)."},
                   "stop_request_id": string("Optional 32-hex stop request token when stopping an owned take."),
                   "recording_metadata": {"type": "object", "description": "Optional experiment/trial metadata ({experiment_id, trial_id, trigger_id, trigger_unix_ns, tags})."}}),
            &["rig", "enabled"],
            false,
            false,
        ),
        tool(
            "save_background",
            "Save the background",
            "Save a running headless or GUI rig's next frame as its background image, for background subtraction. Capture an empty scene first.",
            json!({"rig": rig.clone()}),
            &["rig"],
            false,
            true,
        ),
        tool(
            "snapshot",
            "Look at the tracking",
            "An image of a frame with the tracking drawn on it (body axis, sectors, detected edges) and its angles. Works on live headless or GUI rigs (`rig`) or any indexed frame of a video file (`video` + `frame`, O(1) indexed seek on AVI). Pass `include_profiles: true` to inspect raw/filtered angular profiles and candidate edge gradients.",
            json!({"rig": rig,
                   "video": string("A video file, instead of a running rig."),
                   "frame": integer("With video: the zero-based frame number (default 0; O(1) seek on AVI)."),
                   "config": string("With video: the config whose markers to use (default: the video's own, or the defaults)."),
                   "width": integer("Image width in pixels (default 640)."),
                   "include_profiles": boolean("Include raw/filtered angular profiles, candidate gradients, peak_gradient, threshold and ROI coverage."),
                   "difference": boolean("Render the background-subtracted foreground frame when available.")}),
            &[],
            true,
            false,
        ),
        tool(
            "track_video",
            "Track a video file",
            "Track every frame of a video as fast as possible and summarise it: frames per second, tracking time, and mean, spread and range of each angle. Optionally writes a CSV (one row per frame) and the full measurements as JSON lines.",
            json!({"video": string("The video file."),
                   "config": string("Config whose markers and settings to use (default: the video's own markers, or the defaults)."),
                   "method": {"type": "string", "enum": ["robust", "classic", "centroid"], "description": "Override the wing detector: robust (ignores legs and antennae), classic (Kinefly's strongest edge) or centroid."},
                   "frames": integer("Stop after this many frames."),
                   "csv": string("Write per-frame angles here."),
                   "jsonl": string("Write full measurements here."),
                   "video_markers": boolean("Use the video's own markers (a .toml beside it) even when a config is given.")}),
            &["video"],
            false,
            false,
        ),
        tool(
            "evaluate_tracking",
            "Evaluate tracking accuracy and speed",
            "Run deterministic synthetic ground-truth intrusion evaluation (clean, legs_kicks, antennae, reaching_legs, faint_wings, noisy_faint_reaching, or all) or evaluate an offline video file, reporting error percentiles (median, p95, p99, max, >4° count) and µs/frame speed.",
            json!({"video": string("Optional video file to evaluate; omit to run synthetic ground-truth scenarios."),
                   "scenario": {"type": "string", "enum": ["clean", "legs_kicks", "antennae", "reaching_legs", "faint_wings", "noisy_faint_reaching", "all"], "description": "Synthetic intrusion scenario (default legs_kicks)."},
                   "config": string("Optional config name or path."),
                   "method": {"type": "string", "enum": ["robust", "classic", "centroid"], "description": "Detector method (default robust)."},
                   "frames": integer("Frames to evaluate (default 180 for synthetic, full video for video)."),
                   "subtract_background": boolean("Use background subtraction in synthetic evaluation (default true)."),
                   "noise": number("Override synthetic Gaussian sensor noise in gray levels."),
                   "csv": string("With video: optional CSV output path."),
                   "jsonl": string("With video: optional JSONL output path."),
                   "video_markers": boolean("With video: use the video's own markers.")}),
            &[],
            true,
            false,
        ),
        tool(
            "clip_video",
            "Cut a video",
            "Cut part of a video into a new, usually much smaller AVI. Never overwrites.",
            json!({"input": string("The video to cut (AVI natively; other formats need FFmpeg)."),
                   "output": string("The new AVI file."),
                   "start": number("Seconds to skip."),
                   "duration": number("Seconds to keep (default: to the end)."),
                   "format": {"type": "string", "enum": ["mjpeg", "png", "raw"], "description": "mjpeg (small, default), png (lossless) or raw."},
                   "quality": integer("MJPEG quality 1–100 (default 90)."),
                   "every": integer("Keep every Nth frame.")}),
            &["input", "output"],
            false,
            false,
        ),
        tool(
            "benchmark",
            "Measure tracking speed",
            "Tracking time per frame for a config on a synthetic frame (no camera needed).",
            json!({"config": string("Config to measure (default: the defaults, 640×480)."),
                   "frames": integer("Frames to time (default 2000).")}),
            &[],
            true,
            false,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
    }

    #[test]
    fn merge_patch_follows_rfc_7386() {
        let mut v = json!({"a": {"b": 1, "c": 2}, "d": [1, 2]});
        merge(
            &mut v,
            &json!({"a": {"b": 5, "c": null}, "d": [3], "e": "x"}),
        );
        assert_eq!(v, json!({"a": {"b": 5}, "d": [3], "e": "x"}));
    }

    #[test]
    fn every_tool_has_a_closed_schema_and_a_description() {
        for tool in tools() {
            assert!(tool["description"].as_str().unwrap().len() > 20, "{tool}");
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
            for required in tool["inputSchema"]["required"].as_array().unwrap() {
                assert!(
                    tool["inputSchema"]["properties"]
                        .get(required.as_str().unwrap())
                        .is_some()
                );
            }
        }
    }
}
