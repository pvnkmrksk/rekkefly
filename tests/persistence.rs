use rekkefly::{
    config::{Config, Overrides, SourceConfig},
    geometry::{self, Handle},
    persistence::Autosaver,
    tiling::{GridSlot, GridSpec},
};
#[test]
fn autosave_flushes_last_marker_state_on_close_and_preserves_background_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rig.toml");
    let mut c = Config::demo();
    c.save(&path).unwrap();
    let saver = Autosaver::new(path.clone());
    for x in [322.0, 326.0, 330.0] {
        let p = rekkefly::config::Point { x, y: 250.0 };
        geometry::move_handle(&mut c, Handle::Body, p).unwrap();
        saver.submit(c.clone());
    }
    c.tracking.right.method = rekkefly::config::Method::WingBlur;
    c.tracking.right.spike_width_deg = 7.0;
    saver.submit(c.clone());
    drop(saver);
    assert_eq!(Config::load(&path).unwrap(), c);
    assert!(
        dir.path()
            .read_dir()
            .unwrap()
            .all(|e| e.unwrap().file_name() == "rig.toml")
    );
}
#[test]
fn invalid_autosave_keeps_the_last_valid_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rig.toml");
    let mut c = Config::demo();
    c.save(&path).unwrap();
    let original = std::fs::read(&path).unwrap();
    c.tracking.right.outer_radius = -1.0;
    let saver = Autosaver::new(path.clone());
    saver.submit(c);
    drop(saver);
    assert_eq!(std::fs::read(path).unwrap(), original);
}

#[test]
fn immediate_save_serializes_with_pending_drag_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rig.toml");
    let saver = Autosaver::new(path.clone());
    let mut c = Config::demo();
    saver.submit(c.clone());
    c.head.x = 325.0;
    saver.save_now(c.clone());
    let saved = saver
        .results
        .recv_timeout(std::time::Duration::from_secs(3))
        .unwrap()
        .unwrap();
    assert_eq!(saved, c);
    assert_eq!(Config::load(&path).unwrap(), c);
    drop(saver);
    assert_eq!(Config::load(&path).unwrap(), c);
}

#[test]
fn config_save_preserves_comments_across_camera_serial_updates_and_default_omits_serial() {
    let default_toml = toml::to_string_pretty(&Config::default()).unwrap();
    assert!(
        !default_toml.contains("serial ="),
        "Config::default() must omit None serial: {default_toml}"
    );

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("camera.toml");
    let commented = std::fs::read_to_string("configs/camera-a.toml").unwrap();
    std::fs::write(&path, &commented).unwrap();

    let mut c = Config::load(&path).unwrap();
    c.source = SourceConfig::Camera {
        device: "auto".into(),
        serial: Some("00481923".into()),
        width: 640,
        height: 480,
        fps: 30,
    };
    c.save(&path).unwrap();
    let with_serial = std::fs::read_to_string(&path).unwrap();
    assert!(with_serial.contains("# Name shown in the window title"));
    assert!(with_serial.contains("serial = \"00481923\""));
    assert_eq!(Config::load(&path).unwrap(), c);

    // Clearing serial removes the key while preserving comments.
    if let SourceConfig::Camera { serial, .. } = &mut c.source {
        *serial = None;
    }
    c.save(&path).unwrap();
    let cleared = std::fs::read_to_string(&path).unwrap();
    assert!(cleared.contains("# Name shown in the window title"));
    assert!(!cleared.contains("serial = \"00481923\""));
    assert_eq!(Config::load(&path).unwrap(), c);
}

#[test]
fn run_only_serial_and_window_grid_overrides_never_leak_into_saved_config() {
    let saved = Config::demo();
    let overrides = Overrides {
        serial: Some("M09".into()),
        window_size: Some([480.0, 360.0]),
        window_position: Some([-1920.0, 24.0]),
        monitor: Some(1),
        grid_spec: Some(GridSpec::Fixed {
            columns: 4,
            rows: 4,
        }),
        grid_slot: Some(GridSlot { slot: 5, total: 16 }),
        grid_gap: Some(6.0),
        control_bind: Some("127.0.0.1:17890".parse().unwrap()),
        ..Default::default()
    };
    let mut running = overrides.apply(&saved);
    assert!(
        matches!(
            &running.source,
            SourceConfig::Camera {
                serial: Some(s),
                ..
            } if s == "M09"
        ),
        "serial override must switch running source to matching camera: {:?}",
        running.source
    );
    running.head.x = 340.0;
    let persisted = overrides.persistable(&running, &saved);
    assert_eq!(persisted.head.x, 340.0);
    assert_eq!(persisted.source, saved.source);
}
