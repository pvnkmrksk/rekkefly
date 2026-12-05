use rekkefly::{
    config::{Config, Method, Point, PrimaryEdge, SourceConfig},
    frame::GrayFrame,
    overlay::Canvas,
    source::DemoSource,
    tracker::{Measurement, Tracker},
    zmq_output::KineflyMessage,
};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

struct CountingAlloc;

thread_local! {
    static COUNT_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static ALLOC_CALLS: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = COUNT_ACTIVE.try_with(|active| {
            if active.get() {
                ALLOC_CALLS.with(|c| c.set(c.get() + 1));
            }
        });
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = COUNT_ACTIVE.try_with(|active| {
            if active.get() {
                ALLOC_CALLS.with(|c| c.set(c.get() + 1));
            }
        });
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: CountingAlloc = CountingAlloc;

fn count_thread_allocations<F: FnOnce()>(f: F) -> usize {
    ALLOC_CALLS.with(|c| c.set(0));
    COUNT_ACTIVE.with(|a| a.set(true));
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            COUNT_ACTIVE.with(|a| a.set(false));
        }
    }
    let _guard = Guard;
    f();
    ALLOC_CALLS.with(|c| c.get())
}

/// The 0.5 defaults these detector tests were written against: the classic
/// strongest-edge detector and ±45° sectors. Robust-mode tests opt in.
fn classic() -> Config {
    let mut c = Config::demo();
    for (s, start) in [
        (&mut c.tracking.left, 115.0),
        (&mut c.tracking.right, -25.0),
    ] {
        s.start_deg = start;
        s.span_deg = 90.0;
        s.method = Method::Edge;
    }
    c
}
fn wedge(config: &Config, angle: f32, width: f32, background: u8, wing: u8) -> GrayFrame {
    let (w, h, _) = config.source.dimensions();
    let s = &config.tracking.right;
    let mut pixels = vec![background; w as usize * h as usize];
    for y in 0..h {
        for x in 0..w {
            let p = Point {
                x: x as f32,
                y: y as f32,
            };
            let r = s.hinge.distance(p);
            let a = rekkefly::tracker::wrap_angle(s.hinge.angle_to(p) - angle);
            if r >= s.inner_radius - 5.0 && r <= s.outer_radius + 5.0 && a.abs() < width / 2.0 {
                pixels[y as usize * w as usize + x as usize] = wing;
            }
        }
    }
    GrayFrame::new(w, h, pixels, 42, 1).unwrap()
}
#[test]
fn known_wing_edges_and_relative_angles() {
    let mut c = classic();
    c.tracking.right.start_deg = -65.0;
    c.tracking.right.span_deg = 130.0;
    c.tracking.right.primary_edge = PrimaryEdge::TowardHead;
    let tracker = Tracker::new(&c, 640, 480);
    for angle in [-0.5_f32, 0.0, 0.4] {
        let frame = wedge(&c, angle, 0.30, 230, 20);
        let m = tracker.process(&frame, None, 0).unwrap();
        assert_eq!(m.right.angles_rad.len(), 2, "angle {angle}, {:?}", m.right);
        for expected in [angle - 0.15, angle + 0.15] {
            assert!(
                m.right
                    .image_angles
                    .iter()
                    .any(|&actual| (actual - expected).abs() < 0.035),
                "Expected {expected}, got {:?}",
                m.right.image_angles
            );
        }
        for (&relative, &image) in m.right.angles_rad.iter().zip(&m.right.image_angles) {
            assert!((relative + image).abs() < 1e-5);
        }
        assert!(
            (m.right.image_angle_rad.unwrap() - (angle - 0.15)).abs() < 0.035,
            "Primary edge must stay toward the head"
        );
    }
}
#[test]
fn background_reference_removes_static_edge() {
    let mut c = classic();
    c.tracking.subtract_background = true;
    let bg = wedge(&c, -0.3, 0.35, 215, 80);
    let mut raw = bg.clone();
    let moving = wedge(&c, 0.5, 0.2, 215, 25);
    for (p, m) in raw.pixels.iter_mut().zip(&moving.pixels) {
        if *m == 25 {
            *p = 25;
        }
    }
    let tracker = Tracker::new(&c, 640, 480);
    let result = tracker.process(&raw, Some(&bg), 0).unwrap();
    assert!(result.background_subtracted);
    assert_eq!(result.right.image_angles.len(), 2);
    assert!(
        result.right.image_angles.iter().all(|a| *a > 0.3),
        "{:?}",
        result.right.image_angles
    );
    let empty = tracker.process(&bg, Some(&bg), 0).unwrap();
    assert!(empty.right.angle_rad.is_none());
    assert!(empty.left_minus_right_rad.is_none());
}
#[test]
fn subtraction_requires_matching_reference() {
    let mut c = classic();
    c.tracking.subtract_background = true;
    let tracker = Tracker::new(&c, 640, 480);
    let raw = wedge(&c, 0.0, 0.2, 220, 40);
    assert!(tracker.process(&raw, None, 0).is_err());
    let wrong = GrayFrame::new(32, 32, vec![0; 1024], 0, 0).unwrap();
    assert!(tracker.process(&raw, Some(&wrong), 0).is_err());
}
#[test]
fn blank_and_disabled_regions_report_no_angle() {
    let mut c = classic();
    c.tracking.left.enabled = false;
    let frame = GrayFrame::new(640, 480, vec![220; 640 * 480], 0, 0).unwrap();
    let result = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
    assert!(!result.left.enabled);
    assert!(result.right.angle_rad.is_none());
    assert!(result.head.angle_rad.is_none());
    assert!(result.left_minus_right_rad.is_none());
    assert!(
        serde_json::to_string(&result)
            .unwrap()
            .contains("\"angle_rad\":null")
    );
}
#[test]
fn centroid_and_wraparound_sector_track_known_direction() {
    let mut c = classic();
    c.tracking.right.method = Method::Centroid;
    c.tracking.right.start_deg = 300.0;
    c.tracking.right.span_deg = 120.0;
    let frame = wedge(&c, 0.12, 0.32, 230, 20);
    let result = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
    assert!((result.right.image_angle_rad.unwrap() - 0.12).abs() < 0.025);
    assert!(result.right.radius_px.unwrap() > c.tracking.right.inner_radius);
}
#[test]
fn clipping_sector_does_not_detect_image_boundary() {
    let mut c = classic();
    c.tracking.right.hinge = Point { x: 630.0, y: 240.0 };
    let frame = GrayFrame::new(640, 480, vec![120; 640 * 480], 0, 0).unwrap();
    let result = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
    assert!(result.right.coverage < 0.8);
    assert!(result.right.angle_rad.is_none());
}
#[test]
fn two_wings_and_body_bonus_work_on_simulated_insect() {
    let mut c = classic();
    c.tracking.head.enabled = true;
    c.tracking.abdomen.enabled = true;
    let frame = DemoSource::new(640, 480, 120, 8.0).render(0.025, 0);
    let m = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
    assert!(m.left.angle_rad.is_some());
    assert!(m.right.angle_rad.is_some());
    assert!(m.head.angle_rad.is_some());
    assert!(m.abdomen.angle_rad.is_some());
    assert!(m.left_minus_right_rad.is_some());
}
#[test]
fn config_roundtrip_and_invalid_geometry_are_checked() {
    let c = classic();
    let roundtrip: Config = toml::from_str(&toml::to_string_pretty(&c).unwrap()).unwrap();
    assert_eq!(c, roundtrip);
    for change in [0, 1, 2, 3] {
        let mut bad = c.clone();
        match change {
            0 => bad.tracking.left.outer_radius = bad.tracking.left.inner_radius,
            1 => bad.tracking.angle_bins = 0,
            2 => bad.tail = bad.head,
            _ => bad.tracking.right.hinge.x = f32::NAN,
        }
        assert!(bad.validate().is_err());
    }
}

#[test]
fn defaults_open_first_camera_and_accept_any_measurable_edge() {
    let c = Config::default();
    assert!(matches!(c.source, SourceConfig::Camera { ref device, .. } if device == "auto"));
    assert_eq!(c.tracking.right.threshold, 0.0);
    assert_eq!(c.tracking.right.primary_edge, PrimaryEdge::Strongest);
    c.validate().unwrap();
}
#[test]
fn one_level_faint_signal_is_detected_and_live_threshold_can_reject_it() {
    let mut c = classic();
    let frame = wedge(&c, 0.5, 0.3, 230, 229);
    let m = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
    assert!(m.right.angle_rad.is_some());
    assert!(m.right.strength > 0.0 && m.right.strength < 0.035);
    assert_eq!(
        m.right.image_angle_rad,
        m.right.image_angles.first().copied()
    );
    assert!(
        m.right
            .gradients
            .windows(2)
            .all(|g| g[0].abs() >= g[1].abs())
    );
    c.tracking.right.threshold = m.right.peak_gradient + 0.0001;
    let m = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
    assert!(m.right.angle_rad.is_none());
    assert!(m.right.peak_gradient > 0.0);
}
#[test]
fn uniform_signals_never_create_edges_at_zero_threshold() {
    for method in [Method::Edge, Method::WingBlur, Method::Centroid] {
        let mut c = classic();
        c.tracking.right.method = method;
        for level in [0, 1, 120, 220, 255] {
            let frame = GrayFrame::new(640, 480, vec![level; 640 * 480], 0, 0).unwrap();
            let m = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
            assert!(m.right.angle_rad.is_none(), "{method:?}, level {level}");
        }
    }
}
#[test]
fn strongest_edge_at_sector_boundary_is_not_lost() {
    let mut c = classic();
    c.tracking.right.start_deg = 0.0;
    c.tracking.right.span_deg = 60.0;
    let frame = wedge(&c, 0.0, 0.012, 230, 150);
    let m = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
    assert!(m.right.image_angle_rad.is_some());
    assert!(m.right.image_angle_rad.unwrap().abs() < 0.05);
}
#[test]
fn radial_consensus_rejects_a_strong_short_obstruction_over_a_faint_wing() {
    let mut c = classic();
    let mut frame = wedge(&c, 0.7, 0.25, 230, 226);
    let s = &c.tracking.right;
    for y in 0..480 {
        for x in 0..640 {
            let p = Point {
                x: x as f32,
                y: y as f32,
            };
            let r = s.hinge.distance(p);
            let a = s.hinge.angle_to(p);
            if (80.0..103.0).contains(&r) && (a - 0.0).abs() < 0.06 {
                frame.pixels[y * 640 + x] = 10;
            }
        }
    }
    let raw = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
    assert!(raw.right.image_angle_rad.unwrap().abs() < 0.12);
    c.tracking.right.method = Method::WingBlur;
    let filtered = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
    assert!(
        (0.5..0.9).contains(&filtered.right.image_angle_rad.unwrap()),
        "{:?}",
        filtered.right.image_angles
    );
}
#[test]
fn blurred_faint_wing_tracks_a_gradient_around_its_known_angle() {
    let mut c = classic();
    let mut pixels = vec![230; 640 * 480];
    let s = &c.tracking.right;
    for y in 0..480 {
        for x in 0..640 {
            let p = Point {
                x: x as f32,
                y: y as f32,
            };
            let r = s.hinge.distance(p);
            if r >= s.inner_radius - 5.0 && r <= s.outer_radius + 5.0 {
                let delta = rekkefly::tracker::wrap_angle(s.hinge.angle_to(p) - 0.55);
                let blur = 8.0 * (-0.5 * (delta / 0.12).powi(2)).exp();
                pixels[y * 640 + x] -= blur.round() as u8;
            }
        }
    }
    let mut frame = GrayFrame::new(640, 480, pixels, 0, 0).unwrap();
    let m = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
    let a = m.right.image_angle_rad.unwrap();
    assert!(
        ((a - 0.55).abs() - 0.12).abs() < 0.05,
        "blur gradient angle {a}"
    );
    assert!(m.right.strength > 0.0 && m.right.strength < 0.035);
    c.tracking.right.method = Method::WingBlur;
    // A narrow dark-on-light obstruction becomes a bright pulse in foreground.
    let hinge = c.tracking.right.hinge;
    for y in 0..480 {
        for x in 0..640 {
            let p = Point {
                x: x as f32,
                y: y as f32,
            };
            if hinge.distance(p) >= 40.0
                && hinge.distance(p) <= 195.0
                && (hinge.angle_to(p) - 0.0).abs() < 0.012
            {
                frame.pixels[y * 640 + x] = 0;
            }
        }
    }
    let m = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
    let a = m.right.image_angle_rad.unwrap();
    assert!(
        ((a - 0.55).abs() - 0.12).abs() < 0.06,
        "blur with bright pulse {a}"
    );
}
#[test]
fn radial_consensus_keeps_faint_signal_when_other_angles_are_outside_the_image() {
    let mut c = classic();
    c.tracking.right.method = Method::WingBlur;
    c.tracking.right.hinge = Point { x: 610.0, y: 240.0 };
    c.tracking.right.start_deg = 0.0;
    c.tracking.right.span_deg = 145.0;
    let frame = wedge(&c, 105.0_f32.to_radians(), 0.25, 210, 206);
    let m = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
    assert!(m.right.coverage < 0.9);
    let angle = m.right.image_angle_rad.unwrap().to_degrees();
    assert!((95.0..115.0).contains(&angle), "clipped blur angle {angle}");
}

fn bright_pulse(frame: &mut GrayFrame, c: &Config, center: f32, width: f32, lo: f32, hi: f32) {
    let hinge = c.tracking.right.hinge;
    for y in 0..frame.height {
        for x in 0..frame.width {
            let p = Point {
                x: x as f32,
                y: y as f32,
            };
            let r = hinge.distance(p);
            if r >= lo
                && r <= hi
                && rekkefly::tracker::wrap_angle(hinge.angle_to(p) - center).abs() < width * 0.5
            {
                frame.pixels[y as usize * frame.width as usize + x as usize] = 255;
            }
        }
    }
}
#[test]
fn broad_faint_shoulder_survives_bright_thin_pulses_inside_outside_and_near_edge() {
    let mut c = classic();
    c.tracking.dark_on_light = false;
    c.tracking.right.method = Method::WingBlur;
    c.tracking.right.spike_width_deg = 5.0;
    c.tracking.right.primary_edge = PrimaryEdge::TowardHead;
    for level in [1, 4, 12] {
        for pulse in [-0.3, 0.2, 0.49, 0.8] {
            let mut raw = wedge(&c, 0.2, 0.6, 0, level);
            bright_pulse(&mut raw, &c, pulse, 0.018, 40.0, 195.0);
            let m = Tracker::new(&c, 640, 480).process(&raw, None, 0).unwrap();
            let a = m
                .right
                .image_angle_rad
                .expect("faint shoulder should remain");
            assert!(
                (a + 0.1).abs() < 0.05,
                "contrast {level}, pulse {pulse}, wing edge {a}"
            );
            assert!(m.right.angles_rad.len() <= 2);
        }
    }
}
#[test]
fn only_narrow_bright_intrusions_do_not_count_as_a_wing_in_blur_mode() {
    let mut c = classic();
    c.tracking.dark_on_light = false;
    c.tracking.right.method = Method::WingBlur;
    let mut raw = wedge(&c, 0.2, 0.6, 0, 0);
    for angle in [-0.25, 0.35, 0.9] {
        bright_pulse(&mut raw, &c, angle, 0.018, 40.0, 195.0);
    }
    let m = Tracker::new(&c, 640, 480).process(&raw, None, 0).unwrap();
    assert!(
        m.right.angle_rad.is_none(),
        "spikes produced {:?}",
        m.right.angles_rad
    );
    c.tracking.right.method = Method::Edge;
    assert!(
        Tracker::new(&c, 640, 480)
            .process(&raw, None, 0)
            .unwrap()
            .right
            .angle_rad
            .is_some()
    );
}
#[test]
fn broad_shoulder_filter_works_after_saved_background_subtraction_and_live_tuning() {
    let mut c = classic();
    c.tracking.subtract_background = true;
    c.tracking.right.method = Method::WingBlur;
    let bg = wedge(&c, 0.2, 0.6, 80, 80);
    let mut raw = wedge(&c, 0.2, 0.6, 80, 84);
    bright_pulse(&mut raw, &c, 0.85, 0.025, 40.0, 195.0);
    let mut tracker = Tracker::new(&c, 640, 480);
    let m = tracker.process(&raw, Some(&bg), 0).unwrap();
    assert!((m.right.image_angle_rad.unwrap().abs() - 0.1).abs() < 0.05);
    c.tracking.right.threshold = 1.0;
    tracker.update(&c);
    assert!(
        tracker
            .process(&raw, Some(&bg), 0)
            .unwrap()
            .right
            .angle_rad
            .is_none()
    );
    c.tracking.right.threshold = 0.0;
    c.tracking.right.spike_width_deg = 0.0;
    tracker.update(&c);
    let m = tracker.process(&raw, Some(&bg), 0).unwrap();
    assert!((m.right.image_angle_rad.unwrap() - 0.85).abs() < 0.06);
}
#[test]
fn asymmetric_hinge_angle_zero_uses_kinefly_body_axis_projection() {
    let mut c = classic();
    c.tracking.dark_on_light = false;
    c.tracking.right.hinge.y = 275.0;
    let raw = wedge(&c, 0.2, 0.4, 0, 20);
    let m = Tracker::new(&c, 640, 480).process(&raw, None, 0).unwrap();
    assert!((m.right.angle_rad.unwrap() + m.right.image_angle_rad.unwrap()).abs() < 1e-5);
}
/// The tracker inverts and subtracts per sample instead of building a
/// foreground frame. Results must match the explicit full-frame version.
#[test]
fn per_sample_inversion_and_subtraction_match_full_frame_foregrounds() {
    let scene = rekkefly::synth::Scene::new(640, 480, Default::default());
    let raw = scene.render(1.3, 4);
    let background = scene.empty();
    for method in [Method::Edge, Method::WingBlur, Method::Centroid] {
        let mut c = Config::default();
        scene.configure(&mut c);
        for i in 0..4 {
            c.sector_mut(i).enabled = true;
            c.sector_mut(i).method = method;
        }
        let close = |a: &rekkefly::tracker::PartState, b: &rekkefly::tracker::PartState| {
            assert_eq!(a.angle_rad.is_some(), b.angle_rad.is_some(), "{method:?}");
            if let (Some(x), Some(y)) = (a.angle_rad, b.angle_rad) {
                assert!((x - y).abs() < 1e-4, "{method:?}: {x} vs {y}");
            }
            for (p, q) in a.profile.iter().zip(&b.profile) {
                assert!((p - q).abs() < 1e-4);
            }
            if let (Some(x), Some(y)) = (a.radius_px, b.radius_px) {
                assert!((x - y).abs() < 1e-2);
            }
        };
        // Dark-on-light inversion.
        c.tracking.dark_on_light = true;
        let a = Tracker::new(&c, 640, 480).process(&raw, None, 0).unwrap();
        let inverted =
            GrayFrame::new(640, 480, raw.pixels.iter().map(|p| 255 - p).collect(), 0, 0).unwrap();
        c.tracking.dark_on_light = false;
        let b = Tracker::new(&c, 640, 480)
            .process(&inverted, None, 0)
            .unwrap();
        for (x, y) in [
            (&a.left, &b.left),
            (&a.right, &b.right),
            (&a.head, &b.head),
            (&a.abdomen, &b.abdomen),
        ] {
            close(x, y);
        }
        // Background subtraction.
        c.tracking.subtract_background = true;
        let a = Tracker::new(&c, 640, 480)
            .process(&raw, Some(&background), 0)
            .unwrap();
        c.tracking.subtract_background = false;
        let difference = raw.difference(&background).unwrap();
        let b = Tracker::new(&c, 640, 480)
            .process(&difference, None, 0)
            .unwrap();
        for (x, y) in [
            (&a.left, &b.left),
            (&a.right, &b.right),
            (&a.head, &b.head),
            (&a.abdomen, &b.abdomen),
        ] {
            close(x, y);
        }
    }
}

#[test]
fn sub_bin_parabolic_interpolation_resolves_continuous_angles_finer_than_bin_spacing() {
    let mut c = classic();
    c.tracking.dark_on_light = false;
    c.tracking.right.start_deg = -30.0;
    c.tracking.right.span_deg = 120.0; // ~0.502 deg/bin at 240 bins
    c.tracking.right.primary_edge = PrimaryEdge::TowardHead;
    let hinge = c.tracking.right.hinge;
    let tracker_edge = Tracker::new(&c, 640, 480);
    c.tracking.right.method = Method::WingBlur;
    c.tracking.right.contrast_cap = 1.0;
    let tracker_blur = Tracker::new(&c, 640, 480);

    let mut edge_errors = Vec::new();
    let mut blur_errors = Vec::new();
    for k in 0..24 {
        let target_deg = 8.0 + k as f32 * 0.11;
        let target_rad = target_deg.to_radians();
        let mut pixels = vec![20u8; 640 * 480];
        for y in 0..480 {
            for x in 0..640 {
                let p = Point {
                    x: x as f32,
                    y: y as f32,
                };
                let r = hinge.distance(p);
                if (45.0..=195.0).contains(&r) {
                    let delta_deg =
                        rekkefly::tracker::wrap_angle(hinge.angle_to(p) - target_rad).to_degrees();
                    // Smooth 2.4-degree antialiased step centered at target_deg (TowardHead edge on right wing: smaller image angle).
                    let cover = ((delta_deg / 1.2) * 0.5 + 0.5).clamp(0.0, 1.0);
                    let tail = ((38.0 - delta_deg) / 2.0).clamp(0.0, 1.0);
                    pixels[y * 640 + x] = 20 + (120.0 * cover * tail).round() as u8;
                }
            }
        }
        let frame = GrayFrame::new(640, 480, pixels, 0, k).unwrap();
        let me = tracker_edge.process(&frame, None, 0).unwrap();
        let mb = tracker_blur.process(&frame, None, 0).unwrap();
        edge_errors.push((me.right.image_angle_rad.unwrap().to_degrees() - target_deg).abs());
        blur_errors.push((mb.right.image_angle_rad.unwrap().to_degrees() - target_deg).abs());
    }
    edge_errors.sort_by(f32::total_cmp);
    blur_errors.sort_by(f32::total_cmp);
    let edge_median = edge_errors[edge_errors.len() / 2];
    let blur_median = blur_errors[blur_errors.len() / 2];
    assert!(
        edge_median < 0.08 && *edge_errors.last().unwrap() < 0.18,
        "Edge sub-bin median {edge_median:.4}°, max {:.4}°",
        edge_errors.last().unwrap()
    );
    assert!(
        blur_median < 0.10 && *blur_errors.last().unwrap() < 0.22,
        "WingBlur sub-bin median {blur_median:.4}°, max {:.4}°",
        blur_errors.last().unwrap()
    );
}

#[test]
fn polarity_fallback_rotates_selected_edge_to_index_zero_for_zmq_consistency() {
    let mut c = classic();
    c.tracking.dark_on_light = false;
    c.tracking.right.start_deg = -30.0;
    c.tracking.right.span_deg = 90.0;
    c.tracking.right.max_edges = 3;
    c.tracking.right.primary_edge = PrimaryEdge::TowardHead;
    let hinge = c.tracking.right.hinge;

    // Right wing `sense = -1`, so `TowardHead` wants positive `d(profile)/d(bin)`.
    // Build a two-step monotonically DECREASING staircase across angle so BOTH
    // edges have negative `d(profile)/d(bin)` (`by_polarity == None`), with the
    // weaker step closer to head (-5° -> larger relative angle) and the stronger
    // step further toward tail (+25° -> initially index 0 before fallback rotation).
    let mut pixels = vec![10u8; 640 * 480];
    for y in 0..480 {
        for x in 0..640 {
            let p = Point {
                x: x as f32,
                y: y as f32,
            };
            let r = hinge.distance(p);
            if (40.0..=195.0).contains(&r) {
                let deg = hinge.angle_to(p).to_degrees();
                pixels[y * 640 + x] = if deg < -5.0 {
                    220
                } else if deg < 25.0 {
                    160 // weaker -60 drop at -5° (closer to head -> larger relative angle)
                } else {
                    10 // stronger -150 drop at +25° (closer to tail -> smaller relative angle)
                };
            }
        }
    }
    let frame = GrayFrame::new(640, 480, pixels, 0, 1).unwrap();
    let m = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
    assert!(
        m.right.angles_rad.len() >= 2,
        "expected two candidate edges, got {:?}",
        m.right.angles_rad
    );
    assert_eq!(m.right.angles_rad[0], m.right.angle_rad.unwrap());
    assert_eq!(m.right.image_angles[0], m.right.image_angle_rad.unwrap());
    assert_eq!(m.right.gradients[0].abs(), m.right.strength);
    // Outermost toward head (-5° image angle) must be selected over +25°.
    assert!(
        (m.right.image_angle_rad.unwrap().to_degrees() - (-5.0)).abs() < 2.0,
        "expected ~-5°, got {}",
        m.right.image_angle_rad.unwrap().to_degrees()
    );
    let kinefly = KineflyMessage::from(&m);
    assert!(
        (kinefly.y - m.right.angle_rad.unwrap() as f64).abs() < 1e-6,
        "ZMQ y {} disagreed with right.angle_rad {:?}",
        kinefly.y,
        m.right.angle_rad
    );
}

#[test]
fn polarity_selection_ignores_microscopic_noise_ripples_at_zero_threshold() {
    let mut c = classic();
    c.tracking.dark_on_light = false;
    c.tracking.right.start_deg = -30.0;
    c.tracking.right.span_deg = 90.0;
    c.tracking.right.threshold = 0.0;
    c.tracking.right.primary_edge = PrimaryEdge::TowardHead;
    let hinge = c.tracking.right.hinge;

    // Strong 230 -> 10 drop at +20° (negative d/dbin = TowardTail polarity),
    // plus an isolated 1-LSB pixel at +45° creating a ~1e-5 positive TowardHead ripple.
    let mut pixels = vec![10u8; 640 * 480];
    for y in 0..480 {
        for x in 0..640 {
            let p = Point {
                x: x as f32,
                y: y as f32,
            };
            let r = hinge.distance(p);
            if (40.0..=195.0).contains(&r) && hinge.angle_to(p).to_degrees() < 20.0 {
                pixels[y * 640 + x] = 230;
            }
        }
    }
    let glitch = hinge.at(110.0, 45.0_f32.to_radians());
    pixels[glitch.y.round() as usize * 640 + glitch.x.round() as usize] = 11;

    let frame = GrayFrame::new(640, 480, pixels, 0, 2).unwrap();
    let m = Tracker::new(&c, 640, 480).process(&frame, None, 0).unwrap();
    let img_deg = m.right.image_angle_rad.unwrap().to_degrees();
    assert!(
        (img_deg - 20.0).abs() < 2.0,
        "1-pixel noise ripple hijacked edge to {img_deg}°"
    );
}

#[test]
fn centroid_partially_outside_uniform_frame_reports_no_false_angle() {
    let mut c = classic();
    c.tracking.dark_on_light = false;
    c.tracking.right.method = Method::Centroid;
    c.tracking.right.threshold = 0.0;
    c.tracking.right.hinge = Point { x: 610.0, y: 240.0 };
    c.tracking.right.start_deg = -60.0;
    c.tracking.right.span_deg = 160.0;
    let uniform = GrayFrame::new(640, 480, vec![140u8; 640 * 480], 0, 0).unwrap();
    let m = Tracker::new(&c, 640, 480)
        .process(&uniform, None, 0)
        .unwrap();
    assert!(m.right.coverage < 0.8);
    assert!(
        m.right.angle_rad.is_none(),
        "uniform clipped frame reported bogus centroid {:?}",
        m.right.angle_rad
    );
}

#[test]
fn invalid_dimensions_and_unvalidated_grid_parameters_fail_cleanly() {
    let mut c = classic();
    let tiny = GrayFrame::new(1, 1, vec![0], 0, 0).unwrap();
    assert!(Tracker::new(&c, 1, 1).process(&tiny, None, 0).is_err());

    let normal = GrayFrame::new(640, 480, vec![0; 640 * 480], 0, 0).unwrap();
    c.tracking.angle_bins = 1;
    assert!(
        Tracker::new(&c, 640, 480)
            .process(&normal, None, 0)
            .is_err()
    );

    c.tracking.angle_bins = 240;
    c.tracking.radial_samples = 0;
    assert!(
        Tracker::new(&c, 640, 480)
            .process(&normal, None, 0)
            .is_err()
    );

    let bad_canvas = Canvas {
        width: 0,
        height: 10,
        pixels: Vec::new(),
    };
    assert!(bad_canvas.to_jpeg(85).is_err());
}

#[test]
fn steady_state_process_into_performs_zero_heap_allocations() {
    let scene = rekkefly::synth::Scene::new(640, 480, Default::default());
    let raw = scene.render(0.75, 10);
    let bg = scene.empty();

    let mut c = Config::default();
    scene.configure(&mut c);
    c.tracking.left.enabled = true;
    c.tracking.left.method = Method::WingBlur;
    c.tracking.right.enabled = true;
    c.tracking.right.method = Method::Edge;
    c.tracking.head.enabled = true;
    c.tracking.head.method = Method::Centroid;
    c.tracking.abdomen.enabled = true;
    c.tracking.abdomen.method = Method::WingBlur;
    c.tracking.subtract_background = true;

    let tracker = Tracker::new(&c, 640, 480);
    let mut out = Measurement::default();
    // Warm up once so `out` reserves its output vectors.
    tracker.process_into(&raw, Some(&bg), 0, &mut out).unwrap();

    let allocs = count_thread_allocations(|| {
        for k in 1..=50 {
            tracker
                .process_into(&raw, Some(&bg), k * 1_000_000, &mut out)
                .unwrap();
            std::hint::black_box(&out);
        }
    });
    assert_eq!(
        allocs, 0,
        "expected 0 steady-state heap allocations in Tracker::process_into, observed {allocs}"
    );
}
