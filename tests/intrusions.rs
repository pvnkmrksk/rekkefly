//! Detector accuracy on synthetic flies with known leading-edge angles,
//! including antennae and legs that intrude into the wing sectors.
use rekkefly::{
    config::{Config, Method, PrimaryEdge},
    synth::{Scene, SceneOptions},
    tracker::Tracker,
};

struct Score {
    frames: usize,
    missing: usize,
    /// Frames with more than 4° error.
    wrong: usize,
    median_deg: f32,
    worst_deg: f32,
}
fn configure(scene: &Scene, method: Method, wide: bool) -> Config {
    let mut c = Config::demo();
    scene.configure(&mut c);
    for (i, s) in [&mut c.tracking.left, &mut c.tracking.right]
        .into_iter()
        .enumerate()
    {
        // −45° to +85° (or +100° to include the antennae) around each wing.
        let reach = if wide { 100.0 } else { 85.0 };
        s.start_deg = if i == 0 { 135.0 } else { -reach };
        s.span_deg = 45.0 + reach;
        s.inner_radius = 55.0;
        s.outer_radius = 185.0;
        s.method = method;
        s.threshold = 0.0;
        s.max_edges = 2;
        s.primary_edge = PrimaryEdge::Strongest;
    }
    c.tracking.head.enabled = false;
    c.tracking.abdomen.enabled = false;
    c
}
fn score(options: SceneOptions, method: Method, wide: bool, subtract: bool) -> Score {
    score_at(options, method, wide, subtract, 640, 480)
}
fn score_at(
    options: SceneOptions,
    method: Method,
    wide: bool,
    subtract: bool,
    width: u32,
    height: u32,
) -> Score {
    let scene = Scene::new(width, height, options);
    let mut config = configure(&scene, method, wide);
    let scale = width as f32 / 640.0;
    for s in [&mut config.tracking.left, &mut config.tracking.right] {
        s.inner_radius *= scale;
        s.outer_radius *= scale;
    }
    if let rekkefly::config::SourceConfig::Demo {
        width: w,
        height: h,
        ..
    } = &mut config.source
    {
        *w = width;
        *h = height;
    }
    config.tracking.subtract_background = subtract;
    let tracker = Tracker::new(&config, width, height);
    let background = scene.empty();
    let mut errors = Vec::new();
    let mut missing = 0;
    for k in 0..360 {
        let t = k as f32 / 30.0;
        let frame = scene.render(t, k);
        let truth = scene.truth(t);
        let m = tracker.process(&frame, Some(&background), 0).unwrap();
        for (wing, part) in [&m.left, &m.right].into_iter().enumerate() {
            match part.angle_rad {
                Some(a) => errors.push((a - truth.front[wing]).abs().to_degrees()),
                None => missing += 1,
            }
        }
    }
    let wrong = errors.iter().filter(|e| **e > 4.0).count() + missing;
    errors.sort_by(f32::total_cmp);
    Score {
        frames: 720,
        missing,
        wrong,
        median_deg: errors.get(errors.len() / 2).copied().unwrap_or(f32::NAN),
        worst_deg: errors.last().copied().unwrap_or(f32::NAN),
    }
}
fn scenarios() -> Vec<(&'static str, SceneOptions, bool)> {
    let base = SceneOptions::default();
    vec![
        (
            "clean flight",
            SceneOptions {
                antennae: false,
                legs: false,
                leg_kicks: false,
                ..base.clone()
            },
            false,
        ),
        ("legs + kicks", base.clone(), false),
        (
            "antennae in sector",
            SceneOptions {
                leg_kicks: false,
                ..base.clone()
            },
            true,
        ),
        (
            "front legs reaching",
            SceneOptions {
                reaching_legs: true,
                ..base.clone()
            },
            true,
        ),
        (
            "faint wings + legs",
            SceneOptions {
                wing_contrast: 0.06,
                ..base.clone()
            },
            true,
        ),
        (
            "noisy faint + reaching",
            SceneOptions {
                wing_contrast: 0.07,
                noise: 3.0,
                reaching_legs: true,
                ..base.clone()
            },
            true,
        ),
        (
            "thick legs ×2.5",
            SceneOptions {
                leg_width: 2.5,
                reaching_legs: true,
                ..base.clone()
            },
            true,
        ),
        (
            "thick faint ×2.5",
            SceneOptions {
                leg_width: 2.5,
                wing_contrast: 0.06,
                ..base.clone()
            },
            true,
        ),
        (
            "wide stroke, big swing",
            SceneOptions {
                front_deg: 62.0,
                modulation_deg: 20.0,
                reaching_legs: true,
                ..base
            },
            true,
        ),
    ]
}
#[test]
#[ignore = "prints a comparison table; run with --ignored --nocapture"]
fn compare_detectors_on_intrusion_scenarios() {
    for (name, options, wide) in scenarios() {
        for subtract in [false, true] {
            for method in [Method::Edge, Method::WingBlur] {
                let s = score(options.clone(), method, wide, subtract);
                println!(
                    "{name:24} {:9} {:8} wrong {:4}/{} missing {:3} median {:5.2}° worst {:6.1}°",
                    format!("{method:?}"),
                    if subtract { "subtract" } else { "raw" },
                    s.wrong,
                    s.frames,
                    s.missing,
                    s.median_deg,
                    s.worst_deg
                );
            }
        }
    }
}
#[test]
#[ignore = "prints a comparison table; run with --ignored --nocapture"]
fn compare_detectors_across_resolutions() {
    for (width, height) in [(320, 240), (1280, 960)] {
        for (name, options, wide) in scenarios() {
            for method in [Method::Edge, Method::WingBlur] {
                let s = score_at(options.clone(), method, wide, false, width, height);
                println!(
                    "{width}×{height} {name:24} {:9} wrong {:4}/{} median {:5.2}° worst {:6.1}°",
                    format!("{method:?}"),
                    s.wrong,
                    s.frames,
                    s.median_deg,
                    s.worst_deg
                );
            }
        }
    }
}
#[test]
#[ignore = "prints a comparison table; run with --ignored --nocapture"]
fn find_the_limits_of_leg_rejection() {
    for leg_width in [3.5, 5.0, 7.0] {
        for reaching in [false, true] {
            let options = SceneOptions {
                leg_width,
                reaching_legs: reaching,
                ..SceneOptions::default()
            };
            let s = score(options, Method::WingBlur, true, false);
            println!(
                "legs ×{leg_width} reaching {reaching}: wrong {:4}/{} median {:5.2}° worst {:6.1}°",
                s.wrong, s.frames, s.median_deg, s.worst_deg
            );
        }
    }
}

/// Fast regression over every leg kick: the default (robust) detector must
/// never be pulled onto a leg, while the classic detector demonstrably is.
fn sweep(options: SceneOptions, method: Option<Method>, subtract: bool) -> (usize, f32) {
    let scene = Scene::new(640, 480, options);
    let mut config = Config::default();
    scene.configure(&mut config);
    config.output.enabled = false;
    config.tracking.subtract_background = subtract;
    if let Some(method) = method {
        config.tracking.left.method = method;
        config.tracking.right.method = method;
    }
    let tracker = Tracker::new(&config, 640, 480);
    let background = scene.empty();
    let (mut wrong, mut worst) = (0, 0.0f32);
    for k in 0..36 {
        let t = 0.5 + k as f32 * 0.2;
        let m = tracker
            .process(&scene.render(t, k), Some(&background), 0)
            .unwrap();
        let truth = scene.truth(t);
        for (wing, part) in [&m.left, &m.right].into_iter().enumerate() {
            let error = part.angle_rad.map_or(f32::INFINITY, |a| {
                (a - truth.front[wing]).abs().to_degrees()
            });
            worst = worst.max(error);
            wrong += usize::from(error > 4.0);
        }
    }
    (wrong, worst)
}
#[test]
fn default_detector_ignores_legs_and_antennae_that_fool_the_classic_one() {
    assert_eq!(Config::default().tracking.left.method, Method::WingBlur);
    let reaching = SceneOptions {
        reaching_legs: true,
        ..SceneOptions::default()
    };
    for subtract in [false, true] {
        let (wrong, worst) = sweep(reaching.clone(), None, subtract);
        assert_eq!(wrong, 0, "robust, subtract {subtract}: worst {worst}°");
        assert!(worst < 2.0, "robust accuracy {worst}°");
        let (wrong, _) = sweep(reaching.clone(), Some(Method::Edge), subtract);
        assert!(wrong > 30, "classic detector should be fooled: {wrong}");
    }
    for options in [
        SceneOptions::default(),
        SceneOptions {
            wing_contrast: 0.06,
            leg_width: 2.5,
            noise: 2.5,
            ..SceneOptions::default()
        },
    ] {
        let (wrong, worst) = sweep(options, None, false);
        assert_eq!(wrong, 0, "worst {worst}°");
    }
}
#[test]
fn robust_detector_matches_the_classic_one_on_a_clean_fly() {
    let clean = SceneOptions {
        antennae: false,
        legs: false,
        leg_kicks: false,
        ..SceneOptions::default()
    };
    for method in [Method::Edge, Method::WingBlur] {
        let (wrong, worst) = sweep(clean.clone(), Some(method), false);
        assert_eq!(wrong, 0, "{method:?} worst {worst}°");
        assert!(worst < 1.0, "{method:?} accuracy {worst}°");
    }
}

/// Regenerate the README figure:
/// REKKEFLY_FIGURE=docs/images/legs-classic-vs-robust.png cargo test --release --test intrusions figure -- --ignored
#[test]
#[ignore = "writes the README figure when REKKEFLY_FIGURE is set"]
fn figure_classic_versus_robust() {
    let Some(out) = std::env::var_os("REKKEFLY_FIGURE") else {
        return;
    };
    let scene = Scene::new(
        640,
        480,
        SceneOptions {
            reaching_legs: true,
            ..SceneOptions::default()
        },
    );
    let t = 1.0;
    let frame = scene.render(t, 30);
    let truth = scene.truth(t);
    let (x0, y0, w, h) = (40u32, 30u32, 560u32, 420u32);
    let mut figure = image::RgbImage::from_pixel(w * 2 + 16, h, image::Rgb([255, 255, 255]));
    for (panel, method) in [Method::Edge, Method::WingBlur].into_iter().enumerate() {
        let mut config = Config::default();
        scene.configure(&mut config);
        config.tracking.left.method = method;
        config.tracking.right.method = method;
        let m = Tracker::new(&config, 640, 480)
            .process(&frame, None, 0)
            .unwrap();
        let ox = panel as u32 * (w + 16);
        for y in 0..h {
            for x in 0..w {
                let v = frame.pixels[((y + y0) * 640 + x + x0) as usize];
                figure.put_pixel(ox + x, y, image::Rgb([v, v, v]));
            }
        }
        let mut line = |a: rekkefly::config::Point,
                        b: rekkefly::config::Point,
                        color: [u8; 3],
                        width: f32,
                        dash: bool| {
            let length = a.distance(b);
            let steps = (length * 4.0) as usize;
            for k in 0..=steps {
                let f = k as f32 / steps as f32;
                if dash && ((f * length / 9.0) as usize).is_multiple_of(2) {
                    continue;
                }
                let (px, py) = (
                    a.x + (b.x - a.x) * f - x0 as f32,
                    a.y + (b.y - a.y) * f - y0 as f32,
                );
                let r = width * 0.5;
                for dy in -(r.ceil() as i32)..=(r.ceil() as i32) {
                    for dx in -(r.ceil() as i32)..=(r.ceil() as i32) {
                        let (x, y) = (px + dx as f32, py + dy as f32);
                        if (dx * dx + dy * dy) as f32 <= r * r + 0.5
                            && x >= 0.0
                            && y >= 0.0
                            && x < w as f32
                            && y < h as f32
                        {
                            figure.put_pixel(ox + x as u32, y as u32, image::Rgb(color));
                        }
                    }
                }
            }
        };
        let colors = [[247, 93, 99], [87, 216, 115]];
        for (wing, sector) in [&config.tracking.left, &config.tracking.right]
            .into_iter()
            .enumerate()
        {
            let hinge = sector.hinge;
            for a in [sector.start_deg, sector.start_deg + sector.span_deg] {
                let a = a.to_radians();
                line(
                    hinge.at(sector.inner_radius, a),
                    hinge.at(sector.outer_radius, a),
                    colors[wing],
                    1.0,
                    false,
                );
            }
            for k in 0..120 {
                let a0 = (sector.start_deg + sector.span_deg * k as f32 / 120.0).to_radians();
                let a1 = (sector.start_deg + sector.span_deg * (k + 1) as f32 / 120.0).to_radians();
                for r in [sector.inner_radius, sector.outer_radius] {
                    line(hinge.at(r, a0), hinge.at(r, a1), colors[wing], 1.0, false);
                }
            }
            // Ground truth (dashed white) and the detector's primary edge.
            let part = if wing == 0 { &m.left } else { &m.right };
            let sense = if wing == 0 { 1.0 } else { -1.0 };
            let origin = if wing == 0 { std::f32::consts::PI } else { 0.0 };
            let true_image = origin + sense * truth.front[wing];
            line(
                hinge.at(sector.inner_radius, true_image),
                hinge.at(sector.outer_radius + 12.0, true_image),
                [255, 255, 255],
                3.0,
                true,
            );
            if let Some(a) = part.image_angle_rad {
                line(
                    hinge.at(sector.inner_radius, a),
                    hinge.at(sector.outer_radius + 12.0, a),
                    [255, 160, 40],
                    3.0,
                    false,
                );
            }
        }
    }
    figure.save(out).unwrap();
}

/// Error statistics including the L−R spikes an experiment would see.
struct Spikes {
    wrong: usize,
    lr_wrong: usize,
    lr_worst: f32,
    median: f32,
}
fn spikes(options: SceneOptions, method: Method, frames: usize) -> Spikes {
    let scene = Scene::new(640, 480, options);
    let mut config = Config::default();
    scene.configure(&mut config);
    config.output.enabled = false;
    config.tracking.left.method = method;
    config.tracking.right.method = method;
    let tracker = Tracker::new(&config, 640, 480);
    let (mut wrong, mut lr_wrong, mut lr_worst) = (0, 0, 0.0f32);
    let mut errors = Vec::new();
    for k in 0..frames {
        let t = k as f32 / 30.0;
        let m = tracker
            .process(&scene.render(t, k as u64), None, 0)
            .unwrap();
        let truth = scene.truth(t);
        for (wing, part) in [&m.left, &m.right].into_iter().enumerate() {
            let e = part.angle_rad.map_or(f32::INFINITY, |a| {
                (a - truth.front[wing]).abs().to_degrees()
            });
            wrong += usize::from(e > 4.0);
            errors.push(e);
        }
        let lr = m.left_minus_right_rad.map_or(f32::INFINITY, |d| {
            (d - (truth.front[0] - truth.front[1])).abs().to_degrees()
        });
        lr_wrong += usize::from(lr > 4.0);
        lr_worst = lr_worst.max(lr);
    }
    errors.sort_by(f32::total_cmp);
    Spikes {
        wrong,
        lr_wrong,
        lr_worst,
        median: errors[errors.len() / 2],
    }
}
fn line_scenarios() -> Vec<(&'static str, SceneOptions)> {
    let quiet = SceneOptions {
        legs: false,
        leg_kicks: false,
        antennae: false,
        ..SceneOptions::default()
    };
    vec![
        (
            "6 lines, as dark as the blur",
            SceneOptions {
                lines: 6,
                ..quiet.clone()
            },
        ),
        (
            "6 lines, half as dark",
            SceneOptions {
                lines: 6,
                line_contrast: 0.07,
                ..quiet.clone()
            },
        ),
        (
            "6 lines, twice as dark",
            SceneOptions {
                lines: 6,
                line_contrast: 0.28,
                ..quiet.clone()
            },
        ),
        (
            "6 lines, 4 px wide",
            SceneOptions {
                lines: 6,
                line_width: 4.0,
                ..quiet.clone()
            },
        ),
        (
            "line hugging edge +3° outside",
            SceneOptions {
                edge_line_deg: Some(3.0),
                ..quiet.clone()
            },
        ),
        (
            "line hugging edge +6° outside",
            SceneOptions {
                edge_line_deg: Some(6.0),
                ..quiet.clone()
            },
        ),
        (
            "line 4° inside the blur",
            SceneOptions {
                edge_line_deg: Some(-4.0),
                ..quiet.clone()
            },
        ),
        (
            "faint wing, 10 lines + legs",
            SceneOptions {
                lines: 10,
                wing_contrast: 0.07,
                line_contrast: 0.07,
                ..SceneOptions::default()
            },
        ),
    ]
}
#[test]
#[ignore = "prints a comparison table; run with --ignored --nocapture"]
fn narrow_lines_of_wing_like_contrast() {
    for (name, options) in line_scenarios() {
        for method in [Method::Edge, Method::WingBlur] {
            let s = spikes(options.clone(), method, 300);
            println!(
                "{name:32} {:9} wing>4° {:4}/600  L−R>4° {:4}/300  L−R worst {:6.1}°  median {:4.2}°",
                format!("{method:?}"),
                s.wrong,
                s.lr_wrong,
                s.lr_worst,
                s.median
            );
        }
    }
}

#[test]
#[ignore = "prints a comparison table; run with --ignored --nocapture"]
fn wide_lines_versus_filter_width() {
    let quiet = SceneOptions {
        legs: false,
        leg_kicks: false,
        antennae: false,
        ..SceneOptions::default()
    };
    let cases = [
        ("clean", quiet.clone()),
        (
            "faint + legs",
            SceneOptions {
                wing_contrast: 0.07,
                ..SceneOptions::default()
            },
        ),
        (
            "lines 6 px",
            SceneOptions {
                lines: 6,
                line_width: 6.0,
                line_contrast: 0.2,
                ..quiet.clone()
            },
        ),
        (
            "lines 9 px",
            SceneOptions {
                lines: 6,
                line_width: 9.0,
                line_contrast: 0.2,
                ..quiet.clone()
            },
        ),
        (
            "lines 12 px",
            SceneOptions {
                lines: 6,
                line_width: 12.0,
                line_contrast: 0.2,
                ..quiet.clone()
            },
        ),
        (
            "edge +4°, 6 px",
            SceneOptions {
                edge_line_deg: Some(4.0),
                line_width: 6.0,
                ..quiet.clone()
            },
        ),
        (
            "edge +8°, 9 px",
            SceneOptions {
                edge_line_deg: Some(8.0),
                line_width: 9.0,
                ..quiet.clone()
            },
        ),
    ];
    for width in [5.0, 8.0, 12.0] {
        for (name, options) in &cases {
            let scene = Scene::new(640, 480, options.clone());
            let mut config = Config::default();
            scene.configure(&mut config);
            config.output.enabled = false;
            config.tracking.left.spike_width_deg = width;
            config.tracking.right.spike_width_deg = width;
            let tracker = Tracker::new(&config, 640, 480);
            let (mut wrong, mut worst) = (0, 0.0f32);
            let mut errors = Vec::new();
            for k in 0..240 {
                let t = k as f32 / 30.0;
                let m = tracker.process(&scene.render(t, k), None, 0).unwrap();
                let truth = scene.truth(t);
                for (wing, part) in [&m.left, &m.right].into_iter().enumerate() {
                    let e = part.angle_rad.map_or(f32::INFINITY, |a| {
                        (a - truth.front[wing]).abs().to_degrees()
                    });
                    wrong += usize::from(e > 4.0);
                    worst = worst.max(e);
                    errors.push(e);
                }
            }
            errors.sort_by(f32::total_cmp);
            println!(
                "filter {width:4}°  {name:16} wrong {wrong:3}/480  median {:4.2}°  worst {worst:6.1}°",
                errors[240]
            );
        }
    }
}
#[test]
#[ignore = "diagnostic: prints failing frames"]
fn diagnose_wide_lines() {
    let options = SceneOptions {
        legs: false,
        leg_kicks: false,
        antennae: false,
        lines: 6,
        line_width: 12.0,
        line_contrast: 0.2,
        ..SceneOptions::default()
    };
    let scene = Scene::new(640, 480, options);
    let mut config = Config::default();
    scene.configure(&mut config);
    config.output.enabled = false;
    let tracker = Tracker::new(&config, 640, 480);
    let mut shown = 0;
    for k in 0..240 {
        let t = k as f32 / 30.0;
        let frame = scene.render(t, k);
        let m = tracker.process(&frame, None, 0).unwrap();
        let truth = scene.truth(t);
        for (wing, part) in [&m.left, &m.right].into_iter().enumerate() {
            let e = part
                .angle_rad
                .map_or(f32::INFINITY, |a| (a - truth.front[wing]).to_degrees());
            if e.abs() > 4.0 && shown < 12 {
                shown += 1;
                println!(
                    "t={t:5.2} wing {wing} truth {:6.1}° got {:?} err {e:6.1}° grads {:?}",
                    truth.front[wing].to_degrees(),
                    part.angles_rad
                        .iter()
                        .map(|a| (a.to_degrees() * 10.0).round() / 10.0)
                        .collect::<Vec<_>>(),
                    part.gradients
                        .iter()
                        .map(|g| (g * 1000.0).round() / 1000.0)
                        .collect::<Vec<_>>()
                );
                if shown == 1 {
                    frame
                        .save(std::path::Path::new("/tmp/claude-0/scratch/wide-fail.png"))
                        .unwrap();
                }
            }
        }
    }
}

/// Narrow lines as dark as the wing blur, inside it, outside it and hugging
/// the leading edge on one wing only: the robust detector keeps L−R clean,
/// while the classic one shows the spikes an experiment would see.
#[test]
fn narrow_lines_never_spike_left_minus_right() {
    let quiet = SceneOptions {
        legs: false,
        leg_kicks: false,
        antennae: false,
        ..SceneOptions::default()
    };
    let cases = [
        SceneOptions {
            lines: 6,
            ..quiet.clone()
        },
        SceneOptions {
            lines: 6,
            line_contrast: 0.28,
            line_width: 4.0,
            ..quiet.clone()
        },
        SceneOptions {
            edge_line_deg: Some(3.0),
            ..quiet.clone()
        },
        SceneOptions {
            edge_line_deg: Some(-4.0),
            ..quiet.clone()
        },
    ];
    for options in &cases {
        let s = spikes(options.clone(), Method::WingBlur, 45);
        assert_eq!(s.wrong, 0, "{options:?}");
        assert_eq!(s.lr_wrong, 0, "{options:?}");
        assert!(
            s.lr_worst < 3.0,
            "L−R worst {}° for {options:?}",
            s.lr_worst
        );
    }
    let classic = spikes(cases[2].clone(), Method::Edge, 45);
    assert!(
        classic.lr_wrong > 5,
        "classic L−R errors {}",
        classic.lr_wrong
    );
}

/// Write the README's L−R trace: REKKEFLY_TRACE=trace.csv cargo test --release
/// --test intrusions trace -- --ignored
#[test]
#[ignore = "writes the README trace when REKKEFLY_TRACE is set"]
fn trace_left_minus_right() {
    let Some(out) = std::env::var_os("REKKEFLY_TRACE") else {
        return;
    };
    let options = SceneOptions {
        lines: 6,
        edge_line_deg: Some(3.0),
        ..SceneOptions::default()
    };
    let scene = Scene::new(640, 480, options);
    let trackers: Vec<Tracker> = [Method::Edge, Method::WingBlur]
        .into_iter()
        .map(|method| {
            let mut config = Config::default();
            scene.configure(&mut config);
            config.output.enabled = false;
            config.tracking.left.method = method;
            config.tracking.right.method = method;
            Tracker::new(&config, 640, 480)
        })
        .collect();
    let mut csv = String::from("t,truth,classic,robust\n");
    for k in 0..360 {
        let t = k as f32 / 30.0;
        let frame = scene.render(t, k);
        let truth = scene.truth(t);
        let lr = |tracker: &Tracker| {
            tracker
                .process(&frame, None, 0)
                .unwrap()
                .left_minus_right_rad
                .map_or("".to_string(), |d| format!("{:.3}", d.to_degrees()))
        };
        csv += &format!(
            "{t:.4},{:.3},{},{}\n",
            (truth.front[0] - truth.front[1]).to_degrees(),
            lr(&trackers[0]),
            lr(&trackers[1])
        );
    }
    std::fs::write(out, csv).unwrap();
}
#[test]
#[ignore = "prints L−R spike statistics for the leg scenes"]
fn leg_scenes_left_minus_right() {
    let clean = SceneOptions {
        antennae: false,
        legs: false,
        leg_kicks: false,
        ..SceneOptions::default()
    };
    let reaching = SceneOptions {
        reaching_legs: true,
        ..SceneOptions::default()
    };
    for (name, options) in [
        ("clean", clean),
        ("kicks", SceneOptions::default()),
        ("reaching", reaching),
    ] {
        for method in [Method::Edge, Method::WingBlur] {
            let s = spikes(options.clone(), method, 360);
            println!(
                "{name:9} {method:?}: wing>4° {} L−R>4° {} L−R worst {:.1}°",
                s.wrong, s.lr_wrong, s.lr_worst
            );
        }
    }
}

/// Cross-OS deterministic bit-exact verification over 60 synthetic intrusion
/// frames covering `WingBlur`, `Edge`, `Centroid`, `Inverted`, `Raw`, and
/// `Difference` foregrounds plus serialized ZMQ/JSON wire payloads.
#[test]
fn cross_os_deterministic_digest_matches_across_detectors_and_foreground_modes() {
    let options = SceneOptions {
        reaching_legs: true,
        noise: 2.0,
        lines: 4,
        ..SceneOptions::default()
    };
    let scene = Scene::new(320, 240, options);
    let background = scene.empty();

    let make_tracker = |dark_on_light: bool, subtract_background: bool| {
        let mut c = Config::demo();
        scene.configure(&mut c);
        c.instance = "det-rig".into();
        if let rekkefly::config::SourceConfig::Demo { width, height, .. } = &mut c.source {
            *width = 320;
            *height = 240;
        }
        c.tracking.dark_on_light = dark_on_light;
        c.tracking.subtract_background = subtract_background;
        c.tracking.left.enabled = true;
        c.tracking.left.method = Method::WingBlur;
        c.tracking.left.start_deg = 135.0;
        c.tracking.left.span_deg = 145.0;
        c.tracking.left.inner_radius = 27.5;
        c.tracking.left.outer_radius = 92.5;
        c.tracking.left.primary_edge = PrimaryEdge::TowardHead;

        c.tracking.right.enabled = true;
        c.tracking.right.method = Method::Edge;
        c.tracking.right.start_deg = -100.0;
        c.tracking.right.span_deg = 145.0;
        c.tracking.right.inner_radius = 27.5;
        c.tracking.right.outer_radius = 92.5;
        c.tracking.right.primary_edge = PrimaryEdge::Strongest;

        c.tracking.head.enabled = true;
        c.tracking.head.method = Method::Centroid;
        c.tracking.head.hinge = c.head;
        c.tracking.head.inner_radius = 6.0;
        c.tracking.head.outer_radius = 24.0;

        c.tracking.abdomen.enabled = true;
        c.tracking.abdomen.method = Method::WingBlur;
        c.tracking.abdomen.hinge = c.tail;
        c.tracking.abdomen.inner_radius = 10.0;
        c.tracking.abdomen.outer_radius = 38.0;
        Tracker::new(&c, 320, 240)
    };

    let trackers = [
        make_tracker(true, false),  // Inverted
        make_tracker(false, false), // Raw
        make_tracker(true, true),   // Difference
    ];

    let mut digest = rekkefly::math::Digest256::new();
    let mut m = rekkefly::tracker::Measurement::default();
    for k in 0..60u64 {
        let t = k as f32 / 30.0;
        let mut frame = scene.render(t, k);
        frame.timestamp_ns = 1_700_000_000_000_000_000 + k * 33_333_333;
        let mode = (k % 3) as usize;
        let bg = (mode == 2).then_some(&background);
        trackers[mode]
            .process_into(&frame, bg, k * 33_333_333, &mut m)
            .unwrap();

        for part in [&m.left, &m.right, &m.head, &m.abdomen] {
            digest.update_opt_f32(part.angle_rad);
            digest.update_opt_f32(part.image_angle_rad);
            digest.update_f32(part.strength);
            digest.update_f32(part.peak_gradient);
            digest.update_f32(part.coverage);
            digest.update_f32(part.intensity);
            digest.update_opt_f32(part.radius_px);
            digest.update(&(part.angles_rad.len() as u32).to_le_bytes());
            for &v in &part.angles_rad {
                digest.update_f32(v);
            }
            for &v in &part.image_angles {
                digest.update_f32(v);
            }
            for &v in &part.gradients {
                digest.update_f32(v);
            }
            for &v in &part.profile {
                digest.update_f32(v);
            }
            for &v in &part.filtered {
                digest.update_f32(v);
            }
        }
        digest.update_opt_f32(m.left_minus_right_rad);
        digest.update_opt_f32(m.left_plus_right_rad);
        let wire = rekkefly::zmq_output::KineflyMessage::from(&m).to_json();
        digest.update(wire.as_bytes());
    }

    let actual = digest.finalize_hex();
    assert_eq!(
        actual, "fa0b89f7c651a1b568a349d91b879712e30012bf94e97cc5d5516588a9a8c40b",
        "cross-OS deterministic 60-frame tracking digest changed: {actual}"
    );
}
