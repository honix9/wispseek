//! Debounced, resumable file-change subscription stream for MCP and local HTTP Agents.
//!
//! Provides two complementary primitives with zero schema changes:
//! 1. [`ChangeEventLog`]: bounded in-memory debounced ring buffer with monotonic `seq` cursors
//!    for burst-coalescing live filesystem watcher storms without losing distinct files.
//! 2. [`poll_db_changes_since`]: stateless SQLite cursor (`<mtime_ms>:<id>`) polling backed by
//!    `files(mtime, id)` so restarted/disconnected MCP & HTTP Agents resume cleanly.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::errkind::{AppError, ErrorKind};
use crate::index::Store;
use crate::secrets::sensitive_path_reason;

/// Maximum committed events retained in [`ChangeEventLog`] ring buffer.
pub const DEFAULT_EVENT_RING_CAP: usize = 16_384;
/// Default per-path debounce coalescing window in milliseconds.
pub const DEFAULT_DEBOUNCE_MS: u64 = 150;

/// Kind of filesystem/index change emitted on the subscription stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Upserted,
    Deleted,
}

/// Single monotonic change event returned to subscribers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileChangeEvent {
    pub seq: u64,
    pub kind: ChangeKind,
    pub path: String,
    pub mtime: f64,
    pub size: u64,
    pub timestamp_ms: u64,
}

/// Resumable response returned by [`ChangeEventLog::poll_since`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangePollResponse {
    pub events: Vec<FileChangeEvent>,
    pub next_seq: u64,
    pub latest_seq: u64,
    pub dropped_before_seq: u64,
    pub has_more: bool,
}

struct PendingChange {
    kind: ChangeKind,
    path: String,
    mtime: f64,
    size: u64,
    last_seen: Instant,
    timestamp_ms: u64,
}

/// Debounced, bounded, monotonic change log safe under filesystem mutation storms.
pub struct ChangeEventLog {
    debounce: Duration,
    cap: usize,
    next_seq: u64,
    dropped_before_seq: u64,
    pending: HashMap<String, PendingChange>,
    committed: VecDeque<FileChangeEvent>,
}

impl ChangeEventLog {
    /// Creates a new debounced change log.
    pub fn new(debounce: Duration, cap: usize) -> Self {
        Self {
            debounce,
            cap: cap.max(64),
            next_seq: 1,
            dropped_before_seq: 0,
            pending: HashMap::new(),
            committed: VecDeque::new(),
        }
    }

    /// Records a raw filesystem mutation, applying Secret Firewall and per-path debouncing.
    /// Rapid bursts on the same path coalesce into a single pending entry without CPU churn.
    pub fn record(&mut self, kind: ChangeKind, path: &str, mtime: f64, size: u64) {
        let norm_slash = path.replace('\\', "/");
        if sensitive_path_reason(Path::new(path)).is_some()
            || sensitive_path_reason(Path::new(&norm_slash)).is_some()
        {
            return;
        }
        let key = normalize_path_key(path);
        let now = Instant::now();
        let ts = now_unix_ms();
        self.pending.insert(
            key,
            PendingChange {
                kind,
                path: path.to_string(),
                mtime,
                size,
                last_seen: now,
                timestamp_ms: ts,
            },
        );
    }

    /// Flushes all pending debounced events whose quiet window has elapsed into the ring buffer.
    pub fn flush_due(&mut self) -> usize {
        let now = Instant::now();
        let debounce = self.debounce;
        let ready_keys: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| now.duration_since(p.last_seen) >= debounce)
            .map(|(k, _)| k.clone())
            .collect();
        self.commit_keys(ready_keys)
    }

    /// Forces all pending debounced entries into the committed ring immediately.
    pub fn flush_all(&mut self) -> usize {
        let keys: Vec<String> = self.pending.keys().cloned().collect();
        self.commit_keys(keys)
    }

    fn commit_keys(&mut self, mut keys: Vec<String>) -> usize {
        if keys.is_empty() {
            return 0;
        }
        keys.sort();
        let mut count = 0usize;
        for k in keys {
            if let Some(p) = self.pending.remove(&k) {
                let seq = self.next_seq;
                self.next_seq += 1;
                if self.committed.len() >= self.cap {
                    if let Some(evicted) = self.committed.pop_front() {
                        self.dropped_before_seq = evicted.seq;
                    }
                }
                self.committed.push_back(FileChangeEvent {
                    seq,
                    kind: p.kind,
                    path: p.path,
                    mtime: p.mtime,
                    size: p.size,
                    timestamp_ms: p.timestamp_ms,
                });
                count += 1;
            }
        }
        count
    }

    /// Returns up to `limit` committed events with `seq > since_seq`, supporting reconnect resume.
    pub fn poll_since(&mut self, since_seq: u64, limit: usize) -> ChangePollResponse {
        self.flush_due();
        let cap_limit = limit.clamp(1, 1000);
        let latest_seq = self.next_seq.saturating_sub(1);
        let mut events = Vec::new();
        let mut has_more = false;
        for ev in &self.committed {
            if ev.seq > since_seq {
                if events.len() < cap_limit {
                    events.push(ev.clone());
                } else {
                    has_more = true;
                    break;
                }
            }
        }
        let next_seq = events
            .last()
            .map(|e| e.seq)
            .unwrap_or_else(|| since_seq.min(latest_seq));
        ChangePollResponse {
            events,
            next_seq,
            latest_seq,
            dropped_before_seq: self.dropped_before_seq,
            has_more,
        }
    }

    /// Count of pending (unflushed debounced) entries.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

/// Stateless DB-backed change item returned by MCP `wispseek_watch_changes` & HTTP `/api/events`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DbChangeItem {
    pub id: i64,
    pub path: String,
    pub mtime: f64,
    pub mtime_ms: i64,
    pub size: u64,
    pub status: i64,
}

/// Resumable response returned by [`poll_db_changes_since`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DbChangePollResponse {
    pub events: Vec<DbChangeItem>,
    pub next_cursor: String,
    pub has_more: bool,
    pub index_updated_at: Option<i64>,
    pub stale_seconds: Option<u64>,
}

/// Parses an opaque `<mtime_ms>:<id>` resume cursor (empty/None starts from `(0, 0)`).
pub fn parse_db_cursor(cursor: Option<&str>) -> Result<(i64, i64), AppError> {
    let Some(raw) = cursor.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((0, 0));
    };
    let Some((ms_s, id_s)) = raw.split_once(':') else {
        return Err(AppError::new(
            ErrorKind::Parse,
            format!("invalid change cursor '{raw}' (expected '<mtime_ms>:<id>')"),
        ));
    };
    let ms = ms_s.parse::<i64>().map_err(|_| {
        AppError::new(
            ErrorKind::Parse,
            format!("invalid mtime_ms in cursor '{raw}'"),
        )
    })?;
    let id = id_s
        .parse::<i64>()
        .map_err(|_| AppError::new(ErrorKind::Parse, format!("invalid id in cursor '{raw}'")))?;
    Ok((ms, id))
}

/// Formats a monotonic DB change cursor `<mtime_ms>:<id>`.
pub fn format_db_cursor(mtime_ms: i64, id: i64) -> String {
    format!("{mtime_ms}:{id}")
}

/// Polls persisted indexed file changes strictly after `since_cursor` with Secret Firewall filtering.
pub fn poll_db_changes_since(
    store: &Store,
    since_cursor: Option<&str>,
    limit: usize,
    ext: Option<&str>,
    path_contains: Option<&str>,
) -> Result<DbChangePollResponse, AppError> {
    let (since_ms, since_id) = parse_db_cursor(since_cursor)?;
    let lim = limit.clamp(1, 500);
    // Request lim + 1 rows to compute exact `has_more`.
    let raw_rows =
        store.list_files_changed_since(since_ms, since_id, lim + 1, ext, path_contains)?;
    let mut events = Vec::with_capacity(lim);
    let mut has_more = false;
    for (id, path, mtime, size, status) in raw_rows {
        if sensitive_path_reason(Path::new(&path)).is_some() {
            continue;
        }
        if events.len() >= lim {
            has_more = true;
            break;
        }
        let mtime_ms = (mtime * 1000.0).round() as i64;
        events.push(DbChangeItem {
            id,
            path,
            mtime,
            mtime_ms,
            size,
            status,
        });
    }

    let next_cursor = events
        .last()
        .map(|e| format_db_cursor(e.mtime_ms, e.id))
        .unwrap_or_else(|| format_db_cursor(since_ms, since_id));

    let st = store.status().ok();
    Ok(DbChangePollResponse {
        events,
        next_cursor,
        has_more,
        index_updated_at: st.as_ref().and_then(|s| s.index_updated_at),
        stale_seconds: st.as_ref().and_then(|s| s.stale_seconds),
    })
}

fn normalize_path_key(path: &str) -> String {
    #[cfg(windows)]
    {
        path.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        path.to_string()
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
