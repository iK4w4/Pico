//! Where this copy lives, and what that forbids.
//!
//! Pico's data home is the same for every copy —
//! `%LOCALAPPDATA%\Pico`, resolved by
//! [`super::state::resolve_pico_home`] — and nothing is
//! written beside the exe in normal use. The one portable
//! exception is the self-update swap: staging files and
//! the previous-exe backup sit beside `Pico.exe` while an
//! install or rollback runs.
//!
//! A copy WinGet installed (portable packages land in
//! `%LOCALAPPDATA%\Microsoft\WinGet\Packages\<id>_...`
//! for user scope, `%ProgramFiles%\WinGet\Packages\...`
//! for machine scope) or a copy placed in Program Files
//! must never do that: WinGet owns its folder, replaces
//! the exe on upgrade, and removes the folder on
//! uninstall, and Program Files is not this app's folder
//! to manage. Those copies are *managed*: update checks
//! stay available, but Pico never downloads, stages,
//! swaps, rolls back, or deletes anything beside the
//! exe. The upgrade command below does the replacing.
//!
//! Classification is pure string work over the exe path
//! (both separators, any case), so it is testable on any
//! platform and cannot be fooled by a look-alike folder
//! name: components must match whole.

use std::path::Path;

/// The exact command a managed copy tells the user to
/// run instead of installing an update itself.
pub const WINGET_UPGRADE_COMMAND: &str = "winget upgrade --id iK4w4.Pico --exact";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallKind {
    /// Plain portable copy (Downloads, Desktop, any
    /// folder the user chose): self-update on.
    Portable,
    /// Installed by WinGet into its Packages folder
    /// (or a custom portable root, where the package
    /// folder WinGet creates still names it).
    WinGet,
    /// In Program Files (or Program Files (x86)) by
    /// some other route: not writable in normal use,
    /// and not this app's folder to manage.
    Installed,
}

impl InstallKind {
    /// Managed copies never replace their own exe and
    /// never write beside it.
    pub fn managed(self) -> bool {
        self != InstallKind::Portable
    }

    /// The diagnostics word for this kind: portable or
    /// managed, never a path.
    pub fn label(self) -> &'static str {
        if self.managed() {
            "managed"
        } else {
            "portable"
        }
    }
}

/// Classify an exe path. Pure: whole path components,
/// case-insensitive, either separator, trailing
/// separators and `.` components ignored, the verbatim
/// `\\?\` prefix ignored. A folder merely *named like*
/// a managed one (`Program Files Backup`,
/// `WinGet\PackagesEvil`) does not match.
pub fn classify_path(path: &str) -> InstallKind {
    let parts: Vec<String> = path
        .trim()
        .strip_prefix(r"\\?\")
        .unwrap_or(path.trim())
        .split(['\\', '/'])
        .filter(|p| !p.is_empty() && *p != ".")
        .map(|p| p.to_ascii_lowercase())
        .collect();
    let has_pair = |a: &str, b: &str| parts.windows(2).any(|w| w[0] == a && w[1] == b);
    // User scope: ...\Microsoft\WinGet\Packages\<id>_...
    // Machine scope: ...\WinGet\Packages\<id>_...
    // A custom portable root still ends in the package
    // folder WinGet creates, named
    // <PackageIdentifier>_Microsoft.Winget...
    if has_pair("winget", "packages")
        || parts
            .iter()
            .any(|p| p.starts_with("ik4w4.pico_") && p.contains("winget"))
    {
        return InstallKind::WinGet;
    }
    if parts
        .iter()
        .any(|p| p == "program files" || p == "program files (x86)")
    {
        return InstallKind::Installed;
    }
    InstallKind::Portable
}

pub fn classify_exe(exe: &Path) -> InstallKind {
    classify_path(&exe.to_string_lossy())
}

/// This process's install kind, resolved once from the
/// running exe's path. The path cannot change under a
/// running process, so the answer is cached. A copy
/// whose own path cannot be resolved classifies
/// portable here; the update paths resolve the exe
/// themselves and refuse when they cannot, so this
/// fallback never authorizes a swap.
pub fn current_kind() -> InstallKind {
    static KIND: std::sync::OnceLock<InstallKind> = std::sync::OnceLock::new();
    *KIND.get_or_init(|| {
        std::env::current_exe()
            .map(|exe| classify_exe(&exe))
            .unwrap_or(InstallKind::Portable)
    })
}

/// Why this copy must not replace its own exe, or
/// `None` for a portable copy. Check-only updates stay
/// available either way; the message is the whole
/// Install action for a managed copy.
pub fn self_update_block_reason(exe: &Path) -> Option<String> {
    match classify_exe(exe) {
        InstallKind::Portable => None,
        InstallKind::WinGet => Some(format!(
            "This copy was installed with WinGet, so Pico will not replace itself. Close Pico, then run: {WINGET_UPGRADE_COMMAND}"
        )),
        InstallKind::Installed => Some(format!(
            "This copy is in Program Files, so Pico will not replace itself. Close Pico, then run: {WINGET_UPGRADE_COMMAND} — or download the newer version from the release page."
        )),
    }
}

/// The block reason for this process's own exe, when
/// it is managed. The UI surface: the dialog shows
/// this instead of an Install action.
pub fn current_block_reason() -> Option<String> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| self_update_block_reason(&exe))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winget_user_and_machine_paths_are_managed() {
        for path in [
            r"C:\Users\me\AppData\Local\Microsoft\WinGet\Packages\iK4w4.Pico_Microsoft.Winget.Source_8wekyb3d8bbwe\Pico.exe",
            r"C:\Program Files\WinGet\Packages\iK4w4.Pico_Microsoft.Winget.Source_8wekyb3d8bbwe\Pico.exe",
            r"C:\Program Files (x86)\WinGet\Packages\iK4w4.Pico_x\Pico.exe",
            // Directly in the Packages folder, no package subfolder.
            r"C:\Users\me\AppData\Local\Microsoft\WinGet\Packages\Pico.exe",
            // Custom portable root: the package folder name still marks it.
            r"D:\Tools\iK4w4.Pico_Microsoft.Winget.Source_8wekyb3d8bbwe\Pico.exe",
            // Case, separator, verbatim-prefix and trailing variants.
            "c:/users/me/appdata/local/microsoft/winget/packages/x/Pico.exe",
            r"C:\USERS\ME\APPDATA\LOCAL\MICROSOFT\WINGET\PACKAGES\X\PICO.EXE",
            r"\\?\C:\Users\me\AppData\Local\Microsoft\WinGet\Packages\x\Pico.exe",
            r"C:\\Users\me\\Microsoft\WinGet\\Packages\x\Pico.exe",
            r"C:\Users\me\AppData\Local\Microsoft\WinGet\Packages\x\",
            "C:/Program Files/WinGet/Packages/x/Pico.exe",
        ] {
            assert_eq!(classify_path(path), InstallKind::WinGet, "{path}");
            assert!(classify_path(path).managed(), "{path}");
        }
    }

    #[test]
    fn program_files_is_installed_and_plain_folders_are_portable() {
        for path in [
            r"C:\Program Files\Pico\Pico.exe",
            r"C:\Program Files (x86)\Pico\Pico.exe",
            r"c:\program files\pico.exe",
            "C:/Program Files/Pico/Pico.exe",
            r"D:\Program Files\Pico\Pico.exe",
        ] {
            assert_eq!(classify_path(path), InstallKind::Installed, "{path}");
            assert!(classify_path(path).managed(), "{path}");
        }
        for path in [
            r"C:\Users\me\Downloads\Pico.exe",
            r"C:\Users\me\Desktop\Pico\Pico.exe",
            r"D:\Apps\Pico\Pico.exe",
            r"C:\Users\me\AppData\Local\Pico\Pico.exe",
            // Look-alike folder names must not trigger managed mode.
            r"D:\Program Files Backup\Pico.exe",
            r"C:\Users\me\Downloads\Program Files Backup\Pico\Pico.exe",
            r"D:\My Program Files\Pico.exe",
            r"D:\WinGet\PackagesEvil\Pico.exe",
            r"C:\Users\me\AppData\Local\Microsoft\WinGet\PackagesEvil\x\Pico.exe",
            r"D:\WinGet\Pico.exe",
            r"D:\Packages\Pico.exe",
            r"D:\Microsoft\Packages\Pico.exe",
            r"D:\iK4w4.Pico_backup\Pico.exe",
            "Pico.exe",
            "",
        ] {
            assert_eq!(classify_path(path), InstallKind::Portable, "{path}");
            assert!(!classify_path(path).managed(), "{path}");
        }
    }

    #[test]
    fn self_update_guard_messages() {
        assert_eq!(
            self_update_block_reason(Path::new(r"D:\Apps\Pico.exe")),
            None
        );
        let winget = self_update_block_reason(Path::new(
            r"C:\Users\me\AppData\Local\Microsoft\WinGet\Packages\x\Pico.exe",
        ))
        .expect("winget copy is blocked");
        assert_eq!(
            winget,
            "This copy was installed with WinGet, so Pico will not replace itself. Close Pico, then run: winget upgrade --id iK4w4.Pico --exact"
        );
        let installed = self_update_block_reason(Path::new(r"C:\Program Files\Pico\Pico.exe"))
            .expect("program files copy is blocked");
        assert!(installed.contains("Program Files"), "{installed}");
        assert!(
            installed.contains("winget upgrade --id iK4w4.Pico --exact"),
            "{installed}"
        );
        assert_eq!(InstallKind::Portable.label(), "portable");
        assert_eq!(InstallKind::WinGet.label(), "managed");
        assert_eq!(InstallKind::Installed.label(), "managed");
    }
}
