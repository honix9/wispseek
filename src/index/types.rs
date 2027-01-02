//! Public data types, query filters, error enums, and SQLite schema for `crate::index`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::errkind::AppError;
use crate::extractor::ExtractorKind;
use crate::query::QueryError;

pub(super) const SCHEMA_SQL: &str = r#"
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
