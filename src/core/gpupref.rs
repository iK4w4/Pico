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
//! overwritten. This module is the pure decision; the
//! registry read/write itself lives in the shell.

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
    for pair in value.split(';') {
        let pair = pair.trim();
        if let Some(rest) = pair.strip_prefix("GpuPreference=") {
            return rest.trim().parse().ok();
        }
    }
    None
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
            if pair.is_empty() || pair.starts_with("GpuPreference=") {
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
    fn other_settings_survive_the_merge() {
        assert_eq!(
            decide(Some("GpuPreference=0;SwapEffectUpgradeEnable=1;")),
            GpuPrefAction::Write("GpuPreference=2;SwapEffectUpgradeEnable=1;".to_string())
        );
    }
}
