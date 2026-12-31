//! Resolving a local path into a servable (folder, name) pair —
//! the shared core of EVERY file-open entry point: recent files,
//! the file picker, drag-and-drop, argv, and address-bar paths
//! all land here through the app's `open_path`.
//!
//! The check below joins onto the *folder*, and
//! `tests/action_tests.rs::resolve_file_points_at_the_file_itself`
//! pins the file case against real files on disk.

use std::path::{Path, PathBuf};

use crate::core::addr::is_safe_local_path;

/// A path resolved to the folder the static server should serve
/// and the name of the file inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedOpen {
    /// Folder to register as a server root.
    pub folder: PathBuf,
    /// File name within `folder`.
    pub rel: String,
    /// `folder.join(rel)` — the file that will actually be served.
    pub file: PathBuf,
}

/// Why a local path could not be resolved for opening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenResolveError {
    /// UNC / device-namespace path, refused lexically (before any
    /// filesystem call could trigger network authentication).
    UnsafePath,
    /// `canonicalize` failed (missing file, permissions, …).
    CannotResolve(String),
    /// The path has no parent folder to serve from.
    NoParent,
    /// The resolved target (e.g. a directory's index.html) is not
    /// a file on disk.
    MissingFile(PathBuf),
}

/// Resolve `path` (a file or a directory) into its servable parts.
///
/// Order is a security property: the lexical UNC/device gate runs
/// BEFORE `canonicalize` (mere resolution of a UNC path can make
/// Windows authenticate to a hostile server), and the canonical
/// result is re-gated before it is used.
pub fn resolve_open_target(path: &Path) -> Result<ResolvedOpen, OpenResolveError> {
    if !is_safe_local_path(path) {
        return Err(OpenResolveError::UnsafePath);
    }
    let canonical =
        std::fs::canonicalize(path).map_err(|e| OpenResolveError::CannotResolve(e.to_string()))?;
    if !is_safe_local_path(&canonical) {
        return Err(OpenResolveError::UnsafePath);
    }
    let (folder, rel) = if canonical.is_dir() {
        (canonical, "index.html".to_string())
    } else if let Some(parent) = canonical.parent() {
        // Never lossy-convert the name: a non-Unicode name
        // would reconstruct a DIFFERENT file (the sibling
        // literally named with replacement characters).
        // Refuse honestly instead of serving the wrong file.
        let name = match canonical.file_name() {
            Some(n) => n.to_str().map(str::to_owned).ok_or_else(|| {
                OpenResolveError::CannotResolve("non-Unicode file name".to_string())
            })?,
            None => String::new(),
        };
        (parent.to_path_buf(), name)
    } else {
        return Err(OpenResolveError::NoParent);
    };
    // The target is FOLDER.join(rel).
    let file = folder.join(&rel);
    if !file.is_file() {
        return Err(OpenResolveError::MissingFile(file));
    }
    Ok(ResolvedOpen { folder, rel, file })
}
