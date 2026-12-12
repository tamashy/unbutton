//! unbutton: switch a monitor's video input over DDC/CI.
//!
//! Monitors expose their input selector as MCCS VCP feature 0x60. Writing a
//! value there does the same thing as pressing the input button on the monitor.
//! Many LG monitors ignore that and instead use their own feature 0xF4, which
//! they only accept from host address 0x50 (see `lg.rs`).
//!
//! Shared by the `unbutton` CLI and the `unbutton-tray` app.

pub mod lg;
#[cfg(windows)]
pub mod adl;
#[cfg(windows)]
pub mod windiag;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use ddc_hi::{Ddc, Display};
use serde::Deserialize;

/// MCCS "Input Select" feature code.
pub const VCP_INPUT_SOURCE: u8 = 0x60;

/// DDC/CI is slow and flaky on many monitors, so every call is retried.
const ATTEMPTS: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_millis(150);

/// Standard MCCS input values, plus the most common USB-C value.
const STANDARD_INPUTS: &[(&str, u16)] = &[
    ("vga1", 0x01),
    ("vga2", 0x02),
    ("dvi1", 0x03),
    ("dvi2", 0x04),
    ("dp1", 0x0F),
    ("dp2", 0x10),
    ("hdmi1", 0x11),
    ("hdmi2", 0x12),
    ("usbc", 0x1B),
];

/// LG's own input values for feature 0xF4.
const LG_INPUTS: &[(&str, u16)] = &[
    ("hdmi1", 0x90),
    ("hdmi2", 0x91),
    ("dp1", 0xD0),
    ("usbc", 0xD1),
];

/// EDID manufacturer ID of LG Electronics (from its old name, GoldStar).
const LG_MANUFACTURER_ID: &str = "GSM";

/// Inputs shown in the tray menu, and their hotkeys, when the config sets none.
pub const DEFAULT_HOTKEYS: &[(&str, &str)] = &[
    ("usbc", "ctrl+alt+1"),
    ("hdmi1", "ctrl+alt+2"),
    ("hdmi2", "ctrl+alt+3"),
    ("dp1", "ctrl+alt+4"),
];

/// Written by the tray app's "Edit config" when no config exists yet.
pub const CONFIG_TEMPLATE: &str = r#"# unbutton config

# Monitor to control: its number from `unbutton list`, or part of its name.
# display = "LG"

# How to switch: "auto" (LG method for LG monitors), "standard" or "lg".
# method = "auto"

# Global hotkeys for the tray app: input = "keys".
# Modifiers: ctrl, alt (option), shift, super (cmd / Windows key).
# Keys: 1-9, A-Z, F1-F12, ... Use the same keys on every computer.
[hotkeys]
usbc  = "ctrl+alt+1"
hdmi1 = "ctrl+alt+2"
hdmi2 = "ctrl+alt+3"
dp1   = "ctrl+alt+4"

# Your own input names or code overrides (values are for the method in use).
# LG method:      dp1 0xd0, usbc 0xd1, hdmi1 0x90, hdmi2 0x91
# Standard method: dp1 0x0f, dp2 0x10, hdmi1 0x11, hdmi2 0x12, usbc 0x1b
[inputs]
# macbook = 0xd1
"#;

#[derive(Copy, Clone, PartialEq, Eq, Debug, Deserialize, Default)]
#[derive(clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    /// LG method for LG monitors, standard for everything else.
    #[default]
    Auto,
    /// MCCS feature 0x60 (most monitors).
    Standard,
    /// LG feature 0xF4 from host address 0x50.
    Lg,
}

#[derive(Deserialize, Default, Debug)]
pub struct Config {
    /// Default monitor selector, same syntax as --display.
    pub display: Option<String>,
    /// Default switching method.
    pub method: Option<Method>,
    /// Input name -> value. Merged over the built-in names of the active method.
    #[serde(default)]
    pub inputs: BTreeMap<String, u16>,
    /// Input name -> global hotkey, for the tray app. Order is kept for the menu.
    pub hotkeys: Option<toml::Table>,
}

impl Config {
    /// (input, hotkey) pairs in config order, or the defaults.
    pub fn hotkeys(&self) -> Vec<(String, String)> {
        match &self.hotkeys {
            Some(t) => t
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect(),
            None => DEFAULT_HOTKEYS
                .iter()
                .map(|&(i, k)| (i.to_string(), k.to_string()))
                .collect(),
        }
    }
}

pub fn default_config_path() -> Option<PathBuf> {
    let dir = dirs::config_dir()?;
    let path = dir.join("unbutton").join("config.toml");
    // This tool used to be called "monitorswitcher": carry an old config over once.
    let old = dir.join("monitorswitcher").join("config.toml");
    if !path.exists() && old.exists() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::copy(&old, &path);
    }
    Some(path)
}

pub fn load_config(path: Option<&Path>) -> Result<Config> {
    let path = match path.map(Path::to_path_buf).or_else(default_config_path) {
        Some(p) => p,
        None => return Ok(Config::default()),
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("invalid config {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// LG monitor? Uses the EDID manufacturer when available. On Apple Silicon
/// there is often no EDID, only a name like "LG HDR 4K", so check that too.
fn is_lg(d: &Display) -> bool {
    let i = &d.info;
    // Windows' monitor API only says "Generic PnP Monitor", so ask the display
    // configuration whether an external LG is connected.
    #[cfg(windows)]
    if i.backend == ddc_hi::Backend::WinApi && windiag::lg_monitor_present() {
        return true;
    }
    i.manufacturer_id.as_deref() == Some(LG_MANUFACTURER_ID)
        || [i.model_name.as_deref(), Some(i.id.as_str())]
            .into_iter()
            .flatten()
            .any(|name| {
                name.split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|w| w.eq_ignore_ascii_case("lg"))
            })
}

/// Resolve `auto` for a specific monitor.
pub fn effective_method(requested: Method, d: &Display) -> Method {
    match requested {
        Method::Auto if is_lg(d) => Method::Lg,
        Method::Auto => Method::Standard,
        m => m,
    }
}

/// All known input names for a method, lowercase, with config entries overriding built-ins.
pub fn input_table(method: Method, config: &Config) -> BTreeMap<String, u16> {
    let builtin = if method == Method::Lg { LG_INPUTS } else { STANDARD_INPUTS };
    let mut table: BTreeMap<String, u16> = builtin.iter().map(|&(n, v)| (n.to_string(), v)).collect();
    for (name, value) in &config.inputs {
        table.insert(normalize(name), *value);
    }
    table
}

/// "HDMI-1", "hdmi_1", "Hdmi 1" all become "hdmi1".
pub fn normalize(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Human-readable name for menus: "usbc" -> "USB-C".
pub fn pretty_name(input: &str) -> String {
    match normalize(input).as_str() {
        "usbc" => "USB-C".into(),
        "dp1" | "dp" => "DisplayPort".into(),
        "dp2" => "DisplayPort 2".into(),
        "hdmi1" | "hdmi" => "HDMI-1".into(),
        "hdmi2" => "HDMI-2".into(),
        _ => input.to_string(),
    }
}

pub fn parse_input(arg: &str, table: &BTreeMap<String, u16>) -> Result<u16> {
    if let Some(v) = table.get(&normalize(arg)) {
        return Ok(*v);
    }
    let parsed = match arg.strip_prefix("0x").or_else(|| arg.strip_prefix("0X")) {
        Some(hex) => u16::from_str_radix(hex, 16).ok(),
        None => arg.parse::<u16>().ok(),
    };
    parsed.ok_or_else(|| {
        let names: Vec<&str> = table.keys().map(String::as_str).collect();
        anyhow!("unknown input '{arg}'. Use one of: {}, or a number like 0x1b", names.join(", "))
    })
}

/// Reverse lookup for display: 0x11 -> "hdmi1 (0x11)".
pub fn input_name(value: u16, table: &BTreeMap<String, u16>) -> String {
    let names: Vec<&str> = table
        .iter()
        .filter(|&(_, v)| *v == value)
        .map(|(n, _)| n.as_str())
        .collect();
    if names.is_empty() {
        format!("0x{value:02x}")
    } else {
        format!("{} (0x{value:02x})", names.join("/"))
    }
}

pub fn display_label(d: &Display) -> String {
    let i = &d.info;
    let name = i
        .model_name
        .clone()
        .or_else(|| {
            let mfg = i.manufacturer_id.clone()?;
            Some(match i.model_id {
                Some(m) => format!("{mfg} {m:04x}"),
                None => mfg,
            })
        })
        .unwrap_or_else(|| i.id.clone());
    format!("{name} [{}]", i.backend)
}

pub fn with_retry<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut last = None;
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            sleep(RETRY_DELAY);
        }
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap())
}

/// Current input as reported by the standard feature, or None if the monitor
/// reports nothing useful (LG monitors in LG mode report 0 here).
pub fn read_input(d: &mut Display) -> Result<Option<u16>> {
    with_retry(|| {
        let v = d.handle.get_vcp_feature(VCP_INPUT_SOURCE)?;
        // The input value lives in the low byte; some monitors put junk in the high byte.
        let value = v.value() & 0xFF;
        Ok((value != 0).then_some(value))
    })
}

pub fn describe_current(d: &mut Display, table: &BTreeMap<String, u16>) -> String {
    match read_input(d) {
        Ok(Some(v)) => input_name(v, table),
        Ok(None) => "unknown (monitor does not report it)".into(),
        Err(e) => format!("unreadable ({e})"),
    }
}

/// Switch the input. Returns which route was used, for the status message.
pub fn set_input(d: &mut Display, method: Method, value: u16) -> Result<String> {
    with_retry(|| match method {
        Method::Lg => lg::set_input(d, value),
        _ => {
            d.handle.set_vcp_feature(VCP_INPUT_SOURCE, value)?;
            Ok("standard input command".into())
        }
    })
}

pub fn enumerate() -> Result<Vec<Display>> {
    let displays = Display::enumerate();
    if displays.is_empty() {
        bail!(
            "no DDC/CI monitors found.\n\
             - Make sure DDC/CI is enabled in the monitor's on-screen menu.\n\
             - Linux: load i2c-dev (`sudo modprobe i2c-dev`) and add yourself to the i2c group.\n\
             - macOS: built-in displays and some docks/adapters don't pass DDC through."
        );
    }
    Ok(displays)
}

pub fn select(mut displays: Vec<Display>, selector: Option<&str>) -> Result<Display> {
    let Some(sel) = selector else {
        // A laptop's own panel has no DDC/CI: prefer the first display that answers.
        let pick = if displays.len() > 1 {
            displays.iter_mut().position(|d| read_input(d).is_ok()).unwrap_or(0)
        } else {
            0
        };
        if displays.len() > 1 {
            eprintln!(
                "note: {} monitors found, using #{} ({}). Pick another with --display.",
                displays.len(),
                pick + 1,
                display_label(&displays[pick])
            );
        }
        return Ok(displays.swap_remove(pick));
    };
    if let Ok(n) = sel.parse::<usize>() {
        if n >= 1 && n <= displays.len() {
            return Ok(displays.swap_remove(n - 1));
        }
        bail!("no monitor #{n}; there are {} (see `list`)", displays.len());
    }
    let needle = sel.to_lowercase();
    let pos = displays
        .iter()
        .position(|d| {
            display_label(d).to_lowercase().contains(&needle) || d.info.id.to_lowercase().contains(&needle)
        })
        .ok_or_else(|| anyhow!("no monitor matches '{sel}' (see `list`)"))?;
    Ok(displays.swap_remove(pos))
}

/// Find the monitor, resolve the method and input name, and switch.
/// Returns a one-line description of what was done.
pub fn switch(config: &Config, selector: Option<&str>, requested: Method, input: &str) -> Result<String> {
    let mut d = select(enumerate()?, selector)?;
    let method = effective_method(requested, &d);
    let table = input_table(method, config);
    let value = parse_input(input, &table)?;
    let route = set_input(&mut d, method, value)
        .with_context(|| format!("failed to switch {}", display_label(&d)))?;
    Ok(format!(
        "{}: switched to {} ({:?} method, {route})",
        display_label(&d),
        input_name(value, &table),
        method
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        let mut c = Config::default();
        c.inputs.insert("USB-C".into(), 0x19);
        c.inputs.insert("Laptop".into(), 0x0F);
        c
    }

    #[test]
    fn parses_names_loosely() {
        let t = input_table(Method::Standard, &config());
        assert_eq!(parse_input("HDMI-1", &t).unwrap(), 0x11);
        assert_eq!(parse_input("hdmi_2", &t).unwrap(), 0x12);
        assert_eq!(parse_input("DP1", &t).unwrap(), 0x0F);
    }

    #[test]
    fn config_overrides_builtin() {
        let t = input_table(Method::Standard, &config());
        assert_eq!(parse_input("usbc", &t).unwrap(), 0x19);
        assert_eq!(parse_input("laptop", &t).unwrap(), 0x0F);
    }

    #[test]
    fn lg_table_uses_lg_codes() {
        let t = input_table(Method::Lg, &Config::default());
        assert_eq!(parse_input("hdmi1", &t).unwrap(), 0x90);
        assert_eq!(parse_input("hdmi2", &t).unwrap(), 0x91);
        assert_eq!(parse_input("dp1", &t).unwrap(), 0xD0);
        assert_eq!(parse_input("usb-c", &t).unwrap(), 0xD1);
    }

    #[test]
    fn parses_raw_numbers() {
        let t = input_table(Method::Standard, &config());
        assert_eq!(parse_input("0x1b", &t).unwrap(), 0x1B);
        assert_eq!(parse_input("27", &t).unwrap(), 27);
        assert!(parse_input("nope", &t).is_err());
    }

    #[test]
    fn names_values() {
        let t = input_table(Method::Standard, &config());
        assert_eq!(input_name(0x0F, &t), "dp1/laptop (0x0f)");
        assert_eq!(input_name(0x99, &t), "0x99");
    }

    #[test]
    fn config_parses() {
        let c: Config = toml::from_str("display = \"DELL\"\nmethod = \"lg\"\n[inputs]\nusbc = 0x1b\n").unwrap();
        assert_eq!(c.inputs["usbc"], 0x1B);
        assert_eq!(c.display.as_deref(), Some("DELL"));
        assert_eq!(c.method, Some(Method::Lg));
    }

    #[test]
    fn template_parses_and_keeps_hotkey_order() {
        let c: Config = toml::from_str(CONFIG_TEMPLATE).unwrap();
        let keys: Vec<String> = c.hotkeys().into_iter().map(|(i, _)| i).collect();
        assert_eq!(keys, ["usbc", "hdmi1", "hdmi2", "dp1"]);
    }

    #[test]
    fn default_hotkeys_when_unset() {
        assert_eq!(Config::default().hotkeys().len(), DEFAULT_HOTKEYS.len());
    }

    #[test]
    fn default_hotkeys_parse() {
        for (_, keys) in DEFAULT_HOTKEYS {
            keys.parse::<global_hotkey::hotkey::HotKey>().unwrap();
        }
    }
}
