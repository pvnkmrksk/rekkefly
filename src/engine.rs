use crate::{
    config::{Config, SourceConfig},
    frame::{GrayFrame, unix_ns},
    output::Publisher,
    overlay,
    recording::{Recorder, RecorderProvenance, RecordingStartOptions, RecordingState},
    source::{self, AviSource, ChildControl, DemoSource, FramePoll, Opened},
    tracker::{Measurement, Tracker},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

fn generate_session_id() -> String {
    let mut bytes = [0u8; 16];
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let _ = f.read_exact(&mut bytes);
        }
    }
    let seq = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = unix_ns();
    let pid = std::process::id() as u64;
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(now);
    h1.write_u64(pid);
    h1.write_u64(seq);
    let a = h1.finish().to_le_bytes();

    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    h2.write_u64(now.rotate_left(19) ^ pid);
    let b = h2.finish().to_le_bytes();

    for (dst, src) in bytes[..8].iter_mut().zip(a) {
        *dst ^= src;
    }
    for (dst, src) in bytes[8..].iter_mut().zip(b) {
        *dst ^= src;
    }
    let mut out = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn source_kind_for(source: &SourceConfig) -> &'static str {
    match source {
        SourceConfig::Camera { .. } => "camera",
        SourceConfig::Video { .. } => "video",
        SourceConfig::Demo { .. } => "demo",
        SourceConfig::Network { .. } => "network",
    }
}

fn parse_usb_serial(hw_id: &str) -> Option<String> {
    let rest = hw_id.strip_prefix("usb:")?;
    // Format: usb:<vid>:<pid>:<serial>:video:<idx> or usb:<vid>:<pid>:<serial>
    let mut parts = rest.splitn(3, ':');
    let _vid = parts.next()?;
    let _pid = parts.next()?;
    let tail = parts.next()?;
    let serial = match tail.rsplit_once(":video:") {
        Some((s, _)) => s,
        None => tail,
    };
    (!serial.is_empty()).then(|| serial.to_owned())
}

fn extract_camera_identity(
    config: &Config,
    description: &str,
    is_camera: bool,
) -> (Option<String>, Option<String>, Option<String>) {
    if !is_camera {
        return (None, None, None);
    }
    let mut serial = match &config.source {
        SourceConfig::Camera {
            serial: Some(s), ..
        } if !s.trim().is_empty() => Some(s.trim().to_owned()),
        _ => None,
    };
    let mut hardware_id = None;
    let mut port_id = None;

    let mut inspect_token = |token: &str| {
        let token = token.trim();
        if token.starts_with("usb:") {
            if hardware_id.is_none() {
                hardware_id = Some(token.to_owned());
            }
            if serial.is_none() {
                serial = parse_usb_serial(token);
            }
        } else if token.starts_with("avfoundation:") || token.starts_with("mediafoundation:") {
            if hardware_id.is_none() {
                hardware_id = Some(token.to_owned());
            }
        } else if token.starts_with("usb-port:") {
            if port_id.is_none() {
                port_id = Some(token.to_owned());
            }
        } else if let Some(s) = token.strip_prefix("serial:") {
            let s = s.trim();
            if !s.is_empty() && serial.is_none() {
                serial = Some(s.to_owned());
            }
        }
    };

    if let SourceConfig::Camera { device, .. } = &config.source {
        inspect_token(device);
    }
    let header = description.split(" · ").next().unwrap_or(description);
    let mut rest = header;
    while let Some(open) = rest.find('(') {
        let after = &rest[open + 1..];
        let Some(close) = after.find(')') else {
            break;
        };
        inspect_token(&after[..close]);
        rest = &after[close + 1..];
    }

    // Enrich from OS camera enumeration only when `camera::open` formatted a real
    // camera description (`"{name} ({id}) · {w}×{h} ..."`), avoiding OS camera
    // permission prompts in synthetic unit tests.
    if description.contains(" · ")
        && (serial.is_none() || hardware_id.is_none() || port_id.is_none())
        && let Ok(cameras) = crate::camera::list()
    {
        let matched = cameras.into_iter().find(|entry| {
            (hardware_id.is_some() && entry.hardware_id == hardware_id)
                || (port_id.is_some() && entry.port_id == port_id)
                || (serial.is_some() && !entry.hardware_id_ambiguous && entry.serial == serial)
                || (!entry.id.is_empty() && header.contains(&format!("({})", entry.id)))
        });
        if let Some(entry) = matched {
            if hardware_id.is_none() {
                hardware_id = entry.hardware_id.clone();
            }
            if port_id.is_none() {
                port_id = entry.port_id.clone();
            }
            if serial.is_none() {
                serial = entry.serial.clone();
            }
            if serial.is_none()
                && let Some(hw) = &hardware_id
            {
                serial = parse_usb_serial(hw);
            }
        }
    }

    (serial, hardware_id, port_id)
}

fn open_publisher_with_options(
    config: &Config,
    path: &Path,
    degrade_output: bool,
) -> Result<(Publisher, Option<String>)> {
    let mut resolved = config.output.clone();
    if !resolved.jsonl_path.is_empty() {
        resolved.jsonl_path = config
            .resolve(path, &resolved.jsonl_path)
            .to_string_lossy()
            .into_owned();
    }
    match Publisher::open(&resolved) {
        Ok(p) => Ok((p, None)),
        Err(error) if degrade_output => {
            // Keep every output that still works; turn off only the failing one(s).
            type Disable = fn(&mut Config);
            let attempts: [(&str, Disable); 4] = [
                ("ZMQ", |c| c.output.zmq_enabled = false),
                ("UDP", |c| c.output.enabled = false),
                ("ZMQ and UDP", |c| {
                    c.output.zmq_enabled = false;
                    c.output.enabled = false;
                }),
                ("all outputs", |c| {
                    c.output.zmq_enabled = false;
                    c.output.enabled = false;
                    c.output.jsonl_path.clear();
                }),
            ];
            for (name, disable) in attempts {
                let mut quiet = config.clone();
                disable(&mut quiet);
                if quiet != *config {
                    let mut quiet_out = quiet.output.clone();
                    if !quiet_out.jsonl_path.is_empty() {
                        quiet_out.jsonl_path = quiet
                            .resolve(path, &quiet_out.jsonl_path)
                            .to_string_lossy()
                            .into_owned();
                    }
                    if let Ok(p) = Publisher::open(&quiet_out) {
                        return Ok((p, Some(format!("{name} off: {error:#}"))));
                    }
                }
            }
            Err(error)
        }
        Err(error) => Err(error),
    }
}

#[derive(Clone)]
pub struct Snapshot {
    pub frame: Arc<GrayFrame>,
    pub foreground: Option<Arc<GrayFrame>>,
    pub measurement: Measurement,
}
#[derive(Clone, Default)]
pub struct State {
    pub latest: Option<Arc<Snapshot>>,
    pub message: String,
    pub error: Option<String>,
    pub finished: bool,
    pub background_loaded: bool,
    pub frames: u64,
    pub frames_skipped: u64,
    pub udp_dropped: u64,
    pub zmq_dropped: u64,
    pub zmq_subscribers: usize,
    pub recording: RecordingState,
    pub recording_finalizations: Vec<RecordingState>,
    pub paused: bool,
    pub command_error: Option<String>,
    pub camera_reconnect_error: Option<String>,
    /// What is being acquired, for example the camera name and mode.
    pub source: String,
    /// `"camera"`, `"video"`, `"demo"`, or `"network"`.
    pub source_kind: &'static str,
    /// True when the configured camera fell back to the preview sample.
    pub source_fallback: bool,
    /// Unique 32-hex identifier for this Engine launch.
    pub session_id: String,
    pub camera_serial: Option<String>,
    pub camera_hardware_id: Option<String>,
    pub camera_port_id: Option<String>,
    /// Why the configured camera was replaced by the sample video.
    pub fallback: Option<String>,
    /// The configuration tracking the sample: the run's own, with the
    /// sample's markers and sectors (the Bogong moth example's, for the
    /// bundled clip). The GUI shows these and never saves them.
    pub example: Option<Config>,
    /// Outputs are off because they could not start (GUI only).
    pub output_error: Option<String>,
}
/// How an engine reacts to an unavailable camera or output port.
#[derive(Clone, Debug, Default)]
pub struct StartOptions {
    /// Stop after this many processed frames.
    pub limit: Option<u64>,
    /// If the camera cannot open, play the bundled sample video instead
    /// (or the simulated fly). Interactive use only; never for experiments.
    pub fallback: bool,
    /// If an output port is busy, keep tracking with outputs off and report
    /// it, instead of failing. Interactive use only.
    pub degrade_output: bool,
    /// A video chosen for this run brings its own markers and sectors (a
    /// `.toml` beside it, or the Bogong moth example's) instead of using the
    /// config's, which describe a different insect.
    pub video_markers: bool,
}
enum Command {
    Update(Box<Config>),
    Subscribe(mpsc::SyncSender<Measurement>),
    SaveBackground,
    LoadBackground,
    DemoBackground,
    Record(bool, RecordingStartOptions),
    RecordTo(PathBuf, RecordingStartOptions, mpsc::SyncSender<Result<()>>),
    StopRecordIf(PathBuf, String, mpsc::SyncSender<Result<()>>),
    Pause(bool),
    Step(u64, mpsc::SyncSender<Result<()>>),
    RetryCamera(mpsc::SyncSender<Result<()>>),
}
pub struct Engine {
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    sender: mpsc::Sender<Command>,
    child: ChildControl,
    thread: Option<JoinHandle<()>>,
    initial: Config,
    live_config: Arc<Mutex<Config>>,
    session_id: String,
}
impl Engine {
    pub fn start(config: Config, path: PathBuf, limit: Option<u64>) -> Result<Self> {
        Self::start_with(
            config,
            path,
            StartOptions {
                limit,
                ..Default::default()
            },
        )
    }
    pub fn start_with(config: Config, path: PathBuf, options: StartOptions) -> Result<Self> {
        Self::start_with_retry_opener(config, path, options, source::open)
    }
    #[cfg(test)]
    fn start_with_opener(
        config: Config,
        path: PathBuf,
        options: StartOptions,
        open_source: impl FnOnce(&Config, &Path, ChildControl) -> Result<Opened> + Send + 'static,
    ) -> Result<Self> {
        Self::start_impl(config, path, options, open_source, source::open)
    }
    #[doc(hidden)]
    pub fn start_with_retry_opener(
        config: Config,
        path: PathBuf,
        options: StartOptions,
        mut open_source: impl FnMut(&Config, &Path, ChildControl) -> Result<Opened> + Send + 'static,
    ) -> Result<Self> {
        let shared_opener = Arc::new(Mutex::new(move |c: &Config, p: &Path, ch: ChildControl| {
            open_source(c, p, ch)
        }));
        let first = shared_opener.clone();
        let retry = shared_opener;
        Self::start_impl(
            config,
            path,
            options,
            move |c, p, ch| (first.lock().unwrap())(c, p, ch),
            move |c, p, ch| (retry.lock().unwrap())(c, p, ch),
        )
    }
    fn start_impl(
        config: Config,
        path: PathBuf,
        options: StartOptions,
        open_source: impl FnOnce(&Config, &Path, ChildControl) -> Result<Opened> + Send + 'static,
        retry_source: impl FnMut(&Config, &Path, ChildControl) -> Result<Opened> + Send + 'static,
    ) -> Result<Self> {
        config.validate()?;
        let mut config = config;
        let mut example = None;
        if options.video_markers
            && let SourceConfig::Video { path: video, .. } = &config.source
            && let Some(own) = source::sample_config(&config.resolve(&path, video))
                .and_then(|e| config.with_geometry_of(&e))
        {
            config = own.clone();
            example = Some(own);
        }
        let limit = options.limit;
        let degrade_output = options.degrade_output;
        let (publisher, output_error) =
            open_publisher_with_options(&config, &path, degrade_output)?;
        let bg_path = config.resolve(&path, &config.tracking.background_path);
        let background = if bg_path.is_file() {
            Some(GrayFrame::load(&bg_path)?)
        } else {
            None
        };
        ensure!(
            !config.tracking.subtract_background || background.is_some(),
            "No saved background at {}. Capture one in the GUI before enabling subtraction.",
            bg_path.display()
        );
        if let Some(bg) = &background {
            let (w, h, _) = config.source.dimensions();
            ensure!(
                bg.width == w && bg.height == h,
                "Saved background dimensions do not match configured camera"
            );
        }
        let session_id = generate_session_id();
        let state = Arc::new(Mutex::new(State {
            message: "Opening image source…".into(),
            background_loaded: background.is_some(),
            output_error,
            example,
            source_kind: source_kind_for(&config.source),
            session_id: session_id.clone(),
            ..Default::default()
        }));
        let fallback = options.fallback;
        let stop = Arc::new(AtomicBool::new(false));
        let child: ChildControl = Arc::new(Mutex::new(None));
        let (sender, receiver) = mpsc::channel();
        let shared = state.clone();
        let flag = stop.clone();
        let process = child.clone();
        let initial = config.clone();
        let live_config = Arc::new(Mutex::new(config.clone()));
        let worker_live_config = live_config.clone();
        let worker_session_id = session_id.clone();
        let thread = thread::Builder::new()
            .name(format!("capture-{}", config.instance))
            .spawn(move || {
                let result = run(
                    config,
                    path,
                    publisher,
                    background,
                    receiver,
                    shared.clone(),
                    worker_live_config,
                    worker_session_id,
                    flag,
                    process,
                    limit,
                    fallback,
                    degrade_output,
                    open_source,
                    retry_source,
                );
                let mut shared = shared.lock().unwrap();
                shared.finished = true;
                if let Err(e) = result {
                    shared.error = Some(format!("{e:#}"));
                    shared.message = "Acquisition stopped".into();
                } else if shared.message != "End of video" {
                    shared.message = "Acquisition stopped".into();
                }
            })?;
        Ok(Self {
            state,
            stop,
            sender,
            child,
            thread: Some(thread),
            initial,
            live_config,
            session_id,
        })
    }
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
    pub fn config(&self) -> Config {
        self.live_config.lock().unwrap().clone()
    }
    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }
    pub fn update(&self, config: &Config) -> Result<()> {
        config.validate()?;
        ensure!(
            config.source == self.initial.source
                && config.output == self.initial.output
                && config.instance == self.initial.instance,
            "Restart acquisition to apply source, instance, or output changes"
        );
        ensure!(
            config.tracking.background_path == self.initial.tracking.background_path,
            "Restart acquisition to apply the background path"
        );
        if config.tracking.subtract_background && !self.state.lock().unwrap().background_loaded {
            anyhow::bail!("Capture or load a background before enabling subtraction");
        }
        self.sender
            .send(Command::Update(Box::new(config.clone())))
            .context("Acquisition has stopped")?;
        *self.live_config.lock().unwrap() = config.clone();
        Ok(())
    }
    /// Every measurement from now on, in order, for automation that needs
    /// all frames rather than the preview. Tracking never waits for the
    /// receiver: if `capacity` measurements queue up, newer ones are
    /// dropped (visible as gaps in `sequence`).
    pub fn subscribe(&self, capacity: usize) -> Result<mpsc::Receiver<Measurement>> {
        let (sender, receiver) = mpsc::sync_channel(capacity.max(1));
        self.sender
            .send(Command::Subscribe(sender))
            .context("Acquisition has stopped")?;
        Ok(receiver)
    }
    pub fn save_background(&self) -> Result<()> {
        self.sender
            .send(Command::SaveBackground)
            .context("Acquisition has stopped")
    }
    pub fn record(&self, enabled: bool) -> Result<()> {
        self.record_with_options(enabled, RecordingStartOptions::default())
    }
    pub fn record_with_options(&self, enabled: bool, options: RecordingStartOptions) -> Result<()> {
        if enabled {
            options.validate()?;
        }
        self.sender
            .send(Command::Record(enabled, options))
            .context("Acquisition has stopped")
    }
    pub fn record_to(&self, directory: PathBuf) -> Result<()> {
        self.record_to_with_options(
            directory,
            RecordingStartOptions {
                format_override: Some(crate::config::VideoFormat::Mjpeg),
                ..Default::default()
            },
        )
    }
    pub fn record_to_with_options(
        &self,
        directory: PathBuf,
        options: RecordingStartOptions,
    ) -> Result<()> {
        ensure!(directory.is_absolute(), "Recording root must be absolute");
        options.validate()?;
        self.recording_command(|reply| Command::RecordTo(directory, options, reply))
    }
    pub fn stop_recording_if(&self, directory: PathBuf, request_id: String) -> Result<()> {
        ensure!(
            directory.is_absolute(),
            "Expected recording root must be absolute"
        );
        ensure!(
            request_id.len() == 32 && request_id.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "Stop request identity must be 32 hexadecimal characters"
        );
        self.recording_command(|reply| Command::StopRecordIf(directory, request_id, reply))
    }
    fn recording_command(
        &self,
        command: impl FnOnce(mpsc::SyncSender<Result<()>>) -> Command,
    ) -> Result<()> {
        self.sync_command(Duration::from_millis(250), command)
    }
    fn sync_command(
        &self,
        timeout: Duration,
        command: impl FnOnce(mpsc::SyncSender<Result<()>>) -> Command,
    ) -> Result<()> {
        let (reply, result) = mpsc::sync_channel(1);
        self.sender
            .send(command(reply))
            .context("Acquisition has stopped")?;
        match result.recv_timeout(timeout) {
            Ok(result) => result,
            // A busy worker may still apply this request. Preserve queued
            // semantics so MATREX VR keeps watching and can stop the take.
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(()),
            Err(mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("Acquisition has stopped"),
        }
    }
    pub fn pause(&self, paused: bool) -> Result<()> {
        self.sender
            .send(Command::Pause(paused))
            .context("Acquisition has stopped")
    }
    /// Advances exactly one frame while acquisition is paused.
    pub fn step(&self) -> Result<()> {
        self.step_frames(1)
    }
    pub fn step_frames(&self, count: u64) -> Result<()> {
        ensure!(
            (1..=10_000).contains(&count),
            "step frames must be 1..=10000"
        );
        self.sync_command(Duration::from_millis(500), |reply| {
            Command::Step(count, reply)
        })
    }
    /// Retries opening the configured camera (e.g. to exit sample fallback or
    /// recover from a disconnected device) and re-enables outputs on success.
    pub fn retry_camera(&self) -> Result<()> {
        self.sync_command(Duration::from_secs(2), Command::RetryCamera)
    }
    pub fn load_background(&self) -> Result<()> {
        self.sender
            .send(Command::LoadBackground)
            .context("Acquisition has stopped")
    }
    pub fn demo_background(&self) -> Result<()> {
        self.sender
            .send(Command::DemoBackground)
            .context("Acquisition has stopped")
    }
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(child) = self.child.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
    }
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
    pub fn wait(mut self) {
        self.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    mut config: Config,
    path: PathBuf,
    mut publisher: Publisher,
    mut background: Option<GrayFrame>,
    commands: mpsc::Receiver<Command>,
    state: Arc<Mutex<State>>,
    live_config: Arc<Mutex<Config>>,
    session_id: String,
    stop: Arc<AtomicBool>,
    child: ChildControl,
    limit: Option<u64>,
    fallback: bool,
    degrade_output: bool,
    open_source: impl FnOnce(&Config, &Path, ChildControl) -> Result<Opened>,
    mut retry_source: impl FnMut(&Config, &Path, ChildControl) -> Result<Opened>,
) -> Result<()> {
    let mut camera_config = config.clone();
    let (w, h, _) = config.source.dimensions();
    let mut actual_source_kind = source_kind_for(&config.source);
    let opened = match open_source(&config, &path, child.clone()) {
        Ok(opened) => opened,
        Err(error) if fallback && matches!(config.source, SourceConfig::Camera { .. }) => {
            let reason = format!("{error:#}");
            eprintln!(
                "{}: camera unavailable, showing a sample: {reason}",
                config.instance
            );
            // CRITICAL SAFETY: never publish sample fallback wingbeats over ZMQ, UDP, or JSONL.
            publisher.disable();
            let mut example = None;
            let opened = match source::sample_video().and_then(|video| {
                let s = AviSource::open(&video, w, h, true, true).ok()?;
                example = source::sample_config(&video).and_then(|e| config.with_geometry_of(&e));
                let name = video.file_name().unwrap_or_default().to_string_lossy();
                Some(Opened {
                    source: Box::new(s),
                    description: if name == source::EXAMPLE {
                        "Sample video: Bogong moth example".into()
                    } else {
                        format!("Sample video {name}")
                    },
                })
            }) {
                Some(sample_opened) => {
                    actual_source_kind = "video";
                    sample_opened
                }
                None => {
                    actual_source_kind = "demo";
                    Opened {
                        source: Box::new(DemoSource::new(w, h, 60, 0.8)),
                        description: "Simulated fly".into(),
                    }
                }
            };
            if let Some(example) = &example {
                config = example.clone();
            }
            let mut s = state.lock().unwrap();
            s.fallback = Some(reason);
            s.source_fallback = true;
            s.source_kind = actual_source_kind;
            s.example = example;
            s.zmq_subscribers = 0;
            opened
        }
        Err(error) => return Err(error),
    };
    let mut source = opened.source;
    let mut source_description = opened.description;
    let mut sample = state.lock().unwrap().fallback.is_some();
    if sample && !publisher.is_disabled() {
        publisher.disable();
    }
    let mut camera = !sample && matches!(config.source, SourceConfig::Camera { .. });
    let (mut cam_serial, mut cam_hw_id, mut cam_port_id) =
        extract_camera_identity(&config, &source_description, camera);
    if !sample {
        publisher.set_provenance(actual_source_kind, false, Some(&session_id));
    }
    {
        let mut s = state.lock().unwrap();
        s.source = source_description.clone();
        s.source_kind = actual_source_kind;
        s.source_fallback = sample;
        s.camera_serial = cam_serial.clone();
        s.camera_hardware_id = cam_hw_id.clone();
        s.camera_port_id = cam_port_id.clone();
        s.zmq_subscribers = publisher.zmq_subscribers();
    }

    let make_provenance = |session_id: &str,
                           kind: &'static str,
                           desc: &str,
                           serial: &Option<String>,
                           hw: &Option<String>,
                           port: &Option<String>| {
        RecorderProvenance {
            session_id: Some(session_id.to_owned()),
            source_kind: kind.to_owned(),
            source: desc.to_owned(),
            camera_serial: serial.clone(),
            camera_hardware_id: hw.clone(),
            camera_port_id: port.clone(),
        }
    };

    let mut tracker = Tracker::new(&config, w, h);
    let mut recorder = if config.recording.enabled && !sample {
        Some(Recorder::start_with_options(
            &config,
            &path,
            RecordingStartOptions::default(),
            make_provenance(
                &session_id,
                actual_source_kind,
                &source_description,
                &cam_serial,
                &cam_hw_id,
                &cam_port_id,
            ),
        )?)
    } else {
        None
    };
    let mut draining: Vec<Recorder> = Vec::new();
    let mut prior_recording_error: Option<String> = None;
    let start = Instant::now();
    let mut last = Instant::now();
    let mut fps = 0.0;
    let mut preview_at = Instant::now() - Duration::from_secs(1);
    let mut frames = 0;
    let mut frames_skipped = 0u64;
    let mut last_camera_seq: Option<u64> = None;
    let mut dropped = 0;
    let mut capture_bg = false;
    let mut paused = false;
    let mut pending_steps = 0u64;
    let mut reconnecting = false;
    let mut owned_recording_root = None;
    let mut subscribers: Vec<mpsc::SyncSender<Measurement>> = Vec::new();
    let mut reusable_measurement = Measurement::default();
    {
        let mut s = state.lock().unwrap();
        s.message = if s.fallback.is_some() {
            "No camera: showing a sample".into()
        } else {
            "Live".into()
        };
    }
    let processing_result: Result<()> = (|| {
        while !stop.load(Ordering::Relaxed) {
            for command in commands.try_iter() {
                let command = match command {
                    Command::Subscribe(sender) => {
                        subscribers.push(sender);
                        continue;
                    }
                    other => other,
                };
                let reply = match &command {
                    Command::RecordTo(_, _, reply)
                    | Command::StopRecordIf(_, _, reply)
                    | Command::Step(_, reply)
                    | Command::RetryCamera(reply) => Some(reply.clone()),
                    _ => None,
                };
                let result: Result<()> = match command {
                    Command::Subscribe(_) => unreachable!("handled above"),
                    Command::Update(next) => {
                        if next.tracking.subtract_background && background.is_none() {
                            Err(anyhow::anyhow!(
                                "Capture or load a background before enabling subtraction"
                            ))
                        } else {
                            camera_config = (*next).clone();
                            if !sample {
                                config = *next;
                                tracker.update(&config);
                            }
                            *live_config.lock().unwrap() = camera_config.clone();
                            Ok(())
                        }
                    }
                    Command::SaveBackground if sample => Err(anyhow::anyhow!(
                        "Background capture is off while the sample plays; connect the camera and Restart"
                    )),
                    Command::SaveBackground => {
                        capture_bg = true;
                        Ok(())
                    }
                    Command::RecordTo(_, _, _) | Command::Record(true, _) if sample => {
                        Err(anyhow::anyhow!(
                            "Recording is off while the sample plays; connect the camera and Restart"
                        ))
                    }
                    Command::Pause(value) => {
                        if value && !paused {
                            if let Some(r) = &mut recorder {
                                r.capture_paused();
                            }
                        } else if !value && paused {
                            pending_steps = 0;
                            if let Some(r) = &mut recorder {
                                r.capture_resumed();
                            }
                        }
                        paused = value;
                        let mut s = state.lock().unwrap();
                        s.paused = value;
                        s.frames = frames;
                        s.frames_skipped = frames_skipped;
                        Ok(())
                    }
                    Command::Step(count, _) => (|| {
                        ensure!(paused, "Pause acquisition before stepping a single frame");
                        pending_steps = pending_steps.saturating_add(count);
                        Ok(())
                    })(),
                    Command::RetryCamera(_) => (|| {
                        ensure!(
                            matches!(camera_config.source, SourceConfig::Camera { .. }),
                            "retry_camera is only supported for camera sources"
                        );
                        match retry_source(&camera_config, &path, child.clone()) {
                            Ok(reopened) => {
                                let was_sample = sample;
                                source = reopened.source;
                                source_description = reopened.description;
                                config = camera_config.clone();
                                *live_config.lock().unwrap() = config.clone();
                                sample = false;
                                camera = true;
                                actual_source_kind = "camera";
                                last_camera_seq = None;
                                (cam_serial, cam_hw_id, cam_port_id) =
                                    extract_camera_identity(&config, &source_description, true);
                                tracker = Tracker::new(&config, w, h);
                                let mut reopened_output_error = None;
                                if was_sample || publisher.is_disabled() {
                                    let (new_pub, out_err) = open_publisher_with_options(
                                        &config,
                                        &path,
                                        degrade_output,
                                    )?;
                                    publisher = new_pub;
                                    reopened_output_error = out_err;
                                }
                                publisher.set_provenance(
                                    actual_source_kind,
                                    false,
                                    Some(&session_id),
                                );
                                if reconnecting {
                                    reconnecting = false;
                                    if let Some(r) = &mut recorder {
                                        let prov = make_provenance(
                                            &session_id,
                                            actual_source_kind,
                                            &source_description,
                                            &cam_serial,
                                            &cam_hw_id,
                                            &cam_port_id,
                                        );
                                        r.camera_reconnected(Some(&prov));
                                    }
                                }
                                let mut s = state.lock().unwrap();
                                s.fallback = None;
                                s.source_fallback = false;
                                s.example = None;
                                s.source = source_description.clone();
                                s.source_kind = actual_source_kind;
                                s.camera_serial = cam_serial.clone();
                                s.camera_hardware_id = cam_hw_id.clone();
                                s.camera_port_id = cam_port_id.clone();
                                s.camera_reconnect_error = None;
                                s.output_error = reopened_output_error;
                                s.zmq_subscribers = publisher.zmq_subscribers();
                                Ok(())
                            }
                            Err(err) => {
                                if sample {
                                    state.lock().unwrap().fallback = Some(format!("{err:#}"));
                                }
                                Err(err)
                            }
                        }
                    })(),
                    Command::RecordTo(directory, options, _) => (|| {
                        if owned_recording_root.as_ref() == Some(&directory)
                            && recorder.as_ref().is_some_and(Recorder::accepting)
                        {
                            return Ok(());
                        }
                        ensure!(
                            recorder.as_ref().is_none_or(|r| !r.accepting()),
                            "A recording is already active; stop the owned take before starting another"
                        );
                        options.validate()?;
                        let parent = directory.parent().context("Recording root has no parent")?;
                        std::fs::create_dir_all(parent).context("Create recording parent")?;
                        std::fs::create_dir(&directory)
                            .context("Recording root must be a new directory")?;
                        let mut recording_config = config.clone();
                        if let Some(fmt) = options.format_override {
                            recording_config.recording.format = fmt;
                        }
                        recording_config.recording.directory =
                            directory.to_string_lossy().into_owned();
                        let next = Recorder::start_with_options(
                            &recording_config,
                            &path,
                            options,
                            make_provenance(
                                &session_id,
                                actual_source_kind,
                                &source_description,
                                &cam_serial,
                                &cam_hw_id,
                                &cam_port_id,
                            ),
                        )?;
                        if let Some(old) = recorder.replace(next) {
                            draining.push(old);
                        }
                        owned_recording_root = Some(directory);
                        Ok(())
                    })(),
                    Command::StopRecordIf(expected, request_id, _) => {
                        if let Some(r) = &mut recorder {
                            if let Some(root) = &owned_recording_root
                                && (root == &expected
                                    || r.state().directory.as_ref() == Some(&expected))
                            {
                                r.request_owned_stop(request_id);
                                Ok(())
                            } else {
                                Err(anyhow::anyhow!(
                                    "Recorder belongs to another take; it was not stopped"
                                ))
                            }
                        } else {
                            Ok(())
                        }
                    }
                    Command::Record(enabled, options) => {
                        if enabled && recorder.as_ref().is_none_or(|r| !r.accepting()) {
                            if let Some(old) = recorder.take() {
                                draining.push(old);
                            }
                            owned_recording_root = None;
                            let mut recording_config = config.clone();
                            if let Some(fmt) = options.format_override {
                                recording_config.recording.format = fmt;
                            }
                            Recorder::start_with_options(
                                &recording_config,
                                &path,
                                options,
                                make_provenance(
                                    &session_id,
                                    actual_source_kind,
                                    &source_description,
                                    &cam_serial,
                                    &cam_hw_id,
                                    &cam_port_id,
                                ),
                            )
                            .map(|r| {
                                recorder = Some(r);
                            })
                        } else {
                            if !enabled && let Some(r) = &mut recorder {
                                r.request_stop();
                            }
                            Ok(())
                        }
                    }
                    Command::LoadBackground => {
                        let p = config.resolve(&path, &config.tracking.background_path);
                        GrayFrame::load(&p).and_then(|bg| {
                            ensure!(
                                bg.width == w && bg.height == h,
                                "Background dimensions must match camera"
                            );
                            background = Some(bg);
                            Ok(())
                        })
                    }
                    Command::DemoBackground => {
                        if let crate::config::SourceConfig::Demo {
                            width,
                            height,
                            fps,
                            beat_hz,
                        } = &config.source
                        {
                            let bg = DemoSource::new(*width, *height, *fps, *beat_hz).blank_frame();
                            let result =
                                bg.save(&config.resolve(&path, &config.tracking.background_path));
                            if result.is_ok() {
                                background = Some(bg);
                            }
                            result
                        } else {
                            Err(anyhow::anyhow!(
                                "Clean simulated background is available only for the demo source"
                            ))
                        }
                    }
                };
                let mut s = state.lock().unwrap();
                s.background_loaded = background.is_some();
                s.zmq_subscribers = publisher.zmq_subscribers();
                match &result {
                    Ok(()) => {
                        if s.fallback.is_none() && s.camera_reconnect_error.is_none() {
                            s.message = "Live".into();
                        }
                        s.error = None;
                        s.command_error = None;
                    }
                    Err(e) => {
                        s.message = format!("{e:#}");
                        s.command_error = Some(format!("{e:#}"));
                    }
                }
                if let Some(r) = &recorder {
                    s.recording = r.state();
                }
                drop(s);
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
            }
            // Finalizers and status advance even without any incoming frames.
            let mut index = 0;
            while index < draining.len() {
                if draining[index].is_finished() {
                    let mut old = draining.swap_remove(index);
                    if let Err(error) = old.finish() {
                        prior_recording_error = Some(format!("{error:#}"));
                    }
                    let mut shared = state.lock().unwrap();
                    if shared.recording_finalizations.len() >= 32 {
                        shared.recording_finalizations.remove(0);
                    }
                    shared.recording_finalizations.push(old.state());
                } else {
                    index += 1;
                }
            }
            if paused && pending_steps == 0 && !camera {
                let mut s = state.lock().unwrap();
                s.zmq_subscribers = publisher.zmq_subscribers();
                if let Some(r) = &recorder {
                    s.recording = r.state();
                }
                drop(s);
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            let raw = match source.poll_frame(&stop)? {
                FramePoll::Frame(frame) => frame,
                FramePoll::Waiting(error) => {
                    let mut s = state.lock().unwrap();
                    s.zmq_subscribers = publisher.zmq_subscribers();
                    if let Some(error) = error {
                        if !reconnecting {
                            eprintln!(
                                "{}: camera disconnected, retrying: {error}",
                                config.instance
                            );
                            last_camera_seq = None;
                            if let Some(r) = &mut recorder {
                                r.camera_disconnected_with_reason(Some(&error));
                            }
                        }
                        reconnecting = true;
                        s.message = format!("Reconnecting camera: {error}");
                        s.camera_reconnect_error = Some(error);
                    }
                    if let Some(r) = &recorder {
                        s.recording = r.state();
                    }
                    continue;
                }
                FramePoll::End => {
                    if !stop.load(Ordering::Relaxed) {
                        state.lock().unwrap().message = "End of video".into();
                    }
                    break;
                }
            };
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if camera {
                if !reconnecting
                    && let Some(prev) = last_camera_seq
                    && raw.sequence > prev + 1
                {
                    frames_skipped += raw.sequence - prev - 1;
                }
                last_camera_seq = Some(raw.sequence);
            }
            let mut stepped = false;
            if reconnecting || paused {
                let mut s = state.lock().unwrap();
                if reconnecting {
                    reconnecting = false;
                    s.camera_reconnect_error = None;
                    eprintln!("{}: camera reconnected", config.instance);
                    s.message = "Camera reconnected".into();
                    last = Instant::now();
                    fps = 0.0;
                    if let Some(r) = &mut recorder {
                        let prov = make_provenance(
                            &session_id,
                            actual_source_kind,
                            &source_description,
                            &cam_serial,
                            &cam_hw_id,
                            &cam_port_id,
                        );
                        r.camera_reconnected(Some(&prov));
                    }
                }
                if paused {
                    if pending_steps > 0 {
                        pending_steps -= 1;
                        stepped = true;
                    } else {
                        s.frames_skipped = frames_skipped;
                        s.zmq_subscribers = publisher.zmq_subscribers();
                        if let Some(r) = &recorder {
                            s.recording = r.state();
                        }
                        continue;
                    }
                }
            }
            if capture_bg {
                match raw.save(&config.resolve(&path, &config.tracking.background_path)) {
                    Ok(()) => {
                        background = Some(raw.clone());
                        let mut s = state.lock().unwrap();
                        s.background_loaded = true;
                        s.message =
                            "Background saved; enable subtraction when the insect is in position"
                                .into();
                    }
                    Err(e) => state.lock().unwrap().message = format!("Save background: {e:#}"),
                }
                capture_bg = false;
            }
            let raw = Arc::new(raw);
            if let Some(r) = &mut recorder
                && r.accepting()
                && let Err(error) = r.submit(raw.clone())
            {
                eprintln!("{}: video recording stopped: {error:#}", config.instance);
                state.lock().unwrap().message = format!("{error:#}");
                // Closing the queue drains/finalizes on the writer. Capture
                // continues while storage catches up; joining happens on exit.
                r.request_stop();
                state.lock().unwrap().recording = r.state();
            }
            let elapsed = start.elapsed().as_nanos() as u64;
            let now = Instant::now();
            let dt = now.duration_since(last).as_secs_f32();
            last = now;
            if frames > 0 && dt > 0.0 {
                fps = if fps == 0.0 {
                    1.0 / dt
                } else {
                    1.0 / (0.95 / fps + 0.05 * dt)
                };
            }
            tracker.process_into(
                &raw,
                background.as_ref(),
                elapsed,
                &mut reusable_measurement,
            )?;
            reusable_measurement.capture_fps = fps;
            if !sample && !publisher.send(&reusable_measurement)? {
                dropped += 1;
            }
            if !subscribers.is_empty() {
                subscribers.retain(|s| {
                    !matches!(
                        s.try_send(reusable_measurement.clone()),
                        Err(mpsc::TrySendError::Disconnected(_))
                    )
                });
            }
            frames += 1;
            let publish_preview = stepped
                || preview_at.elapsed() >= Duration::from_secs_f64(1.0 / config.preview_fps as f64)
                || frames == 1;
            let foreground = if config.tracking.subtract_background && publish_preview {
                background
                    .as_ref()
                    .map(|bg| raw.difference(bg))
                    .transpose()?
                    .map(Arc::new)
            } else {
                None
            };
            if publish_preview {
                let snapshot = Arc::new(Snapshot {
                    frame: raw,
                    foreground,
                    measurement: reusable_measurement.clone(),
                });
                let mut s = state.lock().unwrap();
                s.latest = Some(snapshot);
                s.frames = frames;
                s.frames_skipped = frames_skipped;
                s.udp_dropped = dropped;
                s.zmq_dropped = publisher.zmq_dropped();
                s.zmq_subscribers = publisher.zmq_subscribers();
                if let Some(r) = &recorder {
                    s.recording = r.state();
                }
                preview_at = Instant::now();
            } else {
                let mut s = state.lock().unwrap();
                s.frames = frames;
                s.frames_skipped = frames_skipped;
                s.udp_dropped = dropped;
                s.zmq_dropped = publisher.zmq_dropped();
                s.zmq_subscribers = publisher.zmq_subscribers();
                if let Some(r) = &recorder {
                    s.recording = r.state();
                }
            }
            if limit.is_some_and(|limit| frames >= limit) {
                break;
            }
        }
        Ok(())
    })();
    let mut recording_result = if let Some(r) = &mut recorder {
        r.finish()
    } else {
        Ok(())
    };
    for r in &mut draining {
        if let Err(error) = r.finish() {
            recording_result = Err(error);
        }
    }
    let output_result = publisher.flush();
    let mut s = state.lock().unwrap();
    s.frames = frames;
    s.frames_skipped = frames_skipped;
    s.udp_dropped = dropped;
    s.zmq_dropped = publisher.zmq_dropped();
    s.zmq_subscribers = publisher.zmq_subscribers();
    if let Some(r) = &recorder {
        s.recording = r.state();
    }
    processing_result?;
    recording_result?;
    if let Some(error) = prior_recording_error {
        anyhow::bail!(error);
    }
    output_result?;
    Ok(())
}

/// RFC 7386 JSON Merge Patch.
fn json_merge_patch(target: &mut Value, patch: &Value) {
    if let Value::Object(patch_map) = patch {
        if !target.is_object() {
            *target = Value::Object(serde_json::Map::new());
        }
        let target_map = target.as_object_mut().expect("object ensured above");
        for (k, v) in patch_map {
            if v.is_null() {
                target_map.remove(k);
            } else {
                json_merge_patch(target_map.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
    } else {
        *target = patch.clone();
    }
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for k in 0..4 {
            if k <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * k) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn round_deg(rad: f32) -> f64 {
    (rad.to_degrees() as f64 * 100.0).round() / 100.0
}

/// Shared state/commands for a reconnectable native GUI or headless endpoint.
pub fn control_command(engine: &Engine, command: &str, args: &Value) -> Result<Value> {
    match command {
        "record_start" => {
            let directory = PathBuf::from(
                args["directory"]
                    .as_str()
                    .context("record_start requires directory")?,
            );
            let options = RecordingStartOptions::from_control_args(args)?;
            engine.record_to_with_options(directory, options)?;
        }
        "record_stop" => engine.stop_recording_if(
            PathBuf::from(
                args["expected_directory"]
                    .as_str()
                    .context("Owned stop requires expected_directory")?,
            ),
            args["stop_request_id"]
                .as_str()
                .context("Owned stop requires stop_request_id")?
                .to_owned(),
        )?,
        "pause" => engine.pause(true)?,
        "start" => engine.pause(false)?,
        "step" => {
            let frames = match args.get("frames").filter(|v| !v.is_null()) {
                Some(v) => v.as_u64().context("step frames must be an integer >= 1")?,
                None => 1,
            };
            engine.step_frames(frames)?;
        }
        "retry_camera" => engine.retry_camera()?,
        "set_config" => {
            let patch = if args
                .as_object()
                .is_some_and(|m| m.len() == 1 && m.contains_key("patch"))
            {
                &args["patch"]
            } else if args
                .as_object()
                .is_some_and(|m| m.len() == 1 && m.contains_key("config"))
            {
                &args["config"]
            } else {
                args
            };
            ensure!(
                patch.is_object(),
                "set_config requires a JSON merge-patch object"
            );
            let mut merged = serde_json::to_value(engine.config())?;
            json_merge_patch(&mut merged, patch);
            let next: Config =
                serde_json::from_value(merged).context("Invalid merged configuration")?;
            next.validate()?;
            engine.update(&next)?;
        }
        "snapshot" => {
            let state = engine.state();
            let snapshot = state
                .latest
                .as_ref()
                .context("No frame captured yet; check status")?;
            let include_image = args
                .get("include_image")
                .or_else(|| args.get("overlay"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let max_width = args
                .get("width")
                .and_then(Value::as_u64)
                .unwrap_or(640)
                .clamp(64, 4096) as u32;
            let quality = args
                .get("quality")
                .and_then(Value::as_u64)
                .unwrap_or(85)
                .clamp(1, 100) as u8;
            let m = &snapshot.measurement;
            let angles_deg = json!({
                "left": m.left.angle_rad.map(round_deg),
                "right": m.right.angle_rad.map(round_deg),
                "left_minus_right": m.left_minus_right_rad.map(round_deg),
                "left_plus_right": m.left_plus_right_rad.map(round_deg),
                "head": m.head.angle_rad.map(round_deg),
                "abdomen": m.abdomen.angle_rad.map(round_deg),
            });
            let edges_deg = json!({
                "left": m.left.angles_rad.iter().copied().map(round_deg).collect::<Vec<_>>(),
                "right": m.right.angles_rad.iter().copied().map(round_deg).collect::<Vec<_>>(),
            });
            let render_config = state.example.clone().unwrap_or_else(|| engine.config());
            let (width, height, image_jpeg_base64) = if include_image {
                let canvas =
                    overlay::render(&snapshot.frame, &render_config, Some(m)).fit_width(max_width);
                let (w, h) = (canvas.width, canvas.height);
                let jpeg = canvas.to_jpeg(quality)?;
                (w, h, Some(encode_base64(&jpeg)))
            } else {
                (snapshot.frame.width, snapshot.frame.height, None)
            };
            return Ok(json!({
                "queued": false,
                "backend": "rekkefly",
                "processId": std::process::id(),
                "session_id": state.session_id,
                "source_kind": state.source_kind,
                "source_fallback": state.source_fallback,
                "frame_number": m.sequence,
                "timestamp_ns": m.timestamp_ns,
                "angles_deg": angles_deg,
                "edges_deg": edges_deg,
                "width": width,
                "height": height,
                "image_jpeg_base64": image_jpeg_base64,
            }));
        }
        "status" => {}
        _ => anyhow::bail!("Unsupported native command"),
    }
    let state = engine.state();
    Ok(json!({
        "queued": command != "status",
        "backend": "rekkefly",
        "processId": std::process::id(),
        "session_id": state.session_id,
        "frames": state.frames,
        "frames_skipped": state.frames_skipped,
        "zmq_subscribers": state.zmq_subscribers,
        "paused": state.paused,
        "ended": state.finished,
        "error": state.error,
        "command_error": state.command_error,
        "source": state.source,
        "source_kind": state.source_kind,
        "source_fallback": state.source_fallback,
        "camera_serial": state.camera_serial,
        "camera_hardware_id": state.camera_hardware_id,
        "camera_port_id": state.camera_port_id,
        "fallback": state.fallback,
        "camera_reconnect_error": state.camera_reconnect_error,
        "recording": state.recording,
        "recording_finalizations": state.recording_finalizations,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{frame::unix_ns, source::FrameSource};

    #[test]
    fn camera_outage_preserves_take_and_accepts_owned_stop_without_frames() {
        struct Input(mpsc::Receiver<FramePoll>);
        impl FrameSource for Input {
            fn next_frame(&mut self, _: &AtomicBool) -> Result<Option<GrayFrame>> {
                unreachable!("camera input is polled")
            }
            fn poll_frame(&mut self, _: &AtomicBool) -> Result<FramePoll> {
                Ok(self
                    .0
                    .recv_timeout(Duration::from_millis(10))
                    .unwrap_or(FramePoll::Waiting(None)))
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::demo();
        config.output.enabled = false;
        config.output.zmq_enabled = false;
        let (width, height, fps) = config.source.dimensions();
        config.source = SourceConfig::Camera {
            device: "usb:0c45:6366:M01:video:0".into(),
            serial: None,
            width,
            height,
            fps,
        };
        let (events, receiver) = mpsc::channel();
        let engine = Engine::start_with_opener(
            config,
            temp.path().join("rig.toml"),
            StartOptions::default(),
            move |_, _, _| {
                Ok(Opened {
                    source: Box::new(Input(receiver)),
                    description: "Test camera".into(),
                })
            },
        )
        .unwrap();

        let wait = |ready: &dyn Fn(&State) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let state = engine.state();
                assert!(!state.finished, "{:?}", state.error);
                if ready(&state) {
                    return state;
                }
                assert!(Instant::now() < deadline, "Last state: {}", state.message);
                thread::sleep(Duration::from_millis(10));
            }
        };
        let frame = |sequence| {
            FramePoll::Frame(
                GrayFrame::new(
                    width,
                    height,
                    vec![128; (width * height) as usize],
                    unix_ns(),
                    sequence,
                )
                .unwrap(),
            )
        };
        let root = temp.path().join("takes").join("VR1");
        engine.record_to(root.clone()).unwrap();
        events.send(frame(0)).unwrap();
        wait(&|state| state.recording.accepted == 1);
        events
            .send(FramePoll::Waiting(Some("unplugged".into())))
            .unwrap();
        let disconnected = wait(&|state| state.camera_reconnect_error.is_some());
        assert!(disconnected.recording.active);
        assert!(disconnected.error.is_none());
        assert_eq!(disconnected.recording.camera_disconnect_count, 1);

        events.send(frame(1)).unwrap();
        let resumed = wait(&|state| state.camera_reconnect_error.is_none());
        assert_eq!(
            resumed.recording.directory,
            disconnected.recording.directory
        );
        events
            .send(FramePoll::Waiting(Some("unplugged again".into())))
            .unwrap();
        wait(&|state| state.recording.camera_disconnect_count == 2);
        let id = "0123456789abcdef0123456789abcdef";
        engine.stop_recording_if(root, id.into()).unwrap();
        let finalized = wait(&|state| state.recording.finalized);
        assert!(finalized.camera_reconnect_error.is_some());
        assert_eq!(finalized.recording.control_stop_id.as_deref(), Some(id));
        assert_eq!(finalized.recording.accepted, 2);
        assert_eq!(finalized.recording.written, 2);
        assert_eq!(finalized.recording.camera_disconnect_count, 2);
        engine.wait();
    }
}
