//! The testable core of Pico. `app.rs` is wiring only: every
//! decision that can be made without a window lives here and is
//! covered by the integration suites in `tests/`.

/// The release version shown to the user. Every user-visible
/// string — the chrome badge, the start page, the log banner — shows exactly this. The pin test
/// below ties the two together — the display form must be the
/// Cargo version or a dotted prefix of it — so a Cargo bump
/// without a display bump (or the reverse) fails the suite.
pub const DISPLAY_VERSION: &str = "0.45.2";

/// Wall-clock unix milliseconds — the ONE shared clock helper
/// for the shell-side modules (the download manager and the
/// log). Callers that need a wider type cast the result.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    #[test]
    fn display_version_matches_cargo_version() {
        let cargo = env!("CARGO_PKG_VERSION");
        let display = super::DISPLAY_VERSION;
        assert!(
            cargo == display || cargo.starts_with(&format!("{display}.")),
            "DISPLAY_VERSION ({display}) must be the Cargo version ({cargo}) \
             or its dotted prefix (the name the user gives the release)"
        );
    }

    #[test]
    fn remaster_no_hardcoded_pico_version_in_shell_uas() {
        // Both shell User-Agent strings must derive from
        // DISPLAY_VERSION — a hardcoded `Pico/0.`
        // literal in either shell file is a drift
        // waiting to ship (the list-download UA already
        // shipped two releases stale once).
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for rel in ["src/winhttp.rs", "src/app.rs"] {
            let text = std::fs::read_to_string(root.join(rel))
                .unwrap_or_else(|e| panic!("read {rel}: {e}"));
            assert!(
                !text.contains("Pico/0."),
                "{rel} contains a hardcoded Pico/<version> literal; \
                 derive it from DISPLAY_VERSION instead"
            );
        }
    }
}

pub mod action;
pub mod addr;
pub mod answer;
pub mod assets;
pub mod bookmarkio;
pub mod ctxmenu;
pub mod detect;
pub mod diagnostics;
pub mod dlcmd;
pub mod dlcoord;
pub mod download;
pub mod fileopen;
pub mod filterpipe;
pub mod gpupref;
pub mod history;
pub mod icons;
pub mod install;
pub mod ipc;
pub mod layout;
pub mod lite;
// Public edition only: filter-list acquisition (canonical
// sources, cache, validation). The dev tree embeds its
// lists instead and has no such module.
pub mod lists;
pub mod media;
pub mod migrate;
pub mod navcmd;
pub mod navstore;
pub mod persist;
pub mod procfail;
pub mod qr;
pub mod redact;
pub mod server;
pub mod session;
pub mod sha256;
pub mod shield;
pub mod state;
pub mod stats;
pub mod tabcmd;
pub mod teleport;
pub mod themes;
pub mod update;
pub mod urlstate;
pub mod visibility;
