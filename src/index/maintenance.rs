//! Index storage composition analytics, FTS5/SQLite compaction (`optimize`), integrity checks,
//! and directory-prefix cleanup for [`Store`].

use std::fs;
use std::path::Path;
use std::time::Instant;

use rusqlite::OptionalExtension;

use super::{normalize_path, OptimizeReport, StorageBreakdown, Store};
use crate::errkind::{AppError, ErrorKind};

impl Store {
    /// Returns a read-only storage composition breakdown of the SQLite index database
    /// (dead freelist pages, FTS5 `docs_data` segments/bytes, metadata, vectors, and orphans).
    pub fn storage_breakdown(&self) -> Result<StorageBreakdown, AppError> {
        let db_file = Path::new(&self.db_label);
        let file_bytes = fs::metadata(db_file).map(|m| m.len()).unwrap_or(0);
        let wal_bytes = fs::metadata(format!("{}-wal", db_file.display()))
            .map(|m| m.len())
            .unwrap_or(0);
        let total_bytes = file_bytes.saturating_add(wal_bytes);

        let page_size: u64 = self
            .conn
            .query_row("PRAGMA page_size;", [], |r| r.get::<_, i64>(0))
            .unwrap_or(4096)
            .max(512) as u64;
        let page_count: u64 = self
            .conn
            .query_row("PRAGMA page_count;", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as u64;
        let freelist_pages: u64 = self
            .conn
            .query_row("PRAGMA freelist_count;", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as u64;
        let freelist_bytes = freelist_pages.saturating_mul(page_size);
        let freelist_pct = if page_count > 0 {
            ((freelist_pages as f64 / page_count as f64) * 10_000.0).round() / 100.0
        } else {
            0.0
        };
        let auto_vacuum_code: i64 = self
            .conn
            .query_row("PRAGMA auto_vacuum;", [], |r| r.get(0))
            .unwrap_or(0);
        let auto_vacuum_mode = match auto_vacuum_code {
            1 => "full",
            2 => "incremental",
            _ => "none",
        }
        .to_string();

        let fts_pgsz: u64 = self
            .conn
            .query_row(
                "SELECT CAST(v AS INTEGER) FROM docs_config WHERE k = 'pgsz'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .unwrap_or(None)
            .unwrap_or(4050)
            .max(64) as u64;

        let (fts_data_rows, fts_data_bytes): (usize, u64) = self
            .conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(block)), 0) FROM docs_data",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?.max(0) as usize,
                        r.get::<_, i64>(1)?.max(0) as u64,
                    ))
                },
            )
            .unwrap_or((0, 0));

        let fts_segments: usize = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM docs_data WHERE id >= 10 AND (id & 4294967295) = 1",
                [],
                |r| Ok(r.get::<_, i64>(0)?.max(0) as usize),
            )
            .unwrap_or(0);

        let fts_idx_bytes: u64 = self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(segid) + LENGTH(term) + LENGTH(pgno)), 0) FROM docs_idx",
                [],
                |r| Ok(r.get::<_, i64>(0)?.max(0) as u64),
            )
            .unwrap_or(0);

        let fts_docsize_bytes: u64 = self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(sz)), 0) FROM docs_docsize",
                [],
                |r| Ok(r.get::<_, i64>(0)?.max(0) as u64),
            )
            .unwrap_or(0);

        let files_meta_bytes: u64 = self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(path) + LENGTH(COALESCE(fast_hash, '')) + LENGTH(COALESCE(error_kind, '')) + LENGTH(COALESCE(error_msg, ''))), 0) FROM files",
                [],
                |r| Ok(r.get::<_, i64>(0)?.max(0) as u64),
            )
            .unwrap_or(0);

        let vectors_bytes: u64 = self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(vec)), 0) FROM doc_vectors",
                [],
                |r| Ok(r.get::<_, i64>(0)?.max(0) as u64),
            )
            .unwrap_or(0);

        let orphan_media: usize = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM media_meta WHERE file_id NOT IN (SELECT id FROM files)",
                [],
                |r| Ok(r.get::<_, i64>(0)?.max(0) as usize),
            )
            .unwrap_or(0);
        let orphan_vecs: usize = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM doc_vectors WHERE file_id NOT IN (SELECT id FROM files)",
                [],
                |r| Ok(r.get::<_, i64>(0)?.max(0) as usize),
            )
            .unwrap_or(0);

        Ok(StorageBreakdown {
            file_bytes,
            wal_bytes,
            total_bytes,
            page_size,
            page_count,
            freelist_pages,
            freelist_bytes,
            freelist_pct,
            auto_vacuum_mode,
            fts_pgsz,
            fts_data_bytes,
            fts_data_rows,
            fts_segments,
            fts_idx_bytes,
            fts_docsize_bytes,
            files_meta_bytes,
            vectors_bytes,
            orphan_rows: orphan_media.saturating_add(orphan_vecs),
        })
    }

    /// Compacts FTS5 inverted segments, prunes orphan rows, enables `auto_vacuum=INCREMENTAL`,
    /// truncates WAL, and runs `VACUUM` without altering the database schema or tokenizer version.
    pub fn optimize(&mut self) -> Result<OptimizeReport, AppError> {
        let t0 = Instant::now();
        let db_file = Path::new(&self.db_label);
        let measure_size = |p: &Path| -> u64 {
            let main_sz = fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            let wal_sz = fs::metadata(format!("{}-wal", p.display()))
                .map(|m| m.len())
                .unwrap_or(0);
            main_sz.saturating_add(wal_sz)
        };
        let before_bytes = measure_size(db_file);
        let page_size: u64 = self
            .conn
            .query_row("PRAGMA page_size;", [], |r| r.get::<_, i64>(0))
            .unwrap_or(4096)
            .max(512) as u64;
        let freelist_pages_before: u64 = self
            .conn
            .query_row("PRAGMA freelist_count;", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as u64;
        let freelist_bytes_before = freelist_pages_before.saturating_mul(page_size);
        let fts_rows_before: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM docs_data", [], |r| {
                Ok(r.get::<_, i64>(0)?.max(0) as usize)
            })
            .unwrap_or(0);
        let fts_segments_before: usize = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM docs_data WHERE id >= 10 AND (id & 4294967295) = 1",
                [],
                |r| Ok(r.get::<_, i64>(0)?.max(0) as usize),
            )
            .unwrap_or(0);

        let _ = self.conn.busy_timeout(std::time::Duration::from_secs(15));
        let pruned_media = self
            .conn
            .execute(
                "DELETE FROM media_meta WHERE file_id NOT IN (SELECT id FROM files)",
                [],
            )
            .unwrap_or(0);
        let pruned_vecs = self
            .conn
            .execute(
                "DELETE FROM doc_vectors WHERE file_id NOT IN (SELECT id FROM files)",
                [],
            )
            .unwrap_or(0);
        let _ = self.conn.execute(
            "DELETE FROM query_history WHERE id NOT IN (SELECT id FROM query_history ORDER BY used_at DESC LIMIT 500)",
            [],
        );

        let batch_res = self.conn.execute_batch(
            "INSERT INTO docs(docs) VALUES('optimize');
             PRAGMA optimize;
             PRAGMA wal_checkpoint(TRUNCATE);
             PRAGMA auto_vacuum=INCREMENTAL;
             VACUUM;
             PRAGMA wal_checkpoint(TRUNCATE);",
        );
        let _ = self.conn.busy_timeout(std::time::Duration::from_secs(30));
        batch_res
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "optimize database", err))?;

        let fts_rows_after: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM docs_data", [], |r| {
                Ok(r.get::<_, i64>(0)?.max(0) as usize)
            })
            .unwrap_or(0);
        let fts_segments_after: usize = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM docs_data WHERE id >= 10 AND (id & 4294967295) = 1",
                [],
                |r| Ok(r.get::<_, i64>(0)?.max(0) as usize),
            )
            .unwrap_or(0);
        let after_bytes = measure_size(db_file);
        let saved_bytes = before_bytes.saturating_sub(after_bytes);
        let saved_pct = if before_bytes > 0 {
            ((saved_bytes as f64 / before_bytes as f64) * 10_000.0).round() / 100.0
        } else {
            0.0
        };
        Ok(OptimizeReport {
            before_bytes,
            after_bytes,
            saved_bytes,
            saved_pct,
            fts_rows_before,
            fts_rows_after,
            fts_segments_before,
            fts_segments_after,
            freelist_bytes_before,
            orphans_pruned: pruned_media.saturating_add(pruned_vecs),
            elapsed_ms: (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
        })
    }

    /// Runs SQLite `PRAGMA quick_check` and returns `"ok"` on a healthy database.
    pub fn quick_integrity_check(&self) -> Result<String, AppError> {
        let mut stmt = self.conn.prepare("PRAGMA quick_check;").map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "prepare quick_check", err)
        })?;
        let mut rows = stmt
            .query([])
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "run quick_check", err))?;
        let mut messages = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "read quick_check", err))?
        {
            let msg: String = row.get(0).unwrap_or_default();
            messages.push(msg);
        }
        if messages.is_empty() {
            Ok("ok".to_string())
        } else {
            Ok(messages.join("; "))
        }
    }

    /// Removes all tracked files nested strictly inside a vanished/renamed directory path.
    pub(super) fn delete_files_under_dir(&mut self, dir: &Path) -> Result<usize, AppError> {
        let mut prefix = normalize_path(dir).to_string_lossy().into_owned();
        while prefix.ends_with('\\') || prefix.ends_with('/') {
            prefix.pop();
        }
        if prefix.is_empty() {
            return Ok(0);
        }
        let sep = std::path::MAIN_SEPARATOR;
        let like_escaped = format!("{prefix}{sep}")
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("{like_escaped}%");
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM files WHERE path LIKE ?1 ESCAPE '\\'")
            .map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "query dir prefix rows", err)
            })?;
        let ids: Vec<i64> = stmt
            .query_map([&pattern], |row| row.get(0))
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "map dir prefix rows", err))?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);
        if ids.is_empty() {
            Ok(0)
        } else {
            self.delete_file_ids(&ids)
        }
    }
}
