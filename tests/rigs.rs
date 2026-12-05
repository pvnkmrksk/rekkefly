use rekkefly::{
    camera::{CameraEntry, format_usb_hardware_id, mark_ambiguous_identities},
    config::{Config, SourceConfig},
    lock::ConfigLock,
    rigs::{
        LaunchOptions, LayoutConfig, RigEntry, RigSet, child_arguments, verify_camera_assignments,
        vr_preset_set, vr_zmq_port,
    },
    tiling::{GridSlot, GridSpec, LayoutMode},
};
fn entry(config: &str, record: bool) -> RigEntry {
    RigEntry {
        config: Some(config.into()),
        record,
        enabled: true,
        ..Default::default()
    }
}
fn fixture() -> (tempfile::TempDir, RigSet) {
    let dir = tempfile::tempdir().unwrap();
    let mut a = Config::demo();
    a.instance = "one".into();
    a.output.zmq_enabled = true;
    a.save(&dir.path().join("one.toml")).unwrap();
    let mut b = a;
    b.instance = "two".into();
    b.output.bind = "127.0.0.1:5502".into();
    b.output.zmq_bind = "tcp://*:9872".into();
    b.tracking.background_path = "two.png".into();
    b.save(&dir.path().join("two.toml")).unwrap();
    let rigs = RigSet {
        layout: LayoutConfig::default(),
        rigs: vec![entry("one.toml", false), entry("two.toml", true)],
    };
    (dir, rigs)
}
#[test]
fn manifest_maps_independent_paths_ports_and_record_flags() {
    let (dir, rigs) = fixture();
    let resolved = rigs.resolve(&dir.path().join("rigs.toml"), false).unwrap();
    assert_eq!(resolved.len(), 2);
    assert!(resolved[0].path.is_absolute());
    assert!(resolved[1].record);
    assert_ne!(
        resolved[0].config.output.zmq_bind,
        resolved[1].config.output.zmq_bind
    );
}
#[test]
fn shared_zmq_port_and_background_are_rejected_before_launch() {
    let (dir, rigs) = fixture();
    let path = dir.path().join("two.toml");
    let mut c = Config::load(&path).unwrap();
    c.output.zmq_bind = "tcp://127.0.0.1:9871".into();
    c.save(&path).unwrap();
    assert!(
        rigs.resolve(&dir.path().join("rigs.toml"), false)
            .unwrap_err()
            .to_string()
            .contains("ZMQ port")
    );
    c.output.zmq_bind = "tcp://*:9872".into();
    c.tracking.background_path = "./rig-a.background.png".into();
    c.save(&path).unwrap();
    assert!(
        rigs.resolve(&dir.path().join("rigs.toml"), false)
            .unwrap_err()
            .to_string()
            .contains("background")
    );
}
#[test]
fn disabled_rigs_are_skipped_and_duplicate_configs_rejected() {
    let (dir, mut rigs) = fixture();
    rigs.rigs[1].config = Some("one.toml".into());
    assert!(rigs.resolve(&dir.path().join("rigs.toml"), false).is_err());
    rigs.rigs[1].enabled = false;
    assert_eq!(
        rigs.resolve(&dir.path().join("rigs.toml"), false)
            .unwrap()
            .len(),
        1
    );
}
#[test]
fn labels_devices_and_ports_from_one_manifest_create_missing_configs() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("rigs.toml");
    std::fs::write(
        &manifest,
        r#"
[[rigs]]
label = "left-arena"
device = "0"
zmq_port = 9901

[[rigs]]
label = "right arena"
device = "/dev/video2"
zmq_port = 9902
udp_port = 5602
udp_target = "127.0.0.1:6602"
record = true
"#,
    )
    .unwrap();
    let rigs = RigSet::load(&manifest)
        .unwrap()
        .resolve(&manifest, false)
        .unwrap();
    assert!(dir.path().join("left-arena.toml").is_file());
    assert!(dir.path().join("right_arena.toml").is_file());
    let (a, b) = (&rigs[0], &rigs[1]);
    assert_eq!(a.config.instance, "left-arena");
    assert_eq!(b.config.instance, "right arena");
    assert!(matches!(&a.config.source, SourceConfig::Camera { device, .. } if device == "0"));
    assert!(
        matches!(&b.config.source, SourceConfig::Camera { device, .. } if device == "/dev/video2")
    );
    assert_eq!(a.config.output.zmq_bind, "tcp://*:9901");
    assert_eq!(b.config.output.bind, "127.0.0.1:5602");
    assert_eq!(b.config.output.target, "127.0.0.1:6602");
    assert_ne!(
        a.config.tracking.background_path,
        b.config.tracking.background_path
    );
    // The manifest wins for this run only; the rig file keeps its values.
    let saved = Config::load(&b.path).unwrap();
    assert_eq!(saved.output.zmq_bind, "tcp://*:9872");
    let args = child_arguments(b, LaunchOptions::default());
    for expected in [
        "--label",
        "right arena",
        "--device",
        "/dev/video2",
        "--zmq-port",
        "9902",
        "--udp-port",
        "5602",
        "--record",
    ] {
        assert!(args.iter().any(|a| a == expected), "{expected} in {args:?}");
    }
    let demo = child_arguments(
        b,
        LaunchOptions {
            demo: true,
            ..Default::default()
        },
    );
    assert!(demo.contains(&"--demo".to_string()));
    assert!(!demo.contains(&"--device".to_string()), "{demo:?}");
    // Resolving again reuses the created configs.
    let again = RigSet::load(&manifest)
        .unwrap()
        .resolve(&manifest, false)
        .unwrap();
    assert_eq!(again[0].path, rigs[0].path);
}
#[test]
fn shared_cameras_and_labels_are_explained() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("rigs.toml");
    let set = |text: &str| {
        std::fs::write(&manifest, text).unwrap();
        RigSet::load(&manifest)
            .unwrap()
            .resolve(&manifest, false)
            .unwrap_err()
            .to_string()
    };
    let error = set(
        "[[rigs]]\nlabel = \"a\"\ndevice = \"1\"\nzmq_port = 9001\nudp_port = 5001\n\
         [[rigs]]\nlabel = \"b\"\ndevice = \"1\"\nzmq_port = 9002\nudp_port = 5002\n",
    );
    assert!(error.contains("share camera"), "{error}");
    let error = set("[[rigs]]\nlabel = \"a\"\ndevice = \"1\"\nvideo = \"x.avi\"\n");
    assert!(error.contains("either device or video"), "{error}");
    assert!(
        RigSet::load(&manifest).is_ok(),
        "the manifest itself parses"
    );
    std::fs::write(&manifest, "[[rigs]]\ncamera = \"1\"\n").unwrap();
    assert!(
        RigSet::load(&manifest).is_err(),
        "unknown keys are rejected"
    );
}
#[test]
fn a_rig_already_open_elsewhere_is_reported_before_launch() {
    let (dir, rigs) = fixture();
    let manifest = dir.path().join("rigs.toml");
    std::fs::write(&manifest, toml::to_string(&rigs).unwrap()).unwrap();
    let _held = ConfigLock::acquire(&dir.path().join("one.toml")).unwrap();
    let error = rekkefly::rigs::launch(
        &manifest,
        LaunchOptions {
            headless: true,
            demo: true,
            frames: Some(1),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("already open"), "{error}");
}

#[test]
fn layout_serial_and_sparse_slots_propagate_to_child_arguments_and_dry_run() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("rigs.toml");
    std::fs::write(
        &manifest,
        r#"
[layout]
mode = "grid"
columns = 2
rows = 2
monitor = 1
gap = 8.0

[[rigs]]
label = "VR1"
serial = "M01"
slot = 0

[[rigs]]
label = "VR2"
serial = "00481923"
slot = 1

[[rigs]]
label = "VR4"
serial = "M04"
slot = 3
"#,
    )
    .unwrap();
    let set = RigSet::load(&manifest).unwrap();
    // Dry-run validation must not write missing rig config files to disk.
    let dry = set.resolve_dry_run(&manifest, false).unwrap();
    assert_eq!(dry.len(), 3);
    assert!(!dir.path().join("VR1.toml").exists());
    rekkefly::rigs::launch(
        &manifest,
        LaunchOptions {
            dry_run: true,
            json: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!dir.path().join("VR1.toml").exists());

    let resolved = set
        .resolve_with_cameras(&manifest, false, Some(&[]))
        .unwrap();
    assert!(dir.path().join("VR1.toml").is_file());
    assert_eq!(resolved[0].slot, 0);
    assert_eq!(resolved[1].slot, 1);
    assert_eq!(resolved[2].slot, 3);
    // VR4 automatically seeded ZMQ 9874 (9871 + 3).
    assert_eq!(resolved[2].config.output.zmq_bind, "tcp://*:9874");
    assert_eq!(
        resolved[1].overrides.grid_spec,
        Some(GridSpec::Fixed {
            columns: 2,
            rows: 2
        })
    );
    assert_eq!(
        resolved[1].overrides.grid_slot,
        Some(GridSlot { slot: 1, total: 4 })
    );
    let gui_args = child_arguments(&resolved[1], LaunchOptions::default());
    for pair in [
        ["--serial", "00481923"],
        ["--monitor", "1"],
        ["--grid", "2x2"],
        ["--grid-slot", "1/4"],
    ] {
        let pos = gui_args
            .iter()
            .position(|a| a == pair[0])
            .unwrap_or_else(|| panic!("missing {} in {gui_args:?}", pair[0]));
        assert_eq!(gui_args[pos + 1], pair[1]);
    }
    let headless_args = child_arguments(
        &resolved[1],
        LaunchOptions {
            headless: true,
            ..Default::default()
        },
    );
    assert!(!headless_args.iter().any(|a| a == "--grid"));
    assert!(headless_args.iter().any(|a| a == "--headless"));
}

#[test]
fn vr1_through_vr16_presets_map_canonical_ports_and_slots() {
    let set = vr_preset_set(16).unwrap();
    assert_eq!(set.rigs.len(), 16);
    assert_eq!(set.layout.mode, LayoutMode::Grid);
    for (idx, rig) in set.rigs.iter().enumerate() {
        let number = (idx + 1) as u16;
        assert_eq!(rig.label.as_deref(), Some(format!("VR{number}").as_str()));
        assert_eq!(rig.zmq_port, Some(vr_zmq_port(number).unwrap()));
        assert_eq!(rig.zmq_port, Some(9870 + number));
        assert_eq!(rig.udp_port, Some(5500 + number));
        assert_eq!(rig.slot, Some(idx));
    }
    assert!(vr_preset_set(0).is_err());
    assert!(vr_preset_set(17).is_err());
}

#[test]
fn physical_camera_collision_and_duplicate_serial_ambiguity_fail_closed() {
    let mut mock_cameras = vec![
        CameraEntry {
            position: 0,
            name: "Arducam OV9281".into(),
            id: "/dev/video0".into(),
            serial: Some("M01".into()),
            hardware_id: format_usb_hardware_id(0x0c45, 0x6366, "M01", 0),
            port_id: Some("usb-port:linux:1-1:1.0".into()),
            hardware_id_ambiguous: false,
            backend_index: 0,
        },
        CameraEntry {
            position: 1,
            name: "Arducam UC762".into(),
            id: "/dev/video2".into(),
            serial: Some("UC762".into()),
            hardware_id: format_usb_hardware_id(0x0c45, 0x6366, "UC762", 0),
            port_id: Some("usb-port:linux:1-4.1:1.0".into()),
            hardware_id_ambiguous: false,
            backend_index: 2,
        },
        CameraEntry {
            position: 2,
            name: "Arducam UC762".into(),
            id: "/dev/video4".into(),
            serial: Some("UC762".into()),
            hardware_id: format_usb_hardware_id(0x0c45, 0x6366, "UC762", 0),
            port_id: Some("usb-port:linux:1-4.2:1.0".into()),
            hardware_id_ambiguous: false,
            backend_index: 4,
        },
    ];
    mark_ambiguous_identities(&mut mock_cameras);

    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("rigs.toml");
    // Rig 1 selects camera 0 by index; Rig 2 selects the SAME camera 0 by serial "M01".
    std::fs::write(
        &manifest,
        r#"
[[rigs]]
label = "VR1"
device = "0"

[[rigs]]
label = "VR2"
serial = "M01"
"#,
    )
    .unwrap();
    let err = RigSet::load(&manifest)
        .unwrap()
        .resolve_with_cameras(&manifest, false, Some(&mock_cameras))
        .unwrap_err()
        .to_string();
    assert!(err.contains("share physical camera"), "{err}");

    // Selecting duplicate factory serial "UC762" fails closed.
    std::fs::write(
        &manifest,
        r#"
[[rigs]]
label = "VR1"
serial = "UC762"
"#,
    )
    .unwrap();
    let err = format!(
        "{:#}",
        RigSet::load(&manifest)
            .unwrap()
            .resolve_with_cameras(&manifest, false, Some(&mock_cameras))
            .unwrap_err()
    );
    assert!(err.contains("duplicated") || err.contains("UC762"), "{err}");

    // Selecting those two UC762 cameras by distinct USB port IDs succeeds cleanly.
    std::fs::write(
        &manifest,
        r#"
[[rigs]]
label = "VR1"
device = "usb-port:linux:1-4.1:1.0"

[[rigs]]
label = "VR2"
device = "usb-port:linux:1-4.2:1.0"
"#,
    )
    .unwrap();
    let rigs = RigSet::load(&manifest)
        .unwrap()
        .resolve_with_cameras(&manifest, false, Some(&mock_cameras))
        .unwrap();
    let assigned = verify_camera_assignments(&rigs, &mock_cameras).unwrap();
    assert_eq!(assigned[0].as_ref().unwrap().position, 1);
    assert_eq!(assigned[1].as_ref().unwrap().position, 2);
}

#[test]
fn rig_manifest_save_preserves_comments_inside_layout_and_rigs_array() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("rigs.toml");
    std::fs::write(
        &manifest,
        r#"# Lab rig manifest header comment
[layout]
mode = "grid" # keep layout mode comment
gap = 6.0

# Arena 1 comment
[[rigs]]
label = "VR1" # inline VR1 comment
serial = "M01"
zmq_port = 9871

# Arena 2 comment
[[rigs]]
label = "VR2" # inline VR2 comment
serial = "M02"
zmq_port = 9872
"#,
    )
    .unwrap();
    let mut set = RigSet::load(&manifest).unwrap();
    set.layout.columns = Some(2);
    set.rigs[0].serial = Some("M11".into());
    set.rigs[1].zmq_port = Some(9882);
    set.save(&manifest).unwrap();

    let saved_text = std::fs::read_to_string(&manifest).unwrap();
    assert!(
        saved_text.contains("# Lab rig manifest header comment"),
        "{saved_text}"
    );
    assert!(
        saved_text.contains("# keep layout mode comment"),
        "{saved_text}"
    );
    assert!(saved_text.contains("# Arena 1 comment"), "{saved_text}");
    assert!(saved_text.contains("# inline VR1 comment"), "{saved_text}");
    assert!(saved_text.contains("# Arena 2 comment"), "{saved_text}");
    assert!(saved_text.contains("# inline VR2 comment"), "{saved_text}");
    assert_eq!(RigSet::load(&manifest).unwrap(), set);
}
