#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::process::ExitCode;

use pico_programmer::cli::{CliAction, run_from_args};

#[cfg(all(windows, not(debug_assertions)))]
fn attach_parent_console_if_cli() {
    if std::env::args_os().len() > 1 {
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
    }
}

#[cfg(not(all(windows, not(debug_assertions))))]
fn attach_parent_console_if_cli() {}

fn main() -> ExitCode {
    attach_parent_console_if_cli();
    match run_from_args() {
        CliAction::LaunchGui { mock } => match pico_programmer::gui::run(mock) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("GUI error: {err}");
                ExitCode::FAILURE
            }
        },
        CliAction::Exit(code) => code,
    }
}
