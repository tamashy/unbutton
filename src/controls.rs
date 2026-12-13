//! Brightness, volume, mute and power: the standard MCCS features, which every
//! backend sends with the usual host address (unlike LG's input switch).

use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail};
use ddc_hi::{Ddc, Display};

use crate::with_retry;

/// MCCS feature codes.
pub const VCP_BRIGHTNESS: u8 = 0x10;
pub const VCP_VOLUME: u8 = 0x62;
pub const VCP_MUTE: u8 = 0x8D;
pub const VCP_POWER: u8 = 0xD6;

/// MCCS mute values: 1 = muted, 2 = not muted.
const MUTED: u16 = 1;
const UNMUTED: u16 = 2;

/// A setting measured in percent of the monitor's own maximum.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Level {
    Brightness,
    Volume,
}

impl Level {
    pub fn code(self) -> u8 {
        match self {
            Level::Brightness => VCP_BRIGHTNESS,
            Level::Volume => VCP_VOLUME,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Level::Brightness => "Brightness",
            Level::Volume => "Volume",
        }
    }
}

/// A request to change a level: to an absolute percent, or by a number of points.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Change {
    Set(u8),
    By(i16),
}

impl Change {
    /// Combine two requests made one after the other into a single one.
    pub fn then(self, next: Change) -> Change {
        match (self, next) {
            (_, Change::Set(p)) => Change::Set(p),
            (Change::By(a), Change::By(b)) => Change::By(a.saturating_add(b)),
            (Change::Set(p), Change::By(d)) => Change::Set((p as i16 + d).clamp(0, 100) as u8),
        }
    }
}

impl FromStr for Change {
    type Err = anyhow::Error;

    /// "50" or "50%" sets, "+10" and "-10" step.
    fn from_str(s: &str) -> Result<Self> {
        let t = s.trim().trim_end_matches('%');
        let bad = || anyhow!("'{s}' is not a percentage: use 0-100 to set, or +N / -N to step");
        if let Some(n) = t.strip_prefix('+') {
            return Ok(Change::By(n.parse::<u8>().map_err(|_| bad())?.min(100) as i16));
        }
        if let Some(n) = t.strip_prefix('-') {
            return Ok(Change::By(-(n.parse::<u8>().map_err(|_| bad())?.min(100) as i16)));
        }
        let p: u8 = t.parse().map_err(|_| bad())?;
        if p > 100 {
            return Err(bad());
        }
        Ok(Change::Set(p))
    }
}

/// Percent -> the monitor's raw value, rounding to nearest.
pub fn percent_to_raw(percent: u8, max: u16) -> u16 {
    ((percent.min(100) as u32 * max as u32 + 50) / 100) as u16
}

/// The monitor's raw value -> percent, rounding to nearest.
pub fn raw_to_percent(value: u16, max: u16) -> u8 {
    if max == 0 {
        return 0;
    }
    ((value as u32 * 100 + max as u32 / 2) / max as u32).min(100) as u8
}

/// The raw value to write for `change`, given the current raw value and maximum.
pub fn apply(change: Change, value: u16, max: u16) -> u16 {
    match change {
        Change::Set(p) => percent_to_raw(p, max),
        Change::By(d) => {
            let target = (raw_to_percent(value, max) as i32 + d as i32).clamp(0, 100);
            percent_to_raw(target as u8, max)
        }
    }
}

/// Current raw value and maximum of a feature.
pub fn read_raw(d: &mut Display, code: u8) -> Result<(u16, u16)> {
    with_retry(|| {
        let v = d.handle.get_vcp_feature(code)?;
        // A monitor that reports no maximum is treated as a 0-100 scale.
        let max = if v.maximum() == 0 { 100 } else { v.maximum() };
        Ok((v.value(), max))
    })
}

/// Current level in percent.
pub fn read_level(d: &mut Display, level: Level) -> Result<u8> {
    let (value, max) = read_raw(d, level.code())
        .with_context(|| format!("the monitor does not report {}", level.label().to_lowercase()))?;
    Ok(raw_to_percent(value, max))
}

/// Change a level and return the new value in percent.
pub fn set_level(d: &mut Display, level: Level, change: Change) -> Result<u8> {
    let (value, max) = read_raw(d, level.code())
        .with_context(|| format!("the monitor does not report {}", level.label().to_lowercase()))?;
    let raw = apply(change, value, max);
    with_retry(|| Ok(d.handle.set_vcp_feature(level.code(), raw)?))
        .with_context(|| format!("the monitor refused to set {}", level.label().to_lowercase()))?;
    Ok(raw_to_percent(raw, max))
}

/// Mute (`Some(true)`), unmute (`Some(false)`) or toggle (`None`).
/// Returns whether the monitor is now muted.
pub fn set_mute(d: &mut Display, mute: Option<bool>) -> Result<bool> {
    let mute = match mute {
        Some(m) => m,
        None => {
            let (value, _) = read_raw(d, VCP_MUTE).context("the monitor does not report mute")?;
            value != MUTED
        }
    };
    let value = if mute { MUTED } else { UNMUTED };
    with_retry(|| Ok(d.handle.set_vcp_feature(VCP_MUTE, value)?)).context("the monitor refused to change mute")?;
    Ok(mute)
}

/// Power states of MCCS feature 0xD6.
#[derive(Copy, Clone, PartialEq, Eq, Debug, clap::ValueEnum)]
pub enum Power {
    /// Wake up.
    On,
    /// Screen off, monitor still listens: the one to use.
    Standby,
    /// Fully off. Some monitors then ignore everything except their button.
    Off,
}

impl Power {
    pub fn value(self) -> u16 {
        match self {
            Power::On => 1,
            Power::Standby => 4,
            Power::Off => 5,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Power::On => "Screen on",
            Power::Standby => "Screen off (standby)",
            Power::Off => "Monitor off",
        }
    }
}

pub fn set_power(d: &mut Display, power: Power) -> Result<()> {
    with_retry(|| Ok(d.handle.set_vcp_feature(VCP_POWER, power.value())?))
        .context("the monitor refused the power command")
}

/// Everything the tray's hotkeys can do besides switching inputs.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Hash)]
pub enum Action {
    BrightnessUp,
    BrightnessDown,
    VolumeUp,
    VolumeDown,
    Mute,
    ScreenOff,
    ScreenOn,
}

impl Action {
    pub const ALL: [Action; 7] = [
        Action::BrightnessUp,
        Action::BrightnessDown,
        Action::VolumeUp,
        Action::VolumeDown,
        Action::Mute,
        Action::ScreenOff,
        Action::ScreenOn,
    ];

    /// The name used in the config's `[hotkeys]` table.
    pub fn config_name(self) -> &'static str {
        match self {
            Action::BrightnessUp => "brightness-up",
            Action::BrightnessDown => "brightness-down",
            Action::VolumeUp => "volume-up",
            Action::VolumeDown => "volume-down",
            Action::Mute => "mute",
            Action::ScreenOff => "screen-off",
            Action::ScreenOn => "screen-on",
        }
    }

    pub fn from_config_name(name: &str) -> Option<Action> {
        let n = crate::normalize(name);
        Action::ALL.into_iter().find(|a| crate::normalize(a.config_name()) == n)
    }

    pub fn label(self) -> &'static str {
        match self {
            Action::BrightnessUp => "Brighter",
            Action::BrightnessDown => "Dimmer",
            Action::VolumeUp => "Louder",
            Action::VolumeDown => "Quieter",
            Action::Mute => "Mute / unmute",
            Action::ScreenOff => "Turn screen off",
            Action::ScreenOn => "Wake screen",
        }
    }

    /// Hotkey used when the config does not mention this action.
    pub fn default_hotkey(self) -> &'static str {
        match self {
            Action::BrightnessUp => "ctrl+alt+=",
            Action::BrightnessDown => "ctrl+alt+-",
            Action::VolumeUp => "ctrl+alt+shift+=",
            Action::VolumeDown => "ctrl+alt+shift+-",
            Action::Mute => "ctrl+alt+0",
            Action::ScreenOff | Action::ScreenOn => "",
        }
    }
}

/// Run `f` on the monitor chosen by `selector` (see `select`).
pub fn with_monitor<T>(selector: Option<&str>, f: impl FnOnce(&mut Display) -> Result<T>) -> Result<T> {
    let mut d = crate::select(crate::enumerate()?, selector)?;
    f(&mut d)
}

/// Run a level change on the chosen monitor. Returns e.g. "Brightness 60%".
pub fn adjust(selector: Option<&str>, level: Level, change: Change) -> Result<String> {
    with_monitor(selector, |d| Ok(format!("{} {}%", level.label(), set_level(d, level, change)?)))
}

/// Run a mute change on the chosen monitor. Returns "Muted" or "Unmuted".
pub fn mute(selector: Option<&str>, mute: Option<bool>) -> Result<String> {
    with_monitor(selector, |d| {
        Ok(if set_mute(d, mute)? { "Muted" } else { "Unmuted" }.to_string())
    })
}

/// Run a power change on the chosen monitor.
pub fn power(selector: Option<&str>, power: Power) -> Result<String> {
    with_monitor(selector, |d| set_power(d, power).map(|()| power.label().to_string()))
}

/// Parse a mute argument for the CLI.
pub fn parse_toggle(s: &str) -> Result<bool> {
    match s.to_ascii_lowercase().as_str() {
        "on" | "mute" | "muted" | "yes" => Ok(true),
        "off" | "unmute" | "unmuted" | "no" => Ok(false),
        _ => bail!("expected on or off"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(s: &str) -> Change {
        s.parse().unwrap()
    }

    #[test]
    fn parses_changes() {
        assert_eq!(change("50"), Change::Set(50));
        assert_eq!(change("50%"), Change::Set(50));
        assert_eq!(change("+10"), Change::By(10));
        assert_eq!(change("-5%"), Change::By(-5));
        assert_eq!(change("0"), Change::Set(0));
        assert!("101".parse::<Change>().is_err());
        assert!("high".parse::<Change>().is_err());
        assert!("+".parse::<Change>().is_err());
    }

    #[test]
    fn converts_between_percent_and_raw() {
        assert_eq!(percent_to_raw(50, 100), 50);
        assert_eq!(percent_to_raw(100, 255), 255);
        assert_eq!(percent_to_raw(50, 255), 128);
        assert_eq!(raw_to_percent(128, 255), 50);
        assert_eq!(raw_to_percent(37, 100), 37);
        assert_eq!(raw_to_percent(5, 0), 0);
        assert_eq!(raw_to_percent(300, 255), 100);
    }

    #[test]
    fn steps_clamp_at_the_ends() {
        assert_eq!(apply(Change::By(10), 95, 100), 100);
        assert_eq!(apply(Change::By(-10), 5, 100), 0);
        assert_eq!(apply(Change::By(10), 37, 100), 47);
        assert_eq!(apply(Change::Set(80), 10, 100), 80);
        // Coarse scale: a step is taken in percent, not raw units.
        assert_eq!(apply(Change::By(10), 128, 255), 153);
    }

    #[test]
    fn combines_changes() {
        assert_eq!(Change::By(10).then(Change::By(10)), Change::By(20));
        assert_eq!(Change::By(10).then(Change::Set(30)), Change::Set(30));
        assert_eq!(Change::Set(95).then(Change::By(10)), Change::Set(100));
        assert_eq!(Change::Set(5).then(Change::By(-10)), Change::Set(0));
    }

    #[test]
    fn power_values() {
        assert_eq!(Power::On.value(), 1);
        assert_eq!(Power::Standby.value(), 4);
        assert_eq!(Power::Off.value(), 5);
    }

    #[test]
    fn action_names_round_trip() {
        for a in Action::ALL {
            assert_eq!(Action::from_config_name(a.config_name()), Some(a));
        }
        assert_eq!(Action::from_config_name("Brightness_Up"), Some(Action::BrightnessUp));
        assert_eq!(Action::from_config_name("usbc"), None);
    }

    #[test]
    fn default_hotkeys_parse() {
        for a in Action::ALL {
            let keys = a.default_hotkey();
            if !keys.is_empty() {
                keys.parse::<global_hotkey::hotkey::HotKey>()
                    .unwrap_or_else(|e| panic!("{keys}: {e}"));
            }
        }
    }

    #[test]
    fn toggle_words() {
        assert!(parse_toggle("on").unwrap());
        assert!(!parse_toggle("OFF").unwrap());
        assert!(parse_toggle("maybe").is_err());
    }
}
