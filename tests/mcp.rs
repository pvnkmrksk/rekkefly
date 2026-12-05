//! The MCP server, driven the way an agent's client drives it: the real
//! binary over stdio, one JSON-RPC message per line.
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}
impl Client {
    fn start(directory: &Path) -> Self {
        let state_dir = directory.join("_state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_rekkefly"))
            .args(["mcp", "--config-dir"])
            .arg(directory)
            .env("REKKEFLY_STATE_DIR", &state_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next: 1,
        }
    }
    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }
    fn receive(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    }
    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let reply = self.receive();
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], id);
        reply
    }
    /// A tool's structured result; panics if the tool reports an error.
    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        let result = &reply["result"];
        assert_eq!(result["isError"], false, "{name}: {reply}");
        result["structuredContent"].clone()
    }
    fn fails(&mut self, name: &str, arguments: Value) -> String {
        let reply = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        assert_eq!(
            reply["result"]["isError"], true,
            "{name} should fail: {reply}"
        );
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}
fn moth() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("samples/bogong-moth.avi")
        .to_string_lossy()
        .into_owned()
}

#[test]
fn an_agent_can_configure_run_watch_and_stop_a_rig() {
    let dir = tempfile::tempdir().unwrap();
    let mut client = Client::start(dir.path());
    // Handshake: the client's protocol version is accepted.
    let init = client.request(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
               "clientInfo": {"name": "test", "version": "1"}}),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "rekkefly");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    assert!(
        init["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("L−R")
    );
    client.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    assert_eq!(client.request("ping", json!({}))["result"], json!({}));
    let tools = client.request("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for expected in [
        "list_cameras",
        "list_instances",
        "start_rig",
        "rig_status",
        "control_rig",
        "gui_inspect",
        "snapshot",
        "update_config",
        "record",
        "track_video",
        "evaluate_tracking",
    ] {
        assert!(names.contains(&expected), "{names:?}");
    }
    #[cfg(feature = "camera")]
    {
        let cameras = client.call("list_cameras", json!({}));
        assert!(cameras["cameras"].is_array() && cameras["devices"].is_array());
    }
    #[cfg(not(feature = "camera"))]
    {
        let err = client.fails("list_cameras", json!({}));
        assert!(err.contains("camera"), "{err}");
    }

    // Make a quiet rig config, then move its head marker.
    let made = client.call(
        "update_config",
        json!({"config": "arena-1", "create": true,
               "changes": {"output": {"enabled": false, "zmq_enabled": false}}}),
    );
    assert_eq!(made["config"]["instance"], "arena-1");
    assert!(dir.path().join("arena-1.toml").is_file());
    let moved = client.call(
        "update_config",
        json!({"config": "arena-1", "changes": {"head": {"x": 318.0}}}),
    );
    assert_eq!(moved["config"]["head"]["x"], 318.0);
    // Invalid values are rejected and nothing is written.
    let error = client.fails(
        "update_config",
        json!({"config": "arena-1", "changes": {"tracking": {"left": {"span_deg": 999}}}}),
    );
    assert!(error.contains("span"), "{error}");
    let error = client.fails(
        "update_config",
        json!({"config": "arena-1", "changes": {"tracking": {"left": {"spike_width": 5}}}}),
    );
    assert!(error.contains("spike_width"), "typos are named: {error}");
    let listed = client.call("list_configs", json!({}));
    assert_eq!(listed["configs"][0]["status"], "available");

    // Run it on the simulated fly, watch it, look at it, stop it.
    let started = client.call(
        "start_rig",
        json!({"config": "arena-1", "demo": true, "label": "agent-run"}),
    );
    assert_eq!(started["rig"], "agent-run");
    assert!(started["error"].is_null(), "{started}");
    let status = client.call("rig_status", json!({"rig": "agent-run"}));
    assert!(status["angles_deg"]["left"].is_number(), "{status}");
    assert!(status["frames"].as_u64().unwrap() > 0);
    assert_eq!(status["source_kind"], "demo");
    assert_eq!(status["source_fallback"], false);
    assert_eq!(status["session_id"].as_str().unwrap().len(), 32);
    assert!(status["outputs"]["zmq_subscribers"].is_u64());
    let listed = client.call("list_configs", json!({}));
    assert_eq!(listed["configs"][0]["status"], "running here as agent-run");
    let reply = client.request(
        "tools/call",
        json!({"name": "snapshot", "arguments": {"rig": "agent-run", "width": 320}}),
    );
    let image = &reply["result"]["content"][0];
    assert_eq!(image["type"], "image");
    assert_eq!(image["mimeType"], "image/jpeg");
    assert!(
        image["data"].as_str().unwrap().starts_with("/9j/"),
        "a JPEG"
    );
    // Every frame of a one-second trial, summarised and saved.
    let csv = dir.path().join("trial.csv");
    let trial = client.call(
        "measure",
        json!({"rig": "agent-run", "seconds": 1.0, "csv": csv}),
    );
    let frames = trial["frames"].as_u64().unwrap();
    // The simulated fly, like a camera, skips exposures when the computer
    // falls behind (slow debug runners do); those gaps are reported. So a
    // second of its 30 frames/s is the frames kept plus those skipped. That
    // no frame is lost on the way is tested in tests/sources.rs.
    let skipped = trial["skipped_frames"].as_u64().unwrap();
    assert!(frames > 0 && frames + skipped >= 20, "{trial}");
    assert_eq!(trial["angles_deg"]["left_minus_right"]["valid"], frames);
    let rows = std::fs::read_to_string(&csv).unwrap().lines().count() as u64;
    assert_eq!(rows, frames + 1, "a header and one row per frame");
    // A live change reaches the running rig at once.
    let applied = client.call(
        "update_config",
        json!({"config": "arena-1", "changes": {"tracking": {"left": {"spike_width_deg": 6.0}}}}),
    );
    assert!(
        applied["note"].as_str().unwrap().contains("applied"),
        "{applied}"
    );
    let instances = client.call("list_instances", json!({}));
    assert_eq!(instances["instances"][0]["kind"], "headless_mcp");
    assert_eq!(instances["instances"][0]["instance"], "agent-run");

    // Operational controls: pause, single-frame step, resume.
    let paused = client.call(
        "control_rig",
        json!({"rig": "agent-run", "command": "pause"}),
    );
    assert_eq!(paused["paused"], true);
    let paused_frames = paused["frames"].as_u64().unwrap();
    let stepped = client.call(
        "control_rig",
        json!({"rig": "agent-run", "command": "step"}),
    );
    assert_eq!(stepped["paused"], true);
    assert!(stepped["frames"].as_u64().unwrap() > paused_frames);
    let resumed = client.call(
        "control_rig",
        json!({"rig": "agent-run", "command": "resume"}),
    );
    assert_eq!(resumed["paused"], false);

    // Record a take with metadata sidecar and verify full finalization drain on stop.
    let rec_dir = dir.path().join("take-01");
    let rec_started = client.call(
        "record",
        json!({
            "rig": "agent-run",
            "enabled": true,
            "directory": rec_dir,
            "format": "mjpeg",
            "recording_metadata": {"experimenter": "agent", "fly_id": 7}
        }),
    );
    assert_eq!(rec_started["recording"]["active"], true);
    assert!(
        rec_started["recording"]["frames_accepted"]
            .as_u64()
            .unwrap()
            > 0
    );
    let take_dir = Path::new(rec_started["recording"]["directory"].as_str().unwrap());
    assert!(take_dir.starts_with(&rec_dir));
    assert!(take_dir.join("recording_metadata.json").is_file());
    assert!(take_dir.join("recording.json").is_file());
    assert!(take_dir.join("recording-events.jsonl").is_file());
    let rec_manifest: Value =
        serde_json::from_slice(&std::fs::read(take_dir.join("recording.json")).unwrap()).unwrap();
    assert_eq!(
        rec_manifest["recording_metadata"]["tags"]["experimenter"],
        "agent"
    );
    assert_eq!(rec_manifest["recording_metadata"]["tags"]["fly_id"], "7");
    let rec_stopped = client.call("record", json!({"rig": "agent-run", "enabled": false}));
    assert_eq!(rec_stopped["recording"]["active"], false);
    assert_eq!(rec_stopped["recording"]["finalized"], true);
    assert_eq!(
        rec_stopped["recording"]["frames_accepted"],
        rec_stopped["recording"]["frames_written"]
    );
    assert!(take_dir.join("completion.json").is_file());

    let stopped = client.call("stop_rig", json!({"rig": "agent-run"}));
    assert_eq!(stopped["stopped"][0]["running"], false);
    let error = client.fails("rig_status", json!({"rig": "agent-run"}));
    assert!(error.contains("No rig"), "{error}");

    // Offline: track, look at and cut the moth video.
    let summary = client.call("track_video", json!({"video": moth(), "frames": 60}));
    assert_eq!(summary["frames"], 60);
    assert_eq!(summary["video_markers"], true);
    assert!(summary["left_minus_right"]["mean"].is_number());
    let shot = client.call(
        "snapshot",
        json!({"video": moth(), "frame": 250, "include_profiles": true}),
    );
    assert_eq!(shot["own_markers"], true);
    assert_eq!(shot["frame"], 250);
    assert!(shot["angles_deg"]["right"].is_number());
    assert!(shot["profiles"]["left"]["profile"].is_array());
    assert!(shot["profiles"]["left"]["gradients"].is_array());
    assert!(shot["profiles"]["left"]["peak_gradient"].is_number());
    let out = dir.path().join("cut.avi");
    let cut = client.call(
        "clip_video",
        json!({"input": moth(), "output": out, "duration": 1.0, "quality": 60}),
    );
    assert_eq!(cut["frames"], 30);
    let error = client.fails("clip_video", json!({"input": moth(), "output": out}));
    assert!(error.contains("already exists"), "{error}");

    // Protocol errors: unknown tools, unknown arguments, unknown methods.
    let reply = client.request("tools/call", json!({"name": "fly_away", "arguments": {}}));
    assert_eq!(reply["error"]["code"], -32602);
    let reply = client.request(
        "tools/call",
        json!({"name": "rig_status", "arguments": {"rigg": "x"}}),
    );
    assert!(reply["error"]["message"].as_str().unwrap().contains("rigg"));
    assert_eq!(
        client.request("resources/read", json!({}))["error"]["code"],
        -32601
    );
    client.send(&json!("not a request"));
    assert_eq!(client.receive()["error"]["code"], -32600);
    writeln!(client.stdin, "{{not json").unwrap();
    client.stdin.flush().unwrap();
    assert_eq!(client.receive()["error"]["code"], -32700);

    // Closing stdin ends the server cleanly.
    drop(client.stdin);
    assert!(client.child.wait().unwrap().success());
}
#[test]
fn unknown_protocol_versions_get_the_newest() {
    let dir = tempfile::tempdir().unwrap();
    let mut client = Client::start(dir.path());
    let init = client.request("initialize", json!({"protocolVersion": "1999-01-01"}));
    assert_eq!(
        init["result"]["protocolVersion"],
        rekkefly::mcp::PROTOCOL_VERSIONS[0]
    );
    // A batch gets one reply per request.
    client.send(&json!([
        {"jsonrpc": "2.0", "id": "a", "method": "ping"},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": "b", "method": "tools/list"}
    ]));
    let replies = client.receive();
    assert_eq!(replies.as_array().unwrap().len(), 2);
    drop(client.stdin);
    assert!(client.child.wait().unwrap().success());
}

#[test]
fn evaluate_tracking_measures_synthetic_intrusions_and_real_video() {
    let dir = tempfile::tempdir().unwrap();
    let mut client = Client::start(dir.path());
    client.request("initialize", json!({"protocolVersion": "2025-11-25"}));

    let synth = client.call(
        "evaluate_tracking",
        json!({"scenario": "legs_kicks", "frames": 30}),
    );
    assert_eq!(synth["mode"], "synthetic_ground_truth");
    assert_eq!(synth["frames_per_scenario"], 30);
    let first = &synth["scenarios"][0];
    assert_eq!(first["scenario"], "legs_kicks");
    assert!(first["median_error_deg"].as_f64().unwrap() < 4.0, "{synth}");
    assert!(first["timing"]["mean_us"].is_number(), "{synth}");

    let video = client.call("evaluate_tracking", json!({"video": moth(), "frames": 25}));
    assert_eq!(video["mode"], "video");
    assert_eq!(video["summary"]["frames"], 25);

    drop(client.stdin);
    assert!(client.child.wait().unwrap().success());
}

#[test]
fn stdio_mcp_discovers_and_controls_live_gui_http_instance() {
    use rekkefly::{
        config::Config,
        control::{RawScreenshot, Server, ServerOptions, SurfaceInfo},
    };
    use std::{
        net::{Ipv4Addr, SocketAddr},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::Duration,
    };

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("vr-gui.toml");
    let mut initial = Config {
        instance: "VR1".into(),
        ..Config::default()
    };
    initial.output.enabled = false;
    initial.output.zmq_enabled = false;
    initial.save(&cfg_path).unwrap();

    let live_cfg = Arc::new(Mutex::new(initial));
    let last_grid = Arc::new(Mutex::new(Value::Null));
    let server = Server::start(ServerOptions {
        bind_addr: Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))),
        instance: "VR1".into(),
        config_path: cfg_path.clone(),
        receipt_directory: Some(dir.path().join("_state/mcp")),
        wake: None,
    })
    .unwrap();
    let ui_state = server.ui_state();
    {
        let mut guard = ui_state.lock().unwrap();
        guard.set_surface(SurfaceInfo {
            title: "VR1 · ZMQ 5556 · Demo".into(),
            instance: "VR1".into(),
            config_path: cfg_path.clone(),
            inner_rect: Some([12.0, 24.0, 640.0, 480.0]),
            outer_rect: Some([12.0, 4.0, 640.0, 508.0]),
            monitor_size: Some([1920.0, 1080.0]),
            pixels_per_point: 2.0,
            open_panels: vec!["plots".into()],
        });
    }

    let stop_pump = Arc::new(AtomicBool::new(false));
    let pump_stop = stop_pump.clone();
    let pump_cfg = live_cfg.clone();
    let pump_grid = last_grid.clone();
    let pump_path = cfg_path.clone();
    let pump = thread::spawn(move || {
        let pump_server = server;
        while !pump_stop.load(Ordering::Relaxed) {
            pump_server.poll(|command, args| match command {
                "status" => {
                    let cfg = pump_cfg.lock().unwrap();
                    Ok(json!({
                        "rig": cfg.instance,
                        "mode": "gui",
                        "config": pump_path,
                        "running": true,
                        "paused": false,
                        "frames": 42,
                        "angles_deg": {"left": -18.5, "right": 14.2, "left_minus_right": -32.7},
                        "recording": {"active": false, "finalized": true, "frames_accepted": 0, "frames_written": 0},
                    }))
                }
                "get_config" => {
                    let cfg = pump_cfg.lock().unwrap();
                    Ok(json!({
                        "path": pump_path,
                        "config": *cfg,
                        "toml": std::fs::read_to_string(&pump_path).unwrap_or_default(),
                    }))
                }
                "update_config" => {
                    let mut cfg = pump_cfg.lock().unwrap();
                    if let Some(x) = args["changes"]["head"]["x"].as_f64() {
                        cfg.head.x = x as f32;
                    }
                    cfg.save(&pump_path).map_err(|e| e.to_string())?;
                    Ok(json!({
                        "path": pump_path,
                        "config": *cfg,
                        "saved": true,
                        "note": "Applied live to GUI window VR1 and saved",
                    }))
                }
                "window_layout" => {
                    *pump_grid.lock().unwrap() = args.clone();
                    Ok(json!({"rig": "VR1", "mode": "gui", "layout": args}))
                }
                "snapshot" => {
                    // Minimal valid 1x1 grayscale JPEG in base64 isn't needed if we encode via image crate:
                    let mut jpeg = Vec::new();
                    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80)
                        .encode(&[24u8, 30, 42], 1, 1, image::ExtendedColorType::Rgb8)
                        .unwrap();
                    Ok(json!({
                        "rig": "VR1",
                        "frames": 42,
                        "angles_deg": {"left": -18.5, "right": 14.2},
                        "profiles": {"left": {"profile": [0.1, 0.2], "gradients": [0.0, 0.1], "peak_gradient": 0.1}},
                        "image": {"jpeg_base64": rekkefly::control::encode_base64(&jpeg)},
                    }))
                }
                other => Err(format!("unexpected test command {other}")),
            });
            {
                let ui = pump_server.ui_state();
                let mut guard = ui.lock().unwrap();
                if guard.take_screenshot_request() {
                    guard.fulfill_screenshot(Ok(RawScreenshot {
                        width: 16,
                        height: 12,
                        rgba: vec![40u8; 16 * 12 * 4],
                        pixels_per_point: 2.0,
                    }));
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
    });

    let mut client = Client::start(dir.path());
    client.request("initialize", json!({"protocolVersion": "2025-11-25"}));

    // Discovery in list_instances and list_configs.
    let instances = client.call("list_instances", json!({}));
    assert_eq!(instances["instances"].as_array().unwrap().len(), 1);
    assert_eq!(instances["instances"][0]["kind"], "gui");
    assert_eq!(instances["instances"][0]["instance"], "VR1");

    let configs = client.call("list_configs", json!({}));
    assert!(
        configs["configs"][0]["status"]
            .as_str()
            .unwrap()
            .starts_with("open in GUI as VR1"),
        "{configs}"
    );
    assert_eq!(configs["configs"][0]["live_instance"]["instance"], "VR1");

    // Live status, live config patch, grid arrangement, and snapshot via stdio MCP.
    let status = client.call("rig_status", json!({"rig": "VR1"}));
    assert_eq!(status["mode"], "gui");
    assert_eq!(status["frames"], 42);

    let patched = client.call(
        "update_config",
        json!({"config": "VR1", "changes": {"head": {"x": 312.5}}}),
    );
    assert_eq!(patched["config"]["head"]["x"], 312.5);
    assert_eq!(Config::load(&cfg_path).unwrap().head.x, 312.5);

    let arranged = client.call(
        "control_rig",
        json!({"command": "arrange_grid", "args": {"columns": 2, "rows": 2}}),
    );
    assert_eq!(arranged["columns"], 2);
    assert_eq!(arranged["arranged"][0]["instance"], "VR1");
    assert_eq!(last_grid.lock().unwrap()["grid"]["slot"], 0);

    let snap_reply = client.request(
        "tools/call",
        json!({"name": "snapshot", "arguments": {"rig": "VR1", "include_profiles": true}}),
    );
    assert_eq!(snap_reply["result"]["isError"], false, "{snap_reply}");
    assert_eq!(snap_reply["result"]["content"][0]["mimeType"], "image/jpeg");
    assert!(snap_reply["result"]["structuredContent"]["profiles"]["left"]["profile"].is_array());

    // GUI surfaces, PNG screenshot (inline + file), and synthetic UI click injection.
    let surfaces = client.call("gui_inspect", json!({"action": "surfaces"}));
    assert_eq!(surfaces["inner_rect"], json!([12.0, 24.0, 640.0, 480.0]));
    assert_eq!(surfaces["pixels_per_point"], 2.0);
    assert_eq!(surfaces["open_panels"], json!(["plots"]));

    let png_path = dir.path().join("gui-window.png");
    let shot_reply = client.request(
        "tools/call",
        json!({"name": "gui_inspect", "arguments": {"action": "screenshot", "path": png_path}}),
    );
    assert_eq!(shot_reply["result"]["isError"], false, "{shot_reply}");
    assert_eq!(shot_reply["result"]["content"][0]["mimeType"], "image/png");
    assert_eq!(shot_reply["result"]["structuredContent"]["width"], 16);
    assert_eq!(shot_reply["result"]["structuredContent"]["height"], 12);
    assert!(png_path.is_file());

    let ui_res = client.call(
        "gui_inspect",
        json!({"action": "ui", "ui": {"action": "click", "x": 120.0, "y": 80.0}}),
    );
    assert_eq!(ui_res["queued"], true, "{ui_res}");
    assert!(ui_res["frames"].as_u64().unwrap() >= 2, "{ui_res}");
    assert!(ui_state.lock().unwrap().has_pending_inputs());

    // Dropping the live server (when pump exits) removes its receipt immediately.
    stop_pump.store(true, Ordering::Relaxed);
    pump.join().unwrap();

    let after = client.call("list_instances", json!({}));
    assert_eq!(after["instances"].as_array().unwrap().len(), 0);

    drop(client.stdin);
    assert!(client.child.wait().unwrap().success());
}
