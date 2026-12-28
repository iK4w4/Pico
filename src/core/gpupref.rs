//! Windows graphics-preference decision logic.
//!
//! On hybrid-graphics laptops the OS decides per app
//! whether rendering runs on the integrated GPU or the
//! discrete high-performance GPU. The per-app choice
//! lives in the registry as a `GpuPreference` value:
//! 0 = let Windows decide, 1 = power saving (integrated),
//! 2 = high performance (discrete). Without a value,
//! a browser-class app is left on the integrated GPU.
//!
//! Pico asks for high performance: at startup the shell
//! registers `GpuPreference=2;` for its own exe path
//! when no stronger choice exists. An explicit
//! power-saving choice (1) is the user's and is never
//! overwritten. The path is resolved on every launch,
//! so a copy whose install folder changed (a WinGet
//! upgrade landing at a new path, a moved portable exe)
//! registers its new path the same way; a value left
//! naming the old path is inert — it matches no running
//! exe — and a power-saving choice recorded for the
//! new path is respected exactly as before. This module
//! is the pure decision; the registry read/write itself
//! lives in the shell.

/// What startup should do with the existing registry
/// value for this exe path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuPrefAction {
    /// Write this value (merged, other settings kept).
    Write(String),
    /// Already high performance; write nothing.
    AlreadyHighPerformance,
    /// The user explicitly chose power saving; keep it.
    RespectPowerSaving,
    /// The existing value could not be read (registry
    /// error, a non-string type, an oversize value): it
    /// may BE a power-saving choice we cannot see, so it
    /// is left exactly as found and the force-high-
    /// performance switch is not passed either — unknown
    /// is respected like power saving, never overwritten.
    LeaveUnknown,
}

/// What the shell's registry read found for this exe
/// path. `Absent` is a POSITIVE not-found (the value
/// does not exist); every other read failure is
/// `Unknown`, never conflated with absence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExistingPref {
    Absent,
    Value(String),
    Unknown,
}

/// The outcome startup reached, for the log and the
/// diagnostics report. Closed set, like every other
/// state the report names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuPrefState {
    /// This launch wrote the high-performance value.
    Registered,
    /// A high-performance value was already present.
    AlreadyHighPerformance,
    /// The user's power-saving choice was kept.
    RespectedPowerSaving,
    /// The preference could not be read or written;
    /// rendering still works on the OS default GPU.
    Failed,
    /// Not a Windows build; nothing to register.
    NotApplicable,
}

/// Parse the `GpuPreference` number out of a registry
/// value string (`GpuPreference=2;`, possibly beside
/// other `key=value;` pairs). `None` when absent or
/// malformed.
fn parse_preference(value: &str) -> Option<u32> {
    // Duplicate pairs: scan them ALL. Priority is
    // power-saving (1) over high performance (2) over
    // rewriting — a stray `=2` must not hide a later (or
    // earlier) explicit `=1`, and vice versa the `=2`
    // still counts when no `=1` exists anywhere.
    let mut seen_high = false;
    for pair in value.split(';') {
        let pair = pair.trim();
        // The key match is case-insensitive and spaces
        // around `=` are tolerated — Windows writes the
        // canonical form, but a hand-edited or tool-written
        // value (`gpupreference = 1 ;`) is still the user's
        // choice and must be read as one.
        let Some((key, rest)) = pair.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("GpuPreference") {
            // A malformed first pair (`GpuPreference=fast;`)
            // does not end the scan: a later well-formed
            // pair still counts.
            if let Ok(n) = rest.trim().parse::<u32>() {
                if n == 1 {
                    return Some(1);
                }
                if n == 2 {
                    seen_high = true;
                }
            }
        }
    }
    seen_high.then_some(2)
}

/// Is this `key=value` pair the preference pair (same
/// tolerant key match as the parser)?
fn is_preference_pair(pair: &str) -> bool {
    pair.split_once('=')
        .is_some_and(|(key, _)| key.trim().eq_ignore_ascii_case("GpuPreference"))
}

/// Merge `GpuPreference=2` into an existing value,
/// keeping every other `key=value` pair untouched and
/// in order. A malformed or empty existing value
/// becomes just the preference.
fn merged_value(existing: Option<&str>) -> String {
    let mut out = String::from("GpuPreference=2;");
    if let Some(existing) = existing {
        for pair in existing.split(';') {
            let pair = pair.trim();
            if pair.is_empty() || is_preference_pair(pair) {
                continue;
            }
            // Keep only well-formed key=value pairs; a
            // stray fragment is not a setting to preserve.
            if pair.contains('=') {
                out.push_str(pair);
                out.push(';');
            }
        }
    }
    out
}

/// Decide from the existing registry value (`None`
/// when the exe path has no value yet).
pub fn decide(existing: Option<&str>) -> GpuPrefAction {
    match existing.and_then(parse_preference) {
        Some(2) => GpuPrefAction::AlreadyHighPerformance,
        Some(1) => GpuPrefAction::RespectPowerSaving,
        // Absent, let-Windows-decide (0), any weaker or
        // unknown number, or malformed: ask for high
        // performance, preserving other pairs.
        _ => GpuPrefAction::Write(merged_value(existing)),
    }
}

/// Map the shell's raw registry read to an
/// [`ExistingPref`]: only a positive not-found
/// (`ERROR_FILE_NOT_FOUND` = 2) is absence. A successful
/// read of a non-string type, an oversize value
/// (`ERROR_MORE_DATA`), an access failure — all
/// `Unknown`, so nothing is overwritten blind.
pub fn existing_from_read(
    read_code: i32,
    is_string_type: bool,
    value: Option<String>,
) -> ExistingPref {
    match (read_code, is_string_type, value) {
        (0, true, Some(value)) => ExistingPref::Value(value),
        (2, _, _) => ExistingPref::Absent,
        _ => ExistingPref::Unknown,
    }
}

/// Decide from the shell's read outcome: an unreadable
/// existing value is left untouched (it may be a
/// power-saving choice the read could not see), a
/// positively absent one registers, a read one goes
/// through [`decide`].
pub fn decide_read(existing: &ExistingPref) -> GpuPrefAction {
    match existing {
        ExistingPref::Unknown => GpuPrefAction::LeaveUnknown,
        ExistingPref::Absent => decide(None),
        ExistingPref::Value(value) => decide(Some(value)),
    }
}

/// May the force-high-performance browser switch be
/// passed for this outcome? Only when high performance
/// is positively established (registered by us, or
/// already set) — or when the whole question does not
/// apply (non-Windows). A kept power-saving choice and
/// every failure/unknown outcome withhold the switch:
/// it must never override a choice we could not read.
pub fn force_high_performance(state: GpuPrefState) -> bool {
    matches!(
        state,
        GpuPrefState::Registered
            | GpuPrefState::AlreadyHighPerformance
            | GpuPrefState::NotApplicable
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_registers_high_performance() {
        assert_eq!(
            decide(None),
            GpuPrefAction::Write("GpuPreference=2;".to_string())
        );
        assert_eq!(
            decide(Some("")),
            GpuPrefAction::Write("GpuPreference=2;".to_string())
        );
    }

    #[test]
    fn existing_high_performance_is_a_noop() {
        assert_eq!(
            decide(Some("GpuPreference=2;")),
            GpuPrefAction::AlreadyHighPerformance
        );
        assert_eq!(
            decide(Some("SwapEffectUpgradeEnable=1;GpuPreference=2;")),
            GpuPrefAction::AlreadyHighPerformance
        );
    }

    #[test]
    fn explicit_power_saving_is_respected() {
        assert_eq!(
            decide(Some("GpuPreference=1;")),
            GpuPrefAction::RespectPowerSaving
        );
    }

    #[test]
    fn weaker_and_malformed_values_are_upgraded() {
        assert_eq!(
            decide(Some("GpuPreference=0;")),
            GpuPrefAction::Write("GpuPreference=2;".to_string())
        );
        assert_eq!(
            decide(Some("garbage")),
            GpuPrefAction::Write("GpuPreference=2;".to_string())
        );
        assert_eq!(
            decide(Some("GpuPreference=fast;")),
            GpuPrefAction::Write("GpuPreference=2;".to_string())
        );
    }

    #[test]
    fn unreadable_existing_value_is_left_untouched() {
        // A read error / non-string type / oversize value
        // is NOT absence: it may hold a power-saving
        // choice, so nothing is written over it.
        assert_eq!(
            decide_read(&ExistingPref::Unknown),
            GpuPrefAction::LeaveUnknown
        );
        assert_eq!(
            decide_read(&ExistingPref::Absent),
            GpuPrefAction::Write("GpuPreference=2;".to_string())
        );
        assert_eq!(
            decide_read(&ExistingPref::Value("GpuPreference=1;".to_string())),
            GpuPrefAction::RespectPowerSaving
        );
    }

    #[test]
    fn read_outcome_mapping_never_conflates_error_with_absence() {
        assert_eq!(
            existing_from_read(0, true, Some("GpuPreference=1;".into())),
            ExistingPref::Value("GpuPreference=1;".into())
        );
        assert_eq!(existing_from_read(2, false, None), ExistingPref::Absent);
        // Oversize (234), access denied (5), wrong type.
        assert_eq!(existing_from_read(234, true, None), ExistingPref::Unknown);
        assert_eq!(existing_from_read(5, false, None), ExistingPref::Unknown);
        assert_eq!(existing_from_read(0, false, None), ExistingPref::Unknown);
    }

    #[test]
    fn parse_tolerates_case_spaces_and_malformed_first_pair() {
        assert_eq!(
            decide(Some("gpupreference=1;")),
            GpuPrefAction::RespectPowerSaving
        );
        assert_eq!(
            decide(Some("GpuPreference = 1 ;")),
            GpuPrefAction::RespectPowerSaving
        );
        assert_eq!(
            decide(Some("GPUPREFERENCE=2;")),
            GpuPrefAction::AlreadyHighPerformance
        );
        // A malformed first pair does not hide a later
        // well-formed power-saving choice.
        assert_eq!(
            decide(Some("GpuPreference=fast;GpuPreference=1;")),
            GpuPrefAction::RespectPowerSaving
        );
        // The merge drops the tolerant-spelled old pair
        // instead of keeping a duplicate beside the new.
        assert_eq!(
            decide(Some("gpupreference = 0 ;SwapEffectUpgradeEnable=1;")),
            GpuPrefAction::Write("GpuPreference=2;SwapEffectUpgradeEnable=1;".to_string())
        );
    }

    #[test]
    fn duplicate_pairs_scan_all_with_power_saving_first() {
        // Priority 1 > 2 > write, wherever each sits: a
        // first-pair-only scan let `=2;...=1` override the
        // user's power-saving choice.
        for value in [
            "GpuPreference=2;GpuPreference=1;",
            "GpuPreference=1;GpuPreference=2;",
            "GpuPreference=0;GpuPreference=2;GpuPreference=1;",
        ] {
            assert_eq!(
                decide(Some(value)),
                GpuPrefAction::RespectPowerSaving,
                "{value}"
            );
        }
        assert_eq!(
            decide(Some("GpuPreference=0;GpuPreference=2;")),
            GpuPrefAction::AlreadyHighPerformance
        );
        assert_eq!(
            decide(Some("GpuPreference=2;GpuPreference=0;")),
            GpuPrefAction::AlreadyHighPerformance
        );
    }

    #[test]
    fn force_switch_only_when_high_performance_is_known() {
        assert!(force_high_performance(GpuPrefState::Registered));
        assert!(force_high_performance(GpuPrefState::AlreadyHighPerformance));
        assert!(!force_high_performance(GpuPrefState::RespectedPowerSaving));
        // Unknown/failed reads withhold the switch too.
        assert!(!force_high_performance(GpuPrefState::Failed));
    }

    #[test]
    fn other_settings_survive_the_merge() {
        assert_eq!(
            decide(Some("GpuPreference=0;SwapEffectUpgradeEnable=1;")),
            GpuPrefAction::Write("GpuPreference=2;SwapEffectUpgradeEnable=1;".to_string())
        );
    }
}
