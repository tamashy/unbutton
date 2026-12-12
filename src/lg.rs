//! LG input switching.
//!
//! Many LG monitors ignore the standard input feature (0x60). They switch
//! inputs through feature 0xF4 instead, and only accept it when the host sends
//! with source address 0x50 rather than the standard 0x51. The `ddc` crate
//! always sends 0x51, so these writes are built by hand and sent as raw I2C.

use anyhow::Result;
use ddc_hi::Display;

/// LG's input select feature code.
pub const VCP_LG_INPUT: u8 = 0xF4;
/// Host (source) address LG monitors expect for 0xF4.
pub const LG_SOURCE_ADDRESS: u8 = 0x50;
/// 7-bit I2C address of the DDC/CI endpoint in the monitor.
#[allow(dead_code)]
const I2C_ADDRESS_DDC_CI: u16 = 0x37;

/// DDC/CI "Set VCP Feature" packet: source, length, opcode, code, value hi/lo, checksum.
#[allow(dead_code)]
pub fn set_vcp_packet(source: u8, code: u8, value: u16) -> Vec<u8> {
    let payload = [0x03, code, (value >> 8) as u8, value as u8];
    let mut packet = vec![source, 0x80 | payload.len() as u8];
    packet.extend_from_slice(&payload);
    // The checksum covers the destination address byte (0x6E) too.
    let checksum = packet.iter().fold((I2C_ADDRESS_DDC_CI as u8) << 1, |a, b| a ^ b);
    packet.push(checksum);
    packet
}

/// Write a raw packet to the DDC/CI endpoint over any `i2c` device.
#[allow(dead_code)]
fn write_i2c<I>(dev: &mut I, packet: &[u8]) -> Result<()>
where
    I: i2c::Address + i2c::ReadWrite,
    I::Error: std::error::Error + Send + Sync + 'static,
{
    dev.set_slave_address(I2C_ADDRESS_DDC_CI, false)?;
    dev.i2c_write(packet)?;
    Ok(())
}

/// Send LG's input command once. Returns a short description of the route used.
fn send_once(d: &mut Display, value: u16) -> Result<String> {
    use ddc_hi::Handle;

    match &mut d.handle {
        #[cfg(target_os = "macos")]
        Handle::MacOS(monitor) => {
            monitor.set_vcp_feature_with_source(LG_SOURCE_ADDRESS, VCP_LG_INPUT, value)?;
            Ok("host address 0x50".into())
        }
        #[cfg(target_os = "linux")]
        Handle::I2cDevice(ddc) => {
            write_i2c(ddc.inner_mut(), &set_vcp_packet(LG_SOURCE_ADDRESS, VCP_LG_INPUT, value))?;
            Ok("host address 0x50".into())
        }
        #[cfg(windows)]
        Handle::Nvapi(ddc) => {
            write_i2c(ddc.inner_mut(), &set_vcp_packet(LG_SOURCE_ADDRESS, VCP_LG_INPUT, value))?;
            Ok("host address 0x50 via the NVIDIA driver".into())
        }
        // Windows with an AMD GPU: send the raw packet through AMD's driver,
        // which (unlike the Windows monitor API) allows host address 0x50.
        #[cfg(windows)]
        Handle::WinApi(monitor) => match crate::adl::set_lg_input(value)? {
            Some(route) => Ok(route),
            None => {
                use ddc_hi::Ddc;
                monitor.set_vcp_feature(VCP_LG_INPUT, value)?;
                Ok("Windows monitor API, host address 0x51 (no AMD driver found; LG may ignore this)".into())
            }
        },
        // Anything else: send 0xF4 the standard way. Works on some LG models.
        #[allow(unreachable_patterns)]
        handle => {
            use ddc_hi::Ddc;
            handle.set_vcp_feature(VCP_LG_INPUT, value)?;
            Ok("standard host address 0x51".into())
        }
    }
}

/// Switch an LG monitor to the given input value. Returns the route used.
pub fn set_input(d: &mut Display, value: u16) -> Result<String> {
    // The first send decides success or failure.
    let route = send_once(d, value)?;
    // Writes can occasionally be dropped, and setting the same input twice is
    // harmless, so send again. This one is best-effort: if the first send
    // already moved the screen away, the display may be gone and this fails.
    std::thread::sleep(std::time::Duration::from_millis(50));
    let _ = send_once(d, value);
    Ok(route)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lg_usbc_packet() {
        // Matches what ddcutil sends for: setvcp xF4 x00D1 --i2c-source-addr=x50
        assert_eq!(
            set_vcp_packet(0x50, 0xF4, 0x00D1),
            vec![0x50, 0x84, 0x03, 0xF4, 0x00, 0xD1, 0x9C]
        );
    }

    #[test]
    fn standard_packet_checksum() {
        // Brightness 50 from the standard host address.
        let p = set_vcp_packet(0x51, 0x10, 50);
        let x = p.iter().fold(0x6E, |a, b| a ^ b);
        assert_eq!(x, 0, "checksum must make the XOR of all bytes (incl. 0x6E) zero");
    }
}
