use super::{
    CameraEntry,
    native::{linux_identity, rank},
};
use anyhow::{Context, Result, bail, ensure};
use nokhwa::{
    Buffer,
    utils::{CameraFormat, FrameFormat, Resolution},
};
use std::time::Duration;
use v4l::{
    Device, Format, FourCC,
    buffer::Type,
    frameinterval::FrameIntervalEnum,
    framesize::FrameSizeEnum,
    io::mmap::Stream,
    io::traits::CaptureStream,
    video::{Capture as _, capture::Parameters},
};

const FORMATS: [(FrameFormat, FourCC); 7] = [
    (FrameFormat::GRAY, FourCC { repr: *b"GREY" }),
    (FrameFormat::GRAY, FourCC { repr: *b"GRAY" }),
    (FrameFormat::YUYV, FourCC { repr: *b"YUYV" }),
    (FrameFormat::MJPEG, FourCC { repr: *b"MJPG" }),
    (FrameFormat::NV12, FourCC { repr: *b"NV12" }),
    (FrameFormat::RAWRGB, FourCC { repr: *b"RGB3" }),
    (FrameFormat::RAWBGR, FourCC { repr: *b"BGR3" }),
];

pub(super) struct Capture(Stream<'static>);

fn fps_of(interval: v4l::Fraction) -> Option<u32> {
    interval
        .denominator
        .checked_div(interval.numerator)
        .filter(|rate| *rate > 0)
}

fn modes(device: &Device, wanted: Resolution, fps: u32) -> Result<Vec<(CameraFormat, FourCC)>> {
    let mut modes = Vec::new();
    for native in device.enum_formats().context("Enumerate V4L2 formats")? {
        let fourcc = native.fourcc;
        let Some((format, _)) = FORMATS.iter().find(|(_, code)| *code == fourcc) else {
            continue;
        };
        let sizes = device.enum_framesizes(fourcc).unwrap_or_default();
        let sizes: Vec<_> = if sizes.is_empty() {
            vec![wanted]
        } else {
            sizes
                .into_iter()
                .map(|size| match size.size {
                    FrameSizeEnum::Discrete(size) => Resolution::new(size.width, size.height),
                    FrameSizeEnum::Stepwise(size) => {
                        let aligned = |value: u32, min, max, step: u32| {
                            let step = step.max(1);
                            let offset = value.clamp(min, max) - min;
                            min + (offset / step) * step
                        };
                        Resolution::new(
                            aligned(
                                wanted.width(),
                                size.min_width,
                                size.max_width,
                                size.step_width,
                            ),
                            aligned(
                                wanted.height(),
                                size.min_height,
                                size.max_height,
                                size.step_height,
                            ),
                        )
                    }
                })
                .collect()
        };
        for size in sizes {
            let intervals = device
                .enum_frameintervals(fourcc, size.width(), size.height())
                .unwrap_or_default();
            if intervals.is_empty() {
                modes.push((CameraFormat::new(size, *format, fps), fourcc));
            }
            for interval in intervals {
                let rate = match interval.interval {
                    FrameIntervalEnum::Discrete(interval) => fps_of(interval),
                    FrameIntervalEnum::Stepwise(interval) => fps_of(interval.max)
                        .zip(fps_of(interval.min))
                        .map(|(low, high)| fps.clamp(low.min(high), low.max(high))),
                };
                if let Some(rate) = rate {
                    modes.push((CameraFormat::new(size, *format, rate), fourcc));
                }
            }
        }
    }
    Ok(modes)
}

impl Capture {
    pub(super) fn open(
        entry: &CameraEntry,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(Self, CameraFormat)> {
        let device = Device::with_path(&entry.id).context("Open V4L2 camera")?;
        let verify = || -> Result<()> {
            let current = linux_identity(entry.backend_index).unwrap_or_default();
            ensure!(
                (current.serial, current.hardware_id, current.port_id)
                    == (
                        entry.serial.clone(),
                        entry.hardware_id.clone(),
                        entry.port_id.clone()
                    ),
                "Camera identity changed during open"
            );
            Ok(())
        };
        verify()?;
        let modes = modes(&device, Resolution::new(width, height), fps)?;
        let ranked = rank(
            &modes.iter().map(|(format, _)| *format).collect::<Vec<_>>(),
            width,
            height,
            fps,
        );
        let mut errors = Vec::new();
        for mode in ranked.into_iter().take(4) {
            for (_, code) in modes.iter().filter(|(format, _)| *format == mode) {
                let attempt = (|| {
                    let actual =
                        device.set_format(&Format::new(mode.width(), mode.height(), *code))?;
                    let (format, _) = FORMATS
                        .iter()
                        .find(|(_, code)| *code == actual.fourcc)
                        .context("Driver substituted an unsupported pixel format")?;
                    let params = device.set_params(&Parameters::with_fps(mode.frame_rate()))?;
                    let rate = fps_of(params.interval).context("Invalid V4L2 frame interval")?;
                    verify()?;
                    let mut stream = Stream::new(&device, Type::VideoCapture)?;
                    // A timed-out MMAP queue cannot be reused. Drop it before reopening.
                    stream.set_timeout(Duration::from_secs(2));
                    let size = Resolution::new(actual.width, actual.height);
                    Ok::<_, anyhow::Error>((Self(stream), CameraFormat::new(size, *format, rate)))
                })();
                match attempt {
                    Ok(opened) => return Ok(opened),
                    Err(error) => errors.push(format!("{mode}: {error:#}")),
                }
            }
        }
        ensure!(!errors.is_empty(), "Camera advertised no usable V4L2 modes");
        bail!("{}", errors.join("; "))
    }

    pub(super) fn read(&mut self, format: CameraFormat) -> Result<Buffer> {
        let (data, metadata) = self.0.next()?;
        let data = data
            .get(..metadata.bytesused as usize)
            .filter(|bytes| !bytes.is_empty())
            .context("Invalid V4L2 frame payload length")?;
        Ok(Buffer::new(format.resolution(), data, format.format()))
    }
}
