# Recording video

Press **Record**, start with `--record`, or set `record = true` for a rig in its
manifest. Recording shows the camera image as it arrived: without overlays, and
before background subtraction or inversion, so a recording can always be
re-tracked with different settings later.

## What a recording contains

Each session gets its own folder under `recording.directory` (relative to the
config; `recordings/` by default), named from the label, the start time and the
process:

```text
recordings/rig-a-1791769898523379000-63855/
  video-0000.avi, video-0001.avi …   split at segment_mb (1 GiB) to stay within AVI limits
  frames.jsonl                       arrival time and camera sequence number of every frame
  recording.json                     provenance, camera serial/port, clock anchor and trial metadata
  recording-events.jsonl             monotonic + Unix-ns lifecycle events (start, pause, disconnect, stop)
  completion.json                    written atomically after all writers drain on stop
  config.toml                        the settings used
  background.png                     the saved background, if any
```

`frames.jsonl` has one line per recorded frame, so every frame can be matched to
the measurements published while it was tracked (`sequence` and `timestamp_ns`
in the [measurement format](../reference/measurements.md)). When re-tracking a
recorded segment with `rekkefly track` or MCP `track_video`, Rekkefly
automatically replays the recorded hardware sequence numbers and nanosecond
timestamps from a sibling `frames.jsonl` across multi-segment takes and camera
disconnect gaps.

`recording.json` (`schema_version: 1`) records `rekkefly_version`, `os`, `arch`,
`pid`, `instance`, `take_id`, `session_id`, `source_kind`, `camera_serial`,
`camera_hardware_id`, `camera_port_id`, `format`, `clock_anchor`
(`started_unix_ns` and monotonic anchor), and optional `recording_metadata`.
`recording-events.jsonl` flushes structured lifecycle events (`start`, `source`,
`pause`, `resume`, `camera_disconnected`, `camera_reconnected`, `stop`) with
both `unix_ns` and monotonic `elapsed_ns` for two-PC NTP/PTP synchronization.

## Formats

| `format` | Size at 640×480, 60 fps | Bit-exact | Plays in |
| --- | --- | --- | --- |
| `"mjpeg"` (default) | ≈ 1.5–3 MB/s (≈ 5–10 GB per hour) | No; quality 90 is visually lossless for tracking | Rekkefly, VLC, FFmpeg |
| `"png"` | ≈ 8–10 MB/s | Yes | Rekkefly, FFmpeg |
| `"raw"` | 18.4 MB/s (66 GB per hour) | Yes | Rekkefly, VLC, FFmpeg |

Set `quality` (1–100) for MJPEG. On the Bogong moth, quality 75 tracked the same
as lossless frames. To shrink older raw recordings, use
[`rekkefly clip`](video.md#cut-and-shrink-videos-rekkefly-clip).

## Never a silently dropped frame

The camera thread only hands each frame to the recorder; encoding runs on its
own threads, in parallel when frames queue up. Up to `queue_frames` frames (32 by
default) can wait for the disk. If the disk cannot keep up and the queue fills,
recording **stops with a visible error** and tracking continues. A recording
never has frames silently missing.

Headless runs report what was written:

```sh
rekkefly --config rig.toml --headless --record --frames 600 --json
```

```json
{"frames":600, …, "recording":{"accepted":600,"directory":"…/recordings/rig-a-…","error":null,"written":600}, …}
```

## Settings

| Key | Default | Meaning |
| --- | --- | --- |
| `recording.enabled` | `false` | Record from the start of every run |
| `recording.directory` | `"recordings"` | Where session folders go, relative to the config |
| `recording.format` | `"mjpeg"` | `"mjpeg"`, `"png"` or `"raw"` |
| `recording.quality` | `90` | MJPEG quality, 1–100 |
| `recording.queue_frames` | `32` | Frames that may wait for the disk (1–256, at most 256 MiB) |
| `recording.segment_mb` | `1024` | Size at which a new `video-NNNN.avi` starts (16–1900) |

Format changes apply to the next recording. The **Record** button and `--record`
never change `recording.enabled` in the saved config.

## Playing recordings

Recordings open in Rekkefly like any video (`rekkefly recording/video-0000.avi`),
including recordings cut short by a crash or power loss. MJPEG and raw AVI also
play in VLC and FFmpeg.

## Experiment-owned recording

Available since **0.6.3**. This controller integration is optional; Rekkefly
also works independently with the normal GUI and **Record** button.

Launch Rekkefly with an explicit `--config`, an absolute private
`--control-dir`, and a random 32-hex-character `--control-instance`. The
directory's `endpoint.json` identifies the native PID and protocol version 1.
Its capabilities are `native-gui-control`, `per-take-finalization`, and
`owned-take-stop-v1`. The filesystem request and reply schema matches
[HejjéTrac's recording mailbox](https://github.com/pvnkmrksk/hejjetrak/blob/v0.5.3/docs/recording-mailbox.md).

An automated `record_start` uses the fresh absolute `directory` supplied by
the controller inside its reported take directory, honoring optional
`recording_tuning.encoding` (`"configured"`, `"mjpeg"`, `"raw"` or `"png"`),
`record_options` (`raw: true`, optional `debug`), and `recording_metadata`
(`experiment_id`, `trial_id`, `trigger_id`, `trigger_unix_ns` as string or
integer, and up to 32 `tags` key/value pairs persisted in `recording.json`).
MATREX VR supplies a per-run, per-rig root such as
`Companions/processes/takes/<run-id>/<rig-id>-<nonce>/` and archives the finalized
take into the experiment’s media. Manual recording uses `recording.directory`.
Wait for the first accepted frame. Repeating Start with the same active root
reuses that take.
Send `record_stop` with `expected_directory` set to that take directory or
its exact launch root, plus a unique 32-hex-character `stop_request_id`.
Completion reports the same ID as `control_stop_id`, frame counts, and the
capture pause count, and `camera_disconnect_count`. Tracking continues after
the recording writers drain. Stop can finalize an owned take during camera
recovery. During an outage `frames.jsonl` shows the timestamp gap and
`recording-events.jsonl` records `camera_disconnected` and `camera_reconnected`.
The stop command checks that the active recording belongs to that experiment.
MATREX VR waits for `completion.json` with the matching stop ID, drained writers
and equal accepted and written frame counts. In addition to `status`,
`record_start`, `record_stop`, `start`, and `pause`, `endpoint.json` advertises
`step` (single-frame advance while paused), `retry_camera`, `set_config`
(validated RFC 7386 merge patch), and `snapshot` (latest angles, edges, and
optional base64 overlay JPEG).

Set `--no-camera-fallback` when the experiment requires the configured camera.

Run the mailbox regression with `cargo test --locked --test instances experiment_mailbox`.
It launches the headless binary with a simulated input and uses the same
mailbox files and completion receipt as MATREX VR. Run the separate camera
outage regression with `cargo test --locked --lib camera_outage`.
