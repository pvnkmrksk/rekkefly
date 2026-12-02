use super::{
    CameraEntry,
    native::{rank, try_camera_modes},
};
use anyhow::{Context, Result};
use nokhwa::{
    Buffer,
    utils::{CameraFormat, CameraIndex, FrameFormat},
};
use nokhwa_bindings_macos::{
    AVCaptureDevice, AVCaptureDeviceInput, AVCaptureSession, AVCaptureVideoCallback,
    AVCaptureVideoDataOutput,
};
use std::{sync::Arc, time::Duration};

type Sample = (Vec<u8>, FrameFormat, Option<Duration>);

pub(super) struct Capture {
    session: AVCaptureSession,
    input: AVCaptureDeviceInput,
    output: AVCaptureVideoDataOutput,
    _callback: AVCaptureVideoCallback,
    // The delegate holds a pointer to this sender. Keep it through session teardown.
    _sender: Arc<flume::Sender<Sample>>,
    receiver: flume::Receiver<Sample>,
}

impl Capture {
    pub(super) fn open(
        entry: &CameraEntry,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(Self, CameraFormat)> {
        let index = if entry.id.is_empty() {
            CameraIndex::Index(entry.backend_index)
        } else {
            CameraIndex::String(entry.id.clone())
        };
        // Enumerate first. AVFoundation can reject the first advertised mode.
        let formats = AVCaptureDevice::new(&index)
            .and_then(|device| device.supported_formats())
            .context("Enumerate AVFoundation camera modes")?;
        try_camera_modes(rank(&formats, width, height, fps), |mode| {
            let mut device = AVCaptureDevice::new(&index)?;
            let selected = device.set_all(mode);
            device.unlock();
            selected?;
            let format = device.active_format()?;
            let input = AVCaptureDeviceInput::new(&device)?;
            let session = AVCaptureSession::new();
            let (sender, receiver) = flume::unbounded();
            let sender = Arc::new(sender);
            let callback = AVCaptureVideoCallback::new(c"rekkefly-camera", &sender)?;
            let output = AVCaptureVideoDataOutput::new();
            output.add_delegate(&callback)?;
            output.set_frame_format(format.format())?;

            session.begin_configuration();
            let configured = session.add_input(&input).and_then(|()| {
                let selected = device.set_all(format);
                device.unlock();
                selected?;
                session.add_output(&output)
            });
            session.commit_configuration();
            let capture = Self {
                session,
                input,
                output,
                _callback: callback,
                _sender: sender,
                receiver,
            };
            configured?;
            capture.session.start()?;
            Ok((capture, format))
        })
    }

    pub(super) fn read(&mut self, format: CameraFormat) -> Result<Buffer> {
        let (bytes, _, timestamp) = self
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .context("No AVFoundation frames received within two seconds")?;
        self.receiver.drain();
        Ok(Buffer::with_timestamp(
            format.resolution(),
            &bytes,
            format.format(),
            timestamp,
        ))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.session.stop();
        self.session.remove_output(&self.output);
        self.session.remove_input(&self.input);
    }
}
