# Command line

```text
rekkefly                               open the window with the first free rig config
rekkefly VIDEO [--loop] [--fast]       track a video file
rekkefly --config FILE                 a specific rig config
rekkefly --rigs [rigs.toml]            start every rig in a manifest
rekkefly --list-cameras [--json]       show camera numbers, names and paths
rekkefly track VIDEO [options]         track a whole video as fast as possible
rekkefly clip IN OUT [options]         cut or convert a video
rekkefly mcp [--config-dir DIR]        Model Context Protocol server on stdin/stdout
```

On a Mac, use `/Applications/Rekkefly.app/Contents/MacOS/rekkefly` in place of
`rekkefly`, or [add a link](../getting-started/install.md#mac).

## Which config is used

1. `--config FILE`, if given.
2. Otherwise the first rig config not already open in another window:
   `camera-a.toml`, then `camera-b.toml`, then a new `camera-c.toml` and so on,
   in the folder Rekkefly uses for configs ([Files and folders](files.md)).

## Run-only overrides

These change the run, never the saved config:

| Option | Overrides |
| --- | --- |
| `--serial SERIAL` | Exact USB camera hardware serial for this run |
| `--device SEL` | The camera (`auto`, hardware/port ID, index, path or unique name) |
| `--video FILE` (or the `VIDEO` argument) | Track a video instead of the camera |
| `--demo` | Use the simulated fly |
| `--label NAME` | The window title, instance name and recording prefix |
| `--zmq-port P` | The ZMQ publisher port |
| `--udp-port P` | The local UDP sending port |
| `--udp-target IP:PORT` | The UDP receiver |
| `--record` | Record from the start |
| `--no-camera-fallback` | Require the configured camera to open; report an error instead of substituting sample footage |
| `--grid [CxR\|auto\|off]` | Arrange GUI window(s) on a grid (e.g. `2x2`, `4x4`, `auto`, `off`) |
| `--grid-slot SLOT/TOTAL` | Zero-based cell assignment in the grid (e.g. `0/4`) |
| `--window-size WxH` | Logical inner window size in points (`96x96`–`8192x8192`) |
| `--window-position X,Y` | Logical outer top-left position in points (allows negative multi-monitor coordinates) |
| `--monitor INDEX` | Target display index (`0` = primary) |
| `--control-bind IP:PORT` | Bind the live Streamable HTTP MCP control server to an explicit address |
| `--dry-run` | Validate configuration or `--rigs` manifest and print the resolved plan (supports `--json`) without starting capture |

## Experiment recording control

Available since 0.6.3. A controller can launch an independent Rekkefly window
with an explicit config and a private local recording mailbox:

| Option | Meaning |
| --- | --- |
| `--control-dir ABSOLUTE_DIR` | Enable the local recording endpoint in this private directory; requires `--config` and `--control-instance` |
| `--control-instance ID` | A fresh 32-hex-character launch identity supplied by the controller; requires `--control-dir` |

The controller can start and finalize its own take while tracking continues.
Use `--no-camera-fallback` with a camera config when the experiment requires
live camera data. See [Experiment-owned recording](../guide/recording.md#experiment-owned-recording)
for request fields, ownership receipts and take finalization.

## Exit status

0 on success; non-zero, with the reason on standard error, on any error. In
headless runs a missing camera, a busy port or an invalid config is an error.

## Environment variables

| Variable | Effect |
| --- | --- |
| `REKKEFLY_FFMPEG` | Path to the FFmpeg program, for formats other than AVI and for network streams. Default: an `ffmpeg` beside Rekkefly, then on `PATH` |
| `REKKEFLY_SAMPLE` | A video to play instead of the Bogong moth when no camera opens |

The Rekke 0.5 names, `REKKE_FFMPEG` and `REKKE_SAMPLE`, still work.

## Full help

The complete output of `rekkefly --help` and of each subcommand's `--help`.
`tests/docs.rs` keeps this text identical to the program's.

```text
{{#include cli-help.txt}}
```
