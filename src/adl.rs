//! Raw DDC/CI access through AMD's display driver (ADL), Windows only.
//!
//! The Windows monitor API always sends DDC/CI packets with host address 0x51,
//! but LG monitors only accept their input-switch command (VCP 0xF4) from
//! host address 0x50. AMD's `ADL_Display_DDCBlockAccess_Get` takes the whole
//! raw packet, including the address bytes, so it can send 0x50.
//!
//! Structure layouts and the call sequence follow AMD's public ADL SDK
//! (github.com/GPUOpen-LibrariesAndSDKs/display-library, `adl_structures.h`
//! and `Sample/DDCBlockAccess`).

use std::collections::HashSet;
use std::ffi::c_void;
use std::fmt::Write as _;
use std::os::raw::{c_char, c_int};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapAlloc, HeapFree};

use crate::lg;

const ADL_OK: c_int = 0;
const ADL_MAX_PATH: usize = 256;
const ADL_MAX_EDIDDATA_SIZE: usize = 256;
/// `ADLDisplayInfo::iDisplayInfoValue` bits.
const DISPLAY_CONNECTED: c_int = 0x1;
const DISPLAY_MAPPED: c_int = 0x2;
/// DDC/CI destination address as an 8-bit I2C write address (0x37 << 1).
const DDC_DEST: u8 = 0x6E;

#[repr(C)]
struct AdapterInfo {
    i_size: c_int,
    i_adapter_index: c_int,
    str_udid: [c_char; ADL_MAX_PATH],
    i_bus_number: c_int,
    i_device_number: c_int,
    i_function_number: c_int,
    i_vendor_id: c_int,
    str_adapter_name: [c_char; ADL_MAX_PATH],
    str_display_name: [c_char; ADL_MAX_PATH],
    i_present: c_int,
    i_exist: c_int,
    str_driver_path: [c_char; ADL_MAX_PATH],
    str_driver_path_ext: [c_char; ADL_MAX_PATH],
    str_pnp_string: [c_char; ADL_MAX_PATH],
    i_os_display_index: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DisplayId {
    logical_index: c_int,
    physical_index: c_int,
    logical_adapter_index: c_int,
    physical_adapter_index: c_int,
}

#[repr(C)]
struct DisplayInfo {
    display_id: DisplayId,
    controller_index: c_int,
    str_display_name: [c_char; ADL_MAX_PATH],
    str_manufacturer_name: [c_char; ADL_MAX_PATH],
    display_type: c_int,
    output_type: c_int,
    connector: c_int,
    info_mask: c_int,
    info_value: c_int,
}

#[repr(C)]
struct EdidData {
    size: c_int,
    flag: c_int,
    edid_size: c_int,
    block_index: c_int,
    data: [u8; ADL_MAX_EDIDDATA_SIZE],
    reserved: [c_int; 4],
}

type MallocCallback = unsafe extern "system" fn(c_int) -> *mut c_void;
type FnCreate = unsafe extern "C" fn(MallocCallback, c_int) -> c_int;
type FnDestroy = unsafe extern "C" fn() -> c_int;
type FnNumberOfAdapters = unsafe extern "C" fn(*mut c_int) -> c_int;
type FnAdapterInfo = unsafe extern "C" fn(*mut AdapterInfo, c_int) -> c_int;
type FnDisplayInfo = unsafe extern "C" fn(c_int, *mut c_int, *mut *mut DisplayInfo, c_int) -> c_int;
type FnEdid = unsafe extern "C" fn(c_int, c_int, *mut EdidData) -> c_int;
type FnDdcBlock =
    unsafe extern "C" fn(c_int, c_int, c_int, c_int, c_int, *mut c_char, *mut c_int, *mut c_char) -> c_int;

/// ADL asks us to provide memory for the lists it returns.
unsafe extern "system" fn adl_alloc(size: c_int) -> *mut c_void {
    // SAFETY: plain process-heap allocation; freed with `HeapFree` below.
    unsafe { HeapAlloc(GetProcessHeap(), 0, size.max(0) as usize) }
}

fn c_str(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A display the AMD driver can talk to.
#[derive(Debug, Clone)]
pub struct AdlDisplay {
    /// ADL adapter index (one GPU can have several).
    pub adapter: i32,
    /// ADL logical display index on that adapter.
    pub display: i32,
    /// Name and manufacturer as ADL reports them.
    pub name: String,
    pub manufacturer: String,
    /// Maker from the EDID bytes ("GSM" for LG), if the EDID could be read.
    pub edid_maker: Option<String>,
    pub edid_product: Option<u16>,
}

/// Decode EDID bytes 8-9 (big-endian, three 5-bit letters).
fn edid_maker(edid: &[u8]) -> Option<String> {
    let v = u16::from_be_bytes([*edid.get(8)?, *edid.get(9)?]);
    [(v >> 10) & 31, (v >> 5) & 31, v & 31]
        .iter()
        .map(|&c| (1..=26).contains(&c).then(|| (b'A' + c as u8 - 1) as char))
        .collect()
}

/// LG by EDID maker, or by the maker / name text the driver reports when the EDID is unreadable.
fn is_lg(d: &AdlDisplay) -> bool {
    d.edid_maker.as_deref() == Some("GSM")
        || d.manufacturer.eq_ignore_ascii_case("GSM")
        || d.name.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w.eq_ignore_ascii_case("lg"))
}

/// A loaded and initialised ADL session. Dropping it shuts ADL down.
pub struct Adl {
    lib: HMODULE,
    destroy: FnDestroy,
    number_of_adapters: FnNumberOfAdapters,
    adapter_info: FnAdapterInfo,
    display_info: FnDisplayInfo,
    edid: FnEdid,
    ddc_block: FnDdcBlock,
}

/// Why ADL could not be used.
pub enum AdlError {
    /// No AMD driver library, or no AMD adapter: fall back to another route.
    Unavailable(String),
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

impl Adl {
    /// Load the AMD driver library and initialise ADL.
    pub fn open() -> std::result::Result<Adl, AdlError> {
        let unavailable = |m: &str| AdlError::Unavailable(m.to_string());
        // SAFETY: the names are valid NUL-terminated wide strings.
        let lib = unsafe {
            let mut h = LoadLibraryW(wide("atiadlxx.dll").as_ptr());
            if h.is_null() {
                h = LoadLibraryW(wide("atiadlxy.dll").as_ptr());
            }
            h
        };
        if lib.is_null() {
            return Err(unavailable("AMD driver library (atiadlxx.dll) not found"));
        }

        macro_rules! proc_addr {
            ($name:literal, $ty:ty) => {{
                // SAFETY: `lib` is a valid module; the symbol has the signature in AMD's SDK.
                let p = unsafe { GetProcAddress(lib, concat!($name, "\0").as_ptr()) };
                match p {
                    Some(f) => unsafe { std::mem::transmute::<_, $ty>(f) },
                    None => {
                        // SAFETY: `lib` was loaded above.
                        unsafe { FreeLibrary(lib) };
                        return Err(AdlError::Unavailable(format!("{} missing in the AMD driver", $name)));
                    }
                }
            }};
        }

        let create: FnCreate = proc_addr!("ADL_Main_Control_Create", FnCreate);
        let destroy: FnDestroy = proc_addr!("ADL_Main_Control_Destroy", FnDestroy);
        let number_of_adapters: FnNumberOfAdapters =
            proc_addr!("ADL_Adapter_NumberOfAdapters_Get", FnNumberOfAdapters);
        let adapter_info: FnAdapterInfo = proc_addr!("ADL_Adapter_AdapterInfo_Get", FnAdapterInfo);
        let display_info: FnDisplayInfo = proc_addr!("ADL_Display_DisplayInfo_Get", FnDisplayInfo);
        let edid: FnEdid = proc_addr!("ADL_Display_EdidData_Get", FnEdid);
        let ddc_block: FnDdcBlock = proc_addr!("ADL_Display_DDCBlockAccess_Get", FnDdcBlock);

        // SAFETY: `adl_alloc` matches the callback type ADL expects.
        let rc = unsafe { create(adl_alloc, 1) };
        if rc != ADL_OK {
            // SAFETY: `lib` was loaded above.
            unsafe { FreeLibrary(lib) };
            return Err(AdlError::Unavailable(format!("ADL_Main_Control_Create returned {rc} (no AMD display adapter?)")));
        }
        Ok(Adl { lib, destroy, number_of_adapters, adapter_info, display_info, edid, ddc_block })
    }

    /// Every connected display the driver can address, with its EDID maker.
    pub fn displays(&self) -> Result<Vec<AdlDisplay>> {
        let mut count: c_int = 0;
        // SAFETY: out-pointer valid for the call.
        let rc = unsafe { (self.number_of_adapters)(&mut count) };
        if rc != ADL_OK {
            bail!("ADL_Adapter_NumberOfAdapters_Get returned {rc}");
        }
        if count <= 0 {
            return Ok(Vec::new());
        }
        let mut adapters: Vec<AdapterInfo> = (0..count).map(|_| unsafe { std::mem::zeroed() }).collect();
        // SAFETY: the buffer holds `count` AdapterInfo structures, as the size says.
        let rc = unsafe {
            (self.adapter_info)(adapters.as_mut_ptr(), (count as usize * std::mem::size_of::<AdapterInfo>()) as c_int)
        };
        if rc != ADL_OK {
            bail!("ADL_Adapter_AdapterInfo_Get returned {rc}");
        }

        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for adapter in &adapters {
            let mut n: c_int = 0;
            let mut list: *mut DisplayInfo = std::ptr::null_mut();
            // SAFETY: out-pointers valid; ADL allocates `list` with our callback.
            let rc = unsafe { (self.display_info)(adapter.i_adapter_index, &mut n, &mut list, 0) };
            if rc != ADL_OK || list.is_null() || n <= 0 {
                continue;
            }
            // SAFETY: ADL returned `n` valid entries at `list`.
            let infos = unsafe { std::slice::from_raw_parts(list, n as usize) };
            for info in infos {
                let wanted = DISPLAY_CONNECTED | DISPLAY_MAPPED;
                if info.info_value & wanted != wanted {
                    continue;
                }
                let key = (adapter.i_adapter_index, info.display_id.logical_index);
                if !seen.insert(key) {
                    continue;
                }
                let mut edid: EdidData = unsafe { std::mem::zeroed() };
                edid.size = std::mem::size_of::<EdidData>() as c_int;
                // SAFETY: `edid` is a correctly sized, initialised structure.
                let rc = unsafe { (self.edid)(key.0, key.1, &mut edid) };
                let have_edid = rc == ADL_OK && edid.edid_size >= 12;
                result.push(AdlDisplay {
                    adapter: key.0,
                    display: key.1,
                    name: c_str(&info.str_display_name),
                    manufacturer: c_str(&info.str_manufacturer_name),
                    edid_maker: have_edid.then(|| edid_maker(&edid.data)).flatten(),
                    edid_product: have_edid.then(|| u16::from_le_bytes([edid.data[10], edid.data[11]])),
                });
            }
            // SAFETY: `list` was allocated by `adl_alloc` on the process heap.
            unsafe { HeapFree(GetProcessHeap(), 0, list.cast()) };
        }
        Ok(result)
    }

    /// Send a raw DDC/CI "set VCP feature" with an explicit host address.
    pub fn set_vcp(&self, display: &AdlDisplay, source: u8, code: u8, value: u16) -> Result<()> {
        let mut packet: Vec<c_char> = std::iter::once(DDC_DEST)
            .chain(lg::set_vcp_packet(source, code, value))
            .map(|b| b as c_char)
            .collect();
        let mut recv_len: c_int = 0;
        // SAFETY: send-only call as in AMD's sample: a send buffer, a zero receive length, no receive buffer.
        let rc = unsafe {
            (self.ddc_block)(
                display.adapter,
                display.display,
                0,
                0,
                packet.len() as c_int,
                packet.as_mut_ptr(),
                &mut recv_len,
                std::ptr::null_mut(),
            )
        };
        if rc != ADL_OK {
            bail!("ADL_Display_DDCBlockAccess_Get returned {rc}");
        }
        // The monitor needs a moment before the next command.
        std::thread::sleep(Duration::from_millis(50));
        Ok(())
    }
}

impl Drop for Adl {
    fn drop(&mut self) {
        // SAFETY: ADL was initialised in `open`; the library handle is still valid.
        unsafe {
            (self.destroy)();
            FreeLibrary(self.lib);
        }
    }
}

/// Send one VCP write to the LG display(s) the AMD driver sees.
fn send_to_lg(adl: &Adl, source: u8, code: u8, value: u16) -> Result<String> {
    let displays = adl.displays()?;
    let lgs: Vec<&AdlDisplay> = displays.iter().filter(|d| is_lg(d)).collect();
    if lgs.is_empty() {
        let seen: Vec<String> = displays
            .iter()
            .map(|d| format!("{} ({})", d.name, d.edid_maker.as_deref().unwrap_or("no EDID")))
            .collect();
        bail!(
            "the AMD driver sees no LG display (it sees: {})",
            if seen.is_empty() { "none".into() } else { seen.join(", ") }
        );
    }
    let mut errors = Vec::new();
    for d in lgs {
        match adl.set_vcp(d, source, code, value) {
            Ok(()) => {
                return Ok(format!(
                    "AMD driver, host address 0x{source:02x}, to {} (adapter {}, display {})",
                    d.name, d.adapter, d.display
                ));
            }
            Err(e) => errors.push(format!("adapter {} display {}: {e}", d.adapter, d.display)),
        }
    }
    Err(anyhow!("the AMD driver refused the command ({})", errors.join("; ")))
}

/// Switch the LG monitor's input through the AMD driver.
///
/// `Ok(None)`: AMD's driver is not available here, use another route.
/// `Ok(Some(route))`: sent. `Err`: the driver is there but the LG could not be switched.
pub fn set_lg_input(value: u16) -> Result<Option<String>> {
    let adl = match Adl::open() {
        Ok(a) => a,
        Err(AdlError::Unavailable(_)) => return Ok(None),
    };
    send_to_lg(&adl, lg::LG_SOURCE_ADDRESS, lg::VCP_LG_INPUT, value).map(Some)
}

/// Diagnostics: write any VCP feature to the LG display through the AMD driver
/// with the given host address (for example brightness with 0x51 to prove the route works).
pub fn write_vcp(source: u8, code: u8, value: u16) -> Result<String> {
    match Adl::open() {
        Ok(adl) => send_to_lg(&adl, source, code, value),
        Err(AdlError::Unavailable(why)) => bail!("AMD driver not usable: {why}"),
    }
}

/// What the AMD driver sees, as text for `unbutton diagnose`.
pub fn report() -> String {
    let mut out = String::from("AMD driver (ADL) view:\n");
    let adl = match Adl::open() {
        Ok(a) => a,
        Err(AdlError::Unavailable(why)) => {
            let _ = writeln!(out, "  not usable: {why}");
            return out;
        }
    };
    match adl.displays() {
        Err(e) => {
            let _ = writeln!(out, "  could not list displays: {e}");
        }
        Ok(list) if list.is_empty() => {
            let _ = writeln!(out, "  no connected displays reported");
        }
        Ok(list) => {
            for d in list {
                let _ = writeln!(
                    out,
                    "  adapter {} display {}: \"{}\" maker \"{}\"  EDID maker {}  product {}",
                    d.adapter,
                    d.display,
                    d.name,
                    d.manufacturer,
                    d.edid_maker.as_deref().unwrap_or("?"),
                    d.edid_product.map(|p| format!("0x{p:04x}")).unwrap_or_else(|| "?".into())
                );
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Sizes computed from AMD's adl_structures.h (no packing pragma, Windows members included).
    #[test]
    fn structure_sizes_match_amd_headers() {
        assert_eq!(std::mem::size_of::<AdapterInfo>(), 1572);
        assert_eq!(std::mem::size_of::<DisplayInfo>(), 552);
        assert_eq!(std::mem::size_of::<EdidData>(), 288);
        assert_eq!(std::mem::size_of::<DisplayId>(), 16);
    }

    #[test]
    fn recognises_lg_displays() {
        let mk = |name: &str, maker: &str, edid: Option<&str>| AdlDisplay {
            adapter: 0,
            display: 0,
            name: name.into(),
            manufacturer: maker.into(),
            edid_maker: edid.map(Into::into),
            edid_product: None,
        };
        assert!(is_lg(&mk("anything", "", Some("GSM"))));
        assert!(is_lg(&mk("LG HDR 4K", "", None)));
        assert!(is_lg(&mk("x", "GSM", None)));
        assert!(!is_lg(&mk("DELL U2723QE", "DEL", Some("DEL"))));
        assert!(!is_lg(&mk("Galaxy", "", None)));
    }

    #[test]
    fn decodes_lg_from_edid_bytes() {
        let mut edid = [0u8; 16];
        edid[8] = 0x1E; // "GSM" = 0x1E6D, big-endian
        edid[9] = 0x6D;
        assert_eq!(edid_maker(&edid).as_deref(), Some("GSM"));
        assert_eq!(edid_maker(&[0u8; 4]), None);
    }

    #[test]
    fn lg_packet_matches_amd_sample_layout() {
        // AMD's sample sends {0x6e, source, 0x84, 0x03, code, hi, lo, checksum}.
        let packet: Vec<u8> = std::iter::once(DDC_DEST).chain(lg::set_vcp_packet(0x50, 0xF4, 0x00D1)).collect();
        assert_eq!(packet, vec![0x6E, 0x50, 0x84, 0x03, 0xF4, 0x00, 0xD1, 0x9C]);
        assert_eq!(packet.iter().fold(0u8, |a, b| a ^ b), 0, "XOR of all bytes must be zero");
    }
}
