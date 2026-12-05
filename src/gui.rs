use crate::{
    avi::VideoFormat,
    config::{Config, Method, Overrides, Point, PrimaryEdge, SourceConfig, atomic_write},
    control::{self, Server as ControlServer, ServerOptions, SharedUiState, SurfaceInfo},
    engine::{Engine, Snapshot, StartOptions, State},
    geometry::{self, Handle, move_handle},
    overlay,
    persistence::Autosaver,
    tracker::NAMES,
};
use eframe::egui::{self, Color32, FontId, Key, Modifiers, Pos2, Rect, Stroke, Vec2};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const WORKSPACE: Color32 = Color32::from_rgb(15, 20, 28);
const SURFACE: Color32 = Color32::from_rgb(23, 31, 43);
const BORDER: Color32 = Color32::from_rgb(48, 62, 79);
const MUTED: Color32 = Color32::from_rgb(158, 175, 194);
const ACCENT: Color32 = Color32::from_rgb(110, 220, 199);
const WARNING: Color32 = Color32::from_rgb(244, 191, 110);
const HALO: Color32 = Color32::from_rgba_premultiplied(10, 12, 15, 210);
const COLORS: [Color32; 4] = [
    Color32::from_rgb(247, 93, 99),
    Color32::from_rgb(87, 216, 115),
    Color32::from_rgb(224, 107, 239),
    Color32::from_rgb(86, 216, 227),
];
const MAX_UNDO: usize = 32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}

impl ThemeMode {
    fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::System => "System",
        }
    }
}

/// Non-intrusive GUI presentation preferences stored in `.rekkefly/<stem>.view.json`
/// so toggling overlays, units, or theme never dirties or rewrites `.toml` calibration files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewPrefs {
    pub theme: ThemeMode,
    pub show_overlays: bool,
    pub show_radians: bool,
    pub show_magnifier: bool,
}

impl Default for ViewPrefs {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Dark,
            show_overlays: true,
            show_radians: false,
            show_magnifier: false,
        }
    }
}

fn view_sidecar_path(config_path: &Path) -> PathBuf {
    let stem = config_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "rekkefly".into());
    config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .join(".rekkefly")
        .join(format!("{stem}.view.json"))
}

fn load_view_prefs(config_path: &Path) -> ViewPrefs {
    let sidecar = view_sidecar_path(config_path);
    std::fs::read(&sidecar)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_view_prefs(config_path: &Path, prefs: &ViewPrefs) {
    let Some(parent) = config_path.parent() else {
        return;
    };
    if !parent.as_os_str().is_empty() && !parent.exists() {
        return;
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(prefs) {
        let _ = atomic_write(&view_sidecar_path(config_path), &bytes);
    }
}

#[derive(Clone, Copy)]
struct Drag {
    handle: Handle,
    offset: Point,
}

/// Every visible handle is interactive, independent of the Settings selection.
/// Body calibration anchors (`Head`, `Tail`, `Body`) stay visible and draggable
/// even when all four tracking sectors are temporarily unchecked.
fn handles(config: &Config) -> Vec<(Handle, Point, Color32)> {
    let mut points = vec![
        (Handle::Head, config.head, COLORS[2]),
        (Handle::Tail, config.tail, COLORS[3]),
        (
            Handle::Body,
            geometry::center(config),
            Color32::from_gray(225),
        ),
    ];
    for (i, s) in config
        .sectors()
        .into_iter()
        .enumerate()
        .filter(|(_, s)| s.enabled)
    {
        let middle = (s.start_deg + s.span_deg * 0.5).to_radians();
        points.extend([
            (Handle::Hinge(i), s.hinge, COLORS[i]),
            (
                Handle::Start(i),
                s.hinge.at(s.outer_radius, s.start_deg.to_radians()),
                COLORS[i],
            ),
            (
                Handle::End(i),
                s.hinge
                    .at(s.outer_radius, (s.start_deg + s.span_deg).to_radians()),
                COLORS[i],
            ),
            (
                Handle::Inner(i),
                s.hinge.at(s.inner_radius, middle),
                COLORS[i],
            ),
            (
                Handle::Outer(i),
                s.hinge.at(s.outer_radius, middle),
                COLORS[i],
            ),
        ]);
    }
    points
}

fn sector_of_handle(handle: Handle) -> Option<usize> {
    match handle {
        Handle::Hinge(i)
        | Handle::Start(i)
        | Handle::End(i)
        | Handle::Inner(i)
        | Handle::Outer(i) => Some(i),
        Handle::Head | Handle::Tail | Handle::Body => None,
    }
}

fn is_precision_handle(handle: Handle) -> bool {
    matches!(handle, Handle::Hinge(_) | Handle::Head | Handle::Tail)
}

pub struct App {
    /// The effective configuration: the saved file plus this run's overrides.
    config: Config,
    /// The file's values for fields that `overrides` replaces.
    saved: Config,
    overrides: Overrides,
    /// The rig's own markers and sectors while the sample plays with the
    /// example's; restored on restart. The example's are never saved.
    rig: Option<Config>,
    path: PathBuf,
    engine: Option<Engine>,
    options: StartOptions,
    title: String,
    selected: usize,
    texture: Option<egui::TextureHandle>,
    loupe_texture: Option<egui::TextureHandle>,
    latest: Option<Arc<Snapshot>>,
    last_sequence: Option<u64>,
    last_display: Option<(u64, bool, bool)>,
    history: VecDeque<(f32, Option<f32>, Option<f32>)>,
    drag: Option<Drag>,
    drag_start_config: Option<Config>,
    last_handle: Option<Handle>,
    hovered_handle: Option<Handle>,
    loupe_active: bool,
    last_wing: usize,
    show_difference: bool,
    show_settings: bool,
    floating_settings_offset: Vec2,
    show_diagnostics: bool,
    view_prefs: ViewPrefs,
    applied_theme: Option<ThemeMode>,
    undo_stack: VecDeque<Config>,
    redo_stack: Vec<Config>,
    step_until_frame: Option<u64>,
    recording_started_at: Option<Instant>,
    confirm_close: bool,
    allow_close: bool,
    dirty: bool,
    status: String,
    restart_pending: bool,
    cameras: Vec<crate::camera::CameraEntry>,
    cameras_auto_queried: bool,
    camera_query: Option<mpsc::Receiver<Result<Vec<crate::camera::CameraEntry>, String>>>,
    screenshot: Option<PathBuf>,
    screenshot_after: Duration,
    screenshot_requested: bool,
    started: Instant,
    autosaver: Option<Autosaver>,
    last_autosave: Config,
    shutdown: Arc<AtomicBool>,
    control: Option<crate::native_mailbox::Mailbox>,
    http_control: Option<ControlServer>,
    ui_state: Option<Arc<Mutex<SharedUiState>>>,
}

fn app_icon() -> egui::IconData {
    let icon = image::load_from_memory(include_bytes!("../assets/rekkefly-64.png"))
        .expect("Bundled app icon")
        .into_rgba8();
    egui::IconData {
        width: icon.width(),
        height: icon.height(),
        rgba: icon.into_raw(),
    }
}

/// Everything the GUI needs to start one instance.
pub struct Launch {
    /// The configuration as stored in `path`.
    pub saved: Config,
    /// This run's temporary settings (command line, rig manifest, video).
    pub overrides: Overrides,
    pub path: PathBuf,
    pub options: StartOptions,
    pub screenshot: Option<PathBuf>,
    /// When to take the screenshot after the window opens.
    pub screenshot_after: Duration,
    /// Panels to open at start: "settings", "plots".
    pub panels: Vec<String>,
    pub shutdown: Arc<AtomicBool>,
    pub control_directory: Option<(PathBuf, String)>,
}

fn window_title(config: &Config) -> String {
    let source = match &config.source {
        SourceConfig::Camera { device, .. } => format!("camera {device}"),
        SourceConfig::Video { path, .. } => std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "video".into()),
        SourceConfig::Network { .. } => "stream".into(),
        SourceConfig::Demo { .. } => "simulated fly".into(),
    };
    let port = if config.output.zmq_enabled {
        config
            .output
            .zmq_bind
            .rsplit_once(':')
            .map(|(_, p)| format!(" · ZMQ {p}"))
            .unwrap_or_default()
    } else {
        String::new()
    };
    format!("{} ·{port} · {source}", config.instance).replace(" · · ", " · ")
}

pub fn style_workspace(ctx: &egui::Context, theme: ThemeMode) {
    match theme {
        ThemeMode::Dark => ctx.set_visuals(egui::Visuals::dark()),
        ThemeMode::Light => ctx.set_visuals(egui::Visuals::light()),
        ThemeMode::System => ctx.set_theme(egui::ThemePreference::System),
    }
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = Vec2::new(8.0, 8.0);
        style.spacing.button_padding = Vec2::new(10.0, 5.0);
        style.interaction.tooltip_delay = 0.65;
        style.interaction.tooltip_grace_time = 0.0;
        style.interaction.show_tooltips_only_when_still = true;
        if style.visuals.dark_mode {
            style.visuals.panel_fill = WORKSPACE;
            style.visuals.window_fill = SURFACE;
            style.visuals.extreme_bg_color = WORKSPACE;
            style.visuals.weak_text_color = Some(MUTED);
            style.visuals.selection.bg_fill = Color32::from_rgb(28, 79, 76);
            style.visuals.selection.stroke = Stroke::new(1.0, ACCENT);
            for (widget, fill) in [
                (
                    &mut style.visuals.widgets.inactive,
                    Color32::from_rgb(33, 44, 60),
                ),
                (
                    &mut style.visuals.widgets.hovered,
                    Color32::from_rgb(47, 64, 83),
                ),
                (
                    &mut style.visuals.widgets.active,
                    Color32::from_rgb(53, 78, 99),
                ),
            ] {
                widget.bg_fill = fill;
                widget.weak_bg_fill = fill;
                widget.bg_stroke = Stroke::new(1.0, BORDER);
                widget.corner_radius = 6.into();
                widget.expansion = 0.0;
            }
            style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        } else {
            for widget in [
                &mut style.visuals.widgets.inactive,
                &mut style.visuals.widgets.hovered,
                &mut style.visuals.widgets.active,
            ] {
                widget.corner_radius = 6.into();
                widget.expansion = 0.0;
            }
        }
    });
}

pub fn launch(launch: Launch) -> eframe::Result<()> {
    let Launch {
        saved,
        overrides,
        path,
        options: start_options,
        screenshot,
        screenshot_after,
        panels,
        shutdown,
        control_directory,
    } = launch;
    let config = overrides.apply(&saved);
    let view_prefs = load_view_prefs(&path);
    let title = window_title(&config);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(&title)
            .with_app_id("rekkefly")
            .with_inner_size([1000.0, 820.0])
            .with_min_inner_size([160.0, 140.0])
            .with_drag_and_drop(true)
            .with_icon(app_icon()),
        ..Default::default()
    };
    let app_title = title.clone();
    eframe::run_native(
        &app_title,
        options,
        Box::new(move |cc| {
            style_workspace(&cc.egui_ctx, view_prefs.theme);
            let wake_ctx = cc.egui_ctx.clone();
            let http_server = ControlServer::start(ServerOptions {
                bind_addr: None,
                instance: config.instance.clone(),
                config_path: path.clone(),
                receipt_directory: None,
                wake: Some(Arc::new(move || wake_ctx.request_repaint())),
            });
            let mut initial_status = String::new();
            let (http_control, ui_state) = match http_server {
                Ok(server) => {
                    let shared = server.ui_state();
                    cc.egui_ctx
                        .add_plugin(control::gui_bridge::AgentUi::new(shared.clone()));
                    (Some(server), Some(shared))
                }
                Err(err) => {
                    initial_status = format!("Live MCP endpoint off: {err:#}");
                    (None, None)
                }
            };
            let mut app = App {
                autosaver: Some(Autosaver::new(path.clone())),
                last_autosave: config.clone(),
                shutdown,
                control: control_directory
                    .map(|(directory, instance)| {
                        crate::native_mailbox::Mailbox::new(directory, instance, "rekkefly")
                    })
                    .transpose()
                    .map_err(std::io::Error::other)?,
                http_control,
                ui_state,
                applied_theme: Some(view_prefs.theme),
                view_prefs,
                config,
                saved,
                overrides,
                rig: None,
                path,
                engine: None,
                options: start_options,
                title,
                selected: 0,
                texture: None,
                loupe_texture: None,
                latest: None,
                last_sequence: None,
                last_display: None,
                history: VecDeque::new(),
                drag: None,
                drag_start_config: None,
                last_handle: None,
                hovered_handle: None,
                loupe_active: false,
                last_wing: 0,
                show_difference: false,
                show_settings: panels.iter().any(|p| p == "settings"),
                floating_settings_offset: Vec2::ZERO,
                show_diagnostics: panels.iter().any(|p| p == "plots"),
                undo_stack: VecDeque::new(),
                redo_stack: Vec::new(),
                step_until_frame: None,
                recording_started_at: None,
                confirm_close: false,
                allow_close: false,
                dirty: false,
                status: initial_status.clone(),
                restart_pending: false,
                cameras: Vec::new(),
                cameras_auto_queried: false,
                camera_query: None,
                screenshot,
                screenshot_after,
                screenshot_requested: false,
                started: Instant::now(),
            };
            app.start();
            if initial_status.starts_with("Live MCP endpoint off") && app.status.is_empty() {
                app.status = initial_status;
            }
            Ok(Box::new(app))
        }),
    )
}

impl App {
    /// Attach an in-process HTTP MCP `ControlServer` and `AgentUi` plugin (used by tests).
    pub fn attach_control_server(&mut self, ctx: &egui::Context, server: ControlServer) {
        let shared = server.ui_state();
        ctx.add_plugin(control::gui_bridge::AgentUi::new(shared.clone()));
        self.http_control = Some(server);
        self.ui_state = Some(shared);
    }

    fn panel_fill(&self, ui: &egui::Ui) -> Color32 {
        if ui.visuals().dark_mode {
            SURFACE
        } else {
            ui.visuals().window_fill
        }
    }

    fn workspace_fill(&self, ui: &egui::Ui) -> Color32 {
        if ui.visuals().dark_mode {
            WORKSPACE
        } else {
            ui.visuals().panel_fill
        }
    }

    fn muted_color(&self, ui: &egui::Ui) -> Color32 {
        if ui.visuals().dark_mode {
            MUTED
        } else {
            ui.visuals().weak_text_color()
        }
    }

    fn push_undo(&mut self, snapshot: Config) {
        if self.undo_stack.back() == Some(&snapshot) {
            return;
        }
        if self.undo_stack.len() >= MAX_UNDO {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(snapshot);
        self.redo_stack.clear();
    }

    fn undo(&mut self) -> bool {
        let Some(previous) = self.undo_stack.pop_back() else {
            self.status = "Nothing to undo".into();
            return false;
        };
        let current = self.config.clone();
        self.redo_stack.push(current);
        let requires_restart = previous.source != self.config.source
            || previous.output != self.config.output
            || previous.instance != self.config.instance
            || previous.tracking.background_path != self.config.tracking.background_path;
        self.config = previous;
        if requires_restart {
            self.dirty = true;
            self.request_restart();
        } else {
            self.apply();
        }
        self.status = "Undid edit".into();
        true
    }

    fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            self.status = "Nothing to redo".into();
            return false;
        };
        let current = self.config.clone();
        if self.undo_stack.len() >= MAX_UNDO {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(current);
        let requires_restart = next.source != self.config.source
            || next.output != self.config.output
            || next.instance != self.config.instance
            || next.tracking.background_path != self.config.tracking.background_path;
        self.config = next;
        if requires_restart {
            self.dirty = true;
            self.request_restart();
        } else {
            self.apply();
        }
        self.status = "Redid edit".into();
        true
    }

    fn toggle_pause(&mut self) {
        let Some(engine) = &self.engine else {
            return;
        };
        let currently_paused = engine.state().paused;
        self.step_until_frame = None;
        match engine.pause(!currently_paused) {
            Ok(()) => {
                self.status = if currently_paused {
                    "Resumed acquisition".into()
                } else {
                    "Paused acquisition".into()
                };
            }
            Err(err) => self.status = format!("{err:#}"),
        }
    }

    fn step_frame(&mut self) {
        let Some(engine) = &self.engine else {
            return;
        };
        let state = engine.state();
        self.step_until_frame = Some(state.frames.saturating_add(1));
        if state.paused
            && let Err(err) = engine.pause(false)
        {
            self.step_until_frame = None;
            self.status = format!("{err:#}");
            return;
        }
        self.status = "Stepping 1 frame…".into();
    }

    fn nudge_active_handle(&mut self, dx: f32, dy: f32) {
        let handle = self
            .hovered_handle
            .or(self.last_handle)
            .unwrap_or(Handle::Hinge(self.selected));
        let pts = handles(&self.config);
        let Some((_, current, _)) = pts.into_iter().find(|(h, _, _)| *h == handle) else {
            return;
        };
        let before = self.config.clone();
        match move_handle(
            &mut self.config,
            handle,
            Point {
                x: current.x + dx,
                y: current.y + dy,
            },
        ) {
            Ok(()) if self.config != before => {
                self.push_undo(before);
                self.last_handle = Some(handle);
                if let Some(part) = sector_of_handle(handle) {
                    self.selected = part;
                    if part < 2 {
                        self.last_wing = part;
                    }
                }
                self.status.clear();
                self.apply();
            }
            Ok(()) => {}
            Err(err) => self.status = format!("{err:#}"),
        }
    }

    fn spawn_camera_query(&mut self) {
        if self.camera_query.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.camera_query = Some(rx);
        self.cameras_auto_queried = true;
        std::thread::spawn(move || {
            let result = crate::camera::list().map_err(|e| format!("{e:#}"));
            let _ = tx.send(result);
        });
    }

    /// Put the rig's own markers and sectors back after the example played.
    /// Other edits made meanwhile (source, outputs) are kept.
    fn restore_rig(&mut self) {
        if let Some(rig) = self.rig.take() {
            for c in [&mut self.config, &mut self.last_autosave] {
                c.head = rig.head;
                c.tail = rig.tail;
                c.tracking = rig.tracking.clone();
            }
        }
    }

    fn start(&mut self) {
        self.restore_rig();
        self.step_until_frame = None;
        let options = StartOptions {
            video_markers: matches!(self.overrides.source, Some(SourceConfig::Video { .. })),
            ..self.options.clone()
        };
        match Engine::start_with(self.config.clone(), self.path.clone(), options) {
            Ok(engine) => {
                self.engine = Some(engine);
                self.latest = None;
                self.texture = None;
                self.last_sequence = None;
                self.last_display = None;
                self.history.clear();
                self.status.clear();
            }
            Err(e) => self.status = format!("{e:#}"),
        }
    }

    fn apply(&mut self) {
        self.dirty = true;
        if let Some(e) = &self.engine
            && let Err(error) = e.update(&self.config)
        {
            self.status = format!("{error:#}");
        }
    }

    /// The configuration to write: GUI edits without this run's overrides.
    fn persistable(&self) -> Config {
        self.overrides.persistable(&self.config, &self.saved)
    }

    fn save(&mut self) {
        if self.rig.is_some() {
            self.status =
                "The example's markers are not saved; Retry camera to edit your rig".into();
            return;
        }
        let config = self.persistable();
        if let Some(saver) = &self.autosaver {
            match config.validate() {
                Ok(()) => {
                    saver.save_now(config);
                    self.status = "Saving configuration…".into();
                }
                Err(error) => self.status = format!("{error:#}"),
            }
            return;
        }
        match config.save(&self.path) {
            Ok(()) => {
                self.dirty = false;
                self.status = "Configuration saved".into();
            }
            Err(e) => self.status = format!("{e:#}"),
        }
    }

    fn request_restart(&mut self) {
        if let Some(e) = &self.engine {
            e.stop();
            self.restart_pending = true;
            self.status = "Restarting…".into();
        } else {
            self.start();
        }
    }

    fn observe(&mut self, ctx: &egui::Context, state: &State) {
        if let Some(target_frame) = self.step_until_frame
            && state.frames >= target_frame
        {
            self.step_until_frame = None;
            if let Some(engine) = &self.engine {
                let _ = engine.pause(true);
            }
            self.status = format!("Paused at frame {}", state.frames);
        }
        if state.recording.active {
            self.recording_started_at.get_or_insert_with(Instant::now);
        } else {
            self.recording_started_at = None;
        }
        if let Some(example) = &state.example
            && self.rig.is_none()
        {
            self.rig = Some(std::mem::replace(&mut self.config, example.clone()));
            self.last_autosave = self.config.clone();
        }
        let Some(s) = &state.latest else {
            return;
        };
        if self.last_sequence != Some(s.frame.sequence) {
            self.history.push_back((
                s.measurement.elapsed_ns as f32 / 1e9,
                s.measurement.left.angle_rad,
                s.measurement.right.angle_rad,
            ));
            while self.history.len() > 480 {
                self.history.pop_front();
            }
            self.last_sequence = Some(s.frame.sequence);
        }
        self.latest = Some(s.clone());
        let inverted = !self.config.tracking.dark_on_light;
        let display = (s.frame.sequence, self.show_difference, inverted);
        if self.last_display == Some(display) {
            return;
        }
        self.last_display = Some(display);
        let frame = if self.show_difference {
            s.foreground.as_ref().unwrap_or(&s.frame)
        } else {
            &s.frame
        };
        let pixels = if inverted && !self.show_difference {
            frame.pixels.iter().map(|x| 255 - x).collect::<Vec<_>>()
        } else {
            frame.pixels.clone()
        };
        let image =
            egui::ColorImage::from_gray([frame.width as usize, frame.height as usize], &pixels);
        if let Some(texture) = &mut self.texture {
            texture.set(image, egui::TextureOptions::LINEAR);
        } else {
            self.texture = Some(ctx.load_texture("camera", image, egui::TextureOptions::LINEAR));
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::S)) {
            self.save();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z))
            || ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Y))
        {
            self.redo();
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Z)) {
            self.undo();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::N)) && self.options.fallback {
            self.new_window();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            if self.drag.take().is_some() {
                if let Some(start) = self.drag_start_config.take() {
                    self.config = start;
                    self.apply();
                    self.status = "Cancelled marker drag".into();
                }
            } else if self.confirm_close {
                self.confirm_close = false;
            } else if self.show_settings {
                self.show_settings = false;
            }
        }
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Space)) {
            self.toggle_pause();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Period)) {
            self.step_frame();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::O)) {
            self.view_prefs.show_overlays = !self.view_prefs.show_overlays;
            save_view_prefs(&self.path, &self.view_prefs);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::D)) {
            self.show_diagnostics = !self.show_diagnostics;
        }
        for (idx, key) in [
            (0, Key::Num1),
            (1, Key::Num2),
            (2, Key::Num3),
            (3, Key::Num4),
        ] {
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, key)) {
                self.selected = idx;
            }
        }
        for (dx, dy, key) in [
            (-1.0_f32, 0.0_f32, Key::ArrowLeft),
            (1.0, 0.0, Key::ArrowRight),
            (0.0, -1.0, Key::ArrowUp),
            (0.0, 1.0, Key::ArrowDown),
        ] {
            if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, key)) {
                self.nudge_active_handle(dx * 0.1, dy * 0.1);
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, key)) {
                self.nudge_active_handle(dx, dy);
            }
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, state: &State) {
        let running = self.engine.as_ref().is_some_and(|e| !e.is_finished());
        let muted = self.muted_color(ui);
        let (activity, color) = if state.camera_reconnect_error.is_some() && running {
            ("Reconnecting camera", WARNING)
        } else if state.paused && running {
            ("Paused", WARNING)
        } else if running && state.latest.is_some() {
            ("Tracking", ACCENT)
        } else if running {
            ("Opening input", muted)
        } else if state.message == "End of video" {
            ("End of video", muted)
        } else {
            ("Stopped", muted)
        };
        let avail_w = ui.available_width();
        let compact = avail_w < 420.0;
        let margin = if compact {
            egui::Margin::symmetric(8, 5)
        } else {
            egui::Margin::symmetric(14, 9)
        };
        let fill = self.panel_fill(ui);
        egui::Frame::new()
            .fill(fill)
            .inner_margin(margin)
            .show(ui, |ui| {
                if compact {
                    ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                    ui.spacing_mut().button_padding = Vec2::new(6.0, 3.0);
                }
                ui.set_min_width(ui.available_width());
                let instance = self.config.instance.clone();
                let rec_elapsed = self.recording_started_at.map(|t| t.elapsed().as_secs());
                let has_mailbox = self.control.is_some();
                let title = |ui: &mut egui::Ui| {
                    egui::Frame::new()
                        .fill(Color32::from_rgb(28, 79, 76))
                        .stroke(Stroke::new(1.0, ACCENT))
                        .corner_radius(5)
                        .inner_margin(egui::Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(&instance)
                                    .size(if compact { 13.0 } else { 15.0 })
                                    .color(Color32::WHITE)
                                    .strong(),
                            );
                        });
                    if avail_w >= 660.0 {
                        ui.label(egui::RichText::new("Rekkefly").size(15.0).color(muted));
                    }
                    if !compact {
                        ui.separator();
                    }
                    ui.colored_label(color, activity);
                    if has_mailbox && !compact {
                        ui.colored_label(ACCENT, "MATREX")
                            .on_hover_text("Connected to MATREX VR local control mailbox");
                    }
                    if state.recording.active {
                        let rec_badge = match rec_elapsed {
                            Some(secs) => format!("REC {:02}:{:02}", secs / 60, secs % 60),
                            None => "Recording".into(),
                        };
                        ui.colored_label(COLORS[0], rec_badge);
                    }
                };
                if avail_w >= 760.0 {
                    ui.horizontal(|ui| {
                        title(ui);
                        ui.add_space(14.0);
                        self.toolbar_actions(ui, state, running, compact, avail_w);
                    });
                } else {
                    ui.horizontal_wrapped(title);
                    self.toolbar_actions(ui, state, running, compact, avail_w);
                }
            });
    }

    fn toolbar_actions(
        &mut self,
        ui: &mut egui::Ui,
        state: &State,
        running: bool,
        compact: bool,
        avail_w: f32,
    ) {
        ui.horizontal_wrapped(|ui| {
            let capture = egui::Button::new(if running { "Stop" } else { "Start" });
            let capture = if running {
                capture
            } else {
                capture.fill(ui.visuals().selection.bg_fill)
            };
            if ui
                .add(capture)
                .on_hover_text("Start or stop acquisition")
                .clicked()
            {
                if let Some(engine) = self.engine.as_ref().filter(|_| running) {
                    engine.stop();
                    self.status = "Stopping…".into();
                } else {
                    self.engine.take();
                    self.start();
                }
            }
            if running && avail_w >= 540.0 {
                let pause_label = if state.paused { "Resume" } else { "Pause" };
                if ui
                    .button(pause_label)
                    .on_hover_text("Pause or resume acquisition (Space)")
                    .clicked()
                {
                    self.toggle_pause();
                }
                if state.paused
                    && ui
                        .button("Step")
                        .on_hover_text("Advance one frame (.)")
                        .clicked()
                {
                    self.step_frame();
                }
            }
            let record = if state.recording.active {
                "Stop REC"
            } else {
                "Record"
            };
            if ui
                .add_enabled(
                    running,
                    egui::Button::new(egui::RichText::new(record).color(COLORS[0])),
                )
                .on_hover_text(format!(
                    "Record the camera without overlays ({})",
                    self.config.recording.format.label()
                ))
                .clicked()
                && let Some(engine) = &self.engine
                && let Err(error) = engine.record(!state.recording.active)
            {
                self.status = format!("{error:#}");
            }
            if !compact {
                if ui
                    .button(if self.dirty { "Save •" } else { "Save" })
                    .on_hover_text("Save this instance's configuration (Cmd/Ctrl+S)")
                    .clicked()
                {
                    self.save();
                }
                ui.toggle_value(&mut self.show_settings, "Settings")
                    .on_hover_text("Open tracking, camera, output, and view settings");
                ui.toggle_value(&mut self.show_diagnostics, "Diagnostics")
                    .on_hover_text("Toggle angle trace and angular profile plots (D)");
                if self.options.fallback
                    && ui
                        .button("New window")
                        .on_hover_text("Open the next rig config in another window (Cmd/Ctrl+N)")
                        .clicked()
                {
                    self.new_window();
                }
            } else {
                ui.menu_button("More", |ui| {
                    self.populate_quick_menu(ui, state, running);
                });
            }
        });
    }

    fn populate_quick_menu(&mut self, ui: &mut egui::Ui, state: &State, running: bool) {
        if ui
            .button(if running {
                "Stop acquisition"
            } else {
                "Start acquisition"
            })
            .clicked()
        {
            if let Some(engine) = self.engine.as_ref().filter(|_| running) {
                engine.stop();
                self.status = "Stopping…".into();
            } else {
                self.engine.take();
                self.start();
            }
            ui.close();
        }
        if running {
            if ui
                .button(if state.paused {
                    "Resume (Space)"
                } else {
                    "Pause (Space)"
                })
                .clicked()
            {
                self.toggle_pause();
                ui.close();
            }
            if state.paused && ui.button("Step 1 frame (.)").clicked() {
                self.step_frame();
                ui.close();
            }
        }
        if running
            && ui
                .button(if state.recording.active {
                    "Stop recording"
                } else {
                    "Start recording"
                })
                .clicked()
        {
            if let Some(engine) = &self.engine
                && let Err(err) = engine.record(!state.recording.active)
            {
                self.status = format!("{err:#}");
            }
            ui.close();
        }
        if running && self.latest.is_some() && ui.button("Save background").clicked() {
            if let Some(engine) = &self.engine
                && let Err(err) = engine.save_background()
            {
                self.status = format!("{err:#}");
            }
            ui.close();
        }
        ui.separator();
        if ui
            .button(if self.dirty {
                "Save config • (Cmd/Ctrl+S)"
            } else {
                "Save config (Cmd/Ctrl+S)"
            })
            .clicked()
        {
            self.save();
            ui.close();
        }
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.undo_stack.is_empty(), egui::Button::new("Undo"))
                .clicked()
            {
                self.undo();
                ui.close();
            }
            if ui
                .add_enabled(!self.redo_stack.is_empty(), egui::Button::new("Redo"))
                .clicked()
            {
                self.redo();
                ui.close();
            }
        });
        ui.separator();
        if ui
            .checkbox(&mut self.view_prefs.show_overlays, "Show overlays (O)")
            .changed()
        {
            save_view_prefs(&self.path, &self.view_prefs);
        }
        if ui
            .checkbox(&mut self.view_prefs.show_magnifier, "4× precision loupe")
            .changed()
        {
            save_view_prefs(&self.path, &self.view_prefs);
        }
        ui.checkbox(&mut self.show_diagnostics, "Diagnostics (D)");
        ui.checkbox(&mut self.show_settings, "Settings");
        if self.show_difference && ui.button("Reset difference view").clicked() {
            self.show_difference = false;
            ui.close();
        }
        if self.options.fallback && ui.button("New window").clicked() {
            self.new_window();
            ui.close();
        }
    }

    fn tracking_controls(&mut self, ui: &mut egui::Ui, state: &State) -> bool {
        let mut changed = false;
        ui.label("Track and draw");
        ui.horizontal_wrapped(|ui| {
            for (i, label) in [(0, "Left"), (1, "Right"), (2, "Head"), (3, "Abdomen")] {
                changed |= ui
                    .checkbox(
                        &mut self.config.sector_mut(i).enabled,
                        egui::RichText::new(label).color(COLORS[i]),
                    )
                    .changed();
            }
        });
        let mut asymmetric = self.config.tracking.asymmetric;
        if ui
            .checkbox(&mut asymmetric, "Asymmetric wings")
            .on_hover_text(
                "Edit the wings independently. Turning this off mirrors from the last edited wing.",
            )
            .changed()
        {
            match geometry::set_asymmetric(&mut self.config, asymmetric, self.last_wing) {
                Ok(()) => changed = true,
                Err(error) => self.status = format!("{error:#}"),
            }
        }
        let mut bright = !self.config.tracking.dark_on_light;
        if ui
            .checkbox(&mut bright, "Bright insect on dark background")
            .changed()
        {
            self.config.tracking.dark_on_light = !bright;
            changed = true;
        }
        let tracking = &mut self.config.tracking;
        let mut reject =
            tracking.left.method == Method::WingBlur && tracking.right.method == Method::WingBlur;
        if ui
            .checkbox(&mut reject, "Ignore legs and antennae")
            .on_hover_text(
                "Use the robust detector for both wings. Turning this off selects the classic edge detector.",
            )
            .changed()
        {
            let method = if reject {
                Method::WingBlur
            } else {
                Method::Edge
            };
            tracking.left.method = method;
            tracking.right.method = method;
            changed = true;
        }
        egui::CollapsingHeader::new("Background").show(ui, |ui| {
            ui.small(if state.background_loaded {
                "Reference loaded"
            } else {
                "No reference loaded"
            });
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        self.latest.is_some() && !state.finished,
                        egui::Button::new("Save BG"),
                    )
                    .on_hover_text("Save the next camera frame. Capture an empty scene first.")
                    .clicked()
                    && let Some(engine) = &self.engine
                    && let Err(error) = engine.save_background()
                {
                    self.status = format!("{error:#}");
                }
                if ui.button("Load saved background").clicked()
                    && let Some(engine) = &self.engine
                    && let Err(error) = engine.load_background()
                {
                    self.status = format!("{error:#}");
                }
            });
            if matches!(self.config.source, SourceConfig::Demo { .. })
                && ui.button("Use clean demo background").clicked()
                && let Some(engine) = &self.engine
                && let Err(error) = engine.demo_background()
            {
                self.status = format!("{error:#}");
            }
            changed |= ui
                .add_enabled(
                    state.background_loaded,
                    egui::Checkbox::new(
                        &mut self.config.tracking.subtract_background,
                        "Subtract background",
                    ),
                )
                .changed();
            ui.add_enabled(
                state.background_loaded && self.config.tracking.subtract_background,
                egui::Checkbox::new(&mut self.show_difference, "Difference view"),
            );
            ui.label("Background path");
            self.dirty |= ui
                .text_edit_singleline(&mut self.config.tracking.background_path)
                .changed();
            ui.small("Restart to apply a changed background path.");
        });
        changed
    }

    fn settings(&mut self, ui: &mut egui::Ui, state: &State) {
        ui.horizontal(|ui| {
            ui.heading("Settings");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(!self.redo_stack.is_empty(), egui::Button::new("Redo"))
                    .on_hover_text("Redo configuration edit (Cmd/Ctrl+Shift+Z)")
                    .clicked()
                {
                    self.redo();
                }
                if ui
                    .add_enabled(!self.undo_stack.is_empty(), egui::Button::new("Undo"))
                    .on_hover_text("Undo configuration edit (Cmd/Ctrl+Z)")
                    .clicked()
                {
                    self.undo();
                }
            });
        });
        ui.separator();
        let before = self.config.clone();
        let mut changed = false;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Restart acquisition").clicked() {
                        self.request_restart();
                    }
                    if ui.button("Reload config").clicked() {
                        match Config::load(&self.path) {
                            Ok(c) => {
                                self.push_undo(self.config.clone());
                                self.config = self.overrides.apply(&c);
                                self.saved = c;
                                self.last_autosave = self.config.clone();
                                self.dirty = false;
                                self.request_restart();
                            }
                            Err(error) => self.status = format!("{error:#}"),
                        }
                    }
                });
                ui.separator();
                changed |= self.tracking_controls(ui, state);
                ui.separator();
                egui::CollapsingHeader::new("Detector and markers")
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            for (i, name) in
                                ["Left", "Right", "Head", "Abdomen"].into_iter().enumerate()
                            {
                                ui.selectable_value(
                                    &mut self.selected,
                                    i,
                                    egui::RichText::new(name).color(COLORS[i]),
                                );
                            }
                        });
                        let old = self.config.sectors()[self.selected].clone();
                        let mut edited = old.clone();
                        let s = &mut edited;
                        egui::ComboBox::from_label("Detector")
                            .selected_text(match s.method {
                                Method::Edge => "Classic strongest edge",
                                Method::WingBlur => "Robust · ignores legs & antennae",
                                Method::Centroid => "Centroid",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut s.method,
                                    Method::WingBlur,
                                    "Robust · ignores legs & antennae",
                                );
                                ui.selectable_value(
                                    &mut s.method,
                                    Method::Edge,
                                    "Classic strongest edge",
                                );
                                ui.selectable_value(&mut s.method, Method::Centroid, "Centroid");
                            });
                        if s.method == Method::WingBlur {
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Ignore features narrower than");
                                ui.add(
                                    egui::DragValue::new(&mut s.spike_width_deg)
                                        .range(0.0..=45.0)
                                        .speed(0.1)
                                        .suffix("°"),
                                );
                            });
                            ui.small(
                                "Thin dark features (legs, antennae) are removed per radial band, then the median edge across bands is used. Keep this narrower than the wing's blur.",
                            );
                            ui.horizontal(|ui| {
                                ui.label("Contrast cap");
                                ui.add(
                                    egui::DragValue::new(&mut s.contrast_cap)
                                        .range(0.001..=1.0)
                                        .speed(0.001)
                                        .fixed_decimals(3),
                                );
                            });
                        }
                        if s.method != Method::Centroid {
                            egui::ComboBox::from_label("Primary edge")
                                .selected_text(match s.primary_edge {
                                    PrimaryEdge::Strongest => "Strongest",
                                    PrimaryEdge::TowardHead => "Toward head",
                                    PrimaryEdge::TowardTail => "Toward tail",
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut s.primary_edge,
                                        PrimaryEdge::Strongest,
                                        "Strongest",
                                    );
                                    ui.selectable_value(
                                        &mut s.primary_edge,
                                        PrimaryEdge::TowardHead,
                                        "Toward head",
                                    );
                                    ui.selectable_value(
                                        &mut s.primary_edge,
                                        PrimaryEdge::TowardTail,
                                        "Toward tail",
                                    );
                                });
                        }
                        let (w, h, _) = self.config.source.dimensions();
                        let s = &mut edited;
                        egui::Grid::new("region_parameters")
                            .num_columns(2)
                            .show(ui, |ui| {
                                ui.label("Threshold");
                                ui.add(
                                    egui::DragValue::new(&mut s.threshold)
                                        .range(0.0..=1.0)
                                        .speed(0.0001)
                                        .fixed_decimals(4),
                                );
                                ui.end_row();
                                ui.label("Hinge X / Y");
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::DragValue::new(&mut s.hinge.x)
                                            .range(0.0..=w as f32 - 1.0)
                                            .speed(0.5),
                                    );
                                    ui.add(
                                        egui::DragValue::new(&mut s.hinge.y)
                                            .range(0.0..=h as f32 - 1.0)
                                            .speed(0.5),
                                    );
                                });
                                ui.end_row();
                                ui.label("Start / span");
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::DragValue::new(&mut s.start_deg)
                                            .range(-3600.0..=3600.0)
                                            .speed(0.5)
                                            .suffix("°"),
                                    );
                                    ui.add(
                                        egui::DragValue::new(&mut s.span_deg)
                                            .range(5.0..=355.0)
                                            .speed(0.5)
                                            .suffix("°"),
                                    );
                                });
                                ui.end_row();
                                ui.label("Inner / outer");
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::DragValue::new(&mut s.inner_radius)
                                            .range(0.0..=s.outer_radius - 2.0)
                                            .speed(0.5),
                                    );
                                    ui.add(
                                        egui::DragValue::new(&mut s.outer_radius)
                                            .range(
                                                s.inner_radius + 2.0..=(w as f32).hypot(h as f32),
                                            )
                                            .speed(0.5),
                                    );
                                });
                                ui.end_row();
                                ui.label("Max edges");
                                ui.add(egui::DragValue::new(&mut s.max_edges).range(1..=8));
                                ui.end_row();
                            });
                        if *s != old {
                            match geometry::edit_sector(&mut self.config, self.selected, edited) {
                                Ok(geometry_changed) => {
                                    if geometry_changed && self.selected < 2 {
                                        self.last_wing = self.selected;
                                    }
                                    changed = true;
                                }
                                Err(e) => self.status = format!("{e:#}"),
                            }
                        }
                        if let Some(snapshot) = &self.latest {
                            let p = [
                                &snapshot.measurement.left,
                                &snapshot.measurement.right,
                                &snapshot.measurement.head,
                                &snapshot.measurement.abdomen,
                            ][self.selected];
                            ui.small(format!(
                                "Peak {:.5} · selected {:.5} · coverage {:.0}%",
                                p.peak_gradient,
                                p.strength,
                                p.coverage * 100.0
                            ));
                        }
                    });
                ui.separator();
                egui::CollapsingHeader::new("View & appearance").show(ui, |ui| {
                    let mut prefs_changed = false;
                    egui::ComboBox::from_label("Appearance")
                        .selected_text(self.view_prefs.theme.label())
                        .show_ui(ui, |ui| {
                            for mode in [ThemeMode::Dark, ThemeMode::Light, ThemeMode::System] {
                                prefs_changed |= ui
                                    .selectable_value(&mut self.view_prefs.theme, mode, mode.label())
                                    .changed();
                            }
                        });
                    prefs_changed |= ui
                        .checkbox(&mut self.view_prefs.show_overlays, "Show tracking overlays (O)")
                        .changed();
                    prefs_changed |= ui
                        .checkbox(&mut self.view_prefs.show_radians, "Also show radians in readout")
                        .changed();
                    prefs_changed |= ui
                        .checkbox(
                            &mut self.view_prefs.show_magnifier,
                            "Pin 4× precision loupe (or hold Shift)",
                        )
                        .changed();
                    if prefs_changed {
                        save_view_prefs(&self.path, &self.view_prefs);
                    }
                    ui.small("View settings save to a sidecar and never alter your .toml config.");
                });
                egui::CollapsingHeader::new("Camera / input").show(ui, |ui| {
                    if !self.cameras_auto_queried && self.autosaver.is_some() {
                        self.spawn_camera_query();
                    }
                    self.source_controls(ui);
                });
                egui::CollapsingHeader::new("Instance / output").show(ui, |ui| {
                    let o = &self.overrides;
                    let (label_free, zmq_free, udp_free) = (
                        o.label.is_none(),
                        o.zmq_port.is_none(),
                        o.udp_port.is_none() && o.udp_target.is_none(),
                    );
                    if !(label_free && zmq_free && udp_free) {
                        ui.small(
                            "Greyed fields are set for this run by the rig launcher or command line.",
                        );
                    }
                    ui.label("Instance label");
                    self.dirty |= ui
                        .add_enabled(
                            label_free,
                            egui::TextEdit::singleline(&mut self.config.instance),
                        )
                        .changed();
                    self.dirty |= ui
                        .add_enabled(
                            zmq_free,
                            egui::Checkbox::new(
                                &mut self.config.output.zmq_enabled,
                                "ZMQ · Kinefly bridge format",
                            ),
                        )
                        .changed();
                    ui.label("ZMQ publisher bind");
                    self.dirty |= ui
                        .add_enabled(
                            zmq_free,
                            egui::TextEdit::singleline(&mut self.config.output.zmq_bind),
                        )
                        .changed();
                    self.dirty |= ui
                        .add_enabled(
                            udp_free,
                            egui::Checkbox::new(
                                &mut self.config.output.enabled,
                                "UDP · full measurement JSON",
                            ),
                        )
                        .changed();
                    ui.label("Unique sender bind");
                    self.dirty |= ui
                        .add_enabled(
                            udp_free,
                            egui::TextEdit::singleline(&mut self.config.output.bind),
                        )
                        .changed();
                    ui.label("Receiver target");
                    self.dirty |= ui
                        .add_enabled(
                            udp_free,
                            egui::TextEdit::singleline(&mut self.config.output.target),
                        )
                        .changed();
                    ui.label("JSONL recording (empty = off)");
                    self.dirty |= ui
                        .text_edit_singleline(&mut self.config.output.jsonl_path)
                        .changed();
                    ui.small("Restart to apply source, instance or output changes.");
                });
                egui::CollapsingHeader::new("Video / saved state").show(ui, |ui| {
                    self.dirty |= ui
                        .checkbox(
                            &mut self.config.autosave,
                            "Automatically save configuration",
                        )
                        .changed();
                    ui.small(
                        "Marker edits are saved after 300 ms idle and on close. The saved background reloads automatically.",
                    );
                    ui.label("Recording directory");
                    changed |= ui
                        .text_edit_singleline(&mut self.config.recording.directory)
                        .changed();
                    egui::ComboBox::from_label("Video format")
                        .selected_text(self.config.recording.format.label())
                        .show_ui(ui, |ui| {
                            for format in [VideoFormat::Mjpeg, VideoFormat::Png, VideoFormat::Raw] {
                                changed |= ui
                                    .selectable_value(
                                        &mut self.config.recording.format,
                                        format,
                                        format.label(),
                                    )
                                    .changed();
                            }
                        });
                    if self.config.recording.format == VideoFormat::Mjpeg {
                        ui.horizontal(|ui| {
                            ui.label("Quality");
                            changed |= ui
                                .add(egui::Slider::new(&mut self.config.recording.quality, 50..=100))
                                .changed();
                        });
                    }
                    ui.horizontal(|ui| {
                        ui.label("Queue frames");
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut self.config.recording.queue_frames)
                                    .range(1..=256),
                            )
                            .changed();
                    });
                    ui.horizontal(|ui| {
                        ui.label("Segment MiB");
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut self.config.recording.segment_mb)
                                    .range(16..=1900),
                            )
                            .changed();
                    });
                    ui.small(
                        "Grayscale AVI. MJPEG is 10–20× smaller than raw and plays in VLC and in Rekkefly; PNG and raw are bit-exact. Applies to the next recording. A full queue stops recording visibly.",
                    );
                    if let Some(path) = &state.recording.directory {
                        ui.small(path.display().to_string());
                    }
                });
                egui::CollapsingHeader::new("Sampling").show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Angular bins");
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut self.config.tracking.angle_bins)
                                    .range(16..=2048),
                            )
                            .changed();
                    });
                    ui.horizontal(|ui| {
                        ui.label("Radial samples");
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut self.config.tracking.radial_samples)
                                    .range(4..=1024),
                            )
                            .changed();
                    });
                    ui.horizontal(|ui| {
                        ui.label("Preview FPS");
                        changed |= ui
                            .add(egui::DragValue::new(&mut self.config.preview_fps).range(1..=120))
                            .changed();
                    });
                });
                ui.separator();
                ui.small(format!("Config: {}", self.path.display()));
                if let Some(server) = &self.http_control {
                    ui.small(format!("Live MCP: {}", server.receipt().url));
                }
                ui.small(format!(
                    "{} frames · {} local UDP drops",
                    state.frames, state.udp_dropped
                ));
            });
        if changed {
            if !ui.input(|i| i.pointer.any_down()) && self.config != before {
                self.push_undo(before);
            }
            self.apply();
        }
    }

    fn camera_view(&mut self, ui: &mut egui::Ui, state: &State) {
        let available = ui.available_size();
        if available.x < 1.0 || available.y < 1.0 {
            return;
        }
        let (container, _) = ui.allocate_exact_size(available, egui::Sense::hover());
        ui.painter()
            .rect_filled(container, 8.0, Color32::from_rgb(8, 12, 18));
        let (w, h, _) = self.config.source.dimensions();
        let scale = (available.x / w as f32).min(available.y / h as f32);
        let rect = Rect::from_center_size(
            container.center(),
            Vec2::new(w as f32 * scale, h as f32 * scale),
        );
        let running = self.engine.as_ref().is_some_and(|e| !e.is_finished());
        let Some(texture) = &self.texture else {
            let response = ui.interact(
                container,
                ui.id().with("empty_camera_canvas"),
                egui::Sense::click(),
            );
            response.context_menu(|ui| {
                self.populate_quick_menu(ui, state, running);
            });
            let message = self
                .engine
                .as_ref()
                .map(Engine::state)
                .and_then(|s| s.error)
                .unwrap_or_else(|| {
                    if self.status.is_empty() {
                        "Opening camera…\n\nAllow camera access if your OS asks.\nSettings → Camera / input to select a device or demo.".into()
                    } else {
                        self.status.clone()
                    }
                });
            ui.put(
                Rect::from_center_size(rect.center(), Vec2::new(rect.width().min(650.0), 140.0)),
                egui::Label::new(egui::RichText::new(message).color(Color32::from_gray(210)))
                    .wrap(),
            );
            self.loupe_active = false;
            return;
        };

        let texture_id = texture.id();
        ui.painter().image(
            texture_id,
            rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        let map = |p: Point| Pos2::new(rect.min.x + p.x * scale, rect.min.y + p.y * scale);
        let response = ui.interact(
            rect,
            ui.id().with("camera_canvas"),
            egui::Sense::click_and_drag(),
        );
        response.context_menu(|ui| {
            self.populate_quick_menu(ui, state, running);
        });

        let painter = ui.painter_at(rect);
        let points = if self.view_prefs.show_overlays {
            handles(&self.config)
        } else {
            Vec::new()
        };

        if self.view_prefs.show_overlays {
            // Body axis with subtle dark halo for contrast over bright specimens.
            painter.line_segment(
                [map(self.config.head), map(self.config.tail)],
                Stroke::new(2.4, HALO),
            );
            painter.line_segment(
                [map(self.config.head), map(self.config.tail)],
                Stroke::new(1.0, Color32::from_white_alpha(150)),
            );

            for (i, s) in self
                .config
                .sectors()
                .into_iter()
                .enumerate()
                .filter(|(_, s)| s.enabled)
            {
                let mut inner = Vec::new();
                let mut outer = Vec::new();
                for j in 0..=96 {
                    let a = (s.start_deg + s.span_deg * j as f32 / 96.0).to_radians();
                    inner.push(map(s.hinge.at(s.inner_radius, a)));
                    outer.push(map(s.hinge.at(s.outer_radius, a)));
                }
                let stroke = Stroke::new(1.0_f32, COLORS[i].gamma_multiply(0.88));
                painter.line_segment([inner[0], outer[0]], stroke);
                painter.line_segment([inner[96], outer[96]], stroke);
                painter.add(egui::Shape::line(inner, stroke));
                painter.add(egui::Shape::line(outer, stroke));

                if let Some(snapshot) = &self.latest {
                    let part = [
                        &snapshot.measurement.left,
                        &snapshot.measurement.right,
                        &snapshot.measurement.head,
                        &snapshot.measurement.abdomen,
                    ][i];
                    let reach = s.outer_radius * 1.06;
                    for &a in part.image_angles.iter().rev() {
                        let primary = part.image_angle_rad.is_some_and(|v| (v - a).abs() < 1e-5);
                        let edge_width = if primary { 1.8_f32 } else { 1.0_f32 };
                        let seg = [map(s.hinge), map(s.hinge.at(reach, a))];
                        painter.line_segment(seg, Stroke::new(edge_width + 2.0, HALO));
                        painter.line_segment(
                            seg,
                            Stroke::new(
                                edge_width,
                                if primary {
                                    COLORS[i]
                                } else {
                                    COLORS[i].gamma_multiply(0.5)
                                },
                            ),
                        );
                    }
                }

                // Wing hinge L / R labels for instant orientation & color-vision accessibility.
                if i < 2 && scale * s.outer_radius >= 24.0 {
                    let tag = if i == 0 { "L" } else { "R" };
                    let hpos = map(s.hinge) + Vec2::new(if i == 0 { -13.0 } else { 7.0 }, -13.0);
                    painter.text(
                        hpos + Vec2::new(1.0, 1.0),
                        egui::Align2::LEFT_TOP,
                        tag,
                        FontId::monospace(11.0),
                        HALO,
                    );
                    painter.text(
                        hpos,
                        egui::Align2::LEFT_TOP,
                        tag,
                        FontId::monospace(11.0),
                        COLORS[i],
                    );
                }
            }
        }

        let hovered = response.hover_pos().and_then(|pointer| {
            points
                .iter()
                .filter(|(_, p, _)| map(*p).distance(pointer) <= 13.0)
                .min_by(|a, b| {
                    map(a.1)
                        .distance(pointer)
                        .total_cmp(&map(b.1).distance(pointer))
                })
                .map(|v| v.0)
        });
        self.hovered_handle = hovered;

        for (handle, p, color) in &points {
            let active = hovered == Some(*handle) || self.drag.map(|d| d.handle) == Some(*handle);
            let r = if active { 4.8 } else { 3.3 };
            painter.circle_filled(map(*p), r + 1.5, HALO);
            painter.circle_filled(map(*p), r, *color);
            if active {
                painter.circle_stroke(map(*p), 7.8, Stroke::new(1.0_f32, *color));
            }
        }
        if let Some(handle) = hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
            response.clone().on_hover_text(handle.label());
        }

        // Capture the press itself, before egui's drag threshold. OS events may
        // contain a complete fast drag in one frame, clearing press_origin.
        let press = ui.input(|i| {
            i.events.iter().find_map(|event| match event {
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    ..
                } => Some(*pos),
                _ => None,
            })
        });
        if self.view_prefs.show_overlays
            && let Some(pointer) = press
            && rect.contains(pointer)
            && ui.ctx().layer_id_at(pointer) == Some(response.layer_id)
        {
            self.drag = points
                .iter()
                .filter(|(_, p, _)| map(*p).distance(pointer) <= 15.0)
                .min_by(|a, b| {
                    map(a.1)
                        .distance(pointer)
                        .total_cmp(&map(b.1).distance(pointer))
                })
                .map(|v| Drag {
                    handle: v.0,
                    offset: Point {
                        x: v.1.x - (pointer.x - rect.min.x) / scale,
                        y: v.1.y - (pointer.y - rect.min.y) / scale,
                    },
                });
            if let Some(d) = self.drag {
                self.drag_start_config = Some(self.config.clone());
                self.last_handle = Some(d.handle);
                if let Some(part) = sector_of_handle(d.handle) {
                    self.selected = part;
                    if part < 2 {
                        self.last_wing = part;
                    }
                }
            }
        }

        let (down, released, pointer, shift_held) = ui.input(|i| {
            (
                i.pointer.primary_down(),
                i.pointer.primary_released(),
                i.pointer.latest_pos(),
                i.modifiers.shift,
            )
        });
        if (down || released)
            && let (Some(drag), Some(pointer)) = (self.drag, pointer)
        {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            let before = self.config.clone();
            match move_handle(
                &mut self.config,
                drag.handle,
                Point {
                    x: (pointer.x - rect.min.x) / scale + drag.offset.x,
                    y: (pointer.y - rect.min.y) / scale + drag.offset.y,
                },
            ) {
                Ok(()) if self.config != before => {
                    if let Some(part) = sector_of_handle(drag.handle) {
                        self.selected = part;
                        if part < 2 {
                            self.last_wing = part;
                        }
                    }
                    self.status.clear();
                    self.apply();
                }
                Ok(()) => {}
                Err(e) => self.status = format!("{e:#}"),
            }
        }
        let active_drag_handle = self.drag.map(|d| d.handle);
        if released || !down {
            if let Some(start_cfg) = self.drag_start_config.take()
                && self.config != start_cfg
            {
                self.push_undo(start_cfg);
            }
            self.drag = None;
        }

        if self.view_prefs.show_overlays {
            self.overlay_readouts(&painter, rect);
        }

        // 4x nearest-pixel precision magnifier loupe while dragging Hinge/Head/Tail,
        // holding Shift over the canvas, or when pinned in View preferences.
        let loupe_target =
            if let Some(handle) = active_drag_handle.filter(|h| is_precision_handle(*h)) {
                handles(&self.config)
                    .into_iter()
                    .find(|(h, _, _)| *h == handle)
                    .map(|(_, p, _)| (p, handle_short_name(handle)))
            } else if (shift_held || self.view_prefs.show_magnifier)
                && let Some(pos) = pointer.filter(|p| rect.contains(*p))
            {
                if let Some(handle) = hovered {
                    handles(&self.config)
                        .into_iter()
                        .find(|(h, _, _)| *h == handle)
                        .map(|(_, p, _)| (p, handle_short_name(handle)))
                } else {
                    Some((
                        Point {
                            x: ((pos.x - rect.min.x) / scale).clamp(0.0, w as f32 - 1.0),
                            y: ((pos.y - rect.min.y) / scale).clamp(0.0, h as f32 - 1.0),
                        },
                        "Cursor",
                    ))
                }
            } else if self.view_prefs.show_magnifier {
                let handle = self
                    .last_handle
                    .unwrap_or(Handle::Hinge(self.selected.min(1)));
                handles(&self.config)
                    .into_iter()
                    .find(|(h, _, _)| *h == handle)
                    .map(|(_, p, _)| (p, handle_short_name(handle)))
            } else {
                None
            };

        if let Some((target, label)) = loupe_target {
            self.render_precision_loupe(ui.ctx(), &painter, rect, target, label);
        } else {
            self.loupe_active = false;
        }
    }

    fn render_precision_loupe(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        rect: Rect,
        target: Point,
        label: &str,
    ) {
        let side = 160.0_f32.min((rect.width() * 0.45).min(rect.height() * 0.45));
        if side < 64.0 {
            self.loupe_active = false;
            return;
        }
        self.loupe_active = true;
        let patch_px = ((side / 4.0).round() as i32).max(16);
        let half = patch_px / 2;
        let (fw, fh, _) = self.config.source.dimensions();
        let cx = target.x.floor() as i32;
        let cy = target.y.floor() as i32;
        let inverted = !self.config.tracking.dark_on_light && !self.show_difference;

        let mut pixels = Vec::with_capacity((patch_px * patch_px) as usize);
        let source_frame = self.latest.as_ref().map(|s| {
            if self.show_difference {
                s.foreground.as_ref().unwrap_or(&s.frame).as_ref()
            } else {
                s.frame.as_ref()
            }
        });
        for dy in -half..(patch_px - half) {
            for dx in -half..(patch_px - half) {
                let sx = cx + dx;
                let sy = cy + dy;
                let luma = if let Some(frame) = source_frame {
                    if sx >= 0 && sy >= 0 && (sx as u32) < frame.width && (sy as u32) < frame.height
                    {
                        let v = frame.pixels[sy as usize * frame.width as usize + sx as usize];
                        if inverted { 255 - v } else { v }
                    } else {
                        18
                    }
                } else if sx >= 0 && sy >= 0 && (sx as u32) < fw && (sy as u32) < fh {
                    110
                } else {
                    18
                };
                pixels.push(luma);
            }
        }
        let img = egui::ColorImage::from_gray([patch_px as usize, patch_px as usize], &pixels);
        if let Some(tex) = &mut self.loupe_texture {
            tex.set(img, egui::TextureOptions::NEAREST);
        } else {
            self.loupe_texture =
                Some(ctx.load_texture("loupe_4x", img, egui::TextureOptions::NEAREST));
        }

        // Place inset in the opposite corner from the pointer/target so it never occludes the work.
        let target_screen = Pos2::new(
            rect.min.x + target.x / fw.max(1) as f32 * rect.width(),
            rect.min.y + target.y / fh.max(1) as f32 * rect.height(),
        );
        let left = if target_screen.x < rect.center().x {
            rect.right() - side - 10.0
        } else {
            rect.left() + 10.0
        };
        let top = if target_screen.y < rect.center().y && left > rect.left() + 20.0 {
            rect.bottom() - side - 26.0
        } else {
            rect.top() + 10.0
        };
        let box_rect = Rect::from_min_size(Pos2::new(left, top), Vec2::new(side, side));
        let caption_rect = Rect::from_min_size(
            Pos2::new(box_rect.left(), box_rect.bottom()),
            Vec2::new(side, 18.0),
        );
        painter.rect_filled(
            box_rect.union(caption_rect).expand(2.0),
            5.0,
            Color32::from_rgba_unmultiplied(10, 14, 20, 235),
        );
        if let Some(tex) = &self.loupe_texture {
            painter.image(
                tex.id(),
                box_rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        let zoom = side / patch_px as f32;
        let cross_x = box_rect.min.x + (target.x - (cx - half) as f32) * zoom;
        let cross_y = box_rect.min.y + (target.y - (cy - half) as f32) * zoom;
        let cross = Pos2::new(
            cross_x.clamp(box_rect.left(), box_rect.right()),
            cross_y.clamp(box_rect.top(), box_rect.bottom()),
        );
        painter.line_segment(
            [
                Pos2::new(box_rect.left(), cross.y),
                Pos2::new(box_rect.right(), cross.y),
            ],
            Stroke::new(1.0, ACCENT.gamma_multiply(0.8)),
        );
        painter.line_segment(
            [
                Pos2::new(cross.x, box_rect.top()),
                Pos2::new(cross.x, box_rect.bottom()),
            ],
            Stroke::new(1.0, ACCENT.gamma_multiply(0.8)),
        );
        painter.rect_stroke(
            box_rect,
            3.0,
            Stroke::new(1.2, ACCENT),
            egui::StrokeKind::Outside,
        );
        painter.text(
            caption_rect.min + Vec2::new(5.0, 2.0),
            egui::Align2::LEFT_TOP,
            format!("{label} {:.1}, {:.1} · 4×", target.x, target.y),
            FontId::monospace(10.0),
            Color32::from_gray(225),
        );
    }

    fn overlay_readouts(&self, painter: &egui::Painter, rect: Rect) {
        let Some(snapshot) = &self.latest else {
            return;
        };
        let m = &snapshot.measurement;
        let states = [&m.left, &m.right, &m.head, &m.abdomen];
        let fmt_angle = |rad: Option<f32>, empty: &str| match rad {
            Some(a) if self.view_prefs.show_radians => {
                format!("{:+5.1}° ({:+.3} rad)", a.to_degrees(), a)
            }
            Some(a) => format!("{:+5.1}°", a.to_degrees()),
            None => empty.into(),
        };
        let mut lines = Vec::new();
        for (i, label) in ["L", "R", "H", "A"].into_iter().enumerate() {
            if self.config.sectors()[i].enabled {
                lines.push((
                    format!("{label}: {}", fmt_angle(states[i].angle_rad, "— no edge")),
                    COLORS[i],
                ));
            }
        }
        if self.config.tracking.left.enabled && self.config.tracking.right.enabled {
            lines.push((
                format!("L−R: {}", fmt_angle(m.left_minus_right_rad, "—")),
                Color32::from_gray(225),
            ));
        }
        if lines.is_empty() {
            return;
        }
        let panel_w = if self.view_prefs.show_radians {
            214.0
        } else {
            128.0
        };
        let height = lines.len() as f32 * 16.0 + 10.0;
        if rect.height() < height + 12.0 || rect.width() < panel_w + 16.0 {
            return;
        }
        let panel = Rect::from_min_size(
            Pos2::new(rect.left() + 10.0, rect.bottom() - height - 10.0),
            Vec2::new(panel_w, height),
        );
        painter.rect_filled(panel, 5.0, Color32::from_black_alpha(165));
        for (i, (text, color)) in lines.into_iter().enumerate() {
            painter.text(
                panel.min + Vec2::new(8.0, 5.0 + i as f32 * 16.0),
                egui::Align2::LEFT_TOP,
                text,
                FontId::monospace(12.0),
                color,
            );
        }
    }

    fn source_controls(&mut self, ui: &mut egui::Ui) {
        if self.overrides.source.is_some() {
            ui.small(format!(
                "This run uses a temporary source: {}. Your saved source is unchanged.",
                self.overrides.note.as_deref().unwrap_or("set at launch")
            ));
            ui.horizontal_wrapped(|ui| {
                if ui.button("Back to saved source").clicked() {
                    self.use_source(None, None);
                }
                if ui
                    .button("Save as this config's source")
                    .on_hover_text("Make this source permanent for this config")
                    .clicked()
                {
                    self.saved.source = self.config.source.clone();
                    self.overrides.source = None;
                    self.overrides.note = None;
                    self.dirty = true;
                    self.last_autosave.source = SourceConfig::Demo {
                        width: 0,
                        height: 0,
                        fps: 0,
                        beat_hz: 0.0,
                    };
                }
            });
            return;
        }
        let (mut w, mut h, mut fps) = self.config.source.dimensions();
        let mut kind = match self.config.source {
            SourceConfig::Demo { .. } => 0,
            SourceConfig::Camera { .. } => 1,
            SourceConfig::Video { .. } => 2,
            SourceConfig::Network { .. } => 3,
        };
        let old_kind = kind;
        egui::ComboBox::from_id_salt("source_kind")
            .selected_text(self.config.source.label())
            .show_ui(ui, |ui| {
                for (i, name) in [
                    "Simulated fly",
                    "USB camera",
                    "Video file",
                    "Network stream (FFmpeg)",
                ]
                .into_iter()
                .enumerate()
                {
                    ui.selectable_value(&mut kind, i, name);
                }
            });
        if old_kind != kind {
            self.config.source = match kind {
                1 => SourceConfig::Camera {
                    device: "auto".into(),
                    width: w,
                    height: h,
                    fps: 30,
                },
                2 => SourceConfig::Video {
                    path: String::new(),
                    width: w,
                    height: h,
                    fps: 30,
                    repeat: true,
                    realtime: true,
                },
                3 => SourceConfig::Network {
                    url: String::new(),
                    width: w,
                    height: h,
                    fps: 30,
                },
                _ => SourceConfig::Demo {
                    width: w,
                    height: h,
                    fps: 60,
                    beat_hz: 0.8,
                },
            };
            self.dirty = true;
            fps = self.config.source.dimensions().2;
        }
        match &mut self.config.source {
            SourceConfig::Camera { device, .. } => {
                ui.label(
                    "Camera: auto, a hardware ID, a number from the list below, a device path or part of its name",
                );
                self.dirty |= ui.text_edit_singleline(device).changed();
            }
            SourceConfig::Video {
                path,
                repeat,
                realtime,
                ..
            } => {
                ui.label("Video path (relative to config). Tip: drop a video file on the window.");
                self.dirty |= ui.text_edit_singleline(path).changed();
                self.dirty |= ui.checkbox(repeat, "Loop video").changed();
                self.dirty |= ui
                    .checkbox(realtime, "Play at recorded speed")
                    .on_hover_text(
                        "Off: process every frame as fast as possible (offline analysis)",
                    )
                    .changed();
            }
            SourceConfig::Network { url, .. } => {
                ui.label("Stream URL");
                self.dirty |= ui.text_edit_singleline(url).changed();
            }
            SourceConfig::Demo { beat_hz, .. } => {
                ui.horizontal(|ui| {
                    ui.label("Demo motion Hz");
                    self.dirty |= ui
                        .add(egui::DragValue::new(beat_hz).range(0.1..=200.0))
                        .changed();
                });
            }
        }
        let mut dimensions_changed = false;
        ui.horizontal(|ui| {
            ui.label("W / H");
            dimensions_changed |= ui
                .add(egui::DragValue::new(&mut w).range(32..=8192))
                .changed();
            dimensions_changed |= ui
                .add(egui::DragValue::new(&mut h).range(32..=8192))
                .changed();
        });
        ui.horizontal(|ui| {
            ui.label("Requested fps");
            dimensions_changed |= ui
                .add(egui::DragValue::new(&mut fps).range(1..=10000))
                .changed();
        });
        if dimensions_changed {
            match &mut self.config.source {
                SourceConfig::Demo {
                    width,
                    height,
                    fps: f,
                    ..
                }
                | SourceConfig::Camera {
                    width,
                    height,
                    fps: f,
                    ..
                }
                | SourceConfig::Video {
                    width,
                    height,
                    fps: f,
                    ..
                }
                | SourceConfig::Network {
                    width,
                    height,
                    fps: f,
                    ..
                } => {
                    *width = w;
                    *height = h;
                    *f = fps;
                }
            }
            self.dirty = true;
        }
        if ui
            .add_enabled(
                self.camera_query.is_none(),
                egui::Button::new("List camera devices"),
            )
            .clicked()
        {
            self.spawn_camera_query();
        }
        let mut chosen = None;
        for c in &self.cameras {
            if ui
                .small_button(c.to_string())
                .on_hover_text("Use this camera (then Restart acquisition)")
                .clicked()
            {
                chosen = Some(c.preferred_selector());
            }
        }
        if let Some(selector) = chosen
            && let SourceConfig::Camera { device, .. } = &mut self.config.source
        {
            *device = selector;
            self.dirty = true;
        }
        ui.small(
            "Restart to apply camera changes. Coordinates are image pixels; re-position regions if resolution changes.",
        );
    }

    /// Switch this run to another source without touching the saved config.
    fn use_source(&mut self, source: Option<SourceConfig>, note: Option<String>) {
        // Source edits made in Settings are already saved; remember them so a
        // temporary source never writes an older one back.
        if self.overrides.source.is_none() {
            self.saved.source = self.config.source.clone();
        }
        self.overrides.source = source;
        self.overrides.note = note;
        self.config.source = self
            .overrides
            .source
            .clone()
            .unwrap_or_else(|| self.saved.source.clone());
        self.request_restart();
    }

    fn dropped_files(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
        if let Some(path) = dropped {
            let (width, height, fps) = self.config.source.dimensions();
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            self.use_source(
                Some(SourceConfig::Video {
                    path: path.to_string_lossy().into_owned(),
                    width,
                    height,
                    fps,
                    repeat: true,
                    realtime: true,
                }),
                Some(format!("Tracking {name} (dropped)")),
            );
        }
    }

    /// Start another window for the next free rig config.
    fn new_window(&mut self) {
        match std::env::current_exe().and_then(|exe| {
            std::process::Command::new(exe)
                .stdin(std::process::Stdio::null())
                .spawn()
        }) {
            Ok(_) => self.status = "Opening another window for the next rig…".into(),
            Err(e) => self.status = format!("New window: {e}"),
        }
    }

    fn banner(&mut self, ui: &mut egui::Ui, state: &State) {
        let (text, detail, color) = if let Some(reason) = &state.fallback {
            let text = if state.source == "Simulated fly" {
                "No camera · simulated fly"
            } else if state.example.is_some() {
                "No camera · sample markers are temporary"
            } else {
                "No camera · sample video"
            };
            (text, reason.as_str(), WARNING)
        } else if let Some(note) = &self.overrides.note {
            ("Temporary source", note.as_str(), ACCENT)
        } else {
            return;
        };
        let fill = self.panel_fill(ui);
        let muted = self.muted_color(ui);
        let concise = concise_reason(detail, 72);
        let show_inline_reason = ui.available_width() >= 560.0 && !concise.is_empty();
        let (retry, restore) = egui::Frame::new()
            .fill(fill)
            .inner_margin(egui::Margin::symmetric(12, 5))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(color, text).on_hover_text(detail);
                    if show_inline_reason {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!("({concise})"))
                                    .small()
                                    .color(muted),
                            )
                            .truncate(),
                        )
                        .on_hover_text(detail);
                    }
                    let retry =
                        state.fallback.is_some() && ui.small_button("Retry camera").clicked();
                    let restore = self.overrides.source.is_some()
                        && ui.small_button("Back to saved source").clicked();
                    (retry, restore)
                })
                .inner
            })
            .inner;
        if retry {
            self.request_restart();
        }
        if restore {
            self.use_source(None, None);
        }
    }

    fn plots(&mut self, ui: &mut egui::Ui, plot_height: f32) {
        let muted = self.muted_color(ui);
        let small = |ui: &egui::Ui, rect: Rect, at: Pos2, text: &str, color: Color32| {
            ui.painter().text(
                at.clamp(rect.min, rect.max),
                egui::Align2::LEFT_TOP,
                text,
                FontId::proportional(10.5),
                color,
            );
        };
        let difference = Color32::from_gray(230);
        ui.columns(2, |columns| {
            let ui = &mut columns[0];
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Wing angles · last 8 s")
                        .size(12.0)
                        .strong(),
                );
                for (label, color) in [("L", COLORS[0]), ("R", COLORS[1]), ("L−R", difference)] {
                    ui.label(egui::RichText::new(label).size(11.0).color(color));
                }
            });
            let (rect, _) = ui.allocate_exact_size(
                Vec2::new(ui.available_width(), plot_height),
                egui::Sense::hover(),
            );
            plot_grid(ui.painter(), rect);
            for (text, frac) in [("+90°", 0.0), ("0°", 0.5), ("−90°", 1.0)] {
                small(
                    ui,
                    rect,
                    Pos2::new(rect.min.x + 4.0, rect.min.y + frac * (rect.height() - 14.0)),
                    text,
                    Color32::from_gray(120),
                );
            }
            if let Some(&(time, _, _)) = self.history.back() {
                let y = |v: f32| {
                    (rect.center().y - v.to_degrees() / 90.0 * rect.height() / 2.0)
                        .clamp(rect.min.y, rect.max.y)
                };
                let x = |t: f32| rect.max.x - (time - t) / 8.0 * rect.width();
                type SeriesFn = fn(Option<f32>, Option<f32>) -> Option<f32>;
                let series: [(Color32, f32, SeriesFn); 3] = [
                    (COLORS[0].gamma_multiply(0.65), 1.1, |l, _| l),
                    (COLORS[1].gamma_multiply(0.65), 1.1, |_, r| r),
                    (difference, 2.0, |l, r| l.zip(r).map(|(l, r)| l - r)),
                ];
                for (color, width, value) in series {
                    let mut segment = Vec::new();
                    for &(t, l, r) in &self.history {
                        if time - t > 8.0 {
                            continue;
                        }
                        if let Some(v) = value(l, r) {
                            segment.push(Pos2::new(x(t), y(v)));
                        } else if segment.len() > 1 {
                            ui.painter().add(egui::Shape::line(
                                std::mem::take(&mut segment),
                                Stroke::new(width, color),
                            ));
                        } else {
                            segment.clear();
                        }
                    }
                    if segment.len() > 1 {
                        ui.painter()
                            .add(egui::Shape::line(segment, Stroke::new(width, color)));
                    }
                }
            }

            let ui = &mut columns[1];
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("{} · profile", NAMES[self.selected]))
                            .size(12.0)
                            .strong(),
                    )
                    .truncate(),
                )
                .on_hover_text(
                    "Thin trace: raw intensity. Bold trace: robust profile after thin features are removed.",
                );
                for (i, short) in ["L", "R", "H", "A"].into_iter().enumerate() {
                    if ui
                        .selectable_label(
                            self.selected == i,
                            egui::RichText::new(short).size(10.5).color(COLORS[i]),
                        )
                        .clicked()
                    {
                        self.selected = i;
                    }
                }
            });
            let (rect, _) = ui.allocate_exact_size(
                Vec2::new(ui.available_width(), plot_height),
                egui::Sense::hover(),
            );
            plot_grid(ui.painter(), rect);
            let s = self.config.sectors()[self.selected].clone();
            // X-axis sector angle ticks (start, mid, end degrees).
            let end_deg = s.start_deg + s.span_deg;
            let mid_deg = s.start_deg + s.span_deg * 0.5;
            if rect.width() >= 140.0 && rect.height() >= 36.0 {
                let tick_y = (rect.max.y - 13.0).max(rect.min.y);
                small(
                    ui,
                    rect,
                    Pos2::new(rect.min.x + 3.0, tick_y),
                    &format!("{:.0}°", s.start_deg),
                    Color32::from_gray(115),
                );
                small(
                    ui,
                    rect,
                    Pos2::new(rect.center().x - 14.0, tick_y),
                    &format!("{:.0}°", mid_deg),
                    Color32::from_gray(115),
                );
                small(
                    ui,
                    rect,
                    Pos2::new((rect.max.x - 36.0).max(rect.min.x), tick_y),
                    &format!("{:.0}°", end_deg),
                    Color32::from_gray(115),
                );
            }

            if let Some(snapshot) = &self.latest {
                let state = [
                    &snapshot.measurement.left,
                    &snapshot.measurement.right,
                    &snapshot.measurement.head,
                    &snapshot.measurement.abdomen,
                ][self.selected];
                let color = COLORS[self.selected];
                let curve = |values: &[f32], width: f32, color: Color32| {
                    if values.len() < 2 {
                        return;
                    }
                    let lo = values.iter().copied().fold(f32::INFINITY, f32::min);
                    let hi = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                    let range = (hi - lo).max(1e-4);
                    let n = values.len() - 1;
                    let points = values
                        .iter()
                        .enumerate()
                        .map(|(i, p)| {
                            Pos2::new(
                                rect.min.x + i as f32 / n as f32 * rect.width(),
                                rect.max.y - 14.0 - (p - lo) / range * (rect.height() - 18.0).max(4.0),
                            )
                        })
                        .collect();
                    ui.painter()
                        .add(egui::Shape::line(points, Stroke::new(width, color)));
                };
                if state.filtered.is_empty() {
                    curve(&state.profile, 1.5, color);
                } else {
                    curve(&state.profile, 1.0, color.gamma_multiply(0.45));
                    curve(&state.filtered, 2.2, color);
                }

                // Horizontal threshold guide relative to peak_gradient when threshold > 0.
                if s.threshold > 0.0 {
                    let denom = state.peak_gradient.max(s.threshold).max(1e-5);
                    let ratio = (s.threshold / denom).clamp(0.0, 1.0);
                    let thr_y =
                        rect.max.y - 14.0 - ratio * (rect.height() - 18.0).max(4.0);
                    ui.painter().line_segment(
                        [Pos2::new(rect.min.x, thr_y), Pos2::new(rect.max.x, thr_y)],
                        Stroke::new(0.9, WARNING.gamma_multiply(0.8)),
                    );
                    small(
                        ui,
                        rect,
                        Pos2::new((rect.max.x - 52.0).max(rect.min.x), (thr_y - 12.0).max(rect.min.y)),
                        &format!("thr {:.3}", s.threshold),
                        WARNING,
                    );
                }

                // Mark detected edges; the primary edge is brighter and labelled.
                for (&a, &relative) in state.image_angles.iter().zip(&state.angles_rad) {
                    let offset = crate::tracker::wrap_angle(a - s.start_deg.to_radians())
                        .rem_euclid(std::f32::consts::TAU);
                    let f = offset / s.span_deg.to_radians();
                    if (0.0..=1.0).contains(&f) {
                        let x = rect.min.x + f * rect.width();
                        let primary = state.image_angle_rad.is_some_and(|p| (p - a).abs() < 1e-5);
                        ui.painter().line_segment(
                            [Pos2::new(x, rect.min.y), Pos2::new(x, rect.max.y)],
                            Stroke::new(
                                1.1_f32,
                                Color32::from_white_alpha(if primary { 210 } else { 75 }),
                            ),
                        );
                        if primary {
                            small(
                                ui,
                                rect,
                                Pos2::new((x + 4.0).min(rect.right() - 42.0), rect.min.y + 3.0),
                                &format!("{:+.1}°", relative.to_degrees()),
                                Color32::from_gray(235),
                            );
                        }
                    }
                }
                ui.label(
                    egui::RichText::new(format!(
                        "Peak {:.5} · thr {:.4} · ROI {:.0}%",
                        state.peak_gradient,
                        s.threshold,
                        state.coverage * 100.0
                    ))
                    .size(11.5)
                    .color(muted),
                );
            }
        });
    }
}

fn handle_short_name(handle: Handle) -> &'static str {
    match handle {
        Handle::Head => "Head",
        Handle::Tail => "Tail",
        Handle::Body => "Body",
        Handle::Hinge(0) => "Hinge L",
        Handle::Hinge(1) => "Hinge R",
        Handle::Hinge(2) => "Hinge H",
        Handle::Hinge(_) => "Hinge A",
        Handle::Start(_) | Handle::End(_) => "Corner",
        Handle::Inner(_) => "Inner R",
        Handle::Outer(_) => "Outer R",
    }
}

fn concise_reason(text: &str, max_chars: usize) -> String {
    let first_line = text.lines().next().unwrap_or("").trim();
    if first_line.chars().count() <= max_chars {
        first_line.to_owned()
    } else {
        let truncated: String = first_line.chars().take(max_chars).collect();
        format!("{truncated}…")
    }
}

fn plot_grid(p: &egui::Painter, rect: Rect) {
    p.rect_filled(rect, 3.0, Color32::from_rgb(13, 18, 26));
    for j in 1..4 {
        let y = rect.min.y + rect.height() * j as f32 / 4.0;
        p.line_segment(
            [Pos2::new(rect.min.x, y), Pos2::new(rect.max.x, y)],
            Stroke::new(0.5_f32, Color32::from_gray(48)),
        );
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.restore_rig();
        if self.config.autosave
            && self.config != self.last_autosave
            && let Some(saver) = &self.autosaver
        {
            saver.submit(self.persistable());
        }
        // Finish accepted video frames and finalize AVI indexes before exit.
        if let Some(engine) = self.engine.take() {
            engine.wait();
        }
        self.autosaver.take();
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.applied_theme != Some(self.view_prefs.theme) {
            style_workspace(ctx, self.view_prefs.theme);
            self.applied_theme = Some(self.view_prefs.theme);
        }

        if let Some(mut mailbox) = self.control.take() {
            if let Err(error) = mailbox.poll(|command, args| self.control_command(command, args)) {
                self.status = error;
            }
            self.control = Some(mailbox);
            ctx.request_repaint_after(Duration::from_millis(40));
        }

        if let Some(server) = self.http_control.take() {
            server.update_identity(&self.config.instance, &self.path);
            server.poll(|command, args| self.execute_live_command(ctx, command, args));
            self.http_control = Some(server);
        }

        if self.shutdown.load(Ordering::Relaxed) {
            self.allow_close = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if ctx.input(|i| i.viewport().close_requested())
            && !self.config.autosave
            && self.dirty
            && !self.allow_close
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.confirm_close = true;
        }

        if let Some(saver) = &self.autosaver {
            for result in saver.results.try_iter() {
                match result {
                    Ok(saved) => {
                        if saved == self.persistable() {
                            self.dirty = false;
                            if self.status == "Saving configuration…" {
                                self.status = "Configuration saved".into();
                            }
                        }
                    }
                    Err(error) => self.status = error,
                }
            }
        }
        if let Some(query) = &self.camera_query
            && let Ok(result) = query.try_recv()
        {
            match result {
                Ok(cameras) => self.cameras = cameras,
                Err(e) => self.status = e,
            }
            self.camera_query = None;
        }
        if self.restart_pending && self.engine.as_ref().is_none_or(|e| e.is_finished()) {
            self.engine.take();
            self.restart_pending = false;
            self.start();
        }
        // Keep shutdown and worker notifications responsive when a window is hidden.
        ctx.request_repaint_after(Duration::from_secs_f64(
            1.0 / self.config.preview_fps as f64,
        ));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_shortcuts(&ctx);
        let state = self.engine.as_ref().map(Engine::state).unwrap_or_default();
        self.observe(&ctx, &state);
        self.workspace(ui, &state);
        self.unsaved_close_modal(&ctx);
        self.after_ui(&ctx);
    }
}

impl App {
    fn workspace(&mut self, ui: &mut egui::Ui, state: &State) {
        let screen_rect = ui.max_rect();
        let ws_fill = self.workspace_fill(ui);
        let surf_fill = self.panel_fill(ui);
        ui.painter().rect_filled(screen_rect, 0.0, ws_fill);

        self.toolbar(ui, state);
        self.banner(ui, state);
        if screen_rect.height() >= 175.0 {
            self.status_bar(ui, state);
        }

        let dock_settings = self.show_settings && ui.available_width() >= 860.0;
        if dock_settings {
            egui::Panel::right("settings")
                .resizable(false)
                .exact_size(352.0)
                .frame(
                    egui::Frame::new()
                        .fill(surf_fill)
                        .inner_margin(egui::Margin::same(14)),
                )
                .show(ui, |ui| self.settings(ui, state));
        }

        let floating_settings = self.show_settings && !dock_settings;
        if self.show_diagnostics && ui.available_height() >= 210.0 {
            let plot_height = (ui.available_height() * 0.28).clamp(46.0, 110.0);
            egui::Panel::bottom("diagnostics")
                .exact_size(plot_height + 64.0)
                .frame(
                    egui::Frame::new()
                        .fill(surf_fill)
                        .inner_margin(egui::Margin::symmetric(12, 8)),
                )
                .show(ui, |ui| self.plots(ui, plot_height));
        }

        let pad = if screen_rect.width() < 480.0 || screen_rect.height() < 360.0 {
            6
        } else {
            14
        };
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(ws_fill)
                    .inner_margin(egui::Margin::same(pad)),
            )
            .show(ui, |ui| {
                let canvas_bounds = ui.max_rect();
                self.camera_view(ui, state);

                // Below 860 px width, render Settings in a compact draggable floating card
                // over the edge of the canvas so the live insect and markers remain visible!
                if floating_settings {
                    let win_w = (canvas_bounds.width() * 0.62)
                        .clamp(220.0, 324.0)
                        .min(canvas_bounds.width());
                    let win_h = canvas_bounds.height().max(96.0);
                    let base = Pos2::new(
                        (canvas_bounds.right() - win_w).max(canvas_bounds.left()),
                        canvas_bounds.top(),
                    );
                    let min_x = (base.x + self.floating_settings_offset.x).clamp(
                        canvas_bounds.left(),
                        (canvas_bounds.right() - win_w).max(canvas_bounds.left()),
                    );
                    let min_y = (base.y + self.floating_settings_offset.y).clamp(
                        canvas_bounds.top(),
                        (canvas_bounds.bottom() - 80.0).max(canvas_bounds.top()),
                    );
                    let overlay_rect = Rect::from_min_size(
                        Pos2::new(min_x, min_y),
                        Vec2::new(win_w, (canvas_bounds.bottom() - min_y).min(win_h).max(80.0)),
                    );
                    let layer_id = egui::LayerId::new(
                        egui::Order::Foreground,
                        egui::Id::new("floating_settings_layer"),
                    );
                    let mut close_clicked = false;
                    let mut drag_delta = Vec2::ZERO;
                    ui.scope_builder(
                        egui::UiBuilder::new()
                            .layer_id(layer_id)
                            .max_rect(overlay_rect),
                        |ui| {
                            ui.set_clip_rect(overlay_rect);
                            egui::Frame::new()
                                .fill(surf_fill)
                                .stroke(Stroke::new(1.0, BORDER))
                                .corner_radius(8)
                                .inner_margin(egui::Margin::same(10))
                                .show(ui, |ui| {
                                    ui.set_width((overlay_rect.width() - 22.0).max(120.0));
                                    ui.set_max_height((overlay_rect.height() - 22.0).max(60.0));
                                    let header = ui.horizontal(|ui| {
                                        let drag_resp = ui.interact(
                                            Rect::from_min_size(
                                                ui.cursor().min,
                                                Vec2::new(
                                                    (ui.available_width() - 56.0).max(40.0),
                                                    18.0,
                                                ),
                                            ),
                                            ui.id().with("drag_floating_settings"),
                                            egui::Sense::drag(),
                                        );
                                        if drag_resp.dragged() {
                                            drag_delta = drag_resp.drag_delta();
                                        }
                                        ui.small(
                                            egui::RichText::new("Inspector · drag").color(ACCENT),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui
                                                    .small_button("Close")
                                                    .on_hover_text("Close Settings (Escape)")
                                                    .clicked()
                                                {
                                                    close_clicked = true;
                                                }
                                            },
                                        );
                                    });
                                    let _ = header;
                                    self.settings(ui, state);
                                });
                        },
                    );
                    self.floating_settings_offset += drag_delta;
                    if close_clicked {
                        self.show_settings = false;
                    }
                }
            });
    }

    fn unsaved_close_modal(&mut self, ctx: &egui::Context) {
        if !self.confirm_close {
            return;
        }
        egui::Modal::new(egui::Id::new("unsaved_changes_modal")).show(ctx, |ui| {
            ui.heading("Unsaved configuration changes");
            ui.label(format!(
                "Autosave is off for {}. Save your marker and detector edits before closing?",
                self.config.instance
            ));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Save & close").clicked() {
                    let config = self.persistable();
                    match config.save(&self.path) {
                        Ok(()) => {
                            self.dirty = false;
                            self.confirm_close = false;
                            self.allow_close = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        Err(err) => {
                            self.status = format!("{err:#}");
                            self.confirm_close = false;
                        }
                    }
                }
                if ui.button("Discard & close").clicked() {
                    self.confirm_close = false;
                    self.allow_close = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if ui.button("Cancel").clicked() {
                    self.confirm_close = false;
                }
            });
        });
    }

    fn status_bar(&self, ui: &mut egui::Ui, state: &State) {
        let muted = self.muted_color(ui);
        let fill = self.panel_fill(ui);
        let message = if !self.status.is_empty() {
            Some(self.status.as_str())
        } else if let Some(cmd_err) = &state.command_error {
            Some(cmd_err.as_str())
        } else if ![
            "",
            "Live",
            "Acquisition stopped",
            "End of video",
            "No camera: showing a sample",
        ]
        .contains(&state.message.as_str())
        {
            Some(state.message.as_str())
        } else {
            None
        };
        egui::Panel::bottom("status")
            .exact_size(if message.is_some() { 54.0 } else { 32.0 })
            .frame(
                egui::Frame::new()
                    .fill(fill)
                    .inner_margin(egui::Margin::symmetric(12, 6)),
            )
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if let Some(error) = &state.recording.error {
                        let short = concise_reason(error, 42);
                        ui.colored_label(COLORS[0], format!("Recording error: {short}"))
                            .on_hover_text(error);
                    } else if state.recording.active {
                        let dur = self
                            .recording_started_at
                            .map(|t| {
                                let s = t.elapsed().as_secs();
                                format!("{:02}:{:02} · ", s / 60, s % 60)
                            })
                            .unwrap_or_default();
                        let folder = state
                            .recording
                            .directory
                            .as_ref()
                            .and_then(|d| d.file_name())
                            .map(|n| format!("{} · ", n.to_string_lossy()))
                            .unwrap_or_default();
                        ui.small(format!(
                            "{dur}{folder}{} frames · {:.1} MB",
                            state.recording.written,
                            state.recording.bytes as f64 / 1e6
                        ));
                    } else if state.recording.accepted > state.recording.written {
                        ui.colored_label(WARNING, "Finalizing recording…");
                    }
                    if let Some(error) = &state.error {
                        let short = concise_reason(error, 46);
                        ui.colored_label(COLORS[0], format!("Input error: {short}"))
                            .on_hover_text(error);
                    }
                    if let Some(s) = &self.latest {
                        ui.label(
                            egui::RichText::new(format!(
                                "{:.1} fps · {:.0} µs",
                                s.measurement.capture_fps, s.measurement.processing_us
                            ))
                            .size(12.0)
                            .color(muted),
                        );
                    }
                    let output = if let Some(error) = &state.output_error {
                        let short = concise_reason(error, 38);
                        ui.colored_label(COLORS[0], format!("Outputs off ({short})"))
                            .on_hover_text(error);
                        None
                    } else if self.config.output.zmq_enabled {
                        Some(format!("ZMQ {}", self.config.output.zmq_bind))
                    } else if self.config.output.enabled {
                        Some(format!("UDP {}", self.config.output.target))
                    } else {
                        Some("Outputs off".into())
                    };
                    if let Some(output) = output {
                        ui.add(
                            egui::Label::new(egui::RichText::new(&output).size(12.0).color(muted))
                                .truncate(),
                        )
                        .on_hover_text(format!(
                            "{output}\nUDP sender {} · {} UDP drops · {} ZMQ queue drops",
                            self.config.output.bind, state.udp_dropped, state.zmq_dropped
                        ));
                    }
                });
                if let Some(message) = message {
                    ui.add(
                        egui::Label::new(egui::RichText::new(message).small().color(muted))
                            .truncate(),
                    )
                    .on_hover_text(message);
                }
            });
    }

    fn after_ui(&mut self, ctx: &egui::Context) {
        if let Some(shared) = &self.ui_state
            && let Ok(mut state) = shared.lock()
        {
            let mut panels = Vec::new();
            if self.show_settings {
                panels.push("settings".into());
            }
            if self.show_diagnostics {
                panels.push("plots".into());
            }
            if self.loupe_active {
                panels.push("magnifier".into());
            }
            let mut surf: SurfaceInfo = state.surface().clone();
            surf.instance = self.config.instance.clone();
            surf.config_path = self.path.clone();
            surf.open_panels = panels;
            state.set_surface(surf);
        }

        if self.config != self.last_autosave {
            if self.config.autosave
                && self.rig.is_none()
                && let Some(saver) = &self.autosaver
            {
                saver.submit(self.persistable());
            }
            self.last_autosave = self.config.clone();
        }
        let title = window_title(&self.config);
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
        self.dropped_files(ctx);
        if self.screenshot.is_some()
            && !self.screenshot_requested
            && self.started.elapsed() > self.screenshot_after
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
            self.screenshot_requested = true;
        }
        if let Some(path) = &self.screenshot {
            let screenshot = ctx.input(|input| {
                input.events.iter().find_map(|event| {
                    if let egui::Event::Screenshot {
                        image, user_data, ..
                    } = event
                        && user_data.data.is_none()
                    {
                        Some(image.clone())
                    } else {
                        None
                    }
                })
            });
            if let Some(image) = screenshot {
                let bytes: Vec<u8> = image.pixels.iter().flat_map(|p| p.to_array()).collect();
                match image::save_buffer(
                    path,
                    &bytes,
                    image.size[0] as u32,
                    image.size[1] as u32,
                    image::ColorType::Rgba8,
                ) {
                    Ok(()) => {
                        self.allow_close = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    Err(e) => eprintln!("Screenshot: {e}"),
                }
            }
        }
        ctx.request_repaint_after(Duration::from_secs_f64(
            1.0 / self.config.preview_fps as f64,
        ));
    }
}

impl App {
    fn control_command(
        &mut self,
        command: &str,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let engine = self
            .engine
            .as_ref()
            .ok_or("Tracker is not running; inspect its native window")?;
        crate::engine::control_command(engine, command, args).map_err(|e| format!("{e:#}"))
    }

    fn execute_live_command(
        &mut self,
        ctx: &egui::Context,
        command: &str,
        args: &Value,
    ) -> Result<Value, String> {
        let map = args.as_object().cloned().unwrap_or_default();
        match command {
            "status" => Ok(self.live_status_json()),
            "get_config" => {
                let toml = std::fs::read_to_string(&self.path).ok();
                Ok(json!({
                    "path": self.path,
                    "instance": self.config.instance,
                    "config": self.config,
                    "persistable": self.persistable(),
                    "dirty": self.dirty,
                    "own_markers": self.rig.is_some(),
                    "toml": toml,
                }))
            }
            "update_config" => self.live_update_config(&map),
            "start" => {
                if let Some(engine) = &self.engine
                    && !engine.is_finished()
                {
                    if engine.state().paused {
                        engine.pause(false).map_err(|e| format!("{e:#}"))?;
                    }
                } else {
                    self.engine.take();
                    self.start();
                }
                Ok(self.live_status_json())
            }
            "stop" => {
                if let Some(engine) = &self.engine {
                    engine.stop();
                }
                Ok(self.live_status_json())
            }
            "pause" => {
                let engine = self
                    .engine
                    .as_ref()
                    .ok_or_else(|| "Acquisition is not running".to_owned())?;
                self.step_until_frame = None;
                engine.pause(true).map_err(|e| format!("{e:#}"))?;
                Ok(self.live_status_json())
            }
            "resume" => {
                let engine = self
                    .engine
                    .as_ref()
                    .ok_or_else(|| "Acquisition is not running".to_owned())?;
                self.step_until_frame = None;
                engine.pause(false).map_err(|e| format!("{e:#}"))?;
                Ok(self.live_status_json())
            }
            "step" => {
                if self.engine.is_none() {
                    return Err("Acquisition is not running".into());
                }
                self.step_frame();
                Ok(self.live_status_json())
            }
            "retry_camera" => {
                self.request_restart();
                Ok(self.live_status_json())
            }
            "record_start" => {
                let engine = self
                    .engine
                    .as_ref()
                    .ok_or_else(|| "Acquisition is not running".to_owned())?;
                if let Some(dir) = map.get("directory").and_then(Value::as_str) {
                    engine
                        .record_to(PathBuf::from(dir))
                        .map_err(|e| format!("{e:#}"))?;
                } else {
                    engine.record(true).map_err(|e| format!("{e:#}"))?;
                }
                Ok(self.live_status_json())
            }
            "record_stop" => {
                let engine = self
                    .engine
                    .as_ref()
                    .ok_or_else(|| "Acquisition is not running".to_owned())?;
                if let (Some(expected), Some(req_id)) = (
                    map.get("expected_directory").and_then(Value::as_str),
                    map.get("stop_request_id").and_then(Value::as_str),
                ) {
                    engine
                        .stop_recording_if(PathBuf::from(expected), req_id.to_owned())
                        .map_err(|e| format!("{e:#}"))?;
                } else {
                    engine.record(false).map_err(|e| format!("{e:#}"))?;
                }
                Ok(self.live_status_json())
            }
            "save_background" => {
                let engine = self
                    .engine
                    .as_ref()
                    .ok_or_else(|| "Acquisition is not running".to_owned())?;
                engine.save_background().map_err(|e| format!("{e:#}"))?;
                Ok(self.live_status_json())
            }
            "load_background" => {
                let engine = self
                    .engine
                    .as_ref()
                    .ok_or_else(|| "Acquisition is not running".to_owned())?;
                engine.load_background().map_err(|e| format!("{e:#}"))?;
                Ok(self.live_status_json())
            }
            "window_layout" => self.apply_window_layout(ctx, &map),
            "set_view" => self.apply_set_view(ctx, &map),
            "snapshot" => self.live_snapshot_json(&map),
            other => Err(format!("Unsupported live command: {other}")),
        }
    }

    fn live_status_json(&self) -> Value {
        let state = self.engine.as_ref().map(Engine::state).unwrap_or_default();
        let running = self.engine.as_ref().is_some_and(|e| !e.is_finished());
        let m = state
            .latest
            .as_ref()
            .or(self.latest.as_ref())
            .map(|s| &s.measurement);
        let round2 = |v: f32| (v as f64 * 100.0).round() / 100.0;
        let deg = |a: Option<f32>| a.map(|v| round2(v.to_degrees()));
        let surface = self
            .ui_state
            .as_ref()
            .and_then(|s| s.lock().ok().map(|g| g.surface().clone()));
        json!({
            "rig": self.config.instance,
            "pid": std::process::id(),
            "mode": "gui",
            "config": self.path,
            "source": state.source,
            "fallback": state.fallback,
            "running": running,
            "paused": state.paused,
            "message": if !self.status.is_empty() { &self.status } else { &state.message },
            "error": state.error,
            "command_error": state.command_error,
            "camera_reconnect_error": state.camera_reconnect_error,
            "frames": state.frames,
            "seconds": (self.started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
            "fps": m.map(|m| (m.capture_fps * 10.0).round() / 10.0),
            "processing_us": m.map(|m| m.processing_us.round()),
            "angles_deg": m.map(|m| json!({
                "left": deg(m.left.angle_rad),
                "right": deg(m.right.angle_rad),
                "left_minus_right": deg(m.left_minus_right_rad),
                "left_plus_right": deg(m.left_plus_right_rad),
                "head": deg(m.head.angle_rad),
                "abdomen": deg(m.abdomen.angle_rad),
            })),
            "own_markers": state.example.is_some() || self.rig.is_some(),
            "dirty": self.dirty,
            "recording": {
                "active": state.recording.active,
                "finalized": state.recording.finalized,
                "take_id": state.recording.take_id,
                "control_stop_id": state.recording.control_stop_id,
                "frames_accepted": state.recording.accepted,
                "frames_written": state.recording.written,
                "megabytes": (state.recording.bytes as f64 / 1e4).round() / 100.0,
                "directory": state.recording.directory,
                "error": state.recording.error,
            },
            "recording_finalizations": state.recording_finalizations,
            "outputs": {
                "zmq": self.config.output.zmq_enabled.then_some(&self.config.output.zmq_bind),
                "udp_target": self.config.output.enabled.then_some(&self.config.output.target),
                "udp_dropped": state.udp_dropped,
                "zmq_dropped": state.zmq_dropped,
                "output_error": state.output_error,
            },
            "view": {
                "settings": self.show_settings,
                "diagnostics": self.show_diagnostics,
                "overlays": self.view_prefs.show_overlays,
                "difference": self.show_difference,
                "radians": self.view_prefs.show_radians,
                "magnifier": self.view_prefs.show_magnifier,
                "selected": self.selected,
                "theme": self.view_prefs.theme,
            },
            "window": surface,
        })
    }

    fn live_update_config(&mut self, args: &Map<String, Value>) -> Result<Value, String> {
        let changes = args
            .get("changes")
            .and_then(Value::as_object)
            .ok_or_else(|| "changes must be a JSON object".to_owned())?;
        let save_to_disk = args.get("save").and_then(Value::as_bool).unwrap_or(true);
        let mut value = serde_json::to_value(&self.config).map_err(|e| e.to_string())?;
        if let (Some(new_src), Some(cur_src)) = (
            changes.get("source").and_then(Value::as_object),
            value.get_mut("source"),
        ) && new_src
            .get("kind")
            .is_some_and(|k| Some(k) != cur_src.get("kind"))
        {
            let mut base = Map::new();
            for key in ["width", "height", "fps"] {
                if let Some(v) = cur_src.get(key) {
                    base.insert(key.into(), v.clone());
                }
            }
            *cur_src = Value::Object(base);
        }
        merge_json(&mut value, &Value::Object(changes.clone()));
        let updated: Config =
            serde_json::from_value(value).map_err(|e| format!("Invalid config patch: {e}"))?;
        updated.validate().map_err(|e| format!("{e:#}"))?;

        let before = self.config.clone();
        let needs_restart = updated.source != self.config.source
            || updated.output != self.config.output
            || updated.instance != self.config.instance
            || updated.tracking.background_path != self.config.tracking.background_path;
        self.push_undo(before);
        self.config = updated;

        let mut note = String::from("Applied live to GUI");
        if needs_restart {
            self.request_restart();
            note.push_str(" (restarting acquisition for source/output change)");
        } else if let Some(engine) = &self.engine
            && let Err(err) = engine.update(&self.config)
        {
            note.push_str(&format!(" (engine note: {err:#})"));
        }

        // Prevent Autosaver overwrite races by syncing last_autosave & saving atomically if requested.
        if save_to_disk && self.rig.is_none() {
            let to_save = self.persistable();
            if let Some(saver) = &self.autosaver {
                saver.save_now(to_save);
            } else if self.path.parent().is_some_and(Path::exists) || self.path.is_file() {
                to_save.save(&self.path).map_err(|e| format!("{e:#}"))?;
                self.dirty = false;
            }
            self.last_autosave = self.config.clone();
            note.push_str(&format!("; saved {}", self.path.display()));
        } else {
            self.dirty = true;
        }
        Ok(json!({
            "path": self.path,
            "config": self.config,
            "note": note,
        }))
    }

    fn apply_window_layout(
        &mut self,
        ctx: &egui::Context,
        args: &Map<String, Value>,
    ) -> Result<Value, String> {
        if let Some(grid) = args.get("grid").and_then(Value::as_object) {
            let cols = grid
                .get("columns")
                .and_then(Value::as_u64)
                .unwrap_or(2)
                .clamp(1, 8) as usize;
            let rows = grid
                .get("rows")
                .and_then(Value::as_u64)
                .unwrap_or(2)
                .clamp(1, 8) as usize;
            let slot = grid.get("slot").and_then(Value::as_u64).unwrap_or(0) as usize;
            if slot >= cols * rows {
                return Err(format!(
                    "grid.slot {slot} exceeds {cols}x{rows} grid capacity"
                ));
            }
            let monitor = ctx
                .input(|i| i.viewport().monitor_size)
                .unwrap_or(Vec2::new(1920.0, 1080.0));
            let top_inset = if cfg!(target_os = "macos") { 28.0 } else { 0.0 };
            let usable = Rect::from_min_size(
                Pos2::new(0.0, top_inset),
                Vec2::new(monitor.x, (monitor.y - top_inset - 40.0).max(280.0)),
            );
            let gap = 6.0;
            let cell_w =
                ((usable.width() - gap * (cols.saturating_sub(1)) as f32) / cols as f32).max(160.0);
            let cell_h = ((usable.height() - gap * (rows.saturating_sub(1)) as f32) / rows as f32)
                .max(140.0);
            let col = slot % cols;
            let row = slot / cols;
            let pos = Pos2::new(
                usable.left() + col as f32 * (cell_w + gap),
                usable.top() + row as f32 * (cell_h + gap),
            );
            let inner = Vec2::new(cell_w, (cell_h - 28.0).max(140.0));
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(inner));
        }
        if let Some(pos) = args.get("position").and_then(Value::as_array)
            && pos.len() == 2
            && let (Some(x), Some(y)) = (pos[0].as_f64(), pos[1].as_f64())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(Pos2::new(
                x as f32, y as f32,
            )));
        }
        if let Some(size) = args.get("size").and_then(Value::as_array)
            && size.len() == 2
            && let (Some(w), Some(h)) = (size[0].as_f64(), size[1].as_f64())
        {
            let w = (w as f32).clamp(160.0, 8192.0);
            let h = (h as f32).clamp(140.0, 8192.0);
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(w, h)));
        }
        if let Some(maximized) = args.get("maximized").and_then(Value::as_bool) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(maximized));
        }
        if let Some(minimized) = args.get("minimized").and_then(Value::as_bool) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(minimized));
        }
        if args.get("focus").and_then(Value::as_bool) == Some(true) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        Ok(self.live_status_json())
    }

    fn apply_set_view(
        &mut self,
        ctx: &egui::Context,
        args: &Map<String, Value>,
    ) -> Result<Value, String> {
        let mut sidecar_changed = false;
        if let Some(v) = args.get("settings").and_then(Value::as_bool) {
            self.show_settings = v;
        }
        if let Some(v) = args.get("diagnostics").and_then(Value::as_bool) {
            self.show_diagnostics = v;
        }
        if let Some(v) = args.get("difference").and_then(Value::as_bool) {
            self.show_difference = v;
        }
        if let Some(v) = args.get("overlays").and_then(Value::as_bool) {
            self.view_prefs.show_overlays = v;
            sidecar_changed = true;
        }
        if let Some(v) = args.get("radians").and_then(Value::as_bool) {
            self.view_prefs.show_radians = v;
            sidecar_changed = true;
        }
        if let Some(v) = args.get("magnifier").and_then(Value::as_bool) {
            self.view_prefs.show_magnifier = v;
            sidecar_changed = true;
        }
        if let Some(sel) = args.get("selected") {
            self.selected = match sel {
                Value::Number(n) => n.as_u64().unwrap_or(0).min(3) as usize,
                Value::String(s) => match s.as_str() {
                    "left" => 0,
                    "right" => 1,
                    "head" => 2,
                    "abdomen" => 3,
                    other => return Err(format!("Invalid sector {other:?}")),
                },
                _ => return Err("selected must be 0..3 or left/right/head/abdomen".into()),
            };
        }
        if let Some(theme) = args.get("theme").and_then(Value::as_str) {
            self.view_prefs.theme = match theme {
                "dark" => ThemeMode::Dark,
                "light" => ThemeMode::Light,
                "system" => ThemeMode::System,
                other => {
                    return Err(format!(
                        "theme must be dark, light, or system, not {other:?}"
                    ));
                }
            };
            style_workspace(ctx, self.view_prefs.theme);
            self.applied_theme = Some(self.view_prefs.theme);
            sidecar_changed = true;
        }
        if sidecar_changed {
            save_view_prefs(&self.path, &self.view_prefs);
        }
        Ok(self.live_status_json())
    }

    fn live_snapshot_json(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let width = args
            .get("width")
            .and_then(Value::as_u64)
            .unwrap_or(640)
            .clamp(64, 4096) as u32;
        let difference = args
            .get("difference")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let include_profiles = args
            .get("include_profiles")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let state = self.engine.as_ref().map(Engine::state).unwrap_or_default();
        let latest = state
            .latest
            .as_ref()
            .or(self.latest.as_ref())
            .ok_or_else(|| "No frame available yet on this window".to_owned())?;
        let frame = if difference {
            latest.foreground.as_ref().unwrap_or(&latest.frame)
        } else {
            &latest.frame
        };
        let jpeg = overlay::render(frame, &self.config, Some(&latest.measurement))
            .fit_width(width)
            .to_jpeg(85)
            .map_err(|e| format!("{e:#}"))?;
        let m = &latest.measurement;
        let round2 = |v: f32| (v as f64 * 100.0).round() / 100.0;
        let deg = |a: Option<f32>| a.map(|v| round2(v.to_degrees()));
        let mut out = json!({
            "rig": self.config.instance,
            "frames": state.frames,
            "sequence": latest.frame.sequence,
            "angles_deg": {
                "left": deg(m.left.angle_rad),
                "right": deg(m.right.angle_rad),
                "left_minus_right": deg(m.left_minus_right_rad),
                "left_plus_right": deg(m.left_plus_right_rad),
                "head": deg(m.head.angle_rad),
                "abdomen": deg(m.abdomen.angle_rad),
            },
            "edges_deg": {
                "left": m.left.angles_rad.iter().map(|a| round2(a.to_degrees())).collect::<Vec<_>>(),
                "right": m.right.angles_rad.iter().map(|a| round2(a.to_degrees())).collect::<Vec<_>>(),
            },
            "image": {
                "width": frame.width,
                "height": frame.height,
                "mime_type": "image/jpeg",
                "jpeg_base64": control::encode_base64(&jpeg),
            }
        });
        if include_profiles {
            let part_json = |p: &crate::tracker::PartState, s: &crate::config::Sector| {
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
            out["profiles"] = json!({
                "left": part_json(&m.left, &self.config.tracking.left),
                "right": part_json(&m.right, &self.config.tracking.right),
                "head": part_json(&m.head, &self.config.tracking.head),
                "abdomen": part_json(&m.abdomen, &self.config.tracking.abdomen),
            });
        }
        Ok(out)
    }
}

fn merge_json(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(target), Value::Object(patch)) => {
            for (key, value) in patch {
                if value.is_null() {
                    target.remove(key);
                } else {
                    merge_json(target.entry(key.clone()).or_insert(Value::Null), value);
                }
            }
        }
        (target, patch) => *target = patch.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracker::Tracker;

    #[test]
    fn both_wings_expose_all_handles_and_body_anchors_survive_unchecked_sectors() {
        let mut config = Config::default();
        let h = handles(&config);
        assert_eq!(h.len(), 13); // Head/tail/center plus five handles per wing.
        for i in 0..2 {
            for handle in [
                Handle::Hinge(i),
                Handle::Start(i),
                Handle::End(i),
                Handle::Inner(i),
                Handle::Outer(i),
            ] {
                assert!(h.iter().any(|p| p.0 == handle));
            }
        }
        config.tracking.right.enabled = false;
        assert_eq!(handles(&config).len(), 8);
        assert!(handles(&config).iter().all(|(h, _, _)| !matches!(
            h,
            Handle::Hinge(1)
                | Handle::Start(1)
                | Handle::End(1)
                | Handle::Inner(1)
                | Handle::Outer(1)
        )));
        config.tracking.left.enabled = false;
        let remaining = handles(&config);
        assert_eq!(remaining.len(), 3);
        assert!(remaining.iter().any(|(h, _, _)| *h == Handle::Head));
        assert!(remaining.iter().any(|(h, _, _)| *h == Handle::Tail));
        assert!(remaining.iter().any(|(h, _, _)| *h == Handle::Body));
    }

    #[test]
    fn dragging_angles_across_zero_preserves_unwrapped_sector() {
        let mut c = Config::default();
        c.tracking.right.start_deg = 300.0;
        c.tracking.right.span_deg = 120.0;
        let p = c.tracking.right.hinge.at(150.0, 65.0_f32.to_radians());
        move_handle(&mut c, Handle::End(1), p).unwrap();
        assert!((c.tracking.right.span_deg - 125.0).abs() < 0.001);
        let p = c.tracking.right.hinge.at(150.0, 310.0_f32.to_radians());
        move_handle(&mut c, Handle::Start(1), p).unwrap();
        assert!((c.tracking.right.span_deg - 115.0).abs() < 0.001);
        c.validate().unwrap();
    }

    fn quiet_app(config: Config) -> App {
        App {
            autosaver: None,
            last_autosave: config.clone(),
            shutdown: Arc::new(AtomicBool::new(false)),
            saved: config.clone(),
            config,
            overrides: Overrides::default(),
            rig: None,
            options: StartOptions::default(),
            title: String::new(),
            path: PathBuf::from("unused-gui.toml"),
            engine: None,
            selected: 0,
            texture: None,
            loupe_texture: None,
            latest: None,
            last_sequence: None,
            last_display: None,
            history: VecDeque::new(),
            drag: None,
            drag_start_config: None,
            last_handle: None,
            hovered_handle: None,
            loupe_active: false,
            last_wing: 0,
            show_difference: false,
            show_settings: false,
            floating_settings_offset: Vec2::ZERO,
            show_diagnostics: false,
            view_prefs: ViewPrefs::default(),
            applied_theme: Some(ThemeMode::Dark),
            undo_stack: VecDeque::new(),
            redo_stack: Vec::new(),
            step_until_frame: None,
            recording_started_at: None,
            confirm_close: false,
            allow_close: false,
            dirty: false,
            status: String::new(),
            restart_pending: false,
            cameras: Vec::new(),
            cameras_auto_queried: false,
            camera_query: None,
            screenshot: None,
            screenshot_after: Duration::from_secs(2),
            screenshot_requested: false,
            started: Instant::now(),
            control: None,
            http_control: None,
            ui_state: None,
        }
    }

    #[test]
    fn primary_actions_survive_window_resize_and_floating_settings_keep_canvas() {
        let ctx = egui::Context::default();
        style_workspace(&ctx, ThemeMode::Dark);
        let mut app = quiet_app(Config::demo());
        app.texture = Some(ctx.load_texture(
            "cam",
            egui::ColorImage::filled([640, 480], Color32::DARK_GRAY),
            egui::TextureOptions::LINEAR,
        ));
        app.options.fallback = true;
        app.show_settings = true;
        app.show_diagnostics = true;
        for width in [1000.0, 720.0, 480.0, 440.0, 1000.0] {
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 360.0));
            let mut state = State {
                fallback: Some("Camera is unavailable. ".repeat(90)),
                ..State::default()
            };
            state.recording.active = true;
            app.dirty = true;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| app.workspace(ui, &state),
            );
            output.textures_delta.clear();
            for label in [
                "Start",
                "Save •",
                "Stop REC",
                "Settings",
                "Diagnostics",
                "New window",
                "Retry camera",
                "Restart acquisition",
                "Reload config",
            ] {
                assert!(
                    output.shapes.iter().any(|shape| {
                        if let egui::Shape::Text(text) = &shape.shape {
                            text.galley.text() == label
                                && shape
                                    .clip_rect
                                    .intersect(screen)
                                    .expand(1.0)
                                    .contains_rect(text.galley.rect.translate(text.pos.to_vec2()))
                        } else {
                            false
                        }
                    }),
                    "{label} is clipped or missing at {width} points"
                );
            }
            // Camera texture mesh must STILL be drawn underneath floating settings at 440 px!
            assert!(
                output
                    .shapes
                    .iter()
                    .any(|s| matches!(s.shape, egui::Shape::Mesh(_))),
                "camera canvas disappeared at width {width}"
            );
        }
    }

    #[test]
    fn compact_180x150_tile_and_hidpi_render_without_clipping_primary_controls() {
        let ctx = egui::Context::default();
        style_workspace(&ctx, ThemeMode::Dark);
        let mut app = quiet_app(Config::demo());
        app.config.instance = "VR4".into();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(180.0, 150.0));
        let state = State::default();
        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(2.0);
        let mut output = ctx.run_ui(raw, |ui| app.workspace(ui, &state));
        output.textures_delta.clear();
        for label in ["VR4", "Start", "Record", "More"] {
            assert!(
                output.shapes.iter().any(|shape| {
                    if let egui::Shape::Text(text) = &shape.shape {
                        text.galley.text() == label
                            && shape
                                .clip_rect
                                .intersect(screen)
                                .expand(1.0)
                                .contains_rect(text.galley.rect.translate(text.pos.to_vec2()))
                    } else {
                        false
                    }
                }),
                "{label} missing or clipped on 180x150 HiDPI tile"
            );
        }
    }

    #[test]
    fn a_dropped_video_never_overwrites_a_camera_chosen_in_settings() {
        let mut config = Config::demo();
        config.source = crate::config::camera_source(&config, "auto");
        config.output.enabled = false;
        let mut app = quiet_app(config);
        app.config.source = crate::config::camera_source(&app.config, "1");
        assert_eq!(app.persistable().source, app.config.source);
        let video = SourceConfig::Video {
            path: "/nonexistent/dropped.avi".into(),
            width: 640,
            height: 480,
            fps: 30,
            repeat: true,
            realtime: true,
        };
        app.use_source(Some(video.clone()), Some("dropped".into()));
        assert_eq!(app.config.source, video);
        let saved = app.persistable().source;
        assert!(
            matches!(&saved, SourceConfig::Camera { device, .. } if device == "1"),
            "{saved:?}"
        );
        app.use_source(None, None);
        assert!(matches!(&app.config.source, SourceConfig::Camera { device, .. } if device == "1"));
        if let Some(engine) = app.engine.take() {
            engine.wait();
        }
    }

    #[test]
    fn fast_drag_syncs_selected_sector_shows_loupe_and_supports_undo_redo() {
        for corner in [false, true] {
            let ctx = egui::Context::default();
            let mut app = quiet_app(Config::default());
            app.texture = Some(ctx.load_texture(
                "test",
                egui::ColorImage::filled([640, 480], Color32::GRAY),
                egui::TextureOptions::LINEAR,
            ));
            let state = State::default();
            let raw = |events| egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0))),
                events,
                ..Default::default()
            };
            let draw = |ui: &mut egui::Ui, app: &mut App| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| app.camera_view(ui, &state));
            };
            ctx.run_ui(raw(vec![]), |ui| draw(ui, &mut app))
                .textures_delta
                .clear();
            let original = app.config.clone();
            assert_eq!(app.selected, 0);

            // Drag Right wing's outer arc or corner in one frame; selected must switch to 1!
            let sector = &app.config.tracking.right;
            let (start_deg, span_deg) = (sector.start_deg, sector.span_deg);
            let angle =
                (sector.start_deg + if corner { 0.0 } else { sector.span_deg * 0.5 }).to_radians();
            let start = sector.hinge.at(sector.outer_radius, angle);
            let end_angle = angle - if corner { 10.0_f32.to_radians() } else { 0.0 };
            let end = sector.hinge.at(160.0, end_angle);
            let start = Pos2::new(start.x, start.y);
            let end = Pos2::new(end.x, end.y);
            let events = vec![
                egui::Event::PointerMoved(start),
                egui::Event::PointerButton {
                    pos: start,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
                egui::Event::PointerMoved(end),
                egui::Event::PointerButton {
                    pos: end,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                },
            ];
            ctx.run_ui(raw(events), |ui| draw(ui, &mut app))
                .textures_delta
                .clear();
            assert_eq!(app.selected, 1, "Right wing drag selects Right profile");
            assert!((app.config.tracking.right.outer_radius - 160.0).abs() < 0.01);
            assert!((app.config.tracking.left.outer_radius - 160.0).abs() < 0.01);
            if corner {
                let right = &app.config.tracking.right;
                assert!((right.start_deg - (start_deg - 10.0)).abs() < 0.01);
                assert!((right.span_deg - (span_deg + 10.0)).abs() < 0.01);
                assert!((app.config.tracking.left.span_deg - (span_deg + 10.0)).abs() < 0.01);
            }
            assert!(app.dirty);
            assert!(app.drag.is_none());

            // Hold press on Hinge(0) -> 4x precision magnifier loupe activates automatically!
            let hinge = Pos2::new(
                app.config.tracking.left.hinge.x,
                app.config.tracking.left.hinge.y,
            );
            ctx.run_ui(
                raw(vec![
                    egui::Event::PointerMoved(hinge),
                    egui::Event::PointerButton {
                        pos: hinge,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: Default::default(),
                    },
                ]),
                |ui| draw(ui, &mut app),
            )
            .textures_delta
            .clear();
            assert!(app.loupe_active, "4x loupe must activate during hinge drag");
            ctx.run_ui(
                raw(vec![egui::Event::PointerButton {
                    pos: hinge,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                }]),
                |ui| draw(ui, &mut app),
            )
            .textures_delta
            .clear();

            // Undo & Redo roundtrip restores exact geometry!
            let edited = app.config.clone();
            assert!(app.undo());
            assert_eq!(app.config, original);
            assert!(app.redo());
            assert_eq!(app.config, edited);
        }
    }

    #[test]
    fn plots_with_snapshot_degrees_readout_and_agent_ui_plugin_work() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        style_workspace(&ctx, ThemeMode::Dark);
        let mut config = Config::demo();
        config.tracking.left.threshold = 0.02;
        let frame = crate::source::DemoSource::new(640, 480, 60, 1.0).render(0.05, 1);
        let measurement = Tracker::new(&config, 640, 480)
            .process(&frame, None, 100_000_000)
            .unwrap();
        let snapshot = Arc::new(Snapshot {
            frame: Arc::new(frame),
            foreground: None,
            measurement,
        });
        let state = State {
            latest: Some(snapshot),
            frames: 1,
            ..State::default()
        };

        let mut app = quiet_app(config);
        app.path = dir.path().join("rig.toml");
        app.config.save(&app.path).unwrap();
        app.show_diagnostics = true;

        let server = ControlServer::start(ServerOptions {
            bind_addr: Some("127.0.0.1:0".parse().unwrap()),
            instance: "rig-a".into(),
            config_path: app.path.clone(),
            receipt_directory: Some(dir.path().join("mcp")),
            wake: None,
        })
        .unwrap();
        let client = control::Client::new(server.receipt());
        app.attach_control_server(&ctx, server);

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 650.0));
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let c = ui.ctx().clone();
                app.observe(&c, &state);
                app.workspace(ui, &state);
                app.after_ui(&c);
            },
        );
        out.textures_delta.clear();

        // Degrees readout ("°") and threshold guide ("thr") must render cleanly.
        let all_text: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        assert!(
            all_text
                .iter()
                .any(|t| t.starts_with("L:") && t.contains('°')),
            "Degrees readout missing in {all_text:?}"
        );
        assert!(
            all_text.iter().any(|t| t.starts_with("thr ")),
            "Threshold guide missing in {all_text:?}"
        );

        // Inject synthetic key '2' via HTTP MCP `rekkefly_ui` -> switches selected sector to Right (1)!
        client.ui(json!({ "action": "key", "key": "2" })).unwrap();
        for _ in 0..2 {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    let c = ui.ctx().clone();
                    app.handle_shortcuts(&c);
                    app.workspace(ui, &state);
                    app.after_ui(&c);
                },
            )
            .textures_delta
            .clear();
        }
        assert_eq!(app.selected, 1, "AgentUi key '2' must select Right wing");
    }
}
