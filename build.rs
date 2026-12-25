//! The one job of this build script: export the
//! hybrid-graphics driver hints (`NvOptimusEnablement`,
//! `AmdPowerXpressRequestHighPerformance`, defined in
//! src/main.rs) from the Pico exe image. The graphics
//! driver reads them from the exe's export table; a
//! plain public static is dropped by the linker, so the
//! `/EXPORT` arguments root them. Bins only — examples
//! and tests do not define the statics and must not be
//! asked to export them. No manifest is embedded; the
//! icon-only resource still comes from
//! .cargo/config.toml.

fn main() {
    // Gate on TARGET, not cfg!: this script runs on the
    // build host, which is not the target when
    // cross-building for Windows.
    let target = std::env::var("TARGET").unwrap_or_default();
    if target.contains("windows-msvc") {
        println!("cargo:rustc-link-arg-bins=/EXPORT:NvOptimusEnablement,DATA");
        println!("cargo:rustc-link-arg-bins=/EXPORT:AmdPowerXpressRequestHighPerformance,DATA");
    }
}
