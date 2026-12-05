//! Video recording on a dedicated bounded writer. MJPEG (default), lossless
//! PNG or raw Y800 frames in AVI segments, plus exact per-frame timestamps,
//! trial metadata, and sync lifecycle sidecars.
use crate::{
    avi::{self, AviWriter, VideoFormat},
    config::{Config, SourceConfig},
    frame::{GrayFrame, unix_ns},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::Instant,
};

pub const MAX_RECORDING_TAGS: usize = 32;

fn deserialize_optional_u64<'de, D>(deserializer: D) -> std::result::Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrU64 {
        U64(u64),
        Str(String),
    }
    match Option::<StringOrU64>::deserialize(deserializer)? {
        None => Ok(None),
        Some(StringOrU64::U64(v)) => Ok(Some(v)),
        Some(StringOrU64::Str(s)) => {
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(serde::de::Error::custom(
                    "trigger_unix_ns string must contain only ASCII decimal digits",
                ));
            }
            s.parse::<u64>().map(Some).map_err(|_| {
                serde::de::Error::custom("trigger_unix_ns exceeds u64 nanosecond range")
            })
        }
    }
}

/// Optional experiment/trial metadata supplied on `record_start` by MATREX VR
/// or automation clients and persisted into `recording.json`.
#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordingMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub trigger_unix_ns: Option<u64>,
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
}
impl RecordingMetadata {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.tags.len() <= MAX_RECORDING_TAGS,
            "recording_metadata.tags supports at most {MAX_RECORDING_TAGS} entries (got {})",
            self.tags.len()
        );
        let valid_value = |s: &str| s.len() <= 1024 && !s.chars().any(char::is_control);
        for (name, field) in [
            ("experiment_id", &self.experiment_id),
            ("trial_id", &self.trial_id),
            ("trigger_id", &self.trigger_id),
        ] {
            if let Some(value) = field {
                ensure!(
                    valid_value(value),
                    "recording_metadata.{name} must be at most 1024 bytes without control characters"
                );
            }
        }
        for (k, v) in &self.tags {
            ensure!(
                !k.is_empty() && k.len() <= 128 && !k.chars().any(char::is_control),
                "recording_metadata.tags keys must be 1..=128 bytes without control characters"
            );
            ensure!(
                valid_value(v),
                "recording_metadata.tags[{k:?}] must be at most 1024 bytes without control characters"
            );
        }
        Ok(())
    }

    /// Parses canonical `RecordingMetadata` or coerces flat agent key-value objects into `tags`.
    pub fn parse_flexible(value: &Value) -> Result<Self> {
        if let Ok(strict) = serde_json::from_value::<Self>(value.clone()) {
            strict.validate()?;
            return Ok(strict);
        }
        let obj = value
            .as_object()
            .context("recording_metadata must be a JSON object")?;
        let mut canonical = Map::new();
        let mut extra_tags = match obj.get("tags") {
            None | Some(Value::Null) => BTreeMap::new(),
            Some(v) => serde_json::from_value::<BTreeMap<String, String>>(v.clone())
                .context("recording_metadata.tags must map strings to strings")?,
        };
        for (k, v) in obj {
            match k.as_str() {
                "experiment_id" | "trial_id" | "trigger_id" | "trigger_unix_ns" => {
                    canonical.insert(k.clone(), v.clone());
                }
                "tags" => {}
                _ => {
                    let rendered = match v {
                        Value::Null => continue,
                        Value::String(s) => s.clone(),
                        Value::Bool(b) => b.to_string(),
                        Value::Number(n) => n.to_string(),
                        other => bail!(
                            "recording_metadata.{k} must be a string, number, or boolean (got {other})"
                        ),
                    };
                    extra_tags.insert(k.clone(), rendered);
                }
            }
        }
        canonical.insert("tags".into(), serde_json::to_value(extra_tags)?);
        let parsed: Self = serde_json::from_value(Value::Object(canonical))
            .context("Invalid recording_metadata")?;
        parsed.validate()?;
        Ok(parsed)
    }
}

/// Options parsed from MATREX VR / live-control `record_start` requests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordingStartOptions {
    pub format_override: Option<VideoFormat>,
    pub raw: bool,
    pub metadata: Option<RecordingMetadata>,
}
impl Default for RecordingStartOptions {
    fn default() -> Self {
        Self {
            format_override: None,
            raw: true,
            metadata: None,
        }
    }
}
impl RecordingStartOptions {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.raw,
            "record_options.raw = false is unsupported; Rekkefly always records the camera video stream"
        );
        if let Some(meta) = &self.metadata {
            meta.validate()?;
        }
        Ok(())
    }

    /// Parses `record_options`, `recording_tuning`, and `recording_metadata`
    /// from a `record_start` control payload.
    pub fn from_control_args(args: &Value) -> Result<Self> {
        let mut raw = true;
        let mut has_debug_field = false;
        let mut explicit_raw_flag = None;
        if let Some(ro) = args.get("record_options").filter(|v| !v.is_null()) {
            let obj = ro
                .as_object()
                .context("record_options must be a JSON object")?;
            for key in obj.keys() {
                ensure!(
                    matches!(key.as_str(), "raw" | "debug"),
                    "Unsupported record_options field {key:?}"
                );
            }
            if let Some(r) = obj.get("raw") {
                let flag = r
                    .as_bool()
                    .context("record_options.raw must be a boolean")?;
                raw = flag;
                explicit_raw_flag = Some(flag);
            }
            if let Some(d) = obj.get("debug") {
                let _ = d
                    .as_bool()
                    .context("record_options.debug must be a boolean")?;
                has_debug_field = true;
            }
        }

        let mut format_override = None;
        let mut has_encoding = false;
        if let Some(tuning) = args.get("recording_tuning").filter(|v| !v.is_null()) {
            let obj = tuning
                .as_object()
                .context("recording_tuning must be a JSON object")?;
            for key in obj.keys() {
                ensure!(
                    key == "encoding",
                    "Unsupported recording_tuning field {key:?}"
                );
            }
            if let Some(enc) = obj.get("encoding").filter(|v| !v.is_null()) {
                let enc = enc
                    .as_str()
                    .context("recording_tuning.encoding must be a string")?;
                has_encoding = true;
                format_override = match enc {
                    "configured" => None,
                    "mjpeg" => Some(VideoFormat::Mjpeg),
                    "raw" => Some(VideoFormat::Raw),
                    "png" => Some(VideoFormat::Png),
                    other => bail!(
                        "recording_tuning.encoding must be configured, mjpeg, raw, or png (got {other:?})"
                    ),
                };
            }
        }

        // Shorthand `{ "record_options": { "raw": true } }` (without MATREX VR's
        // `debug` stream selector or `recording_tuning`) requests raw Y800 AVI.
        if !has_encoding && !has_debug_field && explicit_raw_flag == Some(true) {
            format_override = Some(VideoFormat::Raw);
        }

        let metadata = match args.get("recording_metadata").filter(|v| !v.is_null()) {
            Some(v) => {
                let meta: RecordingMetadata =
                    serde_json::from_value(v.clone()).context("Invalid recording_metadata")?;
                meta.validate()?;
                Some(meta)
            }
            None => None,
        };

        let opts = Self {
            format_override,
            raw,
            metadata,
        };
        opts.validate()?;
        Ok(opts)
    }
}

/// Source and session identity persisted into `recording.json` and `recording-events.jsonl`.
#[derive(Clone, Default, Debug)]
pub struct RecorderProvenance {
    pub session_id: Option<String>,
    pub source_kind: String,
    pub source: String,
    pub camera_serial: Option<String>,
    pub camera_hardware_id: Option<String>,
    pub camera_port_id: Option<String>,
}
impl RecorderProvenance {
    pub fn from_config(config: &Config) -> Self {
        let mut camera_serial = None;
        let mut camera_hardware_id = None;
        let mut camera_port_id = None;
        let source_kind = match &config.source {
            SourceConfig::Camera { device, serial, .. } => {
                camera_serial = serial
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let trimmed = device.trim();
                if trimmed.starts_with("usb:")
                    || trimmed.starts_with("avfoundation:")
                    || trimmed.starts_with("mediafoundation:")
                {
                    camera_hardware_id = Some(trimmed.to_owned());
                } else if trimmed.starts_with("usb-port:") {
                    camera_port_id = Some(trimmed.to_owned());
                } else if let Some(s) = trimmed.strip_prefix("serial:")
                    && camera_serial.is_none()
                    && !s.trim().is_empty()
                {
                    camera_serial = Some(s.trim().to_owned());
                }
                "camera"
            }
            SourceConfig::Video { .. } => "video",
            SourceConfig::Demo { .. } => "demo",
            SourceConfig::Network { .. } => "network",
        }
        .to_owned();
        Self {
            session_id: None,
            source_kind,
            source: String::new(),
            camera_serial,
            camera_hardware_id,
            camera_port_id,
        }
    }
}

struct EventLog {
    started_instant: Instant,
    seq: u64,
    stopped: bool,
    writer: BufWriter<File>,
}
impl EventLog {
    fn create(path: &Path, started_instant: Instant) -> Result<Self> {
        let file = avi::create_new(path)?;
        Ok(Self {
            started_instant,
            seq: 0,
            stopped: false,
            writer: BufWriter::new(file),
        })
    }

    fn write_event(&mut self, event: &str, extra: Map<String, Value>) -> Result<()> {
        let now_ns = unix_ns();
        let elapsed_ns = self.started_instant.elapsed().as_nanos() as u64;
        let mut obj = Map::with_capacity(extra.len() + 4);
        obj.insert("seq".into(), json!(self.seq));
        obj.insert("unix_ns".into(), json!(now_ns));
        obj.insert("elapsed_ns".into(), json!(elapsed_ns));
        obj.insert("event".into(), json!(event));
        for (k, v) in extra {
            obj.insert(k, v);
        }
        self.seq += 1;
        serde_json::to_writer(&mut self.writer, &Value::Object(obj))?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()?;
        Ok(())
    }

    fn finish_stop(&mut self, receipt: &RecordingState) -> Result<()> {
        if self.stopped {
            return Ok(());
        }
        self.stopped = true;
        let mut extra = Map::new();
        extra.insert("accepted".into(), json!(receipt.accepted));
        extra.insert("written".into(), json!(receipt.written));
        extra.insert("bytes".into(), json!(receipt.bytes));
        extra.insert("control_stop_id".into(), json!(receipt.control_stop_id));
        extra.insert(
            "capture_pause_count".into(),
            json!(receipt.capture_pause_count),
        );
        extra.insert(
            "camera_disconnect_count".into(),
            json!(receipt.camera_disconnect_count),
        );
        extra.insert("error".into(), json!(receipt.error));
        self.write_event("stop", extra)?;
        self.writer.get_ref().sync_all()?;
        Ok(())
    }
}

#[derive(Clone, Default, Debug, Serialize)]
pub struct RecordingState {
    pub active: bool,
    /// True only after AVI/timestamp writers and the completion receipt have closed.
    pub finalized: bool,
    pub take_id: Option<String>,
    pub control_stop_id: Option<String>,
    pub capture_pause_count: u64,
    pub camera_disconnect_count: u64,
    pub accepted: u64,
    pub written: u64,
    /// Bytes written to video segments so far.
    pub bytes: u64,
    pub directory: Option<PathBuf>,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<RecordingMetadata>,
}
pub struct Recorder {
    sender: Option<SyncSender<Arc<GrayFrame>>>,
    thread: Option<JoinHandle<()>>,
    shared: Arc<Mutex<RecordingState>>,
    events: Option<Arc<Mutex<EventLog>>>,
}
/// A filesystem-safe version of an instance label.
pub fn safe_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() { "rig".into() } else { safe }
}
impl Recorder {
    pub fn start(config: &Config, config_path: &Path) -> Result<Self> {
        Self::start_with_options(
            config,
            config_path,
            RecordingStartOptions::default(),
            RecorderProvenance::from_config(config),
        )
    }

    pub fn start_with_options(
        config: &Config,
        config_path: &Path,
        options: RecordingStartOptions,
        provenance: RecorderProvenance,
    ) -> Result<Self> {
        options.validate()?;
        let mut effective_config = config.clone();
        if let Some(fmt) = options.format_override {
            effective_config.recording.format = fmt;
        }
        effective_config.validate()?;
        let started_unix_ns = unix_ns();
        let started_instant = Instant::now();
        let root = effective_config.resolve(config_path, &effective_config.recording.directory);
        let directory = root.join(format!(
            "{}-{}-{}",
            safe_name(&effective_config.instance),
            started_unix_ns,
            std::process::id()
        ));
        fs::create_dir_all(&root).context("Create recording root")?;
        fs::create_dir(&directory).context("Create new video recording directory")?;
        effective_config.save(&directory.join("config.toml"))?;
        let background =
            effective_config.resolve(config_path, &effective_config.tracking.background_path);
        if background.is_file() {
            fs::copy(background, directory.join("background.png"))?;
        }

        let take_id = directory
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());

        let recording_manifest = json!({
            "schema_version": 1,
            "rekkefly_version": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "pid": std::process::id(),
            "instance": effective_config.instance,
            "take_id": take_id,
            "session_id": provenance.session_id,
            "source_kind": provenance.source_kind,
            "camera_serial": provenance.camera_serial,
            "camera_hardware_id": provenance.camera_hardware_id,
            "camera_port_id": provenance.camera_port_id,
            "format": effective_config.recording.format,
            "clock_anchor": {
                "started_unix_ns": started_unix_ns,
                "started_instant_debug": format!("{started_instant:?}"),
                "monotonic_clock": "std::time::Instant",
            },
            "recording_metadata": options.metadata,
        });
        let manifest_tmp = directory.join("recording.json.writing");
        fs::write(
            &manifest_tmp,
            serde_json::to_vec_pretty(&recording_manifest)?,
        )
        .context("Write recording.json")?;
        fs::rename(&manifest_tmp, directory.join("recording.json"))
            .context("Finalize recording.json")?;

        let mut event_log =
            EventLog::create(&directory.join("recording-events.jsonl"), started_instant)?;
        {
            let mut start_extra = Map::new();
            start_extra.insert("take_id".into(), json!(take_id));
            start_extra.insert("format".into(), json!(effective_config.recording.format));
            start_extra.insert("session_id".into(), json!(provenance.session_id));
            if let Some(meta) = &options.metadata {
                start_extra.insert("recording_metadata".into(), serde_json::to_value(meta)?);
            }
            event_log.write_event("start", start_extra)?;

            let mut source_extra = Map::new();
            source_extra.insert("source_kind".into(), json!(provenance.source_kind));
            source_extra.insert("source".into(), json!(provenance.source));
            source_extra.insert("camera_serial".into(), json!(provenance.camera_serial));
            source_extra.insert(
                "camera_hardware_id".into(),
                json!(provenance.camera_hardware_id),
            );
            source_extra.insert("camera_port_id".into(), json!(provenance.camera_port_id));
            event_log.write_event("source", source_extra)?;
        }
        let events = Arc::new(Mutex::new(event_log));

        let (width, height, fps) = effective_config.source.dimensions();
        let writer = VideoWriter::new(
            directory.clone(),
            width,
            height,
            fps,
            effective_config.recording.segment_mb as u64 * 1024 * 1024,
            effective_config.recording.format,
            effective_config.recording.quality,
        )?;
        let (sender, receiver) =
            mpsc::sync_channel::<Arc<GrayFrame>>(effective_config.recording.queue_frames);
        let shared = Arc::new(Mutex::new(RecordingState {
            active: true,
            take_id,
            directory: Some(directory),
            metadata: options.metadata,
            ..Default::default()
        }));
        let progress = shared.clone();
        let writer_events = events.clone();
        let thread = thread::Builder::new()
            .name(format!("video-{}", effective_config.instance))
            .spawn(move || {
                let result = write_frames(writer, receiver, &progress);
                let mut state = progress.lock().unwrap();
                state.active = false;
                if let Err(error) = result {
                    state.error = Some(format!("Video recording: {error:#}"));
                }
                let mut receipt = state.clone();
                receipt.finalized = true;
                if let Err(error) = writer_events.lock().unwrap().finish_stop(&receipt)
                    && state.error.is_none()
                {
                    let msg = format!("Recording event log: {error:#}");
                    state.error = Some(msg.clone());
                    receipt.error = Some(msg);
                }
                let completion = (|| -> Result<()> {
                    let directory = receipt
                        .directory
                        .as_ref()
                        .context("Recording directory missing")?;
                    let body = serde_json::json!({"schemaVersion":1,"takeId":receipt.take_id,"directory":directory,
                        "state":if receipt.error.is_none(){"complete"}else{"failed"},"writersDrained":true,
                        "control_stop_id":receipt.control_stop_id,"capture_pause_count":receipt.capture_pause_count,
                        "camera_disconnect_count":receipt.camera_disconnect_count,
                        "accepted":receipt.accepted,"written":receipt.written,"bytes":receipt.bytes,"error":receipt.error});
                    let temporary = directory.join("completion.json.writing");
                    fs::write(&temporary, serde_json::to_vec_pretty(&body)?)?;
                    fs::rename(temporary, directory.join("completion.json"))?;
                    Ok(())
                })();
                if let Err(error) = completion {
                    state.error = Some(format!("Recording completion receipt: {error:#}"));
                }
                state.finalized = true;
            })?;
        Ok(Self {
            sender: Some(sender),
            thread: Some(thread),
            shared,
            events: Some(events),
        })
    }
    pub fn state(&self) -> RecordingState {
        self.shared.lock().unwrap().clone()
    }
    pub fn accepting(&self) -> bool {
        self.sender.is_some()
    }
    pub fn request_owned_stop(&mut self, request_id: String) {
        if self.accepting() {
            self.shared.lock().unwrap().control_stop_id = Some(request_id);
        }
        self.request_stop();
    }
    pub fn capture_paused(&mut self) {
        if self.accepting() {
            let count = {
                let mut state = self.shared.lock().unwrap();
                state.capture_pause_count += 1;
                state.capture_pause_count
            };
            if let Some(events) = &self.events {
                let mut extra = Map::new();
                extra.insert("capture_pause_count".into(), json!(count));
                let _ = events.lock().unwrap().write_event("pause", extra);
            }
        }
    }
    pub fn capture_resumed(&mut self) {
        if self.accepting() {
            let count = self.shared.lock().unwrap().capture_pause_count;
            if let Some(events) = &self.events {
                let mut extra = Map::new();
                extra.insert("capture_pause_count".into(), json!(count));
                let _ = events.lock().unwrap().write_event("resume", extra);
            }
        }
    }
    pub fn camera_disconnected(&mut self) {
        self.camera_disconnected_with_reason(None);
    }
    pub fn camera_disconnected_with_reason(&mut self, reason: Option<&str>) {
        if self.accepting() {
            let count = {
                let mut state = self.shared.lock().unwrap();
                state.camera_disconnect_count += 1;
                state.camera_disconnect_count
            };
            if let Some(events) = &self.events {
                let mut extra = Map::new();
                extra.insert("camera_disconnect_count".into(), json!(count));
                if let Some(reason) = reason {
                    extra.insert("reason".into(), json!(reason));
                }
                let _ = events
                    .lock()
                    .unwrap()
                    .write_event("camera_disconnected", extra);
            }
        }
    }
    pub fn camera_reconnected(&mut self, provenance: Option<&RecorderProvenance>) {
        if self.accepting() {
            let count = self.shared.lock().unwrap().camera_disconnect_count;
            if let Some(events) = &self.events {
                let mut log = events.lock().unwrap();
                let mut extra = Map::new();
                extra.insert("camera_disconnect_count".into(), json!(count));
                if let Some(p) = provenance {
                    extra.insert("source".into(), json!(p.source));
                }
                let _ = log.write_event("camera_reconnected", extra);
                if let Some(p) = provenance {
                    let mut source_extra = Map::new();
                    source_extra.insert("source_kind".into(), json!(p.source_kind));
                    source_extra.insert("source".into(), json!(p.source));
                    source_extra.insert("camera_serial".into(), json!(p.camera_serial));
                    source_extra.insert("camera_hardware_id".into(), json!(p.camera_hardware_id));
                    source_extra.insert("camera_port_id".into(), json!(p.camera_port_id));
                    let _ = log.write_event("source", source_extra);
                }
            }
        }
    }
    pub fn request_stop(&mut self) {
        self.sender.take();
        self.shared.lock().unwrap().active = false;
    }
    pub fn is_finished(&self) -> bool {
        self.thread
            .as_ref()
            .is_none_or(|thread| thread.is_finished())
    }
    pub fn submit(&mut self, frame: Arc<GrayFrame>) -> Result<()> {
        let mut state = self.shared.lock().unwrap();
        if let Some(error) = &state.error {
            bail!("{error}");
        }
        match self
            .sender
            .as_ref()
            .context("Recording is stopped")?
            .try_send(frame)
        {
            Ok(()) => {
                state.accepted += 1;
                Ok(())
            }
            Err(error) => {
                let message = match error {
                    TrySendError::Full(_) => {
                        "Video queue is full: the disk or encoder cannot keep up. Recording stopped; tracking continues. Use format = \"mjpeg\", lower FPS/resolution or faster storage."
                    }
                    TrySendError::Disconnected(_) => {
                        "Video writer stopped; inspect the recording error."
                    }
                };
                state.error = Some(message.into());
                self.sender.take();
                bail!(message);
            }
        }
    }
    pub fn finish(&mut self) -> Result<()> {
        self.request_stop();
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| anyhow::anyhow!("Video writer panicked"))?;
        }
        if let Some(error) = self.state().error {
            bail!(error);
        }
        Ok(())
    }
}
impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

/// Encoders run in parallel only when frames queue up; an idle or light
/// load encodes on the writer thread. Order on disk always matches arrival.
fn write_frames(
    mut writer: VideoWriter,
    receiver: Receiver<Arc<GrayFrame>>,
    progress: &Mutex<RecordingState>,
) -> Result<()> {
    let threads = if writer.format == VideoFormat::Raw {
        1
    } else {
        thread::available_parallelism()
            .map(|n| (n.get() / 2).clamp(1, 6))
            .unwrap_or(2)
    };
    let mut buffers: Vec<Vec<u8>> = Vec::new();
    let mut batch: Vec<Arc<GrayFrame>> = Vec::new();
    while let Ok(first) = receiver.recv() {
        batch.clear();
        batch.push(first);
        while batch.len() < threads * 2
            && let Ok(next) = receiver.try_recv()
        {
            batch.push(next);
        }
        if writer.format == VideoFormat::Raw {
            for frame in &batch {
                writer.write(frame, &frame.pixels)?;
            }
        } else {
            buffers.resize_with(batch.len(), Vec::new);
            let (format, quality) = (writer.format, writer.quality);
            let encode = |frame: &GrayFrame, out: &mut Vec<u8>| {
                // Live recording favours encoding speed over the last few percent.
                avi::encode(
                    format,
                    quality,
                    false,
                    frame.width,
                    frame.height,
                    &frame.pixels,
                    out,
                )
            };
            if batch.len() == 1 || threads == 1 {
                for (frame, out) in batch.iter().zip(&mut buffers) {
                    encode(frame, out)?;
                }
            } else {
                let per = batch.len().div_ceil(threads);
                thread::scope(|scope| -> Result<()> {
                    let workers: Vec<_> = batch
                        .chunks(per)
                        .zip(buffers.chunks_mut(per))
                        .map(|(frames, outs)| {
                            scope.spawn(move || -> Result<()> {
                                for (frame, out) in frames.iter().zip(outs) {
                                    encode(frame, out)?;
                                }
                                Ok(())
                            })
                        })
                        .collect();
                    for worker in workers {
                        worker
                            .join()
                            .map_err(|_| anyhow::anyhow!("Video encoder panicked"))??;
                    }
                    Ok(())
                })?;
            }
            for (frame, data) in batch.iter().zip(&buffers) {
                writer.write(frame, data)?;
            }
        }
        let mut state = progress.lock().unwrap();
        state.written += batch.len() as u64;
        state.bytes = writer.bytes();
    }
    writer.finish()
}

#[derive(Serialize)]
struct FrameStamp {
    segment: u32,
    frame_in_segment: u32,
    sequence: u64,
    timestamp_ns: u64,
}
struct VideoWriter {
    directory: PathBuf,
    width: u32,
    height: u32,
    fps: u32,
    limit: u64,
    segment: u32,
    format: VideoFormat,
    quality: u8,
    completed_bytes: u64,
    avi: AviWriter,
    timestamps: BufWriter<File>,
}
impl VideoWriter {
    fn new(
        directory: PathBuf,
        width: u32,
        height: u32,
        fps: u32,
        limit: u64,
        format: VideoFormat,
        quality: u8,
    ) -> Result<Self> {
        let avi = AviWriter::create(
            &directory.join("video-0000.avi"),
            width,
            height,
            fps,
            1,
            format,
        )?;
        let timestamps = BufWriter::new(avi::create_new(&directory.join("frames.jsonl"))?);
        Ok(Self {
            directory,
            width,
            height,
            fps,
            limit,
            segment: 0,
            format,
            quality,
            completed_bytes: 0,
            avi,
            timestamps,
        })
    }
    fn bytes(&self) -> u64 {
        self.completed_bytes + self.avi.size_after(0)
    }
    fn write(&mut self, frame: &GrayFrame, data: &[u8]) -> Result<()> {
        anyhow::ensure!(
            frame.width == self.width && frame.height == self.height,
            "Video frame size changed"
        );
        if self.avi.frames() > 0 && self.avi.size_after(data.len()) > self.limit {
            self.completed_bytes += self.avi.size_after(0);
            self.avi.finish()?;
            self.segment += 1;
            self.avi = AviWriter::create(
                &self
                    .directory
                    .join(format!("video-{:04}.avi", self.segment)),
                self.width,
                self.height,
                self.fps,
                1,
                self.format,
            )?;
        }
        let stamp = FrameStamp {
            segment: self.segment,
            frame_in_segment: self.avi.frames(),
            sequence: frame.sequence,
            timestamp_ns: frame.timestamp_ns,
        };
        self.avi.write(data)?;
        serde_json::to_writer(&mut self.timestamps, &stamp)?;
        self.timestamps.write_all(b"\n")?;
        Ok(())
    }
    fn finish(&mut self) -> Result<()> {
        self.avi.finish()?;
        self.timestamps.flush()?;
        Ok(())
    }
}
impl Drop for VideoWriter {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::avi::AviReader;
    fn record(format: VideoFormat, segment_mb: u32, frames: u64) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let mut config = Config::demo();
        config.recording.directory = "video".into();
        config.recording.segment_mb = segment_mb;
        config.recording.queue_frames = 128;
        config.recording.format = format;
        let mut recorder = Recorder::start(&config, &dir.join("rig.toml")).unwrap();
        for sequence in 0..frames {
            let pixels = (0..640 * 480)
                .map(|i| ((i % 640) / 3 + sequence as usize) as u8)
                .collect();
            recorder
                .submit(Arc::new(
                    GrayFrame::new(640, 480, pixels, 42 + sequence, sequence).unwrap(),
                ))
                .unwrap();
        }
        recorder.finish().unwrap();
        let state = recorder.state();
        assert_eq!(state.accepted, frames);
        assert_eq!(state.written, frames);
        assert!(!state.active);
        assert!(state.error.is_none());
        assert!(state.bytes > 0);
        let directory = state.directory.unwrap();
        let stamps = fs::read_to_string(directory.join("frames.jsonl")).unwrap();
        assert_eq!(stamps.lines().count() as u64, frames);
        for (sequence, row) in stamps.lines().enumerate() {
            let value: serde_json::Value = serde_json::from_str(row).unwrap();
            assert_eq!(value["sequence"], sequence as u64);
        }
        (temp, directory)
    }
    #[test]
    fn raw_recorder_drains_every_accepted_frame_and_splits_segments() {
        let (_temp, directory) = record(VideoFormat::Raw, 16, 60);
        assert!(directory.join("video-0000.avi").is_file());
        assert!(directory.join("video-0001.avi").is_file());
        let mut reader = AviReader::open(&directory.join("video-0000.avi")).unwrap();
        let (mut c, mut p) = (Vec::new(), Vec::new());
        assert!(reader.next_frame(&mut c, &mut p).unwrap());
        assert_eq!(p[3], 1);
    }
    #[test]
    fn mjpeg_recording_is_much_smaller_ordered_and_replayable() {
        let (_temp, directory) = record(VideoFormat::Mjpeg, 1024, 40);
        let file = directory.join("video-0000.avi");
        let size = fs::metadata(&file).unwrap().len();
        assert!(size < 40 * 640 * 480 / 8, "MJPEG {size} bytes");
        let mut reader = AviReader::open(&file).unwrap();
        assert_eq!(reader.info().frames, 40);
        let (mut c, mut p) = (Vec::new(), Vec::new());
        for sequence in 0..40usize {
            assert!(reader.next_frame(&mut c, &mut p).unwrap());
            // Ordered: the per-frame offset encodes the sequence number.
            let expected = (300 / 3 + sequence) as i32;
            assert!((p[300] as i32 - expected).abs() <= 3, "frame {sequence}");
        }
    }
    #[test]
    fn full_recording_queue_is_an_explicit_failure_without_unbounded_memory() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        let mut recorder = Recorder {
            sender: Some(sender),
            thread: None,
            shared: Arc::new(Mutex::new(RecordingState {
                active: true,
                ..Default::default()
            })),
            events: None,
        };
        let frame = Arc::new(GrayFrame::new(32, 32, vec![0; 1024], 1, 1).unwrap());
        recorder.submit(frame.clone()).unwrap();
        assert!(
            recorder
                .submit(frame)
                .unwrap_err()
                .to_string()
                .contains("queue is full")
        );
        assert_eq!(recorder.state().accepted, 1);
        assert!(recorder.state().error.is_some());
    }

    #[test]
    fn recording_sidecars_and_metadata_options_validate_and_persist() {
        let opts = RecordingStartOptions::from_control_args(&json!({
            "record_options": { "raw": true, "debug": false },
            "recording_tuning": { "encoding": "png" },
            "recording_metadata": {
                "experiment_id": "exp-01",
                "trial_id": "trial-07",
                "trigger_id": "trig-99",
                "trigger_unix_ns": "1700000000123456789",
                "tags": { "genotype": "WT", "arena": "stripes" }
            }
        }))
        .unwrap();
        assert_eq!(opts.format_override, Some(VideoFormat::Png));
        let meta = opts.metadata.as_ref().unwrap();
        assert_eq!(meta.trigger_unix_ns, Some(1_700_000_000_123_456_789));
        assert_eq!(meta.tags.get("genotype").map(String::as_str), Some("WT"));

        let int_opts = RecordingStartOptions::from_control_args(&json!({
            "recording_tuning": { "encoding": "configured" },
            "recording_metadata": { "trigger_unix_ns": 42 }
        }))
        .unwrap();
        assert_eq!(int_opts.format_override, None);
        assert_eq!(int_opts.metadata.unwrap().trigger_unix_ns, Some(42));

        let mut too_many = BTreeMap::new();
        for i in 0..=MAX_RECORDING_TAGS {
            too_many.insert(format!("k{i}"), "v".into());
        }
        assert!(
            RecordingMetadata {
                tags: too_many,
                ..Default::default()
            }
            .validate()
            .is_err()
        );

        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::demo();
        config.recording.directory = "video".into();
        let prov = RecorderProvenance {
            session_id: Some("0123456789abcdef0123456789abcdef".into()),
            source_kind: "camera".into(),
            source: "Test camera".into(),
            camera_serial: Some("SN123".into()),
            camera_hardware_id: Some("usb:0c45:6366:SN123:video:0".into()),
            camera_port_id: Some("usb-port:1-2".into()),
        };
        let mut recorder =
            Recorder::start_with_options(&config, &temp.path().join("rig.toml"), opts, prov)
                .unwrap();
        recorder.capture_paused();
        recorder.capture_resumed();
        recorder.camera_disconnected_with_reason(Some("unplugged"));
        recorder.camera_reconnected(None);
        recorder.finish().unwrap();
        let directory = recorder.state().directory.unwrap();
        let manifest: Value =
            serde_json::from_slice(&fs::read(directory.join("recording.json")).unwrap()).unwrap();
        assert_eq!(manifest["schema_version"], 1);
        assert_eq!(manifest["format"], "png");
        assert_eq!(manifest["camera_serial"], "SN123");
        assert_eq!(manifest["recording_metadata"]["trial_id"], "trial-07");
        assert!(manifest["clock_anchor"]["started_unix_ns"].is_u64());

        let events: Vec<Value> = fs::read_to_string(directory.join("recording-events.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let names: Vec<&str> = events
            .iter()
            .map(|e| e["event"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "start",
                "source",
                "pause",
                "resume",
                "camera_disconnected",
                "camera_reconnected",
                "stop"
            ]
        );
        for (idx, event) in events.iter().enumerate() {
            assert_eq!(event["seq"], idx as u64);
        }
    }
}
