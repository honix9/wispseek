//! Consistent WAL-safe index backup, integrity-verified restore, and cross-PC migration.
//!
//! Creates a single portable `.zip` archive containing:
//! - `manifest.json`: schema/tokenizer version, doc counts, roots, and exact `index.db` SHA-256
//! - `index.db`: transactionally consistent SQLite snapshot created via `VACUUM INTO`
//! - `config.json` (optional): user GUI preferences if present alongside `index.db`
//!   (machine-local `index.db.token` is deliberately excluded for security).

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::errkind::{AppError, ErrorKind};
use crate::index::{clear_vector_cache, Store};
use crate::tokenizer::TOKENIZER_VERSION;
use crate::updater::sha256_file;

/// Current backup archive format version.
pub const BACKUP_FORMAT_VERSION: u32 = 1;

/// Metadata embedded as `manifest.json` inside every WispSeek backup archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    /// Archive manifest schema version (currently `1`).
    pub format_version: u32,
    /// WispSeek version that created the backup.
    pub wispseek_version: String,
    /// UNIX creation timestamp in seconds.
    pub created_at_unix: u64,
    /// SQLite index schema version (must be `"3"`).
    pub schema_version: String,
    /// Tokenizer version recorded in `meta`.
    pub tokenizer_version: String,
    /// Count of successfully indexed full-text files.
    pub indexed_files: usize,
    /// Total searchable document rows (full-text + filename-only).
    pub docs: usize,
    /// Configured indexed root folders recorded in `roots`.
    pub roots: Vec<String>,
    /// Lowercase hex SHA-256 digest of `index.db` inside the archive.
    pub sha256_db: String,
    /// True if `config.json` was bundled in the archive.
    pub has_config: bool,
}

/// Summary returned by [`export_backup_archive`].
#[derive(Debug, Clone, Serialize)]
pub struct BackupReport {
    /// Final written `.zip` archive path.
    pub archive_path: String,
    /// Final compressed archive size in bytes.
    pub archive_bytes: u64,
    /// Uncompressed compacted SQLite snapshot size in bytes.
    pub db_snapshot_bytes: u64,
    /// Embedded archive manifest.
    pub manifest: BackupManifest,
}

/// Summary returned by [`restore_backup_archive`].
#[derive(Debug, Clone, Serialize)]
pub struct RestoreReport {
    /// Restored target SQLite database path.
    pub db_path: String,
    /// Verified manifest from the backup archive.
    pub manifest: BackupManifest,
    /// Number of root directory rows rewritten via `remap_roots`.
    pub remapped_roots: usize,
    /// Number of indexed file path rows rewritten via `remap_roots`.
    pub remapped_files: usize,
    /// Whether `config.json` was restored alongside `db_path`.
    pub config_restored: bool,
    /// Whether `PRAGMA integrity_check` returned `ok` on the restored DB.
    pub integrity_ok: bool,
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn unique_temp_path(parent: &Path, prefix: &str, ext: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    parent.join(format!("{prefix}_{}_{nanos}.{ext}", std::process::id()))
}

/// Exports a WAL-consistent, compacted, SHA-256-verified backup `.zip` of `db_path`
/// (and optional sibling `config.json`) without blocking concurrent read-only searches.
pub fn export_backup_archive(
    db_path: &Path,
    out_zip_path: &Path,
) -> Result<BackupReport, AppError> {
    if !db_path.is_file() {
        return Err(AppError::new(
            ErrorKind::Io,
            format!("Index database not found: {}", db_path.display()),
        ));
    }
    if let Some(parent) = out_zip_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                AppError::with_source(ErrorKind::Io, "create backup output directory", e)
            })?;
        }
    }

    let work_dir = out_zip_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let snap_db = unique_temp_path(work_dir, ".wispseek_snap", "db");
    let tmp_zip = unique_temp_path(work_dir, ".wispseek_backup", "zip.tmp");

    let result = (|| -> Result<BackupReport, AppError> {
        // 1) Create a 100% WAL-consistent, compacted standalone snapshot via SQLite VACUUM INTO.
        let src_conn = Connection::open(db_path).map_err(|e| {
            AppError::with_source(ErrorKind::Io, "open source index DB for backup", e)
        })?;
        let _ = src_conn.execute_batch("PRAGMA busy_timeout=30000;");
        let escaped_snap = snap_db.to_string_lossy().replace('\'', "''");
        src_conn
            .execute(&format!("VACUUM INTO '{escaped_snap}'"), [])
            .map_err(|e| AppError::with_source(ErrorKind::Internal, "SQLite VACUUM INTO", e))?;
        drop(src_conn);

        // 2) Verify snapshot integrity and collect metadata.
        let snap_store = Store::open_readonly(&snap_db)?;
        if !snap_store.integrity_check()? {
            return Err(AppError::new(
                ErrorKind::Internal,
                "Backup snapshot failed SQLite PRAGMA integrity_check",
            ));
        }
        let status = snap_store.status()?;
        let schema_version = {
            let c = Connection::open(&snap_db).map_err(|e| {
                AppError::with_source(ErrorKind::Internal, "inspect snapshot meta", e)
            })?;
            c.query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap_or_else(|_| "3".to_string())
        };
        drop(snap_store);

        let db_snapshot_bytes = fs::metadata(&snap_db)
            .map_err(|e| AppError::with_source(ErrorKind::Io, "stat snapshot DB", e))?
            .len();
        let sha256_db = sha256_file(&snap_db).map_err(|e| AppError::new(ErrorKind::Io, e))?;

        let sibling_config = db_path.parent().map(|p| p.join("config.json"));
        let config_bytes = sibling_config
            .as_deref()
            .filter(|p| p.is_file())
            .and_then(|p| fs::read(p).ok());

        let manifest = BackupManifest {
            format_version: BACKUP_FORMAT_VERSION,
            wispseek_version: env!("CARGO_PKG_VERSION").to_string(),
            created_at_unix: unix_now_secs(),
            schema_version,
            tokenizer_version: status.tokenizer_version.clone(),
            indexed_files: status.indexed,
            docs: status.docs,
            roots: status.roots.clone(),
            sha256_db,
            has_config: config_bytes.is_some(),
        };

        // 3) Package into deflated ZIP archive atomically.
        {
            let file = File::create(&tmp_zip).map_err(|e| {
                AppError::with_source(ErrorKind::Io, "create temporary backup archive", e)
            })?;
            let mut zip = ZipWriter::new(file);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

            let manifest_json = serde_json::to_vec_pretty(&manifest).map_err(|e| {
                AppError::with_source(ErrorKind::Internal, "serialize backup manifest", e)
            })?;
            zip.start_file("manifest.json", opts)
                .map_err(|e| AppError::new(ErrorKind::Io, format!("zip manifest: {e}")))?;
            zip.write_all(&manifest_json)
                .map_err(|e| AppError::with_source(ErrorKind::Io, "write manifest.json", e))?;

            zip.start_file("index.db", opts)
                .map_err(|e| AppError::new(ErrorKind::Io, format!("zip index.db: {e}")))?;
            let mut snap_in = File::open(&snap_db)
                .map_err(|e| AppError::with_source(ErrorKind::Io, "read snapshot DB", e))?;
            io::copy(&mut snap_in, &mut zip)
                .map_err(|e| AppError::with_source(ErrorKind::Io, "stream index.db into zip", e))?;

            if let Some(cfg) = config_bytes {
                zip.start_file("config.json", opts)
                    .map_err(|e| AppError::new(ErrorKind::Io, format!("zip config.json: {e}")))?;
                zip.write_all(&cfg)
                    .map_err(|e| AppError::with_source(ErrorKind::Io, "write config.json", e))?;
            }

            zip.finish()
                .map_err(|e| AppError::new(ErrorKind::Io, format!("finalize backup zip: {e}")))?;
        }

        if out_zip_path.exists() {
            let _ = fs::remove_file(out_zip_path);
        }
        fs::rename(&tmp_zip, out_zip_path).map_err(|e| {
            AppError::with_source(ErrorKind::Io, "move completed backup archive into place", e)
        })?;
        let archive_bytes = fs::metadata(out_zip_path)
            .map_err(|e| AppError::with_source(ErrorKind::Io, "stat final backup archive", e))?
            .len();

        Ok(BackupReport {
            archive_path: out_zip_path.to_string_lossy().into_owned(),
            archive_bytes,
            db_snapshot_bytes,
            manifest,
        })
    })();

    let _ = fs::remove_file(&snap_db);
    if result.is_err() {
        let _ = fs::remove_file(&tmp_zip);
    }
    result
}

/// Reads and validates `manifest.json` from a WispSeek backup archive without extracting `index.db`.
pub fn inspect_backup_archive(zip_path: &Path) -> Result<BackupManifest, AppError> {
    let file = File::open(zip_path)
        .map_err(|e| AppError::with_source(ErrorKind::Io, "open backup archive", e))?;
    let mut zip = ZipArchive::new(file)
        .map_err(|e| AppError::new(ErrorKind::Parse, format!("invalid backup ZIP: {e}")))?;
    let mut mf = zip.by_name("manifest.json").map_err(|_| {
        AppError::new(
            ErrorKind::Parse,
            "Backup archive is missing manifest.json (not a WispSeek backup)",
        )
    })?;
    let mut buf = String::new();
    mf.read_to_string(&mut buf)
        .map_err(|e| AppError::with_source(ErrorKind::Io, "read manifest.json", e))?;
    let manifest: BackupManifest = serde_json::from_str(&buf)
        .map_err(|e| AppError::with_source(ErrorKind::Parse, "parse manifest.json", e))?;
    if manifest.format_version != BACKUP_FORMAT_VERSION {
        return Err(AppError::new(
            ErrorKind::Parse,
            format!(
                "Unsupported backup format version {} (expected {})",
                manifest.format_version, BACKUP_FORMAT_VERSION
            ),
        ));
    }
    Ok(manifest)
}

/// Restores a verified WispSeek backup archive to `target_db_path`, optionally rewriting root &
/// file path prefixes for cross-PC migration without rebuilding the FTS5 index.
pub fn restore_backup_archive(
    zip_path: &Path,
    target_db_path: &Path,
    remap_roots: &[(String, String)],
) -> Result<RestoreReport, AppError> {
    let manifest = inspect_backup_archive(zip_path)?;
    if manifest.schema_version != "3" {
        return Err(AppError::new(
            ErrorKind::Parse,
            format!(
                "Incompatible backup schema_version '{}' (expected '3')",
                manifest.schema_version
            ),
        ));
    }
    if manifest.tokenizer_version != TOKENIZER_VERSION {
        return Err(AppError::new(
            ErrorKind::Parse,
            format!(
                "Incompatible backup tokenizer '{}' (expected '{}')",
                manifest.tokenizer_version, TOKENIZER_VERSION
            ),
        ));
    }

    let target_dir = target_db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(target_dir)
        .map_err(|e| AppError::with_source(ErrorKind::Io, "create restore target directory", e))?;

    let staged_db = unique_temp_path(target_dir, ".wispseek_restore", "db");
    let result = (|| -> Result<RestoreReport, AppError> {
        // 1) Extract index.db + optional config.json from archive.
        let mut config_bytes: Option<Vec<u8>> = None;
        {
            let file = File::open(zip_path)
                .map_err(|e| AppError::with_source(ErrorKind::Io, "open backup archive", e))?;
            let mut zip = ZipArchive::new(file)
                .map_err(|e| AppError::new(ErrorKind::Parse, format!("invalid backup ZIP: {e}")))?;

            {
                let mut db_entry = zip.by_name("index.db").map_err(|_| {
                    AppError::new(ErrorKind::Parse, "Backup archive is missing index.db")
                })?;
                let mut out = File::create(&staged_db).map_err(|e| {
                    AppError::with_source(ErrorKind::Io, "create staged restore DB", e)
                })?;
                io::copy(&mut db_entry, &mut out).map_err(|e| {
                    AppError::with_source(ErrorKind::Io, "extract index.db from backup", e)
                })?;
                out.sync_all().map_err(|e| {
                    AppError::with_source(ErrorKind::Io, "fsync staged restore DB", e)
                })?;
            }

            if let Ok(mut cfg_entry) = zip.by_name("config.json") {
                let mut buf = Vec::new();
                if cfg_entry.read_to_end(&mut buf).is_ok()
                    && serde_json::from_slice::<serde_json::Value>(&buf).is_ok()
                {
                    config_bytes = Some(buf);
                }
            };
        }

        // 2) Verify exact SHA-256 digest before touching anything on disk.
        let actual_sha = sha256_file(&staged_db).map_err(|e| AppError::new(ErrorKind::Io, e))?;
        if !actual_sha.eq_ignore_ascii_case(manifest.sha256_db.trim()) {
            return Err(AppError::new(
                ErrorKind::Parse,
                format!(
                    "Backup SHA-256 mismatch (corrupted or tampered archive): expected {}, got {}",
                    manifest.sha256_db, actual_sha
                ),
            ));
        }

        // 3) Verify SQLite integrity & apply optional cross-PC root/file path remapping in place.
        let (remapped_roots, remapped_files, integrity_ok) = {
            let mut conn = Connection::open(&staged_db).map_err(|e| {
                AppError::with_source(ErrorKind::Internal, "open staged restore DB", e)
            })?;
            let ok: String = conn
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .map_err(|e| {
                    AppError::with_source(ErrorKind::Internal, "integrity_check staged DB", e)
                })?;
            if ok != "ok" {
                return Err(AppError::new(
                    ErrorKind::Parse,
                    format!("Restored DB failed SQLite integrity_check: {ok}"),
                ));
            }

            let mut r_cnt = 0usize;
            let mut f_cnt = 0usize;
            let clean_remaps: Vec<(String, String)> = remap_roots
                .iter()
                .map(|(old, new)| (trim_trailing_seps(old), trim_trailing_seps(new)))
                .filter(|(old, new)| !old.is_empty() && !new.is_empty() && !paths_eq(old, new))
                .collect();

            if !clean_remaps.is_empty() {
                let tx = conn.transaction().map_err(|e| {
                    AppError::with_source(ErrorKind::Internal, "begin migration remap tx", e)
                })?;
                // Rewrite roots table
                let existing_roots: Vec<(i64, String)> = {
                    let mut st = tx
                        .prepare("SELECT id, path FROM roots")
                        .map_err(|e| AppError::with_source(ErrorKind::Internal, "read roots", e))?;
                    let rows = st
                        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                        .map_err(|e| AppError::with_source(ErrorKind::Internal, "map roots", e))?;
                    rows.flatten().collect()
                };
                for (id, p) in existing_roots {
                    if let Some(new_p) = remap_path_prefix(&p, &clean_remaps) {
                        tx.execute(
                            "UPDATE OR IGNORE roots SET path = ?1 WHERE id = ?2",
                            rusqlite::params![new_p, id],
                        )
                        .map_err(|e| {
                            AppError::with_source(ErrorKind::Internal, "update root path", e)
                        })?;
                        r_cnt += 1;
                    }
                }

                // Rewrite files table (zero FTS5 rebuild — rowid & docs remain 100% intact!)
                let existing_files: Vec<(i64, String)> = {
                    let mut st = tx
                        .prepare("SELECT id, path FROM files")
                        .map_err(|e| AppError::with_source(ErrorKind::Internal, "read files", e))?;
                    let rows = st
                        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                        .map_err(|e| AppError::with_source(ErrorKind::Internal, "map files", e))?;
                    rows.flatten().collect()
                };
                {
                    let mut upd = tx
                        .prepare("UPDATE files SET path = ?1 WHERE id = ?2")
                        .map_err(|e| {
                            AppError::with_source(ErrorKind::Internal, "prepare file remap", e)
                        })?;
                    for (id, p) in existing_files {
                        if let Some(new_p) = remap_path_prefix(&p, &clean_remaps) {
                            upd.execute(rusqlite::params![new_p, id]).map_err(|e| {
                                AppError::with_source(ErrorKind::Internal, "update file path", e)
                            })?;
                            f_cnt += 1;
                        }
                    }
                }
                tx.commit().map_err(|e| {
                    AppError::with_source(ErrorKind::Internal, "commit migration remap tx", e)
                })?;
            }

            // Ensure WAL mode is active cleanly and checkpoint before swap.
            let _ = conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_checkpoint(TRUNCATE);");
            (r_cnt, f_cnt, true)
        };

        // Remove any temp WAL/SHM generated next to staged_db before swap.
        let _ = fs::remove_file(format!("{}-wal", staged_db.display()));
        let _ = fs::remove_file(format!("{}-shm", staged_db.display()));

        // 4) Safely swap into target_db_path (remove stale WAL/SHM, keep one .pre-restore.bak safety copy).
        let _ = fs::remove_file(format!("{}-wal", target_db_path.display()));
        let _ = fs::remove_file(format!("{}-shm", target_db_path.display()));
        if target_db_path.exists() {
            let bak = PathBuf::from(format!("{}.pre-restore.bak", target_db_path.display()));
            let _ = fs::remove_file(&bak);
            fs::rename(target_db_path, &bak).map_err(|e| {
                AppError::with_source(
                    ErrorKind::Io,
                    "backup existing index.db before restore (ensure no other WispSeek process locks it)",
                    e,
                )
            })?;
        }
        fs::rename(&staged_db, target_db_path).map_err(|e| {
            AppError::with_source(ErrorKind::Io, "move restored index.db into place", e)
        })?;

        let mut config_restored = false;
        if let Some(cfg) = config_bytes {
            let cfg_dst = target_dir.join("config.json");
            if fs::write(&cfg_dst, cfg).is_ok() {
                config_restored = true;
            }
        }

        clear_vector_cache();

        Ok(RestoreReport {
            db_path: target_db_path.to_string_lossy().into_owned(),
            manifest,
            remapped_roots,
            remapped_files,
            config_restored,
            integrity_ok,
        })
    })();

    if result.is_err() {
        let _ = fs::remove_file(&staged_db);
        let _ = fs::remove_file(format!("{}-wal", staged_db.display()));
        let _ = fs::remove_file(format!("{}-shm", staged_db.display()));
    }
    result
}

fn trim_trailing_seps(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= 3 && trimmed.ends_with(":\\") {
        return trimmed.to_string();
    }
    trimmed.trim_end_matches(['\\', '/']).to_string()
}

fn paths_eq(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a.eq_ignore_ascii_case(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Rewrites `path` if it matches one of the `(old_prefix, new_prefix)` migration mappings at a
/// path boundary (`\`, `/`, `!` for archive virtual paths, or exact match).
pub fn remap_path_prefix(path: &str, remaps: &[(String, String)]) -> Option<String> {
    for (old, new) in remaps {
        if path.len() < old.len() {
            continue;
        }
        let head = &path[..old.len()];
        let matches = {
            #[cfg(windows)]
            {
                head.eq_ignore_ascii_case(old)
            }
            #[cfg(not(windows))]
            {
                head == old
            }
        };
        if !matches {
            continue;
        }
        let rest = &path[old.len()..];
        if rest.is_empty()
            || rest.starts_with('\\')
            || rest.starts_with('/')
            || rest.starts_with('!')
        {
            return Some(format!("{new}{rest}"));
        }
    }
    None
}
