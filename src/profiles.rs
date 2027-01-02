//! Multi-database profile isolation (Default / Work / Personal / custom profiles).
//!
//! Each profile stores its own independent SQLite `index.db` and `config.json` under
//! `<base_data_dir>/profiles/<name>/` (with `"default"` mapped to `<base_data_dir>/index.db`
//! for 100% backward compatibility). Switching profiles swaps the active DB handle cleanly
//! without rebuilding any existing index.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::errkind::{AppError, ErrorKind};

/// Canonical default profile name (maps directly to `<base_data_dir>/index.db`).
pub const DEFAULT_PROFILE: &str = "default";
/// Built-in Work profile name.
pub const WORK_PROFILE: &str = "work";
/// Built-in Personal profile name.
pub const PERSONAL_PROFILE: &str = "personal";

/// Metadata describing an isolated WispSeek index profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProfileInfo {
    /// Safe ASCII identifier (`default`, `work`, `personal`, or custom `[a-z0-9_-]`).
    pub name: String,
    /// Chinese display label.
    pub label_zh: String,
    /// English display label.
    pub label_en: String,
    /// Absolute path to this profile's isolated SQLite `index.db`.
    pub db_path: PathBuf,
    /// True if `db_path` already exists on disk.
    pub initialized: bool,
}

/// Returns the default OS data root for WispSeek (`%LOCALAPPDATA%\WispSeek` on Windows).
pub fn default_data_root() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local).join("WispSeek");
        }
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        return PathBuf::from(home).join(".wispseek");
    }
    PathBuf::from(".wispseek")
}

/// Validates and normalizes a profile name (`[a-z0-9_-]{1,32}`, blocking path traversal).
pub fn sanitize_profile_name(raw: &str) -> Result<String, AppError> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty() || norm.len() > 32 {
        return Err(AppError::new(
            ErrorKind::Parse,
            format!("Invalid profile name '{raw}': must be 1..=32 ASCII characters"),
        ));
    }
    if !norm
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err(AppError::new(
            ErrorKind::Parse,
            format!(
                "Invalid profile name '{raw}': only a-z, 0-9, '-' and '_' are allowed (no path separators)"
            ),
        ));
    }
    Ok(norm)
}

/// Resolves the isolated SQLite `index.db` path for `profile` under `base_data_dir`.
pub fn resolve_profile_db_path(base_data_dir: &Path, profile: &str) -> Result<PathBuf, AppError> {
    let name = sanitize_profile_name(profile)?;
    if name == DEFAULT_PROFILE {
        Ok(base_data_dir.join("index.db"))
    } else {
        Ok(base_data_dir.join("profiles").join(name).join("index.db"))
    }
}

/// Lists built-in (`default`, `work`, `personal`) plus any custom profiles discovered under
/// `<base_data_dir>/profiles/`.
pub fn list_profiles(base_data_dir: &Path) -> Vec<ProfileInfo> {
    let mut out = vec![
        build_info(base_data_dir, DEFAULT_PROFILE, "默认库", "Default"),
        build_info(base_data_dir, WORK_PROFILE, "工作库", "Work"),
        build_info(base_data_dir, PERSONAL_PROFILE, "个人库", "Personal"),
    ];
    let prof_root = base_data_dir.join("profiles");
    if let Ok(rd) = fs::read_dir(&prof_root) {
        let mut custom: Vec<String> = rd
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().to_str().map(|s| s.to_ascii_lowercase()))
            .filter(|n| {
                n != DEFAULT_PROFILE
                    && n != WORK_PROFILE
                    && n != PERSONAL_PROFILE
                    && sanitize_profile_name(n).is_ok()
            })
            .collect();
        custom.sort();
        custom.dedup();
        for name in custom {
            let label = name.clone();
            out.push(build_info(base_data_dir, &name, &label, &label));
        }
    }
    out
}

fn build_info(base: &Path, name: &str, zh: &str, en: &str) -> ProfileInfo {
    let db_path = resolve_profile_db_path(base, name).unwrap_or_else(|_| base.join("index.db"));
    ProfileInfo {
        name: name.to_string(),
        label_zh: zh.to_string(),
        label_en: en.to_string(),
        initialized: db_path.is_file(),
        db_path,
    }
}

/// Reads the persisted active GUI profile name (defaults to `"default"`).
pub fn load_active_profile_name(base_data_dir: &Path) -> String {
    fs::read_to_string(base_data_dir.join("active_profile.txt"))
        .ok()
        .and_then(|s| sanitize_profile_name(&s).ok())
        .unwrap_or_else(|| DEFAULT_PROFILE.to_string())
}

/// Persists the active GUI profile name under `<base_data_dir>/active_profile.txt`.
pub fn save_active_profile_name(base_data_dir: &Path, profile: &str) -> Result<String, AppError> {
    let name = sanitize_profile_name(profile)?;
    fs::create_dir_all(base_data_dir)
        .map_err(|e| AppError::with_source(ErrorKind::Io, "create data dir", e))?;
    fs::write(
        base_data_dir.join("active_profile.txt"),
        format!("{name}\n"),
    )
    .map_err(|e| AppError::with_source(ErrorKind::Io, "save active profile", e))?;
    Ok(name)
}
