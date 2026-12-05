use super::{
    CameraEntry, IokitUsbDevice,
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
use std::{
    ffi::{CStr, c_char, c_void},
    sync::Arc,
    time::Duration,
};

type Sample = (Vec<u8>, FrameFormat, Option<Duration>);

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingServices(
        main_port: u32,
        matching: *mut c_void,
        existing: *mut u32,
    ) -> i32;
    fn IOIteratorNext(iterator: u32) -> u32;
    fn IOObjectRelease(object: u32) -> i32;
    fn IORegistryEntryCreateCFProperty(
        entry: u32,
        key: *const c_void,
        allocator: *const c_void,
        options: u32,
    ) -> *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(
        alloc: *const c_void,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external_representation: u8,
    ) -> *const c_void;
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> u8;
    fn CFStringGetLength(the_string: *const c_void) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(
        the_string: *const c_void,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    fn CFRelease(cf: *const c_void);
}

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

struct CfGuard(*const c_void);
impl Drop for CfGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Non-null CoreFoundation object returned with Create/Copy ownership.
            unsafe { CFRelease(self.0) };
        }
    }
}

struct IoGuard(u32);
impl Drop for IoGuard {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: Valid Mach/IOKit object handle acquired from IOKit iterator/matching.
            unsafe {
                let _ = IOObjectRelease(self.0);
            }
        }
    }
}

fn cf_property(entry: u32, name: &str) -> Option<CfGuard> {
    // SAFETY: Creates an immutable UTF-8 CFString key, queries IORegistry property, and wraps both in RAII guards.
    unsafe {
        let key = CFGuard_from_str(name)?;
        let value = IORegistryEntryCreateCFProperty(entry, key.0, std::ptr::null(), 0);
        (!value.is_null()).then_some(CfGuard(value))
    }
}

#[allow(non_snake_case)]
unsafe fn CFGuard_from_str(s: &str) -> Option<CfGuard> {
    let len = isize::try_from(s.len()).ok()?;
    let ptr = unsafe {
        CFStringCreateWithBytes(
            std::ptr::null(),
            s.as_ptr(),
            len,
            K_CF_STRING_ENCODING_UTF8,
            0,
        )
    };
    (!ptr.is_null()).then_some(CfGuard(ptr))
}

fn cf_i64(entry: u32, name: &str) -> Option<i64> {
    let prop = cf_property(entry, name)?;
    // SAFETY: Verifies CFTypeID == CFNumberGetTypeID before reading SInt64.
    unsafe {
        if CFGetTypeID(prop.0) != CFNumberGetTypeID() {
            return None;
        }
        let mut value: i64 = 0;
        let ok = CFNumberGetValue(
            prop.0,
            K_CF_NUMBER_SINT64_TYPE,
            (&raw mut value).cast::<c_void>(),
        );
        (ok != 0).then_some(value)
    }
}

fn cf_string(entry: u32, name: &str) -> Option<String> {
    let prop = cf_property(entry, name)?;
    // SAFETY: Verifies CFTypeID == CFStringGetTypeID and bounds-checks UTF-8 extraction buffer.
    unsafe {
        if CFGetTypeID(prop.0) != CFStringGetTypeID() {
            return None;
        }
        let len = CFStringGetLength(prop.0);
        if !(0..=1024).contains(&len) {
            return None;
        }
        let cap = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8)
            .checked_add(1)?
            .clamp(1, 4096);
        let mut buf = vec![0u8; cap as usize];
        let ok = CFStringGetCString(
            prop.0,
            buf.as_mut_ptr().cast::<c_char>(),
            cap,
            K_CF_STRING_ENCODING_UTF8,
        );
        if ok == 0 {
            return None;
        }
        let nul = buf.iter().position(|&b| b == 0)?;
        String::from_utf8(buf[..nul].to_vec()).ok()
    }
}

fn query_service_class(class_name: &CStr) -> Vec<IokitUsbDevice> {
    let mut out = Vec::new();
    // SAFETY: IOServiceMatching returns a dictionary whose retain count is always consumed by IOServiceGetMatchingServices.
    unsafe {
        let matching = IOServiceMatching(class_name.as_ptr());
        if matching.is_null() {
            return out;
        }
        let mut iter: u32 = 0;
        if IOServiceGetMatchingServices(0, matching, &raw mut iter) != 0 || iter == 0 {
            return out;
        }
        let _iter_guard = IoGuard(iter);
        loop {
            let service = IOIteratorNext(iter);
            if service == 0 {
                break;
            }
            let _service_guard = IoGuard(service);
            let Some(vid) = cf_i64(service, "idVendor").and_then(|v| u16::try_from(v).ok()) else {
                continue;
            };
            let Some(pid) = cf_i64(service, "idProduct").and_then(|v| u16::try_from(v).ok()) else {
                continue;
            };
            let location_id = cf_i64(service, "locationID").map(|v| v as u32);
            let serial = cf_string(service, "USB Serial Number")
                .or_else(|| cf_string(service, "kUSBSerialNumberString"))
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let name = cf_string(service, "USB Product Name")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            out.push(IokitUsbDevice {
                location_id,
                vid,
                pid,
                serial,
                name,
            });
        }
    }
    out
}

/// Enumerate attached USB devices from IOKit so external UVC cameras on macOS
/// expose their real hardware serials and USB port location IDs.
pub(super) fn query_usb_devices() -> Vec<IokitUsbDevice> {
    let mut devices = query_service_class(c"IOUSBHostDevice");
    if devices.is_empty() {
        devices = query_service_class(c"IOUSBDevice");
    }
    devices
}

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
