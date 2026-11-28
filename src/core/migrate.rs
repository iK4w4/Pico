//! Legacy-home migration: copying a pre-0.41 Pico home
//! (the beside-exe `data\` tree, or the Roaming appdata
//! tree) into the LocalAppData home — planned, performed,
//! verified, and only then (for the beside-exe tree)
//! removed. Extracted verbatim from `core::state`, where
//! the cluster lived beside the persisted-state code it
//! migrates; `core::state` re-exports every public name,
//! so existing `core::state::…` paths keep resolving.
//! The persisted value itself ([`PersistState`]), the
//! size cap and the temp-recovery helper stay in
//! `core::state` and are used from there.

use std::path::{Path, PathBuf};

use super::state::{recover_from_temp, verbatim_form, PersistState, MAX_STATE_BYTES};

/// The form of `path` migration file operations should
/// use: the extended-length form when the path is long
/// enough to need it, the path itself otherwise. On
/// non-Windows-shaped paths this is always the identity.
fn migration_fs_path(path: &Path) -> PathBuf {
    verbatim_form(&path.to_string_lossy())
        .map(PathBuf::from)
        .unwrap_or_else(|| path.to_path_buf())
}

/// What a migration should do about a legacy home
/// (0.41.0: the beside-exe `data\` tree or the Roaming
/// appdata tree, into the LocalAppData home).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationPlan {
    /// Nothing to migrate (no old data, or the new home
    /// already has state of its own — never clobber).
    None,
    /// Copy the whole legacy tree (state + profile +
    /// downloads task state) into the new home.
    Copy { from: PathBuf, to: PathBuf },
    /// Copy ONLY the state file: the new home already has
    /// a profile of its own, which is never overwritten.
    CopyStateOnly { from: PathBuf, to: PathBuf },
    /// Copy the whole legacy tree EXCEPT the state file
    /// the new home's state
    /// is LIVE (an interim session already saved its own,
    /// or it was always healthy) and must not be rewound
    /// to the legacy copy — but the tree (profile,
    /// downloads task state) is still owed. With
    /// `skip_profile`, the source's `WebView2` subtree is
    /// left out too: the destination already has a live
    /// profile of its own (the A5-H1 clobber law).
    CopyTreeOnly {
        from: PathBuf,
        to: PathBuf,
        skip_profile: bool,
        /// Fill ONLY what is missing: a
        /// file that already exists at the destination is
        /// skipped, never rewound. Only the Live-no-pending
        /// fill arm passes `true` — it completes a LIVE
        /// home, whose existing files are newer by
        /// definition of it being live. The pending-retry
        /// and corrupt-rescue arms pass `false`: their
        /// destinations are partial copies or rescues, and
        /// the copy stays overwrite-idempotent as before.
        missing_only: bool,
    },
}

/// Name of the migration-in-progress marker inside the
/// destination data dir: written by the
/// performer before a full copy and removed only when the
/// copy completes cleanly. Its presence is how the planner
/// tells a PARTIAL destination profile (resume the copy —
/// the legacy source is its own origin) from a LIVE one
/// whose state was lost (never recopy — the v28 clobber
/// law).
pub const MIGRATION_PENDING_NAME: &str = "migration.pending";

/// The pure migration planner (0.41.0 form). Migration is
/// considered only when the destination has no state yet,
/// and only when the source actually holds something worth
/// carrying (a state file OR a profile folder).
///
/// the planner also knows whether the
/// destination already has a PROFILE. A profile-only
/// destination (state lost, profile present) must never
/// get its live profile CLOBBERED by the stale source
/// copy; it plans a state-only copy instead. A leftover
/// pending marker overrides that: the destination profile
/// is then a PARTIAL copy of the source's, and the full
/// copy resumes.
pub fn plan_migration(
    dest_dir: &Path,
    source_dir: &Path,
    dest_has_state: bool,
    dest_has_profile: bool,
    source_has_state: bool,
    source_has_profile: bool,
    dest_has_pending: bool,
) -> MigrationPlan {
    if dest_has_state || !(source_has_state || source_has_profile) {
        return MigrationPlan::None;
    }
    // A leftover pending marker means the destination
    // profile is a partial copy of the source's: resume
    // the FULL copy (overwrite-idempotent), never the
    // state-only shortcut.
    if dest_has_pending {
        return MigrationPlan::Copy {
            from: source_dir.to_path_buf(),
            to: dest_dir.to_path_buf(),
        };
    }
    if dest_has_profile {
        return if source_has_state {
            MigrationPlan::CopyStateOnly {
                from: source_dir.to_path_buf(),
                to: dest_dir.to_path_buf(),
            }
        } else {
            MigrationPlan::None
        };
    }
    MigrationPlan::Copy {
        from: source_dir.to_path_buf(),
        to: dest_dir.to_path_buf(),
    }
}

/// Outcome of a performed migration, for the startup log.
/// `profile_files` counts every file copied OTHER than
/// `state.json` (the WebView2 profile tree is the bulk of
/// it; downloads task files count too since 0.41.0, whose
/// performer copies the whole legacy tree, not just the
/// profile). `skipped` counts everything not copied;
/// `failed` counts only entries that SHOULD have copied
/// and could not (the
/// completion-marker gate keys on failures — a
/// deliberately-uncopied symlink is honest in `skipped`
/// but must not stall migration forever).
///
/// `details` itemizes the
/// FAILURES and the PURE SKIPS (never the successes — a
/// profile tree is thousands of files). Through 0.34 the
/// report was counts only, so a field log could say
/// "1 failed, 1 skipped" without naming WHAT failed; the
/// per-item lines the app logs from `details` are the fix.
/// (The `Copy` derive goes with this change: a `Vec` field
/// cannot be `Copy`.)
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MigrationReport {
    pub state_copied: bool,
    pub profile_files: usize,
    pub skipped: usize,
    pub failed: usize,
    pub details: Vec<MigrationDetail>,
}

/// One itemized migration outcome (0.34.1): a single failed
/// copy or a single deliberate skip. `path` is RELATIVE to
/// the migration source root (e.g.
/// `WebView2/Default/Network/Cookies`; `.` for the tree
/// root itself) — never an absolute path, never contents.
/// `error` is the io error's Display for a failure and
/// `None` for a deliberate skip; for skips the reason rides
/// in `kind` (`(symlink)` / `(depth cap)` / `(exotic)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationDetail {
    pub kind: &'static str,
    pub path: String,
    pub error: Option<String>,
}

impl MigrationReport {
    /// Record one FAILED item: counts as failed AND
    /// skipped (the standing counting rule) and itemized.
    fn note_failure(&mut self, kind: &'static str, path: String, error: std::io::Error) {
        self.skipped += 1;
        self.failed += 1;
        self.details.push(MigrationDetail {
            kind,
            path,
            error: Some(error.to_string()),
        });
    }

    /// Record one PURE SKIP: counted as skipped only (it
    /// must not stall the completion marker) and itemized.
    fn note_skip(&mut self, kind: &'static str, path: String) {
        self.skipped += 1;
        self.details.push(MigrationDetail {
            kind,
            path,
            error: None,
        });
    }
}

/// A path rendered relative to the migration source root,
/// with `/` separators on every platform (the log form).
/// Anything outside the root (never expected) falls back
/// to its file name rather than leaking an absolute path.
fn migration_rel(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".".to_string()),
    }
}

/// Is this top-level legacy entry the log, the pending
/// marker, or a state temp — entries the tree copy must
/// not carry verbatim (0.41.0)? The log is carried by
/// [`carry_legacy_log`] (append-shaped, not copy-shaped);
/// temps are crash leftovers by definition.
fn migration_excluded_top(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    name == "pico.log"
        || name == MIGRATION_PENDING_NAME
        || (name.starts_with("state.json.") && name.ends_with(".tmp"))
}

/// Perform a planned migration. Best-effort per file — a
/// file that cannot be read or written (locked, vanished
/// mid-copy) is counted and itemized, never fatal. Must
/// run BEFORE any WebView2 context is created against the
/// new profile and before anything reads state (the app
/// runs it during startup, before the log even opens —
/// the log itself initializes into the NEW home).
///
/// for a full copy everything else
/// is copied first and `state.json` LAST, atomically
/// (pid-unique temp + rename) — state presence is the
/// planner's completion marker, so it may only appear
/// once everything else has had its chance; an
/// interrupted run is re-planned next start instead of
/// standing down forever. 0.41.0: the full copy carries
/// the WHOLE legacy tree (profile, downloads task state,
/// any other Pico file), not just `WebView2\` — the
/// exclusions are the log (carried separately), the
/// pending marker, and state temps.
pub fn perform_migration(plan: &MigrationPlan) -> MigrationReport {
    // the plan decomposes into (copy the
    // tree?, copy the state?) plus the tree copy's profile
    // guard. `Copy` is (yes, yes); `CopyStateOnly` is
    // (no, yes); `CopyTreeOnly` is (yes, no) — the
    // destination state is live and is never rewound.
    let (from, to, tree, copy_state, skip_profile, missing_only) = match plan {
        MigrationPlan::Copy { from, to } => (from, to, true, true, false, false),
        MigrationPlan::CopyStateOnly { from, to } => (from, to, false, true, false, false),
        MigrationPlan::CopyTreeOnly {
            from,
            to,
            skip_profile,
            missing_only,
        } => (from, to, true, false, *skip_profile, *missing_only),
        MigrationPlan::None => return MigrationReport::default(),
    };
    let full = tree;
    let mut report = MigrationReport::default();
    let _ = std::fs::create_dir_all(to);
    // mark the copy in progress BEFORE
    // anything lands; the marker is removed only at clean
    // completion (below). A crash or a failed file leaves
    // it behind, and the planner (see plan_migration)
    // resumes the full copy instead of mistaking the
    // partial tree for a live one.
    let pending = to.join(MIGRATION_PENDING_NAME);
    if full {
        let _ = std::fs::write(&pending, b"pico migration in progress\n");
        // Deterministic order (sorted names) so reports
        // and retries behave identically across runs.
        let mut entries: Vec<PathBuf> = match std::fs::read_dir(from) {
            Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
            Err(e) => {
                report.note_failure("tree root", ".".to_string(), e);
                return report;
            }
        };
        entries.sort();
        for src in entries {
            let Some(name) = src.file_name() else {
                continue;
            };
            if name == "state.json" || migration_excluded_top(name) {
                continue;
            }
            // a tree-only fill
            // over a LIVE destination profile never touches
            // the source's profile subtree (A5-H1).
            if skip_profile && name == "WebView2" {
                continue;
            }
            let dst = to.join(name);
            match std::fs::metadata(&src) {
                Ok(meta) if meta.is_dir() => {
                    copy_tree_rooted(&src, &dst, from, &mut report, missing_only);
                }
                // a missing-only fill never
                // rewinds a live destination file — an
                // existing file is a pure skip, itemized
                // with kind "(exists)".
                Ok(meta) if meta.is_file() && missing_only && dst.exists() => {
                    report.note_skip("(exists)", migration_rel(from, &src));
                }
                Ok(meta) if meta.is_file() => match copy_atomic(&src, &dst) {
                    Ok(()) => report.profile_files += 1,
                    Err(e) => {
                        report.note_failure("file", migration_rel(from, &src), e);
                    }
                },
                Ok(_) => {
                    report.note_skip("entry (exotic)", migration_rel(from, &src));
                }
                Err(e) => {
                    report.note_failure("entry", migration_rel(from, &src), e);
                }
            }
        }
    }
    // state is the planner's completion
    // marker, so it may only land when the copy phase had
    // no FAILURES. Through v28 any per-file failure (a
    // locked Cookies file, an AV hold) still landed state
    // — the planner then stood down forever with a
    // half-copied profile and a success-shaped log line.
    // Now a failed copy leaves the marker absent: the plan
    // is re-issued next start, and the copy is
    // overwrite-idempotent, so the retry simply resumes.
    if full && report.failed > 0 {
        return report;
    }
    // a tree-only plan never lands state —
    // the destination's own state is the live one.
    if copy_state {
        let src_state = from.join("state.json");
        if src_state.is_file() {
            match copy_atomic(&src_state, &to.join("state.json")) {
                Ok(()) => report.state_copied = true,
                Err(e) => {
                    // 0.34.1: the error is CAPTURED into the
                    // detail, not discarded — a failed state
                    // copy is itemized like any other failure.
                    report.note_failure("state file", "state.json".to_string(), e);
                }
            }
        }
    }
    // Clean completion retires the pending marker. (The
    // failure path above RETURNS EARLY and never reaches
    // this: the marker — and the withheld state — are what
    // make the next start resume honestly.)
    if full && report.failed == 0 {
        let _ = std::fs::remove_file(&pending);
    }
    report
}

/// Verify a performed migration copy (0.41.0): every file
/// the source holds (same exclusions as the copy) must
/// exist at the destination with the same length, and
/// `state.json` — the file whose loss is silent data loss
/// — must additionally be byte-identical. Symlink entries
/// are exempt (the copy deliberately skips them).
/// Destination extras (the new home's own log, say) are
/// ignored. This is the gate the legacy tree's REMOVAL
/// keys on: unverified means untouched, however complete
/// the copy looks.
pub fn verify_migration_copy(from: &Path, to: &Path) -> bool {
    verify_migration_copy_scoped(
        from,
        to,
        VerifyScope::Full {
            include_profile: true,
        },
    )
}

/// Which part of a performed copy a verification covers
/// Through 0.41.0 the single
/// full-tree verify ran for EVERY plan — including
/// `CopyStateOnly`, which by design copies nothing but
/// the state file, so its verification demanded files
/// the plan never carried and could essentially never
/// pass (the source then stayed forever, the log said
/// NOT VERIFIED forever, and any files the plan did not
/// cover were stranded). Each plan now verifies exactly
/// what it copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VerifyScope {
    /// Everything the full copy carries, state included.
    Full { include_profile: bool },
    /// Only `state.json`, byte-identical.
    StateOnly,
    /// Everything except `state.json` (the destination
    /// state is live and is not the copy's business).
    /// `missing_only` mirrors the plan's
    /// fill discipline — see the verify walk for what it
    /// changes about the check.
    TreeOnly {
        include_profile: bool,
        missing_only: bool,
    },
}

/// Files at or below this size are byte-compared during
/// verification, not just length-compared:
/// a same-length torn copy of a small,
/// high-value file (Cookies, History, a task JSON) used
/// to verify clean right before the only other copy was
/// deleted. Large files stay length-compared — the copy
/// is a plain `fs::copy` of a quiescent tree, and reading
/// back gigabytes of cache would punish every migration.
const VERIFY_BYTE_COMPARE_MAX: u64 = 1 << 20;

fn verify_migration_copy_scoped(from: &Path, to: &Path, scope: VerifyScope) -> bool {
    if matches!(scope, VerifyScope::StateOnly) {
        let (Ok(s), Ok(d)) = (
            std::fs::read(from.join("state.json")),
            std::fs::read(to.join("state.json")),
        ) else {
            return false;
        };
        return s == d;
    }
    let (include_profile, missing_only) = match scope {
        VerifyScope::Full { include_profile } => (include_profile, false),
        VerifyScope::TreeOnly {
            include_profile,
            missing_only,
        } => (include_profile, missing_only),
        VerifyScope::StateOnly => unreachable!(),
    };
    // the walk mirrors the
    // performer's depth discipline EXACTLY — the copy
    // skips subtrees deeper than COPY_TREE_MAX_DEPTH as a
    // pure skip, and through 0.41.0 this uncapped walk
    // then demanded those very files at the destination,
    // failing verification permanently. Top-level entries
    // are depth-less (the performer's top loop); each
    // top-level directory is walked at depth 0, like
    // `copy_tree_rooted`.
    fn walk_dir(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> bool {
        if depth > COPY_TREE_MAX_DEPTH {
            return true;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in rd {
            let Ok(entry) = entry else { return false };
            let Ok(kind) = entry.file_type() else {
                return false;
            };
            if kind.is_symlink() {
                continue;
            }
            let path = entry.path();
            if kind.is_dir() {
                if !walk_dir(&path, depth + 1, out) {
                    return false;
                }
            } else if kind.is_file() {
                out.push(path);
            }
        }
        true
    }
    let mut files = Vec::new();
    let Ok(rd) = std::fs::read_dir(from) else {
        return false;
    };
    for entry in rd {
        let Ok(entry) = entry else { return false };
        let Ok(kind) = entry.file_type() else {
            return false;
        };
        let path = entry.path();
        if kind.is_symlink() {
            // the performer follows
            // TOP-LEVEL symlinks (its top loop reads
            // `fs::metadata`, which resolves them), so a
            // top-level symlink-to-dir is copied through
            // like a directory — the verify walk must
            // treat it the same way, with the same depth
            // discipline, or files copied through a
            // junction are never actually checked.
            // (Symlinks BELOW the top level stay skipped
            // in both walks: the performer's tree copy
            // does not follow them either.)
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_dir() => {
                    if !walk_dir(&path, 0, &mut files) {
                        return false;
                    }
                }
                Ok(meta) if meta.is_file() => files.push(path),
                _ => continue,
            }
            continue;
        }
        if kind.is_dir() {
            if !walk_dir(&path, 0, &mut files) {
                return false;
            }
        } else if kind.is_file() {
            files.push(path);
        }
    }
    for src in files {
        let Ok(rel) = src.strip_prefix(from) else {
            return false;
        };
        if rel.components().count() == 1 {
            if let Some(name) = rel.file_name() {
                if migration_excluded_top(name) {
                    continue;
                }
            }
        }
        if !include_profile
            && rel.components().next() == Some(std::path::Component::Normal("WebView2".as_ref()))
        {
            continue;
        }
        if matches!(scope, VerifyScope::TreeOnly { .. }) && rel == Path::new("state.json") {
            continue;
        }
        let dst = to.join(rel);
        let (Ok(smeta), Ok(dmeta)) = (std::fs::metadata(&src), std::fs::metadata(&dst)) else {
            return false;
        };
        if !dmeta.is_file() || smeta.len() != dmeta.len() {
            return false;
        }
        // byte-compare the
        // small files (and state.json at any size), not
        // just their lengths.
        // a missing-only fill is the one
        // exception — its destination files that already
        // existed were deliberately NOT copied, so their
        // bytes are the live home's own, not the source's;
        // byte-comparing them would fail every honest
        // fill. Presence + equal length is the honest
        // fill check: which individual files the
        // performer actually copied is not knowable
        // post-hoc, so no stronger claim is made here.
        if !missing_only
            && (rel == Path::new("state.json") || smeta.len() <= VERIFY_BYTE_COMPARE_MAX)
        {
            let (Ok(s), Ok(d)) = (std::fs::read(&src), std::fs::read(&dst)) else {
                return false;
            };
            if s != d {
                return false;
            }
        }
    }
    true
}

/// Carry the legacy log into the new home (0.41.0). Runs
/// BEFORE the logger initializes into the new home, so
/// there is no open handle to fight: when the new home
/// has no `pico.log` yet, the legacy log becomes it
/// verbatim (the new session appends after the old
/// history); when one already exists (a migration
/// retry), the legacy log is preserved beside it as
/// `pico-legacy.log` instead of being merged twice.
fn carry_legacy_log(from: &Path, to: &Path) -> bool {
    let src = from.join("pico.log");
    if !src.is_file() {
        return false;
    }
    let dst = if to.join("pico.log").exists() {
        to.join("pico-legacy.log")
    } else {
        to.join("pico.log")
    };
    std::fs::copy(&src, &dst).is_ok()
}

/// The full first-run legacy migration outcome (0.41.0),
/// for the startup log: every step the app must report —
/// whether a migration ran at all, its copy report, the
/// log carry, the verification verdict, and whether the
/// legacy tree was removed (only ever after a verified
/// copy, and only when the caller asked for removal —
/// the beside-exe tree; the Roaming tree stays as the
/// standing backup, as it did through the v27 move).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LegacyMigrationOutcome {
    pub attempted: bool,
    pub report: MigrationReport,
    pub log_carried: bool,
    pub verified: bool,
    pub source_removed: bool,
    pub remove_failed: bool,
    /// The source held a `pico.log` (Front
    /// A F7): lets the caller log honestly when the carry
    /// failed, and gates source removal (a verified copy
    /// whose log never arrived does not authorize deleting
    /// the only copy of that log).
    pub source_had_log: bool,
    /// Removal was withheld because the legacy log could
    /// not be carried — the
    /// source stays until a start manages the carry.
    pub removal_withheld_for_log: bool,
    /// When removal renamed the source aside but could
    /// not finish deleting it: where the remains live
    ///, so the log can say
    /// exactly what is left instead of "left in place"
    /// about a half-deleted tree.
    pub remove_leftover: Option<PathBuf>,
}

/// The destination state file's health, for the
/// migration stand-down decision:
/// through 0.41.0 the check was existence-only, so
/// a truncated or corrupt `state.json` counted as a live
/// home and blocked rescue by an intact legacy state.
pub enum DestState {
    Absent,
    Live,
    Corrupt,
}

/// Classify a state file READ-ONLY (REMASTER 04-F7):
/// the same verdicts [`load_from_checked`] reaches —
/// including temp recovery (a complete temp sibling is
/// the newest intent, so the destination counts Live) —
/// but WITHOUT the loader's side effects: no quarantine
/// rename and no stale-temp cleanup. The migration
/// planner probes with this; a probe must never consume
/// the "corrupt state" evidence the app's own load is
/// supposed to report, nor mutate a destination the
/// migration may then stand down from. The app's real
/// load keeps its full behaviour.
pub fn classify_destination(path: &Path) -> DestState {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_STATE_BYTES => {
            return if recover_from_temp(path).is_some() {
                DestState::Live
            } else {
                DestState::Corrupt
            };
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return if recover_from_temp(path).is_some() {
                DestState::Live
            } else {
                DestState::Absent
            };
        }
        Err(_) => {
            return if recover_from_temp(path).is_some() {
                DestState::Live
            } else {
                DestState::Corrupt
            };
        }
    }
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<PersistState>(&text) {
            Ok(_) => DestState::Live,
            Err(_) => {
                if recover_from_temp(path).is_some() {
                    DestState::Live
                } else {
                    DestState::Corrupt
                }
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if recover_from_temp(path).is_some() {
                DestState::Live
            } else {
                DestState::Absent
            }
        }
        Err(_) => {
            if recover_from_temp(path).is_some() {
                DestState::Live
            } else {
                DestState::Corrupt
            }
        }
    }
}

/// Remove a migrated legacy source (Front
/// A F5): the tree is first RENAMED to a sibling
/// quarantine name, and only the renamed tree is
/// deleted. Through 0.41.0, verify walked the tree and
/// `remove_dir_all` then deleted whatever was in the
/// source at deletion time — anything written into the
/// source between the two walks (a second Pico instance
/// starting mid-migration, a script, an old build still
/// running) was deleted unverified. After the rename,
/// new writes to the original path land in a fresh
/// folder that this removal never touches. A removal
/// that fails after the rename reports the quarantine
/// path, so the remains are findable.
fn remove_migrated_source(source: &Path, outcome: &mut LegacyMigrationOutcome) {
    let name = source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "data".to_string());
    let quarantine = source.with_file_name(format!("{name}.pico-migrated-{}", std::process::id()));
    if quarantine.exists() {
        // Our own earlier leftover: it was already
        // verified-and-renamed once; clearing it is safe.
        let _ = std::fs::remove_dir_all(&quarantine);
    }
    match std::fs::rename(source, &quarantine) {
        Ok(()) => match std::fs::remove_dir_all(&quarantine) {
            Ok(()) => outcome.source_removed = true,
            Err(_) => {
                outcome.remove_failed = true;
                outcome.remove_leftover = Some(quarantine);
            }
        },
        Err(_) => outcome.remove_failed = true,
    }
}

/// Migrate one legacy home into the new home (0.41.0):
/// plan → copy → carry the log → verify → (optionally)
/// remove the source. A source equal to the destination,
/// or not a directory at all, is a no-op. On ANY failure
/// or failed verification the source is left exactly as
/// it was and Pico runs from the migrated copies; the
/// plan re-issues next start.
///
/// through 0.41.0 ANY dest
/// `state.json` stood the migration down and retired the
/// pending marker — but a FAILED copy leaves the marker
/// and withholds state precisely so the next start
/// resumes, and the interim session then saves its own
/// state (the F-A1 legacy-downloads save does so
/// deterministically). The retry was therefore defeated
/// by the session it was promised to: pending is now
/// consulted FIRST, and a pending migration over a live
/// dest state completes the TREE only (the interim state
/// is newer and is never rewound).
pub fn migrate_legacy_home(
    source: &Path,
    dest: &Path,
    remove_source: bool,
) -> LegacyMigrationOutcome {
    let outcome = LegacyMigrationOutcome::default();
    // a relative source stands down.
    // A CWD-relative `data` must never become a migration
    // source — its "verified removal" would delete
    // whatever folder the process's working directory
    // happens to name, which is not a legacy home.
    if !source.is_absolute() {
        return outcome;
    }
    if source == dest || !source.is_dir() {
        return outcome;
    }
    // the file operations run
    // on extended-length roots when a root is long enough
    // to need them (the outcome and the caller keep
    // speaking of the original paths).
    let source_fs = migration_fs_path(source);
    let dest_fs = migration_fs_path(dest);
    let source = &source_fs;
    let dest = &dest_fs;
    // REMASTER 04-F7: the probe is read-only — the full
    // loader would quarantine a corrupt destination and
    // clean its temps even when the migration then
    // stands down, consuming evidence the app's own load
    // must report.
    let dest_state = classify_destination(&dest.join("state.json"));
    let pending = dest.join(MIGRATION_PENDING_NAME).is_file();
    let source_has_state = source.join("state.json").is_file();
    let source_has_profile = source.join("WebView2").is_dir();
    let dest_has_profile = dest.join("WebView2").is_dir();

    if matches!(dest_state, DestState::Live) && !pending {
        // A healthy live home stands the migration down —
        // with ONE completion exception:
        // the tree may still owe this home
        // a profile it lacks, or non-profile files (the
        // downloads task state) that a state-only copy
        // never carried. Fill exactly what is missing,
        // never touching the live state, and never
        // overwriting a live profile.
        let fill_profile = !dest_has_profile && source_has_profile;
        let fill_tree = legacy_tree_fill_needed(source, dest);
        if !fill_profile && !fill_tree {
            return outcome;
        }
        let plan = MigrationPlan::CopyTreeOnly {
            from: source.to_path_buf(),
            to: dest.to_path_buf(),
            skip_profile: dest_has_profile,
            // the fill arm fills only what
            // is missing — a live home's existing files
            // (a NEWER downloads task file, say) are
            // never rewound to the legacy copy.
            missing_only: true,
        };
        return run_migration_plan(plan, source, dest, remove_source, outcome);
    }

    let plan = if pending {
        // An earlier copy did not complete. Over a live
        // dest state, complete the tree only; otherwise
        // resume the full copy (state lands last, as
        // always).
        if matches!(dest_state, DestState::Live) {
            MigrationPlan::CopyTreeOnly {
                from: source.to_path_buf(),
                to: dest.to_path_buf(),
                // (companion):
                // the interim session's LIVE profile must
                // never be rewound either — this arm used
                // to pass `false` unconditionally, unlike
                // both sibling arms. The tree copy stays
                // overwrite-shaped for everything else
                // (missing_only: false): the destination
                // tree outside the profile is a partial
                // copy of this very source, not live data.
                skip_profile: dest_has_profile,
                missing_only: false,
            }
        } else {
            MigrationPlan::Copy {
                from: source.to_path_buf(),
                to: dest.to_path_buf(),
            }
        }
    } else if matches!(dest_state, DestState::Corrupt) {
        // a corrupt dest
        // state does not stand the migration down when
        // the legacy tree holds a state to rescue it
        // with; plan as if the dest had no state (the
        // copy lands state atomically over the corrupt
        // file). A corrupt state with nothing to rescue
        // it is the app loader's own affair.
        if !source_has_state && !source_has_profile {
            return outcome;
        }
        if source_has_profile && !source_has_state {
            MigrationPlan::CopyTreeOnly {
                from: source.to_path_buf(),
                to: dest.to_path_buf(),
                skip_profile: dest_has_profile,
                missing_only: false,
            }
        } else {
            plan_migration(
                dest,
                source,
                false,
                dest_has_profile,
                source_has_state,
                source_has_profile,
                false,
            )
        }
    } else {
        plan_migration(
            dest,
            source,
            false,
            dest_has_profile,
            source_has_state,
            source_has_profile,
            false,
        )
    };
    if matches!(plan, MigrationPlan::None) {
        return outcome;
    }
    run_migration_plan(plan, source, dest, remove_source, outcome)
}

/// Does the legacy tree hold a non-state, non-profile
/// top-level entry the destination lacks? Presence at the top level is the check —
/// the stranded class is whole folders (the downloads
/// task state), not individual files.
fn legacy_tree_fill_needed(source: &Path, dest: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(source) else {
        return false;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        if name == "state.json" || name == "WebView2" || migration_excluded_top(&name) {
            continue;
        }
        if !dest.join(&name).exists() {
            return true;
        }
    }
    false
}

/// The shared tail of [`migrate_legacy_home`]: perform,
/// carry the log, verify what the plan copied, and —
/// only for a verified copy whose log arrived — remove
/// the source when asked.
fn run_migration_plan(
    plan: MigrationPlan,
    source: &Path,
    dest: &Path,
    remove_source: bool,
    mut outcome: LegacyMigrationOutcome,
) -> LegacyMigrationOutcome {
    let scope = match &plan {
        MigrationPlan::Copy { .. } => VerifyScope::Full {
            include_profile: true,
        },
        MigrationPlan::CopyStateOnly { .. } => VerifyScope::StateOnly,
        MigrationPlan::CopyTreeOnly {
            skip_profile,
            missing_only,
            ..
        } => VerifyScope::TreeOnly {
            include_profile: !skip_profile,
            missing_only: *missing_only,
        },
        MigrationPlan::None => return outcome,
    };
    outcome.attempted = true;
    outcome.source_had_log = source.join("pico.log").is_file();
    outcome.report = perform_migration(&plan);
    outcome.log_carried = carry_legacy_log(source, dest);
    outcome.verified =
        outcome.report.failed == 0 && verify_migration_copy_scoped(source, dest, scope);
    // source removal — the one irreversible
    // step — keys on a FULL verified copy only. A
    // state-only or tree-only plan carried a subset by
    // design; the source remains the standing backup for
    // the part it still solely holds (its state in the
    // tree-only case, its profile in the state-only case).
    let full_copy = matches!(plan, MigrationPlan::Copy { .. });
    if outcome.verified && remove_source && full_copy {
        // the carried log is
        // part of what "verified" must mean before the
        // only other copy is deleted — through 0.41.0 a
        // failed carry was silent and the source (with
        // the log) was removed anyway.
        if outcome.source_had_log && !outcome.log_carried {
            outcome.removal_withheld_for_log = true;
        } else {
            remove_migrated_source(source, &mut outcome);
        }
    }
    outcome
}

/// Migrate a beside-exe WebView2 user-data folder into
/// the new home (0.41.0). What the current build creates:
/// nothing beside the exe — every WebView is built on the
/// one explicit [`webview_data_dir`] context (pinned by a
/// source-scan test). But a default-context WebView2 (an
/// older experiment, another build) leaves
/// `<exe>\Pico.exe.WebView2\` — a full user-data folder
/// whose `EBWebView` subtree is the profile — and some
/// shapes leave a bare `<exe>\EBWebView\`. Both are
/// carried into `<new home>\WebView2` (contents, so
/// `EBWebView` lands where the runtime expects it)
/// BEFORE any WebView is created. Best-effort per file:
/// a locked file counts as failed in the report and the
/// source is left in place — this migration never
/// removes anything. An existing destination profile is
/// never clobbered.
/// Marker names for the beside-exe WebView2 migration
///, kept in the destination
/// home: `webview-migration.pending` while a copy is
/// incomplete, `webview-migration.done` once one has
/// completed cleanly.
pub const WEBVIEW_MIGRATION_PENDING_NAME: &str = "webview-migration.pending";
/// See [`WEBVIEW_MIGRATION_PENDING_NAME`].
pub const WEBVIEW_MIGRATION_DONE_NAME: &str = "webview-migration.done";

pub fn migrate_beside_exe_webview(exe_dir: &Path, dest_home: &Path) -> (bool, MigrationReport) {
    let mut report = MigrationReport::default();
    let mut attempted = false;
    // long roots get the
    // extended-length form for the file operations.
    let exe_dir_fs = migration_fs_path(exe_dir);
    let dest_home_fs = migration_fs_path(dest_home);
    let exe_dir = &exe_dir_fs;
    let dest_home = &dest_home_fs;
    let dest_wv = dest_home.join("WebView2");
    let candidates: [(PathBuf, PathBuf); 2] = [
        (exe_dir.join("Pico.exe.WebView2"), dest_wv.clone()),
        (exe_dir.join("EBWebView"), dest_wv.join("EBWebView")),
    ];
    // through 0.41.0 the only
    // stand-down guard was "the EBWebView directory
    // exists at the destination" — but the copy CREATES
    // that directory before copying any file, so one
    // interrupted or locked-file attempt left an empty or
    // partial profile that blocked every retry forever
    // (and blocked the second candidate in the same run).
    // The migration now keeps the main migration's marker
    // discipline: stand down only on a recorded CLEAN
    // completion, or when a destination profile exists
    // that this migration did not start (a live profile —
    // never clobbered). A leftover pending marker means
    // the partial tree is ours: resume it.
    let done_marker = dest_home.join(WEBVIEW_MIGRATION_DONE_NAME);
    if done_marker.is_file() {
        return (attempted, report);
    }
    let pending_marker = dest_home.join(WEBVIEW_MIGRATION_PENDING_NAME);
    if dest_wv.join("EBWebView").is_dir() && !pending_marker.is_file() {
        return (attempted, report);
    }
    if !candidates.iter().any(|(src, _)| src.is_dir()) {
        return (attempted, report);
    }
    let _ = std::fs::create_dir_all(dest_home);
    let _ = std::fs::write(&pending_marker, b"pico webview migration in progress\n");
    for (src, dst) in candidates {
        if !src.is_dir() {
            continue;
        }
        // The second candidate is the fallback spelling
        // of the same profile: it runs only when the
        // first delivered no files at all. (REMASTER
        // 04-F11 re-check: a zero-file first candidate
        // copies nothing, so the two spellings can never
        // mix content in the destination; the fallback is
        // deliberate and pinned by the 0.41.1 F3 test.)
        if attempted && report.profile_files > 0 {
            break;
        }
        attempted = true;
        copy_tree_rooted(&src, &dst, exe_dir, &mut report, false);
    }
    if attempted && report.failed == 0 {
        let _ = std::fs::write(&done_marker, b"pico webview migration complete\n");
        let _ = std::fs::remove_file(&pending_marker);
    }
    (attempted, report)
}
/// Flush a just-copied file to disk (Front
/// A F9). The handle is opened for writing because
/// `sync_all` needs write access on Windows (the 0.40.2
/// lesson from `copy_atomic`).
fn sync_copied_file(path: &Path) -> std::io::Result<()> {
    let f = std::fs::OpenOptions::new().write(true).open(path)?;
    f.sync_all()
}

/// Copy one file atomically: write to a per-process temp
/// sibling, fsync, then rename over the destination, so a
/// crash or a second concurrent instance can never leave a
/// torn file at the real path (the fsync is
/// A5-8 — rename alone publishes whatever the OS
/// had buffered, which a power loss can still tear).
fn copy_atomic(src: &Path, dst: &Path) -> std::io::Result<()> {
    let name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "state.json".to_string());
    let tmp = dst.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    let copied = (|| -> std::io::Result<()> {
        std::fs::copy(src, &tmp)?;
        // `fs::copy` copies the source's
        // permissions, so a read-only source would make the
        // copy itself read-only — the destination would be
        // born poisoned even with the 0.34.1 clearing below.
        // Clear the attribute on the temp, before it is
        // published under the real name.
        clear_readonly(&tmp);
        {
            // the sync handle must be opened
            // with WRITE access. On Windows `sync_all` is
            // FlushFileBuffers, which requires a GENERIC_WRITE
            // handle; the read-only `File::open` used here
            // before failed with access denied on Windows
            // every time, so the migration's state copy could
            // never complete there — while passing every test
            // on the Linux build host, where fsync accepts a
            // read-only fd.
            let f = std::fs::OpenOptions::new().write(true).open(&tmp)?;
            f.sync_all()?;
        }
        // a previous partial
        // migration can leave the destination state.json
        // READ-ONLY (fs::copy copies the source's permissions);
        // on Windows a rename over a read-only destination
        // fails with access denied, so every retry would fail
        // forever even after the original cause cleared. Clear
        // the attribute first, best-effort. (The Windows
        // read-only rename semantics are reasoned from the
        // platform docs, not verifiable on the Linux build
        // host, where rename ignores the file's mode.)
        clear_readonly(dst);
        // Revamp 09 (G1+G2): durable, retried replace —
        // the shared helper (see `core::persist`). The
        // migration's state.json copy is the completion
        // marker the whole retry discipline keys on, so
        // its rename is exactly the one that must not
        // silently roll back after a power loss.
        crate::core::persist::durable_replace(&tmp, dst)
    })();
    if copied.is_err() {
        // a leftover temp is named exactly like
        // a `save_to` temp, and the loader promotes a complete
        // temp as the newest intent — a failed migration copy
        // must not become the state after the migration
        // report said the copy was withheld. Best-effort
        // cleanup; the copy's own error is the one returned.
        let _ = std::fs::remove_file(&tmp);
    }
    copied
}

/// Best-effort: if `path` exists and is read-only, clear
/// its read-only attribute (0.34.1 retry-poisoning fix).
/// The `set_readonly(false)` call is the point — on
/// Windows it clears exactly the one attribute; the
/// clippy lint against it assumes a unix mode rewrite,
/// which `Permissions::set_readonly` is not.
#[allow(clippy::permissions_set_readonly_false)]
pub(crate) fn clear_readonly(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.permissions().readonly() {
            let mut perms = meta.permissions();
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
}

/// Deepest directory nesting `copy_tree` will follow
/// a pathological or hostile profile
/// tree (nested junctions, a self-similar backup) must not
/// recurse without bound; entries past the cap are skipped
/// and counted like every other skip.
const COPY_TREE_MAX_DEPTH: usize = 32;

/// Test-only convenience (0.34.1): the performer calls
/// `copy_tree_rooted` with the migration source root; the
/// in-module pins call this wrapper, whose detail paths
/// are relative to the tree root itself.
#[cfg(test)]
fn copy_tree(src: &Path, dst: &Path, report: &mut MigrationReport) {
    copy_tree_at_depth(src, dst, src, report, 0, false)
}

/// The migration performer's entry: detail paths are
/// relative to the migration SOURCE root, so a profile
/// file reads `WebView2/...` in the log (0.34.1).
/// `missing_only` is the performer's fill
/// discipline: directories are still created, but a file
/// that already exists at the destination is skipped
/// (kind "(exists)"), never rewound.
fn copy_tree_rooted(
    src: &Path,
    dst: &Path,
    root: &Path,
    report: &mut MigrationReport,
    missing_only: bool,
) {
    copy_tree_at_depth(src, dst, root, report, 0, missing_only)
}

fn copy_tree_at_depth(
    src: &Path,
    dst: &Path,
    root: &Path,
    report: &mut MigrationReport,
    depth: usize,
    missing_only: bool,
) {
    // depth cap — deeper entries are
    // skipped (and counted), never followed.
    if depth > COPY_TREE_MAX_DEPTH {
        // 0.34.1: the skip is itemized, with its reason.
        report.note_skip("profile dir (depth cap)", migration_rel(root, src));
        return;
    }
    if let Err(e) = std::fs::create_dir_all(dst) {
        // 0.34.1: the error is captured, not discarded.
        report.note_failure("profile dir", migration_rel(root, src), e);
        return;
    }
    let entries = match std::fs::read_dir(src) {
        Ok(entries) => entries,
        Err(e) => {
            report.note_failure("profile dir", migration_rel(root, src), e);
            return;
        }
    };
    for entry in entries {
        // a per-entry read_dir error is
        // counted as skipped — through v27 `flatten()` dropped
        // them silently and the report overstated the copy.
        // (0.34.1: the entry has no name to itemize, so the
        // detail names the directory being read.)
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                report.note_failure("entry", migration_rel(root, src), e);
                continue;
            }
        };
        let (s, d) = (entry.path(), dst.join(entry.file_name()));
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(e) => {
                report.note_failure("entry", migration_rel(root, &s), e);
                continue;
            }
        };
        if kind.is_dir() {
            copy_tree_at_depth(&s, &d, root, report, depth + 1, missing_only);
        } else if kind.is_file() && missing_only && d.exists() {
            // the fill never rewinds a live
            // destination file (see copy_tree_rooted).
            report.note_skip("(exists)", migration_rel(root, &s));
        } else if kind.is_file() {
            match std::fs::copy(&s, &d) {
                // `fs::copy` copies the source's
                // permissions — clear a read-only attribute on
                // the NEW copy, so the portable profile is not
                // born read-only (the 0.34.1 fix below only
                // clears a PRE-EXISTING destination on retry).
                Ok(_) => {
                    clear_readonly(&d);
                    // the copy is
                    // not done when the OS accepts the bytes —
                    // a verified copy authorizes deleting the
                    // only other one, so the file is synced
                    // before it counts (the A5-8 discipline
                    // copy_atomic already had; the tree copy
                    // never did). A sync failure is a copy
                    // failure.
                    match sync_copied_file(&d) {
                        Ok(()) => report.profile_files += 1,
                        Err(e) => {
                            report.note_failure("profile file", migration_rel(root, &s), e);
                        }
                    }
                }
                Err(first) => {
                    // a
                    // partial earlier copy may have left
                    // the destination READ-ONLY (fs::copy
                    // copies the source's permissions); on
                    // Windows the retry then fails with
                    // access denied forever, even after the
                    // original lock clears. If a destination
                    // exists, clear its read-only attribute
                    // and retry ONCE; a successful retry is
                    // a copy, not a failure, and a failed
                    // retry records the SECOND error. (The
                    // Windows semantics are reasoned, not
                    // verifiable on the Linux build host.)
                    if d.exists() {
                        clear_readonly(&d);
                        match std::fs::copy(&s, &d) {
                            // same born-read-only
                            // clearing as the first-copy arm.
                            Ok(_) => {
                                clear_readonly(&d);
                                match sync_copied_file(&d) {
                                    Ok(()) => report.profile_files += 1,
                                    Err(e) => {
                                        report.note_failure(
                                            "profile file",
                                            migration_rel(root, &s),
                                            e,
                                        );
                                    }
                                }
                            }
                            Err(second) => {
                                report.note_failure(
                                    "profile file",
                                    migration_rel(root, &s),
                                    second,
                                );
                            }
                        }
                    } else {
                        report.note_failure("profile file", migration_rel(root, &s), first);
                    }
                }
            }
        } else {
            // symlinks and exotic entries
            // are not copied, but they are COUNTED — through
            // v28 they vanished silently and the report (and
            // now the completion marker) overstated the copy.
            // 0.34.1: itemized as pure skips (error None),
            // with the reason in the kind.
            if kind.is_symlink() {
                report.note_skip("profile entry (symlink)", migration_rel(root, &s));
            } else {
                report.note_skip("profile entry (exotic)", migration_rel(root, &s));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pico-migrate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("mkdir: {e}"));
        dir
    }

    #[test]
    fn copy_tree_depth_cap_skips_deep_entries() {
        // A5-L10: nesting past the cap is skipped (counted),
        // shallow files still copy.
        let dir = scratch("copydepth");
        let src = dir.join("src");
        let dst = dir.join("dst");
        std::fs::create_dir_all(&src).unwrap_or_else(|e| panic!("mkdir src: {e}"));
        std::fs::write(src.join("top.txt"), "top").unwrap_or_else(|e| panic!("write top: {e}"));
        let mut deep = src.clone();
        for _ in 0..40 {
            deep = deep.join("d");
        }
        std::fs::create_dir_all(&deep).unwrap_or_else(|e| panic!("mkdir deep: {e}"));
        std::fs::write(deep.join("bottom.txt"), "bottom")
            .unwrap_or_else(|e| panic!("write bottom: {e}"));
        let mut report = MigrationReport::default();
        copy_tree(&src, &dst, &mut report);
        assert!(dst.join("top.txt").is_file(), "shallow file copies");
        assert!(report.skipped > 0, "deep entries counted as skipped");
        let mut copied_deep = dst.clone();
        for _ in 0..40 {
            copied_deep = copied_deep.join("d");
        }
        assert!(
            !copied_deep.join("bottom.txt").exists(),
            "the file past the depth cap must not be copied"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn copy_tree_skips_symlink_dirs() {
        // A5-L10 companion: a symlinked directory is an exotic
        // entry — counted as skipped, never followed.
        let dir = scratch("copysymlink");
        let src = dir.join("src");
        let dst = dir.join("dst");
        let real = dir.join("real");
        std::fs::create_dir_all(&src).unwrap_or_else(|e| panic!("mkdir src: {e}"));
        std::fs::create_dir_all(&real).unwrap_or_else(|e| panic!("mkdir real: {e}"));
        std::fs::write(real.join("x.txt"), "x").unwrap_or_else(|e| panic!("write: {e}"));
        std::os::unix::fs::symlink(&real, src.join("link"))
            .unwrap_or_else(|e| panic!("symlink: {e}"));
        let mut report = MigrationReport::default();
        copy_tree(&src, &dst, &mut report);
        assert!(report.skipped >= 1, "symlink counted as skipped");
        assert!(!dst.join("link").join("x.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------
    // per-item migration details.
    // -----------------------------------------------------------------

    #[test]
    fn copy_tree_details_name_a_failed_file() {
        // A directory squatting the destination makes the
        // file copy fail portably (the v29 test's shape, at
        // copy_tree level): the failure is itemized with the
        // file's root-relative path and the captured error,
        // and the counters stay consistent with the details
        // (one failure = failed 1, skipped 1, one detail).
        let dir = scratch("detailfail");
        let src = dir.join("src");
        let dst = dir.join("dst");
        std::fs::create_dir_all(src.join("sub")).unwrap_or_else(|e| panic!("mkdir src: {e}"));
        std::fs::write(src.join("sub").join("Cookies"), b"cookies")
            .unwrap_or_else(|e| panic!("write: {e}"));
        std::fs::write(src.join("ok.txt"), b"ok").unwrap_or_else(|e| panic!("write: {e}"));
        std::fs::create_dir_all(dst.join("sub").join("Cookies"))
            .unwrap_or_else(|e| panic!("squat: {e}"));
        let mut report = MigrationReport::default();
        copy_tree(&src, &dst, &mut report);
        assert_eq!(report.profile_files, 1, "the clean file still copies");
        assert_eq!(report.failed, 1, "{report:?}");
        assert_eq!(report.skipped, 1, "{report:?}");
        assert_eq!(report.details.len(), 1, "{report:?}");
        let detail = &report.details[0];
        assert_eq!(detail.kind, "profile file");
        assert_eq!(detail.path, "sub/Cookies");
        assert!(
            detail.error.as_deref().is_some_and(|e| !e.is_empty()),
            "the failure detail carries the captured error: {detail:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn copy_tree_details_name_a_symlink_skip_without_an_error() {
        // A pure skip is itemized with error None (it is
        // deliberate, not a failure) and never moves the
        // failed counter.
        let dir = scratch("detailskip");
        let src = dir.join("src");
        let dst = dir.join("dst");
        let real = dir.join("real");
        std::fs::create_dir_all(&src).unwrap_or_else(|e| panic!("mkdir src: {e}"));
        std::fs::create_dir_all(&real).unwrap_or_else(|e| panic!("mkdir real: {e}"));
        std::fs::write(real.join("x.txt"), "x").unwrap_or_else(|e| panic!("write: {e}"));
        std::os::unix::fs::symlink(&real, src.join("link"))
            .unwrap_or_else(|e| panic!("symlink: {e}"));
        let mut report = MigrationReport::default();
        copy_tree(&src, &dst, &mut report);
        assert_eq!(report.failed, 0, "{report:?}");
        assert_eq!(report.skipped, 1, "{report:?}");
        assert_eq!(report.details.len(), 1, "{report:?}");
        let detail = &report.details[0];
        assert!(
            detail.kind.contains("symlink"),
            "the skip detail names its reason: {detail:?}"
        );
        assert_eq!(detail.path, "link");
        assert_eq!(detail.error, None, "a deliberate skip has no error");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_tree_details_name_the_depth_cap_skip() {
        // Past the depth cap, the skip detail names the
        // capped directory with the reason in its kind and
        // no error — and it stays a pure skip (failed 0 for
        // the capped entry itself).
        let dir = scratch("detaildepth");
        let src = dir.join("src");
        let dst = dir.join("dst");
        std::fs::create_dir_all(&src).unwrap_or_else(|e| panic!("mkdir src: {e}"));
        let mut deep = src.clone();
        for _ in 0..40 {
            deep = deep.join("d");
        }
        std::fs::create_dir_all(&deep).unwrap_or_else(|e| panic!("mkdir deep: {e}"));
        let mut report = MigrationReport::default();
        copy_tree(&src, &dst, &mut report);
        assert_eq!(report.failed, 0, "{report:?}");
        let cap_details: Vec<&MigrationDetail> = report
            .details
            .iter()
            .filter(|d| d.kind.contains("depth cap"))
            .collect();
        assert_eq!(cap_details.len(), 1, "{report:?}");
        assert_eq!(cap_details[0].error, None);
        assert!(
            report.details.len() == report.skipped,
            "every counted item is itemized exactly once: {report:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_tree_retries_once_over_a_readonly_destination() {
        // a destination a
        // partial earlier copy left read-only must not doom
        // every retry. The stale read-only file is replaced
        // by the fresh copy and counts as a copy, not a
        // failure. (On hosts where the first copy already
        // succeeds — e.g. a privileged test runner — the
        // same outcome assertions hold trivially.)
        let dir = scratch("retrypoison");
        let src = dir.join("src");
        let dst = dir.join("dst");
        std::fs::create_dir_all(&src).unwrap_or_else(|e| panic!("mkdir src: {e}"));
        std::fs::create_dir_all(&dst).unwrap_or_else(|e| panic!("mkdir dst: {e}"));
        std::fs::write(src.join("f.txt"), b"fresh").unwrap_or_else(|e| panic!("write src: {e}"));
        let stale = dst.join("f.txt");
        std::fs::write(&stale, b"stale").unwrap_or_else(|e| panic!("write dst: {e}"));
        let mut perms = std::fs::metadata(&stale).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&stale, perms).unwrap_or_else(|e| panic!("readonly: {e}"));
        let mut report = MigrationReport::default();
        copy_tree(&src, &dst, &mut report);
        assert_eq!(report.failed, 0, "{report:?}");
        assert_eq!(report.profile_files, 1, "{report:?}");
        assert!(report.details.is_empty(), "{report:?}");
        assert_eq!(
            std::fs::read(&stale).unwrap_or_else(|e| panic!("read back: {e}")),
            b"fresh",
            "the fresh bytes replaced the stale read-only file"
        );
        // Leave the tree removable on every platform.
        clear_readonly(&stale);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_destination_is_read_only() {
        let dir =
            std::env::temp_dir().join(format!("pico-remaster-classify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        assert!(matches!(classify_destination(&path), DestState::Absent));
        std::fs::write(&path, "{torn").unwrap();
        assert!(matches!(classify_destination(&path), DestState::Corrupt));
        assert!(
            path.exists(),
            "the probe must NOT quarantine the corrupt file"
        );
        assert!(
            !dir.join("state.json.corrupt").exists(),
            "no quarantine sibling is created by a probe"
        );
        std::fs::write(&path, r#"{"version":3,"theme":"dark","recents":[]}"#).unwrap();
        assert!(matches!(classify_destination(&path), DestState::Live));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
