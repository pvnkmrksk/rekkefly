use super::{CameraEntry, native::rank};
use anyhow::{Context, Result, bail, ensure};
use nokhwa::{
    Buffer, Camera,
    utils::{
        CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType, Resolution,
        frame_formats,
    },
};

pub(super) struct Capture(Camera);

impl Capture {
    pub(super) fn open(
        entry: &CameraEntry,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(Self, CameraFormat)> {
        let mut camera = Camera::new(
            CameraIndex::Index(entry.backend_index),
            RequestedFormat::with_formats(RequestedFormatType::None, frame_formats()),
        )?;
        ensure!(
            camera.info().misc() == entry.id,
            "Camera identity changed during open"
        );
        let mut ranked = rank(
            &camera.compatible_camera_formats().unwrap_or_default(),
            width,
            height,
            fps,
        );
        if ranked.is_empty() {
            ranked = [FrameFormat::YUYV, FrameFormat::MJPEG, FrameFormat::NV12]
                .map(|format| CameraFormat::new(Resolution::new(width, height), format, fps))
                .to_vec();
        }
        let mut errors = Vec::new();
        for format in ranked.into_iter().take(4) {
            let request =
                RequestedFormat::with_formats(RequestedFormatType::Exact(format), frame_formats());
            match camera
                .set_camera_requset(request)
                .and_then(|_| camera.open_stream())
            {
                Ok(()) => {
                    let actual = camera.camera_format();
                    return Ok((Self(camera), actual));
                }
                Err(error) => errors.push(format!("{format}: {error}")),
            }
        }
        bail!("{}", errors.join("; "))
    }

    pub(super) fn read(&mut self, _: CameraFormat) -> Result<Buffer> {
        self.0.frame().context("Media Foundation frame")
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.0.stop_stream();
    }
}
