# Cameras

Rekkefly reads USB and built-in cameras natively on macOS (AVFoundation),
Windows (Media Foundation) and Linux (Video4Linux2). It converts every frame to
8-bit grayscale at the configured processing size, `source.width × source.height`
(640×480 by default).

## Finding your cameras

```sh
rekkefly --list-cameras
```

```text
Use a hardware ID, number, path or name as source.device:
  0: USB Camera (/dev/video0) (usb:0c45:6366:M01:video:0) (usb-port:0000:00:14.0:4.1:video:0)
  1: USB Camera (/dev/video2) (usb:0c45:6366:M02:video:0) (usb-port:0000:00:14.0:4.2:video:0)
```

Add `--json` for structured `devices` entries with `serial`, `hardware_id`,
`port_id`, `hardware_id_ambiguous`, and `preferred_selector`. On macOS, Linux
and Windows alike, Rekkefly queries USB device descriptors (`IOKit` on macOS,
`CfgMgr32` parent USB device instances on Windows, and `sysfs` on Linux) so
hardware serial numbers survive USB port swaps and re-enumeration. On a Mac use
`/Applications/Rekkefly.app/Contents/MacOS/rekkefly --list-cameras`.

## Choosing a camera

Set `source.serial` or `source.device` in the rig's config, pick a camera in
**Settings → Camera / input**, or pass `--serial` / `--device` for one run:

| Value | Meaning | Best for |
| --- | --- | --- |
| `"auto"` | The first camera that opens. Cameras in use by another rig or program are skipped | One camera |
| `source.serial = "M01"` or `"serial:M01"` | Exact USB hardware serial number across Linux, macOS and Windows | Multi-camera rigs with unique serials |
| `"usb:0c45:6366:M01:video:0"` | Canonical USB vendor, product, serial and capture-interface ID (compatible with HejjéTrac) | Multi-interface or multi-rig USB cameras |
| `"usb-port:…"` | Physical USB topology port on Linux, macOS or Windows | Identical cameras sharing a duplicate factory serial (e.g. `UC762`) |
| `"avfoundation:…"`, `"mediafoundation:…"` | OS-native camera ID alias | Backward-compatible macOS and Windows configs |
| `"0"`, `"1"`, … | The camera's position in `--list-cameras`, from 0 | Quick setups |
| `/dev/v4l/by-id/usb-…-video-index0` | A Linux device path. Stays the same when cameras are re-plugged in another order | Fixed Linux rigs |
| `"C920"` | Exact serial match first, else unique case-insensitive camera name match (fails closed if multiple cameras match) | Rigs with different camera models |

Selecting a listed camera in Settings uses `preferred_selector`: its canonical
`usb:…` hardware ID when unique, or its physical `usb-port:…` ID when two
connected cameras report the same factory dummy serial (`hardware_id_ambiguous = true`).
Save its configuration to keep that binding across launches. Missing or
duplicate IDs and non-unique model names fail closed so two arenas can never
silently swap cameras.

On Linux, USB cameras also create metadata-only `/dev/video*` nodes. Rekkefly
lists only nodes that capture video, in number order, so `"1"` means the second
*camera*: often `/dev/video2`, not `/dev/video1`.

```sh
rekkefly --device 1 --label arena-2     # the second camera, for this run only
```

`--device` and the other [run-only overrides](../reference/cli.md#run-only-overrides)
are never saved to the config.

## Size and frame rate

Rekkefly asks the camera for `source.width`, `source.height` and `source.fps`.
If the camera does not offer exactly that mode, it picks the nearest one and
scales the image to the processing size **without changing its aspect ratio**:
stretching would bias every angle. Cameras that offer grayscale modes are used
in grayscale directly, which saves a conversion.

On macOS, Rekkefly 0.6.5 and later read the device's available modes before
opening the stream. If AVFoundation rejects a listed mode, Rekkefly tries
the next ranked mode. The reported source shows the size and frame rate the
camera opened with.

Tracking processes **every** frame the camera delivers. The GUI preview is
drawn at `preview_fps` (40 by default), independently.

Each frame carries the time it arrived and its sequence number. If the computer
falls behind, the camera driver skips exposures; Rekkefly reports such gaps
(`skipped_frames` in MCP measurements) rather than hiding them.

## Permissions

| System | If the camera does not open |
| --- | --- |
| macOS | **System Settings → Privacy & Security → Camera**: turn Rekkefly on. A terminal running `rekkefly` needs the permission itself |
| Windows | **Settings → Privacy & security → Camera**: allow desktop apps |
| Linux | Add yourself to the `video` group: `sudo usermod -aG video $USER`, then log out and back in |

## No camera

In a window opened without a camera, Rekkefly plays the
[Bogong moth example](../getting-started/bogong-moth.md) with an amber banner,
and **suppresses all live outputs** (closing the ZMQ PUB socket and emitting no
UDP or JSONL measurements) so sample wingbeats can never be mistaken for live
animal data. Click **Retry camera** after connecting one to open the camera and
re-enable outputs automatically. Headless runs and rigs started from a manifest
stop with an error instead.

## Reconnection after capture starts

Rekkefly releases the failed stream and retries the same camera with increasing
delays. Exact bindings keep their saved ID. With other selectors, Rekkefly uses
the opened camera's hardware ID or its Linux USB socket when available. Choose
an explicit socket if identical cameras share a serial. Cameras with no
recoverable identity need a manual restart. The preview holds the last image
and the status shows that the camera is reconnecting.

An open recording and the pause state survive the outage. Tracking, output and
video get new frames when the camera returns. The recording timestamps preserve
the gap, and the controller can stop the take during the interruption.
Linux and macOS also retry after a frame timeout. Windows recovery starts when
the Media Foundation driver reports a read failure or device loss.

## Network streams

`source.kind = "network"` reads an RTSP, HTTP or other stream through FFmpeg:

```toml
[source]
kind = "network"
url = "rtsp://192.168.1.20:8554/fly"
width = 640
height = 480
fps = 30
```

FFmpeg must be installed (see [Install](../getting-started/install.md#optional-ffmpeg)).

## The simulated fly

`source.kind = "demo"`, or `--demo` for one run, generates a backlit tethered fly
with beating wings, legs and antennae, so you can test outputs and rigs with no
camera. `beat_hz` sets how fast its stroke amplitude changes (below half the
frame rate).
