//! Native USB/webcam capture through Nokhwa, with dependable device selection.
//!
//! `device` in a config may be:
//! - `"auto"`: the first camera that opens (busy cameras are skipped);
//! - a number: the camera's position in `rekkefly --list-cameras` (0 = first);
//! - a path such as `/dev/video2` or `/dev/v4l/by-id/...` (Linux, stable);
//! - a hardware or socket ID printed by `rekkefly --list-cameras` (exact);
//! - any other text: a case-insensitive part of the camera name or its ID.
//!
//! On Linux each USB camera also creates metadata-only `/dev/video*` nodes and
//! the kernel's directory order is arbitrary. Rekkefly lists only nodes that can
//! capture video, sorted by number, so `auto` and numbers mean real cameras.
use crate::source::FrameSource;
use anyhow::{Context, Result, bail, ensure};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selector {
    Auto,
    Index(usize),
    Path(String),
    Identity(String),
    Name(String),
}
pub fn parse(device: &str) -> Selector {
    let device = device.trim();
    if device.is_empty() || device.eq_ignore_ascii_case("auto") {
        Selector::Auto
    } else if let Ok(n) = device.parse::<usize>() {
        Selector::Index(n)
    } else if device.starts_with('/') {
        Selector::Path(device.to_owned())
    } else if ["usb:", "usb-port:", "avfoundation:", "mediafoundation:"]
        .iter()
        .any(|prefix| device.starts_with(prefix))
    {
        Selector::Identity(device.to_owned())
    } else {
        Selector::Name(device.to_owned())
    }
}
/// A camera as shown by `--list-cameras`; `position` is what `device = "N"` means.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct CameraEntry {
    pub position: usize,
    pub name: String,
    /// Device path (Linux) or the OS's unique ID, if known.
    pub id: String,
    pub hardware_id: Option<String>,
    pub port_id: Option<String>,
    /// The backend's own index for this camera.
    pub backend_index: u32,
}
impl std::fmt::Display for CameraEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.position, self.name)?;
        for id in std::iter::once(self.id.as_str())
            .filter(|id| !id.is_empty())
            .chain(self.hardware_id.as_deref())
            .chain(self.port_id.as_deref())
        {
            write!(f, " ({id})")?;
        }
        Ok(())
    }
}
impl CameraEntry {
    pub fn preferred_selector(&self) -> String {
        self.hardware_id
            .clone()
            .unwrap_or_else(|| self.position.to_string())
    }
}
/// Which listed cameras a selector may use, in the order to try them.
/// `Err` means the selector names something that is not in the list.
pub fn candidates(selector: &Selector, cameras: &[CameraEntry]) -> Result<Vec<CameraEntry>> {
    match selector {
        Selector::Auto => {
            ensure!(!cameras.is_empty(), "No camera found");
            Ok(cameras.to_vec())
        }
        Selector::Index(n) => cameras.get(*n).cloned().map(|c| vec![c]).with_context(|| {
            format!(
                "Camera {n} not found; {} camera(s) available (numbering starts at 0)",
                cameras.len()
            )
        }),
        Selector::Path(path) => {
            let resolved = std::fs::canonicalize(path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| path.clone());
            let found: Vec<_> = cameras
                .iter()
                .filter(|c| c.id == *path || c.id == resolved)
                .cloned()
                .collect();
            ensure!(!found.is_empty(), "{path} is not a video capture camera");
            Ok(found)
        }
        Selector::Identity(id) => {
            let mut matching = cameras.iter().filter(|camera| {
                camera.hardware_id.as_ref() == Some(id) || camera.port_id.as_ref() == Some(id)
            });
            let camera = matching
                .next()
                .with_context(|| format!("Required camera {id:?} is missing"))?;
            ensure!(
                matching.next().is_none(),
                "Camera identity {id:?} is duplicated; select a unique serial or explicitly bind a USB socket"
            );
            Ok(vec![camera.clone()])
        }
        Selector::Name(name) => {
            let lower = name.to_lowercase();
            let found: Vec<_> = cameras
                .iter()
                .filter(|c| c.id == *name || c.name.to_lowercase().contains(&lower))
                .cloned()
                .collect();
            ensure!(!found.is_empty(), "No camera named like \"{name}\"");
            Ok(found)
        }
    }
}

#[cfg(any(all(feature = "camera", target_os = "linux"), test))]
fn usb_identity(video: &std::path::Path) -> Option<(Option<String>, Option<String>)> {
    let path = video.canonicalize().ok()?;
    let read = |file: &std::path::Path| std::fs::read_to_string(file).ok();
    let index: u32 = read(&path.join("index"))?.trim().parse().ok()?;
    let device = path.ancestors().find(|p| p.join("idVendor").is_file())?;
    let hardware_id = (|| {
        let vendor = read(&device.join("idVendor"))?;
        let product = read(&device.join("idProduct"))?;
        let serial = read(&device.join("serial"))?;
        let (vendor, product, serial) = (vendor.trim(), product.trim(), serial.trim());
        let valid_hex = |s: &str| s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if !valid_hex(vendor)
            || !valid_hex(product)
            || serial.is_empty()
            || serial.chars().any(|c| c.is_control() || c == '#')
        {
            return None;
        }
        Some(format!(
            "usb:{}:{}:{serial}:video:{index}",
            vendor.to_ascii_lowercase(),
            product.to_ascii_lowercase()
        ))
    })();
    let port_id = (|| {
        let (_, ports) = device.file_name()?.to_str()?.split_once('-')?;
        let root = device.ancestors().find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("usb"))
                .is_some_and(|bus| bus.parse::<u32>().is_ok())
        })?;
        let controller = root.parent()?.file_name()?.to_str()?;
        Some(format!("usb-port:{controller}:{ports}:video:{index}"))
    })();
    Some((hardware_id, port_id))
}
#[cfg(feature = "camera")]
fn describe(cameras: &[CameraEntry]) -> String {
    if cameras.is_empty() {
        "No cameras detected".into()
    } else {
        format!(
            "Available: {}",
            cameras
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        )
    }
}

#[cfg(all(feature = "camera", target_os = "linux"))]
mod linux;
#[cfg(all(feature = "camera", target_os = "macos"))]
mod macos;
#[cfg(all(feature = "camera", not(any(target_os = "linux", target_os = "macos"))))]
mod windows;

#[cfg(feature = "camera")]
mod native {
    #[cfg(target_os = "linux")]
    use super::linux::Capture;
    #[cfg(target_os = "macos")]
    use super::macos::Capture;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    use super::windows::Capture;
    use super::*;
    use crate::{
        frame::{GrayFrame, unix_ns},
        source::FramePoll,
    };
    use nokhwa::{
        Buffer,
        pixel_format::RgbFormat,
        utils::{CameraFormat, FrameFormat},
    };
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };
    pub fn initialize() -> Result<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        nokhwa::nokhwa_initialize(move |granted| {
            let _ = tx.send(granted);
        });
        ensure!(
            rx.recv_timeout(std::time::Duration::from_secs(60))
                .context("Camera permission request timed out")?,
            "Camera access denied by the OS. Allow Rekkefly in the system camera privacy settings."
        );
        Ok(())
    }
    #[cfg(target_os = "linux")]
    pub fn list() -> Result<Vec<CameraEntry>> {
        use v4l::capability::Flags;
        let mut nodes: Vec<(u32, std::path::PathBuf)> = std::fs::read_dir("/dev")
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        let n = name.strip_prefix("video")?.parse::<u32>().ok()?;
                        Some((n, e.path()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        nodes.sort();
        let mut cameras = Vec::new();
        let mut denied = Vec::new();
        for (number, path) in nodes {
            match v4l::Device::with_path(&path).and_then(|d| d.query_caps()) {
                Ok(caps)
                    if caps
                        .capabilities
                        .contains(Flags::VIDEO_CAPTURE | Flags::STREAMING) =>
                {
                    let (hardware_id, port_id) = linux_identity(number).unwrap_or_default();
                    cameras.push(CameraEntry {
                        position: cameras.len(),
                        name: caps.card,
                        id: path.to_string_lossy().into_owned(),
                        hardware_id,
                        port_id,
                        backend_index: number,
                    });
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    denied.push(path.display().to_string())
                }
                Err(_) => {}
            }
        }
        if cameras.is_empty() && !denied.is_empty() {
            bail!(
                "Permission denied for {}. Add your user to the 'video' group (sudo usermod -aG video $USER), then log out and in.",
                denied.join(", ")
            );
        }
        Ok(cameras)
    }
    #[cfg(not(target_os = "linux"))]
    pub fn list() -> Result<Vec<CameraEntry>> {
        initialize()?;
        Ok(nokhwa::query(nokhwa::utils::ApiBackend::Auto)
            .context("Enumerate cameras")?
            .iter()
            .enumerate()
            .map(|(position, c)| {
                use nokhwa::utils::CameraIndex;
                let id = c.misc();
                let prefix = if cfg!(target_os = "macos") {
                    "avfoundation"
                } else {
                    "mediafoundation"
                };
                CameraEntry {
                    position,
                    name: c.human_name(),
                    hardware_id: (!id.is_empty()).then(|| format!("{prefix}:{id}")),
                    port_id: None,
                    id,
                    backend_index: match c.index() {
                        CameraIndex::Index(i) => *i,
                        CameraIndex::String(_) => position as u32,
                    },
                }
            })
            .collect())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn linux_identity(number: u32) -> Option<(Option<String>, Option<String>)> {
        usb_identity(&std::path::Path::new("/sys/class/video4linux").join(format!("video{number}")))
    }

    fn preference(format: FrameFormat) -> u32 {
        // Luma-native formats avoid color decoding; MJPEG saves USB bandwidth.
        match format {
            FrameFormat::GRAY => 0,
            FrameFormat::YUYV => 1,
            FrameFormat::MJPEG => 2,
            FrameFormat::NV12 => 3,
            _ => 4,
        }
    }
    /// Rank supported modes: exact size and rate first, then the nearest size
    /// (preferring larger, which is downscaled), then the nearest rate.
    pub fn rank(formats: &[CameraFormat], width: u32, height: u32, fps: u32) -> Vec<CameraFormat> {
        let mut ranked = formats.to_vec();
        ranked.sort_by_key(|f| {
            let (w, h) = (f.resolution().width(), f.resolution().height());
            let size = (w as i64 - width as i64).abs() + (h as i64 - height as i64).abs();
            let smaller = (w < width || h < height) as i64;
            let rate = (f.frame_rate() as i64 - fps as i64).abs();
            let slower = (f.frame_rate() < fps) as i64;
            (
                size > 0,
                smaller,
                size,
                slower,
                rate,
                preference(f.format()),
            )
        });
        ranked.dedup();
        ranked
    }
    #[cfg(target_os = "macos")]
    pub(super) fn try_camera_modes<T>(
        modes: impl IntoIterator<Item = CameraFormat>,
        mut open: impl FnMut(CameraFormat) -> Result<T>,
    ) -> Result<T> {
        let mut errors = Vec::new();
        for mode in modes {
            match open(mode) {
                Ok(camera) => return Ok(camera),
                Err(error) => errors.push(format!("{mode}: {error:#}")),
            }
        }
        ensure!(!errors.is_empty(), "Camera advertised no usable modes");
        bail!("{}", errors.join("; "))
    }

    pub fn open(
        device: &str,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(Box<dyn FrameSource>, String)> {
        let device = device.to_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let (ready, opened) = mpsc::sync_channel(0);
        let (events, receiver) = mpsc::sync_channel(0);
        let (worker_alive, exit) = mpsc::sync_channel::<()>(0);
        let worker = thread::Builder::new().name("native-camera".into()).spawn(move || {
            let _worker_alive = worker_alive;
            let (camera, entry, frame) = match open_initial(&device, width, height, fps) {
                Ok(opened) => opened,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            let format = camera.format;
            let name = entry.hardware_id.as_ref().or(entry.port_id.as_ref());
            let identity = match parse(&device) {
                bound @ Selector::Identity(_) => Some(bound),
                _ => name.map(|id| Selector::Identity(id.clone())),
            };
            let label = format!(
                "{} ({}) · {}×{} {:?} @ {} fps",
                entry.name, name.unwrap_or(&entry.id),
                format.width(), format.height(), format.format(), format.frame_rate(),
            );
            if ready.send(Ok(label)).is_err() {
                return;
            }
            capture_frames(camera, frame, &flag, &events, move || {
                let identity = identity.as_ref().context("Camera has no stable identity; select its device and restart acquisition")?;
                let entry = candidates(identity, &list()?)?.remove(0);
                let camera = NativeCamera::open(&entry, width, height, fps)?;
                ensure!(camera.format.resolution() == format.resolution(),
                    "Camera returned at {}×{}; restore its original {}×{} mode or restart and check calibration",
                    camera.format.width(), camera.format.height(), format.width(), format.height());
                Ok(camera)
            }, NativeCamera::read);
        })?;
        let description = opened
            .recv()
            .context("Camera worker stopped during startup")??;
        Ok((
            Box::new(CameraStream {
                receiver: Some(receiver),
                stop,
                worker: Some(worker),
                exit,
            }),
            description,
        ))
    }

    fn open_initial(
        device: &str,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(NativeCamera, CameraEntry, GrayFrame)> {
        let selector = parse(device);
        if let Selector::Path(path) = &selector {
            ensure!(
                std::path::Path::new(path).exists(),
                "Camera device {path} does not exist (unplugged?)"
            );
        }
        let cameras = list()?;
        let selected = candidates(&selector, &cameras)
            .map_err(|e| anyhow::anyhow!("{e}. {}", describe(&cameras)))?;
        let mut failures = Vec::new();
        for entry in selected {
            match NativeCamera::open(&entry, width, height, fps).and_then(|mut camera| {
                let first = camera.read()?;
                Ok((camera, first))
            }) {
                Ok((camera, first)) => return Ok((camera, entry, first)),
                Err(error) => failures.push(format!("{entry}: {error:#}")),
            }
        }
        bail!(
            "Cannot open camera {device:?} (it may be in use by another program or Rekkefly window). {}",
            failures.join(" | ")
        )
    }

    /// The driver lives on this thread. A synchronous handoff keeps the
    /// control loop responsive during reads/reopens without queuing live frames.
    fn capture_frames<C>(
        camera: C,
        first: GrayFrame,
        stop: &AtomicBool,
        events: &mpsc::SyncSender<FramePoll>,
        mut reopen: impl FnMut() -> Result<C>,
        mut read: impl FnMut(&mut C) -> Result<GrayFrame>,
    ) {
        let mut camera = Some(camera);
        let mut first = Some(first);
        let mut sequence = 0;
        let initial_retry = Duration::from_millis(250);
        let mut retry = initial_retry;
        while !stop.load(Ordering::Relaxed) {
            let result = if let Some(frame) = first.take() {
                Ok(frame)
            } else if let Some(current) = &mut camera {
                read(current)
            } else {
                thread::park_timeout(retry);
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                reopen().and_then(|mut reopened| {
                    let frame = read(&mut reopened)?;
                    camera = Some(reopened);
                    Ok(frame)
                })
            };
            let event = match result {
                Ok(mut frame) => {
                    retry = initial_retry;
                    frame.sequence = sequence;
                    sequence += 1;
                    FramePoll::Frame(frame)
                }
                Err(error) => {
                    if camera.take().is_none() {
                        retry = (retry * 2).min(Duration::from_secs(5));
                    }
                    FramePoll::Waiting(Some(format!("{error:#}")))
                }
            };
            if events.send(event).is_err() {
                break;
            }
        }
    }

    #[test]
    fn capture_worker_retries_a_failed_stream_and_keeps_sequence() {
        let stop = AtomicBool::new(false);
        let (sender, events) = mpsc::sync_channel(0);
        let frame = || GrayFrame::new(1, 1, vec![0], 0, 999).unwrap();
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut retries = 0;
                capture_frames(
                    0,
                    frame(),
                    &stop,
                    &sender,
                    || {
                        retries += 1;
                        ensure!(retries > 1, "Camera missing");
                        Ok(1)
                    },
                    |camera| {
                        ensure!(*camera != 0, "Camera disconnected");
                        Ok(frame())
                    },
                );
            });
            assert!(
                matches!(events.recv().unwrap(), FramePoll::Frame(frame) if frame.sequence == 0)
            );
            assert!(
                matches!(events.recv().unwrap(), FramePoll::Waiting(Some(error)) if error == "Camera disconnected")
            );
            assert!(
                matches!(events.recv().unwrap(), FramePoll::Waiting(Some(error)) if error == "Camera missing")
            );
            assert!(
                matches!(events.recv().unwrap(), FramePoll::Frame(frame) if frame.sequence == 1)
            );
            stop.store(true, Ordering::Relaxed);
            drop(events);
            worker.join().unwrap();
        });
    }

    struct CameraStream {
        receiver: Option<mpsc::Receiver<FramePoll>>,
        stop: Arc<AtomicBool>,
        worker: Option<thread::JoinHandle<()>>,
        exit: mpsc::Receiver<()>,
    }
    impl FrameSource for CameraStream {
        fn next_frame(&mut self, stop: &AtomicBool) -> Result<Option<GrayFrame>> {
            loop {
                match self.poll_frame(stop)? {
                    FramePoll::Frame(frame) => return Ok(Some(frame)),
                    FramePoll::End => return Ok(None),
                    FramePoll::Waiting(_) => {}
                }
            }
        }
        fn poll_frame(&mut self, stop: &AtomicBool) -> Result<FramePoll> {
            if stop.load(Ordering::Relaxed) {
                return Ok(FramePoll::End);
            }
            match self
                .receiver
                .as_ref()
                .unwrap()
                .recv_timeout(Duration::from_millis(25))
            {
                Ok(event) => Ok(event),
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(FramePoll::Waiting(None)),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("Camera worker stopped unexpectedly")
                }
            }
        }
    }
    impl Drop for CameraStream {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            self.receiver.take();
            if let Some(worker) = self.worker.take() {
                worker.thread().unpark();
                // Driver teardown and Media Foundation's synchronous read can stall.
                // Let the recorder and process shut down independently in that case.
                if self.exit.recv_timeout(Duration::from_secs(3))
                    == Err(mpsc::RecvTimeoutError::Disconnected)
                {
                    let _ = worker.join();
                }
            }
        }
    }

    struct NativeCamera {
        capture: Capture,
        format: CameraFormat,
        width: u32,
        height: u32,
        luma: Vec<u8>,
    }
    impl NativeCamera {
        fn open(entry: &CameraEntry, width: u32, height: u32, fps: u32) -> Result<Self> {
            let (capture, format) = Capture::open(entry, width, height, fps)?;
            Ok(Self {
                capture,
                format,
                width,
                height,
                luma: Vec::new(),
            })
        }
        /// Direct luma from V4L2 buffers, whose format labels are reliable.
        #[cfg(target_os = "linux")]
        fn fast_luma(&mut self, buffer: &Buffer) -> Option<(u32, u32)> {
            let (w, h) = (buffer.resolution().width(), buffer.resolution().height());
            let n = w as usize * h as usize;
            let data = buffer.buffer();
            self.luma.clear();
            match buffer.source_frame_format() {
                FrameFormat::GRAY if data.len() >= n => self.luma.extend_from_slice(&data[..n]),
                FrameFormat::NV12 if data.len() >= n * 3 / 2 => {
                    self.luma.extend_from_slice(&data[..n])
                }
                FrameFormat::YUYV if data.len() == n * 2 => {
                    self.luma.extend(data.iter().step_by(2).copied())
                }
                FrameFormat::MJPEG => {
                    let options = zune_core::options::DecoderOptions::default()
                        .jpeg_set_out_colorspace(zune_core::colorspace::ColorSpace::Luma);
                    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(
                        std::io::Cursor::new(data),
                        options,
                    );
                    let pixels = decoder.decode().ok()?;
                    let (dw, dh) = decoder.dimensions()?;
                    if pixels.len() != dw * dh {
                        return None;
                    }
                    self.luma = pixels;
                    return Some((dw as u32, dh as u32));
                }
                _ => return None,
            }
            Some((w, h))
        }
        #[cfg(not(target_os = "linux"))]
        fn fast_luma(&mut self, _: &Buffer) -> Option<(u32, u32)> {
            None
        }
        fn read(&mut self) -> Result<GrayFrame> {
            let buffer = self
                .capture
                .read(self.format)
                .context("Read camera frame")?;
            let time = unix_ns();
            let (w, h) = match self.fast_luma(&buffer) {
                Some(size) => size,
                None => {
                    let rgb = buffer
                        .decode_image::<RgbFormat>()
                        .context("Decode camera pixels")?;
                    let size = (rgb.width(), rgb.height());
                    self.luma.clear();
                    self.luma
                        .extend(rgb.as_raw().as_chunks::<3>().0.iter().map(|p| {
                            ((p[0] as u32 * 77 + p[1] as u32 * 150 + p[2] as u32 * 29) >> 8) as u8
                        }));
                    size
                }
            };
            // Keep the configured coordinate system if the camera negotiated
            // another size, without distorting angles. FPS is measured from arrivals.
            let pixels = crate::frame::fit(
                std::mem::take(&mut self.luma),
                (w, h),
                self.width,
                self.height,
            )?;
            GrayFrame::new(self.width, self.height, pixels, time, 0)
        }
    }
}

/// Open a camera; returns the source and a human-readable description.
pub fn open(
    device: &str,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<(Box<dyn FrameSource>, String)> {
    #[cfg(feature = "camera")]
    {
        native::open(device, width, height, fps)
    }
    #[cfg(not(feature = "camera"))]
    {
        let _ = (device, width, height, fps);
        bail!("Built without native camera support; enable the camera feature")
    }
}
pub fn list() -> Result<Vec<CameraEntry>> {
    #[cfg(feature = "camera")]
    {
        native::list()
    }
    #[cfg(not(feature = "camera"))]
    {
        bail!("Built without camera support")
    }
}
pub fn initialize() -> Result<()> {
    #[cfg(feature = "camera")]
    {
        native::initialize()
    }
    #[cfg(not(feature = "camera"))]
    {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn cams() -> Vec<CameraEntry> {
        [
            ("Front", "/dev/video0", 0),
            ("HD Pro Webcam C920", "/dev/video2", 2),
        ]
        .iter()
        .enumerate()
        .map(|(position, (name, id, n))| CameraEntry {
            position,
            name: (*name).into(),
            id: (*id).into(),
            hardware_id: None,
            port_id: None,
            backend_index: *n,
        })
        .collect()
    }
    #[test]
    fn selectors_parse_auto_numbers_paths_and_names() {
        assert_eq!(parse("auto"), Selector::Auto);
        assert_eq!(parse(" AUTO "), Selector::Auto);
        assert_eq!(parse(""), Selector::Auto);
        assert_eq!(parse("1"), Selector::Index(1));
        assert_eq!(parse("/dev/video2"), Selector::Path("/dev/video2".into()));
        assert_eq!(parse("C920"), Selector::Name("C920".into()));
        assert_eq!(
            parse("usb:0c45:6366:M01:video:0"),
            Selector::Identity("usb:0c45:6366:M01:video:0".into())
        );
    }

    #[test]
    fn binding_follows_serial_and_rejects_missing_or_duplicate_matches() {
        let mut cameras = cams();
        let id = "usb:0c45:6366:M01:video:0";
        let selector = parse(id);
        cameras[1].hardware_id = Some(id.into());
        assert_eq!(cameras[1].preferred_selector(), id);
        assert_eq!(candidates(&selector, &cameras).unwrap()[0].backend_index, 2);
        cameras[1].backend_index = 12;
        cameras.swap(0, 1);
        assert_eq!(
            candidates(&selector, &cameras).unwrap()[0].backend_index,
            12
        );
        cameras[1].hardware_id = Some(id.into());
        let port = "usb-port:0000:00:14.0:4.1:video:0";
        cameras[0].port_id = Some(port.into());
        assert!(
            candidates(&selector, &cameras)
                .unwrap_err()
                .to_string()
                .contains("duplicated")
        );
        assert_eq!(
            candidates(&parse(port), &cameras).unwrap()[0].backend_index,
            12
        );
        cameras[1].hardware_id = None;
        cameras.remove(0);
        assert!(
            candidates(&selector, &cameras)
                .unwrap_err()
                .to_string()
                .contains("missing")
        );
    }

    #[test]
    fn sysfs_serial_survives_socket_and_node_changes() {
        let temp = tempfile::tempdir().unwrap();
        let bus = temp.path().join("controller-test/usb1");
        let device = bus.join("1-4.1");
        let video = device.join("video4linux/video2");
        std::fs::create_dir_all(&video).unwrap();
        for (key, value) in [
            ("idVendor", "0C45\n"),
            ("idProduct", "6366\n"),
            ("serial", "M01\n"),
        ] {
            std::fs::write(device.join(key), value).unwrap();
        }
        std::fs::write(video.join("index"), "0\n").unwrap();
        let original = usb_identity(&video).unwrap();
        assert_eq!(original.0.as_deref(), Some("usb:0c45:6366:M01:video:0"));
        assert_eq!(
            original.1.as_deref(),
            Some("usb-port:controller-test:4.1:video:0")
        );
        let moved = bus.join("1-4.2");
        std::fs::rename(device, &moved).unwrap();
        let new_video = moved.join("video4linux/video12");
        std::fs::rename(moved.join("video4linux/video2"), &new_video).unwrap();
        let reconnected = usb_identity(&new_video).unwrap();
        assert_eq!(original.0, reconnected.0);
        assert_ne!(original.1, reconnected.1);
        std::fs::remove_file(moved.join("serial")).unwrap();
        assert_eq!(usb_identity(&new_video).unwrap(), (None, reconnected.1));
    }
    #[test]
    fn numbers_are_positions_among_capture_cameras_not_dev_nodes() {
        // /dev/video1 is the metadata node of the first camera and is not
        // listed, so "1" is the second real camera at /dev/video2.
        let c = candidates(&Selector::Index(1), &cams()).unwrap();
        assert_eq!(c[0].backend_index, 2);
        let auto = candidates(&Selector::Auto, &cams()).unwrap();
        assert_eq!(auto.len(), 2);
        assert_eq!(auto[0].id, "/dev/video0");
        let error = candidates(&Selector::Index(2), &cams()).unwrap_err();
        assert!(error.to_string().contains("2 camera(s)"));
        assert!(candidates(&Selector::Auto, &[]).is_err());
    }
    #[test]
    fn names_and_paths_select_specific_cameras() {
        let c = candidates(&Selector::Name("c920".into()), &cams()).unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].position, 1);
        let p = candidates(&Selector::Path("/dev/video2".into()), &cams()).unwrap();
        assert_eq!(p[0].position, 1);
        assert!(candidates(&Selector::Path("/dev/video1".into()), &cams()).is_err());
        assert!(candidates(&Selector::Name("Logitech Brio".into()), &cams()).is_err());
    }
    #[cfg(feature = "camera")]
    #[test]
    fn mode_ranking_prefers_exact_then_larger_then_faster() {
        use nokhwa::utils::{CameraFormat, FrameFormat, Resolution};
        let f = |w, h, fmt, fps| CameraFormat::new(Resolution::new(w, h), fmt, fps);
        let modes = [
            f(1280, 720, FrameFormat::MJPEG, 30),
            f(640, 480, FrameFormat::MJPEG, 30),
            f(640, 480, FrameFormat::YUYV, 30),
            f(320, 240, FrameFormat::YUYV, 30),
        ];
        let ranked = native::rank(&modes, 640, 480, 30);
        assert_eq!(ranked[0], f(640, 480, FrameFormat::YUYV, 30));
        assert_eq!(ranked[1], f(640, 480, FrameFormat::MJPEG, 30));
        let ranked = native::rank(&modes, 800, 600, 60);
        assert_eq!(ranked[0].resolution(), Resolution::new(1280, 720));
    }

    #[cfg(all(feature = "camera", target_os = "macos"))]
    #[test]
    fn rejected_macos_mode_is_followed_by_the_next_ranked_mode() {
        use nokhwa::utils::{CameraFormat, FrameFormat, Resolution};
        let resolution = Resolution::new(1920, 1080);
        let rejected = CameraFormat::new(resolution, FrameFormat::YUYV, 15);
        let supported = CameraFormat::new(resolution, FrameFormat::YUYV, 30);
        let mut attempted = Vec::new();
        let opened = native::try_camera_modes(
            native::rank(&[supported, rejected], 1920, 1080, 15),
            |mode| {
                attempted.push(mode);
                if mode == rejected {
                    anyhow::bail!("camera constructor rejected the range minimum");
                }
                Ok(mode)
            },
        )
        .unwrap();
        assert_eq!(attempted, [rejected, supported]);
        assert_eq!(opened, supported);
    }
}
