//! Content-hash duplicate file detection, retention policy advisor, and safe Recycle Bin cleanup.
//!
//! Shared between GUI duplicate governance (`dedup_ui`) and programmatic callers:
//! - Pre-filters by exact file size in SQLite, skips archive members (`!/`), cloud placeholders,
//!   and secret files, then verifies exact byte identity with streaming SHA-256.
//! - Recommends which copy to keep under either `Newest` or `ShortestCleanPath`.
//! - Moves redundant copies strictly to the OS Recycle Bin (never permanent unlink), refusing
//!   directories, archive virtual paths, cloud placeholders, and SQLite index databases.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::errkind::AppError;
use crate::index::Store;
use crate::updater::sha256_file;

/// Retention strategy used to recommend which copy in each identical-content group to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub enum KeepPolicy {
    /// Keep the most recently modified copy (breaking ties by cleaner & shorter path).
    #[default]
    Newest,
    /// Keep the shortest path in a clean working directory (breaking ties by newest mtime).
    ShortestCleanPath,
}

/// One file member inside a byte-identical duplicate group.
#[derive(Debug, Clone, Serialize)]
pub struct DuplicateEntry {
    pub id: i64,
    pub path: String,
    pub size: u64,
    pub mtime: f64,
    pub is_noise_path: bool,
    pub is_recommended_keep: bool,
}

/// A confirmed byte-identical group of 2 or more files sharing the exact same size and SHA-256.
#[derive(Debug, Clone, Serialize)]
pub struct DuplicateGroup {
    pub sha256: String,
    pub size: u64,
    pub entries: Vec<DuplicateEntry>,
    pub recommended_keep_idx: usize,
    pub reclaimable_bytes: u64,
}

/// Aggregate result returned by [`find_duplicate_groups`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct DuplicateScanReport {
    pub groups: Vec<DuplicateGroup>,
    pub total_redundant_files: usize,
    pub total_reclaimable_bytes: u64,
    pub scanned_candidates: usize,
}

/// Outcome of moving redundant files to the OS Recycle Bin.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RecycleOutcome {
    pub moved: Vec<PathBuf>,
    pub skipped: Vec<(PathBuf, String)>,
    pub failed: Vec<(PathBuf, String)>,
}

fn is_noise_or_copy_path(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    low.contains("kingsoft\\office6\\backup")
        || low.contains("kingsoft/office6/backup")
        || low.contains("\\office6\\backup\\")
        || low.contains("/office6/backup/")
        || low.contains("wechat files")
        || low.contains("xwechat_files")
        || low.contains("\\cache\\")
        || low.contains("/cache/")
        || low.contains("\\temp\\")
        || low.contains("/temp/")
        || low.contains("副本")
        || low.contains("(1)")
        || low.contains("（1）")
        || low.contains("_copy")
}

/// Recomputes which entry is marked `is_recommended_keep` under `policy`.
pub fn apply_keep_policy(group: &mut DuplicateGroup, policy: KeepPolicy) {
    if group.entries.is_empty() {
        group.recommended_keep_idx = 0;
        return;
    }
    let best_idx = group
        .entries
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| match policy {
            KeepPolicy::Newest => b
                .mtime
                .total_cmp(&a.mtime)
                .then_with(|| a.is_noise_path.cmp(&b.is_noise_path))
                .then_with(|| a.path.len().cmp(&b.path.len()))
                .then_with(|| a.path.cmp(&b.path)),
            KeepPolicy::ShortestCleanPath => a
                .is_noise_path
                .cmp(&b.is_noise_path)
                .then_with(|| a.path.len().cmp(&b.path.len()))
                .then_with(|| b.mtime.total_cmp(&a.mtime))
                .then_with(|| a.path.cmp(&b.path)),
        })
        .map(|(i, _)| i)
        .unwrap_or(0);

    group.recommended_keep_idx = best_idx;
    for (idx, e) in group.entries.iter_mut().enumerate() {
        e.is_recommended_keep = idx == best_idx;
    }
}

/// Re-applies `policy` across all groups in `report` in-place (instant, zero disk I/O).
pub fn reapply_keep_policy(report: &mut DuplicateScanReport, policy: KeepPolicy) {
    for g in &mut report.groups {
        apply_keep_policy(g, policy);
    }
}

/// Collects all non-recommended (redundant) file paths across `report`.
pub fn collect_redundant_paths(report: &DuplicateScanReport) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(report.total_redundant_files);
    for g in &report.groups {
        for e in &g.entries {
            if !e.is_recommended_keep {
                out.push(PathBuf::from(&e.path));
            }
        }
    }
    out
}

/// Scans indexed files in `store` for byte-identical duplicate groups using size pre-bucketing
/// followed by streaming SHA-256 verification.
pub fn find_duplicate_groups(
    store: &Store,
    max_groups: usize,
    min_size_bytes: u64,
    policy: KeepPolicy,
) -> Result<DuplicateScanReport, AppError> {
    let cap_groups = max_groups.clamp(1, 500);
    let buckets = store.list_same_size_file_buckets(min_size_bytes.max(1), cap_groups * 3)?;

    let mut report = DuplicateScanReport::default();
    for (size, candidates) in buckets {
        if report.groups.len() >= cap_groups {
            break;
        }
        let mut by_sha: HashMap<String, Vec<DuplicateEntry>> = HashMap::new();
        for (id, path, mtime) in candidates {
            report.scanned_candidates += 1;
            if path.contains("!/") {
                continue;
            }
            let p = Path::new(&path);
            if !p.is_file()
                || crate::scanner::is_cloud_placeholder_path(p)
                || crate::secrets::sensitive_path_reason(p).is_some()
            {
                continue;
            }
            // Verify live size still matches DB before hashing
            let Ok(meta) = std::fs::metadata(p) else {
                continue;
            };
            if meta.len() != size {
                continue;
            }
            let Ok(sha) = sha256_file(p) else {
                continue;
            };
            by_sha.entry(sha).or_default().push(DuplicateEntry {
                id,
                path: path.clone(),
                size,
                mtime,
                is_noise_path: is_noise_or_copy_path(&path),
                is_recommended_keep: false,
            });
        }

        for (sha256, entries) in by_sha {
            if entries.len() < 2 {
                continue;
            }
            let redundant = entries.len() - 1;
            let reclaimable_bytes = size.saturating_mul(redundant as u64);
            let mut group = DuplicateGroup {
                sha256,
                size,
                entries,
                recommended_keep_idx: 0,
                reclaimable_bytes,
            };
            apply_keep_policy(&mut group, policy);
            report.total_redundant_files += redundant;
            report.total_reclaimable_bytes = report
                .total_reclaimable_bytes
                .saturating_add(reclaimable_bytes);
            report.groups.push(group);
            if report.groups.len() >= cap_groups {
                break;
            }
        }
    }

    report.groups.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then_with(|| b.entries.len().cmp(&a.entries.len()))
    });
    Ok(report)
}

fn validate_recycle_target(path: &Path) -> Result<(), String> {
    let raw = path.to_string_lossy();
    if raw.contains("!/") {
        return Err("cannot recycle virtual archive member".to_string());
    }
    let low = raw.to_ascii_lowercase();
    if low.ends_with(".db")
        || low.ends_with(".db-wal")
        || low.ends_with(".db-shm")
        || low.ends_with(".sqlite")
    {
        return Err("protected index database file".to_string());
    }
    if !path.is_file() {
        return Err("file does not exist or is a directory".to_string());
    }
    if crate::scanner::is_cloud_placeholder_path(path) {
        return Err("cloud placeholder file skipped".to_string());
    }
    Ok(())
}

/// Moves `paths` strictly to the OS Recycle Bin (NEVER permanent deletion).
///
/// On Windows, calls `SHFileOperationW` with `FO_DELETE` and `FOF_ALLOWUNDO | FOF_NOCONFIRMATION |
/// FOF_SILENT | FOF_NOERRORUI`. Refuses directories, archive members, cloud placeholders, and
/// SQLite index files.
pub fn move_paths_to_recycle_bin(paths: &[PathBuf]) -> RecycleOutcome {
    let mut outcome = RecycleOutcome::default();
    for path in paths {
        if let Err(reason) = validate_recycle_target(path) {
            outcome.skipped.push((path.clone(), reason));
            continue;
        }
        match move_one_to_recycle_bin(path) {
            Ok(()) => outcome.moved.push(path.clone()),
            Err(err) => outcome.failed.push((path.clone(), err)),
        }
    }
    outcome
}

#[cfg(windows)]
fn move_one_to_recycle_bin(path: &Path) -> Result<(), String> {
    use std::ptr::null_mut;
    use windows_sys::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE,
        SHFILEOPSTRUCTW,
    };

    // SHFileOperationW requires double-NUL-terminated UTF-16 path list.
    let mut wide: Vec<u16> = path.to_string_lossy().encode_utf16().collect();
    wide.push(0);
    wide.push(0);

    let mut op = SHFILEOPSTRUCTW {
        hwnd: null_mut(),
        wFunc: FO_DELETE,
        pFrom: wide.as_ptr(),
        pTo: std::ptr::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16,
        fAnyOperationsAborted: 0,
        hNameMappings: null_mut(),
        lpszProgressTitle: std::ptr::null(),
    };

    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc == 0 && op.fAnyOperationsAborted == 0 {
        Ok(())
    } else {
        Err(format!("SHFileOperationW recycle failed (code={rc})"))
    }
}

#[cfg(not(windows))]
fn move_one_to_recycle_bin(path: &Path) -> Result<(), String> {
    // Best-effort FreeDesktop Trash on Unix-like systems (never permanent unlink).
    let home = std::env::var_os("HOME").ok_or_else(|| "HOME not set for Trash".to_string())?;
    let trash_files = PathBuf::from(home).join(".local/share/Trash/files");
    std::fs::create_dir_all(&trash_files).map_err(|e| format!("create trash dir failed: {e}"))?;
    let fname = path
        .file_name()
        .ok_or_else(|| "invalid filename".to_string())?;
    let mut dst = trash_files.join(fname);
    if dst.exists() {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        dst = trash_files.join(format!("{}_{ts}", fname.to_string_lossy()));
    }
    std::fs::rename(path, &dst).map_err(|e| format!("move to Trash failed: {e}"))
}
