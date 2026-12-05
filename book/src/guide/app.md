# The window

![The Rekkefly window tracking the Bogong moth, with the debug traces open](../images/main-window.png)

The preview shows the camera image, draggable markers with dark contrast halos,
`L` and `R` wing-hinge tags, and live angle readouts in **degrees** (with an
optional radians readout in **Settings → View & appearance**). The toolbar
displays the rig's instance pill (for example `VR1`), a `MATREX` badge when
connected to a local experiment control mailbox, and a live `REC MM:SS` timer
and trial tag while recording. The footer shows capture speed, ZMQ subscriber
count (`ZMQ :9871 (N sub)`), recording progress, and concise inline status or
fallback reasons.

## Toolbar and context menu

| Control | What it does |
| --- | --- |
| **Start / Stop** | Starts or stops acquisition |
| **Pause / Resume** (`Space`) | Pauses or resumes acquisition |
| **Step** (`.`) | Advances exactly one frame while paused |
| **Record / Stop REC** | Starts and stops video recording ([formats](recording.md)) |
| **Save** (`Cmd/Ctrl+S`) | Saves this rig's configuration (`Save •` when unsaved edits exist) |
| **Settings** (`Escape` closes) | Opens tracking, camera, output, recording, and view controls |
| **Diagnostics** (`D`) | Shows the angle traces and the selected region's angular profile |
| **New window** (`Cmd/Ctrl+N`) | Opens another Rekkefly window for the next rig, diagonally cascaded on screen |

Right-clicking anywhere on the camera preview opens a context menu with the same
primary controls, **Undo / Redo**, **Save background**, and overlay toggles. On
dense multi-rig grid tiles (down to `96×96` logical points), secondary toolbar
buttons collapse into **More**, and below `860 px` window width **Settings**
opens as a draggable floating inspector card over the edge of the canvas so the
live insect and markers stay visible while tuning sliders.

## Editing markers, 4× precision loupe and shortcuts

Drag the dots; see [Placing the markers](../getting-started/markers.md). Body
anchors (`Head`, `Tail`, `Body`) remain visible even when sectors are unchecked.
Dragging a wing handle automatically selects that wing in **Settings** and the
**Angular profile** plot. While dragging a `Hinge`, `Head` or `Tail` handle (or
holding `Shift` over the canvas), a **4× nearest-pixel precision magnifier
loupe** appears in the opposite corner with a subpixel crosshair.

| Shortcut | Action |
| --- | --- |
| `Cmd/Ctrl+Z` / `Cmd/Ctrl+Shift+Z` | 32-step Undo / Redo for marker and configuration edits |
| `Cmd/Ctrl+S` | Save configuration |
| `Space` / `.` | Pause or resume / step 1 frame |
| `O` / `D` | Show or hide overlays / toggle Diagnostics |
| `1`–`4` | Select Left, Right, Head or Abdomen sector |
| `Arrow` / `Shift+Arrow` | Nudge the hovered or last-selected handle by `1.0 px` / `0.1 px` |
| `Escape` | Cancel an active drag or close Settings |

## Settings

![Settings docked beside the camera preview](../images/settings.png)

Use the **Track and draw** checkboxes to enable tracking and overlays by body
part. **Asymmetric wings** allows independent wing edits. For a brightly lit
insect against a dark background, enable **Bright insect on dark background**.
**Ignore legs and antennae** selects the robust wing detector for both wings.

| Section | Contents |
| --- | --- |
| **Detector and markers** | Select **Left**, **Right**, **Head** or **Abdomen** to edit its detector, edge, threshold and geometry and see the live edge strength |
| **View & appearance** | Dark / Light / System theme, overlay visibility, optional radians readout, and pinned 4× precision loupe (saved in `.rekkefly/<stem>.view.json` without dirtying `.toml` configs) |
| **Background** | **Save BG**, **Load saved background**, subtraction and difference preview. Capture an empty scene for the reference image |
| **Camera / input** | Auto-enumerated cameras formatted serial-first (`M01 · /dev/video0 · OV9281`), flagging duplicate factory serials and greying out cameras open in sibling windows; plus optional exact USB serial, video file, network stream or simulated fly |
| **Instance / output** | The instance label, the ZMQ publisher and its bind address, the UDP output's sending and receiving addresses, and the JSONL file |
| **Video / saved state** | **Automatically save configuration**, the recording folder, format, MJPEG quality, write queue and file size |
| **Sampling** | Angular bins, radial samples and the preview frame rate |

At the top, **Restart acquisition** applies source, label and output
changes, and **Reload config** discards unsaved edits by reading the file
again. Greyed fields are set for this run by the command line or the rig
launcher, and cannot be changed here.

## Debug traces

Click **Diagnostics**, or start with `--show plots`, to see two plots below the image.

- **Wing angles · last 8 s**: left (red), right (green) and **L − R** (white),
  from −90° to +90°. Spikes in L − R that the insect did not make are a sign of
  misplaced sectors or something in the sector that is not wing.
- **Angular profile** of the selected wing across its sector: thin is the raw
  intensity; bold is what the robust detector ranks edges on, with legs and
  antennae removed. Vertical lines mark the edges found; the labelled one is
  reported, with its angle.

## Saving

Edits are written 300 ms after you stop dragging, and when you close the window.
Writes are atomic (a new file replaces the old one in a single step), so a crash
cannot leave a half-written config, and the file's comments are kept. Turn **Automatically save configuration** off to experiment without saving; if
unsaved edits exist when you close the window, a confirmation modal offers
**Save & close**, **Discard & close**, or **Cancel**.

Only one window may use a config file at a time. A second window started without
`--config` takes the next rig's config instead (`camera-b.toml`, then
`camera-c.toml`, which it creates).

## When something is wrong

Problems that stop tracking are shown in the window instead of closing it:

| Banner | Meaning |
| --- | --- |
| Amber: the example is playing | No camera could be opened; the banner shows the concise reason inline, and **Outputs paused (sample)** suppresses ZMQ, UDP and JSONL so fake wingbeats are never sent to MATREX VR. Click **Retry camera** to reconnect and re-enable outputs |
| **Outputs off: Bind output port …** | Another program or rig uses that port. Tracking continues in the window; choose another port in **Instance / output** |
| **Recording stopped** | The disk could not keep up, or is full. Tracking continues |

Headless runs and rigs started from a manifest stop with an error instead, so an
experiment never runs silently without its outputs.
