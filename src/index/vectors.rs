//! Persistent SQLite vector index (`doc_vectors`), Binary Quantization (BQ) two-stage
//! approximate search cache, and RRF hybrid fusion for [`Store`].

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rusqlite::{params, params_from_iter};

use super::{
    read_excerpt_for_embedding, SearchFilter, SearchHit, Store, VectorBuildProgress,
    VectorBuildStats, STATUS_OK,
};
use crate::errkind::{AppError, ErrorKind};
use crate::rerank::{
    dot_product_f32_bytes, embed_query, embed_texts_with_timeout, encode_compact_i8_vec,
    l2_normalize, parse_loopback_endpoint, SemanticConfig, COMPACT_VEC_Q8_MAGIC,
};

impl Store {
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
        let mut vec_paths: HashMap<i64, String> = HashMap::new();
        for (rank, h) in bm25_hits.into_iter().enumerate() {
            *rrf_scores.entry(h.id).or_insert(0.0) += 1.0 / (RRF_K + (rank + 1) as f64);
            by_id.insert(h.id, h);
        }
        let mut newly_recalled = 0usize;
        for (rank, (vid, vpath, _sim)) in vec_hits.into_iter().enumerate() {
            *rrf_scores.entry(vid).or_insert(0.0) += 1.0 / (RRF_K + (rank + 1) as f64);
            if !by_id.contains_key(&vid) && !vec_paths.contains_key(&vid) {
                vec_paths.insert(vid, vpath);
                newly_recalled += 1;
            }
        }

        // Rank and truncate to `limit` BEFORE hydrating snippets from disk so dropped
        // candidates (ranks limit+1..30) never trigger unnecessary file I/O or subprocesses.
        let mut ranked_ids: Vec<(i64, f64)> =
            rrf_scores.into_iter().map(|(id, sc)| (id, -sc)).collect();
        ranked_ids.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        ranked_ids.truncate(limit.clamp(1, 200));

        let mut fused: Vec<SearchHit> = Vec::with_capacity(ranked_ids.len());
        for (id, score) in ranked_ids {
            if let Some(mut h) = by_id.remove(&id) {
                h.score = score;
                fused.push(h);
            } else if let Some(vpath) = vec_paths.remove(&id) {
                let (size, mtime) = self
                    .conn
                    .query_row("SELECT size, mtime FROM files WHERE id = ?1", [id], |row| {
                        Ok((row.get::<_, i64>(0)?.max(0) as u64, row.get::<_, f64>(1)?))
                    })
                    .unwrap_or((0, 0.0));
                let snippet = if filter.skip_heavy_snippets {
                    String::new()
                } else {
                    let excerpt = read_excerpt_for_embedding(
                        Path::new(&vpath),
                        self.worker_exe.as_deref(),
                        self.subproc_timeout,
                    );
                    let (clean_ex, _) = crate::secrets::redact_secrets(&excerpt);
                    clean_ex.trim().chars().take(180).collect()
                };
                let media = self.get_media_meta(id).ok().flatten();
                fused.push(SearchHit {
                    id,
                    path: vpath,
                    size,
                    mtime,
                    score,
                    snippet,
                    width: media.as_ref().map(|m| m.width),
                    height: media.as_ref().map(|m| m.height),
                    taken_at: media.and_then(|m| m.taken_at),
                });
            }
        }
        Ok(Some((fused, newly_recalled)))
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

pub(super) fn bump_vector_write_gen() {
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

fn quantize_q8_slice_to_bits_scalar(q: &[u8], out: &mut [u64]) {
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
}

/// Bit-exact AVX2 Binary Quantization packer for compact `Q8` INT8 vectors.
///
/// Uses `_mm256_cmpgt_epi8` + `_mm256_movemask_epi8` to pack 64 dimensions into one `u64`
/// per loop iteration (~16 AVX2 instructions for a full 512-dim BGE vector), cutting cold
/// 160k-vector BQ cache construction time while remaining 100% bit-exact with scalar.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn quantize_q8_slice_to_bits_avx2(q: &[u8], out: &mut [u64]) {
    use std::arch::x86_64::*;

    let n = q.len();
    if n == 0 {
        return;
    }
    let ptr = q.as_ptr();
    let simd16 = n & !15;
    let ones = _mm256_set1_epi16(1);
    let mut sum_v = _mm256_setzero_si256();
    let mut i = 0usize;
    while i < simd16 {
        let v16 = _mm256_cvtepi8_epi16(_mm_loadu_si128(ptr.add(i) as *const __m128i));
        sum_v = _mm256_add_epi32(sum_v, _mm256_madd_epi16(v16, ones));
        i += 16;
    }
    let hi = _mm256_extracti128_si256::<1>(sum_v);
    let lo = _mm256_castsi256_si128(sum_v);
    let s128 = _mm_add_epi32(lo, hi);
    let s64 = _mm_add_epi32(s128, _mm_shuffle_epi32::<0b01_00_11_10>(s128));
    let s32 = _mm_add_epi32(s64, _mm_shuffle_epi32::<0b00_00_00_01>(s64));
    let mut sum = _mm_cvtsi128_si32(s32);
    while i < n {
        sum += i32::from(*ptr.add(i) as i8);
        i += 1;
    }

    // For integer b in [-128, 127] and real mean: (b as f32) > mean  <==>  b > floor(mean).
    let mean = (sum as f32) / (n as f32);
    let thr_f = mean.floor();
    if thr_f >= 127.0 {
        return;
    }
    if thr_f < -128.0 {
        for idx in 0..n {
            out[idx >> 6] |= 1u64 << (idx & 63);
        }
        return;
    }
    let thr = thr_f as i8;
    let v_thr = _mm256_set1_epi8(thr);

    let simd64 = n & !63;
    let mut pos = 0usize;
    while pos < simd64 {
        let v_lo = _mm256_loadu_si256(ptr.add(pos) as *const __m256i);
        let v_hi = _mm256_loadu_si256(ptr.add(pos + 32) as *const __m256i);
        let m_lo = _mm256_movemask_epi8(_mm256_cmpgt_epi8(v_lo, v_thr)) as u32;
        let m_hi = _mm256_movemask_epi8(_mm256_cmpgt_epi8(v_hi, v_thr)) as u32;
        out[pos >> 6] = u64::from(m_lo) | (u64::from(m_hi) << 32);
        pos += 64;
    }
    while pos < n {
        if (*ptr.add(pos) as i8) > thr {
            out[pos >> 6] |= 1u64 << (pos & 63);
        }
        pos += 1;
    }
}

fn quantize_f32_blob_to_bits(blob: &[u8], dim: usize, out: &mut [u64]) {
    out.fill(0);
    if blob.len() == dim + 6 && &blob[0..2] == COMPACT_VEC_Q8_MAGIC {
        let q = &blob[6..];
        #[cfg(target_arch = "x86_64")]
        {
            if q.len() >= 64 && std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 availability verified above; out.len() >= dim.div_ceil(64).
                unsafe { quantize_q8_slice_to_bits_avx2(q, out) };
                return;
            }
        }
        quantize_q8_slice_to_bits_scalar(q, out);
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

#[cfg(test)]
mod bq_simd_tests {
    use super::*;

    #[test]
    fn avx2_q8_bq_packing_is_bit_exact_with_scalar_across_edge_cases() {
        let cases: Vec<Vec<u8>> = vec![
            vec![0u8; 512],
            vec![127u8; 512],
            vec![(-128i8) as u8; 512],
            (0..512i32)
                .map(|i| (((i * 37) % 255) - 128) as i8 as u8)
                .collect(),
            (0..256i32)
                .map(|i| (((i * 19) % 255) - 127) as i8 as u8)
                .collect(),
            (0..137i32)
                .map(|i| (((i * 53) % 255) - 128) as i8 as u8)
                .collect(),
        ];

        for q in cases {
            let dim = q.len();
            let words = dim.div_ceil(64);
            let mut blob = Vec::with_capacity(6 + dim);
            blob.extend_from_slice(COMPACT_VEC_Q8_MAGIC);
            blob.extend_from_slice(&0.01f32.to_le_bytes());
            blob.extend_from_slice(&q);

            let mut out_scalar = vec![0u64; words];
            quantize_q8_slice_to_bits_scalar(&q, &mut out_scalar);

            let mut out_fast = vec![0u64; words];
            quantize_f32_blob_to_bits(&blob, dim, &mut out_fast);

            assert_eq!(
                out_fast, out_scalar,
                "AVX2 Q8 BQ packing mismatch for dim={dim}"
            );
        }
    }
}
