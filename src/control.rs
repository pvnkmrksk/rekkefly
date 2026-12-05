//! Authenticated Streamable HTTP MCP & live control server (`POST /mcp`).
//!
//! Every GUI window starts a loopback listener (`127.0.0.1:17871..=17934`, or an
//! explicit `bind_addr` for trusted LAN control), generates a 256-bit random
//! Bearer token, and writes an atomic `0600` discovery receipt to
//! `<user-config-dir>/mcp/<PID>.json`. Transport threads never mutate tracker or
//! GUI state directly: commands, surface queries, screenshots, and synthetic UI
//! events coordinate with the UI/owner thread over bounded channels.

use crate::frame::unix_ns;
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::VecDeque,
    fs,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Supported MCP protocol versions, newest first.
pub const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Automatic loopback port pool shared across local Rekkefly windows.
pub const PORT_FIRST: u16 = 17871;
pub const PORT_LAST: u16 = 17934;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const DISPATCH_TIMEOUT: Duration = Duration::from_secs(10);
const WORKER_COUNT: usize = 4;

const INSTRUCTIONS: &str = "Rekkefly live GUI & rig control endpoint (MCP over Streamable HTTP). \
Use rekkefly_execute for live status, config inspection/patching, acquisition pause/resume/step, \
camera retry, recording start/stop, background capture, window layout, view toggles, and tracking \
snapshots; rekkefly_surfaces for viewport geometry and DPI; rekkefly_screenshot for rendered PNG \
captures; and rekkefly_ui for synthetic clicks, drags, scrolls, keys, and text.";

/// Discovery receipt written to `<user-config-dir>/mcp/<PID>.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EndpointReceipt {
    pub pid: u32,
    pub instance: String,
    pub config_path: PathBuf,
    pub url: String,
    pub token: String,
    #[serde(default)]
    pub listen_address: String,
    #[serde(default)]
    pub remote_control: bool,
    pub started_unix_ms: u64,
}

impl EndpointReceipt {
    /// Connection snippet suitable for MCP HTTP clients.
    pub fn connection_json(&self) -> Value {
        json!({
            "url": self.url,
            "headers": {
                "Authorization": format!("Bearer {}", self.token),
            }
        })
    }
}

/// Viewport geometry and open-panel state reported by `rekkefly_surfaces`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SurfaceInfo {
    pub title: String,
    pub instance: String,
    pub config_path: PathBuf,
    /// `[x, y, width, height]` in logical points.
    pub inner_rect: Option<[f32; 4]>,
    /// `[x, y, width, height]` in logical points, including window chrome when known.
    pub outer_rect: Option<[f32; 4]>,
    /// `[width, height]` of the current monitor in logical points, when known.
    pub monitor_size: Option<[f32; 2]>,
    pub pixels_per_point: f32,
    pub open_panels: Vec<String>,
}

impl Default for SurfaceInfo {
    fn default() -> Self {
        Self {
            title: "Rekkefly".into(),
            instance: String::new(),
            config_path: PathBuf::new(),
            inner_rect: None,
            outer_rect: None,
            monitor_size: None,
            pixels_per_point: 1.0,
            open_panels: Vec::new(),
        }
    }
}

/// Raw RGBA framebuffer captured on the UI thread; PNG encoding runs off-thread.
#[derive(Clone, Debug)]
pub struct RawScreenshot {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub pixels_per_point: f32,
}

/// Logical input step queued for injection at the start of an egui frame.
#[derive(Clone, Debug, PartialEq)]
pub enum UiInputStep {
    Move {
        x: f32,
        y: f32,
    },
    Button {
        x: f32,
        y: f32,
        secondary: bool,
        pressed: bool,
    },
    Scroll {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    Key {
        key: String,
        pressed: bool,
        ctrl: bool,
        shift: bool,
        alt: bool,
        command: bool,
    },
    Text(String),
}

struct PendingCapture {
    reply: SyncSender<Result<RawScreenshot, String>>,
    deadline: Instant,
    requested: bool,
}

/// Thread-safe UI state shared between HTTP workers and the GUI render loop.
#[derive(Default)]
pub struct SharedUiState {
    surface: SurfaceInfo,
    has_rendered: bool,
    pending_frames: VecDeque<Vec<UiInputStep>>,
    pending_capture: Option<PendingCapture>,
}

impl SharedUiState {
    pub fn set_surface(&mut self, surface: SurfaceInfo) {
        self.surface = surface;
        self.has_rendered = true;
    }

    pub fn surface(&self) -> &SurfaceInfo {
        &self.surface
    }

    pub fn enqueue_frames(&mut self, frames: impl IntoIterator<Item = Vec<UiInputStep>>) {
        self.pending_frames.extend(frames);
    }

    pub fn pop_frame_inputs(&mut self) -> Option<Vec<UiInputStep>> {
        self.pending_frames.pop_front()
    }

    pub fn has_pending_inputs(&self) -> bool {
        !self.pending_frames.is_empty()
    }

    pub fn take_screenshot_request(&mut self) -> bool {
        let now = Instant::now();
        if self
            .pending_capture
            .as_ref()
            .is_some_and(|c| now >= c.deadline)
        {
            self.pending_capture = None;
        }
        if let Some(capture) = &mut self.pending_capture
            && !capture.requested
        {
            capture.requested = true;
            return true;
        }
        false
    }

    pub fn fulfill_screenshot(&mut self, result: Result<RawScreenshot, String>) {
        if let Some(capture) = self.pending_capture.take() {
            let _ = capture.reply.try_send(result);
        }
    }
}

/// Options for starting a live `Server`.
pub struct ServerOptions {
    /// Explicit bind address (`None` picks the first free port in `127.0.0.1:17871..=17934`).
    pub bind_addr: Option<SocketAddr>,
    pub instance: String,
    pub config_path: PathBuf,
    /// Explicit discovery folder (`None` uses `<user-config-dir>/mcp`).
    pub receipt_directory: Option<PathBuf>,
    /// Optional wakeup callback (e.g. `egui::Context::request_repaint`).
    pub wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

struct ExecuteCall {
    command: String,
    args: Value,
    reply: SyncSender<Result<Value, String>>,
    deadline: Instant,
}

/// In-process Streamable HTTP MCP server owned by a GUI window or rig host.
pub struct Server {
    calls: Receiver<ExecuteCall>,
    ui: Arc<Mutex<SharedUiState>>,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
    receipt_path: Option<PathBuf>,
    receipt: Arc<Mutex<EndpointReceipt>>,
    local_addr: SocketAddr,
}

impl Server {
    pub fn start(options: ServerOptions) -> Result<Self> {
        let listener = match options.bind_addr {
            Some(addr) => TcpListener::bind(addr).with_context(|| {
                format!(
                    "Bind live MCP control on {addr}; choose a free port on a local interface"
                )
            })?,
            None => (PORT_FIRST..=PORT_LAST)
                .find_map(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, port)).ok())
                .ok_or_else(|| {
                    anyhow!(
                        "Cannot start live MCP server: localhost ports {PORT_FIRST}-{PORT_LAST} are all in use"
                    )
                })?,
        };
        listener
            .set_nonblocking(true)
            .context("Set MCP listener nonblocking")?;
        let local_addr = listener.local_addr().context("Read MCP listener address")?;
        let token = generate_token()?;
        let connect_addr = connect_socket_addr(local_addr);
        let url = format!("http://{connect_addr}/mcp");
        let started_unix_ms = unix_ms();
        let receipt = EndpointReceipt {
            pid: std::process::id(),
            instance: options.instance.clone(),
            config_path: options.config_path.clone(),
            url,
            token: token.clone(),
            listen_address: local_addr.to_string(),
            remote_control: !local_addr.ip().is_loopback(),
            started_unix_ms,
        };
        let receipt_dir = options.receipt_directory.or_else(default_mcp_directory);
        let receipt_path = match &receipt_dir {
            Some(dir) => Some(write_receipt(dir, &receipt)?),
            None => None,
        };

        let ui = Arc::new(Mutex::new(SharedUiState {
            surface: SurfaceInfo {
                title: format!("Rekkefly · {}", options.instance),
                instance: options.instance,
                config_path: options.config_path,
                ..SurfaceInfo::default()
            },
            ..SharedUiState::default()
        }));
        let (tx, calls) = mpsc::sync_channel(32);
        let (conn_tx, conn_rx) = mpsc::sync_channel::<TcpStream>(32);
        let conn_rx = Arc::new(Mutex::new(conn_rx));
        let stop = Arc::new(AtomicBool::new(false));
        let shared_receipt = Arc::new(Mutex::new(receipt));
        let mut workers = Vec::with_capacity(WORKER_COUNT + 1);
        for index in 0..WORKER_COUNT {
            let conn_rx = conn_rx.clone();
            let tx = tx.clone();
            let ui = ui.clone();
            let stop = stop.clone();
            let token = token.clone();
            let wake = options.wake.clone();
            let handle = thread::Builder::new()
                .name(format!("rekkefly-mcp-{index}"))
                .spawn(move || {
                    worker_loop(
                        &conn_rx,
                        local_addr,
                        &token,
                        &tx,
                        &ui,
                        wake.as_deref(),
                        &stop,
                    );
                })
                .context("Spawn MCP HTTP worker")?;
            workers.push(handle);
        }
        {
            let stop = stop.clone();
            let acceptor = thread::Builder::new()
                .name("rekkefly-mcp-accept".into())
                .spawn(move || {
                    acceptor_loop(listener, conn_tx, &stop);
                })
                .context("Spawn MCP HTTP acceptor")?;
            workers.push(acceptor);
        }

        Ok(Self {
            calls,
            ui,
            stop,
            workers,
            receipt_path,
            receipt: shared_receipt,
            local_addr,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn receipt(&self) -> EndpointReceipt {
        self.receipt.lock().unwrap().clone()
    }

    pub fn ui_state(&self) -> Arc<Mutex<SharedUiState>> {
        self.ui.clone()
    }

    /// Update the advertised instance name and config path if changed in the GUI.
    pub fn update_identity(&self, instance: &str, config_path: &Path) {
        let mut guard = self.receipt.lock().unwrap();
        if guard.instance == instance && guard.config_path == config_path {
            return;
        }
        guard.instance = instance.to_owned();
        guard.config_path = config_path.to_path_buf();
        let updated = guard.clone();
        drop(guard);
        if let Some(path) = &self.receipt_path
            && let Some(parent) = path.parent()
        {
            let _ = write_receipt_at(parent, path, &updated);
        }
    }

    /// Execute up to 16 queued `rekkefly_execute` commands on the owner thread.
    pub fn poll(&self, mut execute: impl FnMut(&str, &Value) -> Result<Value, String>) {
        let now = Instant::now();
        for _ in 0..16 {
            let Ok(call) = self.calls.try_recv() else {
                break;
            };
            if now >= call.deadline {
                continue;
            }
            let outcome = execute(&call.command, &call.args);
            let _ = call.reply.try_send(outcome);
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(path) = self.receipt_path.take() {
            remove_owned_receipt(&path, &self.receipt.lock().unwrap());
        }
        let _ = TcpStream::connect_timeout(
            &connect_socket_addr(self.local_addr),
            Duration::from_millis(50),
        );
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// Default folder where live Rekkefly processes advertise their MCP endpoints.
pub fn default_mcp_directory() -> Option<PathBuf> {
    std::env::var_os("REKKEFLY_STATE_DIR")
        .map(PathBuf::from)
        .or_else(crate::installation::user_directory)
        .map(|d| d.join("mcp"))
}

/// Discover all live Rekkefly HTTP MCP endpoints in the default discovery folder,
/// pruning stale receipts from exited processes.
pub fn discover_instances() -> Vec<EndpointReceipt> {
    let Some(dir) = default_mcp_directory() else {
        return Vec::new();
    };
    discover_instances_in(&dir)
}

/// Discover all live Rekkefly HTTP MCP endpoints in `directory`, pruning dead receipts.
pub fn discover_instances_in(directory: &Path) -> Vec<EndpointReceipt> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();

    let mut live = Vec::new();
    for path in paths {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(receipt) = serde_json::from_slice::<EndpointReceipt>(&bytes) else {
            continue;
        };
        match probe_liveness(&receipt) {
            Liveness::Alive => live.push(receipt),
            Liveness::Dead => {
                if receipt.pid != std::process::id() {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
    live
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Liveness {
    Alive,
    Dead,
}

fn probe_liveness(receipt: &EndpointReceipt) -> Liveness {
    let Some((host, port, _)) = parse_http_url(&receipt.url) else {
        return Liveness::Dead;
    };
    let Ok(addr) = resolve_connect_addr(&host, port) else {
        return Liveness::Dead;
    };
    let stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
        Ok(stream) => stream,
        Err(err) if err.kind() == ErrorKind::ConnectionRefused => return Liveness::Dead,
        Err(_) => return Liveness::Dead,
    };
    drop(stream);
    let client = Client::new(receipt.clone());
    match client.request("ping", json!({}), Duration::from_millis(1200)) {
        Ok(_) => Liveness::Alive,
        Err(err) => {
            let text = format!("{err:#}");
            if text.contains("HTTP 401") || text.contains("HTTP 403") || text.contains("HTTP 404") {
                Liveness::Dead
            } else {
                // Socket accepted TCP handshake; keep receipt if temporarily busy.
                Liveness::Alive
            }
        }
    }
}

/// HTTP MCP JSON-RPC client for talking to a discovered live Rekkefly instance.
#[derive(Clone, Debug)]
pub struct Client {
    receipt: EndpointReceipt,
}

impl Client {
    pub fn new(receipt: EndpointReceipt) -> Self {
        Self { receipt }
    }

    pub fn receipt(&self) -> &EndpointReceipt {
        &self.receipt
    }

    pub fn ping(&self) -> Result<Value> {
        self.request("ping", json!({}), Duration::from_secs(2))
    }

    pub fn call_tool(&self, name: &str, arguments: Value, timeout: Duration) -> Result<Value> {
        let result = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
            timeout,
        )?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            let reason = result
                .get("content")
                .and_then(Value::as_array)
                .and_then(|c| c.iter().find_map(|item| item.get("text")?.as_str()))
                .unwrap_or("Remote tool call failed");
            bail!("{reason}");
        }
        Ok(result)
    }

    pub fn execute(&self, command: &str, args: Value) -> Result<Value> {
        let result = self.call_tool(
            "rekkefly_execute",
            json!({ "command": command, "args": args }),
            DISPATCH_TIMEOUT,
        )?;
        Ok(result
            .get("structuredContent")
            .cloned()
            .unwrap_or_else(|| text_json_fallback(&result)))
    }

    pub fn surfaces(&self) -> Result<Value> {
        let result = self.call_tool("rekkefly_surfaces", json!({}), Duration::from_secs(5))?;
        Ok(result
            .get("structuredContent")
            .cloned()
            .unwrap_or_else(|| text_json_fallback(&result)))
    }

    pub fn screenshot(&self, path: Option<&Path>) -> Result<(Vec<u8>, Value)> {
        let mut args = Map::new();
        if let Some(p) = path {
            args.insert(
                "path".into(),
                Value::String(p.to_string_lossy().into_owned()),
            );
        }
        let result =
            self.call_tool("rekkefly_screenshot", Value::Object(args), DISPATCH_TIMEOUT)?;
        let encoded = result
            .get("content")
            .and_then(Value::as_array)
            .and_then(|items| {
                items.iter().find_map(|item| {
                    (item.get("type").and_then(Value::as_str) == Some("image"))
                        .then(|| item.get("data").and_then(Value::as_str))
                        .flatten()
                })
            })
            .context("Screenshot reply did not include image data")?;
        let png = decode_base64(encoded)?;
        let meta = result
            .get("structuredContent")
            .cloned()
            .unwrap_or_else(|| text_json_fallback(&result));
        Ok((png, meta))
    }

    pub fn ui(&self, args: Value) -> Result<Value> {
        let result = self.call_tool("rekkefly_ui", args, Duration::from_secs(5))?;
        Ok(result
            .get("structuredContent")
            .cloned()
            .unwrap_or_else(|| text_json_fallback(&result)))
    }

    pub fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let (host_header, port, path) =
            parse_http_url(&self.receipt.url).context("Invalid endpoint URL")?;
        let addr = resolve_connect_addr(&host_header, port)?;
        let mut stream = TcpStream::connect_timeout(&addr, timeout.min(Duration::from_secs(2)))
            .with_context(|| format!("Connect to live Rekkefly at {}", self.receipt.url))?;
        stream.set_nodelay(true).ok();
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;

        let body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))?;
        let request = format!(
            "POST {path} HTTP/1.1\r\n\
             Host: {host_header}:{port}\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/json\r\n\
             Accept: application/json\r\n\
             MCP-Protocol-Version: {}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            self.receipt.token,
            PROTOCOL_VERSIONS[0],
            body.len()
        );
        stream.write_all(request.as_bytes())?;
        stream.write_all(&body)?;
        stream.flush()?;

        let (status, resp_body) = read_http_response(&mut stream)?;
        if status != 200 {
            let detail = String::from_utf8_lossy(&resp_body);
            bail!("HTTP {status}: {}", detail.trim());
        }
        let reply: Value =
            serde_json::from_slice(&resp_body).context("Invalid JSON-RPC response")?;
        if let Some(err) = reply.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("JSON-RPC error");
            bail!("{msg}");
        }
        reply
            .get("result")
            .cloned()
            .context("JSON-RPC reply missing result")
    }
}

fn text_json_fallback(result: &Value) -> Value {
    result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null)
}

/// Generate a 256-bit cryptographic random token encoded as 64 lowercase hex chars.
pub fn generate_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    fill_os_random(&mut bytes)?;
    let mut out = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    Ok(out)
}

fn fill_os_random(bytes: &mut [u8]) -> Result<()> {
    #[cfg(unix)]
    {
        let mut urandom =
            fs::File::open("/dev/urandom").context("Open /dev/urandom for MCP token")?;
        urandom
            .read_exact(bytes)
            .context("Read random bytes from /dev/urandom")?;
        Ok(())
    }
    #[cfg(windows)]
    {
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn SystemFunction036(buffer: *mut core::ffi::c_void, length: u32) -> u8;
        }
        // SAFETY: `bytes` is a valid, uniquely-owned mutable byte slice.
        let ok = unsafe { SystemFunction036(bytes.as_mut_ptr().cast(), bytes.len() as u32) };
        ensure!(ok != 0, "RtlGenRandom (SystemFunction036) failed");
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = bytes;
        bail!("OS cryptographic randomness is unsupported on this target")
    }
}

/// Constant-time byte slice equality to prevent timing side-channels on Bearer tokens.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u8;
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    diff == 0 && a.len() == b.len()
}

fn connect_socket_addr(bound: SocketAddr) -> SocketAddr {
    if bound.ip().is_unspecified() {
        let ip = match bound.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        };
        SocketAddr::new(ip, bound.port())
    } else {
        bound
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn write_receipt(directory: &Path, receipt: &EndpointReceipt) -> Result<PathBuf> {
    let target = directory.join(format!("{}.json", receipt.pid));
    write_receipt_at(directory, &target, receipt)?;
    Ok(target)
}

fn write_receipt_at(directory: &Path, target: &Path, receipt: &EndpointReceipt) -> Result<()> {
    fs::create_dir_all(directory)
        .with_context(|| format!("Create MCP discovery directory {}", directory.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(directory, fs::Permissions::from_mode(0o700));
    }
    let temp = directory.join(format!(
        ".{}.{}.writing",
        receipt.pid,
        unix_ns() & 0xffff_ffff
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let payload = json!({
        "pid": receipt.pid,
        "instance": receipt.instance,
        "config_path": receipt.config_path,
        "url": receipt.url,
        "token": receipt.token,
        "listen_address": receipt.listen_address,
        "remote_control": receipt.remote_control,
        "started_unix_ms": receipt.started_unix_ms,
        "protocol_version": PROTOCOL_VERSIONS[0],
        "connection": receipt.connection_json(),
    });
    {
        let mut file = options
            .open(&temp)
            .with_context(|| format!("Create temporary MCP receipt {}", temp.display()))?;
        serde_json::to_writer_pretty(&mut file, &payload)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    fs::rename(&temp, target)
        .with_context(|| format!("Commit MCP receipt {}", target.display()))?;
    Ok(())
}

fn remove_owned_receipt(path: &Path, expected: &EndpointReceipt) {
    if let Ok(bytes) = fs::read(path)
        && let Ok(on_disk) = serde_json::from_slice::<EndpointReceipt>(&bytes)
        && on_disk.pid == expected.pid
        && constant_time_eq(on_disk.token.as_bytes(), expected.token.as_bytes())
    {
        let _ = fs::remove_file(path);
    }
}

fn acceptor_loop(listener: TcpListener, conn_tx: SyncSender<TcpStream>, stop: &AtomicBool) {
    let _ = listener.set_nonblocking(true);
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                if conn_tx.send(stream).is_err() {
                    break;
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) if stop.load(Ordering::Acquire) => break,
            Err(_) => thread::sleep(Duration::from_millis(15)),
        }
    }
}

fn worker_loop(
    conn_rx: &Mutex<Receiver<TcpStream>>,
    bound: SocketAddr,
    token: &str,
    tx: &SyncSender<ExecuteCall>,
    ui: &Arc<Mutex<SharedUiState>>,
    wake: Option<&(dyn Fn() + Send + Sync)>,
    stop: &AtomicBool,
) {
    loop {
        let stream = {
            let Ok(guard) = conn_rx.lock() else {
                break;
            };
            guard.recv()
        };
        let Ok(mut stream) = stream else {
            break;
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        let _ = handle_connection(&mut stream, bound, token, tx, ui, wake);
    }
}

struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

enum ReadRequestError {
    Status(u16, String),
    Io,
}

fn read_http_request(stream: &mut TcpStream) -> std::result::Result<HttpRequest, ReadRequestError> {
    let mut reader = BufReader::with_capacity(8192, stream);
    let mut request_line = String::new();
    let n = reader
        .read_line(&mut request_line)
        .map_err(|_| ReadRequestError::Io)?;
    if n == 0 {
        return Err(ReadRequestError::Io);
    }
    if request_line.len() > MAX_HEADER_BYTES {
        return Err(ReadRequestError::Status(
            431,
            "Request line too large".into(),
        ));
    }
    let mut parts = request_line
        .trim_end_matches(['\r', '\n'])
        .split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| ReadRequestError::Status(400, "Malformed request line".into()))?
        .to_owned();
    let path = parts
        .next()
        .ok_or_else(|| ReadRequestError::Status(400, "Missing request URI".into()))?
        .to_owned();
    let version = parts
        .next()
        .ok_or_else(|| ReadRequestError::Status(400, "Missing HTTP version".into()))?;
    if !version.starts_with("HTTP/1.") {
        return Err(ReadRequestError::Status(400, "Expected HTTP/1.1".into()));
    }

    let mut total_header_bytes = request_line.len();
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|_| ReadRequestError::Io)?;
        if read == 0 {
            return Err(ReadRequestError::Status(
                400,
                "Truncated HTTP headers".into(),
            ));
        }
        total_header_bytes += read;
        if total_header_bytes > MAX_HEADER_BYTES || headers.len() >= MAX_HEADERS {
            return Err(ReadRequestError::Status(
                431,
                "Request headers exceed size limit".into(),
            ));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let (name, value) = trimmed
            .split_once(':')
            .ok_or_else(|| ReadRequestError::Status(400, "Malformed HTTP header".into()))?;
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
    }

    let content_length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| {
            v.parse::<usize>()
                .map_err(|_| ReadRequestError::Status(400, "Invalid Content-Length header".into()))
        })
        .transpose()?
        .unwrap_or(0);

    if content_length > MAX_BODY_BYTES {
        return Err(ReadRequestError::Status(
            413,
            format!("Request body exceeds {MAX_BODY_BYTES} bytes"),
        ));
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader
            .read_exact(&mut body)
            .map_err(|_| ReadRequestError::Status(400, "Truncated request body".into()))?;
    }
    Ok(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn read_http_response(stream: &mut TcpStream) -> Result<(u16, Vec<u8>)> {
    let mut reader = BufReader::with_capacity(8192, stream);
    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line)?;
    ensure!(n > 0, "Server closed connection without replying");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .context("Malformed HTTP status line")?;
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        ensure!(read > 0, "Truncated HTTP response headers");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().ok();
        }
    }
    let mut body = Vec::new();
    if let Some(len) = content_length {
        ensure!(len <= MAX_BODY_BYTES * 8, "Response body too large");
        body.resize(len, 0);
        reader.read_exact(&mut body)?;
    } else {
        reader.read_to_end(&mut body)?;
    }
    Ok((status, body))
}

pub fn valid_host_header(host_header: &str, bound: SocketAddr) -> bool {
    let host_header = host_header.trim();
    if host_header.is_empty() || host_header.contains(['/', '\\', '@', ' ', '\t']) {
        return false;
    }
    let Some((host_part, port_str)) = split_host_port(host_header) else {
        return false;
    };
    let Ok(port) = port_str.parse::<u16>() else {
        return false;
    };
    if port != bound.port() {
        return false;
    }
    let clean_host = host_part.trim_start_matches('[').trim_end_matches(']');
    if bound.ip().is_unspecified() {
        clean_host.eq_ignore_ascii_case("localhost") || clean_host.parse::<IpAddr>().is_ok()
    } else if bound.ip().is_loopback() {
        if clean_host.eq_ignore_ascii_case("localhost") {
            return true;
        }
        clean_host.parse::<IpAddr>() == Ok(bound.ip())
    } else {
        clean_host.parse::<IpAddr>() == Ok(bound.ip())
    }
}

fn split_host_port(value: &str) -> Option<(&str, &str)> {
    if value.starts_with('[') {
        let close = value.find(']')?;
        let rest = value.get(close + 1..)?.strip_prefix(':')?;
        Some((&value[..=close], rest))
    } else {
        let (h, p) = value.rsplit_once(':')?;
        (!h.contains(':')).then_some((h, p))
    }
}

fn parse_http_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port_str) = split_host_port(authority)?;
    let port = port_str.parse::<u16>().ok()?;
    Some((host.to_owned(), port, path.to_owned()))
}

fn resolve_connect_addr(host: &str, port: u16) -> Result<SocketAddr> {
    let clean = host.trim_start_matches('[').trim_end_matches(']');
    if clean.eq_ignore_ascii_case("localhost") {
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    let ip: IpAddr = clean
        .parse()
        .with_context(|| format!("Invalid endpoint host {host:?}"))?;
    Ok(SocketAddr::new(ip, port))
}

fn handle_connection(
    stream: &mut TcpStream,
    bound: SocketAddr,
    token: &str,
    tx: &SyncSender<ExecuteCall>,
    ui: &Arc<Mutex<SharedUiState>>,
    wake: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<()> {
    let req = match read_http_request(stream) {
        Ok(req) => req,
        Err(ReadRequestError::Status(code, msg)) => {
            return respond_json(stream, code, &rpc_error(Value::Null, -32600, msg));
        }
        Err(ReadRequestError::Io) => return Ok(()),
    };

    // 1. Reject browser Origin headers unconditionally (DNS rebinding / CSRF defense).
    if req.header("origin").is_some() {
        return respond_json(
            stream,
            403,
            &rpc_error(
                Value::Null,
                -32600,
                "Browser Origin headers are forbidden on Rekkefly control endpoints".into(),
            ),
        );
    }

    // 2. Validate Host header matches bound address & port.
    let Some(host) = req.header("host") else {
        return respond_json(
            stream,
            400,
            &rpc_error(Value::Null, -32600, "Missing Host header".into()),
        );
    };
    if !valid_host_header(host, bound) {
        return respond_json(
            stream,
            403,
            &rpc_error(
                Value::Null,
                -32600,
                format!("Host header {host:?} does not match listener {bound}"),
            ),
        );
    }

    // 3. Require constant-time Bearer token authentication.
    let provided_token = req
        .header("authorization")
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .map(str::trim);
    let Some(provided) = provided_token else {
        return respond_json(
            stream,
            401,
            &rpc_error(
                Value::Null,
                -32600,
                "Missing Authorization: Bearer <token> header".into(),
            ),
        );
    };
    if !constant_time_eq(provided.as_bytes(), token.as_bytes()) {
        return respond_json(
            stream,
            401,
            &rpc_error(Value::Null, -32600, "Invalid Bearer token".into()),
        );
    }

    // 4. Route path & method per Streamable HTTP MCP transport.
    let path_only = req.path.split('?').next().unwrap_or(&req.path);
    if path_only != "/mcp" {
        return respond_json(
            stream,
            404,
            &rpc_error(Value::Null, -32601, "Endpoint path is /mcp".into()),
        );
    }
    if req.method.eq_ignore_ascii_case("GET") {
        return respond_json(
            stream,
            405,
            &rpc_error(
                Value::Null,
                -32601,
                "SSE GET stream is not offered; send JSON-RPC via POST /mcp".into(),
            ),
        );
    }
    if !req.method.eq_ignore_ascii_case("POST") {
        return respond_json(
            stream,
            405,
            &rpc_error(
                Value::Null,
                -32601,
                "Method not allowed; use POST /mcp".into(),
            ),
        );
    }
    let content_type = req.header("content-type").unwrap_or("");
    if !content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("application/json")
    {
        return respond_json(
            stream,
            415,
            &rpc_error(
                Value::Null,
                -32600,
                "Content-Type must be application/json".into(),
            ),
        );
    }

    let message: Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(err) => {
            return respond_json(
                stream,
                400,
                &rpc_error(Value::Null, -32700, format!("Parse error: {err}")),
            );
        }
    };
    let Value::Object(obj) = message else {
        return respond_json(
            stream,
            400,
            &rpc_error(
                Value::Null,
                -32600,
                "Expected a single JSON-RPC 2.0 request object".into(),
            ),
        );
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return respond_json(
            stream,
            400,
            &rpc_error(Value::Null, -32600, "jsonrpc must be \"2.0\"".into()),
        );
    }
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return respond_empty(stream, 202);
    };
    let Some(id) = obj.get("id").cloned() else {
        // Notifications (such as notifications/initialized) receive 202 Accepted.
        return respond_empty(stream, 202);
    };
    if id.is_null() {
        return respond_json(
            stream,
            400,
            &rpc_error(Value::Null, -32600, "Request id must not be null".into()),
        );
    }
    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

    let response = match method {
        "initialize" => rpc_result(id, handle_initialize(&params)),
        "ping" => rpc_result(id, json!({ "server_unix_ns": unix_ns().to_string() })),
        "tools/list" => rpc_result(id, json!({ "tools": control_tools() })),
        "resources/list" => rpc_result(id, json!({ "resources": [] })),
        "prompts/list" => rpc_result(id, json!({ "prompts": [] })),
        "tools/call" => match handle_tool_call(&params, tx, ui, wake) {
            Ok(val) => rpc_result(id, val),
            Err(ProtocolOrToolError::Protocol(msg)) => rpc_error(id, -32602, msg),
            Err(ProtocolOrToolError::Gateway(code, msg)) => {
                return respond_json(stream, code, &rpc_error(id, -32603, msg));
            }
            Err(ProtocolOrToolError::Tool(msg)) => rpc_result(
                id,
                json!({
                    "content": [{ "type": "text", "text": msg }],
                    "isError": true,
                }),
            ),
        },
        other => rpc_error(id, -32601, format!("Method not found: {other}")),
    };
    respond_json(stream, 200, &response)
}

enum ProtocolOrToolError {
    Protocol(String),
    Tool(String),
    Gateway(u16, String),
}

fn handle_initialize(params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    let version = requested
        .filter(|v| PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": {
            "name": "rekkefly",
            "title": "Rekkefly Live Control",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": INSTRUCTIONS,
    })
}

fn handle_tool_call(
    params: &Value,
    tx: &SyncSender<ExecuteCall>,
    ui: &Arc<Mutex<SharedUiState>>,
    wake: Option<&(dyn Fn() + Send + Sync)>,
) -> std::result::Result<Value, ProtocolOrToolError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| ProtocolOrToolError::Protocol("tools/call requires name".into()))?;
    let tools = control_tools();
    let schema = tools
        .iter()
        .find(|t| t["name"].as_str() == Some(name))
        .ok_or_else(|| ProtocolOrToolError::Protocol(format!("Unknown tool: {name}")))?;
    let args = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return Err(ProtocolOrToolError::Protocol(
                "arguments must be an object".into(),
            ));
        }
    };
    let known = schema["inputSchema"]["properties"]
        .as_object()
        .expect("tool properties");
    if let Some(unknown) = args.keys().find(|k| !known.contains_key(*k)) {
        return Err(ProtocolOrToolError::Protocol(format!(
            "{name} has no argument {unknown:?}; valid arguments: {}",
            known.keys().cloned().collect::<Vec<_>>().join(", ")
        )));
    }

    match name {
        "rekkefly_execute" => {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(|| ProtocolOrToolError::Protocol("command is required".into()))?
                .to_owned();
            let cmd_args = args
                .get("args")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            if !cmd_args.is_object() {
                return Err(ProtocolOrToolError::Protocol(
                    "args must be an object".into(),
                ));
            }
            let (reply, rx) = mpsc::sync_channel(1);
            match tx.try_send(ExecuteCall {
                command,
                args: cmd_args,
                reply,
                deadline: Instant::now() + DISPATCH_TIMEOUT,
            }) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    return Err(ProtocolOrToolError::Gateway(
                        503,
                        "Control queue is full; retry shortly".into(),
                    ));
                }
                Err(TrySendError::Disconnected(_)) => {
                    return Err(ProtocolOrToolError::Gateway(
                        503,
                        "Rekkefly window is shutting down".into(),
                    ));
                }
            }
            if let Some(wake) = wake {
                wake();
            }
            match rx.recv_timeout(DISPATCH_TIMEOUT) {
                Ok(Ok(value)) => Ok(structured_tool_output(value)),
                Ok(Err(err)) => Err(ProtocolOrToolError::Tool(err)),
                Err(_) => Err(ProtocolOrToolError::Gateway(
                    504,
                    "Rekkefly UI thread did not respond within 10 seconds".into(),
                )),
            }
        }
        "rekkefly_surfaces" => {
            if let Some(wake) = wake {
                wake();
            }
            let state = ui.lock().unwrap();
            let value = serde_json::to_value(&state.surface)
                .map_err(|e| ProtocolOrToolError::Tool(e.to_string()))?;
            Ok(structured_tool_output(value))
        }
        "rekkefly_screenshot" => {
            let save_path = match args.get("path") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(PathBuf::from(s)),
                Some(_) => {
                    return Err(ProtocolOrToolError::Protocol(
                        "path must be a string".into(),
                    ));
                }
            };
            let (reply, rx) = mpsc::sync_channel(1);
            {
                let mut state = ui.lock().unwrap();
                let now = Instant::now();
                if state
                    .pending_capture
                    .as_ref()
                    .is_some_and(|c| now < c.deadline)
                {
                    return Err(ProtocolOrToolError::Tool(
                        "A screenshot is already pending on this window; retry shortly".into(),
                    ));
                }
                state.pending_capture = Some(PendingCapture {
                    reply,
                    deadline: now + DISPATCH_TIMEOUT,
                    requested: false,
                });
            }
            if let Some(wake) = wake {
                wake();
            }
            let raw = match rx.recv_timeout(DISPATCH_TIMEOUT) {
                Ok(Ok(raw)) => raw,
                Ok(Err(err)) => return Err(ProtocolOrToolError::Tool(err)),
                Err(_) => {
                    return Err(ProtocolOrToolError::Gateway(
                        504,
                        "Screenshot timed out waiting for viewport render".into(),
                    ));
                }
            };
            let png = encode_png(&raw).map_err(|e| ProtocolOrToolError::Tool(format!("{e:#}")))?;
            if let Some(path) = &save_path {
                crate::config::atomic_write(path, &png)
                    .map_err(|e| ProtocolOrToolError::Tool(format!("{e:#}")))?;
            }
            let meta = json!({
                "width": raw.width,
                "height": raw.height,
                "pixels_per_point": raw.pixels_per_point,
                "saved_path": save_path,
            });
            Ok(json!({
                "content": [
                    {
                        "type": "image",
                        "mimeType": "image/png",
                        "data": encode_base64(&png),
                    },
                    {
                        "type": "text",
                        "text": serde_json::to_string_pretty(&meta).unwrap_or_default(),
                    }
                ],
                "structuredContent": meta,
                "isError": false,
            }))
        }
        "rekkefly_ui" => {
            let frames = parse_ui_action(&args, &ui.lock().unwrap().surface)
                .map_err(ProtocolOrToolError::Tool)?;
            let frame_count = frames.len();
            {
                let mut state = ui.lock().unwrap();
                state.enqueue_frames(frames);
            }
            if let Some(wake) = wake {
                wake();
            }
            Ok(structured_tool_output(json!({
                "queued": true,
                "frames": frame_count,
            })))
        }
        _ => unreachable!(),
    }
}

fn parse_ui_action(
    args: &Map<String, Value>,
    surface: &SurfaceInfo,
) -> std::result::Result<Vec<Vec<UiInputStep>>, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| "action is required".to_owned())?;
    let check_xy = |x: f32, y: f32| -> std::result::Result<(), String> {
        if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
            return Err(format!("Coordinates ({x}, {y}) must be finite and >= 0"));
        }
        if let Some([_, _, w, h]) = surface.inner_rect
            && w > 0.0
            && h > 0.0
            && (x >= w || y >= h)
        {
            return Err(format!(
                "Coordinates ({x}, {y}) lie outside logical surface {w}x{h}"
            ));
        }
        Ok(())
    };
    let coord = |key: &str| -> std::result::Result<f32, String> {
        args.get(key)
            .and_then(Value::as_f64)
            .map(|v| v as f32)
            .ok_or_else(|| format!("{key} is required"))
    };
    let secondary = match args.get("button").and_then(Value::as_str) {
        None | Some("primary" | "left") => false,
        Some("secondary" | "right") => true,
        Some(other) => {
            return Err(format!(
                "button must be primary or secondary, not {other:?}"
            ));
        }
    };

    match action {
        "move" => {
            let (x, y) = (coord("x")?, coord("y")?);
            check_xy(x, y)?;
            Ok(vec![vec![UiInputStep::Move { x, y }]])
        }
        "press" => {
            let (x, y) = (coord("x")?, coord("y")?);
            check_xy(x, y)?;
            Ok(vec![vec![
                UiInputStep::Move { x, y },
                UiInputStep::Button {
                    x,
                    y,
                    secondary,
                    pressed: true,
                },
            ]])
        }
        "release" => {
            let (x, y) = (coord("x")?, coord("y")?);
            check_xy(x, y)?;
            Ok(vec![vec![
                UiInputStep::Move { x, y },
                UiInputStep::Button {
                    x,
                    y,
                    secondary,
                    pressed: false,
                },
            ]])
        }
        "click" => {
            let (x, y) = (coord("x")?, coord("y")?);
            check_xy(x, y)?;
            Ok(vec![
                vec![
                    UiInputStep::Move { x, y },
                    UiInputStep::Button {
                        x,
                        y,
                        secondary,
                        pressed: true,
                    },
                ],
                vec![UiInputStep::Button {
                    x,
                    y,
                    secondary,
                    pressed: false,
                }],
            ])
        }
        "drag" => {
            let (x, y) = (coord("x")?, coord("y")?);
            let (to_x, to_y) = (coord("to_x")?, coord("to_y")?);
            check_xy(x, y)?;
            check_xy(to_x, to_y)?;
            let mid_x = (x + to_x) * 0.5;
            let mid_y = (y + to_y) * 0.5;
            Ok(vec![
                vec![
                    UiInputStep::Move { x, y },
                    UiInputStep::Button {
                        x,
                        y,
                        secondary,
                        pressed: true,
                    },
                ],
                vec![UiInputStep::Move { x: mid_x, y: mid_y }],
                vec![
                    UiInputStep::Move { x: to_x, y: to_y },
                    UiInputStep::Button {
                        x: to_x,
                        y: to_y,
                        secondary,
                        pressed: false,
                    },
                ],
            ])
        }
        "scroll" => {
            let x = args.get("x").and_then(Value::as_f64).unwrap_or(16.0) as f32;
            let y = args.get("y").and_then(Value::as_f64).unwrap_or(16.0) as f32;
            let dx = args.get("dx").and_then(Value::as_f64).unwrap_or(0.0) as f32;
            let dy = args.get("dy").and_then(Value::as_f64).unwrap_or(0.0) as f32;
            check_xy(x, y)?;
            Ok(vec![vec![UiInputStep::Scroll { x, y, dx, dy }]])
        }
        "key" => {
            let key = args
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| "key is required for action=\"key\"".to_owned())?
                .to_owned();
            validate_key_name(&key)?;
            let ctrl = args.get("ctrl").and_then(Value::as_bool).unwrap_or(false);
            let shift = args.get("shift").and_then(Value::as_bool).unwrap_or(false);
            let alt = args.get("alt").and_then(Value::as_bool).unwrap_or(false);
            let command = args.get("command").and_then(Value::as_bool).unwrap_or(ctrl);
            Ok(vec![
                vec![UiInputStep::Key {
                    key: key.clone(),
                    pressed: true,
                    ctrl,
                    shift,
                    alt,
                    command,
                }],
                vec![UiInputStep::Key {
                    key,
                    pressed: false,
                    ctrl,
                    shift,
                    alt,
                    command,
                }],
            ])
        }
        "text" => {
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "text is required for action=\"text\"".to_owned())?
                .to_owned();
            Ok(vec![vec![UiInputStep::Text(text)]])
        }
        other => Err(format!(
            "Unsupported UI action {other:?}; expected click, move, press, release, drag, scroll, key, or text"
        )),
    }
}

fn validate_key_name(name: &str) -> std::result::Result<(), String> {
    let valid = matches!(
        name,
        "Enter"
            | "Escape"
            | "Tab"
            | "Space"
            | "Backspace"
            | "Delete"
            | "ArrowUp"
            | "ArrowDown"
            | "ArrowLeft"
            | "ArrowRight"
            | "."
            | "Period"
            | "1"
            | "2"
            | "3"
            | "4"
            | "d"
            | "D"
            | "n"
            | "N"
            | "o"
            | "O"
            | "r"
            | "R"
            | "s"
            | "S"
            | "z"
            | "Z"
    );
    if valid {
        Ok(())
    } else {
        Err(format!(
            "Unsupported key {name:?}; use Enter, Escape, Tab, Space, Backspace, Delete, ArrowUp/Down/Left/Right, Period, 1-4, or D/N/O/R/S/Z"
        ))
    }
}

/// Encode raw RGBA pixels as a PNG image.
pub fn encode_png(raw: &RawScreenshot) -> Result<Vec<u8>> {
    use image::ImageEncoder as _;
    ensure!(
        raw.rgba.len() == raw.width as usize * raw.height as usize * 4,
        "RGBA buffer size mismatch ({} bytes for {}x{})",
        raw.rgba.len(),
        raw.width,
        raw.height
    );
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(
            &raw.rgba,
            raw.width,
            raw.height,
            image::ExtendedColorType::Rgba8,
        )
        .context("Encode screenshot PNG")?;
    Ok(out)
}

/// Standard RFC 4648 base64 encoder.
pub fn encode_base64(bytes: &[u8]) -> String {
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
                out.push(TABLE[((n >> (18 - 6 * k)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Standard RFC 4648 base64 decoder.
pub fn decode_base64(encoded: &str) -> Result<Vec<u8>> {
    let clean: Vec<u8> = encoded
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let (chunks, remainder) = clean.as_chunks::<4>();
    ensure!(remainder.is_empty(), "Invalid base64 length");
    let val = |b: u8| -> Result<u8> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => bail!("Invalid base64 character"),
        }
    };
    let mut out = Vec::with_capacity(chunks.len() * 3);
    for chunk in chunks {
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        ensure!(pad <= 2, "Invalid base64 padding");
        let a = val(chunk[0])? as u32;
        let b = val(chunk[1])? as u32;
        let c = if chunk[2] == b'=' {
            0
        } else {
            val(chunk[2])? as u32
        };
        let d = if chunk[3] == b'=' {
            0
        } else {
            val(chunk[3])? as u32
        };
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((triple >> 16) & 0xff) as u8);
        if pad < 2 {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if pad < 1 {
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}

fn structured_tool_output(value: Value) -> Value {
    let text = serde_json::to_string_pretty(&value).unwrap_or_default();
    let mut out = json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false,
    });
    if value.is_object() {
        out["structuredContent"] = value;
    }
    out
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn rpc_error(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn respond_json(stream: &mut TcpStream, code: u16, body: &Value) -> Result<()> {
    let bytes = serde_json::to_vec(body)?;
    let reason = http_reason(code);
    write!(
        stream,
        "HTTP/1.1 {code} {reason}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        bytes.len()
    )?;
    stream.write_all(&bytes)?;
    stream.flush()?;
    Ok(())
}

fn respond_empty(stream: &mut TcpStream, code: u16) -> Result<()> {
    let reason = http_reason(code);
    write!(
        stream,
        "HTTP/1.1 {code} {reason}\r\n\
         Content-Length: 0\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n"
    )?;
    stream.flush()?;
    Ok(())
}

fn http_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Gateway Timeout",
    }
}

/// JSON Schemas of the tools served by the live HTTP MCP endpoint.
pub fn control_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "rekkefly_execute",
            "title": "Execute live Rekkefly command",
            "description": "Execute a live operational command on this Rekkefly window/rig: status, get_config, update_config, start, stop, pause, resume, step, retry_camera, record_start, record_stop, save_background, load_background, window_layout, set_view, or snapshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "enum": [
                            "status",
                            "get_config",
                            "update_config",
                            "start",
                            "stop",
                            "pause",
                            "resume",
                            "step",
                            "retry_camera",
                            "record_start",
                            "record_stop",
                            "save_background",
                            "load_background",
                            "window_layout",
                            "set_view",
                            "snapshot"
                        ],
                        "description": "The live command to run on the GUI/engine thread."
                    },
                    "args": {
                        "type": "object",
                        "description": "Command-specific JSON arguments."
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            },
            "annotations": {
                "title": "Execute live Rekkefly command",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            }
        }),
        json!({
            "name": "rekkefly_surfaces",
            "title": "Inspect native GUI viewport",
            "description": "Return viewport title, inner_rect, outer_rect, monitor_size, pixels_per_point, and open panels.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "annotations": {
                "title": "Inspect native GUI viewport",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }
        }),
        json!({
            "name": "rekkefly_screenshot",
            "title": "Capture rendered GUI window PNG",
            "description": "Capture the rendered Rekkefly GUI viewport as a PNG image (encoded off the UI thread) and optionally save it to disk.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Optional file path where the PNG screenshot will also be saved."
                    }
                },
                "additionalProperties": false
            },
            "annotations": {
                "title": "Capture rendered GUI window PNG",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }
        }),
        json!({
            "name": "rekkefly_ui",
            "title": "Send synthetic GUI input",
            "description": "Inject logical egui input events (click, move, press, release, drag, scroll, key, text) into the Rekkefly window. Coordinates are logical points (divide physical screenshot pixels by pixels_per_point).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["click", "move", "press", "release", "drag", "scroll", "key", "text"],
                        "description": "Input gesture to inject."
                    },
                    "x": { "type": "number", "description": "Logical X coordinate." },
                    "y": { "type": "number", "description": "Logical Y coordinate." },
                    "to_x": { "type": "number", "description": "Drag destination logical X coordinate." },
                    "to_y": { "type": "number", "description": "Drag destination logical Y coordinate." },
                    "dx": { "type": "number", "description": "Horizontal scroll delta in logical points." },
                    "dy": { "type": "number", "description": "Vertical scroll delta in logical points." },
                    "button": {
                        "type": "string",
                        "enum": ["primary", "secondary"],
                        "description": "Mouse button (default primary)."
                    },
                    "key": { "type": "string", "description": "Key name for action=key (e.g. Space, Escape, Enter, ArrowRight, S, Z)." },
                    "text": { "type": "string", "description": "Text payload for action=text." },
                    "ctrl": { "type": "boolean", "description": "Control modifier." },
                    "shift": { "type": "boolean", "description": "Shift modifier." },
                    "alt": { "type": "boolean", "description": "Alt/Option modifier." },
                    "command": { "type": "boolean", "description": "Platform command modifier (Cmd on macOS, Ctrl elsewhere)." }
                },
                "required": ["action"],
                "additionalProperties": false
            },
            "annotations": {
                "title": "Send synthetic GUI input",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            }
        }),
    ]
}

#[cfg(feature = "gui")]
pub mod gui_bridge {
    use super::{RawScreenshot, SharedUiState, UiInputStep};
    use eframe::egui::{
        self, Context, Event, FullOutput, Key, Modifiers, PointerButton, Pos2, RawInput, Ui, Vec2,
    };
    use std::sync::{Arc, Mutex};

    pub const SCREENSHOT_TAG: &str = "rekkefly-mcp";

    /// `egui::Plugin` draining `UiInputStep` queues before each pass and
    /// capturing viewport metadata + `rekkefly_screenshot` buffers at pass end.
    pub struct AgentUi {
        shared: Arc<Mutex<SharedUiState>>,
    }

    impl AgentUi {
        pub fn new(shared: Arc<Mutex<SharedUiState>>) -> Self {
            Self { shared }
        }
    }

    impl egui::Plugin for AgentUi {
        fn debug_name(&self) -> &'static str {
            "rekkefly-agent-ui"
        }

        fn input_hook(&mut self, _ctx: &Context, input: &mut RawInput) {
            let Ok(mut state) = self.shared.lock() else {
                return;
            };
            if let Some(steps) = state.pop_frame_inputs() {
                for step in steps {
                    if let Some(event) = to_egui_event(step) {
                        input.events.push(event);
                    }
                }
                input.focused = true;
            }
        }

        fn on_begin_pass(&mut self, ui: &mut Ui) {
            let should_capture = self
                .shared
                .lock()
                .map(|mut s| s.take_screenshot_request())
                .unwrap_or(false);
            if should_capture {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::new(
                        SCREENSHOT_TAG,
                    )));
            }
        }

        fn on_end_pass(&mut self, ui: &mut Ui) {
            let ctx = ui.ctx();
            let content = ctx.content_rect();
            let ppp = ctx.pixels_per_point();
            let (vp_title, inner_rect, outer_rect, monitor_size, screenshot) = ctx.input(|i| {
                let vp = i.viewport();
                let to_arr4 = |r: egui::Rect| [r.min.x, r.min.y, r.width(), r.height()];
                let shot = i.events.iter().find_map(|event| match event {
                    Event::Screenshot {
                        image, user_data, ..
                    } if user_data
                        .data
                        .as_ref()
                        .and_then(|d| d.downcast_ref::<&'static str>())
                        == Some(&SCREENSHOT_TAG) =>
                    {
                        Some(image.clone())
                    }
                    _ => None,
                });
                (
                    vp.title.clone(),
                    vp.inner_rect.map(to_arr4),
                    vp.outer_rect.map(to_arr4),
                    vp.monitor_size.map(|s| [s.x, s.y]),
                    shot,
                )
            });

            if let Ok(mut state) = self.shared.lock() {
                if let Some(title) = vp_title {
                    state.surface.title = title;
                }
                state.surface.inner_rect = inner_rect.or_else(|| {
                    (content.width() > 0.0 && content.height() > 0.0).then_some([
                        content.min.x,
                        content.min.y,
                        content.width(),
                        content.height(),
                    ])
                });
                state.surface.outer_rect = outer_rect;
                state.surface.monitor_size = monitor_size;
                state.surface.pixels_per_point = ppp;
                state.has_rendered = true;

                if let Some(image) = screenshot {
                    let rgba: Vec<u8> = image.pixels.iter().flat_map(|p| p.to_array()).collect();
                    state.fulfill_screenshot(Ok(RawScreenshot {
                        width: image.size[0] as u32,
                        height: image.size[1] as u32,
                        rgba,
                        pixels_per_point: ppp,
                    }));
                }
                if state.has_pending_inputs() {
                    ctx.request_repaint();
                }
            }
        }

        fn output_hook(&mut self, _ctx: &Context, _output: &mut FullOutput) {}
    }

    fn to_egui_event(step: UiInputStep) -> Option<Event> {
        match step {
            UiInputStep::Move { x, y } => Some(Event::PointerMoved(Pos2::new(x, y))),
            UiInputStep::Button {
                x,
                y,
                secondary,
                pressed,
            } => Some(Event::PointerButton {
                pos: Pos2::new(x, y),
                button: if secondary {
                    PointerButton::Secondary
                } else {
                    PointerButton::Primary
                },
                pressed,
                modifiers: Modifiers::default(),
            }),
            UiInputStep::Scroll { dx, dy, .. } => Some(Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(dx, dy),
                phase: egui::TouchPhase::Move,
                modifiers: Modifiers::default(),
            }),
            UiInputStep::Key {
                key,
                pressed,
                ctrl,
                shift,
                alt,
                command,
            } => {
                let parsed = parse_egui_key(&key)?;
                let modifiers = Modifiers {
                    alt,
                    ctrl,
                    shift,
                    mac_cmd: cfg!(target_os = "macos") && command,
                    command,
                };
                Some(Event::Key {
                    key: parsed,
                    physical_key: Some(parsed),
                    pressed,
                    repeat: false,
                    modifiers,
                })
            }
            UiInputStep::Text(text) => Some(Event::Text(text)),
        }
    }

    fn parse_egui_key(name: &str) -> Option<Key> {
        Some(match name {
            "Enter" => Key::Enter,
            "Escape" => Key::Escape,
            "Tab" => Key::Tab,
            "Space" => Key::Space,
            "Backspace" => Key::Backspace,
            "Delete" => Key::Delete,
            "ArrowUp" => Key::ArrowUp,
            "ArrowDown" => Key::ArrowDown,
            "ArrowLeft" => Key::ArrowLeft,
            "ArrowRight" => Key::ArrowRight,
            "." | "Period" => Key::Period,
            "1" => Key::Num1,
            "2" => Key::Num2,
            "3" => Key::Num3,
            "4" => Key::Num4,
            "d" | "D" => Key::D,
            "n" | "N" => Key::N,
            "o" | "O" => Key::O,
            "r" | "R" => Key::R,
            "s" | "S" => Key::S,
            "z" | "Z" => Key::Z,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_post(
        addr: SocketAddr,
        path: &str,
        extra_headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut req = format!("POST {path} HTTP/1.1\r\n");
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str(&format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
        stream.write_all(req.as_bytes()).unwrap();
        let (code, bytes) = read_http_response(&mut stream).unwrap();
        (code, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[test]
    fn token_is_64_hex_and_constant_time_eq_is_exact() {
        let a = generate_token().unwrap();
        let b = generate_token().unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert!(constant_time_eq(a.as_bytes(), a.as_bytes()));
        assert!(!constant_time_eq(a.as_bytes(), b.as_bytes()));
        assert!(!constant_time_eq(b"short", b"shorter"));
        let raw = b"\x89PNG\r\n\x1a\nhello";
        assert_eq!(decode_base64(&encode_base64(raw)).unwrap(), raw);
    }

    #[test]
    fn rejects_origin_bad_host_and_bad_bearer_token() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::start(ServerOptions {
            bind_addr: Some("127.0.0.1:0".parse().unwrap()),
            instance: "test-rig".into(),
            config_path: dir.path().join("rig.toml"),
            receipt_directory: Some(dir.path().join("mcp")),
            wake: None,
        })
        .unwrap();
        let addr = server.local_addr();
        let receipt = server.receipt();
        let host = addr.to_string();
        let auth = format!("Bearer {}", receipt.token);
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

        // Browser Origin header -> 403
        let (code, _) = raw_post(
            addr,
            "/mcp",
            &[
                ("Host", &host),
                ("Origin", "http://evil.example"),
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            ping,
        );
        assert_eq!(code, 403);

        // Wrong Host header -> 403
        let (code, _) = raw_post(
            addr,
            "/mcp",
            &[
                ("Host", "evil.example:17871"),
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            ping,
        );
        assert_eq!(code, 403);

        // Missing or wrong Bearer token -> 401
        let (code, _) = raw_post(
            addr,
            "/mcp",
            &[
                ("Host", &host),
                ("Authorization", "Bearer deadbeef"),
                ("Content-Type", "application/json"),
            ],
            ping,
        );
        assert_eq!(code, 401);

        // Valid authenticated ping -> 200
        let (code, body) = raw_post(
            addr,
            "/mcp",
            &[
                ("Host", &host),
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            ping,
        );
        assert_eq!(code, 200, "{body}");
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert!(parsed["result"]["server_unix_ns"].is_string());
    }

    #[test]
    fn discovery_prunes_dead_receipts_and_roundtrips_execute_and_drop() {
        let dir = tempfile::tempdir().unwrap();
        let mcp_dir = dir.path().join("mcp");
        fs::create_dir_all(&mcp_dir).unwrap();

        // Pick a closed ephemeral port for a fake crashed process receipt.
        let closed_port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let stale = EndpointReceipt {
            pid: u32::MAX - 1,
            instance: "crashed-rig".into(),
            config_path: dir.path().join("crashed.toml"),
            url: format!("http://127.0.0.1:{closed_port}/mcp"),
            token: "0".repeat(64),
            listen_address: format!("127.0.0.1:{closed_port}"),
            remote_control: false,
            started_unix_ms: 1,
        };
        let stale_path = write_receipt(&mcp_dir, &stale).unwrap();
        assert!(stale_path.is_file());

        let (wake_tx, wake_rx) = mpsc::channel();
        let server = Server::start(ServerOptions {
            bind_addr: Some("127.0.0.1:0".parse().unwrap()),
            instance: "live-rig".into(),
            config_path: dir.path().join("live.toml"),
            receipt_directory: Some(mcp_dir.clone()),
            wake: Some(Arc::new(move || {
                let _ = wake_tx.send(());
            })),
        })
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(mcp_dir.join(format!("{}.json", std::process::id())))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let found = discover_instances_in(&mcp_dir);
        assert!(!stale_path.exists(), "dead PID receipt must be pruned");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].instance, "live-rig");

        let client = Client::new(found[0].clone());
        let init = client
            .request(
                "initialize",
                json!({ "protocolVersion": "2025-11-25", "capabilities": {} }),
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(init["protocolVersion"], "2025-11-25");

        let handle = thread::spawn(move || client.execute("status", json!({ "detail": true })));
        wake_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        server.poll(|cmd, args| {
            assert_eq!(cmd, "status");
            assert_eq!(args["detail"], true);
            Ok(json!({ "rig": "live-rig", "running": true }))
        });
        let status = handle.join().unwrap().unwrap();
        assert_eq!(status["rig"], "live-rig");
        assert_eq!(status["running"], true);

        let live_receipt_path = mcp_dir.join(format!("{}.json", std::process::id()));
        assert!(live_receipt_path.is_file());
        drop(server);
        assert!(
            !live_receipt_path.exists(),
            "Drop must clean up receipt file"
        );
    }
}
