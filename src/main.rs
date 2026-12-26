#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::process::ExitCode;

use pico_programmer::cli::{CliAction, run_from_args};

#[cfg(all(windows, not(debug_assertions)))]
fn attach_parent_console_if_cli() {
    if std::env::args_os().len() > 1 {
        unsafe {
            use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
            use windows_sys::Win32::System::Console::{
                ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE,
                STD_OUTPUT_HANDLE,
            };
            let out_h = GetStdHandle(STD_OUTPUT_HANDLE);
            let err_h = GetStdHandle(STD_ERROR_HANDLE);
            let has_out = !out_h.is_null() && out_h != INVALID_HANDLE_VALUE;
            let has_err = !err_h.is_null() && err_h != INVALID_HANDLE_VALUE;
            // Only attach when neither stdout nor stderr is already redirected (e.g. > file / pipe).
            if !has_out && !has_err {
                AttachConsole(ATTACH_PARENT_PROCESS);
            }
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
