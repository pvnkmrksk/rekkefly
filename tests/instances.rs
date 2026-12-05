use rekkefly::{config::Config, engine::Engine, tracker::Measurement};
use serde_json::{Value, json};
use std::{
    fs,
    net::UdpSocket,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
fn sender_address() -> String {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.local_addr().unwrap().to_string()
}
#[test]
fn simultaneous_instances_send_independent_configured_streams() {
    let a = UdpSocket::bind("127.0.0.1:0").unwrap();
    let b = UdpSocket::bind("127.0.0.1:0").unwrap();
    a.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    b.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut ca = Config::demo();
    ca.output.bind = sender_address();
    ca.output.target = a.local_addr().unwrap().to_string();
    ca.instance = "a".into();
    let mut cb = ca.clone();
    cb.instance = "b".into();
    cb.output.bind = sender_address();
    cb.output.target = b.local_addr().unwrap().to_string();
    assert_ne!(ca.output.bind, cb.output.bind);
    let ea = Engine::start(ca.clone(), PathBuf::from("unused-a.toml"), Some(4)).unwrap();
    let eb = Engine::start(cb.clone(), PathBuf::from("unused-b.toml"), Some(4)).unwrap();
    let mut buffer = [0; 8192];
    let (n, peer) = a.recv_from(&mut buffer).unwrap();
    let ma: Measurement = serde_json::from_slice(&buffer[..n]).unwrap();
    assert_eq!(ma.instance, "a");
    assert_eq!(peer.to_string(), ca.output.bind);
    let (n, peer) = b.recv_from(&mut buffer).unwrap();
    let mb: Measurement = serde_json::from_slice(&buffer[..n]).unwrap();
    assert_eq!(mb.instance, "b");
    assert_eq!(peer.to_string(), cb.output.bind);
    ea.wait();
    eb.wait();
}
#[test]
fn conflicting_sender_port_fails_with_a_clear_error() {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut config = Config::demo();
    config.output.bind = socket.local_addr().unwrap().to_string();
    let error = match Engine::start(config, PathBuf::from("unused.toml"), Some(1)) {
        Ok(_) => panic!("Port conflict was accepted"),
        Err(e) => e,
    };
    assert!(format!("{error:#}").contains("unique sender port"));
}
#[test]
fn background_is_saved_and_reloaded_without_global_state() {
    let dir = tempfile::tempdir().unwrap();
    let temp = dir.path().to_path_buf();
    let path = temp.join("rig.toml");
    let mut c = Config::demo();
    c.output.enabled = false;
    c.tracking.background_path = "reference.png".into();
    let engine = Engine::start(c.clone(), path.clone(), None).unwrap();
    engine.demo_background().unwrap();
    let start = std::time::Instant::now();
    while !engine.state().background_loaded && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(engine.state().background_loaded);
    engine.wait();
    assert!(temp.join("reference.png").is_file());
    c.tracking.subtract_background = true;
    let engine = Engine::start(c, path, Some(2)).unwrap();
    let start = std::time::Instant::now();
    while !engine.is_finished() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let state = engine.state();
    assert!(state.error.is_none(), "{:?}", state.error);
    assert!(state.latest.unwrap().measurement.background_subtracted);
    engine.wait();
}
#[test]
fn threshold_and_enable_changes_apply_without_restarting_capture() {
    let mut c = Config::demo();
    c.output.enabled = false;
    let engine = Engine::start(c.clone(), PathBuf::from("unused-live.toml"), None).unwrap();
    let wait = |condition: &dyn Fn(&rekkefly::engine::State) -> bool| {
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            let state = engine.state();
            assert!(state.error.is_none(), "{:?}", state.error);
            if condition(&state) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("Live update was not observed");
    };
    wait(&|s| {
        s.latest
            .as_ref()
            .is_some_and(|v| v.measurement.right.angle_rad.is_some())
    });
    c.tracking.right.threshold = 1.0;
    engine.update(&c).unwrap();
    wait(&|s| {
        s.latest
            .as_ref()
            .is_some_and(|v| v.measurement.right.enabled && v.measurement.right.angle_rad.is_none())
    });
    c.tracking.right.threshold = 0.0;
    engine.update(&c).unwrap();
    wait(&|s| {
        s.latest
            .as_ref()
            .is_some_and(|v| v.measurement.right.angle_rad.is_some())
    });
    c.tracking.right.enabled = false;
    engine.update(&c).unwrap();
    wait(&|s| {
        s.latest.as_ref().is_some_and(|v| {
            !v.measurement.right.enabled && v.measurement.left_minus_right_rad.is_none()
        })
    });
    engine.wait();
}

#[test]
fn video_recording_can_start_stop_and_restart_without_reopening_capture() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = Config::demo();
    config.output.enabled = false;
    config.recording.directory = "recordings".into();
    let engine = Engine::start(config, directory.path().join("rig.toml"), None).unwrap();
    let wait = |predicate: &dyn Fn(&rekkefly::engine::State) -> bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let state = engine.state();
            assert!(state.error.is_none(), "{:?}", state.error);
            if predicate(&state) {
                return state;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for recorder state"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let before = wait(&|s| s.frames >= 3).frames;
    engine.record(true).unwrap();
    let first = wait(&|s| s.recording.active && s.recording.written >= 4);
    assert!(first.frames > before);
    engine.record(false).unwrap();
    let stopped = wait(&|s| {
        !s.recording.active
            && s.recording.written >= 4
            && s.recording.written == s.recording.accepted
    });
    assert_eq!(stopped.recording.accepted, stopped.recording.written);
    engine.record(true).unwrap();
    let second = wait(&|s| {
        s.recording.active
            && s.recording.written >= 3
            && s.recording.directory != first.recording.directory
    });
    assert!(second.frames > first.frames);
    engine.stop();
    let final_state = wait(&|s| s.finished);
    assert_eq!(
        final_state.recording.accepted,
        final_state.recording.written
    );
    assert!(final_state.recording.error.is_none());
    engine.wait();
    assert_eq!(
        directory
            .path()
            .join("recordings")
            .read_dir()
            .unwrap()
            .count(),
        2
    );
}

#[test]
fn experiment_mailbox_stops_only_its_take_and_proves_finalization() {
    let temp = tempfile::tempdir().unwrap();
    let mut config = Config::demo();
    config.output.enabled = false;
    config.output.zmq_enabled = false;
    let config_path = temp.path().join("rig.toml");
    config.save(&config_path).unwrap();
    let directory = temp.path().join("control");
    let instance = "00000000000000000000000000000001".to_owned();
    struct Tracker(Child);
    impl Drop for Tracker {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let tracker = Tracker(
        Command::new(env!("CARGO_BIN_EXE_rekkefly"))
            .args(["--headless", "--config"])
            .arg(&config_path)
            .arg("--control-dir")
            .arg(&directory)
            .arg("--control-instance")
            .arg(&instance)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let await_file = |path: &Path| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !path.is_file() {
            assert!(Instant::now() < deadline, "Missing {}", path.display());
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let endpoint = directory.join("endpoint.json");
    await_file(&endpoint);
    let descriptor: Value = serde_json::from_slice(&fs::read(endpoint).unwrap()).unwrap();
    assert_eq!(descriptor["processId"], tracker.0.id());
    assert_eq!(descriptor["protocolVersion"], 1);
    assert_eq!(descriptor["instance"], instance);
    let mut sequence = 0;
    let mut call = |command: &str, args: Value| {
        sequence += 1;
        let id = format!("{sequence:032x}");
        let request = directory.join(format!("{id}.request.json"));
        let response = directory.join(format!("{id}.response.json"));
        let expires = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 5000;
        let temporary = request.with_extension("writing");
        fs::write(
            &temporary,
            json!({
                "id": id, "instance": instance, "command": command, "args": args,
                "expiresUtcMilliseconds": expires,
            })
            .to_string(),
        )
        .unwrap();
        fs::rename(temporary, request).unwrap();
        await_file(&response);
        let reply: Value = serde_json::from_slice(&fs::read(&response).unwrap()).unwrap();
        fs::remove_file(response).unwrap();
        assert_eq!(reply["instance"], instance);
        if reply["ok"] == false {
            return reply;
        }
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["result"]["queued"], command != "status");
        reply["result"].clone()
    };
    let wait = |call: &mut dyn FnMut(&str, Value) -> Value, ready: &dyn Fn(&Value) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let status = call("status", json!({}));
            assert_eq!(status["ended"], false, "{status}");
            assert!(status["error"].is_null(), "{status}");
            if ready(&status) {
                break status;
            }
            assert!(Instant::now() < deadline, "Last status: {status}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    wait(&mut call, &|status| status["frames"].as_u64().unwrap() > 0);
    call("pause", json!({}));
    wait(&mut call, &|status| status["paused"] == true);
    let root = temp.path().join("take");
    call(
        "record_start",
        json!({"directory": root, "record_options": {"raw": true, "debug": false}, "recording_tuning": {"encoding": "mjpeg"}}),
    );
    let armed = wait(&mut call, &|status| status["recording"]["active"] == true);
    assert_eq!(armed["recording"]["accepted"], 0);
    let take = Path::new(armed["recording"]["directory"].as_str().unwrap());
    assert_eq!(take.parent(), Some(root.as_path()));
    let receipt_path = take.join("completion.json");
    assert!(!receipt_path.exists());

    call("start", json!({}));
    wait(&mut call, &|status| {
        status["recording"]["accepted"].as_u64().unwrap() >= 3
    });
    let repeated = call("record_start", json!({"directory": root}));
    assert_eq!(repeated["recording"]["directory"], take.to_str().unwrap());
    let wrong_stop = "00000000000000000000000000000002";
    let rejected = call(
        "record_stop",
        json!({"expected_directory": temp.path().join("other-take"), "stop_request_id": wrong_stop}),
    );
    assert_eq!(rejected["ok"], false, "{rejected}");
    let still_active = wait(&mut call, &|status| status["command_error"].is_string());
    assert_eq!(still_active["recording"]["active"], true);
    assert!(!receipt_path.exists());

    let stop = "00000000000000000000000000000003";
    call(
        "record_stop",
        json!({"expected_directory": take, "stop_request_id": stop}),
    );
    let finalized = wait(&mut call, &|status| {
        status["recording"]["finalized"] == true
    });
    let receipt: Value = serde_json::from_slice(&fs::read(receipt_path).unwrap()).unwrap();
    assert_eq!(receipt["state"], "complete");
    assert_eq!(receipt["control_stop_id"], stop);
    assert_eq!(receipt["capture_pause_count"], 0);
    assert_eq!(receipt["writersDrained"], true);
    assert_eq!(receipt["accepted"], receipt["written"]);
    assert!(receipt["accepted"].as_u64().unwrap() >= 3);
    assert!(take.join("video-0000.avi").is_file());
    let frames = finalized["frames"].as_u64().unwrap();
    wait(&mut call, &|status| {
        status["frames"].as_u64().unwrap() > frames
    });
    let archived = call("record_start", json!({"directory": root}));
    assert_eq!(archived["ok"], false, "{archived}");

    let second_root = temp.path().join("take-2");
    let new_take = call("record_start", json!({"directory": second_root}));
    assert_eq!(new_take["recording"]["active"], true);
    let fenced = call(
        "record_stop",
        json!({"expected_directory": root, "stop_request_id": stop}),
    );
    assert_eq!(fenced["ok"], false, "{fenced}");
    let second_stop = "00000000000000000000000000000004";
    call(
        "record_stop",
        json!({"expected_directory": second_root, "stop_request_id": second_stop}),
    );
    wait(&mut call, &|status| {
        status["recording"]["finalized"] == true
    });
}

#[test]
fn recording_metadata_sync_sidecars_and_extended_live_commands_work_end_to_end() {
    use rekkefly::{
        avi::AviReader,
        engine::{StartOptions, control_command},
        frame::{GrayFrame, unix_ns},
        source::{FramePoll, FrameSource, Opened},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    };

    struct GapCamera {
        width: u32,
        height: u32,
        next_seq: Arc<AtomicU64>,
    }
    impl FrameSource for GapCamera {
        fn next_frame(&mut self, _: &AtomicBool) -> anyhow::Result<Option<GrayFrame>> {
            unreachable!("camera source uses poll_frame")
        }
        fn poll_frame(&mut self, _: &AtomicBool) -> anyhow::Result<FramePoll> {
            std::thread::sleep(Duration::from_millis(5));
            let raw_idx = self.next_seq.fetch_add(1, Ordering::Relaxed);
            // Introduce a 2-frame sequence jump after frame 1 (0, 1, 4, 5, ...).
            let seq = if raw_idx >= 2 { raw_idx + 2 } else { raw_idx };
            let pixels = vec![120u8; (self.width * self.height) as usize];
            Ok(FramePoll::Frame(
                GrayFrame::new(self.width, self.height, pixels, unix_ns(), seq).unwrap(),
            ))
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let mut config = Config::demo();
    config.output.enabled = false;
    config.output.zmq_enabled = false;
    let (width, height, fps) = config.source.dimensions();
    config.source = rekkefly::config::SourceConfig::Camera {
        device: "usb:0c45:6366:M01:video:0".into(),
        serial: None,
        width,
        height,
        fps,
    };

    let seq_counter = Arc::new(AtomicU64::new(0));
    let counter_clone = seq_counter.clone();
    let engine = Engine::start_with_retry_opener(
        config,
        temp.path().join("rig.toml"),
        StartOptions::default(),
        move |_, _, _| {
            Ok(Opened {
                source: Box::new(GapCamera {
                    width,
                    height,
                    next_seq: counter_clone.clone(),
                }),
                description: "Gap Camera (usb:0c45:6366:M01:video:0) (usb-port:1-3:video:0)".into(),
            })
        },
    )
    .unwrap();

    let wait_state = |pred: &dyn Fn(&rekkefly::engine::State) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let s = engine.state();
            assert!(s.error.is_none(), "{:?}", s.error);
            if pred(&s) {
                return s;
            }
            assert!(Instant::now() < deadline, "timeout: {}", s.message);
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    wait_state(&|s| s.frames >= 4 && s.frames_skipped >= 2 && s.latest.is_some());
    let status = control_command(&engine, "status", &json!({})).unwrap();
    assert_eq!(status["queued"], false);
    assert_eq!(status["source_kind"], "camera");
    assert_eq!(status["source_fallback"], false);
    assert_eq!(status["camera_serial"], "M01");
    assert_eq!(status["camera_hardware_id"], "usb:0c45:6366:M01:video:0");
    assert_eq!(status["camera_port_id"], "usb-port:1-3:video:0");
    assert_eq!(status["frames_skipped"], 2);
    assert_eq!(status["session_id"].as_str().unwrap().len(), 32);

    // Stepping while unpaused is rejected; pause + step advances exactly 1 frame.
    assert!(control_command(&engine, "step", &json!({})).is_err());
    control_command(&engine, "pause", &json!({})).unwrap();
    let paused = wait_state(&|s| s.paused);
    std::thread::sleep(Duration::from_millis(25));
    let paused_frames = engine.state().frames;
    assert_eq!(paused_frames, paused.frames);
    control_command(&engine, "step", &json!({})).unwrap();
    let stepped = wait_state(&|s| s.frames == paused_frames + 1);
    assert!(stepped.paused);

    // RFC 7386 merge patch via set_config validates before applying.
    assert!(control_command(&engine, "set_config", &json!({"preview_fps": 0})).is_err());
    assert!(control_command(&engine, "set_config", &json!({"unknown_key": 1})).is_err());
    control_command(
        &engine,
        "set_config",
        &json!({"preview_fps": 25, "tracking": {"right": {"threshold": 0.42}}}),
    )
    .unwrap();
    assert_eq!(engine.config().preview_fps, 25);
    assert!((engine.config().tracking.right.threshold - 0.42).abs() < 1e-6);

    // Snapshot returns latest angles, edges, frame_number, and optional JPEG base64.
    let snap = control_command(&engine, "snapshot", &json!({"width": 320})).unwrap();
    assert_eq!(snap["queued"], false);
    assert_eq!(snap["width"], 320);
    assert!(snap["frame_number"].is_u64());
    assert!(snap["angles_deg"].is_object());
    assert!(snap["edges_deg"].is_object());
    assert!(
        snap["image_jpeg_base64"]
            .as_str()
            .is_some_and(|b64| b64.len() > 100)
    );
    let snap_no_img =
        control_command(&engine, "snapshot", &json!({"include_image": false})).unwrap();
    assert!(snap_no_img["image_jpeg_base64"].is_null());

    // Resume and verify >32 metadata tags are rejected.
    control_command(&engine, "start", &json!({})).unwrap();
    wait_state(&|s| !s.paused);
    let mut overflow_tags = serde_json::Map::new();
    for i in 0..33 {
        overflow_tags.insert(format!("tag_{i}"), json!("x"));
    }
    assert!(
        control_command(
            &engine,
            "record_start",
            &json!({
                "directory": temp.path().join("bad-take"),
                "recording_metadata": { "tags": overflow_tags }
            }),
        )
        .is_err()
    );

    // Record a PNG take with full MATREX VR metadata and lifecycle events.
    let take_root = temp.path().join("png-take");
    control_command(
        &engine,
        "record_start",
        &json!({
            "directory": take_root,
            "record_options": { "raw": true, "debug": false },
            "recording_tuning": { "encoding": "png" },
            "recording_metadata": {
                "experiment_id": "exp-sync",
                "trial_id": "trial-03",
                "trigger_id": "trig-abc",
                "trigger_unix_ns": "1700000000999888777",
                "tags": { "rig": "VR1", "stimulus": "looming" }
            }
        }),
    )
    .unwrap();
    let rec_state = wait_state(&|s| s.recording.active && s.recording.accepted >= 2);
    let rec_status = control_command(&engine, "status", &json!({})).unwrap();
    assert_eq!(rec_status["recording"]["metadata"]["trial_id"], "trial-03");
    let take_dir = rec_state.recording.directory.clone().unwrap();

    control_command(&engine, "pause", &json!({})).unwrap();
    wait_state(&|s| s.paused && s.recording.capture_pause_count == 1);
    control_command(&engine, "start", &json!({})).unwrap();
    wait_state(&|s| !s.paused);

    let stop_id = "abcdef0123456789abcdef0123456789";
    control_command(
        &engine,
        "record_stop",
        &json!({
            "expected_directory": take_root,
            "stop_request_id": stop_id
        }),
    )
    .unwrap();
    wait_state(&|s| s.recording.finalized);

    let manifest: Value =
        serde_json::from_slice(&fs::read(take_dir.join("recording.json")).unwrap()).unwrap();
    assert_eq!(manifest["schema_version"], 1);
    assert_eq!(manifest["rekkefly_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["session_id"], engine.session_id());
    assert_eq!(manifest["source_kind"], "camera");
    assert_eq!(manifest["camera_serial"], "M01");
    assert_eq!(manifest["camera_hardware_id"], "usb:0c45:6366:M01:video:0");
    assert_eq!(manifest["camera_port_id"], "usb-port:1-3:video:0");
    assert_eq!(manifest["format"], "png");
    assert!(manifest["clock_anchor"]["started_unix_ns"].is_u64());
    assert!(
        manifest["clock_anchor"]["started_instant_debug"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    assert_eq!(manifest["recording_metadata"]["experiment_id"], "exp-sync");
    assert_eq!(
        manifest["recording_metadata"]["trigger_unix_ns"],
        1_700_000_000_999_888_777u64
    );
    assert_eq!(manifest["recording_metadata"]["tags"]["rig"], "VR1");

    let events: Vec<Value> = fs::read_to_string(take_dir.join("recording-events.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let event_names: Vec<&str> = events
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    assert_eq!(
        event_names,
        vec!["start", "source", "pause", "resume", "stop"]
    );
    for (idx, event) in events.iter().enumerate() {
        assert_eq!(event["seq"], idx as u64);
        assert!(event["unix_ns"].is_u64());
        assert!(event["elapsed_ns"].is_u64());
    }

    let reader = AviReader::open(&take_dir.join("video-0000.avi")).unwrap();
    assert!(reader.info().frames >= 2);
    engine.wait();
}
