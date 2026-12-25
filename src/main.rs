#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Pico — a tiny neumorphic Windows browser for local development.
//!
//! All logic lives in `app` (GUI shell) and the `pico_core` library
//! (static file server, localhost detector, history machine, typed
//! IPC, address parsing, state, log redaction, the Shield).
//!
//! Pico ships with NO embedded manifest. DPI awareness — the one
//! thing the manifest was for — is set at runtime in `dpi`
//! instead.

/// Hybrid-graphics driver hints, exported from the exe
/// image itself: a value of 1 asks the driver to run
/// this process on the discrete high-performance GPU.
/// They cover Pico's own process only — page rendering
/// happens in the WebView2 child process, which the
/// force-high-performance browser argument addresses
/// (see `core::media::PICO_BROWSER_ARGS`). The matching
/// `/EXPORT` link arguments live in build.rs; without
/// them the linker drops these statics and the driver
/// sees nothing.
#[cfg(windows)]
#[allow(non_upper_case_globals)]
#[used]
#[no_mangle]
pub static NvOptimusEnablement: u32 = 1;
#[cfg(windows)]
#[allow(non_upper_case_globals)]
#[used]
#[no_mangle]
pub static AmdPowerXpressRequestHighPerformance: u32 = 1;

mod app;
mod dlbackend;
mod downloads;
mod dpi;
mod log;
mod updater;
mod winhttp;

fn main() {
    // DPI awareness must be set before the EventLoop (and therefore
    // any window) exists. The outcome is logged from app::run() once
    // the log file is open.
    dpi::enable();
    app::run();
}
