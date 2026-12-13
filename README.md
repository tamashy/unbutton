# unbutton

No more reaching for the monitor's input button. Press a hotkey and the monitor jumps to the input you want.

Switch your monitor's video input (USB-C, HDMI-1, HDMI-2, DisplayPort) from the
command line instead of the monitor's button. Works on Linux, Windows and macOS
(Intel and Apple Silicon). Written in Rust.

It talks to the monitor over **DDC/CI** and writes VCP feature `0x60`
(Input Select), which is exactly what the input button does.

## Get it

### Homebrew (macOS)

```sh
brew install --cask tamashy/tap/unbutton
```

This puts `Unbutton.app` in Applications and adds the `unbutton` command. Open
the app once, then tick **Start at login** in its menu. Update with
`brew upgrade --cask unbutton`; remove with `brew uninstall --cask unbutton`
(add `--zap` to also delete its config and login item).

The app isn't notarized by Apple. The cask clears the download quarantine flag
for you, so it opens without a warning.

### Download (no Rust needed, no admin rights)

Grab the file for your system from the project's **Releases** page:

| System | File | How to run |
| --- | --- | --- |
| Windows | `unbutton-<version>-windows-x86_64.zip` | Unzip anywhere you own (for example `%LOCALAPPDATA%\unbutton`), double-click `unbutton-tray.exe` |
| macOS | `unbutton-<version>-macos-<arch>.zip` | Unzip, drag `Unbutton.app` to Applications (or anywhere), double-click it |
| Linux | `unbutton-<version>-linux-x86_64.tar.gz` | Extract, run `./unbutton-tray --detach` |

Nothing is installed system-wide. Windows may show a SmartScreen warning
because the app isn't code-signed: click "More info", then "Run anyway". On
macOS, the first time, right-click `Unbutton.app` → Open → Open.

Then click the tray icon and tick **Start at login**. It remembers the app's
location, so don't move the file afterwards (if you do, untick and tick again).

### Build it yourself

```sh
cargo install --path .                 # unbutton and unbutton-tray into ~/.cargo/bin
unbutton-tray --detach                 # start in the background (macOS, Linux)
scripts/make-app.sh                    # macOS only: builds dist/Unbutton.app
```

`unbutton-tray --detach` returns the prompt and keeps running after the
terminal is closed. Without the flag it stays in the foreground and prints its
status lines, which helps when troubleshooting.

Releases are built by GitHub Actions: pushing a tag like `v0.1.0` builds the
files above for every system, attaches them to a release and updates the
Homebrew cask in `tamashy/homebrew-tap`. The last step needs a repository
secret `HOMEBREW_TAP_TOKEN`: a fine-grained personal access token with
"Contents: Read and write" on `tamashy/homebrew-tap` only.

## Tray app and hotkeys

Run `unbutton-tray`. It puts an icon in the menu bar (macOS), the
notification area (Windows) or the system tray (Linux). Its menu shows:

- the monitor it controls, or the result of the last switch
- one item per input, with its hotkey
- **Brightness**, **Volume** and **Screen** submenus: step up or down, jump to
  0 / 25 / 50 / 75 / 100 %, mute, turn the screen off or wake it
- **Start at login**: launch it automatically from now on
- **Edit config…**: creates the config file if needed and opens it
- **Reload config**: apply hotkey changes (other settings apply on the next switch)
- **Quit**

Default hotkeys, the same on every OS:

| Hotkey | Input |
| --- | --- |
| Ctrl+Alt+1 (⌃⌥1) | USB-C |
| Ctrl+Alt+2 (⌃⌥2) | HDMI-1 |
| Ctrl+Alt+3 (⌃⌥3) | HDMI-2 |
| Ctrl+Alt+4 (⌃⌥4) | DisplayPort |

Brightness, volume and mute have hotkeys too. Each press moves 10 %
(`step` in the config changes that):

| Hotkey | Action |
| --- | --- |
| Ctrl+Alt+= / Ctrl+Alt+- | brightness up / down |
| Ctrl+Alt+Shift+= / Ctrl+Alt+Shift+- | volume up / down |
| Ctrl+Alt+0 | mute / unmute |

Turning the screen off has no default hotkey; bind `screen-off` and `screen-on`
if you want one. Change any of these in the `[hotkeys]` section of the config.
The menu follows the order of that section. If you press a key several times
while the monitor is busy, the presses are merged into one bigger step. On macOS the hotkeys need no Accessibility permission.
Started from a terminal, the tray app also prints its status lines there.

## Command-line usage

```sh
unbutton list              # monitors and their current input
unbutton inputs            # inputs this monitor says it supports
unbutton get               # current input
unbutton set hdmi1         # switch
unbutton set dp1
unbutton set usbc
unbutton set 0x1b          # raw value, for codes without a name
unbutton -d 2 set hdmi2    # second monitor from `list`
unbutton -d dell set dp1   # monitor whose name contains "dell"
```

### Brightness, volume, power

```sh
unbutton brightness        # show it
unbutton brightness 60     # set 60 %
unbutton brightness +10    # step up (also -10)
unbutton volume 25         # speaker volume, same arguments
unbutton mute              # toggle; `mute on` / `mute off` to be explicit
unbutton power standby     # screen off, monitor keeps listening
unbutton power on          # wake it
unbutton power off         # full power-off: some monitors then ignore
                           # everything except their own button
```

These use the standard DDC/CI commands on every platform, so they do not need
the LG route described below. Volume only does something on monitors with
speakers or a headphone jack. Some monitors do not answer DDC/CI while in
standby, so `power on` may not wake them: use the monitor's button or the
input signal then.

Built-in names (standard method): `dp1`=0x0f, `dp2`=0x10, `hdmi1`=0x11, `hdmi2`=0x12,
`usbc`=0x1b, `vga1`/`vga2`, `dvi1`/`dvi2`. Dashes, underscores and case are
ignored, so `HDMI-1` works too.

## LG monitors

Many LG monitors ignore the standard input command. They switch through LG's
own feature `0xf4`, using LG codes, and only accept it from host address `0x50`
instead of the usual `0x51`. LG mode does that, and `auto` (the default) turns
it on for any monitor whose EDID says LG or whose name contains "LG".

| Input | Standard (`0x60`) | LG (`0xf4`) |
| --- | --- | --- |
| DisplayPort | `0x0f` | `0xd0` |
| USB-C | `0x1b` (varies) | `0xd1` |
| HDMI-1 | `0x11` | `0x90` |
| HDMI-2 | `0x12` | `0x91` |

Force a method with `--method standard|lg|auto`, or `method = "..."` in the
config. Some newer LG models do accept the standard method.

LG monitors usually report the current input as 0, so `get` shows "unknown".

Platform support for LG mode:

- **macOS** (Apple Silicon and Intel): yes, via a patched `ddc-macos` in `vendor/`.
- **Linux**: yes, raw I2C via `/dev/i2c-*`.
- **Windows**: the Windows monitor API cannot send the host address LG needs, so
  unbutton goes through the graphics driver instead: **AMD** graphics (via AMD's
  driver, found automatically) and **NVIDIA** graphics (pick the `[nvapi]` entry
  from `list` with `-d nvapi`). Intel graphics are not supported yet. Without a
  supported driver, unbutton falls back to the Windows API, which works on some
  LG models only. The result line says which route was used.

### Windows troubleshooting

Run `unbutton.exe diagnose` and read the report: it shows your graphics, which
display is the laptop's own panel and which is the monitor, and what the AMD
driver sees. If switching does nothing, try in this order:

1. `unbutton.exe adl-vcp 10 38 --source 0x51` then `unbutton.exe vcp 10` and
   `unbutton.exe adl-vcp 10 37 --source 0x51` (AMD only). This changes the
   monitor's brightness by one step and back, so it is safe. If the value
   changes, the AMD route reaches the monitor.
2. Make sure the computer you are switching *to* is awake and on that input,
   then `unbutton.exe set usbc` (or `dp1`, `hdmi1`, `hdmi2`).

## USB-C and other vendor-specific codes

DisplayPort and HDMI codes are standard. USB-C isn't: Dell and many others use
`0x1b`, and some monitors map USB-C onto a DisplayPort code. To find yours:

1. Run `unbutton inputs` to see the codes the monitor advertises.
2. Try `set 0x1b`, then the codes from `inputs`.
3. Save the one that works in the config file.

## Config file

`unbutton config-path` prints the location:

- Linux: `~/.config/unbutton/config.toml`
- macOS: `~/Library/Application Support/unbutton/config.toml`
- Windows: `%APPDATA%\unbutton\config.toml`

```toml
# Default monitor when -d is not given (number from `list` or part of its name)
display = "LG"
# auto | standard | lg
method = "auto"

# Tray app hotkeys, input = "keys". Modifiers: ctrl, alt/option, shift,
# super/cmd. Keys: 0-9, A-Z, F1-F12. An empty string removes the hotkey.
[hotkeys]
usbc  = "ctrl+alt+1"
hdmi1 = "ctrl+alt+2"
hdmi2 = "ctrl+alt+3"
dp1   = "ctrl+alt+4"
# Actions use these defaults unless listed here; "" turns one off.
# brightness-up = "ctrl+alt+="    brightness-down = "ctrl+alt+-"
# volume-up = "ctrl+alt+shift+="  volume-down = "ctrl+alt+shift+-"
# mute = "ctrl+alt+0"             screen-off = ""    screen-on = ""

# Percent per brightness / volume hotkey press.
step = 10

# Your own names. Values are for the method in use:
# LG method: dp1 0xd0, usbc 0xd1, hdmi1 0x90, hdmi2 0x91
[inputs]
macbook = 0xd1   # USB-C on an LG
gaming  = 0x90   # HDMI-1 on an LG
work    = 0xd0   # DisplayPort on an LG
```

After that, `unbutton set macbook` works.

## Platform setup

**macOS**: nothing to install. Built-in displays have no DDC. Some USB-C
docks and HDMI adapters (and the HDMI port on some M1/M2 Macs) don't pass DDC
through. If `list` finds nothing, try another cable or port.

**Windows**: nothing to install. Uses the Monitor Configuration API.

**Linux**: needs the `i2c-dev` kernel module and access to `/dev/i2c-*`:

```sh
# build deps (Debian/Ubuntu)
sudo apt install pkg-config libudev-dev libgtk-3-dev libxdo-dev libayatana-appindicator3-dev
sudo modprobe i2c-dev
echo i2c-dev | sudo tee /etc/modules-load.d/i2c-dev.conf
sudo usermod -aG i2c $USER                  # then log out and back in
```

Global hotkeys on Linux work on X11 only. Under Wayland the tray menu
still works, and you can bind `unbutton set …` in your desktop's
keyboard settings.

**All platforms**: DDC/CI must be enabled in the monitor's on-screen menu
(it usually is by default).

## Hotkeys without the tray app

You can also bind the CLI to keys yourself, for example on Linux under Wayland:

- **macOS**: Shortcuts app → "Run Shell Script" → `unbutton set hdmi1`.
- **Windows**: a shortcut to `unbutton.exe set hdmi1` → Properties → Shortcut key.
- **Linux**: your desktop's custom keyboard shortcuts, or sway / i3 `bindsym`.

## Troubleshooting

- **`list` shows input `0x00` or nonsense**: some monitors (often LG) report
  the current input wrongly but still accept `set`. Try switching anyway.
- **Switch fails intermittently**: DDC is slow. The tool already retries 3
  times. Run it again if it still fails.
- **Nothing happens**: try the other method (`--method lg` or
  `--method standard`). Check that DDC/CI is on in the monitor's menu.
