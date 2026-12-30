#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod acts;
mod admin_key;
mod alignment;
mod app;
mod badges;
mod batteries;
mod bin;
mod clips;
mod dock;
mod downloads;
mod drop;
mod editor;
mod game_note;
mod guard;
mod icons;
mod input;
mod install;
mod jobs;
mod key_task;
mod landing;
mod layout;
mod minimize;
mod overlay;
mod panel_leave;
mod pick;
mod private_store;
mod render;
mod restart;
mod reveal;
mod search;
mod share_layout;
mod signin;
mod state;
mod surface;
mod switch_order;
mod take;
mod ui;
mod uia;
mod unread;
mod update;
mod views;
mod win;
#[path = "../win_events.rs"]
mod win_events;
mod window_groups;

use desktop_bar_platform::{taskbar, util};
use std::time::{Duration, Instant};
use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows::Win32::UI::HiDpi::*;

const HELP: &str = "desktop-bar [option]
  (nothing)     start, or open the settings of the running copy
  --try         start beside the Windows taskbar: nothing is hidden, no keys are taken
  --quit        end the running copy
  --restore     bring the Windows taskbar back
  --install     copy to your programs, with a shortcut
  --uninstall   remove that copy
  --version";

/// How long to wait for Explorer where there is nothing else to do.
const PATIENCE: Duration = Duration::from_secs(2);

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).map_or("", |s| s.as_str());
    let first = arg(0);
    if first == key_task::ARG {
        if crate::key_task::manage(&args[1..]).is_err() {
            std::process::exit(1);
        }
        return;
    }
    if matches!(first, "--render" | "--help" | "-h" | "/?" | "--version") {
        // A program without a console can still write to the one it was started from.
        let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    // Commands that just talk to another instance need no theme or language setup.
    if !matches!(first, "" | "--try" | signin::ARG | restart::ARG | "--recover" | "--quit" | "--restore" | "--version" | "--desktop-bar-claude") {
        desktop_bar_core::i18n::set_language(util::system_look().language);
    }
    match first {
        "" | "--try" | signin::ARG => run(first, None),
        restart::ARG if args.len() == 1 => {
            if let Some(previous) = restart::accept() {
                run(first, Some(previous));
            } else {
                std::process::exit(1);
            }
        }
        "--render" => {
            if let Err(e) = render::run(&args[1..]) {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        "--recover" => guard::recover(),
        "--restore" => taskbar::restore(),
        "--quit" => {
            // Come back only when it is gone, so that whatever follows can start a new one.
            if let Some(pid) = win::call(win::Call::Quit) {
                guard::ended(pid, Duration::from_secs(10));
            }
        }
        "--install" => end(install::install()),
        "--uninstall" => end(install::uninstall()),
        "--desktop-bar-claude" => install::claude_line(),
        "--version" => println!("{} {}", desktop_bar_core::APP, env!("CARGO_PKG_VERSION")),
        "--help" | "-h" | "/?" => println!("{HELP}"),
        other => {
            eprintln!("unknown option: {other}\n{HELP}");
            std::process::exit(2);
        }
    }
}

fn end(result: windows::core::Result<()>) {
    if let Err(error) = result {
        install::failed(&error);
        std::process::exit(1);
    }
}

fn run(mode: &str, previous: Option<restart::Previous>) {
    let hands_off = std::env::var_os("DESKTOP_BAR_TEST").is_some();
    // An isolated restart test must never take over Explorer, global
    // shortcuts or the work area on the interactive desktop.
    let trial = mode == "--try" || (hands_off && mode == restart::ARG);
    let since = Instant::now();
    while !guard::alone() {
        // A sign-in notification after a manual start must never open Settings.
        if mode == signin::ARG || mode == restart::ARG {
            return;
        }
        // A newer download must not silently open the old copy's settings.
        if let Some(result) = install::offer_upgrade(mode, false) {
            return end(result);
        }
        // A running host acknowledges the request as soon as it queues it.
        // Only retry across the brief gap while a host starts or retires.
        if win::call(win::Call::Show).is_some() || since.elapsed() >= Duration::from_secs(5) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    // The downloaded program can be newer than the sign-in copy even
    // when there is no running host. We own the instance mutex here.
    if let Some(result) = install::offer_upgrade(mode, true) {
        return end(result);
    }
    let var = |k: &str| std::env::var(k).ok();
    let screens = var("DESKTOP_BAR_SCREEN").map_or(0, |s| s.split(',').filter_map(|n| n.trim().parse::<u32>().ok()).filter(|n| *n < 32).fold(0, |bits, n| bits | 1 << n));
    let how = app::Run { trial, hands_off, screens };
    // A previous crash can leave Explorer hidden.
    if !trial && taskbar::hidden() {
        taskbar::give_back(PATIENCE);
    }
    match std::panic::catch_unwind(|| app::start(how, previous)) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            if !trial {
                taskbar::give_back(PATIENCE);
            }
            install::failed(&e);
            std::process::exit(1);
        }
        Err(_) => {
            if !trial {
                taskbar::give_back(PATIENCE);
            }
            std::process::exit(guard::PANIC as i32);
        }
    }
}
