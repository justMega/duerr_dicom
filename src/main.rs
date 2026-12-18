#![allow(unused)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::Write;
use std::process::{Command, Stdio};
use serde::{Deserialize, Serialize};
use serde_json::{Result, Value};
use std::env;
use std::env::current_dir;
use std::fs;
use tao::{
    event::Event,
    event_loop::{ControlFlow, EventLoopBuilder},
};
use tray_icon::{
    menu::{AboutMetadata, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    TrayIconBuilder, TrayIconEvent,
};
use std::thread;
use std::time::Duration;

#[derive(Serialize, Deserialize)]
struct Settings {
    input_folder: String,
    output_folder: String,
}

enum UserEvent {
    TrayIconEvent(tray_icon::TrayIconEvent),
    MenuEvent(tray_icon::menu::MenuEvent),
    RunPython,
}

const LOG_FILE: &str = "app.log";
const OLD_LOG_FILE: &str = "app.old.log";
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

fn open_log() -> Option<fs::File> {
    fs::OpenOptions::new().create(true).append(true).open(LOG_FILE).ok()
}

/// Appends a timestamped line to app.log (in the project folder).
fn log(msg: &str) {
    let line = format!("{} {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), msg);
    println!("{line}");
    if let Some(mut f) = open_log() {
        let _ = writeln!(f, "{line}");
    }
}

/// Keeps the log from growing forever: once it passes 5 MB it becomes app.old.log.
fn rotate_log() {
    if fs::metadata(LOG_FILE).map(|m| m.len() > MAX_LOG_BYTES).unwrap_or(false) {
        let _ = fs::rename(LOG_FILE, OLD_LOG_FILE);
    }
}

fn load_icon(path: &std::path::Path) -> tray_icon::Icon {
    let (icon_rgba, icon_width, icon_height) = {
        let image = image::open(path)
            .expect("Failed to open icon path")
            .into_rgba8();
        let (width, height) = image.dimensions();
        let rgba = image.into_raw();
        (rgba, width, height)
    };
    tray_icon::Icon::from_rgba(icon_rgba, icon_width, icon_height).expect("Failed to open icon")
}

fn run_python() {
    let python = if cfg!(target_os = "windows") {
        "pythonw"
    } else {
        "python3"
    };

    log("PACS send: starting");
    let mut cmd = Command::new(python);
    cmd.arg("-u")
        .arg("src/main.py")
        .env("PYTHONIOENCODING", "utf-8:replace");
    // Everything the Python script prints, including error tracebacks, goes into the log.
    if let (Some(out), Some(err)) = (open_log(), open_log()) {
        cmd.stdout(Stdio::from(out)).stderr(Stdio::from(err));
    }

    match cmd.status() {
        Ok(status) if status.success() => {
            log("PACS send: finished OK");
        }
        Ok(status) => {
            log(&format!("PACS send: FAILED, script exited with {}", status));
        }
        Err(e) => {
            log(&format!("PACS send: FAILED, could not start Python ({}): {}", python, e));
        }
    }
}

/// Finds the project folder (the one containing settings.json), starting from the
/// exe's location and walking up, so the app works no matter where it is launched from.
fn set_project_dir() {
    let mut candidates = Vec::new();
    if let Ok(exe) = env::current_exe() {
        candidates.extend(exe.ancestors().skip(1).map(|p| p.to_path_buf()));
    }
    if let Ok(cwd) = env::current_dir() {
        candidates.extend(cwd.ancestors().map(|p| p.to_path_buf()));
    }
    if let Some(dir) = candidates.iter().find(|d| d.join("settings.json").is_file()) {
        let _ = env::set_current_dir(dir);
    }
}

fn main() {
    set_project_dir();
    rotate_log();
    std::panic::set_hook(Box::new(|info| {
        log(&format!("APP CRASHED: {info}"));
    }));
    log(&format!(
        "App started (folder: {})",
        env::current_dir().map(|d| d.display().to_string()).unwrap_or_default()
    ));

    // Loads the tray icon
    let current_directory = env::current_dir().expect("error finding current directory");
    println!("curr {}", current_directory.clone().display());
    let mut icon_path = current_directory.clone();
    icon_path.push("assets");
    icon_path.push("icon.png");
    println!("icon {}", icon_path.clone().display());

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();

    // set a tray event handler that forwards the event and wakes up the event loop
    let proxy = event_loop.create_proxy();
    TrayIconEvent::set_event_handler(Some(move |event| {
        proxy.send_event(UserEvent::TrayIconEvent(event));
    }));

    let proxy = event_loop.create_proxy();
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_secs(3600)); // Run every hour

            if proxy.send_event(UserEvent::RunPython).is_err() {
                // Event loop has exited
                break;
            }
        }
    });

    // set a menu event handler that forwards the event and wakes up the event loop
    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(move |event| {
        proxy.send_event(UserEvent::MenuEvent(event));
    }));

    // Make the tray menu 
    let tray_menu = Menu::new();
    let quit_entry = MenuItem::new("Quit", true, None);
    let run_pacs_send_entry = MenuItem::new("Run PACS send", true, None);
    tray_menu.append_items(&[
        &run_pacs_send_entry,
        &quit_entry,
    ]);

    let mut tray_icon = None;

    let menu_channel = MenuEvent::receiver();
    let tray_channel = TrayIconEvent::receiver();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::NewEvents(tao::event::StartCause::Init) => {
                let icon = load_icon(std::path::Path::new(icon_path.to_str().unwrap()));

                // We create the icon once the event loop is actually running
                // to prevent issues like https://github.com/tauri-apps/tray-icon/issues/90
                tray_icon = Some(
                    TrayIconBuilder::new()
                        .with_menu(Box::new(tray_menu.clone()))
                        .with_tooltip("tao - awesome windowing lib")
                        .with_icon(icon)
                        .build()
                        .unwrap(),
                );

                // We have to request a redraw here to have the icon actually show up.
                // Tao only exposes a redraw method on the Window so we use core-foundation directly.
                #[cfg(target_os = "macos")]
                unsafe {
                    use core_foundation::runloop::{CFRunLoopGetMain, CFRunLoopWakeUp};

                    let rl = CFRunLoopGetMain();
                    CFRunLoopWakeUp(rl);
                }
            }

            Event::UserEvent(UserEvent::TrayIconEvent(event)) => {
                println!("{event:?}");
            }
            Event::UserEvent(UserEvent::RunPython) => {
                run_python();
            }

            Event::UserEvent(UserEvent::MenuEvent(event)) => {
                println!("{event:?}");

                if event.id == quit_entry.id() {
                    log("App closed from tray menu");
                    tray_icon.take();
                    *control_flow = ControlFlow::Exit;
                } else if event.id == run_pacs_send_entry.id() {
                    println!("runnn pacs send");
                    run_python();
                }
            }

            _ => {}
        }
    })
}
