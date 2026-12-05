# Changelog

All notable changes to Rekkefly are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/) (before 1.0, minor versions may
change behaviour; such changes are listed under **Changed**).

## [Unreleased]

## [0.7.0] - 2026-12-05

### Added

- Cross-OS USB camera hardware serial matching (`source.serial`, `--serial`,
  `serial:<SERIAL>`, and `[[rigs]].serial`) via macOS `IOKit`
  `IOUSBHostDevice`, Windows `CfgMgr32` parent USB device instances, and Linux
  `sysfs`, with duplicate factory-serial detection (`hardware_id_ambiguous`)
  automatically falling back to physical `usb-port:…` IDs in
  `preferred_selector`.
- Multi-instance window grid layout planner (`[layout]` in `rigs.toml`,
  `--grid [CxR|auto|off]`, `--grid-slot SLOT/TOTAL`, `--window-size`,
  `--window-position`, `--monitor`, `--dry-run [--json]`, `VR1`..`VR16`
  canonical port presets, diagonal cascade on **New window**, and automatic OS
  menu-bar/dock clamp refinement).
- Live authenticated loopback Streamable HTTP MCP control server (`POST /mcp` on
  `127.0.0.1:17871..17934` or `--control-bind`, with `0600` PID receipts) so
  `rekkefly mcp` seamlessly discovers, inspects, screenshots, and controls
  running GUI windows alongside headless rigs.
- New MCP tools `list_instances`, `control_rig` (`pause`, `resume`, `step`,
  `retry_camera`, `window_layout`, `arrange_grid`, `set_view`), `gui_inspect`
  (`surfaces`, `screenshot`, `ui`), and `evaluate_tracking` (synthetic
  ground-truth intrusion scenarios and video evaluation), plus O(1) indexed AVI
  frame seek and `include_profiles` / `difference` in `snapshot`.
- MATREX VR source provenance (`source_kind`, `source_fallback`, `session_id`)
  on live ZMQ frames, trial `recording_metadata` and `recording_tuning.encoding`
  support on `record_start`, atomic `recording.json` and monotonic/Unix-ns
  `recording-events.jsonl` sync sidecars, `frames.jsonl` timestamp replay in
  `rekkefly track`, and extended native mailbox commands (`step`,
  `retry_camera`, `set_config`, `snapshot`).
- GUI precision and multi-rig UX upgrades: compact tiles down to `96×96` logical
  points, rig instance pill, `MATREX` and `REC MM:SS` badges, `ZMQ :9871 (N sub)`
  subscriber count, non-occluding floating **Settings** inspector on compact
  windows, primary degrees readout, contrast-halo wing edges and `L`/`R` hinge
  tags, automatic **4× precision magnifier loupe**, **Pause / Step** controls,
  32-step **Undo / Redo**, `.rekkefly/<stem>.view.json` presentation sidecar,
  and serial-first camera picker with occupancy indicators.

### Changed

- Hardened the `wing_blur` detector with dual-scale prefix-sum shoulder scoring,
  radius-aware inner-band morphological opening, valley-aware lobe splitting,
  3-point parabolic sub-bin peak interpolation, zero steady-state capture-thread
  heap allocations (`Tracker::process_into`), and pure IEEE-754 bit-exact
  trigonometric math across macOS, Linux, and Windows.
- Non-unique camera name selectors and shared physical cameras across rigs now
  fail closed instead of risking silent arena swaps.

### Fixed

- Suppress all ZMQ, UDP, and JSONL outputs (`Outputs paused (sample)`) whenever
  a GUI window falls back to the sample video due to a missing camera, and
  re-enable them cleanly when **Retry camera** succeeds.
- Rotate the selected edge into `angles_rad[0]` on `PrimaryEdge` polarity
  fallback so ZMQ `KineflyMessage` angles always match `angle_rad`, and use
  Welford's online algorithm for angle spread statistics.

## [0.6.6] - 2026-12-03

### Added

- Bind a rig to an exact camera identity in Settings, `source.device` or
  `--device`. Linux USB serial IDs use the same format as HejjéTrac.
- Retry the established camera after a disconnect. The take stays open and
  its timestamps and completion receipt preserve the capture gap.

### Fixed

- Acknowledge experiment recording commands after applying them when the worker
  is ready. Allow Stop while the camera is offline and fence it to the
  MATREX VR take. Repeated Start for the same active root reuses that take.

## [0.6.5] - 2026-11-23

### Fixed
- macOS camera startup now enumerates device modes before opening the stream
  and retries the next ranked mode if AVFoundation rejects a setting.

## [0.6.4] - 2026-11-23

### Changed
- Redesigned the preview workspace with a wrapping toolbar, scrollable settings
  that dock beside the preview in wide windows, and resizable diagnostics.
- Show tracking, pause, recording and output status separately in the window.
- Updated serde_json and the ZeroMQ and Tokio test dependencies.

### Fixed
- Keep primary controls and source recovery buttons visible while resizing.

### Documentation
- Update the website for the published 0.6.3 release: recording-control highlights,
  verified installer links, release metadata, citation examples and CLI guidance.
- Link the MATREX VR experiment manual and the companion HejjéTrac/Daari Deepa toolchain, keeping tracker input distinct from experiment telemetry.

## [0.6.3] - 2026-11-08

### Added
- Independent local recording mailbox with experiment-owned Start and Stop, take finalization, and the HejjéTrac-compatible request format.
- `--no-camera-fallback` for runs that require the configured camera.

## [0.6.2] - 2026-10-13

**0.6.2 is the release 0.6.1 was meant to be.** The `v0.6.1` tag was made
before the release changes were merged, so its downloads are named 0.6.0,
report version 0.6.0, show the 0.6.0 release notes, and lack ZMTP 1.0 support.
Its ZMQ fix for Unity is otherwise the same. Every ZeroMQ subscriber that worked
with the Kinefly Docker bridge now works with Rekkefly unchanged.

### Added
- ZMQ subscribers that speak ZMTP 1.0 (libzmq 2.x) are accepted too, as libzmq
  accepts them. They receive every message, since they filter for themselves.
- Release builds stop at once when the tag does not match the version in
  `Cargo.toml`.

### Changed
- Updated the native GUI to eframe/egui 0.36, retaining direct marker and sector
  dragging. Shutdown and worker notifications remain responsive in hidden windows.
- Dependencies: toml 1.1 and toml_edit 0.25; newer GitHub Actions in the
  workflows.

### Fixed
- The downloads, `rekkefly --version` and the release notes carry the release's
  own version.

## [0.6.1] - 2026-10-13

**Unity's NetMQ, and every other ZeroMQ subscriber of libzmq 3 or newer, now
works with Rekkefly unchanged.** This release was tagged before its release
changes were merged: its downloads are named 0.6.0 and report version 0.6.0.
Use 0.6.2.

### Added
- A website at <https://pvnkmrksk.github.io/rekkefly/>: an animated landing page
  that explains what Rekkefly measures, finds the right download for your
  computer, and links to the full documentation.
- A documentation book (mdBook), with search: installation per system, marker
  placement, the Bogong moth example, how the detectors work, real-footage and
  synthetic evidence, multi-rig labs, recording, output formats, the MCP server,
  complete configuration and command-line references, troubleshooting, a guide
  for Kinefly users, and development notes.
- Contributor guide, security policy, code of conduct, issue and pull request
  templates, and Dependabot updates for Cargo and GitHub Actions.
- `tests/docs.rs` keeps the documented command-line help and MCP tool list in
  sync with the program.

### Changed
- Links point to the renamed repository, `pvnkmrksk/rekkefly`, and the website.
- The website shows real footage instead of animations: the Bogong moth as
  filmed, with Rekkefly's tracking drawn on and its measurement of every frame,
  and the moth with painted antennae, classic detector beside Rekkefly
  (`scripts/web_media.py` makes both from the example video).
- Continuous integration is fast for everyday changes. Pull requests and
  pushes run formatting, lints and tests (Linux, plus tests on Windows and
  macOS) in a few minutes; website-only changes build only the website. The
  four-platform release build and installers run for `v*` tags, manual runs,
  and changes to packaging.
- A slow ZMQ subscriber no longer stops the run. As with libzmq, a subscriber
  more than 1,000 messages behind misses messages, and tracking never waits.
  Subscriptions to a topic prefix are honoured.

### Fixed
- **Unity (NetMQ) received no ZMQ messages**, while PlotJuggler and Python did.
  Older NetMQ releases, such as 4.0.0.1 in many Unity projects, speak only the
  ZMTP 2.0 wire protocol, and the ZeroMQ library Rekkefly used spoke only
  ZMTP 3. Rekkefly now has its own publisher that negotiates ZMTP 3.0 or 2.0 as
  libzmq does, so these subscribers receive the messages with no change to
  them. Tested with NetMQ 4.0.0.1 and 4.0.4.4, pyzmq (libzmq 4.3.5) and zmq.rs.
- The ZMQ message is now byte for byte the Kinefly Docker bridge's: the same
  key order, spacing and number format (`{"timestamp_unix": …, "pitch": 0.0,
  …}`), so receivers that compare or parse text exactly see no difference.
- The launchers in the Windows portable ZIP (**Launch Demo**, **Launch All
  Rigs** and the others) ran `rekke.exe`, which no longer exists. They now run
  `rekkefly.exe`. The installer was not affected.

## [0.6.0] - 2026-10-13

**Rekke is now Rekkefly, the new Kinefly.** Settings from Rekke 0.5 are copied
over on first launch.

### Added
- A robust default detector (`method = "wing_blur"`) that ignores legs,
  antennae and narrow lines: narrow features are removed, the median is taken
  across radial bands, and edges are ranked by the wing-blur shoulder behind
  them. On the real Bogong moth, painted antennae moved L − R by more than 5° on
  3 of 900 frames (classic detector: 489).
- The **Bogong moth example**: 30 s of a real tethered moth with measured hinge
  positions, shipped with every download and used when no camera opens.
- `rekkefly mcp`, a Model Context Protocol server with 15 tools, and `--json`
  output for scripts.
- `rekkefly track` for fast offline tracking (about 1,000 frames/s) with CSV
  and JSONL output, and `rekkefly clip` for cutting and shrinking videos.
- Native AVI playback (MJPEG, PNG, raw, uncompressed), including recordings cut
  short by a crash.
- Multi-rig manifests with per-rig `label`, `device`, `video`, ports and
  `record`; one window per config; a **New window** button.
- Run-only overrides: `--device`, `--video`, `--label`, `--zmq-port`,
  `--udp-port`, `--udp-target`.
- Debug traces with L − R, the filtered angular profile and a labelled edge.

### Changed
- MJPEG is the default recording format (about 10× smaller than raw).
- `primary_edge = "toward_head"` chooses the leading edge by polarity.
- New configs use wider sectors (−45° to +85° around each wing).
- In the GUI, a busy output port turns off only that output, with a notice.

### Fixed
- Linux `device = "auto"` failed while `"0"` worked: metadata-only
  `/dev/video*` nodes are now skipped and cameras are tried in order.
- Cameras without the requested size now open in the nearest mode.
- **Record**, `--record` and `--demo` no longer change the saved config.
- `--rigs … --demo` passed conflicting arguments to each rig.
- `rekkefly clip` from MP4/M4V kept only about half of the frames.

## [0.5.1] - 2026-10-12

### Fixed
- The Windows build links the Visual C++ runtime statically, so no separate
  runtime installation is needed.

## [0.5.0] - 2026-10-12

First release as **Rekke** (ರೆಕ್ಕೆ, Kannada for wing); earlier development
versions were called Wingtrace.

### Added
- Native webcam capture on macOS, Windows and Linux, with installers.
- Draggable, mirrored tracking sectors; markers and background saved
  automatically.
- Kinefly Docker-compatible ZMQ output, full UDP measurements, a multi-rig
  launcher, lossless grayscale recording, and a live plot.

[Unreleased]: https://github.com/pvnkmrksk/rekkefly/compare/v0.7.0...HEAD
[0.7.0]: https://github.com/pvnkmrksk/rekkefly/compare/v0.6.6...v0.7.0
[0.6.6]: https://github.com/pvnkmrksk/rekkefly/compare/v0.6.5...v0.6.6
[0.6.2]: https://github.com/pvnkmrksk/rekkefly/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/pvnkmrksk/rekkefly/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/pvnkmrksk/rekkefly/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/pvnkmrksk/rekkefly/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/pvnkmrksk/rekkefly/releases/tag/v0.5.0
