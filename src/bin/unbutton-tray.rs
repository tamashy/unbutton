//! `unbutton-tray`: runs in the background with a tray / menu bar icon
//! and global hotkeys that switch the monitor's input.
//!
//! The UI (tray, menu, hotkeys) lives on the main thread, as macOS requires.
//! DDC/CI calls are slow (100+ ms), so they run on a worker thread and report
//! back through the event loop.

// No console window on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc;

use anyhow::{Context, Result};
use auto_launch::AutoLaunch;
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use unbutton::*;
use tao::event::{Event, StartCause};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

const APP_NAME: &str = "unbutton";
const ID_EDIT: &str = "edit-config";
const ID_RELOAD: &str = "reload-config";
const ID_AUTOSTART: &str = "autostart";
const ID_QUIT: &str = "quit";
const INPUT_PREFIX: &str = "input:";

enum UserEvent {
    Menu(MenuEvent),
    HotKey(GlobalHotKeyEvent),
    /// Result line from the worker, shown in the menu and tooltip.
    Status(String),
}

enum Job {
    /// Find the monitor and report which one will be controlled.
    Probe,
    Switch(String),
}

const USAGE: &str = "unbutton-tray: tray / menu bar app that switches the monitor input with hotkeys

Usage: unbutton-tray [--detach]

  --detach   Start in the background and return to the prompt (macOS, Linux).
             Windows needs no flag: the app never opens a console window.
  --help     Show this help";

/// Relaunch ourselves as a background process that outlives the terminal.
#[cfg(unix)]
fn detach() -> Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe().context("cannot find own path")?;
    // New process group: closing the terminal won't send it SIGHUP.
    let child = Command::new(exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .context("cannot start background process")?;
    println!("unbutton-tray started in the background (pid {})", child.id());
    Ok(())
}

#[cfg(not(unix))]
fn detach() -> Result<()> {
    // Windows builds are GUI-subsystem programs and never hold a console.
    Ok(())
}

fn main() {
    let mut detach_requested = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--detach" | "-d" => detach_requested = true,
            "--help" | "-h" => {
                println!("{USAGE}");
                return;
            }
            other => {
                eprintln!("unbutton-tray: unknown option '{other}'\n\n{USAGE}");
                std::process::exit(2);
            }
        }
    }
    if detach_requested && cfg!(unix) {
        if let Err(e) = detach() {
            eprintln!("unbutton-tray: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    if let Err(e) = run() {
        eprintln!("unbutton-tray: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();

    // Menu bar only: no Dock icon, no app switcher entry.
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }

    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e| {
        let _ = proxy.send_event(UserEvent::Menu(e));
    })));
    let proxy = event_loop.create_proxy();
    GlobalHotKeyEvent::set_event_handler(Some(move |e| {
        let _ = proxy.send_event(UserEvent::HotKey(e));
    }));

    let jobs = spawn_worker(event_loop.create_proxy());
    let hotkey_manager = GlobalHotKeyManager::new().context("cannot set up global hotkeys")?;
    let autostart = autostart();

    let mut app = App {
        tray: None,
        ui: None,
        hotkey_manager,
        hotkeys: Vec::new(),
        hotkey_inputs: HashMap::new(),
        autostart,
        jobs,
    };

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            // The tray must be created once the loop is running (macOS requirement).
            Event::NewEvents(StartCause::Init) => app.start(),
            Event::UserEvent(UserEvent::Menu(e)) => {
                if app.on_menu(&e.id.0) {
                    app.tray.take();
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(UserEvent::HotKey(e)) if e.state == HotKeyState::Pressed => {
                if let Some(input) = app.hotkey_inputs.get(&e.id).cloned() {
                    app.switch(input);
                }
            }
            Event::UserEvent(UserEvent::Status(s)) => app.set_status(&s),
            _ => {}
        }
    })
}

/// Worker thread that owns all DDC/CI access. Monitors are enumerated per
/// job so unplugging or switching cables is handled without a restart.
fn spawn_worker(proxy: EventLoopProxy<UserEvent>) -> mpsc::Sender<Job> {
    let (tx, rx) = mpsc::channel::<Job>();
    std::thread::spawn(move || {
        while let Ok(mut job) = rx.recv() {
            // Several hotkey presses while busy: only the last one matters.
            while let Ok(next) = rx.try_recv() {
                job = next;
            }
            let status = match run_job(job) {
                Ok(s) => s,
                Err(e) => format!("Error: {e:#}"),
            };
            if proxy.send_event(UserEvent::Status(status)).is_err() {
                break; // event loop gone
            }
        }
    });
    tx
}

fn run_job(job: Job) -> Result<String> {
    // Read the config on every job so display/method/inputs edits apply at once.
    let config = load_config(None)?;
    let requested = config.method.unwrap_or_default();
    let selector = config.display.as_deref();
    match job {
        Job::Probe => {
            let d = select(enumerate()?, selector)?;
            let method = effective_method(requested, &d);
            Ok(format!("Monitor: {} ({method:?} method)", display_label(&d)))
        }
        Job::Switch(input) => switch(&config, selector, requested, &input).map(|s| {
            // Keep the status short: "LG HDR 4K [macos]: switched to ..." -> "Switched to ...".
            match s.split_once(": switched to ") {
                Some((_, rest)) => format!("Switched to {}", rest),
                None => s,
            }
        }),
    }
}

struct Ui {
    status: MenuItem,
    autostart: CheckMenuItem,
}

struct App {
    tray: Option<TrayIcon>,
    ui: Option<Ui>,
    hotkey_manager: GlobalHotKeyManager,
    hotkeys: Vec<HotKey>,
    hotkey_inputs: HashMap<u32, String>,
    autostart: Option<AutoLaunch>,
    jobs: mpsc::Sender<Job>,
}

impl App {
    fn start(&mut self) {
        let builder = TrayIconBuilder::new().with_tooltip(APP_NAME);
        // On macOS a template icon is tinted by the system for light/dark menu bars.
        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_templated(make_icon());
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(make_icon());
        let tray = builder.build();
        match tray {
            Ok(t) => self.tray = Some(t),
            Err(e) => eprintln!("cannot create tray icon: {e}"),
        }
        self.reload();
    }

    /// (Re)read the config, register hotkeys and rebuild the menu.
    fn reload(&mut self) {
        let (config, mut problems) = match load_config(None) {
            Ok(c) => (c, Vec::new()),
            Err(e) => (Config::default(), vec![format!("Config error: {e:#}")]),
        };

        let _ = self.hotkey_manager.unregister_all(&self.hotkeys);
        self.hotkeys.clear();
        self.hotkey_inputs.clear();

        let menu = Menu::new();
        let status = MenuItem::new("Looking for monitor…", false, None);
        let _ = menu.append(&status);
        let _ = menu.append(&PredefinedMenuItem::separator());

        for (input, keys) in config.hotkeys() {
            let mut shortcut = None;
            if !keys.trim().is_empty() {
                match keys.parse::<HotKey>() {
                    Ok(hk) => match self.hotkey_manager.register(hk) {
                        Ok(()) => {
                            self.hotkeys.push(hk);
                            self.hotkey_inputs.insert(hk.id(), input.clone());
                            shortcut = Some(keys.clone());
                        }
                        Err(e) => problems.push(format!("Hotkey {keys} unavailable: {e}")),
                    },
                    Err(e) => problems.push(format!("Bad hotkey '{keys}': {e}")),
                }
            }
            // Show the shortcut in the label rather than as a menu accelerator,
            // so it reads the same on every platform.
            let label = match shortcut {
                Some(k) => format!("{}\t{}", pretty_name(&input), pretty_keys(&k)),
                None => pretty_name(&input),
            };
            let item = MenuItem::with_id(format!("{INPUT_PREFIX}{input}"), label, true, None);
            let _ = menu.append(&item);
        }

        let _ = menu.append(&PredefinedMenuItem::separator());
        let autostart_on = self.autostart.as_ref().and_then(|a| a.is_enabled().ok()).unwrap_or(false);
        let autostart = CheckMenuItem::with_id(
            ID_AUTOSTART,
            "Start at login",
            self.autostart.is_some(),
            autostart_on,
            None,
        );
        let _ = menu.append(&autostart);
        let _ = menu.append(&MenuItem::with_id(ID_EDIT, "Edit config…", true, None));
        let _ = menu.append(&MenuItem::with_id(ID_RELOAD, "Reload config", true, None));
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&MenuItem::with_id(ID_QUIT, "Quit", true, None));

        if let Some(tray) = &self.tray {
            tray.set_menu(Some(Box::new(menu)));
        }
        self.ui = Some(Ui { status, autostart });

        if problems.is_empty() {
            let _ = self.jobs.send(Job::Probe);
        } else {
            self.set_status(&problems.join("; "));
        }
    }

    fn switch(&mut self, input: String) {
        self.set_status(&format!("Switching to {}…", pretty_name(&input)));
        let _ = self.jobs.send(Job::Switch(input));
    }

    fn set_status(&self, text: &str) {
        // Visible when started from a terminal; handy for troubleshooting.
        eprintln!("{text}");
        // Menus get unwieldy with long lines; the tooltip has the full text.
        let short: String = if text.chars().count() > 80 {
            text.chars().take(79).chain(['…']).collect()
        } else {
            text.to_string()
        };
        if let Some(ui) = &self.ui {
            ui.status.set_text(&short);
        }
        if let Some(tray) = &self.tray {
            let _ = tray.set_tooltip(Some(format!("{APP_NAME}\n{text}")));
        }
    }

    /// Handle a menu click. Returns true to quit.
    fn on_menu(&mut self, id: &str) -> bool {
        if let Some(input) = id.strip_prefix(INPUT_PREFIX) {
            self.switch(input.to_string());
            return false;
        }
        match id {
            ID_QUIT => return true,
            ID_RELOAD => self.reload(),
            ID_EDIT => {
                if let Err(e) = open_config() {
                    self.set_status(&format!("Error: {e:#}"));
                }
            }
            ID_AUTOSTART => {
                if let (Some(a), Some(ui)) = (&self.autostart, &self.ui) {
                    let want = !a.is_enabled().unwrap_or(false);
                    let result = if want { a.enable() } else { a.disable() };
                    match result {
                        Ok(()) => ui.autostart.set_checked(want),
                        Err(e) => {
                            ui.autostart.set_checked(!want);
                            self.set_status(&format!("Error: cannot change start at login: {e}"));
                        }
                    }
                }
            }
            _ => {}
        }
        false
    }
}

/// "ctrl+alt+1" -> "⌃⌥1" on macOS, "Ctrl+Alt+1" elsewhere.
fn pretty_keys(keys: &str) -> String {
    let parts = keys.split('+').map(str::trim).map(|p| {
        let lower = p.to_ascii_lowercase();
        if cfg!(target_os = "macos") {
            match lower.as_str() {
                "ctrl" | "control" => "⌃".into(),
                "alt" | "option" => "⌥".into(),
                "shift" => "⇧".into(),
                "cmd" | "command" | "super" | "meta" => "⌘".into(),
                _ => p.to_uppercase(),
            }
        } else {
            match lower.as_str() {
                "ctrl" | "control" => "Ctrl".into(),
                "alt" | "option" => "Alt".into(),
                "shift" => "Shift".into(),
                "cmd" | "command" | "super" | "meta" => "Super".into(),
                _ => p.to_uppercase(),
            }
        }
    });
    let sep = if cfg!(target_os = "macos") { "" } else { "+" };
    parts.collect::<Vec<String>>().join(sep)
}

fn autostart() -> Option<AutoLaunch> {
    let exe = std::env::current_exe().ok()?;
    let mut builder = auto_launch::AutoLaunchBuilder::new();
    builder.set_app_name(APP_NAME).set_app_path(exe.to_str()?);
    // Per-user only: the default tries the machine-wide registry key first,
    // which needs admin rights.
    #[cfg(windows)]
    builder.set_windows_enable_mode(auto_launch::WindowsEnableMode::CurrentUser);
    builder.build().ok()
}

/// Create the config from the template if needed, then open it in an editor.
fn open_config() -> Result<()> {
    let path: PathBuf = default_config_path().context("no config directory on this system")?;
    if !path.exists() {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, CONFIG_TEMPLATE)?;
    }
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg("-t"); // default text editor
        c
    };
    #[cfg(windows)]
    let mut cmd = std::process::Command::new("notepad.exe");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(&path)
        .spawn()
        .with_context(|| format!("cannot open {}", path.display()))?;
    Ok(())
}

/// Draw the tray icon: a monitor with a two-way arrow.
/// macOS gets a black template image (the system tints it for light/dark);
/// other platforms get a blue icon that shows on light and dark taskbars.
fn make_icon() -> Icon {
    const N: usize = 32;
    let color: [u8; 3] = if cfg!(target_os = "macos") { [0, 0, 0] } else { [0x3B, 0x82, 0xF6] };
    let mut px = vec![0u8; N * N * 4];
    let mut put = |x: usize, y: usize| {
        let i = (y * N + x) * 4;
        px[i..i + 3].copy_from_slice(&color);
        px[i + 3] = 255;
    };
    for y in 3..23 {
        for x in 2..30 {
            let border = y < 5 || y >= 21 || x < 4 || x >= 28;
            if border {
                put(x, y);
            }
        }
    }
    // Stand.
    for y in 23..26 {
        for x in 14..18 {
            put(x, y);
        }
    }
    for y in 26..28 {
        for x in 9..23 {
            put(x, y);
        }
    }
    // Two-way arrow across the screen.
    for y in 12..14 {
        for x in 9..23 {
            put(x, y);
        }
    }
    for d in 0..4 {
        for y in (12 - d)..(14 + d) {
            put(8 + d, y);
            put(23 - d, y);
        }
    }
    Icon::from_rgba(px, N as u32, N as u32).expect("valid icon")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_builds() {
        make_icon();
    }

    #[test]
    fn keys_are_prettified() {
        let s = pretty_keys("ctrl+alt+1");
        if cfg!(target_os = "macos") {
            assert_eq!(s, "⌃⌥1");
        } else {
            assert_eq!(s, "Ctrl+Alt+1");
        }
    }
}
