use super::{
    CameraEntry, UsbIdentity, native::rank, parse_windows_mf_symlink, resolve_windows_usb_identity,
};
use anyhow::{Context, Result, bail, ensure};
use nokhwa::{
    Buffer, Camera,
    utils::{
        CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType, Resolution,
        frame_formats,
    },
};

#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
struct DevPropKey {
    fmtid: Guid,
    pid: u32,
}

// DEVPKEY_Device_LocationPaths: {a45c254e-df1c-4efd-8020-67d146a850e0}, 37
static DEVPKEY_DEVICE_LOCATION_PATHS: DevPropKey = DevPropKey {
    fmtid: Guid {
        data1: 0xa45c_254e,
        data2: 0xdf1c,
        data3: 0x4efd,
        data4: [0x80, 0x20, 0x67, 0xd1, 0x46, 0xa8, 0x50, 0xe0],
    },
    pid: 37,
};
const CR_SUCCESS: u32 = 0;
const CR_BUFFER_SMALL: u32 = 0x0000_001a;
const CM_LOCATE_DEVNODE_NORMAL: u32 = 0;
const DEVPROP_TYPE_STRING_LIST: u32 = 0x0000_2012;

#[link(name = "CfgMgr32")]
unsafe extern "system" {
    fn CM_Locate_DevNodeW(pdn_dev_inst: *mut u32, p_device_id: *const u16, ul_flags: u32) -> u32;
    fn CM_Get_Parent(pdn_dev_inst: *mut u32, dn_dev_inst: u32, ul_flags: u32) -> u32;
    fn CM_Get_Device_ID_Size(pul_len: *mut u32, dn_dev_inst: u32, ul_flags: u32) -> u32;
    fn CM_Get_Device_IDW(dn_dev_inst: u32, buffer: *mut u16, buffer_len: u32, ul_flags: u32)
    -> u32;
    fn CM_Get_DevNode_PropertyW(
        dn_dev_inst: u32,
        property_key: *const DevPropKey,
        property_type: *mut u32,
        property_buffer: *mut u8,
        property_buffer_size: *mut u32,
        ul_flags: u32,
    ) -> u32;
}

fn locate_devinst(device_instance_id: &str) -> Option<u32> {
    let mut wide: Vec<u16> = device_instance_id.encode_utf16().collect();
    wide.push(0);
    let mut devinst: u32 = 0;
    // SAFETY: Null-terminated UTF-16 string and valid out-pointer passed to CfgMgr32.
    let cr =
        unsafe { CM_Locate_DevNodeW(&raw mut devinst, wide.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) };
    (cr == CR_SUCCESS && devinst != 0).then_some(devinst)
}

fn device_id_of(devinst: u32) -> Option<String> {
    let mut len: u32 = 0;
    // SAFETY: Queries required character count, then reads null-terminated UTF-16 buffer.
    unsafe {
        if CM_Get_Device_ID_Size(&raw mut len, devinst, 0) != CR_SUCCESS || len == 0 || len > 4096 {
            return None;
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        if CM_Get_Device_IDW(devinst, buf.as_mut_ptr(), buf.len() as u32, 0) != CR_SUCCESS {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16(&buf[..end]).ok()
    }
}

fn location_path_of(devinst: u32) -> Option<String> {
    let mut prop_type: u32 = 0;
    let mut bytes_len: u32 = 0;
    // SAFETY: First call queries byte size (CR_BUFFER_SMALL); second call reads bounded UTF-16 multi-sz buffer.
    unsafe {
        let cr = CM_Get_DevNode_PropertyW(
            devinst,
            &raw const DEVPKEY_DEVICE_LOCATION_PATHS,
            &raw mut prop_type,
            std::ptr::null_mut(),
            &raw mut bytes_len,
            0,
        );
        if (cr != CR_BUFFER_SMALL && cr != CR_SUCCESS)
            || prop_type != DEVPROP_TYPE_STRING_LIST
            || !(2..=8192).contains(&bytes_len)
        {
            return None;
        }
        let words = (bytes_len as usize).div_ceil(2);
        let mut wide = vec![0u16; words];
        let mut actual_bytes = (wide.len() * 2) as u32;
        let cr = CM_Get_DevNode_PropertyW(
            devinst,
            &raw const DEVPKEY_DEVICE_LOCATION_PATHS,
            &raw mut prop_type,
            wide.as_mut_ptr().cast::<u8>(),
            &raw mut actual_bytes,
            0,
        );
        if cr != CR_SUCCESS || prop_type != DEVPROP_TYPE_STRING_LIST {
            return None;
        }
        let first = wide.split(|&c| c == 0).next()?;
        (!first.is_empty())
            .then(|| String::from_utf16(first).ok())
            .flatten()
    }
}

/// Resolve parent USB composite serial number and physical USB location path from Win32 PnP.
pub(super) fn query_pnp_identity(symlink: &str) -> UsbIdentity {
    let Some(parsed) = parse_windows_mf_symlink(symlink) else {
        return resolve_windows_usb_identity(symlink, None, None);
    };
    let devinst = locate_devinst(&parsed.device_instance_id);
    let parent_devinst = devinst.and_then(|child| {
        if parsed.mi.is_none() {
            return None;
        }
        let mut parent: u32 = 0;
        // SAFETY: Valid child DEVINST queried for its USB composite parent node.
        let cr = unsafe { CM_Get_Parent(&raw mut parent, child, 0) };
        (cr == CR_SUCCESS && parent != 0).then_some(parent)
    });
    let parent_id = parent_devinst.and_then(device_id_of);
    let location = devinst
        .and_then(location_path_of)
        .or_else(|| parent_devinst.and_then(location_path_of));
    resolve_windows_usb_identity(symlink, parent_id.as_deref(), location.as_deref())
}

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
            camera.info().misc().eq_ignore_ascii_case(&entry.id),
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
