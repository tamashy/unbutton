//! `unbutton` command-line tool. See lib.rs for how switching works.

use std::path::PathBuf;
use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use ddc_hi::Ddc;
use unbutton::controls::{self, Change, Level, Power};
use unbutton::*;

#[derive(Parser)]
#[command(version, about = "Switch monitor video inputs over DDC/CI")]
struct Cli {
    /// Monitor to use: its number from `list`, or part of its name.
    /// Defaults to the config file's `display`, then to the first monitor.
    #[arg(short, long, global = true)]
    display: Option<String>,

    /// How to switch inputs. Defaults to the config file's `method`, then `auto`.
    #[arg(short, long, global = true, value_enum)]
    method: Option<Method>,

    /// Path to the config file (default: see `config-path`).
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List monitors and their current input.
    List,
    /// Show the current input of a monitor.
    Get,
    /// Switch a monitor to an input: a name (dp1, dp2, hdmi1, hdmi2, usbc, ...)
    /// or a raw value such as 0x1b or 27.
    Set { input: String },
    /// Show or change brightness: `brightness` shows it, `brightness 60` sets
    /// it to 60%, `brightness +10` / `brightness -10` step it.
    Brightness {
        #[arg(allow_hyphen_values = true)]
        change: Option<Change>,
    },
    /// Show or change speaker volume (same arguments as `brightness`).
    Volume {
        #[arg(allow_hyphen_values = true)]
        change: Option<Change>,
    },
    /// Mute the speakers (`on`), unmute them (`off`), or toggle with no argument.
    Mute { state: Option<String> },
    /// Power: `standby` turns the screen off but leaves the monitor listening,
    /// `on` wakes it. `off` powers it down fully, and some monitors then ignore
    /// everything except their own button.
    Power {
        #[arg(value_enum)]
        state: Power,
    },
    /// Show the inputs a monitor says it supports (from its capabilities string).
    Inputs,
    /// Print where the config file is read from.
    ConfigPath,
    /// Print a hardware report (graphics, monitors, DDC replies) for troubleshooting.
    Diagnose,
    /// Diagnostics (Windows + AMD): write a VCP code to the LG through the AMD driver.
    /// Example: adl-vcp 10 38 --source 0x51   (brightness 38, standard host address)
    #[command(hide = true)]
    AdlVcp {
        /// VCP code in hex, e.g. 10 for brightness.
        code: String,
        /// Value to write (decimal).
        value: u16,
        /// DDC/CI host address in hex: 0x51 is standard, 0x50 is what LG input switching needs.
        #[arg(long, default_value = "0x51")]
        source: String,
    },
    /// Diagnostics: read (and optionally write) any VCP feature code.
    #[command(hide = true)]
    Vcp { code: String, value: Option<u16> },
}

/// Show a level, or change it and show the result.
fn level_command(selector: Option<&str>, level: Level, change: Option<Change>) -> Result<()> {
    match change {
        Some(c) => println!("{}", controls::adjust(selector, level, c)?),
        None => controls::with_monitor(selector, |d| {
            println!("{} {}%", level.label(), controls::read_level(d, level)?);
            Ok(())
        })?,
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = load_config(cli.config.as_deref())?;
    let selector = cli.display.as_deref().or(config.display.as_deref());
    let requested = cli.method.or(config.method).unwrap_or_default();
    let standard = input_table(Method::Standard, &config);

    match cli.command {
        Command::ConfigPath => match cli.config.or_else(default_config_path) {
            Some(p) => println!("{}", p.display()),
            None => bail!("no config directory on this system"),
        },
        Command::List => {
            for (i, mut d) in enumerate()?.into_iter().enumerate() {
                let method = effective_method(requested, &d);
                // The current input is always read via the standard feature.
                let current = describe_current(&mut d, &standard);
                println!("{}: {}  method: {method:?}  input: {current}", i + 1, display_label(&d));
            }
        }
        Command::Diagnose => {
            println!("unbutton {} on {}\n", env!("CARGO_PKG_VERSION"), std::env::consts::OS);
            #[cfg(windows)]
            {
                println!("{}", unbutton::windiag::report());
                println!("{}", unbutton::adl::report());
            }
            println!("\nDDC/CI monitors found by unbutton:");
            match enumerate() {
                Err(e) => println!("  none: {e}"),
                Ok(displays) => {
                    for (i, mut d) in displays.into_iter().enumerate() {
                        let method = effective_method(requested, &d);
                        println!("  {}: {}  (method: {method:?})", i + 1, display_label(&d));
                        // 0x10 brightness, 0x60 standard input, 0xF4 LG input.
                        for code in [0x10u8, 0x60, 0xF4] {
                            match with_retry(|| Ok(d.handle.get_vcp_feature(code)?)) {
                                Ok(v) => println!(
                                    "      vcp 0x{code:02x}: value={} max={}",
                                    v.value(),
                                    v.maximum()
                                ),
                                Err(e) => println!("      vcp 0x{code:02x}: error: {e}"),
                            }
                        }
                    }
                }
            }
        }
        Command::AdlVcp { code, value, source } => {
            #[cfg(windows)]
            {
                let hex = |s: &str| u8::from_str_radix(s.trim_start_matches("0x").trim_start_matches("0X"), 16);
                let code = hex(&code).context("code must be hex, e.g. 10")?;
                let source = hex(&source).context("--source must be hex, e.g. 0x51")?;
                println!("sent VCP 0x{code:02x} = {value} via {}", unbutton::adl::write_vcp(source, code, value)?);
            }
            #[cfg(not(windows))]
            {
                let _ = (code, value, source);
                bail!("adl-vcp only exists on Windows");
            }
        }
        Command::Get => {
            let mut d = select(enumerate()?, selector)?;
            println!("{}", describe_current(&mut d, &standard));
        }
        Command::Set { input } => println!("{}", switch(&config, selector, requested, &input)?),
        Command::Brightness { change } => level_command(selector, Level::Brightness, change)?,
        Command::Volume { change } => level_command(selector, Level::Volume, change)?,
        Command::Mute { state } => {
            let state = state.as_deref().map(controls::parse_toggle).transpose()?;
            println!("{}", controls::mute(selector, state)?);
        }
        Command::Power { state } => println!("{}", controls::power(selector, state)?),
        Command::Inputs => {
            let mut d = select(enumerate()?, selector)?;
            let method = effective_method(requested, &d);
            let caps = with_retry(|| Ok(d.handle.capabilities()?))
                .context("monitor did not return a capabilities string")?;
            match caps.vcp_features.get(&VCP_INPUT_SOURCE) {
                Some(desc) => {
                    println!("{} reports these standard (0x60) inputs:", display_label(&d));
                    for (value, name) in &desc.values {
                        let ours = input_name(*value as u16, &standard);
                        match name {
                            Some(n) => println!("  {ours}  \"{n}\""),
                            None => println!("  {ours}"),
                        }
                    }
                }
                None => println!("{} does not list input select (0x60).", display_label(&d)),
            }
            if method == Method::Lg {
                println!("This monitor uses the LG method, so `set` takes these instead:");
                for (name, value) in input_table(Method::Lg, &config) {
                    println!("  {name} (0x{value:02x})");
                }
            }
        }
        Command::Vcp { code, value } => {
            let code = u8::from_str_radix(code.trim_start_matches("0x"), 16).context("code must be hex")?;
            let mut d = select(enumerate()?, selector)?;
            if let Some(value) = value {
                with_retry(|| Ok(d.handle.set_vcp_feature(code, value)?))?;
                sleep(Duration::from_millis(200));
            }
            let v = with_retry(|| Ok(d.handle.get_vcp_feature(code)?))?;
            println!("{}: vcp 0x{code:02x} = {v:?}", display_label(&d));
        }
    }
    Ok(())
}
