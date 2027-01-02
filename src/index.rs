//! Disk-friendly local SQLite FTS5 index store, incremental scanner, config store, and query executor.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use regex::RegexBuilder;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::cjk_seg::{classify_cjk_match, is_boundary_checkable_cjk_term, CjkMatchKind};
use crate::errkind::{AppError, ErrorKind};
use crate::extractor::{extract_text_file, route_extractor, ExtractorKind, DEFAULT_MAX_BYTES};
use crate::media::ImageMetadata;
use crate::power::{query_power_state, HEAVY_FILE_THRESHOLD_BYTES};
use crate::query::{compile_query, extract_inline_modifiers, QueryError};
use crate::rerank::{
    dot_product_f32_bytes, embed_query, embed_texts_with_timeout, encode_compact_i8_vec,
    l2_normalize, parse_loopback_endpoint, rerank_hits_rrf, SemanticConfig, COMPACT_VEC_Q8_MAGIC,
};
use crate::scanner::{scan_roots_with_control, ScanConfig, ScannedFile};
use crate::subproc::{
    current_worker_executable, run_subprocess_extract, ArchiveEntry, PersistentWorker,
    DEFAULT_SUBPROC_TIMEOUT,
};
use crate::tokenizer::{
    contains_any_whole_term, filename_fts_tokens, fts_tokens, highlight_regex_span, highlight_span,
    highlight_span_strict, TOKENIZER_VERSION,
};

/// Default minimum image size (8 KiB per SPEC §7) to skip tiny icons/thumbnails during OCR.
pub const DEFAULT_MIN_IMAGE_BYTES: u64 = 8 * 1024;

/// Size threshold above which `--fast-hash` hashes the first and last 64 KiB of a file.
const FAST_HASH_THRESHOLD_BYTES: u64 = 1024 * 1024;
const FAST_HASH_WINDOW_BYTES: usize = 64 * 1024;

/// Status value for an indexed file with searchable content.
pub const STATUS_OK: i64 = 0;
/// Status value for a skipped file (unsupported format or binary).
pub const STATUS_SKIPPED: i64 = 1;
/// Status value for a file that failed extraction with an error.
pub const STATUS_ERROR: i64 = 2;

/// Number of filename-only fallback files committed per transaction (ultra-fast zero-body lane).
const NAME_ONLY_BATCH_CHUNK_SIZE: usize = 2_000;
/// Number of pure-text/code files committed per transaction (in-process high-throughput lane).
const TEXT_FAST_BATCH_CHUNK_SIZE: usize = 512;
/// Number of Office/PDF/Archive documents processed per persistent-worker batch for responsive progress & cancel.
const DOC_WORKER_BATCH_CHUNK_SIZE: usize = 64;
/// Periodic non-blocking WAL checkpoint cadence (in committed rows) to prevent WAL bloat on huge scans.
const WAL_CHECKPOINT_INTERVAL: usize = 5_000;

/// Maximum bytes read from disk when generating a context snippet on demand.
const SNIPPET_READ_LIMIT: usize = 256 * 1024;

/// Default snippet context window on each side of a matched term (in characters).
const DEFAULT_SNIPPET_WINDOW: usize = 80;

const SCHEMA_SQL: &str = r#"
PRAGMA auto_vacuum=INCREMENTAL;
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
PRAGMA temp_store=MEMORY;
PRAGMA cache_size=-4000;
PRAGMA mmap_size=33554432;
PRAGMA busy_timeout=30000;

CREATE TABLE IF NOT EXISTS meta(
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS roots(
  id INTEGER PRIMARY KEY,
  path TEXT UNIQUE NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS exclusions(
  kind TEXT NOT NULL,
  value TEXT NOT NULL,
  PRIMARY KEY(kind, value)
);

CREATE TABLE IF NOT EXISTS settings(
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS query_history(
  id INTEGER PRIMARY KEY,
  query TEXT UNIQUE NOT NULL,
  used_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS files(
  id INTEGER PRIMARY KEY,
  path TEXT UNIQUE NOT NULL,
  size INTEGER NOT NULL DEFAULT 0,
  mtime REAL NOT NULL DEFAULT 0,
  inode INTEGER NOT NULL DEFAULT 0,
  ext_group TEXT NOT NULL DEFAULT '',
  fast_hash TEXT,
  status INTEGER NOT NULL DEFAULT 0,
  error_kind TEXT,
  error_msg TEXT,
  indexed_at INTEGER NOT NULL DEFAULT 0
);

CREATE VIRTUAL TABLE IF NOT EXISTS docs USING fts5(
  path UNINDEXED,
  name_tokens,
  tokens,
  content='',
  contentless_delete=1,
  tokenize='unicode61'
);

CREATE TABLE IF NOT EXISTS media_meta(
  file_id INTEGER PRIMARY KEY,
  width INTEGER NOT NULL DEFAULT 0,
  height INTEGER NOT NULL DEFAULT 0,
  taken_at TEXT,
  camera TEXT
);

CREATE TABLE IF NOT EXISTS saved_views(
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  query TEXT NOT NULL,
  ext_group TEXT NOT NULL DEFAULT '',
  ext TEXT NOT NULL DEFAULT '',
  sort_by TEXT NOT NULL DEFAULT 'relevance',
  name_only INTEGER NOT NULL DEFAULT 0,
  regex_mode INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS doc_vectors(
  file_id INTEGER NOT NULL,
  chunk_idx INTEGER NOT NULL DEFAULT 0,
  model TEXT NOT NULL,
  dim INTEGER NOT NULL,
  mtime REAL NOT NULL DEFAULT 0,
  vec BLOB NOT NULL,
  PRIMARY KEY(file_id, chunk_idx, model)
);
CREATE INDEX IF NOT EXISTS idx_doc_vectors_model ON doc_vectors(model);
"#;

/// Feature toggles controlling which format categories are enabled during indexing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnabledFormats {
    /// Index plain text and source code files.
    pub text: bool,
    /// Index Office documents (`.docx`, `.xlsx`, `.pptx`, ODF, EPUB, RTF).
    pub office: bool,
    /// Index PDF documents.
    pub pdf: bool,
    /// Index inner text files inside `.zip` archives.
    pub archive: bool,
    /// Run isolated offline OCR on images and scanned (image-only) PDFs (off by default).
    pub image_ocr: bool,
}

impl Default for EnabledFormats {
    fn default() -> Self {
        Self {
            text: true,
            office: true,
            pdf: true,
            archive: true,
            image_ocr: false,
        }
    }
}

impl EnabledFormats {
    /// Reports whether the given [`ExtractorKind`] is currently enabled.
    pub fn allows(&self, kind: ExtractorKind) -> bool {
        match kind {
            ExtractorKind::Text => self.text,
            ExtractorKind::Office => self.office,
            ExtractorKind::Pdf => self.pdf,
            ExtractorKind::Archive => self.archive,
            ExtractorKind::Image => self.image_ocr,
        }
    }
}

/// Human-readable JSON configuration snapshot exported from or imported into SQLite.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExportedConfig {
    /// Configured root directories.
    pub roots: Vec<String>,
    /// Custom excluded directory names persisted by the user.
    pub exclude_dirs: Vec<String>,
    /// Custom excluded file extensions persisted by the user.
    pub exclude_exts: Vec<String>,
    /// Key-value settings persisted in `settings`.
    pub settings: BTreeMap<String, String>,
}

/// Statistics returned after an indexing scan pass.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct ScanStats {
    /// Total regular files observed across configured roots.
    pub seen: usize,
    /// Newly indexed files added to FTS5.
    pub indexed: usize,
    /// Existing files whose content changed and were re-indexed.
    pub updated: usize,
    /// Files skipped because their format is unsupported, disabled, or binary.
    pub skipped: usize,
    /// Previously indexed files deleted from the index because they vanished from disk.
    pub removed: usize,
    /// Files that encountered I/O or parse errors during scanning/extraction.
    pub errors: usize,
    /// Heavy files (image OCR or >=4 MiB) deferred because the machine is on battery power.
    #[serde(default)]
    pub deferred_heavy: usize,
    /// True if the scan stopped early due to user cancellation (committed batches preserved).
    #[serde(default)]
    pub cancelled: bool,
}

/// Active lane during a two-speed incremental scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ScanPhase {
    /// Directory discovery walk (fast metadata scan before committing batches).
    Discovering,
    /// Fast lane: plain text, code, Office/WPS/OFD/ebooks, and standard PDFs.
    FastLane,
    /// Slow lane: image OCR and heavy files (>= 4 MiB).
    SlowLane,
}

/// Live progress snapshot emitted between committed scan batches.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ScanProgress {
    /// Current processing lane (`FastLane` runs to completion before `SlowLane`).
    pub phase: ScanPhase,
    /// Number of changed files processed so far across both lanes.
    pub done: usize,
    /// Total changed files queued across both lanes.
    pub total: usize,
    /// Cumulative newly indexed files.
    pub indexed: usize,
    /// Cumulative updated files.
    pub updated: usize,
    /// Cumulative skipped files.
    pub skipped: usize,
    /// Current processing throughput in files/second.
    pub rate_fps: f64,
}

/// Read-only storage composition analysis returned by [`Store::storage_breakdown`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StorageBreakdown {
    /// Main SQLite database file size on disk (bytes).
    pub file_bytes: u64,
    /// Companion `-wal` file size on disk (bytes).
    pub wal_bytes: u64,
    /// Combined `file_bytes + wal_bytes` (bytes).
    pub total_bytes: u64,
    /// SQLite page size (bytes, typically 4096).
    pub page_size: u64,
    /// Total allocated SQLite pages.
    pub page_count: u64,
    /// Free (dead) pages waiting to be reclaimed by VACUUM / incremental_vacuum.
    pub freelist_pages: u64,
    /// Bytes occupied by dead freelist pages (`freelist_pages * page_size`).
    pub freelist_bytes: u64,
    /// Percentage of allocated pages currently on the freelist (`0.0..=100.0`).
    pub freelist_pct: f64,
    /// Current SQLite `auto_vacuum` mode (`"none"`, `"full"`, `"incremental"`).
    pub auto_vacuum_mode: String,
    /// Effective FTS5 `pgsz` block target (bytes, SQLite FTS5 default 4050).
    pub fts_pgsz: u64,
    /// Sum of `LENGTH(block)` across FTS5 `docs_data` inverted index blocks (bytes).
    pub fts_data_bytes: u64,
    /// Number of rows in `docs_data` (lower after FTS5 merge + pgsz=3800 packing).
    pub fts_data_rows: usize,
    /// Approximate number of active FTS5 b-tree segments in `docs_data`.
    pub fts_segments: usize,
    /// Sum of raw bytes in FTS5 `docs_idx` b-tree index table.
    pub fts_idx_bytes: u64,
    /// Sum of raw bytes in FTS5 `docs_docsize` table.
    pub fts_docsize_bytes: u64,
    /// Sum of text metadata bytes stored in `files` (paths, hashes, error strings).
    pub files_meta_bytes: u64,
    /// Sum of raw vector blob bytes stored in `doc_vectors`.
    pub vectors_bytes: u64,
    /// Count of orphaned rows in `media_meta` / `doc_vectors` referencing deleted `files`.
    pub orphan_rows: usize,
}

/// Space reclamation and FTS5 compaction report returned by [`Store::optimize`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OptimizeReport {
    /// Database file size before compaction (bytes).
    pub before_bytes: u64,
    /// Database file size after FTS5 merge + WAL truncate + VACUUM (bytes).
    pub after_bytes: u64,
    /// Net bytes reclaimed (`before_bytes.saturating_sub(after_bytes)`).
    pub saved_bytes: u64,
    /// Percentage of disk footprint reclaimed (`0.0..=100.0`).
    pub saved_pct: f64,
    /// Number of FTS5 `docs_data` rows before compaction.
    pub fts_rows_before: usize,
    /// Number of FTS5 `docs_data` rows after full segment merge.
    pub fts_rows_after: usize,
    /// Number of active FTS5 segments before compaction.
    pub fts_segments_before: usize,
    /// Number of active FTS5 segments after compaction (1 or 0 when empty).
    pub fts_segments_after: usize,
    /// Dead freelist bytes present before compaction.
    pub freelist_bytes_before: u64,
    /// Orphaned metadata/vector rows pruned during compaction.
    pub orphans_pruned: usize,
    /// Total optimization duration in milliseconds.
    pub elapsed_ms: f64,
}

/// Summary of the current index database state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IndexStatus {
    /// Path or identifier of the SQLite database.
    pub db: String,
    /// Configured root directories.
    pub roots: Vec<String>,
    /// Total tracked rows in `files`.
    pub files: usize,
    /// Count of files with `status = 0` (indexed).
    pub indexed: usize,
    /// Count of files with `status = 1` (skipped).
    pub skipped: usize,
    /// Count of cloud-only placeholder files protected from automatic cloud download (filename-only).
    pub cloud_placeholders: usize,
    /// Count of files with `status = 2` (error).
    pub errors: usize,
    /// Categorized count of failed files (`status = 2`) grouped by `error_kind`
    /// (e.g. `parse`, `encrypted`, `io`, `timeout`, `internal`).
    pub error_breakdown: BTreeMap<String, usize>,
    /// Categorized count of skipped files (`status = 1`) grouped by `error_kind`
    /// (e.g. `unsupported`, `ocr_disabled`, `no_text`, `empty_file`, `lock_file`).
    pub skipped_breakdown: BTreeMap<String, usize>,
    /// Count of rows in the FTS5 `docs` table.
    pub docs: usize,
    /// Tokenizer version recorded in `meta`.
    pub tokenizer_version: String,
    /// Whether the host is currently running on battery power.
    pub on_battery: bool,
    /// Whether an optional local loopback semantic rerank endpoint is configured.
    pub semantic_configured: bool,
    /// Last index update timestamp (UNIX seconds), if any files have been indexed.
    pub index_updated_at: Option<i64>,
    /// Seconds elapsed since `index_updated_at` (0 when just updated).
    pub stale_seconds: Option<u64>,
}

/// Ordering applied to search results returned by [`Store::search_filtered`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    /// BM25 relevance ranking with 4x filename boost (default).
    #[default]
    Relevance,
    /// Newest modified files first.
    MtimeDesc,
    /// Largest files first.
    SizeDesc,
    /// Alphabetical by path.
    NameAsc,
}

impl SortOrder {
    /// Parses a CLI/API sort identifier string (`relevance`, `mtime`, `size`, `name`).
    pub fn from_label(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mtime" | "mtime_desc" | "date" => Self::MtimeDesc,
            "size" | "size_desc" => Self::SizeDesc,
            "name" | "name_asc" | "path" => Self::NameAsc,
            _ => Self::Relevance,
        }
    }
}

/// Optional filters applied when executing a search query (format, extension, date, size, scope, sort, regex).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SearchFilter {
    /// Optional format group filter (`"text"`, `"docs"`, `"office"`, `"pdf"`, `"image"`, `"archive"`).
    pub ext_group: Option<String>,
    /// Optional exact file extension filter (e.g. `".pdf"` or `"docx"`).
    pub ext: Option<String>,
    /// Additional exact extensions (e.g. from `ext:pdf,ofd` inline operator).
    pub exts: Vec<String>,
    /// Optional case-insensitive path substring filter (e.g. `"D:\\work"`).
    pub path_contains: Option<String>,
    /// Minimum modification timestamp (UNIX seconds).
    pub min_mtime: Option<f64>,
    /// Maximum modification timestamp (UNIX seconds).
    pub max_mtime: Option<f64>,
    /// Minimum file size in bytes.
    pub min_size: Option<u64>,
    /// Maximum file size in bytes.
    pub max_size: Option<u64>,
    /// Minimum image width in pixels (`media_meta.width >= min_width`).
    pub min_width: Option<u32>,
    /// Minimum image height in pixels (`media_meta.height >= min_height`).
    pub min_height: Option<u32>,
    /// When true, restricts positive FTS matching exclusively to the `name_tokens` filename column.
    pub name_only: bool,
    /// When true, interprets the query string as a regular expression instead of FTS5 boolean syntax.
    pub regex_mode: bool,
    /// When true and a local loopback semantic endpoint is configured, reranks top BM25 hits via RRF.
    pub semantic_rerank: bool,
    /// When true, skips synchronous persistent vector recall inside `search_filtered`
    /// so GUI callers can execute vector fusion asynchronously without blocking the UI thread.
    pub skip_vector_recall: bool,
    /// When true, skips synchronous on-disk snippet extraction during `search_filtered` so the
    /// GUI can return ranked results in milliseconds and hydrate visible snippets asynchronously.
    pub skip_heavy_snippets: bool,
    /// Result ordering.
    pub sort_by: SortOrder,
}

/// Summary of a recently modified indexed file (used for recent-work timelines & MCP).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecentFileInfo {
    /// Stable file identifier (`files.id`).
    pub id: i64,
    /// Absolute file path on disk (or virtual archive entry path).
    pub path: String,
    /// File length in bytes.
    pub size: u64,
    /// Last modification timestamp in UNIX seconds.
    pub mtime: f64,
    /// Format category label (`text`, `office`, `pdf`, `archive`, `image`).
    pub ext_group: String,
}

/// User-bookmarked reusable search view persisted in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedView {
    /// Stable database identifier.
    pub id: i64,
    /// Display name shown in the saved-views menu.
    pub name: String,
    /// Query text (may include boolean/pinyin/inline operators/regex).
    pub query: String,
    /// Format group filter label (empty or `"all"` for all formats).
    pub ext_group: String,
    /// Exact extension filter (e.g. `".pdf"` or empty).
    pub ext: String,
    /// Sort mode label (`relevance`, `mtime`, `size`, `name`).
    pub sort_by: String,
    /// Filename-only scope flag.
    pub name_only: bool,
    /// Regex mode flag.
    pub regex_mode: bool,
}

/// Summary of a skipped or failed file recorded during indexing (e.g. encrypted PDF or permission error).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IssueFileInfo {
    /// File path on disk.
    pub path: String,
    /// File status (`1` = skipped, `2` = error).
    pub status: i64,
    /// Classified error category (`unsupported`, `parse`, `io`, `timeout`, `no_text`).
    pub error_kind: String,
    /// Human-readable diagnostic message.
    pub error_msg: String,
}

/// A single search result hit with relevance score, metadata, and context snippet.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchHit {
    /// Stable file identifier (`files.id` / `docs.rowid`).
    pub id: i64,
    /// Absolute file path on disk.
    pub path: String,
    /// File length in bytes.
    pub size: u64,
    /// Last modification timestamp in UNIX seconds.
    pub mtime: f64,
    /// BM25 relevance score (more negative is better in SQLite FTS5; `0.0` for pure negation).
    pub score: f64,
    /// Context snippet around the matched term (read on demand from the source file).
    pub snippet: String,
    /// Optional image width in pixels if this hit is an image.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Optional image height in pixels if this hit is an image.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Optional EXIF capture timestamp if present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taken_at: Option<String>,
}

/// Paginated search response returned by [`Store::search`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchResult {
    /// Total matching documents before `limit`/`offset` pagination.
    pub total: usize,
    /// Effective limit applied.
    pub limit: usize,
    /// Effective offset applied.
    pub offset: usize,
    /// Page of matching hits.
    pub hits: Vec<SearchHit>,
}

/// Error returned by [`Store::search`], distinguishing user query errors from storage failures.
#[derive(Debug)]
pub enum SearchError {
    /// User-supplied query had syntax or semantic errors (HTTP 400).
    BadQuery(QueryError),
    /// Internal SQLite or I/O error (HTTP 500).
    Storage(AppError),
}

impl std::fmt::Display for SearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadQuery(err) => write!(f, "bad query: {err}"),
            Self::Storage(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for SearchError {}

#[derive(Debug, Clone)]
struct ExistingMeta {
    id: i64,
    size: i64,
    mtime: f64,
    inode: i64,
    fast_hash: Option<String>,
    status: i64,
    error_kind: Option<String>,
}

struct PreparedDoc {
    file: ScannedFile,
    path_str: String,
    name_tokens: String,
    ext_group: &'static str,
    fast_hash: Option<String>,
    existing_id: Option<i64>,
    outcome: DocOutcome,
}

enum DocOutcome {
    Indexed {
        tokens: String,
        archive_entries: Vec<ArchiveEntry>,
        image_meta: Option<ImageMetadata>,
    },
    Skipped {
        error_kind: &'static str,
        error_msg: String,
        image_meta: Option<ImageMetadata>,
    },
    Failed {
        error_kind: &'static str,
        error_msg: String,
        image_meta: Option<ImageMetadata>,
    },
}

/// Summary returned after building or updating the local persistent vector index (`doc_vectors`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct VectorBuildStats {
    /// Total eligible indexed documents inspected.
    pub candidates: usize,
    /// Documents newly embedded and persisted into `doc_vectors`.
    pub embedded: usize,
    /// Documents already up to date for the configured model + mtime.
    pub skipped_up_to_date: usize,
    /// Documents skipped or failed (empty content or local server error).
    pub failed: usize,
    /// True if stopped early via cancel token.
    pub cancelled: bool,
}

/// Live progress snapshot emitted while building local persistent document vectors.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VectorBuildProgress {
    pub done: usize,
    pub total: usize,
    pub embedded: usize,
    pub elapsed_secs: f64,
    pub docs_per_sec: f64,
    pub eta_secs: Option<f64>,
}

/// Wrapper around a SQLite connection backing full-text search and persisted local config.
pub struct Store {
    conn: Connection,
    db_label: String,
    max_bytes: usize,
    min_image_bytes: u64,
    fast_hash_enabled: bool,
    index_all_filenames: bool,
    cjk_boundary_filter: bool,
    enabled_formats: EnabledFormats,
    scan_config: ScanConfig,
    tokenizer_mismatch: bool,
    migrated_needs_rebuild: bool,
    worker_exe: Option<PathBuf>,
    subproc_timeout: std::time::Duration,
}

impl Store {
    /// Opens or creates an on-disk SQLite index database at `path` and loads persisted config.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, AppError> {
        let path_ref = path.as_ref();
        if let Some(parent) = path_ref.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|err| {
                    AppError::with_source(ErrorKind::Io, "create index directory failed", err)
                })?;
            }
        }
        let conn = Connection::open(path_ref)
            .map_err(|err| AppError::with_source(ErrorKind::Io, "open sqlite database", err))?;
        Self::init(conn, path_ref.to_string_lossy().into_owned())
    }

    /// Opens an existing on-disk SQLite index database strictly in read-only mode
    /// (`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only=ON`, zero DDL and zero writes).
    /// Safe for concurrent WAL readers (GUI search, pagination, Quick Launcher, MCP batch)
    /// without ever blocking on background index writes or `VACUUM`.
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Self, AppError> {
        let path_ref = path.as_ref();
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path_ref, flags).map_err(|err| {
            AppError::with_source(ErrorKind::Io, "open sqlite database read-only", err)
        })?;
        conn.execute_batch(
            "PRAGMA query_only=ON;
             PRAGMA temp_store=MEMORY;
             PRAGMA cache_size=-12000;
             PRAGMA mmap_size=268435456;
             PRAGMA busy_timeout=30000;",
        )
        .map_err(|err| {
            AppError::with_source(
                ErrorKind::Internal,
                "configure read-only sqlite pragmas",
                err,
            )
        })?;
        let mut store = Self {
            conn,
            db_label: path_ref.to_string_lossy().into_owned(),
            max_bytes: DEFAULT_MAX_BYTES,
            min_image_bytes: DEFAULT_MIN_IMAGE_BYTES,
            fast_hash_enabled: false,
            index_all_filenames: true,
            cjk_boundary_filter: true,
            enabled_formats: EnabledFormats::default(),
            scan_config: ScanConfig::default(),
            tokenizer_mismatch: false,
            migrated_needs_rebuild: false,
            worker_exe: current_worker_executable(),
            subproc_timeout: DEFAULT_SUBPROC_TIMEOUT,
        };
        let _ = store.reload_persisted_config();
        Ok(store)
    }

    /// Opens an ephemeral in-memory SQLite database for tests and smoke checks.
    pub fn open_in_memory() -> Result<Self, AppError> {
        let conn = Connection::open_in_memory().map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "open in-memory sqlite database", err)
        })?;
        Self::init(conn, ":memory:".to_string())
    }

    fn init(conn: Connection, db_label: String) -> Result<Self, AppError> {
        // Set connection-local pragmas first (read-only / no WAL write lock).
        let _ = conn.execute_batch(
            "PRAGMA synchronous=NORMAL;
             PRAGMA temp_store=MEMORY;
             PRAGMA cache_size=-4000;
             PRAGMA mmap_size=268435456;
             PRAGMA busy_timeout=30000;",
        );

        // Fast-path for already-initialized v3 WAL databases: verify schema/tokenizer via
        // read-only queries and skip all DDL + meta writes so concurrent readers never stall.
        let already_v3 = (|| -> Option<bool> {
            let schema_ver: String = conn
                .query_row(
                    "SELECT value FROM meta WHERE key = 'schema_version'",
                    [],
                    |row| row.get(0),
                )
                .ok()?;
            let tok_ver: String = conn
                .query_row(
                    "SELECT value FROM meta WHERE key = 'tokenizer_version'",
                    [],
                    |row| row.get(0),
                )
                .ok()?;
            if schema_ver != "3" || tok_ver != TOKENIZER_VERSION {
                return Some(false);
            }
            let docs_sql: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'docs'",
                    [],
                    |r| r.get(0),
                )
                .ok()?;
            let low = docs_sql.to_ascii_lowercase();
            let has_doc_vectors: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'doc_vectors'",
                    [],
                    |r| r.get(0),
                )
                .ok()?;
            let jmode: String = conn
                .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                .ok()?;
            let jmode_ok = db_label == ":memory:" || jmode.eq_ignore_ascii_case("wal");
            Some(
                jmode_ok
                    && has_doc_vectors > 0
                    && low.contains("content=''")
                    && low.contains("contentless_delete"),
            )
        })()
        .unwrap_or(false);

        let mut migrated_needs_rebuild = false;
        let mut tokenizer_mismatch = false;

        if !already_v3 {
            conn.execute_batch(SCHEMA_SQL).map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "initialize sqlite schema", err)
            })?;
            let migrated_fts = migrate_schema_if_needed(&conn)?;

            let existing_ver: Option<String> = conn
                .query_row(
                    "SELECT value FROM meta WHERE key = 'tokenizer_version'",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "read tokenizer version", err)
                })?;

            migrated_needs_rebuild = migrated_fts;
            tokenizer_mismatch = match existing_ver {
                None => {
                    conn.execute(
                        "INSERT INTO meta(key, value) VALUES('tokenizer_version', ?1)",
                        [TOKENIZER_VERSION],
                    )
                    .map_err(|err| {
                        AppError::with_source(ErrorKind::Internal, "write tokenizer version", err)
                    })?;
                    false
                }
                Some(ver) if ver != TOKENIZER_VERSION => {
                    upgrade_docs_to_contentless(&conn)?;
                    conn.execute(
                        "INSERT INTO meta(key, value) VALUES('tokenizer_version', ?1) \
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                        [TOKENIZER_VERSION],
                    )
                    .map_err(|err| {
                        AppError::with_source(ErrorKind::Internal, "update tokenizer version", err)
                    })?;
                    migrated_needs_rebuild = true;
                    false
                }
                Some(_) => false,
            };

            let existing_schema: Option<String> = conn
                .query_row(
                    "SELECT value FROM meta WHERE key = 'schema_version'",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .unwrap_or(None);
            if existing_schema.as_deref() != Some("3") {
                let _ = conn.execute(
                    "INSERT INTO meta(key, value) VALUES('schema_version', '3') \
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    [],
                );
            }
        }

        let mut store = Self {
            conn,
            db_label,
            max_bytes: DEFAULT_MAX_BYTES,
            min_image_bytes: DEFAULT_MIN_IMAGE_BYTES,
            fast_hash_enabled: false,
            index_all_filenames: true,
            cjk_boundary_filter: true,
            enabled_formats: EnabledFormats::default(),
            scan_config: ScanConfig::default(),
            tokenizer_mismatch,
            migrated_needs_rebuild,
            worker_exe: current_worker_executable(),
            subproc_timeout: DEFAULT_SUBPROC_TIMEOUT,
        };
        store.reload_persisted_config()?;
        Ok(store)
    }

    /// Reloads persisted exclusions and settings from SQLite into runtime state.
    pub fn reload_persisted_config(&mut self) -> Result<(), AppError> {
        let mut scan_cfg = ScanConfig::default();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT kind, value FROM exclusions ORDER BY kind, value")
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "load exclusions", err)
                })?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|err| AppError::with_source(ErrorKind::Internal, "map exclusions", err))?;
            for r in rows {
                let (kind, val) = r.map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "read exclusion row", err)
                })?;
                match kind.as_str() {
                    "dir" => scan_cfg.exclude_dir(val),
                    "ext" => scan_cfg.exclude_ext(val),
                    _ => {}
                }
            }
        }
        self.scan_config = scan_cfg;

        let settings = self.all_settings()?;
        let parse_bool = |key: &str, default: bool| -> bool {
            settings
                .get(key)
                .map(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
                .unwrap_or(default)
        };
        self.enabled_formats = EnabledFormats {
            text: parse_bool("enable_text", true),
            office: parse_bool("enable_office", true),
            pdf: parse_bool("enable_pdf", true),
            archive: parse_bool("enable_archive", true),
            image_ocr: parse_bool("enable_image_ocr", false),
        };
        self.fast_hash_enabled = parse_bool("fast_hash", false);
        self.index_all_filenames = parse_bool("index_all_filenames", true);
        self.cjk_boundary_filter = parse_bool("cjk_boundary_filter", true);
        if let Some(v) = settings
            .get("max_bytes")
            .and_then(|s| s.parse::<usize>().ok())
        {
            self.max_bytes = v.max(1024);
        }
        if let Some(v) = settings
            .get("min_image_bytes")
            .and_then(|s| s.parse::<u64>().ok())
        {
            self.min_image_bytes = v;
        }
        Ok(())
    }

    /// Overrides the minimum image byte size eligible for OCR (default 8 KiB).
    pub fn set_min_image_bytes(&mut self, min_bytes: u64) {
        self.min_image_bytes = min_bytes;
    }

    /// Enables or disables fast head/tail 64 KiB hashing for files larger than 1 MiB.
    pub fn set_fast_hash(&mut self, enabled: bool) {
        self.fast_hash_enabled = enabled;
    }

    /// Returns the currently active format enablement toggles.
    pub fn enabled_formats(&self) -> &EnabledFormats {
        &self.enabled_formats
    }

    /// Reports whether non-text/skipped files also get filename + pinyin fallback entries in FTS5.
    pub fn index_all_filenames(&self) -> bool {
        self.index_all_filenames
    }

    /// Overrides the worker executable path used for isolated Office/PDF/Archive/OCR extraction.
    pub fn set_worker_exe(&mut self, exe: PathBuf) {
        self.worker_exe = Some(exe);
    }

    /// Returns the configured isolated worker executable path, if any.
    pub fn worker_exe(&self) -> Option<&Path> {
        self.worker_exe.as_deref()
    }

    /// Overrides the per-file timeout applied to isolated extractor subprocesses.
    pub fn set_subproc_timeout(&mut self, timeout: std::time::Duration) {
        self.subproc_timeout = timeout;
    }

    /// Returns the database path or label string.
    pub fn db_path(&self) -> &str {
        &self.db_label
    }

    /// Reports whether opening this DB triggered an automatic schema/tokenizer upgrade requiring a rebuild scan.
    pub fn migrated_needs_rebuild(&self) -> bool {
        self.migrated_needs_rebuild
    }

    /// Releases idle SQLite page-cache memory back to the OS (called when hiding GUI to tray).
    pub fn shrink_memory(&self) {
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
    }

    /// Touches the FTS5 B-tree index directory (`docs_idx`) so the OS page cache is pre-warmed
    /// for low-latency interactive queries on large databases (~1–5 ms).
    pub fn warmup_fts_cache(&self) -> usize {
        self.conn
            .query_row("SELECT COUNT(*) FROM docs_idx", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as usize
    }

    /// Configures this connection's SQLite page cache ceiling in KiB (e.g. `1024` for background writers).
    pub fn set_cache_size_kb(&self, kib: i32) {
        let clamped = kib.clamp(256, 16_384);
        let _ = self
            .conn
            .execute_batch(&format!("PRAGMA cache_size=-{clamped};"));
    }

    /// Performs asynchronous-friendly persistent vector recall + RRF merge against an existing BM25 hit list.
    pub fn fuse_with_persistent_vectors(
        &self,
        query: &str,
        bm25_hits: Vec<SearchHit>,
        limit: usize,
        filter: &SearchFilter,
    ) -> Result<Option<(Vec<SearchHit>, usize)>, String> {
        let Some(sem_cfg) = self.semantic_config() else {
            return Ok(None);
        };
        let has_vecs = self
            .vector_stats(Some(&sem_cfg.model))
            .map(|(v, _)| v > 0)
            .unwrap_or(false);
        if !has_vecs {
            return Ok(None);
        }
        let vec_hits = self.search_persistent_vectors(query.trim(), &sem_cfg, filter, 30)?;
        if vec_hits.is_empty() {
            return Ok(None);
        }

        const RRF_K: f64 = 60.0;
        let mut rrf_scores: HashMap<i64, f64> = HashMap::new();
        let mut by_id: HashMap<i64, SearchHit> = HashMap::new();
        for (rank, h) in bm25_hits.into_iter().enumerate() {
            *rrf_scores.entry(h.id).or_insert(0.0) += 1.0 / (RRF_K + (rank + 1) as f64);
            by_id.insert(h.id, h);
        }
        let mut newly_recalled = 0usize;
        for (rank, (vid, vpath, _sim)) in vec_hits.into_iter().enumerate() {
            *rrf_scores.entry(vid).or_insert(0.0) += 1.0 / (RRF_K + (rank + 1) as f64);
            if let std::collections::hash_map::Entry::Vacant(e) = by_id.entry(vid) {
                let (size, mtime) = self
                    .conn
                    .query_row(
                        "SELECT size, mtime FROM files WHERE id = ?1",
                        [vid],
                        |row| Ok((row.get::<_, i64>(0)?.max(0) as u64, row.get::<_, f64>(1)?)),
                    )
                    .unwrap_or((0, 0.0));
                let excerpt = read_excerpt_for_embedding(
                    Path::new(&vpath),
                    self.worker_exe.as_deref(),
                    self.subproc_timeout,
                );
                let (clean_ex, _) = crate::secrets::redact_secrets(&excerpt);
                let snippet: String = clean_ex.trim().chars().take(180).collect();
                let media = self.get_media_meta(vid).ok().flatten();
                e.insert(SearchHit {
                    id: vid,
                    path: vpath,
                    size,
                    mtime,
                    score: 0.0,
                    snippet,
                    width: media.as_ref().map(|m| m.width),
                    height: media.as_ref().map(|m| m.height),
                    taken_at: media.and_then(|m| m.taken_at),
                });
                newly_recalled += 1;
            }
        }
        let mut fused: Vec<SearchHit> = by_id
            .into_iter()
            .map(|(id, mut h)| {
                h.score = -rrf_scores.get(&id).copied().unwrap_or(0.0);
                h
            })
            .collect();
        fused.sort_by(|a, b| a.score.total_cmp(&b.score));
        fused.truncate(limit.clamp(1, 200));
        Ok(Some((fused, newly_recalled)))
    }

    /// Reports whether the database was built with a different tokenizer version.
    pub fn tokenizer_version_mismatch(&self) -> bool {
        self.tokenizer_mismatch
    }

    /// Overrides the maximum per-file bytes read during extraction.
    pub fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
    }

    /// Returns a mutable reference to the scanner exclusion configuration.
    pub fn scan_config_mut(&mut self) -> &mut ScanConfig {
        &mut self.scan_config
    }

    /// Persists a user exclusion rule (`kind` = `"dir"` or `"ext"`) and applies it immediately.
    pub fn add_exclusion(&mut self, kind: &str, value: &str) -> Result<(), AppError> {
        let normalized = normalize_exclusion_value(kind, value)?;
        self.conn
            .execute(
                "INSERT OR IGNORE INTO exclusions(kind, value) VALUES(?1, ?2)",
                params![kind, &normalized],
            )
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "insert exclusion", err))?;
        self.reload_persisted_config()
    }

    /// Removes a persisted user exclusion rule and refreshes runtime scanner config.
    pub fn remove_exclusion(&mut self, kind: &str, value: &str) -> Result<(), AppError> {
        let normalized = normalize_exclusion_value(kind, value)?;
        self.conn
            .execute(
                "DELETE FROM exclusions WHERE kind = ?1 AND value = ?2",
                params![kind, &normalized],
            )
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "delete exclusion", err))?;
        self.reload_persisted_config()
    }

    /// Lists all persisted user exclusion rules as `(dirs, exts)`.
    pub fn list_exclusions(&self) -> Result<(Vec<String>, Vec<String>), AppError> {
        let mut stmt = self
            .conn
            .prepare("SELECT kind, value FROM exclusions ORDER BY kind, value")
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "list exclusions", err))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "map exclusions", err))?;
        let mut dirs = Vec::new();
        let mut exts = Vec::new();
        for r in rows {
            let (kind, val) = r.map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "read exclusion row", err)
            })?;
            if kind == "dir" {
                dirs.push(val);
            } else if kind == "ext" {
                exts.push(val);
            }
        }
        Ok((dirs, exts))
    }

    /// Persists a key-value setting in SQLite and reloads runtime switches immediately.
    pub fn set_setting(&mut self, key: &str, value: &str) -> Result<(), AppError> {
        self.conn
            .execute(
                "INSERT INTO settings(key, value) VALUES(?1, ?2) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "upsert setting", err))?;
        self.reload_persisted_config()
    }

    /// Reads all persisted key-value settings from SQLite.
    pub fn all_settings(&self) -> Result<BTreeMap<String, String>, AppError> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, value FROM settings ORDER BY key")
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "query settings", err))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "map settings", err))?;
        let mut out = BTreeMap::new();
        for r in rows {
            let (k, v) = r.map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "read setting row", err)
            })?;
            out.insert(k, v);
        }
        Ok(out)
    }

    /// Exports roots, exclusions, and settings as a human-readable JSON string.
    pub fn export_config_json(&self) -> Result<String, AppError> {
        let roots = self
            .roots()?
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let (exclude_dirs, exclude_exts) = self.list_exclusions()?;
        let settings = self.all_settings()?;
        let cfg = ExportedConfig {
            roots,
            exclude_dirs,
            exclude_exts,
            settings,
        };
        serde_json::to_string_pretty(&cfg)
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "serialize config json", err))
    }

    /// Imports roots, exclusions, and settings from a JSON string into SQLite.
    pub fn import_config_json(&mut self, raw: &str) -> Result<(), AppError> {
        let cfg: ExportedConfig = serde_json::from_str(raw)
            .map_err(|err| AppError::with_source(ErrorKind::Parse, "parse config json", err))?;
        for root in cfg.roots {
            self.add_root(root)?;
        }
        for d in cfg.exclude_dirs {
            self.add_exclusion("dir", &d)?;
        }
        for e in cfg.exclude_exts {
            self.add_exclusion("ext", &e)?;
        }
        for (k, v) in cfg.settings {
            self.set_setting(&k, &v)?;
        }
        Ok(())
    }

    /// Records a successfully executed query in `query_history` (most recent first).
    pub fn record_query_history(&mut self, query: &str) -> Result<(), AppError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        self.conn
            .execute(
                "INSERT INTO query_history(query, used_at) VALUES(?1, ?2) \
                 ON CONFLICT(query) DO UPDATE SET used_at = excluded.used_at",
                params![trimmed, now],
            )
            .map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "record query history", err)
            })?;
        Ok(())
    }

    /// Returns up to `limit` most recent queries from `query_history`.
    pub fn recent_queries(&self, limit: usize) -> Result<Vec<String>, AppError> {
        let mut stmt = self
            .conn
            .prepare("SELECT query FROM query_history ORDER BY used_at DESC LIMIT ?1")
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "query history", err))?;
        let rows = stmt
            .query_map([limit.clamp(1, 100) as i64], |row| row.get::<_, String>(0))
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "map query history", err))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(
                r.map_err(|err| AppError::with_source(ErrorKind::Internal, "read history", err))?,
            );
        }
        Ok(out)
    }

    /// Clears all indexed documents, file rows, and media metadata while keeping user settings.
    pub fn reset_index(&mut self) -> Result<(), AppError> {
        let tx = self.conn.transaction().map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "begin reset transaction", err)
        })?;
        tx.execute_batch(
            "INSERT INTO docs(docs) VALUES('delete-all'); DELETE FROM media_meta; DELETE FROM doc_vectors; DELETE FROM files;",
        )
        .map_err(|err| AppError::with_source(ErrorKind::Internal, "clear index tables", err))?;
        tx.commit().map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "commit reset transaction", err)
        })?;
        bump_vector_write_gen();
        Ok(())
    }

    /// Verifies that SQLite FTS5 is compiled in by performing an in-session roundtrip query.
    pub fn ping_fts5(&self, sample: &str) -> Result<String, AppError> {
        self.conn
            .execute_batch(
                "CREATE VIRTUAL TABLE IF NOT EXISTS temp._fts5_probe \
                 USING fts5(body, tokenize='unicode61'); \
                 DELETE FROM temp._fts5_probe;",
            )
            .map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "prepare fts5 probe table", err)
            })?;

        self.conn
            .execute("INSERT INTO temp._fts5_probe(body) VALUES (?1)", [sample])
            .map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "insert fts5 probe sample", err)
            })?;

        self.conn
            .query_row(
                "SELECT body FROM temp._fts5_probe WHERE _fts5_probe MATCH ?1",
                [sample],
                |row| row.get(0),
            )
            .map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "query fts5 probe table", err)
            })
    }

    /// Runs SQLite `PRAGMA integrity_check` and returns whether the database is healthy.
    pub fn integrity_check(&self) -> Result<bool, AppError> {
        let result: String = self
            .conn
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "integrity check", err))?;
        Ok(result.eq_ignore_ascii_case("ok"))
    }

    /// Adds a root directory to the index configuration (normalized to an absolute path).
    pub fn add_root(&mut self, path: impl AsRef<Path>) -> Result<PathBuf, AppError> {
        let abs = normalize_path(path.as_ref());
        let abs_str = abs.to_string_lossy().into_owned();
        self.conn
            .execute(
                "INSERT OR IGNORE INTO roots(path, enabled) VALUES(?1, 1)",
                [&abs_str],
            )
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "insert root", err))?;
        Ok(abs)
    }

    /// Removes a root directory and deletes all indexed files located beneath that root.
    pub fn remove_root(&mut self, path: impl AsRef<Path>) -> Result<usize, AppError> {
        let abs = normalize_path(path.as_ref());
        let abs_str = abs.to_string_lossy().into_owned();
        self.conn
            .execute("DELETE FROM roots WHERE path = ?1", [&abs_str])
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "delete root", err))?;

        let mut to_remove = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT id, path FROM files")
                .map_err(|err| AppError::with_source(ErrorKind::Internal, "scan files", err))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                .map_err(|err| AppError::with_source(ErrorKind::Internal, "map files", err))?;
            for r in rows.flatten() {
                let (id, fpath) = r;
                let base_path = fpath.split_once("!/").map(|(arc, _)| arc).unwrap_or(&fpath);
                if Path::new(base_path).starts_with(&abs) {
                    to_remove.push(id);
                }
            }
        }
        if to_remove.is_empty() {
            Ok(0)
        } else {
            self.delete_file_ids(&to_remove)
        }
    }

    /// Lists all enabled root directories configured in the database.
    pub fn roots(&self) -> Result<Vec<PathBuf>, AppError> {
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM roots WHERE enabled = 1 ORDER BY id")
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "query roots", err))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "map roots", err))?;
        let mut out = Vec::new();
        for r in rows {
            let p =
                r.map_err(|err| AppError::with_source(ErrorKind::Internal, "read root row", err))?;
            out.push(PathBuf::from(p));
        }
        Ok(out)
    }

    /// Enables or disables local semantic search (when enabled with no custom Ollama endpoint,
    /// automatically uses the out-of-the-box built-in offline Chinese semantic model).
    pub fn set_semantic_enabled(&mut self, enabled: bool) -> Result<(), AppError> {
        self.set_setting("semantic.enabled", if enabled { "1" } else { "0" })
    }

    /// Reports whether local semantic search is currently enabled.
    pub fn semantic_enabled(&self) -> bool {
        if let Ok(Some(v)) = self.get_setting("semantic.enabled") {
            let low = v.trim().to_ascii_lowercase();
            return matches!(low.as_str(), "1" | "true" | "yes" | "on");
        }
        // Backward compatibility: existing configs that explicitly configured an endpoint remain enabled.
        self.get_setting("semantic.endpoint")
            .ok()
            .flatten()
            .is_some_and(|s| !s.trim().is_empty())
    }

    /// Reads the active local semantic configuration (either built-in offline Chinese model or
    /// custom loopback Ollama/llama.cpp server), if enabled.
    pub fn semantic_config(&self) -> Option<SemanticConfig> {
        if !self.semantic_enabled() {
            return None;
        }
        let endpoint = self
            .get_setting("semantic.endpoint")
            .ok()
            .flatten()
            .unwrap_or_default();
        let trimmed = endpoint.trim();
        if trimmed.is_empty() || crate::rerank::is_builtin_endpoint(trimmed) {
            let model = self
                .get_setting("semantic.model")
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| crate::rerank::default_builtin_model().to_string());
            return Some(SemanticConfig {
                endpoint: crate::rerank::BUILTIN_ENDPOINT.to_string(),
                model,
            });
        }
        let model = self
            .get_setting("semantic.model")
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "bge-m3".to_string());
        Some(SemanticConfig {
            endpoint: trimmed.to_string(),
            model,
        })
    }

    /// Enables or disables on-demand Chinese word-boundary precision filtering (reduces bigram glue false hits).
    pub fn set_cjk_boundary_filter(&mut self, enabled: bool) -> Result<(), AppError> {
        self.cjk_boundary_filter = enabled;
        self.set_setting("cjk_boundary_filter", if enabled { "1" } else { "0" })
    }

    /// Returns whether Chinese word-boundary precision filtering is enabled.
    pub fn cjk_boundary_filter(&self) -> bool {
        self.cjk_boundary_filter
    }

    /// Returns `(vectorized_docs, total_fulltext_docs)` for the given model (or active configured model).
    pub fn vector_stats(&self, model: Option<&str>) -> Result<(usize, usize), AppError> {
        let total_indexed: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM files WHERE status = ?1",
                [STATUS_OK],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let eff_model = model
            .map(str::to_string)
            .or_else(|| self.semantic_config().map(|c| c.model));
        let vec_count: i64 = if let Some(m) = eff_model {
            self.conn
                .query_row(
                    "SELECT COUNT(DISTINCT file_id) FROM doc_vectors WHERE model = ?1",
                    [m],
                    |r| r.get(0),
                )
                .unwrap_or(0)
        } else {
            self.conn
                .query_row("SELECT COUNT(DISTINCT file_id) FROM doc_vectors", [], |r| {
                    r.get(0)
                })
                .unwrap_or(0)
        };
        Ok((vec_count.max(0) as usize, total_indexed.max(0) as usize))
    }

    /// Stores or updates a normalized embedding vector in the persistent `doc_vectors` SQLite table.
    pub fn upsert_doc_vector(
        &mut self,
        file_id: i64,
        chunk_idx: i32,
        model: &str,
        mtime: f64,
        vec: &[f32],
    ) -> Result<(), AppError> {
        if vec.is_empty() {
            return Ok(());
        }
        let mut norm_vec = vec.to_vec();
        l2_normalize(&mut norm_vec);
        let blob = encode_compact_i8_vec(&norm_vec);
        self.conn
            .execute(
                "INSERT INTO doc_vectors(file_id, chunk_idx, model, dim, mtime, vec) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6) \
                 ON CONFLICT(file_id, chunk_idx, model) DO UPDATE SET \
                 dim=excluded.dim, mtime=excluded.mtime, vec=excluded.vec",
                params![
                    file_id,
                    chunk_idx,
                    model,
                    norm_vec.len() as i64,
                    mtime,
                    blob
                ],
            )
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "upsert doc vector", err))?;
        bump_vector_write_gen();
        Ok(())
    }

    /// Incrementally builds or refreshes persistent local document vectors in `doc_vectors`
    /// using the strictly loopback-only local embedding server (`cfg`).
    pub fn build_vectors(
        &mut self,
        cfg: &SemanticConfig,
        max_docs: usize,
        cancel: Option<&AtomicBool>,
        mut on_progress: Option<&mut dyn FnMut(VectorBuildProgress)>,
    ) -> Result<VectorBuildStats, AppError> {
        if !crate::rerank::is_builtin_endpoint(&cfg.endpoint) {
            parse_loopback_endpoint(&cfg.endpoint)
                .map_err(|msg| AppError::new(ErrorKind::Internal, msg))?;
        }

        let t_start = Instant::now();
        let cap: i64 = if max_docs == 0 {
            i64::MAX
        } else {
            max_docs as i64
        };
        let mut candidates: Vec<(i64, String, f64)> = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT f.id, f.path, f.mtime FROM files f \
                     LEFT JOIN doc_vectors dv ON dv.file_id = f.id AND dv.chunk_idx = 0 AND dv.model = ?1 \
                     WHERE f.status = ?2 AND (dv.file_id IS NULL OR ABS(dv.mtime - f.mtime) > 0.001) \
                     ORDER BY f.mtime DESC LIMIT ?3",
                )
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "query vector candidates", err)
                })?;
            let rows = stmt
                .query_map(params![&cfg.model, STATUS_OK, cap], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, f64>(2)?,
                    ))
                })
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "map vector candidates", err)
                })?;
            for r in rows.flatten() {
                candidates.push(r);
            }
        }

        let total_ok: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM files WHERE status = ?1",
                [STATUS_OK],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let mut stats = VectorBuildStats {
            candidates: candidates.len(),
            skipped_up_to_date: (total_ok.max(0) as usize).saturating_sub(candidates.len()),
            ..VectorBuildStats::default()
        };

        let total = candidates.len();
        let mut done = 0usize;
        const EMBED_BATCH: usize = 16;

        for batch in candidates.chunks(EMBED_BATCH) {
            if cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
                stats.cancelled = true;
                break;
            }

            let mut ready: Vec<(i64, f64, String)> = Vec::with_capacity(batch.len());
            for (id, path_str, mtime) in batch {
                let p = Path::new(path_str);
                let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or(path_str);
                let excerpt =
                    read_excerpt_for_embedding(p, self.worker_exe.as_deref(), self.subproc_timeout);
                let (clean_excerpt, _) = crate::secrets::redact_secrets(&excerpt);
                let payload_text = if clean_excerpt.trim().is_empty() {
                    fname.to_string()
                } else {
                    format!("{fname}\n{}", clean_excerpt.trim())
                };
                ready.push((*id, *mtime, payload_text));
            }

            let inputs: Vec<String> = ready.iter().map(|(_, _, t)| t.clone()).collect();
            match embed_texts_with_timeout(&inputs, cfg, std::time::Duration::from_secs(20)) {
                Ok(vecs) => {
                    let in_tx = self.conn.execute_batch("BEGIN IMMEDIATE").is_ok();
                    for ((id, mtime, _), vec) in ready.iter().zip(vecs) {
                        if self
                            .upsert_doc_vector(*id, 0, &cfg.model, *mtime, &vec)
                            .is_ok()
                        {
                            stats.embedded += 1;
                        } else {
                            stats.failed += 1;
                        }
                    }
                    if in_tx {
                        let _ = self.conn.execute_batch("COMMIT");
                    }
                }
                Err(_) => {
                    stats.failed += ready.len();
                }
            }

            done += batch.len();
            if let Some(cb) = on_progress.as_deref_mut() {
                let elapsed_secs = t_start.elapsed().as_secs_f64();
                let docs_per_sec = if elapsed_secs > 0.001 {
                    (done as f64) / elapsed_secs
                } else {
                    0.0
                };
                let eta_secs = if done >= total {
                    Some(0.0)
                } else if docs_per_sec > 0.0 {
                    Some(((total - done) as f64) / docs_per_sec)
                } else {
                    None
                };
                cb(VectorBuildProgress {
                    done,
                    total,
                    embedded: stats.embedded,
                    elapsed_secs,
                    docs_per_sec,
                    eta_secs,
                });
            }
        }

        Ok(stats)
    }

    /// Streams persisted `doc_vectors` rows matching `cfg.model` and active `filter` from SQLite
    /// and returns top-K `(file_id, path, cosine_sim)` matches.
    ///
    /// For small vector tables (`<= 2,048` rows) or in-memory databases, runs a zero-allocation
    /// direct scan. For large corpora (`> 2,048` rows, up to 800k+ files), uses a lazy-loaded
    /// two-stage **Binary Quantization (1-bit sign Hamming POPCNT) → Exact `f32` Top-M Rerank**
    /// index that keeps 800k-scale vector queries well below `200 ms` while unloading cleanly via
    /// [`clear_vector_cache`] when hiding to tray.
    fn search_persistent_vectors(
        &self,
        query: &str,
        cfg: &SemanticConfig,
        filter: &SearchFilter,
        top_k: usize,
    ) -> Result<Vec<(i64, String, f32)>, String> {
        let mut q_vec = embed_query(query, cfg)?;
        if q_vec.is_empty() {
            return Ok(Vec::new());
        }
        l2_normalize(&mut q_vec);
        self.search_persistent_vectors_with_vec(&q_vec, &cfg.model, filter, top_k)
    }

    /// Two-stage Binary Quantization + Exact `f32` rerank vector search using a pre-normalized
    /// query embedding vector (exposed for scale benchmarks and direct verification).
    pub fn search_persistent_vectors_with_vec(
        &self,
        q_vec: &[f32],
        model: &str,
        filter: &SearchFilter,
        top_k: usize,
    ) -> Result<Vec<(i64, String, f32)>, String> {
        if q_vec.is_empty() || top_k == 0 {
            return Ok(Vec::new());
        }
        let dim = q_vec.len();

        // O(1) cache-freshness key: PRAGMA data_version catches cross-connection writes in <0.01ms,
        // and VECTOR_WRITE_GEN catches same-process writes with zero SQLite table scans!
        let data_version: i64 = self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .unwrap_or(0);
        let write_gen = current_vector_write_gen();

        let key = BqCacheKey {
            db_label: self.db_label.clone(),
            model: model.to_string(),
            dim,
            data_version,
            write_gen,
        };
        let cache_warm = self.db_label != ":memory:"
            && bq_vector_cache()
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|c| c.key == key))
                .unwrap_or(false);

        if !cache_warm {
            // Covering index scan on idx_doc_vectors_model only (never touches BLOB table pages).
            let model_rows: usize = self
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM doc_vectors WHERE model = ?1",
                    [model],
                    |r| Ok(r.get::<_, i64>(0)?.max(0) as usize),
                )
                .map_err(|e| format!("vector count failed: {e}"))?;

            if model_rows == 0 {
                return Ok(Vec::new());
            }

            // Small corpora or in-memory DBs: direct zero-alloc streaming scan (zero cache overhead).
            if model_rows <= 2_048 || self.db_label == ":memory:" {
                return self
                    .search_persistent_vectors_bruteforce_with_vec(q_vec, model, filter, top_k);
            }
        }

        // Stage 1: Lazy-built compact Binary Quantized sign-bit cache (64 B per 512-dim doc)
        // scanned with hardware POPCNT Hamming distance.
        let has_extra_filter = filter.ext_group.is_some()
            || filter
                .path_contains
                .as_ref()
                .is_some_and(|s| !s.trim().is_empty())
            || filter.min_mtime.is_some()
            || filter.max_mtime.is_some();
        let stage1_k = if has_extra_filter {
            (top_k * 32).clamp(512, 2048)
        } else {
            (top_k * 16).clamp(256, 1024)
        };

        let candidate_ids = self.bq_coarse_candidates(q_vec, key, stage1_k)?;
        if candidate_ids.is_empty() {
            return Ok(Vec::new());
        }

        // Stage 2: Exact f32 dot-product rerank strictly on the Stage-1 Top-M candidates.
        let mut scored: Vec<(i64, String, f32)> = Vec::with_capacity(candidate_ids.len().min(512));
        for id_chunk in candidate_ids.chunks(450) {
            let placeholders = std::iter::repeat_n("?", id_chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let mut clauses: Vec<String> = vec![
                "dv.model = ?".to_string(),
                "dv.chunk_idx = 0".to_string(),
                format!("dv.file_id IN ({placeholders})"),
                "f.status = ?".to_string(),
            ];
            let mut params_vec: Vec<rusqlite::types::Value> =
                Vec::with_capacity(id_chunk.len() + 6);
            params_vec.push(rusqlite::types::Value::Text(model.to_string()));
            for &id in id_chunk {
                params_vec.push(rusqlite::types::Value::Integer(id));
            }
            params_vec.push(rusqlite::types::Value::Integer(STATUS_OK));

            append_vector_filter_clauses(filter, &mut clauses, &mut params_vec);

            let sql = format!(
                "SELECT f.id, f.path, dv.vec FROM doc_vectors dv \
                 JOIN files f ON f.id = dv.file_id \
                 WHERE {}",
                clauses.join(" AND ")
            );
            let mut stmt = self
                .conn
                .prepare(&sql)
                .map_err(|e| format!("prepare stage2 vector rerank failed: {e}"))?;
            let mut rows = stmt
                .query(params_from_iter(params_vec.iter()))
                .map_err(|e| format!("run stage2 vector rerank failed: {e}"))?;
            while let Ok(Some(row)) = rows.next() {
                let blob = match row.get_ref(2) {
                    Ok(rusqlite::types::ValueRef::Blob(b)) => b,
                    _ => continue,
                };
                let sim = dot_product_f32_bytes(q_vec, blob);
                if sim >= 0.28 {
                    if let (Ok(id), Ok(path)) = (row.get::<_, i64>(0), row.get::<_, String>(1)) {
                        scored.push((id, path, sim));
                    }
                }
            }
        }
        scored.sort_by(|a, b| b.2.total_cmp(&a.2));
        scored.truncate(top_k);
        Ok(scored)
    }

    /// Brute-force zero-allocation streaming scan over `doc_vectors` (used for small DBs and
    /// as the BEFORE baseline in large-scale vector benchmarks).
    pub fn search_persistent_vectors_bruteforce_with_vec(
        &self,
        q_vec: &[f32],
        model: &str,
        filter: &SearchFilter,
        top_k: usize,
    ) -> Result<Vec<(i64, String, f32)>, String> {
        let mut clauses: Vec<String> = vec![
            "dv.model = ?".to_string(),
            "dv.dim = ?".to_string(),
            "f.status = ?".to_string(),
        ];
        let mut params_vec: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Text(model.to_string()),
            rusqlite::types::Value::Integer(q_vec.len() as i64),
            rusqlite::types::Value::Integer(STATUS_OK),
        ];

        append_vector_filter_clauses(filter, &mut clauses, &mut params_vec);

        let sql = format!(
            "SELECT f.id, f.path, dv.vec FROM doc_vectors dv \
             JOIN files f ON f.id = dv.file_id \
             WHERE {}",
            clauses.join(" AND ")
        );
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("prepare vector scan failed: {e}"))?;
        let mut rows = stmt
            .query(params_from_iter(params_vec.iter()))
            .map_err(|e| format!("run vector scan failed: {e}"))?;

        let mut scored: Vec<(i64, String, f32)> = Vec::new();
        while let Ok(Some(row)) = rows.next() {
            let blob = match row.get_ref(2) {
                Ok(rusqlite::types::ValueRef::Blob(b)) => b,
                _ => continue,
            };
            let sim = dot_product_f32_bytes(q_vec, blob);
            if sim >= 0.28 {
                if let (Ok(id), Ok(path)) = (row.get::<_, i64>(0), row.get::<_, String>(1)) {
                    scored.push((id, path, sim));
                }
            }
        }
        scored.sort_by(|a, b| b.2.total_cmp(&a.2));
        scored.truncate(top_k);
        Ok(scored)
    }

    fn bq_coarse_candidates(
        &self,
        q_vec: &[f32],
        key: BqCacheKey,
        stage1_k: usize,
    ) -> Result<Vec<i64>, String> {
        let dim = key.dim;
        let words = dim.div_ceil(64);

        let cache_mutex = bq_vector_cache();
        let mut guard = cache_mutex
            .lock()
            .map_err(|_| "vector cache lock poisoned".to_string())?;
        let needs_build = guard.as_ref().map(|c| c.key != key).unwrap_or(true);
        if needs_build {
            let mut ids = Vec::new();
            let mut bits = Vec::new();
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT file_id, vec FROM doc_vectors WHERE model = ?1 AND dim = ?2",
                )
                .map_err(|e| format!("prepare bq cache load failed: {e}"))?;
            let mut rows = stmt
                .query(params![&key.model, dim as i64])
                .map_err(|e| format!("run bq cache load failed: {e}"))?;
            let mut word_buf = vec![0u64; words];
            while let Ok(Some(row)) = rows.next() {
                let id = match row.get::<_, i64>(0) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                let blob = match row.get_ref(1) {
                    Ok(rusqlite::types::ValueRef::Blob(b))
                        if b.len() == dim * 4
                            || (b.len() == dim + 6 && &b[0..2] == COMPACT_VEC_Q8_MAGIC) =>
                    {
                        b
                    }
                    _ => continue,
                };
                quantize_f32_blob_to_bits(blob, dim, &mut word_buf);
                ids.push(id);
                bits.extend_from_slice(&word_buf);
            }
            *guard = Some(BqVectorCache {
                key,
                words,
                ids,
                bits,
            });
        }

        let cache = guard.as_ref().expect("bq cache populated");
        let q_bits = quantize_f32_slice_to_bits(q_vec, cache.words);
        Ok(cache.top_k_hamming(&q_bits, stage1_k))
    }

    /// Configures (or clears if `endpoint` is empty) the optional strictly loopback-only local semantic reranker.
    pub fn set_semantic_config(&mut self, endpoint: &str, model: &str) -> Result<(), AppError> {
        let ep = endpoint.trim();
        if !ep.is_empty() && !crate::rerank::is_builtin_endpoint(ep) {
            parse_loopback_endpoint(ep).map_err(|msg| AppError::new(ErrorKind::Parse, msg))?;
        }
        self.set_setting("semantic.endpoint", ep)?;
        if !model.trim().is_empty() {
            self.set_setting("semantic.model", model.trim())?;
        }
        if !ep.is_empty() {
            self.set_setting("semantic.enabled", "1")?;
        }
        Ok(())
    }

    /// Reports whether heavy indexing (image OCR / >4 MiB files) should defer on laptop battery.
    pub fn defer_heavy_on_battery(&self) -> bool {
        self.get_setting("power.defer_heavy_on_battery")
            .ok()
            .flatten()
            .map(|v| v != "0" && v != "false")
            .unwrap_or(true)
    }

    /// Performs an incremental scan across all enabled roots using bounded parallel batches.
    pub fn scan(&mut self) -> Result<ScanStats, AppError> {
        self.scan_with_options(false)
    }

    /// Performs a background incremental scan that defers heavy files/OCR while on laptop battery.
    pub fn scan_background(&mut self) -> Result<ScanStats, AppError> {
        self.scan_with_options(true)
    }

    /// Performs an incremental scan, optionally deferring heavy OCR/>4 MiB files when on battery power.
    pub fn scan_with_options(&mut self, respect_battery: bool) -> Result<ScanStats, AppError> {
        self.scan_with_control(respect_battery, None, None)
    }

    /// Performs a two-lane (fast text/Office first, slow OCR/heavy second) incremental scan with
    /// optional battery deferral, cancellation, live progress callbacks, and NTFS USN fast-skip.
    pub fn scan_with_control(
        &mut self,
        respect_battery: bool,
        cancel: Option<&AtomicBool>,
        on_progress: Option<&dyn Fn(ScanProgress)>,
    ) -> Result<ScanStats, AppError> {
        let t_start = Instant::now();
        let defer_heavy = respect_battery
            && query_power_state().should_defer_heavy(self.defer_heavy_on_battery());
        let roots = self.roots()?;

        // Optional NTFS USN Journal fast-skip for background reconciles on completely quiet volumes.
        let mut live_usns: Vec<crate::usn::UsnJournalInfo> = Vec::new();
        if !roots.is_empty() {
            let mut drives: Vec<char> = roots
                .iter()
                .filter_map(|r| crate::usn::extract_drive_letter(r))
                .collect();
            drives.sort_unstable();
            drives.dedup();
            if !drives.is_empty() {
                for d in &drives {
                    if let Some(info) = crate::usn::query_drive_usn_journal(*d) {
                        live_usns.push(info);
                    }
                }
                if respect_battery && live_usns.len() == drives.len() {
                    let all_quiet = live_usns.iter().all(|info| {
                        let key = format!("usn.{}", info.drive);
                        let expected = format!("{}:{}", info.journal_id, info.next_usn);
                        self.get_setting(&key).ok().flatten().as_deref() == Some(expected.as_str())
                    });
                    if all_quiet {
                        let pending_ocr_backfill: i64 = if self.enabled_formats.image_ocr {
                            self.conn
                                .query_row(
                                    "SELECT COUNT(*) FROM files WHERE status = 1 AND (error_kind = 'ocr_disabled' OR (ext_group = 'image' AND error_kind = 'unsupported' AND error_msg LIKE '%disabled%'))",
                                    [],
                                    |r| r.get(0),
                                )
                                .unwrap_or(0)
                        } else {
                            0
                        };
                        let tracked: i64 = self
                            .conn
                            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))
                            .unwrap_or(0);
                        if tracked > 0 && pending_ocr_backfill == 0 {
                            return Ok(ScanStats::default());
                        }
                    }
                }
            }
        }

        let discover_cb = |found: usize| {
            if let Some(cb) = on_progress {
                let secs = t_start.elapsed().as_secs_f64().max(0.001);
                cb(ScanProgress {
                    phase: ScanPhase::Discovering,
                    done: found,
                    total: found,
                    indexed: 0,
                    updated: 0,
                    skipped: 0,
                    rate_fps: found as f64 / secs,
                });
            }
        };
        let scan_out = scan_roots_with_control(
            &roots,
            &self.scan_config,
            cancel,
            on_progress.map(|_| &discover_cb as &dyn Fn(usize)),
        );
        if cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
            return Ok(ScanStats {
                seen: scan_out.files.len(),
                errors: scan_out.issues.len(),
                cancelled: true,
                ..ScanStats::default()
            });
        }

        let mut stats = ScanStats {
            seen: scan_out.files.len(),
            errors: scan_out.issues.len(),
            ..ScanStats::default()
        };

        let existing = self.load_existing_files()?;
        // Auto-heal legacy `.zip`/`.tar` archives whose already-indexed child paths contain
        // DOS CP437 box-drawing mojibake (e.g. GBK `附件` decoded as `╕╜╝■`) or replacement chars,
        // re-extracting ONLY those affected archives on the next incremental scan without forcing
        // a full rebuild of unaffected files.
        let archives_with_garbled_names: HashSet<&str> = existing
            .keys()
            .filter_map(|p| {
                let (arc, inner) = p.split_once("!/")?;
                if inner
                    .chars()
                    .any(|c| matches!(c as u32, 0x2500..=0x259F | 0xFFFD))
                {
                    Some(arc)
                } else {
                    None
                }
            })
            .collect();
        let mut alive: HashSet<String> = HashSet::with_capacity(scan_out.files.len());
        let mut discovered_paths: HashSet<String> = HashSet::with_capacity(scan_out.files.len());
        for f in &scan_out.files {
            discovered_paths.insert(f.path.to_string_lossy().into_owned());
        }
        // Index vanished OK rows by `(size, mtime_ms, inode)` so moved/renamed files & folders
        // preserve `file_id`, `docs`, `media_meta`, and `doc_vectors` with zero re-extraction.
        let mut vanished_by_sig: HashMap<(i64, i64, i64), Vec<(String, ExistingMeta)>> =
            HashMap::new();
        for (old_path, meta) in &existing {
            if meta.status == STATUS_OK
                && meta.size > 0
                && !old_path.contains("!/")
                && !discovered_paths.contains(old_path.as_str())
            {
                let sig = (meta.size, (meta.mtime * 1000.0).round() as i64, meta.inode);
                vanished_by_sig
                    .entry(sig)
                    .or_default()
                    .push((old_path.clone(), meta.clone()));
            }
        }
        drop(discovered_paths);
        let mut relocated_ids: HashSet<i64> = HashSet::new();

        let mut name_only_lane: Vec<(ScannedFile, String, Option<i64>)> = Vec::new();
        let mut fast_text_lane: Vec<(ScannedFile, String, Option<i64>)> = Vec::new();
        let mut fast_doc_lane: Vec<(ScannedFile, String, Option<i64>)> = Vec::new();
        let mut slow_lane: Vec<(ScannedFile, String, Option<i64>)> = Vec::new();

        for file in scan_out.files {
            let path_str = file.path.to_string_lossy().into_owned();
            if !alive.insert(path_str.clone()) {
                continue;
            }

            let routed = route_extractor(&file.path);
            let is_tiny_image =
                matches!(routed, Some(ExtractorKind::Image)) && file.size < self.min_image_bytes;
            let needs_body = !file.is_cloud
                && !is_tiny_image
                && routed.is_some_and(|k| self.enabled_formats.allows(k));
            let is_heavy = needs_body
                && (matches!(routed, Some(ExtractorKind::Image))
                    || file.size >= HEAVY_FILE_THRESHOLD_BYTES);
            let is_pure_text =
                needs_body && !is_heavy && matches!(routed, Some(ExtractorKind::Text));

            if let Some(prev) = existing.get(&path_str) {
                let mut unchanged = prev.size == file.size as i64
                    && (prev.mtime - file.mtime).abs() < 1e-6
                    && prev.inode == file.inode as i64;
                if unchanged
                    && needs_body
                    && self.fast_hash_enabled
                    && file.size >= FAST_HASH_THRESHOLD_BYTES
                {
                    let cur_hash = compute_fast_hash(&file.path);
                    if cur_hash != prev.fast_hash {
                        unchanged = false;
                    }
                }
                if unchanged && archives_with_garbled_names.contains(path_str.as_str()) {
                    unchanged = false;
                }
                // Incremental OCR backfill: if the user turned offline OCR ON after indexing,
                // re-process ONLY previously OCR-skipped images and scanned PDFs without touching
                // unaffected documents.
                if unchanged
                    && needs_body
                    && self.enabled_formats.image_ocr
                    && prev.status == STATUS_SKIPPED
                    && matches!(
                        prev.error_kind.as_deref(),
                        Some("ocr_disabled") | Some("unsupported")
                    )
                    && matches!(
                        routed,
                        Some(ExtractorKind::Image) | Some(ExtractorKind::Pdf)
                    )
                {
                    unchanged = false;
                }
                if unchanged {
                    continue;
                }
                if !needs_body {
                    name_only_lane.push((file, path_str, Some(prev.id)));
                } else if is_heavy {
                    slow_lane.push((file, path_str, Some(prev.id)));
                } else if is_pure_text {
                    fast_text_lane.push((file, path_str, Some(prev.id)));
                } else {
                    fast_doc_lane.push((file, path_str, Some(prev.id)));
                }
            } else {
                // Zero-reextract move/folder-rename check: match vanished row by
                // `(size, mtime_ms, inode)` + exact same filename (plus `fast_hash` when stored).
                // Different-filename renames in full `scan()` fall through cleanly to insert+delete
                // so `name_tokens` rebuilds and `ScanStats` matches golden expectations.
                let mut relocated_zero_reextract = false;
                if file.size > 0 && !matches!(routed, Some(ExtractorKind::Archive)) {
                    let sig = (
                        file.size as i64,
                        (file.mtime * 1000.0).round() as i64,
                        file.inode as i64,
                    );
                    if let Some(bucket) = vanished_by_sig.get_mut(&sig) {
                        let new_fname = file.path.file_name();
                        if let Some(idx) = bucket
                            .iter()
                            .position(|(old_p, _)| Path::new(old_p).file_name() == new_fname)
                        {
                            let hash_ok = match bucket[idx].1.fast_hash {
                                Some(ref prev_h) => {
                                    compute_fast_hash(&file.path).as_deref()
                                        == Some(prev_h.as_str())
                                }
                                None => true,
                            };
                            if hash_ok {
                                let (_old_p, old_meta) = bucket.remove(idx);
                                if self
                                    .conn
                                    .execute(
                                        "UPDATE files SET path = ?1, mtime = ?2, inode = ?3 WHERE id = ?4",
                                        params![&path_str, file.mtime, file.inode as i64, old_meta.id],
                                    )
                                    .is_ok()
                                {
                                    let _ = self.conn.execute(
                                        "UPDATE doc_vectors SET mtime = ?1 WHERE file_id = ?2",
                                        params![file.mtime, old_meta.id],
                                    );
                                    relocated_ids.insert(old_meta.id);
                                    stats.skipped += 1;
                                    relocated_zero_reextract = true;
                                }
                            }
                        }
                    }
                }
                if relocated_zero_reextract {
                    continue;
                }
                if !needs_body {
                    name_only_lane.push((file, path_str, None));
                } else if is_heavy {
                    slow_lane.push((file, path_str, None));
                } else if is_pure_text {
                    fast_text_lane.push((file, path_str, None));
                } else {
                    fast_doc_lane.push((file, path_str, None));
                }
            }
        }

        if defer_heavy {
            stats.deferred_heavy = slow_lane.len();
            slow_lane.clear();
        }

        let worker_count = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 6))
            .unwrap_or(2);
        let opts = PrepareOptions {
            max_bytes: self.max_bytes,
            min_image_bytes: self.min_image_bytes,
            fast_hash_enabled: self.fast_hash_enabled,
            enabled_formats: self.enabled_formats.clone(),
            worker_exe: self.worker_exe.clone(),
            subproc_timeout: self.subproc_timeout,
        };

        let total_work =
            name_only_lane.len() + fast_text_lane.len() + fast_doc_lane.len() + slow_lane.len();
        let mut done_work = 0usize;
        let mut since_checkpoint = 0usize;

        // Lane 0: Ultra-fast filename-only index lane (zero subprocesses, 2000-row batches).
        // Ensures full-disk filename/pinyin search becomes usable within seconds before heavy docs finish.
        let empty_pool: Vec<Mutex<PersistentWorker>> = Vec::new();
        for chunk in name_only_lane.chunks(NAME_ONLY_BATCH_CHUNK_SIZE) {
            if cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
                stats.cancelled = true;
                break;
            }
            let prepared = prepare_batch_parallel(chunk, &opts, worker_count, &empty_pool);
            self.commit_prepared_batch(&prepared, &mut stats)?;
            done_work += chunk.len();
            since_checkpoint += chunk.len();
            if since_checkpoint >= WAL_CHECKPOINT_INTERVAL {
                let _ = self.conn.execute_batch(
                    "INSERT INTO docs(docs, rank) VALUES('merge', 200);
                     PRAGMA incremental_vacuum(2048);
                     PRAGMA wal_checkpoint(PASSIVE);",
                );
                since_checkpoint = 0;
            }
            if let Some(cb) = on_progress {
                let secs = t_start.elapsed().as_secs_f64().max(0.001);
                cb(ScanProgress {
                    phase: ScanPhase::FastLane,
                    done: done_work,
                    total: total_work,
                    indexed: stats.indexed,
                    updated: stats.updated,
                    skipped: stats.skipped,
                    rate_fps: done_work as f64 / secs,
                });
            }
        }

        // Lane 1: High-throughput pure text & code lane (in-process, 512-row batches).
        if !stats.cancelled {
            for chunk in fast_text_lane.chunks(TEXT_FAST_BATCH_CHUNK_SIZE) {
                if cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
                    stats.cancelled = true;
                    break;
                }
                let prepared = prepare_batch_parallel(chunk, &opts, worker_count, &empty_pool);
                self.commit_prepared_batch(&prepared, &mut stats)?;
                done_work += chunk.len();
                since_checkpoint += chunk.len();
                if since_checkpoint >= WAL_CHECKPOINT_INTERVAL {
                    let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                    since_checkpoint = 0;
                }
                if let Some(cb) = on_progress {
                    let secs = t_start.elapsed().as_secs_f64().max(0.001);
                    cb(ScanProgress {
                        phase: ScanPhase::FastLane,
                        done: done_work,
                        total: total_work,
                        indexed: stats.indexed,
                        updated: stats.updated,
                        skipped: stats.skipped,
                        rate_fps: done_work as f64 / secs,
                    });
                }
            }
        }

        // Persistent isolated worker pool shared across Lane 2 & Lane 3 (eliminates per-file CreateProcessW).
        let pool_size = worker_count.min(4);
        let worker_pool: Vec<Mutex<PersistentWorker>> =
            if !stats.cancelled && (!fast_doc_lane.is_empty() || !slow_lane.is_empty()) {
                opts.worker_exe
                    .as_ref()
                    .map(|exe| {
                        (0..pool_size)
                            .map(|_| Mutex::new(PersistentWorker::new(exe.clone())))
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

        // Lane 2: Office/WPS/OFD/PDF/Archive lane (< 4 MiB) via persistent isolated worker pool.
        if !stats.cancelled {
            for chunk in fast_doc_lane.chunks(DOC_WORKER_BATCH_CHUNK_SIZE) {
                if cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
                    stats.cancelled = true;
                    break;
                }
                let prepared = prepare_batch_parallel(chunk, &opts, worker_count, &worker_pool);
                self.commit_prepared_batch(&prepared, &mut stats)?;
                done_work += chunk.len();
                since_checkpoint += chunk.len();
                if since_checkpoint >= WAL_CHECKPOINT_INTERVAL {
                    let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                    since_checkpoint = 0;
                }
                if let Some(cb) = on_progress {
                    let secs = t_start.elapsed().as_secs_f64().max(0.001);
                    cb(ScanProgress {
                        phase: ScanPhase::FastLane,
                        done: done_work,
                        total: total_work,
                        indexed: stats.indexed,
                        updated: stats.updated,
                        skipped: stats.skipped,
                        rate_fps: done_work as f64 / secs,
                    });
                }
            }
        }

        // Lane 2: Slow lane (image OCR & heavy files >= 4 MiB) in smaller responsive chunks
        if !stats.cancelled {
            for chunk in slow_lane.chunks(32) {
                if cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
                    stats.cancelled = true;
                    break;
                }
                let prepared =
                    prepare_batch_parallel(chunk, &opts, worker_count.min(4), &worker_pool);
                self.commit_prepared_batch(&prepared, &mut stats)?;
                done_work += chunk.len();
                since_checkpoint += chunk.len();
                if since_checkpoint >= WAL_CHECKPOINT_INTERVAL {
                    let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                    since_checkpoint = 0;
                }
                if let Some(cb) = on_progress {
                    let secs = t_start.elapsed().as_secs_f64().max(0.001);
                    cb(ScanProgress {
                        phase: ScanPhase::SlowLane,
                        done: done_work,
                        total: total_work,
                        indexed: stats.indexed,
                        updated: stats.updated,
                        skipped: stats.skipped,
                        rate_fps: done_work as f64 / secs,
                    });
                }
            }
        }

        // Drop persistent worker pool promptly so idle workers exit cleanly before cleanup SQL.
        drop(worker_pool);

        if !stats.cancelled {
            let missing_ids: Vec<i64> = existing
                .iter()
                .filter(|(path, meta)| {
                    !alive.contains(path.as_str())
                        && !path.contains("!/")
                        && !relocated_ids.contains(&meta.id)
                })
                .map(|(_, meta)| meta.id)
                .collect();

            if !missing_ids.is_empty() {
                stats.removed = self.delete_file_ids(&missing_ids)?;
            }
            let orphan_archive_ids: Vec<i64> = existing
                .iter()
                .filter(|(path, _)| {
                    path.split_once("!/")
                        .map(|(parent, _)| !alive.contains(parent))
                        .unwrap_or(false)
                })
                .map(|(_, meta)| meta.id)
                .collect();
            if !orphan_archive_ids.is_empty() {
                stats.removed += self.delete_file_ids(&orphan_archive_ids)?;
            }

            // Synchronize filename-only fallback rows in FTS5 when toggling `index_all_filenames`.
            self.sync_filename_fallback_rows()?;

            // Keep FTS5 segments merged and reclaim freed pages incrementally after high-churn scans
            // so the database never accumulates gigabytes of dead freelist pages between manual optimizes.
            if stats.removed.saturating_add(stats.updated) >= 500 {
                let _ = self.conn.execute_batch(
                    "INSERT INTO docs(docs, rank) VALUES('merge', 500);
                     PRAGMA incremental_vacuum(8192);
                     PRAGMA wal_checkpoint(PASSIVE);",
                );
            }

            // Persist updated NTFS USN checkpoints if clean & complete (no deferred heavy files).
            if stats.deferred_heavy == 0 {
                for info in &live_usns {
                    let key = format!("usn.{}", info.drive);
                    let val = format!("{}:{}", info.journal_id, info.next_usn);
                    let _ = self.set_setting(&key, &val);
                }
            }

            // Record last scan completion timestamp in meta for O(1) freshness reporting.
            let now_ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            if now_ts > 0 {
                let _ = self.conn.execute(
                    "INSERT OR REPLACE INTO meta(key, value) VALUES('last_scan_at', ?1)",
                    [now_ts.to_string()],
                );
            }
        }

        Ok(stats)
    }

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
    fn delete_files_under_dir(&mut self, dir: &Path) -> Result<usize, AppError> {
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

    /// Incrementally indexes or updates a single file path on disk, or removes it if vanished.
    pub fn upsert_or_remove_path(&mut self, path: impl AsRef<Path>) -> Result<ScanStats, AppError> {
        let abs = normalize_path(path.as_ref());
        let path_str = abs.to_string_lossy().into_owned();
        let mut stats = ScanStats::default();

        let existing_row: Option<(i64, i64, f64, i64, Option<String>, i64)> = self
            .conn
            .query_row(
                "SELECT id, size, mtime, inode, fast_hash, status FROM files WHERE path = ?1",
                [&path_str],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "lookup file row", err))?;

        let existing_id = existing_row.as_ref().map(|r| r.0);

        let meta = match fs::symlink_metadata(&abs) {
            Ok(m) if m.is_file() && !m.file_type().is_symlink() => m,
            Ok(_) | Err(_) => {
                if let Some(id) = existing_id {
                    stats.removed = self.delete_file_ids(&[id])?;
                } else {
                    // Handle deleted or moved-away directories without waiting for a full reconcile.
                    stats.removed = self.delete_files_under_dir(&abs)?;
                }
                return Ok(stats);
            }
        };

        if self.scan_config.is_ext_excluded(&abs) {
            if let Some(id) = existing_id {
                stats.removed = self.delete_file_ids(&[id])?;
            }
            return Ok(stats);
        }

        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);

        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            meta.ino()
        };
        #[cfg(windows)]
        let inode = {
            use std::os::windows::fs::MetadataExt;
            meta.creation_time()
        };
        #[cfg(not(any(unix, windows)))]
        let inode = 0u64;

        let scanned = ScannedFile {
            path: abs,
            size: meta.len(),
            mtime,
            inode,
            is_cloud: crate::scanner::is_cloud_placeholder_meta(&meta),
        };
        stats.seen = 1;

        // Prune unchanged files before spawning any subprocess or writing SQLite.
        if let Some((_, prev_size, prev_mtime, prev_inode, ref prev_hash, prev_status)) =
            existing_row
        {
            if (prev_status == STATUS_OK || prev_status == STATUS_SKIPPED)
                && prev_size == scanned.size as i64
                && (prev_mtime - scanned.mtime).abs() < 1e-7
                && prev_inode == scanned.inode as i64
            {
                let routed = route_extractor(&scanned.path);
                let is_tiny_image = matches!(routed, Some(ExtractorKind::Image))
                    && scanned.size < self.min_image_bytes;
                let needs_body = !scanned.is_cloud
                    && !is_tiny_image
                    && routed.is_some_and(|k| self.enabled_formats.allows(k));
                let hash_unchanged = if needs_body
                    && self.fast_hash_enabled
                    && scanned.size >= FAST_HASH_THRESHOLD_BYTES
                {
                    compute_fast_hash(&scanned.path) == *prev_hash
                } else {
                    true
                };
                if hash_unchanged {
                    stats.skipped = 1;
                    return Ok(stats);
                }
            }
        }

        // Zero-reextract move/rename tracking for incremental single-file upserts (live watcher):
        // When `existing_row` is None, check if a vanished tracked row matches `(size, mtime, inode)`
        // (plus `fast_hash` when stored). Same-filename moves update `files.path` in place with
        // ZERO re-extraction and 100% preserved `docs`, `media_meta`, and `doc_vectors`;
        // filename renames preserve `file_id` and `doc_vectors` while refreshing `name_tokens`.
        let mut effective_existing_id = existing_id;
        if existing_row.is_none()
            && scanned.size > 0
            && !matches!(route_extractor(&scanned.path), Some(ExtractorKind::Archive))
        {
            let candidates: Vec<(i64, String, Option<String>)> = self
                .conn
                .prepare(
                    "SELECT id, path, fast_hash FROM files \
                     WHERE status = ?1 AND size = ?2 AND inode = ?3 \
                       AND ABS(mtime - ?4) < 0.001 AND path NOT LIKE '%!/%' \
                     LIMIT 8",
                )
                .ok()
                .and_then(|mut st| {
                    st.query_map(
                        params![
                            STATUS_OK,
                            scanned.size as i64,
                            scanned.inode as i64,
                            scanned.mtime
                        ],
                        |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, Option<String>>(2)?,
                            ))
                        },
                    )
                    .ok()
                    .map(|rows| rows.flatten().collect())
                })
                .unwrap_or_default();

            let new_fname = scanned.path.file_name();
            let mut vanished: Vec<(i64, String, Option<String>)> = candidates
                .into_iter()
                .filter(|(_, old_p, _)| !Path::new(old_p).exists())
                .collect();
            // Prefer exact same filename (move / folder rename) first.
            vanished.sort_by_key(|(_, old_p, _)| {
                if Path::new(old_p).file_name() == new_fname {
                    0u8
                } else {
                    1u8
                }
            });
            for (old_id, old_p, old_hash) in vanished {
                let hash_ok = match old_hash {
                    Some(ref h) => compute_fast_hash(&scanned.path).as_deref() == Some(h.as_str()),
                    None => true,
                };
                if !hash_ok {
                    continue;
                }
                let same_name = Path::new(&old_p).file_name() == new_fname;
                if self
                    .conn
                    .execute(
                        "UPDATE files SET path = ?1, mtime = ?2, inode = ?3 WHERE id = ?4",
                        params![&path_str, scanned.mtime, scanned.inode as i64, old_id],
                    )
                    .is_ok()
                {
                    let _ = self.conn.execute(
                        "UPDATE doc_vectors SET mtime = ?1 WHERE file_id = ?2",
                        params![scanned.mtime, old_id],
                    );
                    if same_name {
                        stats.skipped = 1;
                        let now_ts = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        if now_ts > 0 {
                            let _ = self.conn.execute(
                                "INSERT OR REPLACE INTO meta(key, value) VALUES('last_scan_at', ?1)",
                                [now_ts.to_string()],
                            );
                        }
                        return Ok(stats);
                    }
                    effective_existing_id = Some(old_id);
                    break;
                }
            }
        }

        let opts = PrepareOptions {
            max_bytes: self.max_bytes,
            min_image_bytes: self.min_image_bytes,
            fast_hash_enabled: self.fast_hash_enabled,
            enabled_formats: self.enabled_formats.clone(),
            worker_exe: self.worker_exe.clone(),
            subproc_timeout: self.subproc_timeout,
        };
        let prepared = vec![prepare_single(
            scanned,
            path_str,
            effective_existing_id,
            &opts,
            None,
        )];
        self.commit_prepared_batch(&prepared, &mut stats)?;
        let now_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if now_ts > 0 {
            let _ = self.conn.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES('last_scan_at', ?1)",
                [now_ts.to_string()],
            );
        }
        Ok(stats)
    }

    /// Incrementally scans and upserts files under a single newly-created or renamed directory
    /// subtree (capped at `max_files` so pasting a huge tree never stalls the live watcher).
    pub fn scan_directory_subtree(
        &mut self,
        dir: &Path,
        max_files: usize,
    ) -> Result<ScanStats, AppError> {
        let abs = normalize_path(dir);
        if !abs.is_dir() {
            return Ok(ScanStats::default());
        }
        let scan_out =
            scan_roots_with_control(std::slice::from_ref(&abs), &self.scan_config, None, None);
        let cap = if max_files == 0 { 4_000 } else { max_files };
        let mut total = ScanStats::default();
        for file in scan_out.files.into_iter().take(cap) {
            if let Ok(s) = self.upsert_or_remove_path(&file.path) {
                total.seen += s.seen;
                total.indexed += s.indexed;
                total.updated += s.updated;
                total.skipped += s.skipped;
                total.removed += s.removed;
                total.errors += s.errors;
            }
        }
        Ok(total)
    }

    /// Executes a boolean/phrase search query with filename boost, BM25 ranking, and snippets.
    pub fn search(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
    ) -> Result<SearchResult, SearchError> {
        self.search_filtered(query, limit, offset, &SearchFilter::default())
    }

    /// Executes a boolean/phrase, inline-operator, or regex search query with optional filters.
    pub fn search_filtered(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
        filter: &SearchFilter,
    ) -> Result<SearchResult, SearchError> {
        let mut eff_filter = filter.clone();
        let (effective_query, regex_pattern) = if filter.regex_mode {
            (String::new(), Some(query.trim().to_string()))
        } else {
            let mods = extract_inline_modifiers(query);
            for ext in mods.exts {
                if !eff_filter.exts.contains(&ext) {
                    eff_filter.exts.push(ext);
                }
            }
            if eff_filter.path_contains.is_none() {
                eff_filter.path_contains = mods.path_contains;
            }
            if eff_filter.min_size.is_none() {
                eff_filter.min_size = mods.min_size;
            }
            if eff_filter.max_size.is_none() {
                eff_filter.max_size = mods.max_size;
            }
            if eff_filter.min_mtime.is_none() {
                eff_filter.min_mtime = mods.min_mtime.map(|t| t as f64);
            }
            if eff_filter.max_mtime.is_none() {
                eff_filter.max_mtime = mods.max_mtime.map(|t| t as f64);
            }
            if mods.name_only {
                eff_filter.name_only = true;
            }
            (mods.residual_query, mods.regex_pattern)
        };

        if let Some(pattern) = regex_pattern {
            if pattern.is_empty() {
                return Err(SearchError::BadQuery(QueryError::new(
                    "empty regex pattern",
                    1,
                )));
            }
            return self.search_regex_filtered(
                &pattern,
                &effective_query,
                limit,
                offset,
                &eff_filter,
            );
        }

        let eff_limit = limit.clamp(1, 200);
        let has_media_filter = eff_filter.min_width.is_some() || eff_filter.min_height.is_some();
        let has_ext_group = eff_filter
            .ext_group
            .as_deref()
            .map(|s| !s.is_empty() && s != "all")
            .unwrap_or(false);

        let mut all_exts: Vec<String> = Vec::new();
        if let Some(ext) = eff_filter
            .ext
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let low = ext.to_ascii_lowercase();
            let dotted = if low.starts_with('.') {
                low
            } else {
                format!(".{low}")
            };
            all_exts.push(dotted);
        }
        for ext in &eff_filter.exts {
            let low = ext.trim().to_ascii_lowercase();
            if !low.is_empty() {
                let dotted = if low.starts_with('.') {
                    low
                } else {
                    format!(".{low}")
                };
                if !all_exts.contains(&dotted) {
                    all_exts.push(dotted);
                }
            }
        }

        let norm_path_sub = eff_filter
            .path_contains
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase());
        let has_any_metadata_filter = has_ext_group
            || !all_exts.is_empty()
            || norm_path_sub.is_some()
            || eff_filter.min_mtime.is_some()
            || eff_filter.max_mtime.is_some()
            || eff_filter.min_size.is_some()
            || eff_filter.max_size.is_some()
            || has_media_filter;

        let compiled_opt = if effective_query.trim().is_empty() && has_any_metadata_filter {
            None
        } else {
            Some(compile_query(&effective_query).map_err(SearchError::BadQuery)?)
        };

        let has_positive = compiled_opt
            .as_ref()
            .and_then(|c| c.positive.as_ref())
            .is_some();

        // Contentless FTS5 (`content=''`) only supports reading `docs` via `MATCH`,
        // so queries without a positive MATCH clause scan `files f JOIN docs_docsize ds`.
        let mut clauses: Vec<String> = Vec::new();
        let mut params_vec: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(ref compiled) = compiled_opt {
            if let Some(ref pos) = compiled.positive {
                let scoped_pos = if eff_filter.name_only {
                    format!("name_tokens : ({pos})")
                } else {
                    format!("({pos})")
                };
                let mut match_expr = scoped_pos;
                for neg in &compiled.negatives {
                    if eff_filter.name_only {
                        match_expr.push_str(&format!(" NOT (name_tokens : ({neg}))"));
                    } else {
                        match_expr.push_str(&format!(" NOT ({neg})"));
                    }
                }
                clauses.push("docs MATCH ?".to_string());
                params_vec.push(rusqlite::types::Value::Text(match_expr));
            } else {
                clauses.push("1 = 1".to_string());
                for neg in &compiled.negatives {
                    let neg_expr = if eff_filter.name_only {
                        format!("name_tokens : ({neg})")
                    } else {
                        neg.clone()
                    };
                    clauses.push(
                        "f.id NOT IN (SELECT rowid FROM docs WHERE docs MATCH ?)".to_string(),
                    );
                    params_vec.push(rusqlite::types::Value::Text(neg_expr));
                }
            }
        } else {
            clauses.push("1 = 1".to_string());
        }

        if let Some(ref grp) = eff_filter.ext_group {
            match grp.as_str() {
                "docs" => clauses.push("f.ext_group IN ('office', 'pdf')".to_string()),
                "text" | "office" | "pdf" | "archive" | "image" => {
                    clauses.push("f.ext_group = ?".to_string());
                    params_vec.push(rusqlite::types::Value::Text(grp.clone()));
                }
                _ => {}
            }
        }
        if !all_exts.is_empty() {
            let ext_parts: Vec<&str> = all_exts.iter().map(|_| "LOWER(f.path) LIKE ?").collect();
            clauses.push(format!("({})", ext_parts.join(" OR ")));
            for ext in &all_exts {
                params_vec.push(rusqlite::types::Value::Text(format!("%{ext}")));
            }
        }
        if let Some(ref sub) = norm_path_sub {
            clauses.push("INSTR(LOWER(f.path), ?) > 0".to_string());
            params_vec.push(rusqlite::types::Value::Text(sub.clone()));
        }
        if let Some(min_mt) = eff_filter.min_mtime {
            clauses.push("f.mtime >= ?".to_string());
            params_vec.push(rusqlite::types::Value::Real(min_mt));
        }
        if let Some(max_mt) = eff_filter.max_mtime {
            clauses.push("f.mtime <= ?".to_string());
            params_vec.push(rusqlite::types::Value::Real(max_mt));
        }
        if let Some(min_sz) = eff_filter.min_size {
            clauses.push("f.size >= ?".to_string());
            params_vec.push(rusqlite::types::Value::Integer(min_sz as i64));
        }
        if let Some(max_sz) = eff_filter.max_size {
            clauses.push("f.size <= ?".to_string());
            params_vec.push(rusqlite::types::Value::Integer(max_sz as i64));
        }

        if let Some(mw) = eff_filter.min_width {
            clauses.push("m.width >= ?".to_string());
            params_vec.push(rusqlite::types::Value::Integer(mw as i64));
        }
        if let Some(mh) = eff_filter.min_height {
            clauses.push("m.height >= ?".to_string());
            params_vec.push(rusqlite::types::Value::Integer(mh as i64));
        }

        let mut from_clause = if has_positive {
            String::from("FROM docs JOIN files f ON f.id = docs.rowid")
        } else {
            String::from("FROM files f JOIN docs_docsize ds ON ds.id = f.id")
        };
        if has_media_filter {
            from_clause.push_str(" JOIN media_meta m ON m.file_id = f.id");
        }

        let where_sql = clauses.join(" AND ");
        // Fast-path: when a positive FTS5 MATCH query has no metadata filters, counting directly
        // on `docs` skips tens of thousands of random B-tree lookups into the `files` table.
        let use_fts_only_fastpath = has_positive && !has_any_metadata_filter;
        let count_sql = if use_fts_only_fastpath {
            "SELECT COUNT(*) FROM docs WHERE docs MATCH ?".to_string()
        } else {
            format!("SELECT COUNT(*) {from_clause} WHERE {where_sql}")
        };

        let total: i64 = self
            .conn
            .query_row(&count_sql, params_from_iter(params_vec.iter()), |row| {
                row.get(0)
            })
            .map_err(|err| {
                SearchError::Storage(AppError::with_source(
                    ErrorKind::Internal,
                    "count search results",
                    err,
                ))
            })?;

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);

        let highlight_terms: Vec<String> = compiled_opt
            .as_ref()
            .map(|c| c.highlight_terms.clone())
            .unwrap_or_default();
        let near_groups: Vec<Vec<String>> = compiled_opt
            .as_ref()
            .map(|c| c.near_groups.clone())
            .unwrap_or_default();
        let logical_term_groups: Vec<Vec<String>> = compiled_opt
            .as_ref()
            .map(|c| c.logical_term_groups.clone())
            .unwrap_or_default();
        let pos_match_expr: Option<String> = compiled_opt.as_ref().and_then(|c| c.positive.clone());
        let neg_match_exprs: Vec<String> = compiled_opt
            .as_ref()
            .map(|c| c.negatives.clone())
            .unwrap_or_default();

        // Fixed deterministic rerank window guarantees exact pagination consistency across
        // page boundaries (e.g. 0..5 + 5..10 + 10..15 == 0..15 and 395..400 + 400..405).
        const RERANK_WINDOW: usize = 800;
        let use_multi_signal_rerank = has_positive
            && matches!(eff_filter.sort_by, SortOrder::Relevance)
            && !eff_filter.name_only
            && offset < RERANK_WINDOW;

        let score_expr = if has_positive {
            if use_multi_signal_rerank {
                // Fetch pure BM25; multi-signal reranker below applies proximity, filename,
                // path-quality demotion, version maturity, and gentle time decay cleanly.
                "bm25(docs, 0.0, 4.0, 1.0)".to_string()
            } else {
                match eff_filter.sort_by {
                    SortOrder::Relevance => format!(
                        "(bm25(docs, 0.0, 4.0, 1.0) * (1.0 + 0.15 / (1.0 + MAX(0.0, ({now_secs:.3} - f.mtime) / 86400.0) / 90.0)))"
                    ),
                    _ => "bm25(docs, 0.0, 4.0, 1.0)".to_string(),
                }
            }
        } else {
            "0.0".to_string()
        };
        let order_expr = match eff_filter.sort_by {
            SortOrder::Relevance => {
                if has_positive {
                    "score ASC, f.mtime DESC, f.id DESC"
                } else {
                    "f.mtime DESC, f.id DESC"
                }
            }
            SortOrder::MtimeDesc => "f.mtime DESC, score ASC",
            SortOrder::SizeDesc => "f.size DESC, score ASC",
            SortOrder::NameAsc => "f.path ASC",
        };

        let fetch_limit = if use_multi_signal_rerank {
            RERANK_WINDOW
        } else {
            eff_limit
        };
        let fetch_offset = if use_multi_signal_rerank { 0 } else { offset };

        // Defer `media_meta` lookup to the final page (`<= eff_limit` rows) unless filtering on
        // media dimensions, and use an FTS5-only Top-K subquery when no metadata filters exist
        // so SQLite avoids joining tens of thousands of non-top-K `files` rows.
        let use_fts_topk_subquery = use_fts_only_fastpath
            && matches!(eff_filter.sort_by, SortOrder::Relevance)
            && (use_multi_signal_rerank || eff_filter.name_only);

        let select_sql = if use_fts_topk_subquery {
            "SELECT f.id AS id, f.path AS path, f.size AS size, f.mtime AS mtime, f.status AS status, \
             sub.score AS score, NULL AS m_width, NULL AS m_height, NULL AS m_taken_at \
             FROM ( \
               SELECT rowid AS id, bm25(docs, 0.0, 4.0, 1.0) AS score \
               FROM docs WHERE docs MATCH ? \
               ORDER BY score ASC, rowid DESC LIMIT ? OFFSET ? \
             ) sub JOIN files f ON f.id = sub.id"
                .to_string()
        } else if has_media_filter {
            format!(
                "SELECT f.id AS id, f.path AS path, f.size AS size, f.mtime AS mtime, f.status AS status, \
                 {score_expr} AS score, m.width AS m_width, m.height AS m_height, m.taken_at AS m_taken_at \
                 {from_clause} WHERE {where_sql} ORDER BY {order_expr} LIMIT ? OFFSET ?"
            )
        } else {
            format!(
                "SELECT f.id AS id, f.path AS path, f.size AS size, f.mtime AS mtime, f.status AS status, \
                 {score_expr} AS score, NULL AS m_width, NULL AS m_height, NULL AS m_taken_at \
                 {from_clause} WHERE {where_sql} ORDER BY {order_expr} LIMIT ? OFFSET ?"
            )
        };

        #[derive(Clone)]
        struct CandidateRow {
            id: i64,
            path: String,
            size: u64,
            mtime: f64,
            status: i64,
            score: f64,
            width: Option<u32>,
            height: Option<u32>,
            taken_at: Option<String>,
        }

        let mut candidates: Vec<CandidateRow> = Vec::new();
        let mut seen_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();

        if total > 0 {
            let mut all_params = params_vec.clone();
            all_params.push(rusqlite::types::Value::Integer(fetch_limit as i64));
            all_params.push(rusqlite::types::Value::Integer(fetch_offset as i64));

            let mut stmt = self.conn.prepare_cached(&select_sql).map_err(|err| {
                SearchError::Storage(AppError::with_source(
                    ErrorKind::Internal,
                    "prepare search query",
                    err,
                ))
            })?;

            let map_candidate_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<CandidateRow> {
                Ok(CandidateRow {
                    id: row.get::<_, i64>(0)?,
                    path: row.get::<_, String>(1)?,
                    size: row.get::<_, i64>(2)?.max(0) as u64,
                    mtime: row.get::<_, f64>(3)?,
                    status: row.get::<_, i64>(4)?,
                    score: row.get::<_, f64>(5)?,
                    width: row.get::<_, Option<i64>>(6)?.map(|v| v.max(0) as u32),
                    height: row.get::<_, Option<i64>>(7)?.map(|v| v.max(0) as u32),
                    taken_at: row.get::<_, Option<String>>(8)?,
                })
            };

            let rows = stmt
                .query_map(params_from_iter(all_params.iter()), map_candidate_row)
                .map_err(|err| {
                    SearchError::Storage(AppError::with_source(
                        ErrorKind::Internal,
                        "execute search query",
                        err,
                    ))
                })?;

            for row_res in rows {
                let row = row_res.map_err(|err| {
                    SearchError::Storage(AppError::with_source(
                        ErrorKind::Internal,
                        "read search hit row",
                        err,
                    ))
                })?;
                if seen_ids.insert(row.id) {
                    candidates.push(row);
                }
            }
        }

        // Multi-signal recall & reranking for `SortOrder::Relevance`:
        // Combines native FTS5 NEAR proximity (supporting camelCase & OR branches, zero re-indexing),
        // clean-path anti-flooding recall, filename logical-slot + pinyin + T2S coverage, version
        // maturity, root-relative noise path demotion, and gentle recency (1.15x).
        if use_multi_signal_rerank && !candidates.is_empty() {
            let mut tight_near_ids: std::collections::HashSet<i64> =
                std::collections::HashSet::new();
            let mut para_near_ids: std::collections::HashSet<i64> =
                std::collections::HashSet::new();

            // Helper to run an auxiliary FTS5 recall lane sharing identical metadata filters.
            let run_aux_sql = |conn: &Connection,
                               sql: &str,
                               aux_match: String,
                               aux_limit: usize|
             -> Vec<CandidateRow> {
                if params_vec.is_empty() {
                    return Vec::new();
                }
                let mut aux_params = params_vec.clone();
                aux_params[0] = rusqlite::types::Value::Text(aux_match);
                aux_params.push(rusqlite::types::Value::Integer(aux_limit as i64));
                aux_params.push(rusqlite::types::Value::Integer(0));
                let Ok(mut aux_stmt) = conn.prepare_cached(sql) else {
                    return Vec::new();
                };
                let Ok(iter) = aux_stmt.query_map(params_from_iter(aux_params.iter()), |row| {
                    Ok(CandidateRow {
                        id: row.get::<_, i64>(0)?,
                        path: row.get::<_, String>(1)?,
                        size: row.get::<_, i64>(2)?.max(0) as u64,
                        mtime: row.get::<_, f64>(3)?,
                        status: row.get::<_, i64>(4)?,
                        score: row.get::<_, f64>(5)?,
                        width: row.get::<_, Option<i64>>(6)?.map(|v| v.max(0) as u32),
                        height: row.get::<_, Option<i64>>(7)?.map(|v| v.max(0) as u32),
                        taken_at: row.get::<_, Option<String>>(8)?,
                    })
                }) else {
                    return Vec::new();
                };
                iter.flatten().collect()
            };

            // Clean-path SQL variant prevents 500+ WPS backup or WeChat cache files from
            // crowding genuine working-directory documents out of top-N recall lanes.
            let select_clean_sql = if has_media_filter {
                format!(
                    "SELECT f.id AS id, f.path AS path, f.size AS size, f.mtime AS mtime, f.status AS status, \
                     {score_expr} AS score, m.width AS m_width, m.height AS m_height, m.taken_at AS m_taken_at \
                     {from_clause} WHERE {where_sql} \
                     AND LOWER(f.path) NOT LIKE '%kingsoft\\office6\\backup%' \
                     AND LOWER(f.path) NOT LIKE '%kingsoft/office6/backup%' \
                     AND LOWER(f.path) NOT LIKE '%\\office6\\backup\\%' \
                     AND LOWER(f.path) NOT LIKE '%/office6/backup/%' \
                     AND LOWER(f.path) NOT LIKE '%wechat files%' \
                     AND LOWER(f.path) NOT LIKE '%xwechat_files%' \
                     ORDER BY {order_expr} LIMIT ? OFFSET ?"
                )
            } else {
                format!(
                    "SELECT f.id AS id, f.path AS path, f.size AS size, f.mtime AS mtime, f.status AS status, \
                     {score_expr} AS score, NULL AS m_width, NULL AS m_height, NULL AS m_taken_at \
                     {from_clause} WHERE {where_sql} \
                     AND LOWER(f.path) NOT LIKE '%kingsoft\\office6\\backup%' \
                     AND LOWER(f.path) NOT LIKE '%kingsoft/office6/backup%' \
                     AND LOWER(f.path) NOT LIKE '%\\office6\\backup\\%' \
                     AND LOWER(f.path) NOT LIKE '%/office6/backup/%' \
                     AND LOWER(f.path) NOT LIKE '%wechat files%' \
                     AND LOWER(f.path) NOT LIKE '%xwechat_files%' \
                     ORDER BY {order_expr} LIMIT ? OFFSET ?"
                )
            };

            let is_clean_path_fast = |p: &str| -> bool {
                let low = p.to_ascii_lowercase();
                !low.contains("kingsoft\\office6\\backup")
                    && !low.contains("kingsoft/office6/backup")
                    && !low.contains("\\office6\\backup\\")
                    && !low.contains("/office6/backup/")
                    && !low.contains("wechat files")
                    && !low.contains("xwechat_files")
            };

            // Index-only FTS5 rowid scan used when `total <= fetch_limit` (all candidates are
            // already loaded, so we only need membership in NEAR proximity sets).
            let run_fts_rowids_only = |conn: &Connection, aux_match: &str| -> Vec<i64> {
                let Ok(mut id_stmt) =
                    conn.prepare_cached("SELECT rowid FROM docs WHERE docs MATCH ?1")
                else {
                    return Vec::new();
                };
                let Ok(iter) = id_stmt.query_map([aux_match], |r| r.get::<_, i64>(0)) else {
                    return Vec::new();
                };
                iter.flatten().collect()
            };

            let append_negatives = |base: String| -> String {
                let mut expr = base;
                for neg in &neg_match_exprs {
                    expr.push_str(&format!(" NOT ({neg})"));
                }
                expr
            };

            // Build combined FTS5 NEAR expression across `near_groups` (handles camelCase & OR branches).
            let build_near_expr = |groups: &[Vec<String>], dist: usize| -> Option<(String, bool)> {
                if groups.len() < 2 || groups.len() > 6 {
                    return None;
                }
                const MAX_COMBOS: usize = 8;
                let mut combos: Vec<Vec<&str>> = vec![Vec::new()];
                let mut capped = false;
                for grp in groups {
                    let mut next = Vec::new();
                    'outer: for prefix in &combos {
                        for phrase in grp {
                            if next.len() >= MAX_COMBOS {
                                capped = true;
                                break 'outer;
                            }
                            let mut item = prefix.clone();
                            item.push(phrase.as_str());
                            next.push(item);
                        }
                    }
                    combos = next;
                }
                if combos.is_empty() {
                    return None;
                }
                let clauses: Vec<String> = combos
                    .into_iter()
                    .map(|c| format!("NEAR({}, {dist})", c.join(" ")))
                    .collect();
                let all_covered = !capped && groups.len() == logical_term_groups.len();
                let expr = if clauses.len() == 1 {
                    clauses.into_iter().next().unwrap()
                } else {
                    format!("({})", clauses.join(" OR "))
                };
                Some((expr, all_covered))
            };

            let all_candidates_loaded = (total as usize) <= fetch_limit;
            let need_clean_lane = (total as usize) > 150;
            let mut tight_clean_total = 0usize;

            if let Some((tight_core, all_covered)) = build_near_expr(&near_groups, 15) {
                let tight_base = if all_covered {
                    tight_core
                } else if let Some(ref pos) = pos_match_expr {
                    format!("({pos}) AND {tight_core}")
                } else {
                    tight_core
                };
                let tight_match = append_negatives(tight_base);
                if all_candidates_loaded {
                    for id in run_fts_rowids_only(&self.conn, &tight_match) {
                        if seen_ids.contains(&id) {
                            tight_near_ids.insert(id);
                        }
                    }
                } else {
                    let tight_rows = run_aux_sql(&self.conn, &select_sql, tight_match.clone(), 200);
                    let tight_saturated = tight_rows.len() >= 200;
                    let tight_clean_cnt = tight_rows
                        .iter()
                        .filter(|r| is_clean_path_fast(&r.path))
                        .count();
                    tight_clean_total = tight_clean_cnt;
                    for row in tight_rows {
                        tight_near_ids.insert(row.id);
                        if seen_ids.insert(row.id) {
                            candidates.push(row);
                        }
                    }
                    if need_clean_lane && tight_saturated && tight_clean_cnt < 80 {
                        for row in run_aux_sql(&self.conn, &select_clean_sql, tight_match, 200) {
                            tight_near_ids.insert(row.id);
                            if seen_ids.insert(row.id) {
                                candidates.push(row);
                            }
                        }
                    }
                }
            }

            // Paragraph-scale proximity widened to 120 tokens so 3-term Chinese paragraphs (~90-120 chars
            // including `xbk` punctuation markers) still receive paragraph proximity credit.
            // Skip redundant full-corpus paragraph scan when `tight_near` already yielded >= 150 clean
            // strictly-stronger tight-proximity matches.
            if all_candidates_loaded || tight_clean_total < 150 {
                if let Some((para_core, all_covered)) = build_near_expr(&near_groups, 120) {
                    let para_base = if all_covered {
                        para_core
                    } else if let Some(ref pos) = pos_match_expr {
                        format!("({pos}) AND {para_core}")
                    } else {
                        para_core
                    };
                    let para_match = append_negatives(para_base);
                    if all_candidates_loaded {
                        for id in run_fts_rowids_only(&self.conn, &para_match) {
                            if seen_ids.contains(&id) {
                                para_near_ids.insert(id);
                            }
                        }
                    } else {
                        let para_rows =
                            run_aux_sql(&self.conn, &select_sql, para_match.clone(), 250);
                        let para_saturated = para_rows.len() >= 250;
                        let para_clean_cnt = para_rows
                            .iter()
                            .filter(|r| is_clean_path_fast(&r.path))
                            .count();
                        for row in para_rows {
                            para_near_ids.insert(row.id);
                            if seen_ids.insert(row.id) {
                                candidates.push(row);
                            }
                        }
                        if need_clean_lane && para_saturated && para_clean_cnt < 80 {
                            for row in run_aux_sql(&self.conn, &select_clean_sql, para_match, 200) {
                                para_near_ids.insert(row.id);
                                if seen_ids.insert(row.id) {
                                    candidates.push(row);
                                }
                            }
                        }
                    }
                }
            }

            // Large result set anti-flooding & filename recall lanes:
            if (total as usize) > fetch_limit {
                if let Some(ref pos) = pos_match_expr {
                    // Clean-path fallback lane only when candidate pool is genuinely flooded by backups.
                    let clean_cand_cnt = candidates
                        .iter()
                        .filter(|r| is_clean_path_fast(&r.path))
                        .count();
                    if clean_cand_cnt < 80 {
                        let clean_pos = append_negatives(format!("({pos})"));
                        for row in run_aux_sql(&self.conn, &select_clean_sql, clean_pos, 200) {
                            if seen_ids.insert(row.id) {
                                candidates.push(row);
                            }
                        }
                    }

                    if !near_groups.is_empty() {
                        // Lane 4a: Exact full-filename match (all logical slots in `name_tokens`),
                        // preventing 250+ single-term filename matches from crowding out core docs.
                        let mut name_all_clean_cnt = 0usize;
                        if near_groups.len() >= 2 {
                            let slot_exprs: Vec<String> = near_groups
                                .iter()
                                .map(|g| {
                                    if g.len() == 1 {
                                        g[0].clone()
                                    } else {
                                        format!("({})", g.join(" OR "))
                                    }
                                })
                                .collect();
                            let name_all_match = append_negatives(format!(
                                "name_tokens : ({})",
                                slot_exprs.join(" AND ")
                            ));
                            for row in run_aux_sql(&self.conn, &select_sql, name_all_match, 200) {
                                if is_clean_path_fast(&row.path) {
                                    name_all_clean_cnt += 1;
                                }
                                if seen_ids.insert(row.id) {
                                    candidates.push(row);
                                }
                            }
                        }

                        // Lane 4b: Any-term filename match (skipped only when Lane 4a already
                        // yielded >= 100 clean full-filename matches).
                        if name_all_clean_cnt < 100 {
                            let flat_phrases: Vec<String> =
                                near_groups.iter().flat_map(|g| g.iter().cloned()).collect();
                            if !flat_phrases.is_empty() {
                                let name_or = flat_phrases.join(" OR ");
                                let name_match = append_negatives(format!(
                                    "({pos}) AND (name_tokens : ({name_or}))"
                                ));
                                for row in run_aux_sql(&self.conn, &select_sql, name_match, 200) {
                                    if seen_ids.insert(row.id) {
                                        candidates.push(row);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Load configured roots once so noise-path classification evaluates only root-relative
            // subdirectories and never mispenalizes work folders nested under `D:\Temp\` or `/tmp/`.
            let norm_roots: Vec<String> = self
                .conn
                .prepare("SELECT path FROM roots WHERE enabled = 1")
                .ok()
                .and_then(|mut s| {
                    s.query_map([], |r| r.get::<_, String>(0)).ok().map(|rows| {
                        rows.flatten()
                            .map(|p| p.replace('\\', "/").trim_end_matches('/').to_lowercase())
                            .filter(|p| !p.is_empty())
                            .collect()
                    })
                })
                .unwrap_or_default();

            let normalize_for_name_match = |s: &str| -> String {
                use unicode_normalization::UnicodeNormalization;
                let phr = crate::tokenizer::normalize_cjk_phrases(s);
                phr.nfkc()
                    .flat_map(|c| c.to_lowercase())
                    .map(crate::tokenizer::normalize_cjk_char)
                    .collect()
            };

            // Build normalized logical AND slots (prevents OR branches from diluting filename coverage).
            let norm_term_slots: Vec<Vec<String>> = {
                let raw_slots: Vec<Vec<String>> = if !logical_term_groups.is_empty() {
                    logical_term_groups.clone()
                } else {
                    highlight_terms.iter().map(|t| vec![t.clone()]).collect()
                };
                let mut out: Vec<Vec<String>> = Vec::new();
                for slot in raw_slots {
                    let mut norm_slot: Vec<String> = Vec::new();
                    for raw in slot {
                        let t = raw.trim().trim_matches('*');
                        if t.is_empty() {
                            continue;
                        }
                        let norm = normalize_for_name_match(t);
                        if !norm.is_empty() && !norm_slot.contains(&norm) {
                            norm_slot.push(norm);
                        }
                    }
                    if !norm_slot.is_empty() {
                        out.push(norm_slot);
                    }
                }
                out
            };

            let cjk_terms: Vec<&str> = highlight_terms
                .iter()
                .map(|t| t.trim_end_matches('*'))
                .filter(|t| is_boundary_checkable_cjk_term(t))
                .collect();

            let total_slots = norm_term_slots.len().max(1);
            for cand in &mut candidates {
                let norm_path = cand.path.replace('\\', "/").to_lowercase();
                let rel_path = strip_longest_root_prefix(&norm_path, &norm_roots);
                let fname_raw = Path::new(&cand.path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&cand.path);
                let fname_stem = Path::new(fname_raw)
                    .file_stem()
                    .and_then(|n| n.to_str())
                    .unwrap_or(fname_raw);
                let fname_ext_norm = Path::new(fname_raw)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
                    .unwrap_or_default();
                let fname_norm = normalize_for_name_match(fname_stem);
                let fname_low = fname_raw.to_ascii_lowercase();

                // Directory segments inside configured root (excluding filename) for exact segment matching
                // so innocent names like `WorklinkCache` are never misclassified as `Cache`.
                let dir_part = rel_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                let dir_segs: Vec<&str> = dir_part.split('/').filter(|s| !s.is_empty()).collect();

                // Strict 5-tier path quality demotion (never hides files, only yields priority to working docs).
                let (path_mult, bonus_mult, allow_recency, noise_penalty) = if fname_low
                    .starts_with("~$")
                    || fname_low.starts_with("~wrl")
                    || fname_low.starts_with(".~lock.")
                {
                    // Corrupt / temporary Office lock files must always rank strictly below real docs.
                    (0.25_f64, 0.15_f64, false, 12.0_f64)
                } else if rel_path.contains("kingsoft/office6/backup")
                    || rel_path.contains("/office6/backup/")
                {
                    (0.50_f64, 0.72_f64, false, 7.5_f64)
                } else if rel_path.contains("xwechat_files")
                    || rel_path.contains("wechat files")
                    || dir_segs.iter().any(|&s| s == "backup" || s == "backups")
                {
                    (0.72_f64, 0.82_f64, false, 4.5_f64)
                } else if dir_segs
                    .iter()
                    .any(|&s| s == "cache" || s == "temp" || s == "tmp")
                {
                    (0.85_f64, 0.90_f64, false, 2.0_f64)
                } else {
                    (1.0_f64, 1.0_f64, true, 0.0_f64)
                };

                // Gentle time decay (up to 1.15x, 90-day half-life): keeps newest revisions above
                // older copies of the same document without letting weak 2026 noise beat strong 2024 hits.
                let age_days = ((now_secs - cand.mtime) / 86_400.0).max(0.0);
                let recency_mult = if allow_recency {
                    1.0 + 0.15 / (1.0 + age_days / 90.0)
                } else {
                    1.0
                };

                // Multi-term proximity boost (FTS5 native NEAR position matching).
                let prox_bonus = if tight_near_ids.contains(&cand.id) {
                    -16.0
                } else if para_near_ids.contains(&cand.id) {
                    -7.0
                } else {
                    0.0
                };

                // Filename logical-slot coverage (supports Simplified/Traditional normalization,
                // extension tokens, and Chinese Pinyin initials/full-spelling matches).
                let mut matched_slots = 0usize;
                let mut prefix_in_name = false;
                for slot in &norm_term_slots {
                    let mut slot_hit = false;
                    for term in slot {
                        if fname_norm.contains(term.as_str()) {
                            slot_hit = true;
                            if fname_norm.starts_with(term.as_str()) {
                                prefix_in_name = true;
                            }
                            break;
                        }
                        if !fname_ext_norm.is_empty() && fname_ext_norm == term.as_str() {
                            slot_hit = true;
                            break;
                        }
                        if crate::tokenizer::filename_matches_pinyin_query(fname_stem, term) {
                            slot_hit = true;
                            break;
                        }
                    }
                    if slot_hit {
                        matched_slots += 1;
                    }
                }
                let name_bonus = if matched_slots == 0 {
                    0.0
                } else if matched_slots >= total_slots {
                    -24.0 - if prefix_in_name { 3.5 } else { 0.0 }
                } else {
                    let ratio = matched_slots as f64 / total_slots as f64;
                    -(6.0 + 8.0 * ratio) - if prefix_in_name { 3.5 } else { 0.0 }
                };

                // Deterministic pre-pagination CJK exact-word filename boost (ensures pagination
                // consistency & exact parity between `skip_heavy_snippets = true/false`).
                let cjk_exact_bonus = if self.cjk_boundary_filter
                    && !cjk_terms.is_empty()
                    && cjk_terms
                        .iter()
                        .any(|&term| classify_cjk_match(term, fname_raw) == CjkMatchKind::ExactWord)
                {
                    -1.5
                } else {
                    0.0
                };

                // Version maturity & duplicate-copy suffix micro-adjustment (`终稿`/`定稿` > `v2` > `v1` > `初稿`,
                // clean original > `(1)`/`副本`).
                let version_adj = version_stage_adjustment(fname_stem);

                let base = cand.score.min(-0.1);
                cand.score = base * path_mult * recency_mult
                    + (prox_bonus + name_bonus + cjk_exact_bonus) * bonus_mult
                    + version_adj
                    + noise_penalty;
            }

            candidates.sort_by(|a, b| {
                a.score
                    .total_cmp(&b.score)
                    .then_with(|| b.mtime.total_cmp(&a.mtime))
                    .then_with(|| b.id.cmp(&a.id))
            });

            if offset >= candidates.len() {
                candidates.clear();
            } else {
                candidates = candidates
                    .into_iter()
                    .skip(offset)
                    .take(eff_limit)
                    .collect();
            }
        }

        // Batch-hydrate `media_meta` ONLY for the final `<= eff_limit` page hits when not
        // already joined via `has_media_filter`, avoiding tens of thousands of B-tree lookups.
        if !has_media_filter && !candidates.is_empty() {
            if let Ok(mut meta_stmt) = self
                .conn
                .prepare_cached("SELECT width, height, taken_at FROM media_meta WHERE file_id = ?1")
            {
                for cand in &mut candidates {
                    if let Ok((w, h, t)) = meta_stmt.query_row([cand.id], |r| {
                        Ok((
                            r.get::<_, Option<i64>>(0)?,
                            r.get::<_, Option<i64>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    }) {
                        cand.width = w.map(|v| v.max(0) as u32);
                        cand.height = h.map(|v| v.max(0) as u32);
                        cand.taken_at = t;
                    }
                }
            }
        }

        // Lazily reuse ONE persistent worker across all heavy hits in this page instead of
        // spawning up to 20 cold subprocesses per CLI/MCP search.
        let mut snippet_worker = if !eff_filter.skip_heavy_snippets {
            self.worker_exe
                .as_ref()
                .map(|exe| PersistentWorker::new(exe.clone()))
        } else {
            None
        };

        let mut hits = Vec::with_capacity(candidates.len());
        for cand in candidates {
            let CandidateRow {
                id,
                path,
                size,
                mtime,
                status,
                score,
                width,
                height,
                taken_at,
            } = cand;

            let snippet = if eff_filter.skip_heavy_snippets {
                if status != STATUS_OK || eff_filter.name_only {
                    let fname = Path::new(&path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&path);
                    format!("[文件名匹配] {fname}")
                } else {
                    String::new()
                }
            } else if status == STATUS_OK {
                read_snippet_on_demand_with_worker(
                    Path::new(&path),
                    &highlight_terms,
                    snippet_worker.as_mut(),
                    self.subproc_timeout,
                )
            } else {
                String::new()
            };
            hits.push(SearchHit {
                id,
                path,
                size,
                mtime,
                score,
                snippet,
                width,
                height,
                taken_at,
            });
        }

        // Stage 3: True Hybrid Retrieval (BM25 + Persistent Local SQLite Vector Recall + RRF Fusion)
        let mut adj_total = total.max(0) as usize;
        if !eff_filter.skip_vector_recall
            && matches!(eff_filter.sort_by, SortOrder::Relevance)
            && offset == 0
            && !eff_filter.name_only
            && !effective_query.trim().is_empty()
        {
            if let Some(sem_cfg) = self.semantic_config() {
                if let Ok(Some((fused, newly_recalled))) = self.fuse_with_persistent_vectors(
                    effective_query.trim(),
                    hits.clone(),
                    eff_limit,
                    &eff_filter,
                ) {
                    adj_total = adj_total.saturating_add(newly_recalled).max(fused.len());
                    hits = fused;
                } else if eff_filter.semantic_rerank && hits.len() > 1 {
                    if let Ok(reranked) = rerank_hits_rrf(query, &hits, &sem_cfg) {
                        hits = reranked;
                    }
                }
            }
        }

        Ok(SearchResult {
            total: adj_total,
            limit: eff_limit,
            offset,
            hits,
        })
    }

    /// Suggests a live edit-distance-1 spelling correction (`did_you_mean`) when a strict FTS5
    /// query returns 0 hits. Works across English/code words (`databse` -> `database`), Pinyin
    /// (`gonwen` -> `gongwen`), and 3+ char CJK phrases (`丹东冈` -> `丹东港`) by probing bounded
    /// FTS5 prefix/bigram anchors (<5 ms, zero extra schema tables, never alters strict search).
    pub fn suggest_typo_correction(&self, query: &str, filter: &SearchFilter) -> Option<String> {
        let mods = extract_inline_modifiers(query);
        let residual = mods.residual_query.trim();
        if residual.is_empty()
            || residual.contains('"')
            || residual.contains('*')
            || residual.contains('/')
            || residual.len() > 80
        {
            return None;
        }
        let tokens: Vec<&str> = residual.split_whitespace().collect();
        if tokens.is_empty() || tokens.len() > 4 {
            return None;
        }

        let mut changed = false;
        let mut out_tokens: Vec<String> = Vec::with_capacity(tokens.len());
        let mut probe_filter = filter.clone();
        probe_filter.skip_heavy_snippets = true;

        for &tok in &tokens {
            if tok.starts_with('-')
                || tok.starts_with('!')
                || tok.eq_ignore_ascii_case("OR")
                || tok.eq_ignore_ascii_case("AND")
            {
                out_tokens.push(tok.to_string());
                continue;
            }
            // If this individual token already hits, keep it verbatim.
            if self
                .search_filtered(tok, 1, 0, &probe_filter)
                .map(|r| r.total > 0)
                .unwrap_or(false)
            {
                out_tokens.push(tok.to_string());
                continue;
            }

            if let Some(fixed) = self.suggest_single_token_correction(tok, &probe_filter) {
                out_tokens.push(fixed);
                changed = true;
            } else {
                out_tokens.push(tok.to_string());
            }
        }

        if !changed {
            return None;
        }
        let candidate_query = out_tokens.join(" ");
        if self
            .search_filtered(&candidate_query, 1, 0, &probe_filter)
            .map(|r| r.total > 0)
            .unwrap_or(false)
        {
            Some(candidate_query)
        } else {
            None
        }
    }

    fn suggest_single_token_correction(
        &self,
        tok: &str,
        probe_filter: &SearchFilter,
    ) -> Option<String> {
        let chars: Vec<char> = tok.chars().collect();
        let all_ascii_alnum = chars.iter().all(|c| c.is_ascii_alphanumeric());
        let all_cjk = chars.iter().all(|&c| {
            let cp = c as u32;
            (0x4E00..=0x9FFF).contains(&cp) || (0x3400..=0x4DBF).contains(&cp)
        });

        if all_ascii_alnum && chars.len() >= 4 {
            let low = tok.to_ascii_lowercase();
            // 1) Fast direct adjacent-transposition probes (e.g. `invoce` / `databsae` / `gonwen`)
            for i in 0..chars.len() - 1 {
                let mut swapped = chars.clone();
                swapped.swap(i, i + 1);
                let cand: String = swapped.into_iter().collect();
                if cand.to_ascii_lowercase() != low
                    && self
                        .search_filtered(&cand, 1, 0, probe_filter)
                        .map(|r| r.total > 0)
                        .unwrap_or(false)
                {
                    return Some(cand);
                }
            }
            // 2) Prefix-anchor vocabulary harvest from top matching filenames + snippets
            let prefix_len = if chars.len() >= 6 { 3 } else { 2 };
            let prefix_q = format!("{}*", &low[..prefix_len]);
            let mut harvest_filter = probe_filter.clone();
            harvest_filter.skip_heavy_snippets = false;
            if let Ok(res) = self.search_filtered(&prefix_q, 20, 0, &harvest_filter) {
                let mut counts: HashMap<String, usize> = HashMap::new();
                for hit in &res.hits {
                    let fname = Path::new(&hit.path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("");
                    for text in [fname, hit.snippet.as_str()] {
                        for w in text.split(|c: char| !c.is_ascii_alphanumeric()) {
                            let wl = w.to_ascii_lowercase();
                            if wl.len() >= 3 && wl != low && damerau_levenshtein_le1(&low, &wl) {
                                *counts.entry(wl).or_insert(0) += 1;
                            }
                        }
                    }
                    // Also check generated pinyin tokens of filenames (handles `gonwen` -> `gongwen`)
                    for py in crate::tokenizer::filename_fts_tokens(fname).split_whitespace() {
                        if py.len() >= 4
                            && py.is_ascii()
                            && py != low
                            && damerau_levenshtein_le1(&low, py)
                        {
                            *counts.entry(py.to_string()).or_insert(0) += 1;
                        }
                    }
                }
                if let Some((best, _)) = counts.into_iter().max_by_key(|(_, c)| *c) {
                    return Some(best);
                }
            }
            return None;
        }

        if all_cjk && (3..=6).contains(&chars.len()) {
            let n = chars.len();
            let mut anchors: Vec<String> = Vec::new();
            anchors.push(chars[0..2].iter().collect());
            anchors.push(chars[n - 2..n].iter().collect());
            anchors.dedup();

            let mut harvest_filter = probe_filter.clone();
            harvest_filter.skip_heavy_snippets = false;
            let mut counts: HashMap<String, usize> = HashMap::new();
            for anchor in anchors {
                if let Ok(res) = self.search_filtered(&anchor, 15, 0, &harvest_filter) {
                    for hit in &res.hits {
                        let fname = Path::new(&hit.path)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("");
                        for text in [fname, hit.snippet.as_str()] {
                            let tchars: Vec<char> = text.chars().collect();
                            if tchars.len() < n {
                                continue;
                            }
                            for win in tchars.windows(n) {
                                if win.iter().all(|&c| {
                                    let cp = c as u32;
                                    (0x4E00..=0x9FFF).contains(&cp)
                                }) {
                                    let diff = win
                                        .iter()
                                        .zip(chars.iter())
                                        .filter(|(a, b)| a != b)
                                        .count();
                                    if diff == 1 {
                                        let cand: String = win.iter().collect();
                                        *counts.entry(cand).or_insert(0) += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some((best, _)) = counts.into_iter().max_by_key(|(_, c)| *c) {
                return Some(best);
            }
        }

        None
    }

    fn search_regex_filtered(
        &self,
        pattern: &str,
        residual_query: &str,
        limit: usize,
        offset: usize,
        filter: &SearchFilter,
    ) -> Result<SearchResult, SearchError> {
        let re = RegexBuilder::new(pattern)
            .case_insensitive(true)
            .size_limit(4 * 1024 * 1024)
            .build()
            .map_err(|err| {
                SearchError::BadQuery(QueryError::new(format!("invalid regex: {err}"), 1))
            })?;

        let eff_limit = limit.clamp(1, 200);
        let mut clauses: Vec<String> = vec!["1 = 1".to_string()];
        let mut params_vec: Vec<rusqlite::types::Value> = Vec::new();

        let has_residual = !residual_query.trim().is_empty();
        if has_residual {
            let compiled = compile_query(residual_query).map_err(SearchError::BadQuery)?;
            if let Some(ref pos) = compiled.positive {
                let expr = if filter.name_only {
                    format!("name_tokens : ({pos})")
                } else {
                    format!("({pos})")
                };
                clauses.push("docs MATCH ?".to_string());
                params_vec.push(rusqlite::types::Value::Text(expr));
            }
        }

        if let Some(ref grp) = filter.ext_group {
            match grp.as_str() {
                "docs" => clauses.push("f.ext_group IN ('office', 'pdf')".to_string()),
                "text" | "office" | "pdf" | "archive" | "image" => {
                    clauses.push("f.ext_group = ?".to_string());
                    params_vec.push(rusqlite::types::Value::Text(grp.clone()));
                }
                _ => {}
            }
        }

        let mut all_exts: Vec<String> = Vec::new();
        if let Some(ext) = filter
            .ext
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let low = ext.to_ascii_lowercase();
            all_exts.push(if low.starts_with('.') {
                low
            } else {
                format!(".{low}")
            });
        }
        for ext in &filter.exts {
            let low = ext.trim().to_ascii_lowercase();
            if !low.is_empty() {
                let d = if low.starts_with('.') {
                    low
                } else {
                    format!(".{low}")
                };
                if !all_exts.contains(&d) {
                    all_exts.push(d);
                }
            }
        }
        if !all_exts.is_empty() {
            let parts: Vec<&str> = all_exts.iter().map(|_| "LOWER(f.path) LIKE ?").collect();
            clauses.push(format!("({})", parts.join(" OR ")));
            for ext in &all_exts {
                params_vec.push(rusqlite::types::Value::Text(format!("%{ext}")));
            }
        }
        if let Some(ref sub) = filter.path_contains {
            let t = sub.trim().to_lowercase();
            if !t.is_empty() {
                clauses.push("INSTR(LOWER(f.path), ?) > 0".to_string());
                params_vec.push(rusqlite::types::Value::Text(t));
            }
        }
        if let Some(min_mt) = filter.min_mtime {
            clauses.push("f.mtime >= ?".to_string());
            params_vec.push(rusqlite::types::Value::Real(min_mt));
        }
        if let Some(max_mt) = filter.max_mtime {
            clauses.push("f.mtime <= ?".to_string());
            params_vec.push(rusqlite::types::Value::Real(max_mt));
        }
        if let Some(min_sz) = filter.min_size {
            clauses.push("f.size >= ?".to_string());
            params_vec.push(rusqlite::types::Value::Integer(min_sz as i64));
        }
        if let Some(max_sz) = filter.max_size {
            clauses.push("f.size <= ?".to_string());
            params_vec.push(rusqlite::types::Value::Integer(max_sz as i64));
        }

        let from_sql = if has_residual {
            "FROM docs JOIN files f ON f.id = docs.rowid"
        } else {
            "FROM files f JOIN docs_docsize ds ON ds.id = f.id"
        };
        let where_sql = clauses.join(" AND ");
        let cand_sql = format!(
            "SELECT f.id, f.path, f.size, f.mtime, f.status {from_sql} WHERE {where_sql} ORDER BY f.mtime DESC LIMIT 5000"
        );

        let mut stmt = self.conn.prepare(&cand_sql).map_err(|err| {
            SearchError::Storage(AppError::with_source(
                ErrorKind::Internal,
                "prepare regex candidates",
                err,
            ))
        })?;
        let rows = stmt
            .query_map(params_from_iter(params_vec.iter()), |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?.max(0) as u64,
                    row.get::<_, f64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .map_err(|err| {
                SearchError::Storage(AppError::with_source(
                    ErrorKind::Internal,
                    "query regex candidates",
                    err,
                ))
            })?;

        let mut matched = Vec::new();
        for r in rows.flatten() {
            let (id, path, size, mtime, status) = r;
            let fname = Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&path);
            let name_hit = re.is_match(fname);
            if filter.name_only
                || status != STATUS_OK
                || crate::scanner::is_cloud_placeholder_path(Path::new(&path))
            {
                if name_hit {
                    matched.push(SearchHit {
                        id,
                        path: path.clone(),
                        size,
                        mtime,
                        score: -1.0,
                        snippet: if filter.name_only {
                            fname.to_string()
                        } else if crate::scanner::is_cloud_placeholder_path(Path::new(&path)) {
                            format!("[云端按需文件·仅文件名] {fname}")
                        } else {
                            format!("[文件名匹配] {fname}")
                        },
                        width: None,
                        height: None,
                        taken_at: None,
                    });
                }
                continue;
            }

            let body = self
                .read_file_text_by_path(&path, SNIPPET_READ_LIMIT)
                .unwrap_or_default();
            if let Some(snippet) = highlight_regex_span(&body, &re, DEFAULT_SNIPPET_WINDOW) {
                let media = self.get_media_meta(id).ok().flatten();
                matched.push(SearchHit {
                    id,
                    path,
                    size,
                    mtime,
                    score: if name_hit { -2.0 } else { -1.0 },
                    snippet,
                    width: media.as_ref().map(|m| m.width),
                    height: media.as_ref().map(|m| m.height),
                    taken_at: media.and_then(|m| m.taken_at),
                });
            } else if name_hit {
                let media = self.get_media_meta(id).ok().flatten();
                matched.push(SearchHit {
                    id,
                    path: path.clone(),
                    size,
                    mtime,
                    score: -1.5,
                    snippet: format!("[文件名匹配] {fname}"),
                    width: media.as_ref().map(|m| m.width),
                    height: media.as_ref().map(|m| m.height),
                    taken_at: media.and_then(|m| m.taken_at),
                });
            }
        }

        match filter.sort_by {
            SortOrder::Relevance => matched.sort_by(|a, b| {
                a.score
                    .partial_cmp(&b.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        b.mtime
                            .partial_cmp(&a.mtime)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            }),
            SortOrder::MtimeDesc => matched.sort_by(|a, b| {
                b.mtime
                    .partial_cmp(&a.mtime)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            SortOrder::SizeDesc => matched.sort_by_key(|a| std::cmp::Reverse(a.size)),
            SortOrder::NameAsc => matched.sort_by(|a, b| a.path.cmp(&b.path)),
        }

        let total = matched.len();
        let page: Vec<SearchHit> = matched.into_iter().skip(offset).take(eff_limit).collect();
        Ok(SearchResult {
            total,
            limit: eff_limit,
            offset,
            hits: page,
        })
    }

    /// Reads a string setting from the `settings` table.
    pub fn get_setting(&self, key: &str) -> Result<Option<String>, AppError> {
        self.conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "read setting", err))
    }

    /// Saves a reusable search view/bookmark and returns its row ID.
    #[allow(clippy::too_many_arguments)]
    pub fn save_view(
        &self,
        name: &str,
        query: &str,
        ext_group: &str,
        ext: &str,
        sort_by: &str,
        name_only: bool,
        regex_mode: bool,
    ) -> Result<i64, AppError> {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        self.conn
            .execute(
                "INSERT INTO saved_views(name, query, ext_group, ext, sort_by, name_only, regex_mode, created_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    name.trim(),
                    query.trim(),
                    ext_group.trim(),
                    ext.trim(),
                    sort_by.trim(),
                    i64::from(name_only),
                    i64::from(regex_mode),
                    now_unix
                ],
            )
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "insert saved_view", err))?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Lists all saved search views ordered newest first.
    pub fn list_saved_views(&self) -> Result<Vec<SavedView>, AppError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, name, query, ext_group, ext, sort_by, name_only, regex_mode \
                 FROM saved_views ORDER BY id DESC",
            )
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "list saved_views", err))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(SavedView {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    query: row.get(2)?,
                    ext_group: row.get(3)?,
                    ext: row.get(4)?,
                    sort_by: row.get(5)?,
                    name_only: row.get::<_, i64>(6)? != 0,
                    regex_mode: row.get::<_, i64>(7)? != 0,
                })
            })
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "map saved_views", err))?;
        let mut out = Vec::new();
        for r in rows.flatten() {
            out.push(r);
        }
        Ok(out)
    }

    /// Deletes a saved search view by ID.
    pub fn delete_saved_view(&self, id: i64) -> Result<(), AppError> {
        self.conn
            .execute("DELETE FROM saved_views WHERE id = ?1", [id])
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "delete saved_view", err))?;
        Ok(())
    }

    /// Lists indexed files ordered monotonically by `(CAST(ROUND(mtime * 1000.0) AS INTEGER), id)`
    /// strictly after `(since_mtime_ms, since_id)` for resumable MCP/Agent change subscriptions.
    #[allow(clippy::type_complexity)]
    pub fn list_files_changed_since(
        &self,
        since_mtime_ms: i64,
        since_id: i64,
        limit: usize,
        ext: Option<&str>,
        path_contains: Option<&str>,
    ) -> Result<Vec<(i64, String, f64, u64, i64)>, AppError> {
        let mut clauses: Vec<String> = vec![
            "(CAST(ROUND(mtime * 1000.0) AS INTEGER) > ? OR (CAST(ROUND(mtime * 1000.0) AS INTEGER) = ? AND id > ?))".to_string(),
        ];
        let mut params_vec: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Integer(since_mtime_ms),
            rusqlite::types::Value::Integer(since_mtime_ms),
            rusqlite::types::Value::Integer(since_id),
        ];
        if let Some(e) = ext.map(str::trim).filter(|s| !s.is_empty()) {
            let dot_ext = if e.starts_with('.') {
                e.to_ascii_lowercase()
            } else {
                format!(".{}", e.to_ascii_lowercase())
            };
            clauses.push("LOWER(path) LIKE ?".to_string());
            params_vec.push(rusqlite::types::Value::Text(format!("%{dot_ext}")));
        }
        if let Some(sub) = path_contains.map(str::trim).filter(|s| !s.is_empty()) {
            clauses.push("INSTR(LOWER(path), ?) > 0".to_string());
            params_vec.push(rusqlite::types::Value::Text(sub.to_ascii_lowercase()));
        }
        params_vec.push(rusqlite::types::Value::Integer(limit.clamp(1, 501) as i64));

        let sql = format!(
            "SELECT id, path, mtime, size, status FROM files \
             WHERE {} \
             ORDER BY CAST(ROUND(mtime * 1000.0) AS INTEGER) ASC, id ASC \
             LIMIT ?",
            clauses.join(" AND ")
        );
        let mut stmt = self.conn.prepare(&sql).map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "prepare list_files_changed_since", err)
        })?;
        let rows = stmt
            .query_map(params_from_iter(params_vec.iter()), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, f64>(2)?,
                    r.get::<_, i64>(3)?.max(0) as u64,
                    r.get::<_, i64>(4)?,
                ))
            })
            .map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "query list_files_changed_since", err)
            })?;
        let mut out = Vec::new();
        for r in rows.flatten() {
            out.push(r);
        }
        Ok(out)
    }

    /// Lists skipped (`status = 1`) and failed (`status = 2`) files with diagnostic reasons.
    pub fn list_issue_files(&self, limit: usize) -> Result<Vec<IssueFileInfo>, AppError> {
        self.list_issue_files_filtered(limit, None)
    }

    /// Lists skipped (`status = 1`) and failed (`status = 2`) files, optionally filtered by `error_kind`.
    pub fn list_issue_files_filtered(
        &self,
        limit: usize,
        error_kind: Option<&str>,
    ) -> Result<Vec<IssueFileInfo>, AppError> {
        let eff_limit = limit.clamp(1, 500) as i64;
        let kind_filter = error_kind.map(str::trim).filter(|s| !s.is_empty());
        let mut out = Vec::new();
        if let Some(kind) = kind_filter {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT path, status, COALESCE(error_kind, ''), COALESCE(error_msg, '') \
                     FROM files WHERE status IN (1, 2) AND LOWER(COALESCE(error_kind, '')) = LOWER(?1) \
                     ORDER BY status DESC, indexed_at DESC LIMIT ?2",
                )
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "list filtered issue files", err)
                })?;
            let rows = stmt
                .query_map(params![kind, eff_limit], |row| {
                    Ok(IssueFileInfo {
                        path: row.get(0)?,
                        status: row.get(1)?,
                        error_kind: row.get(2)?,
                        error_msg: row.get(3)?,
                    })
                })
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "map filtered issue files", err)
                })?;
            for r in rows.flatten() {
                out.push(r);
            }
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT path, status, COALESCE(error_kind, ''), COALESCE(error_msg, '') \
                     FROM files WHERE status IN (1, 2) ORDER BY status DESC, indexed_at DESC LIMIT ?1",
                )
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "list issue files", err)
                })?;
            let rows = stmt
                .query_map([eff_limit], |row| {
                    Ok(IssueFileInfo {
                        path: row.get(0)?,
                        status: row.get(1)?,
                        error_kind: row.get(2)?,
                        error_msg: row.get(3)?,
                    })
                })
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "map issue files", err)
                })?;
            for r in rows.flatten() {
                out.push(r);
            }
        }
        Ok(out)
    }

    /// Lists recently modified indexed files for recent-work timelines and MCP clients.
    pub fn recent_files(
        &self,
        limit: usize,
        ext: Option<&str>,
    ) -> Result<Vec<RecentFileInfo>, AppError> {
        let eff_limit = limit.clamp(1, 200) as i64;
        let norm_ext = ext.map(str::trim).filter(|s| !s.is_empty()).map(|s| {
            let low = s.to_ascii_lowercase();
            if low.starts_with('.') {
                low
            } else {
                format!(".{low}")
            }
        });

        let mut out = Vec::new();
        if let Some(ref ext_str) = norm_ext {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, path, size, mtime, ext_group FROM files \
                     WHERE status = 0 AND LOWER(path) LIKE ?1 ORDER BY mtime DESC LIMIT ?2",
                )
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "prepare recent files", err)
                })?;
            let rows = stmt
                .query_map(params![format!("%{ext_str}"), eff_limit], |row| {
                    Ok(RecentFileInfo {
                        id: row.get(0)?,
                        path: row.get(1)?,
                        size: row.get::<_, i64>(2)?.max(0) as u64,
                        mtime: row.get(3)?,
                        ext_group: row.get(4)?,
                    })
                })
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "query recent files", err)
                })?;
            for r in rows.flatten() {
                out.push(r);
            }
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, path, size, mtime, ext_group FROM files \
                     WHERE status = 0 ORDER BY mtime DESC LIMIT ?1",
                )
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "prepare recent files", err)
                })?;
            let rows = stmt
                .query_map([eff_limit], |row| {
                    Ok(RecentFileInfo {
                        id: row.get(0)?,
                        path: row.get(1)?,
                        size: row.get::<_, i64>(2)?.max(0) as u64,
                        mtime: row.get(3)?,
                        ext_group: row.get(4)?,
                    })
                })
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "query recent files", err)
                })?;
            for r in rows.flatten() {
                out.push(r);
            }
        }
        Ok(out)
    }

    /// Reads extracted plain text for `path_str` on demand (supporting text, Office, PDF, archives, and images).
    pub fn read_file_text_by_path(
        &self,
        path_str: &str,
        max_bytes: usize,
    ) -> Result<String, AppError> {
        if let Some((archive_path, inner_name)) = path_str.split_once("!/") {
            if let Some(reason) = crate::secrets::sensitive_path_reason(Path::new(archive_path))
                .or_else(|| crate::secrets::sensitive_path_reason(Path::new(inner_name)))
            {
                return Err(AppError::new(
                    ErrorKind::Io,
                    format!("blocked by Secret Firewall ({reason})"),
                ));
            }
            if crate::subproc::sanitize_archive_entry_path(inner_name).is_none() {
                return Err(AppError::new(
                    ErrorKind::Io,
                    "blocked unsafe archive member path",
                ));
            }
        } else if let Some(reason) = crate::secrets::sensitive_path_reason(Path::new(path_str)) {
            return Err(AppError::new(
                ErrorKind::Io,
                format!("blocked by Secret Firewall ({reason})"),
            ));
        }
        if crate::scanner::is_cloud_placeholder_path(Path::new(path_str)) {
            return Err(AppError::new(
                ErrorKind::Unsupported,
                format!(
                    "{} cloud-only placeholder protected from automatic download",
                    crate::scanner::CLOUD_PLACEHOLDER_ERR_PREFIX
                ),
            ));
        }
        if let Some((archive_path, inner_name)) = path_str.split_once("!/") {
            if let Some(exe) = self.worker_exe.as_deref() {
                if let Ok(resp) = run_subprocess_extract(
                    exe,
                    Path::new(archive_path),
                    max_bytes,
                    self.subproc_timeout,
                ) {
                    if let Some(found) = resp
                        .meta
                        .entries
                        .into_iter()
                        .find(|e| e.virtual_path.ends_with(&format!("!/{inner_name}")))
                    {
                        let (clean, _) = crate::secrets::redact_secrets(&found.text);
                        return Ok(clean);
                    }
                }
            }
            return Ok(String::new());
        }

        let p = Path::new(path_str);
        let raw = match route_extractor(p) {
            Some(ExtractorKind::Text) => extract_text_file(p, max_bytes)?.text,
            Some(ExtractorKind::Office | ExtractorKind::Pdf | ExtractorKind::Image) => {
                if let Some(exe) = self.worker_exe.as_deref() {
                    let resp = run_subprocess_extract(exe, p, max_bytes, self.subproc_timeout)?;
                    if resp.ok {
                        resp.text
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                }
            }
            _ => String::new(),
        };
        let (clean, _) = crate::secrets::redact_secrets(&raw);
        Ok(clean)
    }

    /// Reads stored image dimensions and EXIF metadata for `file_id` if present.
    pub fn get_media_meta(&self, file_id: i64) -> Result<Option<ImageMetadata>, AppError> {
        self.conn
            .query_row(
                "SELECT width, height, taken_at, camera FROM media_meta WHERE file_id = ?1",
                [file_id],
                |row| {
                    Ok(ImageMetadata {
                        width: row.get::<_, i64>(0)?.max(0) as u32,
                        height: row.get::<_, i64>(1)?.max(0) as u32,
                        taken_at: row.get(2)?,
                        camera: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "query media_meta", err))
    }

    /// Lists all tracked files along with their status and optional error kind.
    pub fn list_tracked_details(&self) -> Result<Vec<(String, i64, Option<String>)>, AppError> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, status, error_kind FROM files")
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "list file details", err))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "map file details", err))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "read file detail row", err)
            })?);
        }
        Ok(out)
    }

    /// Reads an on-demand preview slice of a tracked file by ID for `/api/file?id=`.
    pub fn read_file_preview(
        &self,
        id: i64,
        max_bytes: usize,
    ) -> Result<Option<(String, String)>, AppError> {
        let path: Option<String> = self
            .conn
            .query_row("SELECT path FROM files WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "lookup file by id", err))?;

        let Some(path_str) = path else {
            return Ok(None);
        };

        if let Some((archive_path, inner_name)) = path_str.split_once("!/") {
            if let Some(reason) = crate::secrets::sensitive_path_reason(Path::new(archive_path))
                .or_else(|| crate::secrets::sensitive_path_reason(Path::new(inner_name)))
            {
                return Err(AppError::new(
                    ErrorKind::Io,
                    format!("blocked by Secret Firewall ({reason})"),
                ));
            }
            if crate::subproc::sanitize_archive_entry_path(inner_name).is_none() {
                return Err(AppError::new(
                    ErrorKind::Io,
                    "blocked unsafe archive member path",
                ));
            }
        } else if let Some(reason) = crate::secrets::sensitive_path_reason(Path::new(&path_str)) {
            return Err(AppError::new(
                ErrorKind::Io,
                format!("blocked by Secret Firewall ({reason})"),
            ));
        }
        if crate::scanner::is_cloud_placeholder_path(Path::new(&path_str)) {
            return Err(AppError::new(
                ErrorKind::Unsupported,
                format!(
                    "{} cloud-only placeholder protected from automatic download",
                    crate::scanner::CLOUD_PLACEHOLDER_ERR_PREFIX
                ),
            ));
        }

        if let Some((archive_path, inner_name)) = path_str.split_once("!/") {
            if let Some(exe) = self.worker_exe.as_deref() {
                if let Ok(resp) = run_subprocess_extract(
                    exe,
                    Path::new(archive_path),
                    max_bytes,
                    self.subproc_timeout,
                ) {
                    if let Some(found) = resp
                        .meta
                        .entries
                        .into_iter()
                        .find(|e| e.virtual_path.ends_with(&format!("!/{inner_name}")))
                    {
                        let (clean, _) = crate::secrets::redact_secrets(&found.text);
                        return Ok(Some((path_str, clean)));
                    }
                }
            }
            return Ok(Some((path_str, String::new())));
        }

        let p = Path::new(&path_str);
        match route_extractor(p) {
            Some(ExtractorKind::Text) => {
                let extracted = extract_text_file(p, max_bytes)?;
                let (clean, _) = crate::secrets::redact_secrets(&extracted.text);
                Ok(Some((path_str, clean)))
            }
            Some(ExtractorKind::Office | ExtractorKind::Pdf | ExtractorKind::Image) => {
                if let Some(exe) = self.worker_exe.as_deref() {
                    let resp = run_subprocess_extract(exe, p, max_bytes, self.subproc_timeout)?;
                    if resp.ok {
                        let (clean, _) = crate::secrets::redact_secrets(&resp.text);
                        return Ok(Some((path_str, clean)));
                    }
                }
                Ok(Some((path_str, String::new())))
            }
            _ => Ok(Some((path_str, String::new()))),
        }
    }

    /// Returns the path or label (`":memory:"`) of this SQLite database.
    pub fn db_path_str(&self) -> &str {
        &self.db_label
    }

    /// Returns `(index_updated_at_unix_secs, stale_seconds)` in O(1) via `meta.last_scan_at`,
    /// falling back to `MAX(files.indexed_at)` for databases indexed by older versions.
    pub fn index_freshness(&self) -> (Option<i64>, Option<u64>) {
        let meta_ts: Option<i64> = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'last_scan_at'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|&v| v > 0);

        let max_indexed_ts: Option<i64> = if meta_ts.is_some() {
            meta_ts
        } else {
            self.conn
                .query_row(
                    "SELECT MAX(indexed_at) FROM files WHERE indexed_at > 0",
                    [],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .ok()
                .flatten()
                .filter(|&v| v > 0)
        };

        let Some(updated_at) = max_indexed_ts else {
            return (None, None);
        };
        let now_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(updated_at);
        let stale = now_ts.saturating_sub(updated_at).max(0) as u64;
        (Some(updated_at), Some(stale))
    }

    /// Looks up stored `fast_hash` values for the given file IDs (only non-null hashes returned).
    pub fn fast_hashes_for_ids(&self, ids: &[i64]) -> HashMap<i64, String> {
        let mut out = HashMap::new();
        if ids.is_empty() {
            return out;
        }
        let Ok(mut stmt) = self
            .conn
            .prepare("SELECT fast_hash FROM files WHERE id = ?1")
        else {
            return out;
        };
        for &id in ids {
            if let Ok(Some(h)) = stmt
                .query_row([id], |row| row.get::<_, Option<String>>(0))
                .optional()
                .map(|o| o.flatten())
            {
                if !h.is_empty() {
                    out.insert(id, h);
                }
            }
        }
        out
    }

    /// Lists `(size, Vec<(file_id, path, mtime)>)` buckets of indexed non-archive files sharing
    /// identical byte sizes (`>= min_size_bytes`), ordered by highest potential reclaimable space.
    #[allow(clippy::type_complexity)]
    pub fn list_same_size_file_buckets(
        &self,
        min_size_bytes: u64,
        max_buckets: usize,
    ) -> Result<Vec<(u64, Vec<(i64, String, f64)>)>, AppError> {
        let mut size_stmt = self
            .conn
            .prepare(
                "SELECT size FROM files \
                 WHERE status IN (0, 1) AND size >= ?1 AND INSTR(path, '!/') = 0 \
                 GROUP BY size HAVING COUNT(*) >= 2 \
                 ORDER BY size * (COUNT(*) - 1) DESC LIMIT ?2",
            )
            .map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "prepare duplicate size buckets", err)
            })?;
        let sizes: Vec<i64> = size_stmt
            .query_map(
                params![min_size_bytes as i64, max_buckets.clamp(1, 2000) as i64],
                |r| r.get(0),
            )
            .map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "query duplicate size buckets", err)
            })?
            .flatten()
            .collect();

        let mut member_stmt = self
            .conn
            .prepare(
                "SELECT id, path, mtime FROM files \
                 WHERE status IN (0, 1) AND size = ?1 AND INSTR(path, '!/') = 0 \
                 LIMIT 200",
            )
            .map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "prepare duplicate bucket members", err)
            })?;
        let mut out = Vec::with_capacity(sizes.len());
        for sz in sizes {
            let rows: Vec<(i64, String, f64)> = member_stmt
                .query_map([sz], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|err| {
                    AppError::with_source(
                        ErrorKind::Internal,
                        "query duplicate bucket members",
                        err,
                    )
                })?
                .flatten()
                .collect();
            if rows.len() >= 2 {
                out.push((sz.max(0) as u64, rows));
            }
        }
        Ok(out)
    }

    /// Removes indexed records (`files`, `docs`, `media_meta`, `doc_vectors`) for files that were
    /// moved to the Recycle Bin or deleted externally.
    pub fn remove_indexed_paths(&mut self, paths: &[PathBuf]) -> Result<usize, AppError> {
        if paths.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction().map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "begin remove_indexed_paths tx", err)
        })?;
        let mut removed = 0usize;
        for p in paths {
            let p_str = p.to_string_lossy();
            let id_opt: Option<i64> = tx
                .query_row(
                    "SELECT id FROM files WHERE path = ?1",
                    [p_str.as_ref()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "lookup file id to remove", err)
                })?;
            if let Some(id) = id_opt {
                let _ = tx.execute("DELETE FROM docs WHERE rowid = ?1", [id]);
                let _ = tx.execute("DELETE FROM media_meta WHERE file_id = ?1", [id]);
                let _ = tx.execute("DELETE FROM doc_vectors WHERE file_id = ?1", [id]);
                let _ = tx.execute("DELETE FROM files WHERE id = ?1", [id]);
                removed += 1;
            }
        }
        tx.commit().map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "commit remove_indexed_paths tx", err)
        })?;
        Ok(removed)
    }

    /// Hydrates a single context snippet on demand and truncates it cleanly to `max_chars`.
    pub fn snippet_for_path(
        &self,
        path: &Path,
        highlight_terms: &[String],
        max_chars: usize,
    ) -> String {
        let raw = read_snippet_on_demand(
            path,
            highlight_terms,
            self.worker_exe.as_deref(),
            self.subproc_timeout,
        );
        truncate_chars_clean(&raw, max_chars)
    }

    /// Returns aggregate database counts, roots, and metadata.
    pub fn status(&self) -> Result<IndexStatus, AppError> {
        let roots = self
            .roots()?
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();

        let (files, indexed, skipped, cloud_placeholders, errors) = self
            .conn
            .query_row(
                "SELECT COUNT(*), \
                 COALESCE(SUM(CASE WHEN status = 0 THEN 1 ELSE 0 END), 0), \
                 COALESCE(SUM(CASE WHEN status = 1 THEN 1 ELSE 0 END), 0), \
                 COALESCE(SUM(CASE WHEN status = 1 AND (error_msg LIKE 'cloud_placeholder%' OR error_msg LIKE 'cloud placeholder%') THEN 1 ELSE 0 END), 0), \
                 COALESCE(SUM(CASE WHEN status = 2 THEN 1 ELSE 0 END), 0) \
                 FROM files",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?.max(0) as usize,
                        row.get::<_, i64>(1)?.max(0) as usize,
                        row.get::<_, i64>(2)?.max(0) as usize,
                        row.get::<_, i64>(3)?.max(0) as usize,
                        row.get::<_, i64>(4)?.max(0) as usize,
                    ))
                },
            )
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "query file counts", err))?;

        let docs: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM docs_docsize", [], |row| {
                Ok(row.get::<_, i64>(0)?.max(0) as usize)
            })
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "query docs count", err))?;

        let tokenizer_version: String = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'tokenizer_version'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "read meta", err))?
            .unwrap_or_else(|| TOKENIZER_VERSION.to_string());

        let (index_updated_at, stale_seconds) = self.index_freshness();

        let mut error_breakdown = BTreeMap::new();
        let mut skipped_breakdown = BTreeMap::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT status, COALESCE(NULLIF(error_kind, ''), 'unknown'), COUNT(*) \
                     FROM files WHERE status IN (1, 2) \
                     GROUP BY status, COALESCE(NULLIF(error_kind, ''), 'unknown')",
                )
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "query issue breakdown", err)
                })?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?.max(0) as usize,
                    ))
                })
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "map issue breakdown", err)
                })?;
            for r in rows.flatten() {
                if r.0 == STATUS_ERROR {
                    error_breakdown.insert(r.1, r.2);
                } else if r.0 == STATUS_SKIPPED {
                    skipped_breakdown.insert(r.1, r.2);
                }
            }
        }

        Ok(IndexStatus {
            db: self.db_label.clone(),
            roots,
            files,
            indexed,
            skipped,
            cloud_placeholders,
            errors,
            error_breakdown,
            skipped_breakdown,
            docs,
            tokenizer_version,
            on_battery: query_power_state().on_battery,
            semantic_configured: self.semantic_config().is_some(),
            index_updated_at,
            stale_seconds,
        })
    }

    /// Lists all tracked file paths with their status code (useful for consistency verification).
    pub fn list_tracked_files(&self) -> Result<Vec<(String, i64)>, AppError> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, status FROM files")
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "list files", err))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "map files", err))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(
                r.map_err(|err| AppError::with_source(ErrorKind::Internal, "read file row", err))?,
            );
        }
        Ok(out)
    }

    fn load_existing_files(&self) -> Result<HashMap<String, ExistingMeta>, AppError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, path, size, mtime, inode, fast_hash, status, error_kind FROM files",
            )
            .map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "load existing files", err)
            })?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    ExistingMeta {
                        id: row.get(0)?,
                        size: row.get(2)?,
                        mtime: row.get(3)?,
                        inode: row.get(4)?,
                        fast_hash: row.get(5)?,
                        status: row.get(6)?,
                        error_kind: row.get(7)?,
                    },
                ))
            })
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "map existing files", err))?;

        let mut map = HashMap::new();
        for r in rows {
            let (path, meta) = r.map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "read existing file row", err)
            })?;
            map.insert(path, meta);
        }
        Ok(map)
    }

    fn commit_prepared_batch(
        &mut self,
        batch: &[PreparedDoc],
        stats: &mut ScanStats,
    ) -> Result<(), AppError> {
        if batch.is_empty() {
            return Ok(());
        }

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let tx = self.conn.transaction().map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "begin index transaction", err)
        })?;

        {
            let mut stmt_insert_file = tx
                .prepare_cached(
                    "INSERT INTO files(path, size, mtime, inode, ext_group, fast_hash, status, error_kind, error_msg, indexed_at) \
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
                     ON CONFLICT(path) DO UPDATE SET \
                       size = excluded.size, mtime = excluded.mtime, inode = excluded.inode, \
                       ext_group = excluded.ext_group, fast_hash = excluded.fast_hash, \
                       status = excluded.status, error_kind = excluded.error_kind, \
                       error_msg = excluded.error_msg, indexed_at = excluded.indexed_at \
                     RETURNING id",
                )
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "prepare insert file", err)
                })?;
            let mut stmt_update_file = tx
                .prepare_cached(
                    "UPDATE files SET size = ?1, mtime = ?2, inode = ?3, ext_group = ?4, \
                     fast_hash = ?5, status = ?6, error_kind = ?7, error_msg = ?8, indexed_at = ?9 \
                     WHERE id = ?10",
                )
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "prepare update file", err)
                })?;
            let mut stmt_delete_doc = tx
                .prepare_cached("DELETE FROM docs WHERE rowid = ?1")
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "prepare delete doc", err)
                })?;
            let mut stmt_insert_doc = tx
                .prepare_cached(
                    "INSERT INTO docs(rowid, path, name_tokens, tokens) VALUES(?1, ?2, ?3, ?4)",
                )
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "prepare insert doc", err)
                })?;
            let mut stmt_upsert_media = tx
                .prepare_cached(
                    "INSERT INTO media_meta(file_id, width, height, taken_at, camera) \
                     VALUES(?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT(file_id) DO UPDATE SET width=excluded.width, height=excluded.height, \
                     taken_at=excluded.taken_at, camera=excluded.camera",
                )
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "prepare upsert media_meta", err)
                })?;

            for item in batch {
                let (status, error_kind, error_msg, tokens_opt, archive_entries, image_meta) =
                    match &item.outcome {
                        DocOutcome::Indexed {
                            tokens,
                            archive_entries,
                            image_meta,
                        } => (
                            STATUS_OK,
                            None,
                            None,
                            Some(tokens.as_str()),
                            archive_entries.as_slice(),
                            image_meta.as_ref(),
                        ),
                        DocOutcome::Skipped {
                            error_kind,
                            error_msg,
                            image_meta,
                        } => (
                            STATUS_SKIPPED,
                            Some(*error_kind),
                            Some(error_msg.as_str()),
                            None,
                            &[][..],
                            image_meta.as_ref(),
                        ),
                        DocOutcome::Failed {
                            error_kind,
                            error_msg,
                            image_meta,
                        } => (
                            STATUS_ERROR,
                            Some(*error_kind),
                            Some(error_msg.as_str()),
                            None,
                            &[][..],
                            image_meta.as_ref(),
                        ),
                    };

                let is_archive_file = matches!(
                    route_extractor(Path::new(&item.path_str)),
                    Some(ExtractorKind::Archive)
                );
                if !archive_entries.is_empty() || is_archive_file {
                    let escaped_prefix = format!("{}!/", item.path_str)
                        .replace('\\', "\\\\")
                        .replace('%', "\\%")
                        .replace('_', "\\_");
                    let like_pattern = format!("{escaped_prefix}%");
                    let mut old_ids = Vec::new();
                    {
                        let mut stmt_find = tx
                            .prepare_cached("SELECT id FROM files WHERE path LIKE ?1 ESCAPE '\\'")
                            .map_err(|err| {
                                AppError::with_source(
                                    ErrorKind::Internal,
                                    "prepare find archive entries",
                                    err,
                                )
                            })?;
                        let rows = stmt_find
                            .query_map([&like_pattern], |r| r.get::<_, i64>(0))
                            .map_err(|err| {
                                AppError::with_source(
                                    ErrorKind::Internal,
                                    "query archive entries",
                                    err,
                                )
                            })?;
                        for r in rows.flatten() {
                            old_ids.push(r);
                        }
                    }
                    for old_id in old_ids {
                        let _ = stmt_delete_doc.execute([old_id]);
                        let _ = tx.execute("DELETE FROM files WHERE id = ?1", [old_id]);
                    }
                    for entry in archive_entries {
                        let entry_name_toks = filename_tokens(Path::new(&entry.virtual_path));
                        let (clean_entry, _) = crate::secrets::redact_secrets(&entry.text);
                        let entry_tokens = fts_tokens(&clean_entry);
                        let eid: i64 = stmt_insert_file
                            .query_row(
                                params![
                                    &entry.virtual_path,
                                    entry.text.len() as i64,
                                    item.file.mtime,
                                    item.file.inode as i64,
                                    "archive",
                                    Option::<&str>::None,
                                    STATUS_OK,
                                    Option::<&str>::None,
                                    Option::<&str>::None,
                                    now_unix
                                ],
                                |r| r.get(0),
                            )
                            .map_err(|err| {
                                AppError::with_source(
                                    ErrorKind::Internal,
                                    "insert archive virtual file row",
                                    err,
                                )
                            })?;
                        stmt_delete_doc.execute([eid]).map_err(|err| {
                            AppError::with_source(
                                ErrorKind::Internal,
                                "delete old archive virtual fts doc",
                                err,
                            )
                        })?;
                        stmt_insert_doc
                            .execute(params![
                                eid,
                                &entry.virtual_path,
                                &entry_name_toks,
                                &entry_tokens
                            ])
                            .map_err(|err| {
                                AppError::with_source(
                                    ErrorKind::Internal,
                                    "insert archive virtual fts doc",
                                    err,
                                )
                            })?;
                    }
                }

                let insert_parent_doc = tokens_opt.filter(|_| archive_entries.is_empty());
                let insert_name_fallback = self.index_all_filenames
                    && insert_parent_doc.is_none()
                    && archive_entries.is_empty()
                    && !item.name_tokens.is_empty();

                let fid = match item.existing_id {
                    Some(fid) => {
                        stmt_update_file
                            .execute(params![
                                item.file.size as i64,
                                item.file.mtime,
                                item.file.inode as i64,
                                item.ext_group,
                                item.fast_hash.as_deref(),
                                status,
                                error_kind,
                                error_msg,
                                now_unix,
                                fid
                            ])
                            .map_err(|err| {
                                AppError::with_source(ErrorKind::Internal, "update file row", err)
                            })?;
                        stmt_delete_doc.execute([fid]).map_err(|err| {
                            AppError::with_source(ErrorKind::Internal, "delete old fts doc", err)
                        })?;
                        if let Some(tokens) = insert_parent_doc {
                            stmt_insert_doc
                                .execute(params![fid, &item.path_str, &item.name_tokens, tokens])
                                .map_err(|err| {
                                    AppError::with_source(
                                        ErrorKind::Internal,
                                        "insert updated fts doc",
                                        err,
                                    )
                                })?;
                            stats.updated += 1;
                        } else if !archive_entries.is_empty() {
                            stats.updated += 1;
                        } else {
                            if insert_name_fallback {
                                stmt_insert_doc
                                    .execute(params![fid, &item.path_str, &item.name_tokens, ""])
                                    .map_err(|err| {
                                        AppError::with_source(
                                            ErrorKind::Internal,
                                            "insert updated filename-only fts doc",
                                            err,
                                        )
                                    })?;
                            }
                            if status == STATUS_SKIPPED {
                                stats.skipped += 1;
                            } else {
                                stats.errors += 1;
                            }
                        }
                        fid
                    }
                    None => {
                        let fid: i64 = stmt_insert_file
                            .query_row(
                                params![
                                    &item.path_str,
                                    item.file.size as i64,
                                    item.file.mtime,
                                    item.file.inode as i64,
                                    item.ext_group,
                                    item.fast_hash.as_deref(),
                                    status,
                                    error_kind,
                                    error_msg,
                                    now_unix
                                ],
                                |r| r.get(0),
                            )
                            .map_err(|err| {
                                AppError::with_source(ErrorKind::Internal, "insert file row", err)
                            })?;
                        stmt_delete_doc.execute([fid]).map_err(|err| {
                            AppError::with_source(ErrorKind::Internal, "delete old fts doc", err)
                        })?;
                        if let Some(tokens) = insert_parent_doc {
                            stmt_insert_doc
                                .execute(params![fid, &item.path_str, &item.name_tokens, tokens])
                                .map_err(|err| {
                                    AppError::with_source(
                                        ErrorKind::Internal,
                                        "insert new fts doc",
                                        err,
                                    )
                                })?;
                            stats.indexed += 1;
                        } else if !archive_entries.is_empty() {
                            stats.indexed += 1;
                        } else {
                            if insert_name_fallback {
                                stmt_insert_doc
                                    .execute(params![fid, &item.path_str, &item.name_tokens, ""])
                                    .map_err(|err| {
                                        AppError::with_source(
                                            ErrorKind::Internal,
                                            "insert new filename-only fts doc",
                                            err,
                                        )
                                    })?;
                            }
                            if status == STATUS_SKIPPED {
                                stats.skipped += 1;
                            } else {
                                stats.errors += 1;
                            }
                        }
                        fid
                    }
                };

                if let Some(meta) = image_meta {
                    stmt_upsert_media
                        .execute(params![
                            fid,
                            meta.width as i64,
                            meta.height as i64,
                            meta.taken_at.as_deref(),
                            meta.camera.as_deref()
                        ])
                        .map_err(|err| {
                            AppError::with_source(ErrorKind::Internal, "upsert media_meta", err)
                        })?;
                }
            }
        }

        tx.commit().map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "commit index transaction", err)
        })?;
        Ok(())
    }

    fn delete_file_ids(&mut self, ids: &[i64]) -> Result<usize, AppError> {
        let tx = self.conn.transaction().map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "begin delete transaction", err)
        })?;
        {
            let mut stmt_del_doc = tx
                .prepare_cached("DELETE FROM docs WHERE rowid = ?1")
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "prepare delete doc", err)
                })?;
            let mut stmt_del_media = tx
                .prepare_cached("DELETE FROM media_meta WHERE file_id = ?1")
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "prepare delete media_meta", err)
                })?;
            let mut stmt_del_vec = tx
                .prepare_cached("DELETE FROM doc_vectors WHERE file_id = ?1")
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "prepare delete doc_vectors", err)
                })?;
            let mut stmt_del_file = tx
                .prepare_cached("DELETE FROM files WHERE id = ?1")
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "prepare delete file", err)
                })?;
            for &id in ids {
                stmt_del_doc.execute([id]).map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "delete doc by id", err)
                })?;
                stmt_del_media.execute([id]).map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "delete media_meta by id", err)
                })?;
                stmt_del_vec.execute([id]).map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "delete doc_vectors by id", err)
                })?;
                stmt_del_file.execute([id]).map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "delete file by id", err)
                })?;
            }
        }
        tx.commit().map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "commit delete transaction", err)
        })?;
        Ok(ids.len())
    }

    /// Synchronizes filename-only fallback rows in FTS5 (`docs`) for tracked non-fulltext files.
    pub fn sync_filename_fallback_rows(&mut self) -> Result<usize, AppError> {
        if !self.index_all_filenames {
            let removed = self
                .conn
                .execute(
                    "DELETE FROM docs WHERE rowid IN (SELECT id FROM files WHERE status != 0)",
                    [],
                )
                .map_err(|err| {
                    AppError::with_source(
                        ErrorKind::Internal,
                        "clear filename-only fallback docs",
                        err,
                    )
                })?;
            return Ok(removed);
        }

        let missing: Vec<(i64, String)> = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT f.id, f.path FROM files f \
                     WHERE f.status != 0 AND f.path NOT LIKE '%!/%' \
                     AND NOT EXISTS (SELECT 1 FROM docs_docsize d WHERE d.id = f.id)",
                )
                .map_err(|err| {
                    AppError::with_source(
                        ErrorKind::Internal,
                        "query missing filename fallback rows",
                        err,
                    )
                })?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                .map_err(|err| {
                    AppError::with_source(
                        ErrorKind::Internal,
                        "map missing filename fallback rows",
                        err,
                    )
                })?;
            rows.flatten().collect()
        };

        if missing.is_empty() {
            return Ok(0);
        }

        let tx = self.conn.transaction().map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "begin fallback sync tx", err)
        })?;
        let mut added = 0usize;
        {
            let mut ins = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO docs(rowid, path, name_tokens, tokens) VALUES(?1, ?2, ?3, '')",
                )
                .map_err(|err| {
                    AppError::with_source(ErrorKind::Internal, "prepare fallback insert", err)
                })?;
            for (fid, path) in &missing {
                let nt = filename_tokens(Path::new(path));
                if !nt.is_empty() {
                    ins.execute(params![fid, path, &nt]).map_err(|err| {
                        AppError::with_source(ErrorKind::Internal, "insert fallback doc", err)
                    })?;
                    added += 1;
                }
            }
        }
        tx.commit().map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "commit fallback sync tx", err)
        })?;
        Ok(added)
    }
}

#[derive(Clone)]
struct PrepareOptions {
    max_bytes: usize,
    min_image_bytes: u64,
    fast_hash_enabled: bool,
    enabled_formats: EnabledFormats,
    worker_exe: Option<PathBuf>,
    subproc_timeout: std::time::Duration,
}

fn upgrade_docs_to_contentless(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS docs;
         CREATE VIRTUAL TABLE docs USING fts5(
           path UNINDEXED,
           name_tokens,
           tokens,
           content='',
           contentless_delete=1,
           tokenize='unicode61'
         );
         DELETE FROM files;",
    )
    .map_err(|err| AppError::with_source(ErrorKind::Internal, "upgrade docs to contentless", err))
}

fn migrate_schema_if_needed(conn: &Connection) -> Result<bool, AppError> {
    let mut existing_cols = HashSet::new();
    {
        let mut stmt = conn.prepare("PRAGMA table_info(files)").map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "inspect files table", err)
        })?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|err| AppError::with_source(ErrorKind::Internal, "map table_info", err))?;
        for col in rows.flatten() {
            existing_cols.insert(col);
        }
    }
    if !existing_cols.contains("ext_group") {
        let _ = conn.execute(
            "ALTER TABLE files ADD COLUMN ext_group TEXT NOT NULL DEFAULT ''",
            [],
        );
    }
    if !existing_cols.contains("fast_hash") {
        let _ = conn.execute("ALTER TABLE files ADD COLUMN fast_hash TEXT", []);
    }
    if !existing_cols.contains("error_kind") {
        let _ = conn.execute("ALTER TABLE files ADD COLUMN error_kind TEXT", []);
    }
    if !existing_cols.contains("indexed_at") {
        let _ = conn.execute(
            "ALTER TABLE files ADD COLUMN indexed_at INTEGER NOT NULL DEFAULT 0",
            [],
        );
    }
    let _ = conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_files_ext_group ON files(ext_group)",
        [],
    );

    // Also ensure older `roots` tables have the `enabled` column.
    let mut root_cols = HashSet::new();
    if let Ok(mut stmt) = conn.prepare("PRAGMA table_info(roots)") {
        if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) {
            for col in rows.flatten() {
                root_cols.insert(col);
            }
        }
    }
    if !root_cols.is_empty() && !root_cols.contains("enabled") {
        let _ = conn.execute(
            "ALTER TABLE roots ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1",
            [],
        );
    }

    // Upgrade legacy non-contentless FTS5 `docs` table to true `content='', contentless_delete=1`
    let docs_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'docs'",
            [],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None);
    let mut migrated_fts = false;
    if let Some(ddl) = docs_sql {
        let low = ddl.to_ascii_lowercase();
        if !low.contains("content=''") || !low.contains("contentless_delete") {
            upgrade_docs_to_contentless(conn)?;
            migrated_fts = true;
        }
    }
    Ok(migrated_fts)
}

/// Strips the longest configured root prefix from a lowercase forward-slash normalized path,
/// returning a `/`-prefixed relative subpath so ancestor dirs like `D:\Temp\` or `/tmp/`
/// never mispenalize working directories inside the indexed root.
fn strip_longest_root_prefix<'a>(norm_path: &'a str, norm_roots: &[String]) -> &'a str {
    let mut best_rest: Option<&'a str> = None;
    let mut best_len = 0usize;
    for root in norm_roots {
        if root.len() > best_len && norm_path.starts_with(root.as_str()) {
            let rest = &norm_path[root.len()..];
            if rest.is_empty() || rest.starts_with('/') {
                best_len = root.len();
                best_rest = Some(rest);
            }
        }
    }
    best_rest.unwrap_or(norm_path)
}

/// Computes a gentle score adjustment (negative = boost, positive = demote) for same-topic
/// document version families (`终稿`/`定稿` > `v2` > `v1` > `初稿`) and browser/OS duplicate
/// copy suffixes (`(1)`, `(2)`, `副本`, `- copy`).
fn version_stage_adjustment(fname_stem: &str) -> f64 {
    let trimmed = fname_stem.trim();
    let low = trimmed.to_ascii_lowercase();
    let mut adj = 0.0_f64;

    // Duplicate copy suffix penalty: clean original always beats `(1)` / `副本` even if slightly older.
    let has_paren_copy = trimmed
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once('(').map(|(_, d)| d))
        .or_else(|| {
            trimmed
                .strip_suffix('）')
                .and_then(|s| s.rsplit_once('（').map(|(_, d)| d))
        })
        .is_some_and(|inner| {
            !inner.is_empty() && inner.len() <= 3 && inner.chars().all(|c| c.is_ascii_digit())
        });
    let has_copy_word = low.ends_with(" copy")
        || low.ends_with("-copy")
        || low.ends_with("_copy")
        || low.contains(" - copy")
        || trimmed.contains("副本")
        || trimmed.ends_with("备份");
    if has_paren_copy || has_copy_word {
        adj += 1.8;
    }

    // Version maturity micro-adjustment: final > approved > vN (higher N) > draft.
    if trimmed.contains("终稿")
        || trimmed.contains("最终版")
        || trimmed.contains("最终稿")
        || low.ends_with("_final")
        || low.ends_with("-final")
        || low.ends_with(" final")
    {
        adj -= 1.2;
    } else if trimmed.contains("定稿")
        || trimmed.contains("正式版")
        || trimmed.contains("正式稿")
        || trimmed.contains("发布版")
        || low.ends_with("_approved")
        || low.ends_with("-approved")
    {
        adj -= 1.0;
    } else if trimmed.contains("初稿")
        || trimmed.contains("草稿")
        || low.contains("_draft")
        || low.contains("-draft")
        || low.ends_with(" draft")
        || low.ends_with("_wip")
    {
        adj += 0.8;
    } else if trimmed.contains("讨论稿")
        || trimmed.contains("征求意见稿")
        || trimmed.contains("修改稿")
        || trimmed.contains("送审稿")
    {
        adj += 0.4;
    } else if let Some(ver) = extract_numeric_version(&low) {
        adj -= 0.15 * ver.min(5.0);
    }

    adj
}

fn extract_numeric_version(lower_stem: &str) -> Option<f64> {
    let bytes = lower_stem.as_bytes();
    let mut best: Option<f64> = None;
    for i in 0..bytes.len() {
        if bytes[i] == b'v' {
            let prev_ok = i == 0 || matches!(bytes[i - 1], b'_' | b'-' | b' ' | b'.');
            if !prev_ok || i + 1 >= bytes.len() || !bytes[i + 1].is_ascii_digit() {
                continue;
            }
            let start = i + 1;
            let mut end = start;
            let mut saw_dot = false;
            while end < bytes.len() {
                let b = bytes[end];
                if b.is_ascii_digit() {
                    end += 1;
                } else if b == b'.'
                    && !saw_dot
                    && end + 1 < bytes.len()
                    && bytes[end + 1].is_ascii_digit()
                {
                    saw_dot = true;
                    end += 1;
                } else {
                    break;
                }
            }
            let tail_ok = end == bytes.len() || !bytes[end].is_ascii_alphabetic();
            if tail_ok {
                if let Ok(v) = lower_stem[start..end].parse::<f64>() {
                    if v > 0.0 && v < 100.0 {
                        best = Some(best.map_or(v, |prev| prev.max(v)));
                    }
                }
            }
        }
    }
    best
}

fn normalize_exclusion_value(kind: &str, value: &str) -> Result<String, AppError> {
    let trimmed = value.trim().to_lowercase();
    if trimmed.is_empty() {
        return Err(AppError::new(
            ErrorKind::Parse,
            "exclusion value cannot be empty",
        ));
    }
    match kind {
        "dir" => Ok(trimmed),
        "ext" => {
            if trimmed.starts_with('.') {
                Ok(trimmed)
            } else {
                Ok(format!(".{trimmed}"))
            }
        }
        _ => Err(AppError::new(
            ErrorKind::Parse,
            "exclusion kind must be 'dir' or 'ext'",
        )),
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn filename_tokens(path: &Path) -> String {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    filename_fts_tokens(name)
}

fn ext_group_label(kind: Option<ExtractorKind>) -> &'static str {
    match kind {
        Some(ExtractorKind::Text) => "text",
        Some(ExtractorKind::Office) => "office",
        Some(ExtractorKind::Pdf) => "pdf",
        Some(ExtractorKind::Archive) => "archive",
        Some(ExtractorKind::Image) => "image",
        None => "other",
    }
}

/// Computes a fast 64-bit FNV-1a content fingerprint over the head & tail 64 KiB of a file.
/// For files <= 128 KiB this hashes the entire file content; matches `files.fast_hash` format.
pub fn compute_content_fingerprint(path: &Path) -> Option<String> {
    compute_fast_hash(path)
}

/// Truncates a string to at most `max_chars` Unicode scalar values, appending `"…"` if trimmed.
pub fn truncate_chars_clean(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

fn compute_fast_hash(path: &Path) -> Option<String> {
    if crate::scanner::is_cloud_placeholder_path(path) {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut buf = vec![0u8; FAST_HASH_WINDOW_BYTES];

    let head_n = file.read(&mut buf).ok()?;
    for &b in &buf[..head_n] {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }

    if len > FAST_HASH_WINDOW_BYTES as u64 {
        let tail_start = len.saturating_sub(FAST_HASH_WINDOW_BYTES as u64);
        if file.seek(SeekFrom::Start(tail_start)).is_ok() {
            if let Ok(tail_n) = file.read(&mut buf) {
                for &b in &buf[..tail_n] {
                    hash ^= u64::from(b);
                    hash = hash.wrapping_mul(0x100000001b3);
                }
            }
        }
    }
    Some(format!("{hash:016x}"))
}

fn prepare_single(
    file: ScannedFile,
    path_str: String,
    existing_id: Option<i64>,
    opts: &PrepareOptions,
    persistent_worker: Option<&mut PersistentWorker>,
) -> PreparedDoc {
    let routed = route_extractor(&file.path);
    let ext_group = ext_group_label(routed);
    let name_tokens = filename_tokens(&file.path);
    let is_cloud = file.is_cloud;
    let needs_body = !is_cloud && routed.is_some_and(|k| opts.enabled_formats.allows(k));
    let fast_hash =
        if needs_body && opts.fast_hash_enabled && file.size >= FAST_HASH_THRESHOLD_BYTES {
            compute_fast_hash(&file.path)
        } else {
            None
        };

    let outcome = if is_cloud {
        DocOutcome::Skipped {
            error_kind: ErrorKind::Unsupported.as_str(),
            error_msg: format!(
                "{} cloud-only file (filename indexed only, body skipped to avoid download)",
                crate::scanner::CLOUD_PLACEHOLDER_ERR_PREFIX
            ),
            image_meta: None,
        }
    } else {
        match routed {
            Some(kind) if !opts.enabled_formats.allows(kind) => DocOutcome::Skipped {
                error_kind: ErrorKind::Unsupported.as_str(),
                error_msg: format!("format category '{ext_group}' disabled by user setting"),
                image_meta: None,
            },
            Some(ExtractorKind::Text) => match extract_text_file(&file.path, opts.max_bytes) {
                Ok(extracted) => {
                    let (clean, _) = crate::secrets::redact_secrets(&extracted.text);
                    DocOutcome::Indexed {
                        tokens: fts_tokens(&clean),
                        archive_entries: Vec::new(),
                        image_meta: None,
                    }
                }
                Err(err) if err.kind == ErrorKind::Unsupported => DocOutcome::Skipped {
                    error_kind: err.kind.as_str(),
                    error_msg: err.message,
                    image_meta: None,
                },
                Err(err) => DocOutcome::Failed {
                    error_kind: err.kind.as_str(),
                    error_msg: err.to_string(),
                    image_meta: None,
                },
            },
            Some(
                kind @ (ExtractorKind::Office
                | ExtractorKind::Pdf
                | ExtractorKind::Archive
                | ExtractorKind::Image),
            ) => {
                if kind == ExtractorKind::Image && file.size < opts.min_image_bytes {
                    let meta = crate::media::parse_image_file(&file.path);
                    DocOutcome::Skipped {
                        error_kind: ErrorKind::Unsupported.as_str(),
                        error_msg: format!(
                            "image below minimum OCR threshold ({} < {} bytes)",
                            file.size, opts.min_image_bytes
                        ),
                        image_meta: meta,
                    }
                } else if persistent_worker.is_some() || opts.worker_exe.is_some() {
                    let ocr_on = opts.enabled_formats.image_ocr;
                    let extract_res = if let Some(pw) = persistent_worker {
                        pw.extract_with_ocr(
                            &file.path,
                            opts.max_bytes,
                            opts.subproc_timeout,
                            ocr_on,
                        )
                    } else if let Some(exe) = opts.worker_exe.as_deref() {
                        crate::subproc::run_subprocess_extract_with_ocr(
                            exe,
                            &file.path,
                            opts.max_bytes,
                            opts.subproc_timeout,
                            ocr_on,
                        )
                    } else {
                        unreachable!()
                    };
                    match extract_res {
                        Ok(resp) if resp.ok => {
                            let (clean, _) = crate::secrets::redact_secrets(&resp.text);
                            DocOutcome::Indexed {
                                tokens: fts_tokens(&clean),
                                archive_entries: resp.meta.entries,
                                image_meta: resp.meta.image_meta,
                            }
                        }
                        Ok(resp) => {
                            let image_meta = resp.meta.image_meta;
                            let err = resp.error.unwrap_or(crate::subproc::ExtractErrorPayload {
                                kind: "parse".to_string(),
                                message: "unknown worker error".to_string(),
                            });
                            match err.kind.as_str() {
                                "unsupported" | "no_text" | "ocr_disabled" | "empty_file"
                                | "lock_file" => DocOutcome::Skipped {
                                    error_kind: match err.kind.as_str() {
                                        "no_text" => "no_text",
                                        "ocr_disabled" => "ocr_disabled",
                                        "empty_file" => "empty_file",
                                        "lock_file" => "lock_file",
                                        _ => "unsupported",
                                    },
                                    error_msg: err.message,
                                    image_meta,
                                },
                                "encrypted" => DocOutcome::Failed {
                                    error_kind: "encrypted",
                                    error_msg: err.message,
                                    image_meta,
                                },
                                "parse" => DocOutcome::Failed {
                                    error_kind: "parse",
                                    error_msg: err.message,
                                    image_meta,
                                },
                                "io" => DocOutcome::Failed {
                                    error_kind: "io",
                                    error_msg: err.message,
                                    image_meta,
                                },
                                _ => DocOutcome::Failed {
                                    error_kind: "internal",
                                    error_msg: err.message,
                                    image_meta,
                                },
                            }
                        }
                        Err(err) => DocOutcome::Failed {
                            error_kind: err.kind.as_str(),
                            error_msg: err.to_string(),
                            image_meta: None,
                        },
                    }
                } else {
                    DocOutcome::Skipped {
                        error_kind: ErrorKind::Unsupported.as_str(),
                        error_msg: "worker executable unavailable".to_string(),
                        image_meta: None,
                    }
                }
            }
            None => DocOutcome::Skipped {
                error_kind: ErrorKind::Unsupported.as_str(),
                error_msg: "extension not enabled for text extraction".to_string(),
                image_meta: None,
            },
        }
    };

    PreparedDoc {
        file,
        path_str,
        name_tokens,
        ext_group,
        fast_hash,
        existing_id,
        outcome,
    }
}

fn prepare_batch_parallel(
    items: &[(ScannedFile, String, Option<i64>)],
    opts: &PrepareOptions,
    workers: usize,
    worker_pool: &[Mutex<PersistentWorker>],
) -> Vec<PreparedDoc> {
    if items.len() < 8 || workers <= 1 {
        if let Some(slot) = worker_pool.first() {
            if let Ok(mut pw) = slot.lock() {
                return items
                    .iter()
                    .map(|(f, p, id)| {
                        prepare_single(f.clone(), p.clone(), *id, opts, Some(&mut pw))
                    })
                    .collect();
            }
        }
        return items
            .iter()
            .map(|(f, p, id)| prepare_single(f.clone(), p.clone(), *id, opts, None))
            .collect();
    }

    let eff_workers = if worker_pool.is_empty() {
        workers
    } else {
        workers.min(worker_pool.len())
    };
    let chunk_len = items.len().div_ceil(eff_workers);
    let mut results: Vec<PreparedDoc> = Vec::with_capacity(items.len());
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for (slot_idx, slice) in items.chunks(chunk_len).enumerate() {
            let worker_slot = if worker_pool.is_empty() {
                None
            } else {
                Some(&worker_pool[slot_idx % worker_pool.len()])
            };
            handles.push(scope.spawn(move || {
                if let Some(slot) = worker_slot {
                    if let Ok(mut pw) = slot.lock() {
                        return slice
                            .iter()
                            .map(|(f, p, id)| {
                                prepare_single(f.clone(), p.clone(), *id, opts, Some(&mut pw))
                            })
                            .collect::<Vec<_>>();
                    }
                }
                slice
                    .iter()
                    .map(|(f, p, id)| prepare_single(f.clone(), p.clone(), *id, opts, None))
                    .collect::<Vec<_>>()
            }));
        }
        for h in handles {
            if let Ok(mut part) = h.join() {
                results.append(&mut part);
            }
        }
    });
    results
}

fn read_excerpt_for_embedding(
    path: &Path,
    worker_exe: Option<&Path>,
    subproc_timeout: std::time::Duration,
) -> String {
    if crate::scanner::is_cloud_placeholder_path(path) {
        return String::new();
    }
    const EMBED_CHARS: usize = 1600;
    let path_str = path.to_string_lossy();
    if let Some((archive_path, inner_name)) = path_str.split_once("!/") {
        if let Some(exe) = worker_exe {
            if let Ok(resp) = run_subprocess_extract(
                exe,
                Path::new(archive_path),
                SNIPPET_READ_LIMIT,
                subproc_timeout,
            ) {
                if let Some(found) = resp
                    .meta
                    .entries
                    .into_iter()
                    .find(|e| e.virtual_path.ends_with(&format!("!/{inner_name}")))
                {
                    return found.text.chars().take(EMBED_CHARS).collect();
                }
            }
        }
        return String::new();
    }
    match route_extractor(path) {
        Some(ExtractorKind::Text) => extract_text_file(path, 32 * 1024)
            .map(|r| r.text.chars().take(EMBED_CHARS).collect())
            .unwrap_or_default(),
        Some(ExtractorKind::Office | ExtractorKind::Pdf | ExtractorKind::Image) => {
            if let Some(exe) = worker_exe {
                if let Ok(resp) = run_subprocess_extract(exe, path, 64 * 1024, subproc_timeout) {
                    if resp.ok {
                        return resp.text.chars().take(EMBED_CHARS).collect();
                    }
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

/// Result of asynchronously hydrating and verifying a single search hit's snippet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnippetHydration {
    /// Body text contained an exact match; ready-to-display snippet.
    Matched(String),
    /// Body did not contain the exact term, but the filename/path matched cleanly.
    FilenameOnly(String),
    /// The complete file text was read (not truncated) and neither body nor filename contained
    /// any whole query term (e.g. legacy cross-punctuation FTS5 phrase noise like `2025年，会上`).
    FalsePositive,
    /// Extraction unavailable or no query terms; leave snippet empty or show excerpt.
    Empty,
}

/// Extracts redacted leading text from `path` (up to `SNIPPET_READ_LIMIT`), returning
/// `(redacted_text, was_truncated)` for snippet hydration & bounded GUI LRU caching.
pub fn extract_snippet_source_text(
    path: &Path,
    worker_exe: Option<&Path>,
    subproc_timeout: std::time::Duration,
) -> Option<(String, bool)> {
    if crate::scanner::is_cloud_placeholder_path(path) {
        return None;
    }
    let path_str = path.to_string_lossy();
    if let Some((archive_path, inner_name)) = path_str.split_once("!/") {
        let exe = worker_exe?;
        let resp = run_subprocess_extract(
            exe,
            Path::new(archive_path),
            SNIPPET_READ_LIMIT,
            subproc_timeout,
        )
        .ok()?;
        let found = resp
            .meta
            .entries
            .into_iter()
            .find(|e| e.virtual_path.ends_with(&format!("!/{inner_name}")))?;
        let (clean, _) = crate::secrets::redact_secrets(&found.text);
        let trunc = clean.len() >= SNIPPET_READ_LIMIT.saturating_sub(256);
        return Some((clean, trunc));
    }

    match route_extractor(path) {
        Some(ExtractorKind::Text) => {
            let extracted = extract_text_file(path, SNIPPET_READ_LIMIT).ok()?;
            let (clean, _) = crate::secrets::redact_secrets(&extracted.text);
            Some((clean, extracted.truncated))
        }
        Some(ExtractorKind::Office | ExtractorKind::Pdf) => {
            let exe = worker_exe?;
            let resp =
                run_subprocess_extract(exe, path, SNIPPET_READ_LIMIT, subproc_timeout).ok()?;
            if !resp.ok {
                return None;
            }
            let (clean, _) = crate::secrets::redact_secrets(&resp.text);
            let trunc = clean.ends_with("[truncated]")
                || clean.len() >= SNIPPET_READ_LIMIT.saturating_sub(256);
            Some((clean, trunc))
        }
        _ => None,
    }
}

/// Evaluates an extracted document body against whole query terms / regex, producing either a
/// strict snippet, a filename-match label, or a `FalsePositive` signal when a non-truncated
/// document truly lacks the searched Chinese/Western whole term.
pub fn hydrate_snippet_from_text(
    path: &Path,
    clean_text: &str,
    truncated: bool,
    highlight_terms: &[String],
    active_regex: Option<&str>,
) -> SnippetHydration {
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let path_str = path.to_string_lossy();

    if let Some(pat) = active_regex {
        if let Ok(re) = RegexBuilder::new(pat)
            .case_insensitive(true)
            .size_limit(2 * 1024 * 1024)
            .build()
        {
            if let Some(snip) = highlight_regex_span(clean_text, &re, DEFAULT_SNIPPET_WINDOW) {
                return SnippetHydration::Matched(snip);
            }
            if re.is_match(&fname) {
                return SnippetHydration::FilenameOnly(format!("[文件名匹配] {fname}"));
            }
            if !truncated {
                return SnippetHydration::FalsePositive;
            }
        }
    }

    if highlight_terms.is_empty() {
        return if clean_text.is_empty() {
            SnippetHydration::Empty
        } else {
            SnippetHydration::Matched(highlight_span(clean_text, &[], DEFAULT_SNIPPET_WINDOW))
        };
    }

    if let Some(snip) = highlight_span_strict(clean_text, highlight_terms, DEFAULT_SNIPPET_WINDOW) {
        return SnippetHydration::Matched(snip);
    }

    if contains_any_whole_term(&fname, highlight_terms)
        || contains_any_whole_term(&path_str, highlight_terms)
    {
        return SnippetHydration::FilenameOnly(format!("[文件名匹配] {fname}"));
    }

    // Check if the query is purely ASCII/pinyin (which legitimately matches filename pinyin
    // without appearing verbatim in Chinese body text) before marking FalsePositive.
    let has_cjk_query = highlight_terms
        .iter()
        .any(|t| t.chars().any(crate::tokenizer::is_cjk));
    if !truncated && has_cjk_query && !clean_text.is_empty() {
        return SnippetHydration::FalsePositive;
    }

    if truncated {
        SnippetHydration::Matched(highlight_span(clean_text, &[], DEFAULT_SNIPPET_WINDOW))
    } else {
        SnippetHydration::Empty
    }
}

/// Convenience helper that extracts text from `path` and hydrates its verified snippet.
pub fn hydrate_hit_snippet(
    path: &Path,
    highlight_terms: &[String],
    active_regex: Option<&str>,
    worker_exe: Option<&Path>,
    subproc_timeout: std::time::Duration,
) -> SnippetHydration {
    if crate::scanner::is_cloud_placeholder_path(path) {
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        return SnippetHydration::FilenameOnly(format!("[云端按需文件·仅文件名] {fname}"));
    }
    let Some((clean, truncated)) = extract_snippet_source_text(path, worker_exe, subproc_timeout)
    else {
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !highlight_terms.is_empty()
            && (contains_any_whole_term(fname, highlight_terms)
                || contains_any_whole_term(&path.to_string_lossy(), highlight_terms))
        {
            return SnippetHydration::FilenameOnly(format!("[文件名匹配] {fname}"));
        }
        return SnippetHydration::Empty;
    };
    hydrate_snippet_from_text(path, &clean, truncated, highlight_terms, active_regex)
}

fn read_snippet_on_demand_with_worker(
    path: &Path,
    highlight_terms: &[String],
    worker: Option<&mut PersistentWorker>,
    subproc_timeout: std::time::Duration,
) -> String {
    if crate::scanner::is_cloud_placeholder_path(path) {
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        return format!("[云端按需文件·仅文件名] {fname}");
    }
    let extracted: Option<(String, bool)> = (|| {
        let path_str = path.to_string_lossy();
        if let Some((archive_path, inner_name)) = path_str.split_once("!/") {
            let w = worker?;
            let resp = w
                .extract(Path::new(archive_path), SNIPPET_READ_LIMIT, subproc_timeout)
                .ok()?;
            let found = resp
                .meta
                .entries
                .into_iter()
                .find(|e| e.virtual_path.ends_with(&format!("!/{inner_name}")))?;
            let (clean, _) = crate::secrets::redact_secrets(&found.text);
            let trunc = clean.len() >= SNIPPET_READ_LIMIT.saturating_sub(256);
            return Some((clean, trunc));
        }
        match route_extractor(path) {
            Some(ExtractorKind::Text) => {
                let res = extract_text_file(path, SNIPPET_READ_LIMIT).ok()?;
                let (clean, _) = crate::secrets::redact_secrets(&res.text);
                Some((clean, res.truncated))
            }
            Some(ExtractorKind::Office | ExtractorKind::Pdf) => {
                let w = worker?;
                let resp = w.extract(path, SNIPPET_READ_LIMIT, subproc_timeout).ok()?;
                if !resp.ok {
                    return None;
                }
                let (clean, _) = crate::secrets::redact_secrets(&resp.text);
                let trunc = clean.ends_with("[truncated]")
                    || clean.len() >= SNIPPET_READ_LIMIT.saturating_sub(256);
                Some((clean, trunc))
            }
            _ => None,
        }
    })();

    let hydration = match extracted {
        Some((clean, truncated)) => {
            hydrate_snippet_from_text(path, &clean, truncated, highlight_terms, None)
        }
        None => {
            let fname = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if !highlight_terms.is_empty()
                && (contains_any_whole_term(fname, highlight_terms)
                    || contains_any_whole_term(&path.to_string_lossy(), highlight_terms))
            {
                SnippetHydration::FilenameOnly(format!("[文件名匹配] {fname}"))
            } else {
                SnippetHydration::Empty
            }
        }
    };
    match hydration {
        SnippetHydration::Matched(s) | SnippetHydration::FilenameOnly(s) => s,
        SnippetHydration::FalsePositive | SnippetHydration::Empty => String::new(),
    }
}

fn read_snippet_on_demand(
    path: &Path,
    highlight_terms: &[String],
    worker_exe: Option<&Path>,
    subproc_timeout: std::time::Duration,
) -> String {
    match hydrate_hit_snippet(path, highlight_terms, None, worker_exe, subproc_timeout) {
        SnippetHydration::Matched(s) | SnippetHydration::FilenameOnly(s) => s,
        SnippetHydration::FalsePositive | SnippetHydration::Empty => String::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BqCacheKey {
    db_label: String,
    model: String,
    dim: usize,
    data_version: i64,
    write_gen: u64,
}

static VECTOR_WRITE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn current_vector_write_gen() -> u64 {
    VECTOR_WRITE_GEN.load(Ordering::Acquire)
}

fn bump_vector_write_gen() {
    VECTOR_WRITE_GEN.fetch_add(1, Ordering::Release);
}

struct BqVectorCache {
    key: BqCacheKey,
    words: usize,
    ids: Vec<i64>,
    bits: Vec<u64>,
}

impl BqVectorCache {
    fn top_k_hamming(&self, q_bits: &[u64], k: usize) -> Vec<i64> {
        let n = self.ids.len();
        if n == 0 || k == 0 || self.words == 0 {
            return Vec::new();
        }
        let w = self.words;
        let k = k.min(n);
        // Max-heap ordered by (hamming_dist, index) so peek() holds the worst of current top-k.
        let mut heap: std::collections::BinaryHeap<(u32, i64)> =
            std::collections::BinaryHeap::with_capacity(k + 1);

        if w == 8 {
            // Fast unrolled hot path for 512-dim models (BAAI/bge-small-zh-v1.5).
            let q0 = q_bits[0];
            let q1 = q_bits[1];
            let q2 = q_bits[2];
            let q3 = q_bits[3];
            let q4 = q_bits[4];
            let q5 = q_bits[5];
            let q6 = q_bits[6];
            let q7 = q_bits[7];
            let (chunks, _) = self.bits.as_chunks::<8>();
            for (idx, c) in chunks.iter().enumerate() {
                let d = (c[0] ^ q0).count_ones()
                    + (c[1] ^ q1).count_ones()
                    + (c[2] ^ q2).count_ones()
                    + (c[3] ^ q3).count_ones()
                    + (c[4] ^ q4).count_ones()
                    + (c[5] ^ q5).count_ones()
                    + (c[6] ^ q6).count_ones()
                    + (c[7] ^ q7).count_ones();
                if heap.len() < k {
                    heap.push((d, self.ids[idx]));
                } else if let Some(&(worst, _)) = heap.peek() {
                    if d < worst {
                        heap.pop();
                        heap.push((d, self.ids[idx]));
                    }
                }
            }
        } else if w == 4 {
            // Fast unrolled hot path for 256-dim models (builtin:zh-office-v1).
            let q0 = q_bits[0];
            let q1 = q_bits[1];
            let q2 = q_bits[2];
            let q3 = q_bits[3];
            let (chunks, _) = self.bits.as_chunks::<4>();
            for (idx, c) in chunks.iter().enumerate() {
                let d = (c[0] ^ q0).count_ones()
                    + (c[1] ^ q1).count_ones()
                    + (c[2] ^ q2).count_ones()
                    + (c[3] ^ q3).count_ones();
                if heap.len() < k {
                    heap.push((d, self.ids[idx]));
                } else if let Some(&(worst, _)) = heap.peek() {
                    if d < worst {
                        heap.pop();
                        heap.push((d, self.ids[idx]));
                    }
                }
            }
        } else {
            for idx in 0..n {
                let row = &self.bits[idx * w..(idx + 1) * w];
                let mut d = 0u32;
                for (&a, &b) in row.iter().zip(q_bits.iter()) {
                    d += (a ^ b).count_ones();
                }
                if heap.len() < k {
                    heap.push((d, self.ids[idx]));
                } else if let Some(&(worst, _)) = heap.peek() {
                    if d < worst {
                        heap.pop();
                        heap.push((d, self.ids[idx]));
                    }
                }
            }
        }

        let mut pairs = heap.into_vec();
        pairs.sort_unstable_by_key(|&(d, _)| d);
        pairs.into_iter().map(|(_, id)| id).collect()
    }
}

fn bq_vector_cache() -> &'static std::sync::Mutex<Option<BqVectorCache>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<BqVectorCache>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

/// Drops the lazy Binary-Quantized vector cache from memory (called on hide-to-tray so
/// background idle RAM stays `< 10 MB`).
pub fn clear_vector_cache() {
    if let Ok(mut g) = bq_vector_cache().lock() {
        *g = None;
    }
}

fn quantize_f32_blob_to_bits(blob: &[u8], dim: usize, out: &mut [u64]) {
    out.fill(0);
    if blob.len() == dim + 6 && &blob[0..2] == COMPACT_VEC_Q8_MAGIC {
        let q = &blob[6..];
        if q.is_empty() {
            return;
        }
        let sum: i32 = q.iter().map(|&b| i32::from(b as i8)).sum();
        let mean = (sum as f32) / (q.len() as f32);
        for (i, &b) in q.iter().enumerate() {
            if (b as i8) as f32 > mean {
                out[i >> 6] |= 1u64 << (i & 63);
            }
        }
        return;
    }
    let (chunks, _) = blob.as_chunks::<4>();
    if chunks.is_empty() {
        return;
    }
    let mut sum = 0.0f32;
    for &c in chunks {
        sum += f32::from_le_bytes(c);
    }
    let mean = sum / (chunks.len() as f32);
    for (i, &c) in chunks.iter().enumerate() {
        if f32::from_le_bytes(c) > mean {
            out[i >> 6] |= 1u64 << (i & 63);
        }
    }
}

fn quantize_f32_slice_to_bits(v: &[f32], words: usize) -> Vec<u64> {
    let mut out = vec![0u64; words];
    if v.is_empty() {
        return out;
    }
    let mean = v.iter().copied().sum::<f32>() / (v.len() as f32);
    for (i, &x) in v.iter().enumerate() {
        if x > mean {
            out[i >> 6] |= 1u64 << (i & 63);
        }
    }
    out
}

fn append_vector_filter_clauses(
    filter: &SearchFilter,
    clauses: &mut Vec<String>,
    params_vec: &mut Vec<rusqlite::types::Value>,
) {
    if let Some(ref grp) = filter.ext_group {
        match grp.as_str() {
            "docs" => clauses.push("f.ext_group IN ('office', 'pdf')".to_string()),
            "text" | "office" | "pdf" | "archive" | "image" => {
                clauses.push("f.ext_group = ?".to_string());
                params_vec.push(rusqlite::types::Value::Text(grp.clone()));
            }
            _ => {}
        }
    }
    if let Some(ref sub) = filter.path_contains {
        let t = sub.trim().to_lowercase();
        if !t.is_empty() {
            clauses.push("INSTR(LOWER(f.path), ?) > 0".to_string());
            params_vec.push(rusqlite::types::Value::Text(t));
        }
    }
    if let Some(min_mt) = filter.min_mtime {
        clauses.push("f.mtime >= ?".to_string());
        params_vec.push(rusqlite::types::Value::Real(min_mt));
    }
    if let Some(max_mt) = filter.max_mtime {
        clauses.push("f.mtime <= ?".to_string());
        params_vec.push(rusqlite::types::Value::Real(max_mt));
    }
}

/// Fast O(n) check whether two ASCII strings are within optimal string alignment
/// (Damerau-Levenshtein) distance `<= 1` (single insertion, deletion, substitution,
/// or adjacent transposition).
fn damerau_levenshtein_le1(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let la = ab.len();
    let lb = bb.len();
    if la.abs_diff(lb) > 1 {
        return false;
    }
    if la == lb {
        let mut diffs = Vec::with_capacity(2);
        for i in 0..la {
            if ab[i] != bb[i] {
                diffs.push(i);
                if diffs.len() > 2 {
                    return false;
                }
            }
        }
        return match diffs.len() {
            0 | 1 => true,
            2 => {
                let (i, j) = (diffs[0], diffs[1]);
                j == i + 1 && ab[i] == bb[j] && ab[j] == bb[i]
            }
            _ => false,
        };
    }
    // Single insertion/deletion
    let (short, long) = if la < lb { (ab, bb) } else { (bb, ab) };
    let mut i = 0usize;
    let mut j = 0usize;
    let mut skipped = false;
    while i < short.len() && j < long.len() {
        if short[i] == long[j] {
            i += 1;
            j += 1;
        } else if !skipped {
            skipped = true;
            j += 1;
        } else {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "wispseek-index-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn memory_fts5_hello() {
        let store = Store::open_in_memory().expect("open in-memory store");
        let got = store.ping_fts5("hello").expect("fts5 probe query");
        assert_eq!(got, "hello");
    }

    #[test]
    fn indexes_three_thousand_files_idempotently_and_updates_incrementally() {
        let root = make_temp_dir("3k");
        let db_dir = make_temp_dir("3k-db");
        for i in 0..3_000 {
            let p = root.join(format!("doc_{i:04}.txt"));
            fs::write(&p, format!("document number {i} alpha common_token")).expect("write");
        }

        let mut store = Store::open(db_dir.join("idx.db")).expect("open db");
        store.add_root(&root).expect("add root");

        let s1 = store.scan().expect("initial scan");
        assert_eq!(s1.indexed, 3_000);
        assert_eq!(store.status().expect("status").files, 3_000);

        let s2 = store.scan().expect("second scan");
        assert_eq!(s2.indexed, 0);
        assert_eq!(s2.updated, 0);
        assert_eq!(s2.removed, 0);

        let target = root.join("doc_0042.txt");
        fs::write(&target, "updated_unique_keyword_9999 alpha").expect("modify");
        let s3 = store.scan().expect("scan after modify");
        assert_eq!(s3.updated, 1);
        assert_eq!(s3.indexed, 0);

        let res = store
            .search("updated_unique_keyword_9999", 10, 0)
            .expect("search");
        assert_eq!(res.total, 1);
        assert!(res.hits[0].path.ends_with("doc_0042.txt"));
        assert!(res.hits[0].snippet.contains("updated_unique_keyword_9999"));

        fs::remove_file(&target).expect("delete");
        let s4 = store.scan().expect("scan after delete");
        assert_eq!(s4.removed, 1);
        assert_eq!(store.status().expect("status").files, 2_999);
        assert_eq!(
            store
                .search("updated_unique_keyword_9999", 10, 0)
                .expect("search deleted")
                .total,
            0
        );

        assert!(store.integrity_check().expect("integrity"));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&db_dir);
    }

    #[test]
    fn matches_all_boolean_phrase_negation_and_cjk_semantics() {
        let root = make_temp_dir("query-sem");
        fs::write(root.join("d1.txt"), "alpha beta gamma").expect("d1");
        fs::write(root.join("d2.txt"), "beta alpha delta").expect("d2");
        fs::write(root.join("d3.txt"), "alpha only text").expect("d3");
        fs::write(root.join("d4.txt"), "深度学习和机器学习搜索引擎").expect("d4");

        let mut store = Store::open_in_memory().expect("open memory");
        store.add_root(&root).expect("add root");
        let stats = store.scan().expect("scan");
        assert_eq!(stats.indexed, 4);

        assert_eq!(store.search("alpha & beta", 20, 0).expect("and").total, 2);
        assert_eq!(store.search("alpha | gamma", 20, 0).expect("or").total, 3);
        let not_res = store.search("alpha & !beta", 20, 0).expect("and not");
        assert_eq!(not_res.total, 1);
        assert!(not_res.hits[0].path.ends_with("d3.txt"));
        let phrase_ab = store.search("\"alpha beta\"", 20, 0).expect("phrase ab");
        assert_eq!(phrase_ab.total, 1);
        assert!(phrase_ab.hits[0].path.ends_with("d1.txt"));
        let phrase_ba = store.search("\"beta alpha\"", 20, 0).expect("phrase ba");
        assert_eq!(phrase_ba.total, 1);
        assert!(phrase_ba.hits[0].path.ends_with("d2.txt"));
        assert_eq!(
            store
                .search("(alpha | gamma) & !delta", 20, 0)
                .expect("group not")
                .total,
            2
        );
        assert_eq!(store.search("!beta", 20, 0).expect("pure not").total, 2);
        let cjk = store.search("学习", 20, 0).expect("cjk");
        assert_eq!(cjk.total, 1);
        assert!(cjk.hits[0].path.ends_with("d4.txt"));
        assert!(cjk.hits[0].snippet.contains("学习"));
        assert!(matches!(
            store.search("\"", 20, 0),
            Err(SearchError::BadQuery(_))
        ));
        assert!(matches!(
            store.search("", 20, 0),
            Err(SearchError::BadQuery(_))
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn searches_filenames_persists_config_exclusions_history_and_reset() {
        let root = make_temp_dir("iter1");
        let db_dir = make_temp_dir("iter1-db");
        fs::write(root.join("2026年度工作总报告.txt"), "english body only").expect("write");
        fs::write(root.join("skipme.log"), "secret log content").expect("write log");

        let db_path = db_dir.join("cfg.db");
        let mut store = Store::open(&db_path).expect("open");
        store.add_root(&root).expect("add root");
        store.add_exclusion("ext", ".log").expect("exclude log");
        store.set_setting("fast_hash", "true").expect("fast_hash");
        let stats = store.scan().expect("scan");
        assert_eq!(stats.indexed, 1);

        // Filename search works even when CJK term only exists in filename!
        let by_name = store.search("年度 & 总报告", 10, 0).expect("name search");
        assert_eq!(by_name.total, 1);
        assert!(by_name.hits[0].path.ends_with("2026年度工作总报告.txt"));

        // Format group filter works
        let text_only = store
            .search_filtered(
                "english",
                10,
                0,
                &SearchFilter {
                    ext_group: Some("text".to_string()),
                    ..SearchFilter::default()
                },
            )
            .expect("text filter");
        assert_eq!(text_only.total, 1);
        let docs_only = store
            .search_filtered(
                "english",
                10,
                0,
                &SearchFilter {
                    ext_group: Some("docs".to_string()),
                    ..SearchFilter::default()
                },
            )
            .expect("docs filter");
        assert_eq!(docs_only.total, 0);

        // Query history
        store.record_query_history("年度").expect("hist1");
        store.record_query_history("总报告").expect("hist2");
        assert_eq!(store.recent_queries(5).expect("recent").len(), 2);

        // Config export & import roundtrip into a fresh DB
        let json = store.export_config_json().expect("export");
        assert!(json.contains(".log"));
        let mut fresh = Store::open_in_memory().expect("fresh");
        fresh.import_config_json(&json).expect("import");
        assert_eq!(fresh.roots().expect("roots").len(), 1);
        assert_eq!(fresh.list_exclusions().expect("excl").1, vec![".log"]);

        // One-click reset clears docs/files while preserving roots
        store.reset_index().expect("reset");
        assert_eq!(store.status().expect("status").files, 0);
        assert_eq!(store.roots().expect("roots preserved").len(), 1);

        // Removing root works cleanly
        store.scan().expect("rescan");
        let removed = store.remove_root(&root).expect("remove root");
        assert_eq!(removed, 1);
        assert!(store.roots().expect("empty roots").is_empty());

        drop(store);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&db_dir);
    }

    #[test]
    fn optimize_succeeds_from_second_wal_connection_without_busy() {
        let root = make_temp_dir("opt-wal-root");
        let db_dir = make_temp_dir("opt-wal-db");
        let db_path = db_dir.join("index.db");
        for i in 0..20 {
            fs::write(
                root.join(format!("doc_{i}.txt")),
                format!("预算审批制度第{i}份 测试 WAL 并发优化与空间回收"),
            )
            .expect("write doc");
        }

        // Primary connection remains open (simulating GUI AppState.store)
        let mut primary = Store::open(&db_path).expect("open primary");
        primary.add_root(&root).expect("add root");
        primary.scan().expect("scan");

        // Second independent connection executes optimize() (simulating GUI background thread)
        let mut bg = Store::open(&db_path).expect("open bg");
        let rep = bg.optimize().expect("optimize on second WAL connection");
        assert!(rep.after_bytes > 0);
        drop(bg);

        // Primary connection continues searching seamlessly after VACUUM
        let sr = primary
            .search("预算审批", 10, 0)
            .expect("search after vacuum");
        assert_eq!(sr.total, 20);

        // Read-only connection succeeds with zero DDL/writes and enforces query_only=ON
        let mut ro = Store::open_readonly(&db_path).expect("open_readonly");
        let ro_sr = ro.search("预算审批", 10, 0).expect("readonly search");
        assert_eq!(ro_sr.total, 20);
        assert!(
            ro.set_setting("readonly_probe", "1").is_err(),
            "open_readonly must enforce SQLITE_OPEN_READ_ONLY / query_only=ON"
        );
        drop(ro);

        drop(primary);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&db_dir);
    }
}
