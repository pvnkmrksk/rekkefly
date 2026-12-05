//! Native USB/webcam capture through Nokhwa, with dependable cross-OS device selection.
//!
//! `device` in a config may be:
//! - `"auto"`: the first camera that opens (busy cameras are skipped);
//! - `"serial:<SERIAL>"` (or `source.serial = "<SERIAL>"`): exact USB hardware serial;
//! - a number: the camera's position in `rekkefly --list-cameras` (0 = first);
//! - a path such as `/dev/video2` or `/dev/v4l/by-id/...` (Linux, stable);
//! - a hardware or socket ID printed by `rekkefly --list-cameras` (exact);
//! - any other text: an exact serial match, or a unique case-insensitive camera name match.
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
    Serial(String),
    Identity(String),
    Name(String),
}

pub fn parse(device: &str) -> Selector {
    let device = device.trim();
    if device.is_empty() || device.eq_ignore_ascii_case("auto") {
        Selector::Auto
    } else if let Some(serial) = strip_ascii_prefix(device, "serial:") {
        Selector::Serial(serial.trim().to_owned())
    } else if let Ok(n) = device.parse::<usize>() {
        Selector::Index(n)
    } else if device.starts_with('/') {
        Selector::Path(device.to_owned())
    } else if ["usb:", "usb-port:", "avfoundation:", "mediafoundation:"]
        .iter()
        .any(|prefix| strip_ascii_prefix(device, prefix).is_some())
    {
        Selector::Identity(device.to_owned())
    } else {
        Selector::Name(device.to_owned())
    }
}

/// Resolve an explicit `serial` field over `device` when present.
pub fn parse_with_serial(device: &str, serial: Option<&str>) -> Selector {
    if let Some(serial) = serial.map(str::trim).filter(|s| !s.is_empty()) {
        Selector::Serial(serial.to_owned())
    } else {
        parse(device)
    }
}

fn strip_ascii_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

pub fn validate_serial(serial: &str) -> bool {
    !serial.is_empty()
        && serial.len() <= 256
        && serial.trim() == serial
        && !serial.chars().any(|c| c.is_control() || c == '#')
}

pub fn validate_identity(value: &str) -> bool {
    let allows_hash = strip_ascii_prefix(value, "mediafoundation:").is_some();
    !value.is_empty()
        && value.len() <= 512
        && value.trim() == value
        && !value
            .chars()
            .any(|c| c.is_control() || (!allows_hash && c == '#'))
}

pub fn format_usb_hardware_id(vid: u16, pid: u16, serial: &str, interface: u32) -> Option<String> {
    let serial = serial.trim();
    validate_serial(serial).then(|| format!("usb:{vid:04x}:{pid:04x}:{serial}:video:{interface}"))
}

/// Extracted hardware serial and port bindings for a camera.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsbIdentity {
    pub serial: Option<String>,
    pub hardware_id: Option<String>,
    pub port_id: Option<String>,
}

/// A camera as shown by `--list-cameras`; `position` is what `device = "N"` means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraEntry {
    pub position: usize,
    pub name: String,
    /// Device path (Linux) or the OS's unique ID, if known.
    pub id: String,
    pub serial: Option<String>,
    pub hardware_id: Option<String>,
    pub port_id: Option<String>,
    /// True when more than one enumerated camera reports the same `hardware_id`
    /// (for example unprovisioned cameras sharing a factory serial like `UC762`).
    pub hardware_id_ambiguous: bool,
    /// The backend's own index for this camera.
    pub backend_index: u32,
}

impl serde::Serialize for CameraEntry {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        struct Repr<'a> {
            position: usize,
            name: &'a str,
            id: &'a str,
            serial: Option<&'a str>,
            hardware_id: Option<&'a str>,
            port_id: Option<&'a str>,
            hardware_id_ambiguous: bool,
            preferred_selector: String,
            backend_index: u32,
        }
        Repr {
            position: self.position,
            name: &self.name,
            id: &self.id,
            serial: self.serial.as_deref(),
            hardware_id: self.hardware_id.as_deref(),
            port_id: self.port_id.as_deref(),
            hardware_id_ambiguous: self.hardware_id_ambiguous,
            preferred_selector: self.preferred_selector(),
            backend_index: self.backend_index,
        }
        .serialize(serializer)
    }
}

impl std::fmt::Display for CameraEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.position, self.name)?;
        for id in std::iter::once(self.id.as_str())
            .filter(|id| !id.is_empty())
            .chain(self.hardware_id.as_deref().filter(|h| {
                // Avoid printing `avfoundation:X` twice when `id` is `X`.
                strip_ascii_prefix(h, "avfoundation:") != Some(self.id.as_str())
                    && strip_ascii_prefix(h, "mediafoundation:") != Some(self.id.as_str())
            }))
            .chain(self.port_id.as_deref())
        {
            write!(f, " ({id})")?;
        }
        if self.hardware_id_ambiguous {
            write!(f, " [ambiguous serial]")?;
        }
        Ok(())
    }
}

impl CameraEntry {
    pub fn preferred_selector(&self) -> String {
        self.hardware_id
            .as_ref()
            .filter(|_| !self.hardware_id_ambiguous)
            .or(self.port_id.as_ref())
            .cloned()
            .unwrap_or_else(|| self.position.to_string())
    }
}

/// Mark cameras that share an identical `hardware_id` so UI and scripts never
/// treat a duplicated factory dummy serial (such as `UC762`) as unique.
pub fn mark_ambiguous_identities(cameras: &mut [CameraEntry]) {
    let ids: Vec<Option<String>> = cameras.iter().map(|c| c.hardware_id.clone()).collect();
    for (index, camera) in cameras.iter_mut().enumerate() {
        camera.hardware_id_ambiguous = ids[index].as_ref().is_some_and(|id| {
            ids.iter()
                .filter(|other| other.as_ref() == Some(id))
                .count()
                > 1
        });
    }
}

fn usb_id_case_fold(id: &str) -> Option<(String, String, String, String)> {
    let rest = strip_ascii_prefix(id, "usb:")?;
    let (vid, rest) = rest.split_once(':')?;
    let (pid, rest) = rest.split_once(':')?;
    let (serial, idx) = rest.rsplit_once(":video:")?;
    Some((
        vid.to_ascii_lowercase(),
        pid.to_ascii_lowercase(),
        serial.to_ascii_lowercase(),
        idx.to_owned(),
    ))
}

fn entry_matches_identity(entry: &CameraEntry, id: &str, case_fold_usb_serial: bool) -> bool {
    if entry.hardware_id.as_deref() == Some(id) || entry.port_id.as_deref() == Some(id) {
        return true;
    }
    if let Some(raw) = strip_ascii_prefix(id, "avfoundation:") {
        return !entry.id.is_empty() && entry.id == raw;
    }
    if let Some(raw) = strip_ascii_prefix(id, "mediafoundation:") {
        return !entry.id.is_empty() && entry.id.eq_ignore_ascii_case(raw);
    }
    if case_fold_usb_serial
        && let (Some(a), Some(b)) = (
            entry.hardware_id.as_deref().and_then(usb_id_case_fold),
            usb_id_case_fold(id),
        )
    {
        return a == b;
    }
    false
}

/// Which listed cameras a selector may use, in the order to try them.
/// `Err` means the selector names something missing or ambiguous.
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
            ensure!(
                found.len() == 1,
                "Camera path {path:?} matched multiple capture devices"
            );
            Ok(found)
        }
        Selector::Serial(serial) => {
            ensure!(
                validate_serial(serial),
                "Camera serial {serial:?} must be 1–256 characters without surrounding whitespace, control characters or '#'"
            );
            let mut matching: Vec<_> = cameras
                .iter()
                .filter(|c| c.serial.as_deref() == Some(serial.as_str()))
                .cloned()
                .collect();
            if matching.is_empty() {
                matching = cameras
                    .iter()
                    .filter(|c| {
                        c.serial
                            .as_deref()
                            .is_some_and(|s| s.eq_ignore_ascii_case(serial))
                    })
                    .cloned()
                    .collect();
            }
            ensure!(
                !matching.is_empty(),
                "Required camera with serial {serial:?} is missing"
            );
            ensure!(
                matching.len() == 1,
                "Camera serial {serial:?} is duplicated across {} cameras; program unique serials or explicitly bind a USB socket (usb-port:...)",
                matching.len()
            );
            Ok(matching)
        }
        Selector::Identity(id) => {
            ensure!(
                validate_identity(id),
                "Camera identity {id:?} must be 1–512 characters without surrounding whitespace or control characters"
            );
            let mut matching: Vec<_> = cameras
                .iter()
                .filter(|camera| entry_matches_identity(camera, id, false))
                .cloned()
                .collect();
            if matching.is_empty() {
                matching = cameras
                    .iter()
                    .filter(|camera| entry_matches_identity(camera, id, true))
                    .cloned()
                    .collect();
            }
            ensure!(!matching.is_empty(), "Required camera {id:?} is missing");
            ensure!(
                matching.len() == 1,
                "Camera identity {id:?} is duplicated; select a unique serial or explicitly bind a USB socket"
            );
            Ok(matching)
        }
        Selector::Name(name) => {
            // Check exact/case-insensitive USB hardware serial before fuzzy model names.
            let serial_matches: Vec<_> = cameras
                .iter()
                .filter(|c| {
                    c.serial
                        .as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case(name))
                })
                .cloned()
                .collect();
            if !serial_matches.is_empty() {
                ensure!(
                    serial_matches.len() == 1,
                    "Camera serial {name:?} is duplicated; select a unique serial or explicitly bind a USB socket"
                );
                return Ok(serial_matches);
            }
            let lower = name.to_lowercase();
            let found: Vec<_> = cameras
                .iter()
                .filter(|c| c.id == *name || c.name.to_lowercase().contains(&lower))
                .cloned()
                .collect();
            ensure!(!found.is_empty(), "No camera named like \"{name}\"");
            ensure!(
                found.len() == 1,
                "Camera name {name:?} is ambiguous ({} identical/matching cameras); bind by serial, hardware ID, USB socket, or camera number",
                found.len()
            );
            Ok(found)
        }
    }
}

/// Resolve the preferred candidate camera for `device` from `cameras`.
pub fn select(cameras: &[CameraEntry], device: &str) -> Result<CameraEntry> {
    select_with_serial(cameras, device, None)
}

/// Resolve the preferred candidate camera for `(device, serial)` from `cameras`.
pub fn select_with_serial(
    cameras: &[CameraEntry],
    device: &str,
    serial: Option<&str>,
) -> Result<CameraEntry> {
    let selector = parse_with_serial(device, serial);
    candidates(&selector, cameras)?
        .into_iter()
        .next()
        .context("No camera matched selector")
}

/// Linux sysfs USB serial & physical USB socket parser.
pub fn usb_identity(video: &std::path::Path) -> Option<UsbIdentity> {
    let path = video.canonicalize().ok()?;
    let read = |file: &std::path::Path| std::fs::read_to_string(file).ok();
    let index: u32 = read(&path.join("index"))?.trim().parse().ok()?;
    let device = path.ancestors().find(|p| p.join("idVendor").is_file())?;
    let (serial, hardware_id) = (|| -> Option<(String, String)> {
        let vendor = read(&device.join("idVendor"))?;
        let product = read(&device.join("idProduct"))?;
        let serial = read(&device.join("serial"))?;
        let (vendor, product, serial) = (vendor.trim(), product.trim(), serial.trim());
        let valid_hex = |s: &str| s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if !valid_hex(vendor) || !valid_hex(product) || !validate_serial(serial) {
            return None;
        }
        let vid = u16::from_str_radix(vendor, 16).ok()?;
        let pid = u16::from_str_radix(product, 16).ok()?;
        let hw = format_usb_hardware_id(vid, pid, serial, index)?;
        Some((serial.to_owned(), hw))
    })()
    .map_or((None, None), |(s, h)| (Some(s), Some(h)));
    let port_id = (|| {
        let (_, ports) = device.file_name()?.to_str()?.split_once('-')?;
        let root = device.ancestors().find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("usb"))
                .is_some_and(|bus| bus.parse::<u32>().is_ok())
        })?;
        let controller = root.parent()?.file_name()?.to_str()?;
        let port = format!("usb-port:{controller}:{ports}:video:{index}");
        validate_identity(&port).then_some(port)
    })();
    Some(UsbIdentity {
        serial,
        hardware_id,
        port_id,
    })
}

/// Parsed fields from a Windows Media Foundation `VIDCAP_SYMBOLIC_LINK`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsMfParsed {
    pub vid: u16,
    pub pid: u16,
    pub mi: Option<u32>,
    /// Reconstructed PnP Device Instance ID (`USB\VID_XXXX&PID_YYYY&MI_00\<tail>`).
    pub device_instance_id: String,
    pub instance_tail: String,
}

/// Parse a Windows Media Foundation USB symbolic link such as:
/// `\\?\usb#vid_0c45&pid_6366&mi_00#7&2a3b4c5d&0&0000#{e5323777-...}\global`
pub fn parse_windows_mf_symlink(symlink: &str) -> Option<WindowsMfParsed> {
    let trimmed = symlink.trim();
    let without_prefix = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix(r"\??\"))
        .unwrap_or(trimmed);
    let mut segments = without_prefix.split('#');
    let bus = segments.next()?;
    if !bus.eq_ignore_ascii_case("usb") {
        return None;
    }
    let hw_tokens = segments.next()?;
    let instance_tail = segments.next()?;
    if hw_tokens.is_empty() || instance_tail.is_empty() {
        return None;
    }
    let mut vid = None;
    let mut pid = None;
    let mut mi = None;
    for token in hw_tokens.split('&') {
        if let Some(hex) = strip_ascii_prefix(token, "vid_") {
            if hex.len() == 4 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                vid = u16::from_str_radix(hex, 16).ok();
            }
        } else if let Some(hex) = strip_ascii_prefix(token, "pid_") {
            if hex.len() == 4 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                pid = u16::from_str_radix(hex, 16).ok();
            }
        } else if let Some(hex) = strip_ascii_prefix(token, "mi_")
            && hex.len() == 2
            && hex.bytes().all(|b| b.is_ascii_hexdigit())
        {
            mi = u32::from_str_radix(hex, 16).ok();
        }
    }
    let (vid, pid) = vid.zip(pid)?;
    let device_instance_id = format!("USB\\{}\\{instance_tail}", hw_tokens.to_ascii_uppercase());
    Some(WindowsMfParsed {
        vid,
        pid,
        mi,
        device_instance_id,
        instance_tail: instance_tail.to_owned(),
    })
}

/// True when a Windows PnP USB instance tail is a hardware `iSerialNumber` rather than
/// a system-generated hub/port hash (`<tier>&<hash>&<reset>&<port>`, 2nd char `'&'`).
pub fn windows_is_real_usb_serial(tail: &str) -> bool {
    let tail = tail.trim();
    validate_serial(tail) && !tail.contains('&') && !tail.contains('\\')
}

/// Normalize a `DEVPKEY_Device_LocationPaths` entry (`PCIROOT(0)#PCI(1400)#USBROOT(0)#USB(4)#USBMI(0)`)
/// into a stable, `#`-free `usb-port:windows:<path>:video:<index>`.
pub fn format_windows_location_port_id(location_path: &str, interface: u32) -> Option<String> {
    let mut parts: Vec<String> = location_path
        .trim()
        .split('#')
        .filter(|segment| !segment.is_empty())
        .map(|segment| segment.to_ascii_lowercase())
        .collect();
    if parts.last().is_some_and(|last| last.starts_with("usbmi(")) {
        parts.pop();
    }
    if parts.is_empty() {
        return None;
    }
    let port = format!("usb-port:windows:{}:video:{interface}", parts.join("/"));
    validate_identity(&port).then_some(port)
}

/// Resolve Windows camera serial, portable `usb:` hardware ID, and `usb-port:` socket ID
/// from a Media Foundation symbolic link plus optional `CfgMgr32` parent DevInst and location path.
pub fn resolve_windows_usb_identity(
    symlink: &str,
    parent_device_id: Option<&str>,
    location_path: Option<&str>,
) -> UsbIdentity {
    let Some(parsed) = parse_windows_mf_symlink(symlink) else {
        return UsbIdentity {
            serial: None,
            hardware_id: (!symlink.trim().is_empty())
                .then(|| format!("mediafoundation:{}", symlink.trim())),
            port_id: None,
        };
    };
    let interface = parsed.mi.unwrap_or(0);
    let parent_serial = parent_device_id.and_then(|parent| {
        let mut parts = parent.trim().split('\\');
        let bus = parts.next()?;
        let hw = parts.next()?;
        let tail = parts.next()?;
        if !bus.eq_ignore_ascii_case("usb") || parts.next().is_some() {
            return None;
        }
        let mut p_vid = None;
        let mut p_pid = None;
        for token in hw.split('&') {
            if let Some(v) = strip_ascii_prefix(token, "vid_") {
                p_vid = u16::from_str_radix(v, 16).ok();
            } else if let Some(p) = strip_ascii_prefix(token, "pid_") {
                p_pid = u16::from_str_radix(p, 16).ok();
            } else if strip_ascii_prefix(token, "mi_").is_some() {
                return None;
            }
        }
        if p_vid != Some(parsed.vid) || p_pid != Some(parsed.pid) {
            return None;
        }
        windows_is_real_usb_serial(tail).then(|| tail.to_owned())
    });
    let serial = parent_serial.or_else(|| {
        (parsed.mi.is_none() && windows_is_real_usb_serial(&parsed.instance_tail))
            .then(|| parsed.instance_tail.clone())
    });
    let hardware_id = serial
        .as_deref()
        .and_then(|s| format_usb_hardware_id(parsed.vid, parsed.pid, s, interface));
    let port_id = location_path
        .and_then(|loc| format_windows_location_port_id(loc, interface))
        .or_else(|| {
            (!windows_is_real_usb_serial(&parsed.instance_tail)).then(|| {
                format!(
                    "usb-port:windows:{:04x}:{:04x}:{}:video:{interface}",
                    parsed.vid,
                    parsed.pid,
                    parsed.instance_tail.to_ascii_lowercase()
                )
            })
        })
        .filter(|p| validate_identity(p));
    UsbIdentity {
        serial,
        hardware_id,
        port_id,
    }
}

/// USB device entry discovered from macOS `IOKit` (`IOUSBHostDevice`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IokitUsbDevice {
    pub location_id: Option<u32>,
    pub vid: u16,
    pub pid: u16,
    pub serial: Option<String>,
    pub name: Option<String>,
}

/// Parse classic macOS AVFoundation UVC `uniqueID` (`0x<locationID_8hex><vid_4hex><pid_4hex>`).
pub fn parse_macos_avf_hex_uid(unique_id: &str) -> Option<(u32, u16, u16)> {
    let hex = strip_ascii_prefix(unique_id.trim(), "0x")?;
    if hex.len() != 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let raw = u64::from_str_radix(hex, 16).ok()?;
    let location_id = (raw >> 32) as u32;
    let vid = ((raw >> 16) & 0xffff) as u16;
    let pid = (raw & 0xffff) as u16;
    Some((location_id, vid, pid))
}

/// Extract decimal `(vid, pid)` from macOS UVC `modelID` / description strings
/// such as `"UVC Camera VendorID_3141 ProductID_25446"`.
pub fn parse_macos_uvc_vendor_product(text: &str) -> Option<(u16, u16)> {
    let parse_after = |needle: &str| -> Option<u16> {
        let rest = text.split_once(needle)?.1;
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        (!digits.is_empty()).then(|| digits.parse().ok())?
    };
    Some((parse_after("VendorID_")?, parse_after("ProductID_")?))
}

/// Resolve macOS camera identity across both classic hex `uniqueID`s and modern
/// Sonoma/Sequoia `UVCAssistant` UUID `uniqueID`s, enriching from `IOKit` when unambiguous.
pub fn resolve_macos_camera_identity(
    unique_id: &str,
    name: &str,
    description: &str,
    usb_devices: &[IokitUsbDevice],
) -> UsbIdentity {
    let uid = unique_id.trim();
    let avf_fallback = (!uid.is_empty()).then(|| format!("avfoundation:{uid}"));
    if let Some((location_id, vid, pid)) = parse_macos_avf_hex_uid(uid) {
        let port_id =
            (location_id != 0).then(|| format!("usb-port:macos:{location_id:08x}:video:0"));
        let matched = usb_devices.iter().find(|d| {
            d.location_id == Some(location_id)
                && ((vid == 0 && pid == 0) || (d.vid == vid && d.pid == pid))
        });
        if let Some(serial) = matched
            .and_then(|d| d.serial.as_deref())
            .map(str::trim)
            .filter(|s| validate_serial(s))
        {
            let eff_vid = matched.map_or(vid, |d| d.vid);
            let eff_pid = matched.map_or(pid, |d| d.pid);
            return UsbIdentity {
                serial: Some(serial.to_owned()),
                hardware_id: format_usb_hardware_id(eff_vid, eff_pid, serial, 0).or(avf_fallback),
                port_id,
            };
        }
        return UsbIdentity {
            serial: None,
            hardware_id: avf_fallback,
            port_id,
        };
    }

    if let Some((vid, pid)) =
        parse_macos_uvc_vendor_product(description).or_else(|| parse_macos_uvc_vendor_product(name))
    {
        let matches: Vec<&IokitUsbDevice> = usb_devices
            .iter()
            .filter(|d| d.vid == vid && d.pid == pid)
            .collect();
        let chosen = if matches.len() == 1 {
            Some(matches[0])
        } else {
            let uid_matches: Vec<&IokitUsbDevice> = matches
                .iter()
                .copied()
                .filter(|d| {
                    d.serial
                        .as_deref()
                        .is_some_and(|s| s.len() >= 3 && uid.contains(s))
                })
                .collect();
            (uid_matches.len() == 1).then(|| uid_matches[0])
        };
        if let Some(device) = chosen {
            let port_id = device
                .location_id
                .filter(|&loc| loc != 0)
                .map(|loc| format!("usb-port:macos:{loc:08x}:video:0"));
            if let Some(serial) = device
                .serial
                .as_deref()
                .map(str::trim)
                .filter(|s| validate_serial(s))
            {
                return UsbIdentity {
                    serial: Some(serial.to_owned()),
                    hardware_id: format_usb_hardware_id(vid, pid, serial, 0).or(avf_fallback),
                    port_id,
                };
            }
            return UsbIdentity {
                serial: None,
                hardware_id: avf_fallback,
                port_id,
            };
        }
    }

    UsbIdentity {
        serial: None,
        hardware_id: avf_fallback,
        port_id: None,
    }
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
                    let identity = linux_identity(number).unwrap_or_default();
                    cameras.push(CameraEntry {
                        position: cameras.len(),
                        name: caps.card,
                        id: path.to_string_lossy().into_owned(),
                        serial: identity.serial,
                        hardware_id: identity.hardware_id,
                        port_id: identity.port_id,
                        hardware_id_ambiguous: false,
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
        mark_ambiguous_identities(&mut cameras);
        Ok(cameras)
    }
    #[cfg(not(target_os = "linux"))]
    pub fn list() -> Result<Vec<CameraEntry>> {
        #[cfg(target_os = "macos")]
        let usb_devices = super::macos::query_usb_devices();
        let mut cameras: Vec<CameraEntry> = nokhwa::query(nokhwa::utils::ApiBackend::Auto)
            .context("Enumerate cameras")?
            .iter()
            .enumerate()
            .map(|(position, c)| {
                use nokhwa::utils::CameraIndex;
                let id = c.misc();
                let name = c.human_name();
                #[cfg(target_os = "macos")]
                let identity =
                    resolve_macos_camera_identity(&id, &name, c.description(), &usb_devices);
                #[cfg(not(target_os = "macos"))]
                let identity = super::windows::query_pnp_identity(&id);
                CameraEntry {
                    position,
                    name,
                    serial: identity.serial,
                    hardware_id: identity.hardware_id,
                    port_id: identity.port_id,
                    hardware_id_ambiguous: false,
                    id,
                    backend_index: match c.index() {
                        CameraIndex::Index(i) => *i,
                        CameraIndex::String(_) => position as u32,
                    },
                }
            })
            .collect();
        mark_ambiguous_identities(&mut cameras);
        Ok(cameras)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn linux_identity(number: u32) -> Option<UsbIdentity> {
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

    pub fn open_with_serial(
        device: &str,
        serial: Option<&str>,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(Box<dyn FrameSource>, String)> {
        let device = device.to_owned();
        let serial = serial.map(str::to_owned);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let (ready, opened) = mpsc::sync_channel(0);
        let (events, receiver) = mpsc::sync_channel(0);
        let (worker_alive, exit) = mpsc::sync_channel::<()>(0);
        let worker = thread::Builder::new().name("native-camera".into()).spawn(move || {
            let _worker_alive = worker_alive;
            let selector = parse_with_serial(&device, serial.as_deref());
            let (camera, entry, frame) = match open_initial(&selector, &device, width, height, fps) {
                Ok(opened) => opened,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            let format = camera.format;
            let stable_id = entry
                .hardware_id
                .as_ref()
                .filter(|_| !entry.hardware_id_ambiguous)
                .or(entry.port_id.as_ref());
            let identity = match selector {
                bound @ (Selector::Identity(_) | Selector::Serial(_)) => Some(bound),
                Selector::Path(path) => Some(
                    stable_id
                        .map(|id| Selector::Identity(id.clone()))
                        .unwrap_or(Selector::Path(path)),
                ),
                _ => stable_id.map(|id| Selector::Identity(id.clone())),
            };
            let shown_id = entry
                .hardware_id
                .as_ref()
                .filter(|_| !entry.hardware_id_ambiguous)
                .or(entry.port_id.as_ref())
                .unwrap_or(&entry.id);
            let label = format!(
                "{} ({}) · {}×{} {:?} @ {} fps",
                entry.name, shown_id,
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
        selector: &Selector,
        raw_device: &str,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(NativeCamera, CameraEntry, GrayFrame)> {
        if let Selector::Path(path) = selector {
            ensure!(
                std::path::Path::new(path).exists(),
                "Camera device {path} does not exist (unplugged?)"
            );
        }
        let cameras = list()?;
        let selected = candidates(selector, &cameras)
            .map_err(|e| anyhow::anyhow!("{e}. {}", describe(&cameras)))?;
        #[cfg(not(target_os = "linux"))]
        initialize()?;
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
            "Cannot open camera {raw_device:?} (it may be in use by another program or Rekkefly window). {}",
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
    open_with_serial(device, None, width, height, fps)
}

/// Open a camera with an optional explicit hardware serial binding.
pub fn open_with_serial(
    device: &str,
    serial: Option<&str>,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<(Box<dyn FrameSource>, String)> {
    #[cfg(feature = "camera")]
    {
        native::open_with_serial(device, serial, width, height, fps)
    }
    #[cfg(not(feature = "camera"))]
    {
        let _ = (device, serial, width, height, fps);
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
            serial: None,
            hardware_id: None,
            port_id: None,
            hardware_id_ambiguous: false,
            backend_index: *n,
        })
        .collect()
    }

    #[test]
    fn selectors_parse_auto_numbers_serials_paths_and_names() {
        assert_eq!(parse("auto"), Selector::Auto);
        assert_eq!(parse(" AUTO "), Selector::Auto);
        assert_eq!(parse(""), Selector::Auto);
        assert_eq!(parse("1"), Selector::Index(1));
        assert_eq!(
            parse("serial:00481923"),
            Selector::Serial("00481923".into())
        );
        assert_eq!(
            parse_with_serial("0", Some("00481923")),
            Selector::Serial("00481923".into())
        );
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
        cameras[1].serial = Some("M01".into());
        cameras[1].hardware_id = Some(id.into());
        mark_ambiguous_identities(&mut cameras);
        assert!(!cameras[1].hardware_id_ambiguous);
        assert_eq!(cameras[1].preferred_selector(), id);
        assert_eq!(candidates(&selector, &cameras).unwrap()[0].backend_index, 2);
        // Bare non-numeric serial also resolves via Selector::Name -> serial check!
        assert_eq!(
            candidates(&parse("M01"), &cameras).unwrap()[0].backend_index,
            2
        );
        cameras[1].backend_index = 12;
        cameras.swap(0, 1);
        assert_eq!(
            candidates(&selector, &cameras).unwrap()[0].backend_index,
            12
        );
        cameras[1].serial = Some("M01".into());
        cameras[1].hardware_id = Some(id.into());
        let port = "usb-port:0000:00:14.0:4.1:video:0";
        cameras[0].port_id = Some(port.into());
        mark_ambiguous_identities(&mut cameras);
        assert!(cameras[0].hardware_id_ambiguous);
        assert!(cameras[1].hardware_id_ambiguous);
        // Ambiguous duplicate serial falls back to unique USB port in preferred_selector!
        assert_eq!(cameras[0].preferred_selector(), port);
        assert!(
            candidates(&selector, &cameras)
                .unwrap_err()
                .to_string()
                .contains("duplicated")
        );
        assert!(
            candidates(&parse("M01"), &cameras)
                .unwrap_err()
                .to_string()
                .contains("duplicated")
        );
        assert_eq!(
            candidates(&parse(port), &cameras).unwrap()[0].backend_index,
            12
        );
        cameras[1].hardware_id = None;
        cameras[1].serial = None;
        cameras.remove(0);
        assert!(
            candidates(&selector, &cameras)
                .unwrap_err()
                .to_string()
                .contains("missing")
        );
    }

    #[test]
    fn identical_camera_model_names_fail_closed_instead_of_swapping_arenas() {
        let cameras = vec![
            CameraEntry {
                position: 0,
                name: "Arducam OV9281 USB Camera".into(),
                id: "/dev/video0".into(),
                serial: Some("UC762".into()),
                hardware_id: Some("usb:0c45:6366:UC762:video:0".into()),
                port_id: Some("usb-port:0000:00:14.0:4.1:video:0".into()),
                hardware_id_ambiguous: true,
                backend_index: 0,
            },
            CameraEntry {
                position: 1,
                name: "Arducam OV9281 USB Camera".into(),
                id: "/dev/video2".into(),
                serial: Some("UC762".into()),
                hardware_id: Some("usb:0c45:6366:UC762:video:0".into()),
                port_id: Some("usb-port:0000:00:14.0:4.2:video:0".into()),
                hardware_id_ambiguous: true,
                backend_index: 2,
            },
        ];
        assert!(
            candidates(&parse("OV9281"), &cameras)
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        assert!(
            candidates(&parse("UC762"), &cameras)
                .unwrap_err()
                .to_string()
                .contains("duplicated")
        );
        assert_eq!(
            candidates(&parse("usb-port:0000:00:14.0:4.2:video:0"), &cameras).unwrap()[0]
                .backend_index,
            2
        );
    }

    #[test]
    fn numeric_serials_resolve_via_serial_selector_without_index_collision() {
        let mut cameras = cams();
        cameras[1].serial = Some("00481923".into());
        cameras[1].hardware_id = Some("usb:199e:8812:00481923:video:0".into());
        assert_eq!(
            candidates(&parse("serial:00481923"), &cameras).unwrap()[0].backend_index,
            2
        );
        assert_eq!(
            candidates(&parse_with_serial("0", Some("00481923")), &cameras).unwrap()[0]
                .backend_index,
            2
        );
        // Plain "00481923" without `serial:` or `source.serial` remains an index and fails loudly.
        assert!(candidates(&parse("00481923"), &cameras).is_err());
    }

    #[test]
    fn stress_sixteen_rig_reenumeration_missing_and_duplicate_serials() {
        for generation in 0..256u32 {
            let mut cameras: Vec<CameraEntry> = (0..16u32)
                .map(|rig| {
                    let backend_index = ((rig * 7 + generation) % 16) * 2 + (generation % 3) * 40;
                    CameraEntry {
                        position: rig as usize,
                        name: "Arducam OV9281 USB Camera".into(),
                        id: format!("/dev/video{backend_index}"),
                        serial: Some(format!("M{:02}", rig + 1)),
                        hardware_id: Some(format!("usb:0c45:6366:M{:02}:video:0", rig + 1)),
                        port_id: Some(format!(
                            "usb-port:controller:{}.{}:video:0",
                            generation % 5,
                            rig
                        )),
                        hardware_id_ambiguous: false,
                        backend_index,
                    }
                })
                .collect();
            cameras.rotate_left(generation as usize % 16);
            if generation.is_multiple_of(2) {
                cameras.reverse();
            }
            for (pos, cam) in cameras.iter_mut().enumerate() {
                cam.position = pos;
            }
            mark_ambiguous_identities(&mut cameras);
            for rig in 0..16u32 {
                let expected = ((rig * 7 + generation) % 16) * 2 + (generation % 3) * 40;
                let serial = format!("M{:02}", rig + 1);
                let hw = format!("usb:0c45:6366:{serial}:video:0");
                assert_eq!(
                    candidates(&parse(&hw), &cameras).unwrap()[0].backend_index,
                    expected
                );
                assert_eq!(
                    candidates(&Selector::Serial(serial), &cameras).unwrap()[0].backend_index,
                    expected
                );
            }
            let removed = cameras.remove(generation as usize % 16);
            cameras[0].backend_index = removed.backend_index;
            assert!(
                candidates(
                    &Selector::Identity(removed.hardware_id.clone().unwrap()),
                    &cameras
                )
                .is_err()
            );
            assert!(
                candidates(&Selector::Serial(removed.serial.clone().unwrap()), &cameras).is_err()
            );
        }
    }

    #[test]
    fn windows_composite_mf_symlink_extracts_parent_usb_serial_and_location_port() {
        let symlink = r"\\?\usb#vid_0c45&pid_6366&mi_00#7&2a3b4c5d&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\global";
        let parsed = parse_windows_mf_symlink(symlink).unwrap();
        assert_eq!(
            (parsed.vid, parsed.pid, parsed.mi),
            (0x0c45, 0x6366, Some(0))
        );
        assert_eq!(
            parsed.device_instance_id,
            r"USB\VID_0C45&PID_6366&MI_00\7&2a3b4c5d&0&0000"
        );

        // Provisioned parent USB node carries the real burned serial (`M01`).
        let resolved = resolve_windows_usb_identity(
            symlink,
            Some(r"USB\VID_0C45&PID_6366\M01"),
            Some("PCIROOT(0)#PCI(1400)#USBROOT(0)#USB(4)#USB(1)#USBMI(0)"),
        );
        assert_eq!(resolved.serial.as_deref(), Some("M01"));
        assert_eq!(
            resolved.hardware_id.as_deref(),
            Some("usb:0c45:6366:M01:video:0")
        );
        assert_eq!(
            resolved.port_id.as_deref(),
            Some("usb-port:windows:pciroot(0)/pci(1400)/usbroot(0)/usb(4)/usb(1):video:0")
        );

        // Legacy `mediafoundation:<symlink>` still resolves to the upgraded entry!
        let entry = CameraEntry {
            position: 0,
            name: "Arducam OV9281".into(),
            id: symlink.into(),
            serial: resolved.serial.clone(),
            hardware_id: resolved.hardware_id.clone(),
            port_id: resolved.port_id.clone(),
            hardware_id_ambiguous: false,
            backend_index: 0,
        };
        assert_eq!(
            candidates(
                &parse(&format!("mediafoundation:{}", symlink.to_ascii_uppercase())),
                std::slice::from_ref(&entry)
            )
            .unwrap()[0]
                .position,
            0
        );
        assert_eq!(
            candidates(
                &parse("usb:0c45:6366:m01:video:0"),
                std::slice::from_ref(&entry)
            )
            .unwrap()[0]
                .position,
            0
        );

        // Unprovisioned camera with Windows-synthesized parent hash (`6&1a2b3c4d&0&3`, 2nd char '&'):
        let no_serial = resolve_windows_usb_identity(
            symlink,
            Some(r"USB\VID_0C45&PID_6366\6&1a2b3c4d&0&3"),
            Some("PCIROOT(0)#PCI(1400)#USBROOT(0)#USB(4)#USB(2)#USBMI(0)"),
        );
        assert_eq!(no_serial.serial, None);
        assert_eq!(no_serial.hardware_id, None);
        assert_eq!(
            no_serial.port_id.as_deref(),
            Some("usb-port:windows:pciroot(0)/pci(1400)/usbroot(0)/usb(4)/usb(2):video:0")
        );
    }

    #[test]
    fn macos_hex_and_uuid_identities_bridge_with_iokit_and_keep_avfoundation_alias() {
        let usb = vec![
            IokitUsbDevice {
                location_id: Some(0x1420_0000),
                vid: 0x0c45,
                pid: 0x6366,
                serial: Some("M01".into()),
                name: Some("Arducam OV9281".into()),
            },
            IokitUsbDevice {
                location_id: Some(0x1430_0000),
                vid: 0x046d,
                pid: 0x082d,
                serial: Some("C920SN99".into()),
                name: Some("HD Pro Webcam C920".into()),
            },
        ];
        // Classic 16-hex uniqueID (`0x<locationID><vid><pid>`):
        let classic = resolve_macos_camera_identity(
            "0x142000000c456366",
            "Arducam OV9281",
            "Sonix: UVC Camera",
            &usb,
        );
        assert_eq!(classic.serial.as_deref(), Some("M01"));
        assert_eq!(
            classic.hardware_id.as_deref(),
            Some("usb:0c45:6366:M01:video:0")
        );
        assert_eq!(
            classic.port_id.as_deref(),
            Some("usb-port:macos:14200000:video:0")
        );

        // Modern Sonoma/Sequoia UUID uniqueID + VendorID/ProductID description:
        let modern = resolve_macos_camera_identity(
            "3F45E80A-0176-46F7-B185-BB9E2C0E82E3",
            "HD Pro Webcam C920",
            "Logitech: UVC Camera VendorID_1133 ProductID_2093 - External",
            &usb,
        );
        assert_eq!(modern.serial.as_deref(), Some("C920SN99"));
        assert_eq!(
            modern.hardware_id.as_deref(),
            Some("usb:046d:082d:C920SN99:video:0")
        );
        assert_eq!(
            modern.port_id.as_deref(),
            Some("usb-port:macos:14300000:video:0")
        );

        // Built-in FaceTime camera keeps `avfoundation:<UUID>`, and `avfoundation:` alias matches both!
        let builtin = resolve_macos_camera_identity(
            "FACE0000-1111-2222-3333-444455556666",
            "FaceTime HD Camera",
            "Apple Inc.: FaceTime HD Camera",
            &usb,
        );
        assert_eq!(builtin.serial, None);
        assert_eq!(
            builtin.hardware_id.as_deref(),
            Some("avfoundation:FACE0000-1111-2222-3333-444455556666")
        );

        let entry = CameraEntry {
            position: 0,
            name: "Arducam OV9281".into(),
            id: "0x142000000c456366".into(),
            serial: classic.serial,
            hardware_id: classic.hardware_id,
            port_id: classic.port_id,
            hardware_id_ambiguous: false,
            backend_index: 0,
        };
        assert_eq!(
            candidates(&parse("avfoundation:0x142000000c456366"), &[entry]).unwrap()[0].position,
            0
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
        assert_eq!(original.serial.as_deref(), Some("M01"));
        assert_eq!(
            original.hardware_id.as_deref(),
            Some("usb:0c45:6366:M01:video:0")
        );
        assert_eq!(
            original.port_id.as_deref(),
            Some("usb-port:controller-test:4.1:video:0")
        );
        let moved = bus.join("1-4.2");
        std::fs::rename(device, &moved).unwrap();
        let new_video = moved.join("video4linux/video12");
        std::fs::rename(moved.join("video4linux/video2"), &new_video).unwrap();
        let reconnected = usb_identity(&new_video).unwrap();
        assert_eq!(original.serial, reconnected.serial);
        assert_eq!(original.hardware_id, reconnected.hardware_id);
        assert_ne!(original.port_id, reconnected.port_id);
        std::fs::remove_file(moved.join("serial")).unwrap();
        assert_eq!(
            usb_identity(&new_video).unwrap(),
            UsbIdentity {
                serial: None,
                hardware_id: None,
                port_id: reconnected.port_id,
            }
        );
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
