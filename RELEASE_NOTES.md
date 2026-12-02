## 0.6.6 — Camera binding, reconnection and MATREX VR recording

- Bind a rig to its camera with the hardware ID shown by `rekkefly --list-cameras`.
  Linux USB serial bindings use HejjéTrac’s ID format and follow the camera when
  its device number changes.
- If an established camera stream drops out, Rekkefly retries it and keeps the
  active take open. Exact frame timestamps and the completion receipt preserve
  evidence of the interruption.
- MATREX VR can stop and finalize its take while the camera is offline. Video
  and receipts are saved under the per-run, per-rig directory supplied by MATREX
  VR for archive and replay.

[Camera guide](https://pvnkmrksk.github.io/rekkefly/docs/guide/cameras.html) ·
[Recording guide](https://pvnkmrksk.github.io/rekkefly/docs/guide/recording.html#experiment-owned-recording)
