//! Minimal, zero-extra-dependency MCP (Model Context Protocol) JSON-RPC 2.0 server over stdio.
//!
//! Strictly read-only: allows AI coding/document assistants (Claude Desktop, Cursor, Antigravity,
//! etc.) to search the local WispSeek index with token budgeting, content-hash deduplication,
//! parallel batch queries, structured errors with hints, and index freshness telemetry 100% offline.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;

use serde::Serialize;
use serde_json::{json, Value};

use crate::index::{
    compute_content_fingerprint, truncate_chars_clean, SearchError, SearchFilter, SearchHit,
    SortOrder, Store,
};
use crate::query::{compile_query, extract_inline_modifiers};

const PROTOCOL_VERSION: &str = "2024-11-05";

/// Default token budget for a single `wispseek_search` response.
pub const DEFAULT_SEARCH_MAX_TOKENS: usize = 3_000;
/// Default token budget shared across a `wispseek_search_batch` response.
pub const DEFAULT_BATCH_MAX_TOKENS: usize = 6_000;
/// Default maximum characters per snippet returned to an agent.
pub const DEFAULT_SNIPPET_CHARS: usize = 160;
/// Default maximum duplicate `other_paths` listed per folded primary hit.
pub const DEFAULT_MAX_OTHER_PATHS: usize = 5;
/// Hard ceiling on number of queries in a single batch request.
pub const MAX_BATCH_QUERIES: usize = 20;

/// Structured error payload with machine-readable code and actionable recovery hint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StructuredError {
    /// Stable uppercase error code (`BAD_QUERY`, `INVALID_ARGUMENT`, `SECRET_BLOCKED`, etc.).
    pub code: String,
    /// Human-readable diagnostic summary.
    pub message: String,
    /// Actionable suggestion telling the caller/agent how to fix or retry.
    pub hint: String,
}

impl StructuredError {
    /// Creates a new structured error payload.
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            hint: hint.into(),
        }
    }

    /// Wraps this error into `{ "error": { code, message, hint } }`.
    pub fn to_json_value(&self) -> Value {
        json!({ "error": self })
    }
}

/// Options controlling agent-oriented search execution (token budget, dedup, snippet length).
#[derive(Debug, Clone)]
pub struct AgentSearchOptions {
    /// Maximum hits to return after optional deduplication (`1..=200`).
    pub limit: usize,
    /// Zero-based pagination offset into raw search results.
    pub offset: usize,
    /// Optional approximate token budget (`None` = unlimited).
    pub max_tokens: Option<usize>,
    /// Maximum characters retained per hit snippet.
    pub snippet_chars: usize,
    /// Fold identical content copies into a single primary hit with `copies` + `other_paths`.
    pub dedup: bool,
    /// Maximum duplicate paths attached in `other_paths` before summarizing with `other_paths_omitted`.
    pub max_other_paths: usize,
}

impl Default for AgentSearchOptions {
    fn default() -> Self {
        Self {
            limit: 20,
            offset: 0,
            max_tokens: Some(DEFAULT_SEARCH_MAX_TOKENS),
            snippet_chars: DEFAULT_SNIPPET_CHARS,
            dedup: true,
            max_other_paths: DEFAULT_MAX_OTHER_PATHS,
        }
    }
}

/// A single search hit formatted for AI agents, with optional duplicate-copy folding metadata.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AgentSearchHit {
    /// Stable file identifier (`files.id`).
    pub id: i64,
    /// Canonical primary file path on disk (or virtual archive path).
    pub path: String,
    /// File length in bytes.
    pub size: u64,
    /// Last modification timestamp in UNIX seconds.
    pub mtime: f64,
    /// Relevance score (more negative is better in FTS5 BM25).
    pub score: f64,
    /// Truncated context snippet around the match.
    pub snippet: String,
    /// Optional image width in pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Optional image height in pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Optional EXIF capture timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taken_at: Option<String>,
    /// Total identical copies folded into this primary hit (omitted when `1`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copies: Option<usize>,
    /// Sample of other paths holding identical content (omitted when unique).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_paths: Option<Vec<String>>,
    /// Count of additional duplicate paths omitted from `other_paths` to protect token budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_paths_omitted: Option<usize>,
}

/// Token-budgeted, freshness-aware search response returned by MCP and `--json` CLI.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AgentSearchResponse {
    /// Total raw matching documents in the index before pagination/dedup.
    pub total: usize,
    /// Number of hits actually returned in `hits`.
    pub returned: usize,
    /// Offset applied to raw hits.
    pub offset: usize,
    /// True if output was truncated by `max_tokens`, `limit`, or remaining pages exist.
    pub truncated: bool,
    /// Suggested next `offset` when `truncated` is true and more raw hits exist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    /// Number of duplicate hits collapsed into primary copies in this response.
    pub dedup_folded: usize,
    /// Approximate LLM token count of the returned hits + envelope.
    pub estimated_tokens: usize,
    /// Last index update timestamp (UNIX seconds), if any files have been indexed.
    pub index_updated_at: Option<i64>,
    /// Seconds elapsed since `index_updated_at`.
    pub stale_seconds: Option<u64>,
    /// Actionable guidance when zero hits are returned (or index is stale/empty).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Optional edit-distance-1 spelling suggestion when strict FTS5 returns 0 hits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub did_you_mean: Option<String>,
    /// Surviving (optionally deduplicated) hits fitting within budget.
    pub hits: Vec<AgentSearchHit>,
}

/// One entry in a batch search request.
#[derive(Debug, Clone)]
pub struct BatchQuerySpec {
    /// Query text.
    pub query: String,
    /// Filter applied to this query (merged with batch defaults).
    pub filter: SearchFilter,
    /// Effective per-query hit limit.
    pub limit: usize,
}

/// One per-query outcome inside [`AgentBatchSearchResponse`].
#[derive(Debug, Clone, Serialize)]
pub struct AgentBatchItem {
    /// Original query string.
    pub query: String,
    /// Successful search result for this query.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub result: Option<AgentSearchResponse>,
    /// Structured error if this query failed (other queries in the batch still succeed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<StructuredError>,
}

/// Combined response for `wispseek_search_batch` and CLI `--queries-file`.
#[derive(Debug, Clone, Serialize)]
pub struct AgentBatchSearchResponse {
    /// Number of queries executed.
    pub query_count: usize,
    /// Total hits returned across all queries.
    pub total_returned: usize,
    /// True if any query in the batch was truncated.
    pub truncated: bool,
    /// Approximate total token count across the batch response.
    pub estimated_tokens: usize,
    /// Last index update timestamp (UNIX seconds).
    pub index_updated_at: Option<i64>,
    /// Seconds elapsed since `index_updated_at`.
    pub stale_seconds: Option<u64>,
    /// Per-query results in input order.
    pub results: Vec<AgentBatchItem>,
}

/// Estimates LLM token count for mixed Chinese/ASCII text conservatively:
/// ~1.5 tokens per CJK/non-ASCII char and ~0.25 tokens per ASCII char.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut ascii = 0usize;
    let mut non_ascii = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            non_ascii += 1;
        }
    }
    let ascii_tok = ascii.div_ceil(4);
    let non_ascii_tok = (non_ascii * 3).div_ceil(2);
    (ascii_tok + non_ascii_tok).max(1)
}

/// Builds an actionable zero-hit hint tailored to the query shape, active filters, and index state.
pub fn build_zero_hit_hint(
    query: &str,
    filter: &SearchFilter,
    indexed_count: usize,
    index_updated_at: Option<i64>,
    stale_seconds: Option<u64>,
) -> String {
    if indexed_count == 0 || index_updated_at.is_none() {
        return "索引库当前为空，请先在终端执行 `wispseek index --db <db> --roots <目录>` 建立索引后再检索。"
            .to_string();
    }

    let mut hints: Vec<String> = Vec::new();
    let trimmed = query.trim();
    let has_operators = trimmed.contains(char::is_whitespace)
        || trimmed.contains('&')
        || trimmed.contains('|')
        || trimmed.contains('!')
        || trimmed.contains('"')
        || trimmed.contains('*');

    if filter.regex_mode {
        hints.push(
            "当前为正则模式，请检查转义与元字符是否正确，或关闭 regex 改用关键词检索。".into(),
        );
    } else if !has_operators && trimmed.chars().count() >= 8 {
        hints.push(
            "长词或整句精确检索容易零命中，建议拆分为 2-3 个核心短词用空格（AND）或 `|`（OR）组合，或设置 name_only: true 搜文件名。"
                .into(),
        );
    } else {
        hints.push(
            "建议拆短词 + 布尔组合（如 `词A 词B` 或 `词A | 词B`）、去掉标点，或尝试同义词 / 拼音首字母。"
                .into(),
        );
    }

    if filter.ext.is_some()
        || !filter.exts.is_empty()
        || filter.ext_group.is_some()
        || filter.path_contains.is_some()
        || filter.min_mtime.is_some()
    {
        hints.push("当前启用了扩展名/路径/时间过滤条件，可尝试放宽或移除过滤条件后重试。".into());
    }

    if let Some(stale) = stale_seconds {
        if stale > 3600 {
            let hours = stale / 3600;
            hints.push(format!(
                "索引距上次更新已约 {hours} 小时，若查找近期新建或修改的文档，请先运行 `wispseek index` 刷新索引。"
            ));
        }
    }

    hints.join(" ")
}

/// Converts a [`SearchError`] into a [`StructuredError`] with a concrete repair hint.
pub fn structured_search_error(err: &SearchError) -> StructuredError {
    match err {
        SearchError::BadQuery(qe) => StructuredError::new(
            "BAD_QUERY",
            format!("invalid query syntax: {qe}"),
            "检查引号、括号是否配对，布尔运算符请用空格/AND/OR/NOT 或 & | !，排除词用 -词，正则模式请确认语法合法。",
        ),
        SearchError::Storage(ae) => StructuredError::new(
            "DB_ERROR",
            format!("search storage error: {ae}"),
            "检查 SQLite 索引库路径是否存在且未损坏，可运行 `wispseek doctor --db <db>` 诊断。",
        ),
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn has_duplicate_copy_suffix(fname_stem: &str) -> bool {
    let trimmed = fname_stem.trim();
    // Matches trailing `(1)`, `(2)`, `（1）`, `（2）`
    if let Some(inner) = trimmed
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once('(').map(|(_, d)| d))
        .or_else(|| {
            trimmed
                .strip_suffix('）')
                .and_then(|s| s.rsplit_once('（').map(|(_, d)| d))
        })
    {
        if !inner.is_empty() && inner.len() <= 3 && inner.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    let low = trimmed.to_ascii_lowercase();
    low.ends_with(" copy")
        || low.ends_with("-copy")
        || low.ends_with("_copy")
        || low.contains(" - copy")
        || trimmed.contains("副本")
        || trimmed.ends_with("备份")
}

fn path_noise_penalty(path: &str) -> u32 {
    let low = path.replace('\\', "/").to_ascii_lowercase();
    let mut score = 0u32;
    let fname = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path);
    let fname_stem = Path::new(fname)
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or(fname);
    let fname_low = fname.to_ascii_lowercase();

    if fname_low.starts_with("~$")
        || fname_low.starts_with("~wrl")
        || fname_low.starts_with(".~lock.")
    {
        score += 20;
    }
    if low.contains("kingsoft/office6/backup") || low.contains("/office6/backup/") {
        score += 12;
    } else if low.contains("xwechat_files") || low.contains("wechat files") {
        score += 8;
    } else if low.contains("/backup/") || low.contains("/backups/") || low.contains("/cache/") {
        score += 5;
    }
    if has_duplicate_copy_suffix(fname_stem) {
        score += 6;
    }
    score
}

struct DedupGroup {
    primary: SearchHit,
    others: Vec<String>,
    raw_consumed: usize,
}

fn deduplicate_hits(store: &Store, hits: Vec<SearchHit>) -> (Vec<DedupGroup>, usize) {
    if hits.len() <= 1 {
        let out = hits
            .into_iter()
            .map(|h| DedupGroup {
                primary: h,
                others: Vec::new(),
                raw_consumed: 1,
            })
            .collect();
        return (out, 0);
    }

    // Step 1: Count size frequencies. Unique-size files need ZERO disk I/O.
    let mut size_counts: HashMap<u64, usize> = HashMap::with_capacity(hits.len());
    for h in &hits {
        *size_counts.entry(h.size).or_insert(0) += 1;
    }

    let candidate_ids: Vec<i64> = hits
        .iter()
        .filter(|h| size_counts.get(&h.size).copied().unwrap_or(0) > 1)
        .map(|h| h.id)
        .collect();
    let db_hashes = store.fast_hashes_for_ids(&candidate_ids);

    // Step 2: Bucket identical-content hits while preserving first-seen rank order.
    let mut key_to_idx: HashMap<String, usize> = HashMap::with_capacity(hits.len());
    let mut buckets: Vec<Vec<SearchHit>> = Vec::with_capacity(hits.len());

    for hit in hits {
        let key = if size_counts.get(&hit.size).copied().unwrap_or(0) <= 1
            || crate::scanner::is_cloud_placeholder_path(Path::new(&hit.path))
        {
            format!("uniq:{}", hit.id)
        } else {
            let is_archive_member = hit.path.contains("!/") || hit.path.contains("!\\");
            if is_archive_member {
                match store.read_file_text_by_path(&hit.path, 64 * 1024) {
                    Ok(txt) if !txt.is_empty() => {
                        format!("arc:{}:{:016x}", hit.size, fnv1a_64(txt.as_bytes()))
                    }
                    _ => format!("uniq:{}", hit.id),
                }
            } else if hit.size == 0 {
                if Path::new(&hit.path).exists() {
                    "empty:0".to_string()
                } else {
                    format!("uniq:{}", hit.id)
                }
            } else if let Some(fh) = db_hashes.get(&hit.id) {
                format!("file:{}:{fh}", hit.size)
            } else if let Some(fp) = compute_content_fingerprint(Path::new(&hit.path)) {
                format!("file:{}:{fp}", hit.size)
            } else {
                format!("uniq:{}", hit.id)
            }
        };

        if let Some(&idx) = key_to_idx.get(&key) {
            buckets[idx].push(hit);
        } else {
            let idx = buckets.len();
            key_to_idx.insert(key, idx);
            buckets.push(vec![hit]);
        }
    }

    // Step 3: Pick cleanest primary copy per bucket.
    let mut folded = 0usize;
    let mut groups = Vec::with_capacity(buckets.len());
    for mut members in buckets {
        let raw_consumed = members.len();
        if raw_consumed == 1 {
            groups.push(DedupGroup {
                primary: members.pop().unwrap(),
                others: Vec::new(),
                raw_consumed: 1,
            });
            continue;
        }
        folded += raw_consumed - 1;
        // Prefer: non-cache/non-backup path -> newest mtime -> shortest path -> best original score.
        let mut best_i = 0usize;
        for i in 1..members.len() {
            let a = &members[i];
            let b = &members[best_i];
            let a_key = (
                path_noise_penalty(&a.path),
                std::cmp::Reverse(a.mtime.to_bits()),
                a.path.len(),
            );
            let b_key = (
                path_noise_penalty(&b.path),
                std::cmp::Reverse(b.mtime.to_bits()),
                b.path.len(),
            );
            // Note: for positive f64 timestamps, to_bits() preserves numeric order cleanly.
            if a_key < b_key {
                best_i = i;
            }
        }
        let primary = members.remove(best_i);
        members.sort_by(|a, b| {
            path_noise_penalty(&a.path)
                .cmp(&path_noise_penalty(&b.path))
                .then_with(|| a.path.len().cmp(&b.path.len()))
                .then_with(|| a.path.cmp(&b.path))
        });
        let others = members.into_iter().map(|m| m.path).collect();
        groups.push(DedupGroup {
            primary,
            others,
            raw_consumed,
        });
    }

    (groups, folded)
}

fn highlight_terms_for_query(query: &str, regex_mode: bool) -> Vec<String> {
    if regex_mode {
        return Vec::new();
    }
    let mods = extract_inline_modifiers(query);
    if mods.residual_query.trim().is_empty() {
        return Vec::new();
    }
    compile_query(&mods.residual_query)
        .map(|c| c.highlight_terms)
        .unwrap_or_default()
}

/// Executes a token-budgeted, optionally deduplicated, freshness-annotated search.
/// Shared by MCP `wispseek_search`, `wispseek_search_batch`, and CLI `wispseek search --json`.
pub fn execute_agent_search(
    store: &Store,
    query: &str,
    filter: &SearchFilter,
    opts: &AgentSearchOptions,
) -> Result<AgentSearchResponse, SearchError> {
    let eff_limit = opts.limit.clamp(1, 200);
    let fetch_limit = if opts.dedup {
        eff_limit.saturating_mul(4).clamp(eff_limit, 200)
    } else {
        eff_limit
    };

    let mut fast_filter = filter.clone();
    // Defer heavy disk snippet extraction until AFTER deduplication and token budget checks.
    fast_filter.skip_heavy_snippets = true;

    let raw_res = store.search_filtered(query, fetch_limit, opts.offset, &fast_filter)?;
    let (index_updated_at, stale_seconds) = store.index_freshness();
    let fetched_raw_len = raw_res.hits.len();

    if raw_res.total == 0 || raw_res.hits.is_empty() {
        let indexed_count = store.status().map(|s| s.indexed).unwrap_or(0);
        let did_you_mean = if raw_res.total == 0 {
            store.suggest_typo_correction(query, filter)
        } else {
            None
        };
        let mut base_hint = build_zero_hit_hint(
            query,
            filter,
            indexed_count,
            index_updated_at,
            stale_seconds,
        );
        if let Some(ref sug) = did_you_mean {
            base_hint = format!("你是不是想搜「{sug}」？（零命中拼写建议）{base_hint}");
        }
        let hint = Some(base_hint);
        let est = 64 + hint.as_deref().map(estimate_tokens).unwrap_or(0);
        return Ok(AgentSearchResponse {
            total: raw_res.total,
            returned: 0,
            offset: opts.offset,
            truncated: false,
            next_offset: None,
            dedup_folded: 0,
            estimated_tokens: est,
            index_updated_at,
            stale_seconds,
            hint,
            did_you_mean,
            hits: Vec::new(),
        });
    }

    let hl_terms = highlight_terms_for_query(query, filter.regex_mode);
    let (groups, total_dedup_folded) = if opts.dedup {
        deduplicate_hits(store, raw_res.hits)
    } else {
        let gs = raw_res
            .hits
            .into_iter()
            .map(|h| DedupGroup {
                primary: h,
                others: Vec::new(),
                raw_consumed: 1,
            })
            .collect();
        (gs, 0)
    };

    let total_groups = groups.len();
    let envelope_tokens = 72usize;
    let mut used_tokens = envelope_tokens;
    let mut out_hits: Vec<AgentSearchHit> = Vec::with_capacity(eff_limit.min(total_groups));
    let mut stopped_by_budget = false;
    let mut consumed_raw = 0usize;
    let mut returned_folded = 0usize;

    for group in groups {
        if out_hits.len() >= eff_limit {
            break;
        }
        let primary = group.primary;
        let raw_snippet = if !primary.snippet.is_empty() || filter.name_only {
            truncate_chars_clean(&primary.snippet, opts.snippet_chars)
        } else {
            store.snippet_for_path(Path::new(&primary.path), &hl_terms, opts.snippet_chars)
        };

        let copies_count = 1 + group.others.len();
        let (copies, other_paths, other_paths_omitted) = if copies_count > 1 {
            let shown: Vec<String> = group
                .others
                .iter()
                .take(opts.max_other_paths)
                .cloned()
                .collect();
            let omitted = group.others.len().saturating_sub(shown.len());
            (
                Some(copies_count),
                if shown.is_empty() { None } else { Some(shown) },
                if omitted > 0 { Some(omitted) } else { None },
            )
        } else {
            (None, None, None)
        };

        let mut candidate = AgentSearchHit {
            id: primary.id,
            path: primary.path,
            size: primary.size,
            mtime: primary.mtime,
            score: primary.score,
            snippet: raw_snippet,
            width: primary.width,
            height: primary.height,
            taken_at: primary.taken_at,
            copies,
            other_paths,
            other_paths_omitted,
        };

        let mut hit_tokens = serde_json::to_string(&candidate)
            .map(|s| estimate_tokens(&s))
            .unwrap_or(64);

        if let Some(budget) = opts.max_tokens {
            if !out_hits.is_empty() && used_tokens.saturating_add(hit_tokens) > budget {
                stopped_by_budget = true;
                break;
            }
            // Even for the very first hit, trim snippet if it would grossly exceed a tight budget.
            if out_hits.is_empty() && used_tokens.saturating_add(hit_tokens) > budget {
                let avail_chars = budget.saturating_sub(used_tokens).saturating_mul(2).min(80);
                candidate.snippet = truncate_chars_clean(&candidate.snippet, avail_chars);
                hit_tokens = serde_json::to_string(&candidate)
                    .map(|s| estimate_tokens(&s))
                    .unwrap_or(hit_tokens);
                if total_groups > 1 || opts.offset + group.raw_consumed < raw_res.total {
                    stopped_by_budget = true;
                }
            }
        }

        used_tokens = used_tokens.saturating_add(hit_tokens);
        consumed_raw += group.raw_consumed;
        returned_folded += group.others.len();
        out_hits.push(candidate);
    }

    let more_groups_in_window = out_hits.len() < total_groups;
    let more_pages_in_db = opts.offset.saturating_add(fetched_raw_len) < raw_res.total;
    let truncated = stopped_by_budget || more_groups_in_window || more_pages_in_db;
    let next_offset = if truncated {
        let next = opts.offset.saturating_add(consumed_raw.max(out_hits.len()));
        if next < raw_res.total {
            Some(next)
        } else {
            None
        }
    } else {
        None
    };

    Ok(AgentSearchResponse {
        total: raw_res.total,
        returned: out_hits.len(),
        offset: opts.offset,
        truncated,
        next_offset,
        dedup_folded: if opts.dedup {
            returned_folded.max(if !truncated { total_dedup_folded } else { 0 })
        } else {
            0
        },
        estimated_tokens: used_tokens,
        index_updated_at,
        stale_seconds,
        hint: None,
        did_you_mean: None,
        hits: out_hits,
    })
}

/// Executes multiple search queries in one batch (parallel WAL read connections when file-backed),
/// sharing a total token budget across all queries.
pub fn execute_agent_search_batch(
    store: &Store,
    queries: &[BatchQuerySpec],
    total_max_tokens: Option<usize>,
    snippet_chars: usize,
    dedup: bool,
    max_other_paths: usize,
) -> AgentBatchSearchResponse {
    let (index_updated_at, stale_seconds) = store.index_freshness();
    if queries.is_empty() {
        return AgentBatchSearchResponse {
            query_count: 0,
            total_returned: 0,
            truncated: false,
            estimated_tokens: 40,
            index_updated_at,
            stale_seconds,
            results: Vec::new(),
        };
    }

    let n = queries.len();
    let per_query_budget = total_max_tokens.map(|b| {
        let body = b.saturating_sub(64);
        let fair = body / n;
        if body >= n.saturating_mul(200) {
            fair.max(200)
        } else {
            fair.max(64).min(body.max(1))
        }
    });

    let db_path = store.db_path_str();
    let can_parallel = n > 1 && !db_path.is_empty() && db_path != ":memory:";

    let mut results: Vec<AgentBatchItem> = if can_parallel {
        let worker_count = n.min(4);
        let chunk_size = n.div_ceil(worker_count);
        let mut collected: Vec<(usize, AgentBatchItem)> = Vec::with_capacity(n);

        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for (chunk_idx, chunk) in queries.chunks(chunk_size).enumerate() {
                let start_idx = chunk_idx * chunk_size;
                let db_str = db_path.to_string();
                handles.push(s.spawn(move || {
                    let opened = Store::open_readonly(&db_str);
                    let mut local = Vec::with_capacity(chunk.len());
                    for (j, spec) in chunk.iter().enumerate() {
                        let opts = AgentSearchOptions {
                            limit: spec.limit,
                            offset: 0,
                            max_tokens: per_query_budget,
                            snippet_chars,
                            dedup,
                            max_other_paths,
                        };
                        let item = match &opened {
                            Ok(reader) => {
                                match execute_agent_search(reader, &spec.query, &spec.filter, &opts)
                                {
                                    Ok(res) => AgentBatchItem {
                                        query: spec.query.clone(),
                                        result: Some(res),
                                        error: None,
                                    },
                                    Err(err) => AgentBatchItem {
                                        query: spec.query.clone(),
                                        result: None,
                                        error: Some(structured_search_error(&err)),
                                    },
                                }
                            }
                            Err(err) => AgentBatchItem {
                                query: spec.query.clone(),
                                result: None,
                                error: Some(StructuredError::new(
                                    "DB_ERROR",
                                    format!("failed to open reader connection: {err}"),
                                    "确认索引库路径存在且未被独占锁定。",
                                )),
                            },
                        };
                        local.push((start_idx + j, item));
                    }
                    local
                }));
            }
            for h in handles {
                if let Ok(part) = h.join() {
                    collected.extend(part);
                }
            }
        });
        collected.sort_by_key(|(idx, _)| *idx);
        collected.into_iter().map(|(_, item)| item).collect()
    } else {
        queries
            .iter()
            .map(|spec| {
                let opts = AgentSearchOptions {
                    limit: spec.limit,
                    offset: 0,
                    max_tokens: per_query_budget,
                    snippet_chars,
                    dedup,
                    max_other_paths,
                };
                match execute_agent_search(store, &spec.query, &spec.filter, &opts) {
                    Ok(res) => AgentBatchItem {
                        query: spec.query.clone(),
                        result: Some(res),
                        error: None,
                    },
                    Err(err) => AgentBatchItem {
                        query: spec.query.clone(),
                        result: None,
                        error: Some(structured_search_error(&err)),
                    },
                }
            })
            .collect()
    };

    // Enforce strict global `total_max_tokens` budget across all batch items without breaking
    // per-query error isolation or dropping the primary hit of any matching query.
    if let Some(budget) = total_max_tokens {
        let calc_item_tokens = |item: &AgentBatchItem| -> usize {
            match &item.result {
                Some(res) => {
                    let hits_tok: usize = res
                        .hits
                        .iter()
                        .map(|h| {
                            serde_json::to_string(h)
                                .map(|s| estimate_tokens(&s))
                                .unwrap_or(64)
                        })
                        .sum();
                    24 + hits_tok
                }
                None => 40,
            }
        };

        let mut cur_total: usize = 64 + results.iter().map(calc_item_tokens).sum::<usize>();

        // Pass 1: Round-robin trim trailing hits from queries that have > 1 hit.
        while cur_total > budget {
            let mut trimmed_any = false;
            for item in results.iter_mut().rev() {
                if cur_total <= budget {
                    break;
                }
                let before = calc_item_tokens(item);
                if let Some(ref mut res) = item.result {
                    if res.hits.len() > 1 {
                        res.hits.pop();
                        res.returned = res.hits.len();
                        res.truncated = true;
                        if res.next_offset.is_none() && res.returned < res.total {
                            res.next_offset = Some(res.offset.saturating_add(res.returned));
                        }
                        trimmed_any = true;
                    }
                }
                let after = calc_item_tokens(item);
                cur_total = cur_total.saturating_sub(before.saturating_sub(after));
            }
            if !trimmed_any {
                break;
            }
        }

        // Pass 2: If still over budget with <= 1 hit per query, trim `other_paths` and shorten snippets.
        if cur_total > budget {
            for item in &mut results {
                if cur_total <= budget {
                    break;
                }
                let before = calc_item_tokens(item);
                if let Some(ref mut res) = item.result {
                    for hit in &mut res.hits {
                        if let Some(others) = hit.other_paths.take() {
                            let prev_omitted = hit.other_paths_omitted.unwrap_or(0);
                            hit.other_paths_omitted = Some(prev_omitted + others.len());
                            res.truncated = true;
                        }
                        if hit.snippet.chars().count() > 36 {
                            hit.snippet = truncate_chars_clean(&hit.snippet, 36);
                            res.truncated = true;
                        }
                    }
                }
                let after = calc_item_tokens(item);
                cur_total = cur_total.saturating_sub(before.saturating_sub(after));
            }
        }

        // Pass 3: Final ultra-tight snippet trim if budget is still exceeded.
        if cur_total > budget {
            for item in &mut results {
                if cur_total <= budget {
                    break;
                }
                let before = calc_item_tokens(item);
                if let Some(ref mut res) = item.result {
                    for hit in &mut res.hits {
                        if !hit.snippet.is_empty() {
                            hit.snippet.clear();
                            res.truncated = true;
                        }
                    }
                }
                let after = calc_item_tokens(item);
                cur_total = cur_total.saturating_sub(before.saturating_sub(after));
            }
        }

        // Recompute each item's `estimated_tokens` after trimming.
        for item in &mut results {
            let tok = calc_item_tokens(item);
            if let Some(ref mut res) = item.result {
                res.estimated_tokens = tok;
            }
        }
    }

    let total_returned: usize = results
        .iter()
        .filter_map(|r| r.result.as_ref().map(|res| res.returned))
        .sum();
    let truncated = results
        .iter()
        .any(|r| r.result.as_ref().is_some_and(|res| res.truncated));
    let estimated_tokens: usize = 64
        + results
            .iter()
            .map(|r| {
                r.result
                    .as_ref()
                    .map(|res| res.estimated_tokens)
                    .unwrap_or(40)
            })
            .sum::<usize>();

    AgentBatchSearchResponse {
        query_count: results.len(),
        total_returned,
        truncated,
        estimated_tokens,
        index_updated_at,
        stale_seconds,
        results,
    }
}

/// Maximum bytes accepted in a single stdio JSON-RPC line (2 MiB) to guard against OOM DoS.
const MAX_MCP_LINE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum query string length accepted by MCP search tools.
const MAX_MCP_QUERY_CHARS: usize = 2048;

/// Runs the MCP JSON-RPC 2.0 server loop reading newline-delimited requests from `reader`
/// and writing responses to `writer`.
pub fn serve_stdio<R: BufRead, W: Write>(
    store: &Store,
    mut reader: R,
    mut writer: W,
) -> io::Result<()> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = {
            let mut limited = io::Read::take(&mut reader, (MAX_MCP_LINE_BYTES + 1) as u64);
            limited.read_until(b'\n', &mut buf)?
        };
        if n == 0 {
            break;
        }
        if buf.len() > MAX_MCP_LINE_BYTES {
            // Drain the remainder of the oversized line cleanly before continuing.
            if !buf.ends_with(b"\n") {
                let mut sink = Vec::new();
                let _ = reader.read_until(b'\n', &mut sink);
            }
            let resp = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "request line exceeds 2 MiB limit" }
            });
            writeln!(writer, "{resp}")?;
            writer.flush()?;
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {err}") }
                });
                writeln!(writer, "{resp}")?;
                writer.flush()?;
                continue;
            }
        };

        if let Some(resp) = handle_jsonrpc_message(store, &req) {
            writeln!(writer, "{resp}")?;
            writer.flush()?;
        }
    }
    Ok(())
}

/// Runs the MCP server connected to the current process's stdin/stdout.
pub fn run_mcp_process(db_path: &Path) -> i32 {
    let store = match Store::open(db_path) {
        Ok(s) => s,
        Err(err) => {
            let _ = writeln!(io::stderr(), "wispseek mcp: failed to open db: {err}");
            return 2;
        }
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    let reader = BufReader::new(stdin.lock());
    let writer = stdout.lock();
    if let Err(err) = serve_stdio(&store, reader, writer) {
        let _ = writeln!(io::stderr(), "wispseek mcp: io error: {err}");
        return 2;
    }
    0
}

/// Processes a single JSON-RPC 2.0 MCP message and returns an optional response payload
/// (`None` for notifications that carry no `id`).
pub fn handle_jsonrpc_message(store: &Store, req: &Value) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    // Notifications without `id` expect no response.
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id_val = id.unwrap_or(Value::Null);

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "wispseek",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        })),
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {}
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {
                "tools": tool_definitions()
            }
        })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = dispatch_tool(store, name, &args);
            Some(json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": result
            }))
        }
        other => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": {
                "code": -32601,
                "message": format!("method not found: {other}")
            }
        })),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "wispseek_search",
            "description": "Read-only full-text local document search across PDF, Office/WPS, OFD, XMind, archives, images (OCR), notebooks, and code. Includes token budget control (max_tokens/snippet_chars), content-hash duplicate folding (copies + other_paths), index freshness (index_updated_at/stale_seconds), and actionable zero-hit hints.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query (keywords, AND/OR/NOT, -exclude, phrases, wildcards *, inline modifiers ext:/path:/size:/mtime:, or regex)." },
                    "ext": { "type": "string", "description": "Optional exact extension filter, e.g. '.pdf' or 'docx'." },
                    "path_contains": { "type": "string", "description": "Optional case-insensitive path substring filter." },
                    "name_only": { "type": "boolean", "description": "Search filenames (including Chinese Pinyin) only." },
                    "regex": { "type": "boolean", "description": "Treat query as a regular expression." },
                    "semantic": { "type": "boolean", "description": "Optional local loopback Ollama/llama.cpp RRF semantic reranking (if configured)." },
                    "sort": { "type": "string", "enum": ["relevance", "mtime", "size", "name"], "description": "Sort order." },
                    "limit": { "type": "integer", "description": "Maximum hits to return (1..200, default 20)." },
                    "offset": { "type": "integer", "description": "Zero-based pagination offset (default 0). Use next_offset from truncated responses to page forward." },
                    "max_tokens": { "type": "integer", "description": "Approximate token budget for the response (200..32000, default 3000). Sets truncated=true when exceeded." },
                    "snippet_chars": { "type": "integer", "description": "Maximum characters per hit snippet (40..2000, default 160)." },
                    "dedup": { "type": "boolean", "description": "Fold identical file copies by content hash into primary hit + copies + other_paths (default true)." },
                    "max_other_paths": { "type": "integer", "description": "Max duplicate paths shown per folded hit (0..50, default 5)." }
                },
                "required": ["query"]
            }
        },
        {
            "name": "wispseek_search_batch",
            "description": "Execute up to 20 read-only local search queries in parallel in a single round-trip, sharing a combined token budget with content-hash dedup and index freshness metadata.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "queries": {
                        "type": "array",
                        "description": "Array of 1..20 query strings or query objects ({query, ext?, path_contains?, name_only?, regex?, sort?, limit?}).",
                        "items": {
                            "oneOf": [
                                { "type": "string" },
                                {
                                    "type": "object",
                                    "properties": {
                                        "query": { "type": "string" },
                                        "ext": { "type": "string" },
                                        "path_contains": { "type": "string" },
                                        "name_only": { "type": "boolean" },
                                        "regex": { "type": "boolean" },
                                        "sort": { "type": "string", "enum": ["relevance", "mtime", "size", "name"] },
                                        "limit": { "type": "integer" }
                                    },
                                    "required": ["query"]
                                }
                            ]
                        }
                    },
                    "ext": { "type": "string", "description": "Default extension filter applied to queries that do not specify one." },
                    "path_contains": { "type": "string", "description": "Default path substring filter." },
                    "name_only": { "type": "boolean", "description": "Default filename-only flag." },
                    "sort": { "type": "string", "enum": ["relevance", "mtime", "size", "name"], "description": "Default sort order." },
                    "limit": { "type": "integer", "description": "Default max hits per query (1..50, default 10)." },
                    "max_tokens": { "type": "integer", "description": "Total approximate token budget shared across all queries (400..64000, default 6000)." },
                    "snippet_chars": { "type": "integer", "description": "Max characters per snippet (40..1000, default 140)." },
                    "dedup": { "type": "boolean", "description": "Fold identical copies per query (default true)." },
                    "max_other_paths": { "type": "integer", "description": "Max duplicate paths shown per folded hit (0..20, default 3)." }
                },
                "required": ["queries"]
            }
        },
        {
            "name": "wispseek_read_excerpt",
            "description": "Reads extracted plain text from a local file (including Office, PDF, OFD, archives, notebooks, and text files) with character offset/limit slicing and Secret Firewall protection.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute file path (or archive virtual path like foo.zip!/bar.txt)." },
                    "offset_chars": { "type": "integer", "description": "Character offset to start reading from (default 0)." },
                    "max_chars": { "type": "integer", "description": "Maximum characters to return (default 4000, max 32000)." }
                },
                "required": ["path"]
            }
        },
        {
            "name": "wispseek_recent_files",
            "description": "Lists recently modified indexed documents as a local work timeline.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "description": "Maximum files to return (1..200, default 20)." },
                    "ext": { "type": "string", "description": "Optional extension filter (e.g. '.pdf')." }
                }
            }
        },
        {
            "name": "wispseek_index_status",
            "description": "Returns WispSeek index statistics, configured roots, index freshness (index_updated_at/stale_seconds), power state, and tokenizer version.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "wispseek_issue_files",
            "description": "Lists skipped or failed files with categorized error_breakdown/skipped_breakdown counts and optional error_kind filter.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "description": "Maximum issue entries to return (1..500, default 50)." },
                    "error_kind": { "type": "string", "description": "Optional exact error_kind filter (e.g. parse, encrypted, io, ocr_disabled, empty_file, lock_file, unsupported)." }
                }
            }
        },
        {
            "name": "wispseek_watch_changes",
            "description": "Resumable read-only file-change subscription stream backed by monotonic cursor (<mtime_ms>:<id>). Pass next_cursor from the previous call to resume seamlessly after reconnects without missing changes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "since_cursor": { "type": "string", "description": "Optional opaque cursor '<mtime_ms>:<id>' returned by a previous call (omit to start from beginning)." },
                    "limit": { "type": "integer", "description": "Maximum change events per call (1..500, default 50)." },
                    "ext": { "type": "string", "description": "Optional extension filter (e.g. '.docx')." },
                    "path_contains": { "type": "string", "description": "Optional case-insensitive path substring filter." }
                }
            }
        }
    ])
}

fn tool_ok(payload: Value) -> Value {
    // Compact JSON saves ~25-30% LLM tokens compared to pretty-printed JSON.
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| payload.to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    })
}

fn tool_err_structured(err: StructuredError) -> Value {
    let text = serde_json::to_string(&err.to_json_value())
        .unwrap_or_else(|_| format!("{{\"error\":{{\"code\":\"{}\"}}}}", err.code));
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": true
    })
}

fn filter_from_args(args: &Value, fallback: Option<&SearchFilter>) -> SearchFilter {
    let base = fallback.cloned().unwrap_or_default();
    SearchFilter {
        ext: args
            .get("ext")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or(base.ext),
        path_contains: args
            .get("path_contains")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or(base.path_contains),
        name_only: args
            .get("name_only")
            .and_then(Value::as_bool)
            .unwrap_or(base.name_only),
        regex_mode: args
            .get("regex")
            .and_then(Value::as_bool)
            .unwrap_or(base.regex_mode),
        semantic_rerank: args
            .get("semantic")
            .and_then(Value::as_bool)
            .unwrap_or(base.semantic_rerank),
        sort_by: args
            .get("sort")
            .and_then(Value::as_str)
            .map(SortOrder::from_label)
            .unwrap_or(base.sort_by),
        ..base
    }
}

fn dispatch_tool(store: &Store, name: &str, args: &Value) -> Value {
    match name {
        "wispseek_search" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            if query.trim().is_empty() {
                return tool_err_structured(StructuredError::new(
                    "INVALID_ARGUMENT",
                    "missing or empty 'query' argument",
                    "请传入非空搜索关键词（如 {\"query\":\"年度预算\"}），或用 wispseek_recent_files 浏览近期文档。",
                ));
            }
            if query.chars().count() > MAX_MCP_QUERY_CHARS {
                return tool_err_structured(StructuredError::new(
                    "INVALID_ARGUMENT",
                    format!("query exceeds maximum length ({MAX_MCP_QUERY_CHARS} chars)"),
                    "请将查询缩短至 2048 字符以内，拆分为核心短词检索。",
                ));
            }
            let opts = AgentSearchOptions {
                limit: args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|v| (v as usize).clamp(1, 200))
                    .unwrap_or(20),
                offset: args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize,
                max_tokens: Some(
                    args.get("max_tokens")
                        .and_then(Value::as_u64)
                        .map(|v| (v as usize).clamp(200, 32_000))
                        .unwrap_or(DEFAULT_SEARCH_MAX_TOKENS),
                ),
                snippet_chars: args
                    .get("snippet_chars")
                    .and_then(Value::as_u64)
                    .map(|v| (v as usize).clamp(40, 2_000))
                    .unwrap_or(DEFAULT_SNIPPET_CHARS),
                dedup: args.get("dedup").and_then(Value::as_bool).unwrap_or(true),
                max_other_paths: args
                    .get("max_other_paths")
                    .and_then(Value::as_u64)
                    .map(|v| (v as usize).min(50))
                    .unwrap_or(DEFAULT_MAX_OTHER_PATHS),
            };
            let filter = filter_from_args(args, None);
            match execute_agent_search(store, query, &filter, &opts) {
                Ok(res) => tool_ok(json!(res)),
                Err(err) => tool_err_structured(structured_search_error(&err)),
            }
        }
        "wispseek_search_batch" => {
            let Some(raw_queries) = args.get("queries").and_then(Value::as_array) else {
                return tool_err_structured(StructuredError::new(
                    "INVALID_ARGUMENT",
                    "missing required array argument 'queries'",
                    "请传入字符串或对象数组，例如 {\"queries\":[\"预算\",\"合同\"]}（最多 20 条）。",
                ));
            };
            if raw_queries.is_empty() {
                return tool_err_structured(StructuredError::new(
                    "INVALID_ARGUMENT",
                    "'queries' array must not be empty",
                    "至少提供 1 条查询关键词。",
                ));
            }
            if raw_queries.len() > MAX_BATCH_QUERIES {
                return tool_err_structured(StructuredError::new(
                    "INVALID_ARGUMENT",
                    format!(
                        "too many queries in batch ({} > max {MAX_BATCH_QUERIES})",
                        raw_queries.len()
                    ),
                    format!("请将批量查询拆分为每批不超过 {MAX_BATCH_QUERIES} 条。"),
                ));
            }

            let default_filter = filter_from_args(args, None);
            let default_limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 50))
                .unwrap_or(10);
            let total_max_tokens = args
                .get("max_tokens")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(400, 64_000))
                .unwrap_or(DEFAULT_BATCH_MAX_TOKENS);
            let snippet_chars = args
                .get("snippet_chars")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(40, 1_000))
                .unwrap_or(140);
            let dedup = args.get("dedup").and_then(Value::as_bool).unwrap_or(true);
            let max_other_paths = args
                .get("max_other_paths")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).min(20))
                .unwrap_or(3);

            let mut specs = Vec::with_capacity(raw_queries.len());
            for (idx, item) in raw_queries.iter().enumerate() {
                if let Some(q) = item.as_str() {
                    specs.push(BatchQuerySpec {
                        query: q.to_string(),
                        filter: default_filter.clone(),
                        limit: default_limit,
                    });
                } else if let Some(obj) = item.as_object() {
                    let Some(q) = obj.get("query").and_then(Value::as_str) else {
                        return tool_err_structured(StructuredError::new(
                            "INVALID_ARGUMENT",
                            format!("queries[{idx}] object is missing string field 'query'"),
                            "批量查询的每一项应为字符串或包含 \"query\" 字段的对象。",
                        ));
                    };
                    let item_limit = obj
                        .get("limit")
                        .and_then(Value::as_u64)
                        .map(|v| (v as usize).clamp(1, 50))
                        .unwrap_or(default_limit);
                    specs.push(BatchQuerySpec {
                        query: q.to_string(),
                        filter: filter_from_args(item, Some(&default_filter)),
                        limit: item_limit,
                    });
                } else {
                    return tool_err_structured(StructuredError::new(
                        "INVALID_ARGUMENT",
                        format!("queries[{idx}] must be a string or object"),
                        "批量查询的每一项应为字符串或包含 \"query\" 字段的对象。",
                    ));
                }
            }

            let resp = execute_agent_search_batch(
                store,
                &specs,
                Some(total_max_tokens),
                snippet_chars,
                dedup,
                max_other_paths,
            );
            tool_ok(json!(resp))
        }
        "wispseek_read_excerpt" => {
            let Some(path) = args.get("path").and_then(Value::as_str) else {
                return tool_err_structured(StructuredError::new(
                    "INVALID_ARGUMENT",
                    "missing required argument 'path'",
                    "请传入 wispseek_search 返回的文件绝对路径（或压缩包虚拟路径 foo.zip!/bar.txt）。",
                ));
            };
            if path.trim().is_empty() || path.contains('\0') {
                return tool_err_structured(StructuredError::new(
                    "INVALID_ARGUMENT",
                    "invalid 'path' argument (empty or contains NUL byte)",
                    "请传入合法的文件绝对路径。",
                ));
            }
            let secret_hit = if let Some((arc, inner)) = path.split_once("!/") {
                if crate::subproc::sanitize_archive_entry_path(inner).is_none() {
                    return tool_err_structured(StructuredError::new(
                        "INVALID_ARGUMENT",
                        "blocked unsafe archive member path traversal",
                        "压缩包内成员路径不允许包含 ..、驱动器前缀或绝对路径。",
                    ));
                }
                crate::secrets::sensitive_path_reason(Path::new(arc))
                    .or_else(|| crate::secrets::sensitive_path_reason(Path::new(inner)))
            } else {
                crate::secrets::sensitive_path_reason(Path::new(path))
            };
            if let Some(reason) = secret_hit {
                return tool_err_structured(StructuredError::new(
                    "SECRET_BLOCKED",
                    format!(
                        "blocked by Secret Firewall ({reason}): refusing to expose credential file to MCP client"
                    ),
                    "敏感凭据/密钥文件受本地安全防火墙保护，不可经由 MCP 读取。",
                ));
            }
            if crate::scanner::is_cloud_placeholder_path(Path::new(path)) {
                return tool_err_structured(StructuredError::new(
                    "CLOUD_PLACEHOLDER",
                    format!(
                        "cloud-only placeholder file protected from automatic download: {path}"
                    ),
                    "该文件为云端按需占位符（OneDrive/坚果云/WPS云盘等），为避免静默拉取下载已拦截正文读取；如需读取，请先在本地资源管理器中将其下载脱机可用。",
                ));
            }
            let offset_chars = args
                .get("offset_chars")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let max_chars = args
                .get("max_chars")
                .and_then(Value::as_u64)
                .unwrap_or(4000)
                .clamp(100, 32_000) as usize;
            match store.read_file_text_by_path(path, 512 * 1024) {
                Ok(text) => {
                    let (sanitized, redacted_count) = crate::secrets::redact_secrets(&text);
                    let total_chars = sanitized.chars().count();
                    let slice: String = sanitized
                        .chars()
                        .skip(offset_chars)
                        .take(max_chars)
                        .collect();
                    let returned_chars = slice.chars().count();
                    let truncated = offset_chars.saturating_add(returned_chars) < total_chars;
                    tool_ok(json!({
                        "path": path,
                        "total_chars": total_chars,
                        "offset_chars": offset_chars,
                        "returned_chars": returned_chars,
                        "truncated": truncated,
                        "redacted_secrets": redacted_count,
                        "text": slice
                    }))
                }
                Err(err) => tool_err_structured(StructuredError::new(
                    "READ_FAILED",
                    format!("read excerpt failed: {err}"),
                    "确认文件仍存在于磁盘且未被加密或独占锁定；若文件已移动/删除，请先执行 `wispseek index` 更新索引。",
                )),
            }
        }
        "wispseek_recent_files" => {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 200))
                .unwrap_or(20);
            let ext = args.get("ext").and_then(Value::as_str);
            let (index_updated_at, stale_seconds) = store.index_freshness();
            match store.recent_files(limit, ext) {
                Ok(files) => tool_ok(json!({
                    "count": files.len(),
                    "index_updated_at": index_updated_at,
                    "stale_seconds": stale_seconds,
                    "files": files
                })),
                Err(err) => tool_err_structured(StructuredError::new(
                    "DB_ERROR",
                    format!("recent files failed: {err}"),
                    "检查 SQLite 索引库是否可读，可运行 `wispseek doctor` 排查。",
                )),
            }
        }
        "wispseek_index_status" => match store.status() {
            Ok(st) => tool_ok(json!(st)),
            Err(err) => tool_err_structured(StructuredError::new(
                "DB_ERROR",
                format!("status failed: {err}"),
                "检查 SQLite 索引库路径与权限，可运行 `wispseek doctor` 诊断。",
            )),
        },
        "wispseek_issue_files" => {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 500))
                .unwrap_or(50);
            let error_kind = args.get("error_kind").and_then(Value::as_str);
            let status_opt = store.status().ok();
            match store.list_issue_files_filtered(limit, error_kind) {
                Ok(items) => {
                    let total_errors = status_opt.as_ref().map(|s| s.errors).unwrap_or(0);
                    let total_skipped = status_opt.as_ref().map(|s| s.skipped).unwrap_or(0);
                    let error_breakdown = status_opt
                        .as_ref()
                        .map(|s| json!(s.error_breakdown))
                        .unwrap_or_else(|| json!({}));
                    let skipped_breakdown = status_opt
                        .as_ref()
                        .map(|s| json!(s.skipped_breakdown))
                        .unwrap_or_else(|| json!({}));
                    let mut payload = json!({
                        "count": items.len(),
                        "total_errors": total_errors,
                        "total_skipped": total_skipped,
                        "error_breakdown": error_breakdown,
                        "skipped_breakdown": skipped_breakdown,
                        "items": items
                    });
                    if let Some(kind) = error_kind.filter(|s| !s.trim().is_empty()) {
                        payload["filter_error_kind"] = json!(kind);
                    }
                    tool_ok(payload)
                }
                Err(err) => tool_err_structured(StructuredError::new(
                    "DB_ERROR",
                    format!("issue files failed: {err}"),
                    "检查 SQLite 索引库是否可读，可运行 `wispseek doctor` 诊断。",
                )),
            }
        }
        "wispseek_watch_changes" => {
            let since_cursor = args.get("since_cursor").and_then(Value::as_str);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 500))
                .unwrap_or(50);
            let ext = args.get("ext").and_then(Value::as_str);
            let path_contains = args.get("path_contains").and_then(Value::as_str);
            match crate::events::poll_db_changes_since(
                store,
                since_cursor,
                limit,
                ext,
                path_contains,
            ) {
                Ok(resp) => tool_ok(json!(resp)),
                Err(err) => tool_err_structured(StructuredError::new(
                    "BAD_CURSOR",
                    err.to_string(),
                    "请传入上一次 wispseek_watch_changes 返回的 next_cursor（格式 '<mtime_ms>:<id>'），或省略 since_cursor 从头读取。",
                )),
            }
        }
        other => tool_err_structured(StructuredError::new(
            "UNKNOWN_TOOL",
            format!("unknown tool: {other}"),
            "可用只读工具：wispseek_search、wispseek_search_batch、wispseek_read_excerpt、wispseek_recent_files、wispseek_index_status、wispseek_issue_files、wispseek_watch_changes。",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_tmp(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("wispseek-mcp-{tag}-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn mcp_stdio_handles_initialize_list_and_tool_calls() {
        let dir = make_tmp("basic");
        let root = dir.join("docs");
        fs::create_dir_all(&root).expect("mkdir");
        let file = root.join("2026财务报表.txt");
        fs::write(&file, "合同编号 HT-2026-009 审核通过").expect("write");

        let mut store = Store::open(dir.join("idx.db")).expect("open");
        store.add_root(&root).expect("add root");
        store.scan().expect("scan");

        let input = format!(
            "{}\n{}\n{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"wispseek_search","arguments":{"query":"cwbb"}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"wispseek_recent_files","arguments":{"limit":5}}}),
        );
        let mut out = Vec::new();
        serve_stdio(&store, io::Cursor::new(input.as_bytes()), &mut out).expect("serve");
        let out_str = String::from_utf8(out).expect("utf8");
        let lines: Vec<Value> = out_str
            .lines()
            .map(|l| serde_json::from_str(l).expect("valid json line"))
            .collect();
        // 4 responses (notification produces no response)
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "wispseek");
        assert_eq!(lines[1]["result"]["tools"].as_array().unwrap().len(), 7);
        let search_val: Value =
            serde_json::from_str(lines[2]["result"]["content"][0]["text"].as_str().unwrap())
                .expect("search json");
        assert_eq!(search_val["total"], 1);
        assert!(search_val["index_updated_at"].as_i64().unwrap_or(0) > 0);
        assert!(search_val["stale_seconds"].as_u64().is_some());
        assert!(search_val["hits"][0]["path"]
            .as_str()
            .unwrap()
            .contains("2026财务报表.txt"));

        let recent_txt = lines[3]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(recent_txt.contains("2026财务报表.txt"), "got: {recent_txt}");

        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_dedup_folds_identical_copies_and_respects_token_budget() {
        let dir = make_tmp("dedup-budget");
        let root = dir.join("docs");
        let sub_cache = root.join("backup");
        fs::create_dir_all(&sub_cache).expect("mkdir");

        // 8 identical copies of the same document across main + backup folders
        let body = "年度预算审批管理办法 2026年正式执行版本，适用于全集团预算编制与动态监控。";
        fs::write(root.join("预算办法.txt"), body).expect("main copy");
        for i in 1..=7 {
            fs::write(sub_cache.join(format!("预算办法_copy_{i}.txt")), body).expect("dup copy");
        }
        // Plus 4 distinct documents with longer content to exercise token budget truncation
        for i in 1..=4 {
            let long_body = format!(
                "专项预算报告第{i}号：{}",
                "关于年度预算调整和专项资金执行情况的详细说明与合规审核记录。".repeat(8)
            );
            fs::write(root.join(format!("专项报告_{i}.txt")), long_body).expect("distinct");
        }

        let mut store = Store::open(dir.join("idx.db")).expect("open");
        store.add_root(&root).expect("add root");
        store.scan().expect("scan");

        // 1) Dedup folds the 8 identical copies into 1 primary hit with copies=8 and capped other_paths=3
        let req_dedup = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "wispseek_search",
                "arguments": {
                    "query": "预算",
                    "limit": 10,
                    "max_tokens": 8000,
                    "snippet_chars": 120,
                    "dedup": true,
                    "max_other_paths": 3
                }
            }
        });
        let resp = handle_jsonrpc_message(&store, &req_dedup).unwrap();
        assert_eq!(resp["result"]["isError"], false);
        let payload: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["total"], 12);
        assert_eq!(payload["returned"], 5, "8 copies + 4 distinct -> 5 hits");
        assert_eq!(payload["dedup_folded"], 7);
        assert_eq!(payload["truncated"], false);
        let folded_hit = payload["hits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["copies"].as_u64() == Some(8))
            .expect("expected a hit with copies=8");
        assert!(
            folded_hit["path"]
                .as_str()
                .unwrap()
                .ends_with("预算办法.txt"),
            "primary should prefer non-backup path, got: {}",
            folded_hit["path"]
        );
        assert_eq!(folded_hit["other_paths"].as_array().unwrap().len(), 3);
        assert_eq!(folded_hit["other_paths_omitted"], 4);

        // 2) Tight token budget truncates cleanly with truncated=true and next_offset
        let req_tight = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "wispseek_search",
                "arguments": {
                    "query": "预算",
                    "limit": 20,
                    "max_tokens": 220,
                    "snippet_chars": 80,
                    "dedup": true
                }
            }
        });
        let tight_resp = handle_jsonrpc_message(&store, &req_tight).unwrap();
        let tight_val: Value =
            serde_json::from_str(tight_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(tight_val["truncated"], true);
        assert!(tight_val["returned"].as_u64().unwrap() < 5);
        assert!(tight_val["returned"].as_u64().unwrap() >= 1);
        assert!(tight_val["next_offset"].as_u64().is_some());

        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_batch_search_structured_errors_and_zero_hit_hint() {
        let dir = make_tmp("batch-err");
        let root = dir.join("docs");
        fs::create_dir_all(&root).expect("mkdir");
        fs::write(root.join("alpha.txt"), "港口安全生产专项整改报告").expect("a");
        fs::write(root.join("beta.txt"), "招投标采购合规制度办法").expect("b");

        let mut store = Store::open(dir.join("idx.db")).expect("open");
        store.add_root(&root).expect("add root");
        store.scan().expect("scan");

        // 1) Parallel batch query (including 2 hits + 1 zero-hit long sentence + 1 syntax error)
        let batch_req = json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/call",
            "params": {
                "name": "wispseek_search_batch",
                "arguments": {
                    "queries": [
                        "安全生产",
                        {"query": "招投标", "ext": ".txt"},
                        "这是一句非常长的完全不会完整命中的自然语言问句测试",
                        "(未闭合括号"
                    ],
                    "max_tokens": 2000
                }
            }
        });
        let batch_resp = handle_jsonrpc_message(&store, &batch_req).unwrap();
        assert_eq!(batch_resp["result"]["isError"], false);
        let bv: Value =
            serde_json::from_str(batch_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(bv["query_count"], 4);
        assert_eq!(bv["total_returned"], 2);
        assert!(bv["index_updated_at"].as_i64().unwrap_or(0) > 0);
        let results = bv["results"].as_array().unwrap();
        assert_eq!(results[0]["returned"], 1);
        assert_eq!(results[1]["returned"], 1);
        assert_eq!(results[2]["returned"], 0);
        assert!(
            results[2]["hint"].as_str().unwrap().contains("短词"),
            "expected zero-hit short-term hint, got: {:?}",
            results[2]["hint"]
        );
        assert_eq!(results[3]["error"]["code"], "BAD_QUERY");
        assert!(!results[3]["error"]["hint"].as_str().unwrap().is_empty());

        // 2) Structured error on bad single search
        let err_req = json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": {
                "name": "wispseek_search",
                "arguments": {"query": "(unclosed"}
            }
        });
        let err_resp = handle_jsonrpc_message(&store, &err_req).unwrap();
        assert_eq!(err_resp["result"]["isError"], true);
        let ev: Value =
            serde_json::from_str(err_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(ev["error"]["code"], "BAD_QUERY");
        assert!(ev["error"]["hint"].as_str().is_some());

        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }
}
