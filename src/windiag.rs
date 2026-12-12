//! Windows-only hardware report for `unbutton diagnose`.
//!
//! The Windows monitor API (dxva2) names every monitor "Generic PnP Monitor"
//! and says nothing about the maker or the connection. This module asks the
//! display configuration API for the real identity, and checks which graphics
//! vendor libraries are installed, because sending LG's input command needs
//! raw I2C access that only those libraries provide.

use std::fmt::Write as _;

use windows_sys::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
    QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows_sys::Win32::Foundation::FreeLibrary;
use windows_sys::Win32::Graphics::Gdi::{DISPLAY_DEVICEW, EnumDisplayDevicesW};
use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;

fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// "PCI\VEN_8086&DEV_46A6&..." -> "Intel (8086)".
fn gpu_vendor(device_id: &str) -> String {
    let id = device_id.to_ascii_uppercase();
    let ven = id.split("VEN_").nth(1).map(|s| s.chars().take(4).collect::<String>());
    match ven.as_deref() {
        Some("8086") => "Intel (8086)".into(),
        Some("10DE") => "NVIDIA (10DE)".into(),
        Some("1002") | Some("1022") => "AMD (1002)".into(),
        Some("1414") => "Microsoft (1414)".into(),
        Some(other) => format!("vendor {other}"),
        None => "unknown vendor".into(),
    }
}

fn output_technology(value: i32) -> String {
    let v = value as u32;
    let name = match v {
        0xFFFF_FFFF => "other",
        0 => "VGA",
        1 => "S-Video",
        4 => "DVI",
        5 => "HDMI",
        6 => "LVDS (internal panel)",
        10 => "DisplayPort (external)",
        11 => "DisplayPort (embedded, internal panel)",
        12 | 13 => "UDI",
        15 => "Miracast",
        16 => "indirect wired (USB / DisplayLink style)",
        17 => "indirect virtual",
        18 => "DisplayPort over USB tunnel",
        0x8000_0000 => "INTERNAL (laptop panel)",
        _ => "other",
    };
    format!("{name} [{value}]")
}

/// EDID manufacturer id as three letters. The API's byte order is not
/// documented well, so both orders are tried and both shown when they differ.
fn manufacturer(raw: u16) -> String {
    let decode = |v: u16| -> Option<String> {
        let letters = [(v >> 10) & 31, (v >> 5) & 31, v & 31];
        letters
            .iter()
            .map(|&c| (1..=26).contains(&c).then(|| (b'A' + c as u8 - 1) as char))
            .collect()
    };
    match (decode(raw), decode(raw.swap_bytes())) {
        (Some(a), Some(b)) if a != b => format!("{a} or {b}"),
        (Some(a), _) => a,
        (None, Some(b)) => b,
        (None, None) => "?".into(),
    }
}

fn library_present(name: &str) -> bool {
    let wide = to_wide(name);
    // SAFETY: `wide` is a valid NUL-terminated string for the whole call.
    unsafe {
        let handle = LoadLibraryW(wide.as_ptr());
        if handle.is_null() {
            false
        } else {
            FreeLibrary(handle);
            true
        }
    }
}

fn adapters(out: &mut String) {
    let _ = writeln!(out, "Graphics adapters:");
    let mut i = 0;
    loop {
        let mut dev: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
        dev.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
        // SAFETY: `dev` is initialised with the correct `cb`.
        if unsafe { EnumDisplayDevicesW(std::ptr::null(), i, &mut dev, 0) } == 0 {
            break;
        }
        let id = from_wide(&dev.DeviceID);
        let _ = writeln!(
            out,
            "  {}: {}  -> {}  ({}){}",
            from_wide(&dev.DeviceName),
            from_wide(&dev.DeviceString),
            gpu_vendor(&id),
            id.split('&').take(2).collect::<Vec<_>>().join("&"),
            if dev.StateFlags & 1 != 0 { "  [attached]" } else { "" }
        );
        i += 1;
    }
    if i == 0 {
        let _ = writeln!(out, "  (none found)");
    }
}

/// What Windows knows about one active display.
#[derive(Debug, Clone)]
pub struct DisplayIdentity {
    /// "\\.\DISPLAY2".
    pub gdi_name: String,
    /// Human-readable connection, e.g. "HDMI [5]".
    pub connection: String,
    /// True for the laptop's own panel.
    pub internal: bool,
    /// Name from the monitor's EDID, empty if it has none.
    pub name: String,
    /// EDID maker id, e.g. "GSM" for LG. "X or Y" if the byte order is ambiguous.
    pub maker: String,
    pub maker_raw: u16,
    pub product: u16,
    pub device_path: String,
    pub adapter_luid: String,
}

/// All active displays with their real identity, or an error text.
pub fn displays() -> Result<Vec<DisplayIdentity>, String> {
    let (mut paths_len, mut modes_len) = (0u32, 0u32);
    // SAFETY: out-pointers are valid for the call.
    let rc = unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths_len, &mut modes_len) };
    if rc != 0 {
        return Err(format!("GetDisplayConfigBufferSizes failed: error {rc}"));
    }
    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = vec![unsafe { std::mem::zeroed() }; paths_len as usize];
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = vec![unsafe { std::mem::zeroed() }; modes_len as usize];
    // SAFETY: buffers are sized as the previous call requested.
    let rc = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut paths_len,
            paths.as_mut_ptr(),
            &mut modes_len,
            modes.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(format!("QueryDisplayConfig failed: error {rc}"));
    }

    let mut result = Vec::new();
    for path in paths.iter().take(paths_len as usize) {
        let mut source: DISPLAYCONFIG_SOURCE_DEVICE_NAME = unsafe { std::mem::zeroed() };
        source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        source.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        source.header.adapterId = path.sourceInfo.adapterId;
        source.header.id = path.sourceInfo.id;
        // SAFETY: header is filled in; the struct is large enough for the request.
        let source_ok = unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } == 0;

        let mut target: DISPLAYCONFIG_TARGET_DEVICE_NAME = unsafe { std::mem::zeroed() };
        target.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
        target.header.size = std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
        target.header.adapterId = path.targetInfo.adapterId;
        target.header.id = path.targetInfo.id;
        // SAFETY: as above.
        let target_ok = unsafe { DisplayConfigGetDeviceInfo(&mut target.header) } == 0;

        let luid = path.targetInfo.adapterId;
        result.push(DisplayIdentity {
            gdi_name: if source_ok { from_wide(&source.viewGdiDeviceName) } else { "?".into() },
            connection: output_technology(path.targetInfo.outputTechnology),
            internal: path.targetInfo.outputTechnology as u32 == 0x8000_0000
                || path.targetInfo.outputTechnology == 6
                || path.targetInfo.outputTechnology == 11,
            name: if target_ok { from_wide(&target.monitorFriendlyDeviceName) } else { String::new() },
            maker: if target_ok { manufacturer(target.edidManufactureId) } else { "?".into() },
            maker_raw: if target_ok { target.edidManufactureId } else { 0 },
            product: if target_ok { target.edidProductCodeId } else { 0 },
            device_path: if target_ok { from_wide(&target.monitorDevicePath) } else { String::new() },
            adapter_luid: format!("{:08x}:{:08x}", luid.HighPart as u32, luid.LowPart),
        });
    }
    Ok(result)
}

/// Is an external LG monitor (EDID maker GSM) connected?
pub fn lg_monitor_present() -> bool {
    displays()
        .map(|list| list.iter().any(|d| !d.internal && d.maker.contains("GSM")))
        .unwrap_or(false)
}

fn display_section(out: &mut String) {
    let _ = writeln!(out, "\nDisplays (from the Windows display configuration):");
    match displays() {
        Err(e) => {
            let _ = writeln!(out, "  {e}");
        }
        Ok(list) => {
            for (n, d) in list.iter().enumerate() {
                let _ = writeln!(out, "  #{}:", n + 1);
                let _ = writeln!(out, "    Windows name:  {}", d.gdi_name);
                let _ = writeln!(out, "    Connection:    {}", d.connection);
                let _ = writeln!(
                    out,
                    "    Monitor:       {}",
                    if d.name.is_empty() { "(no name in EDID)" } else { &d.name }
                );
                let _ = writeln!(
                    out,
                    "    EDID maker:    {} (raw 0x{:04x})  product 0x{:04x}",
                    d.maker, d.maker_raw, d.product
                );
                let _ = writeln!(out, "    Device path:   {}", d.device_path);
                let _ = writeln!(out, "    Adapter LUID:  {}", d.adapter_luid);
            }
        }
    }
}

fn vendor_libraries(out: &mut String) {
    let _ = writeln!(out, "\nGraphics driver interfaces that allow raw monitor (I2C) access:");
    for (label, dll) in [
        ("Intel IGCL ", "ControlLib.dll"),
        ("NVIDIA NVAPI", "nvapi64.dll"),
        ("AMD ADL    ", "atiadlxx.dll"),
    ] {
        let _ = writeln!(
            out,
            "  {label}  {dll:<16} {}",
            if library_present(dll) { "installed" } else { "not found" }
        );
    }
}

/// The full Windows report as text.
pub fn report() -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Windows hardware report\n");
    adapters(&mut out);
    display_section(&mut out);
    vendor_libraries(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_lg_maker_id_in_either_byte_order() {
        // "GSM" is how LG Electronics appears in an EDID.
        assert_eq!(manufacturer(0x1E6D), "GSM");
        assert_eq!(manufacturer(0x6D1E), "GSM");
    }

    #[test]
    fn names_gpu_vendors() {
        assert!(gpu_vendor(r"PCI\VEN_8086&DEV_46A6&SUBSYS_0A1A1028").starts_with("Intel"));
        assert!(gpu_vendor(r"PCI\VEN_10DE&DEV_2520").starts_with("NVIDIA"));
        assert!(gpu_vendor(r"PCI\VEN_1002&DEV_73DF").starts_with("AMD"));
    }

    #[test]
    fn names_the_laptop_panel_connection() {
        assert!(output_technology(i32::MIN).contains("INTERNAL"));
        assert!(output_technology(5).contains("HDMI"));
    }
}
