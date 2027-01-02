//! Round-4 Item 4: Semantic Scaling at 800,000-row Scale (BQ + Exact f32 Two-Stage Search)
//! & Non-Blocking Keyword Search During Active Embedding Builds.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use wispseek::index::{clear_vector_cache, SearchFilter, Store, VectorBuildProgress};
use wispseek::rerank::{encode_compact_i8_vec, encode_f32_le, l2_normalize, SemanticConfig};

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek_r4_sem_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

/// Deterministic LCG pseudo-random unit vector of length `dim`.
fn random_unit_vec(seed: u64, dim: usize) -> Vec<f32> {
    let mut s = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let mut v = Vec::with_capacity(dim);
    for _ in 0..dim {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
        let x = ((s >> 32) as f32 / (u32::MAX as f32 / 2.0)) - 1.0;
        v.push(x);
    }
    l2_normalize(&mut v);
    v
}

#[test]
fn bq_two_stage_matches_bruteforce_invalidates_and_unloads_cleanly() {
    let dir = make_temp_dir("parity");
    let db = dir.join("index.db");
    let mut store = Store::open(&db).expect("open");
    drop(store);

    // Populate 3,200 files + 512-dim normalized vectors (triggers BQ cache path > 2,048).
    let conn = Connection::open(&db).expect("conn");
    conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let dim = 512usize;
    let model = "bench:bge-512";
    let target_q = random_unit_vec(999_999, dim);

    {
        let mut ins_f = conn
            .prepare(
                "INSERT INTO files(id, path, mtime, size, ext_group, status, error_kind, error_msg) \
                 VALUES(?1, ?2, ?3, 1024, 'text', 0, '', '')",
            )
            .unwrap();
        let mut ins_v = conn
            .prepare(
                "INSERT INTO doc_vectors(file_id, chunk_idx, model, dim, mtime, vec) \
                 VALUES(?1, 0, ?2, ?3, ?4, ?5)",
            )
            .unwrap();
        for i in 1..=3_200i64 {
            let path = format!(r"C:\docs\doc_{i:05}.txt");
            ins_f
                .execute(rusqlite::params![i, path, 1_700_000_000.0 + i as f64])
                .unwrap();
            let mut v = random_unit_vec(i as u64 + 17, dim);
            // Plant 10 strong matches with cosine similarity > 0.65 against target_q.
            if (100..110).contains(&i) {
                let boost = 0.72 + ((i - 100) as f32) * 0.02;
                for (a, &q) in v.iter_mut().zip(target_q.iter()) {
                    *a = *a * (1.0 - boost) + q * boost;
                }
                l2_normalize(&mut v);
            }
            let blob = encode_f32_le(&v);
            ins_v
                .execute(rusqlite::params![
                    i,
                    model,
                    dim as i64,
                    1_700_000_000.0 + i as f64,
                    blob
                ])
                .unwrap();
        }
    }
    conn.execute_batch("COMMIT;").unwrap();
    drop(conn);

    store = Store::open_readonly(&db).expect("open ro");
    let bf = store
        .search_persistent_vectors_bruteforce_with_vec(
            &target_q,
            model,
            &SearchFilter::default(),
            10,
        )
        .expect("bf");
    let bq = store
        .search_persistent_vectors_with_vec(&target_q, model, &SearchFilter::default(), 10)
        .expect("bq");
    assert_eq!(bf.len(), 10);
    assert_eq!(bq.len(), 10);

    let bf_ids: HashSet<i64> = bf.iter().map(|r| r.0).collect();
    let bq_ids: HashSet<i64> = bq.iter().map(|r| r.0).collect();
    let overlap = bf_ids.intersection(&bq_ids).count();
    assert!(
        overlap >= 9,
        "Expected >=9/10 Top-10 overlap between BQ+Exact and brute-force, got {overlap}/10"
    );
    assert_eq!(bf[0].0, bq[0].0, "Top-1 hit must match exact brute-force");

    // Insert one brand-new identical-vector document and confirm cache invalidates cleanly.
    drop(store);
    let mut rw = Store::open(&db).expect("open rw");
    let new_id = 3_201i64;
    let conn2 = Connection::open(&db).expect("conn2");
    conn2
        .execute(
            "INSERT INTO files(id, path, mtime, size, ext_group, status, error_kind, error_msg) \
             VALUES(?1, 'C:\\docs\\brand_new_exact.txt', 1799999999.0, 512, 'text', 0, '', '')",
            [new_id],
        )
        .unwrap();
    drop(conn2);
    rw.upsert_doc_vector(new_id, 0, model, 1_799_999_999.0, &target_q)
        .expect("upsert");
    let bq2 = rw
        .search_persistent_vectors_with_vec(&target_q, model, &SearchFilter::default(), 5)
        .expect("bq2");
    assert_eq!(
        bq2[0].0, new_id,
        "BQ cache must invalidate and return newly inserted exact match as #1"
    );

    clear_vector_cache();
    drop(rw);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn embedding_progress_reports_live_without_blocking_keyword_search() {
    let dir = make_temp_dir("progress_nonblock");
    let corpus = dir.join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    for i in 0..48 {
        fs::write(
            corpus.join(format!("report_{i:02}.txt")),
            format!("2027年度安全生产专项整改方案 第{i}份 财务预算审批"),
        )
        .unwrap();
    }
    let db = dir.join("index.db");
    let mut store = Store::open(&db).expect("open");
    store.add_root(&corpus).expect("add root");
    store.scan().expect("scan");
    drop(store);

    let db_bg = db.clone();
    let progress_events: Arc<Mutex<Vec<VectorBuildProgress>>> = Arc::new(Mutex::new(Vec::new()));
    let prog_ref = Arc::clone(&progress_events);

    let handle = std::thread::spawn(move || {
        let mut bg = Store::open(&db_bg).expect("open bg");
        let cfg = SemanticConfig::builtin();
        let mut cb = |p: VectorBuildProgress| {
            prog_ref.lock().unwrap().push(p);
        };
        bg.build_vectors(&cfg, 100, None, Some(&mut cb))
            .expect("build_vectors")
    });

    // Concurrently hammer read-only keyword search while vectors are being built.
    let ro = Store::open_readonly(&db).expect("open ro");
    let mut max_kw_ms = 0.0f64;
    for _ in 0..10 {
        let t0 = Instant::now();
        let res = ro.search("安全生产 预算审批", 10, 0).expect("kw search");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        max_kw_ms = max_kw_ms.max(ms);
        assert!(
            res.total >= 48,
            "keyword search must stay live during embedding"
        );
    }

    let stats = handle.join().expect("join");
    let events = progress_events.lock().unwrap();
    assert_eq!(stats.embedded, 48);
    assert!(
        events.len() >= 3,
        "Expected chunked progress callbacks (>=3 batches for 48 docs), got {}",
        events.len()
    );
    assert_eq!(events.last().unwrap().done, 48);
    assert_eq!(events.last().unwrap().total, 48);
    assert!(
        max_kw_ms < 200.0,
        "Keyword search blocked during embedding! max_kw_ms={max_kw_ms:.2}"
    );

    clear_vector_cache();
    drop(ro);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "heavy 800,000-row vector scale benchmark (run with --release -- --ignored --nocapture)"]
fn benchmark_800k_rows_semantic_vector_latency() {
    let dir = make_temp_dir("bench800k");
    let db = dir.join("index.db");
    let store = Store::open(&db).expect("open");
    drop(store);

    // Build realistic 800,000-row v3 DB: 160,000 full-text embedded docs (512-dim f32)
    // + 640,000 filename-only docs (exact parity with v205_large_db_perf).
    let t_setup = Instant::now();
    let conn = Connection::open(&db).expect("conn");
    conn.execute_batch(
        "PRAGMA synchronous=OFF; PRAGMA journal_mode=WAL; PRAGMA temp_store=MEMORY; BEGIN IMMEDIATE;",
    )
    .unwrap();

    let dim = 512usize;
    let model = "bench:bge-small-zh-512";
    let n_files = 800_000i64;
    let n_vecs = 160_000i64;
    let mut queries: Vec<Vec<f32>> = (0..20).map(|q| random_unit_vec(88_000 + q, dim)).collect();
    for q in &mut queries {
        l2_normalize(q);
    }

    {
        let mut ins_f = conn
            .prepare(
                "INSERT INTO files(id, path, mtime, size, ext_group, status, error_kind, error_msg) \
                 VALUES(?1, ?2, ?3, 4096, ?4, ?5, '', '')",
            )
            .unwrap();
        let mut ins_v = conn
            .prepare(
                "INSERT INTO doc_vectors(file_id, chunk_idx, model, dim, mtime, vec) \
                 VALUES(?1, 0, ?2, ?3, ?4, ?5)",
            )
            .unwrap();

        // Reuse a pool of 256 deterministic base vectors perturbed slightly to populate 160k fast.
        let base_pool: Vec<Vec<f32>> = (0..256).map(|i| random_unit_vec(1000 + i, dim)).collect();
        let base_blobs: Vec<Vec<u8>> = base_pool.iter().map(|v| encode_f32_le(v)).collect();

        for i in 1..=n_files {
            let is_vec = i <= n_vecs;
            let status = if is_vec { 0 } else { 1 };
            let ext_grp = if i % 3 == 0 { "office" } else { "text" };
            let path = format!(r"D:\Archive\sub_{:03}\doc_{:06}.txt", i % 200, i);
            ins_f
                .execute(rusqlite::params![
                    i,
                    path,
                    1_700_000_000.0 + (i % 100_000) as f64,
                    ext_grp,
                    status
                ])
                .unwrap();
            if is_vec {
                let blob = if i <= 20 {
                    // Plant 1 exact high-similarity doc per query
                    let mut v = queries[(i - 1) as usize].clone();
                    v[0] += 0.05;
                    l2_normalize(&mut v);
                    encode_f32_le(&v)
                } else {
                    base_blobs[(i as usize) & 255].clone()
                };
                ins_v
                    .execute(rusqlite::params![
                        i,
                        model,
                        dim as i64,
                        1_700_000_000.0 + (i % 100_000) as f64,
                        blob
                    ])
                    .unwrap();
            }
        }
    }
    conn.execute_batch("COMMIT;").unwrap();
    drop(conn);
    let db_mb = fs::metadata(&db).unwrap().len() as f64 / (1024.0 * 1024.0);
    println!(
        "SETUP_800K: {n_files} files, {n_vecs} x {dim}-dim vectors, db={db_mb:.1} MiB in {:.2}s",
        t_setup.elapsed().as_secs_f64()
    );

    let ro = Store::open_readonly(&db).expect("open ro");

    // 1) BEFORE: brute-force SQLite scan (sample 5 queries to get accurate latency without wasting minutes)
    let mut bf_ms = Vec::new();
    for q in queries.iter().take(5) {
        let t0 = Instant::now();
        let hits = ro
            .search_persistent_vectors_bruteforce_with_vec(q, model, &SearchFilter::default(), 20)
            .expect("bf");
        bf_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert!(!hits.is_empty());
    }
    bf_ms.sort_by(|a, b| a.total_cmp(b));
    let bf_p50 = bf_ms[bf_ms.len() / 2];
    let bf_max = *bf_ms.last().unwrap();
    println!("BEFORE_BRUTEFORCE_160K_VECS (in 800k DB): P50={bf_p50:.2}ms Max={bf_max:.2}ms");

    // 2) AFTER: BQ Stage-1 + Exact-f32 Stage-2
    clear_vector_cache();
    let t_cold = Instant::now();
    let cold_hits = ro
        .search_persistent_vectors_with_vec(&queries[0], model, &SearchFilter::default(), 20)
        .expect("bq cold");
    let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(cold_hits[0].0, 1);

    let mut bq_ms = Vec::new();
    for (qi, q) in queries.iter().enumerate() {
        let t0 = Instant::now();
        let hits = ro
            .search_persistent_vectors_with_vec(q, model, &SearchFilter::default(), 20)
            .expect("bq warm");
        bq_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(
            hits[0].0,
            (qi as i64) + 1,
            "BQ+Exact must rank planted match #1 for query {qi}"
        );
    }
    bq_ms.sort_by(|a, b| a.total_cmp(b));
    let bq_p50 = bq_ms[bq_ms.len() / 2];
    let bq_p95 = bq_ms[((bq_ms.len() as f64) * 0.95).ceil() as usize - 1];
    let bq_max = *bq_ms.last().unwrap();
    println!(
        "AFTER_BQ_EXACT_160K_VECS (in 800k DB): cold_cache_build={cold_ms:.2}ms | warm P50={bq_p50:.2}ms P95={bq_p95:.2}ms Max={bq_max:.2}ms | speedup={:.1}x",
        bf_p50 / bq_p50.max(0.01)
    );
    assert!(
        bq_p95 < 200.0,
        "Expected 800k-scale vector search P95 < 200ms, got {bq_p95:.2}ms"
    );

    clear_vector_cache();
    drop(ro);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "heavy 800,000-row compact Q8 AVX2 vector benchmark (run with --release -- --ignored --nocapture)"]
fn benchmark_800k_rows_compact_q8_avx2_latency() {
    let dir = make_temp_dir("scale800k_q8");
    let db = dir.join("index_q8.db");
    let store = Store::open(&db).expect("open");
    drop(store);

    let dim = 512usize;
    let model = "builtin:bge-small-zh-v1.5-int8";
    let n_files = 800_000i64;
    let n_vecs = 160_000i64;
    let queries: Vec<Vec<f32>> = (0..20)
        .map(|qi| random_unit_vec(88_000 + qi as u64, dim))
        .collect();

    let t_setup = Instant::now();
    let conn = Connection::open(&db).expect("conn");
    conn.execute_batch(
        "PRAGMA synchronous=OFF; PRAGMA journal_mode=WAL; PRAGMA temp_store=MEMORY; BEGIN IMMEDIATE;",
    )
    .unwrap();
    {
        let mut ins_f = conn
            .prepare(
                "INSERT INTO files(id, path, mtime, size, ext_group, status, error_kind, error_msg) \
                 VALUES(?1, ?2, ?3, 2048, ?4, ?5, '', '')",
            )
            .unwrap();
        let mut ins_v = conn
            .prepare(
                "INSERT INTO doc_vectors(file_id, chunk_idx, model, dim, mtime, vec) \
                 VALUES(?1, 0, ?2, ?3, ?4, ?5)",
            )
            .unwrap();

        let base_pool: Vec<Vec<f32>> = (0..256).map(|i| random_unit_vec(2000 + i, dim)).collect();
        let base_blobs: Vec<Vec<u8>> = base_pool.iter().map(|v| encode_compact_i8_vec(v)).collect();

        for i in 1..=n_files {
            let is_vec = i <= n_vecs;
            let status = if is_vec { 0 } else { 1 };
            let ext_grp = if i % 3 == 0 { "office" } else { "text" };
            let path = format!(r"D:\Archive\sub_{:03}\doc_{:06}.txt", i % 200, i);
            ins_f
                .execute(rusqlite::params![
                    i,
                    path,
                    1_700_000_000.0 + (i % 100_000) as f64,
                    ext_grp,
                    status
                ])
                .unwrap();
            if is_vec {
                let blob = if i <= 20 {
                    let mut v = queries[(i - 1) as usize].clone();
                    v[0] += 0.05;
                    l2_normalize(&mut v);
                    encode_compact_i8_vec(&v)
                } else {
                    base_blobs[(i as usize) & 255].clone()
                };
                ins_v
                    .execute(rusqlite::params![
                        i,
                        model,
                        dim as i64,
                        1_700_000_000.0 + (i % 100_000) as f64,
                        blob
                    ])
                    .unwrap();
            }
        }
    }
    conn.execute_batch("COMMIT;").unwrap();
    drop(conn);
    let db_mb = fs::metadata(&db).unwrap().len() as f64 / (1024.0 * 1024.0);
    println!(
        "SETUP_800K_Q8: {n_files} files, {n_vecs} x {dim}-dim Q8 vectors, db={db_mb:.1} MiB in {:.2}s",
        t_setup.elapsed().as_secs_f64()
    );

    let ro = Store::open_readonly(&db).expect("open ro");
    clear_vector_cache();
    let t_cold = Instant::now();
    let cold_hits = ro
        .search_persistent_vectors_with_vec(&queries[0], model, &SearchFilter::default(), 20)
        .expect("q8 bq cold");
    let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(cold_hits[0].0, 1);

    let mut bq_ms = Vec::new();
    for (qi, q) in queries.iter().enumerate() {
        let t0 = Instant::now();
        let hits = ro
            .search_persistent_vectors_with_vec(q, model, &SearchFilter::default(), 20)
            .expect("q8 bq warm");
        bq_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(hits[0].0, (qi as i64) + 1);
    }
    bq_ms.sort_by(|a, b| a.total_cmp(b));
    let bq_p50 = bq_ms[bq_ms.len() / 2];
    let bq_p95 = bq_ms[((bq_ms.len() as f64) * 0.95).ceil() as usize - 1];
    let bq_max = *bq_ms.last().unwrap();
    println!(
        "AFTER_Q8_AVX2_160K_VECS (in 800k DB): db={db_mb:.1} MiB | cold_cache_build={cold_ms:.2}ms | warm P50={bq_p50:.2}ms P95={bq_p95:.2}ms Max={bq_max:.2}ms"
    );
    assert!(bq_p95 < 50.0);

    clear_vector_cache();
    drop(ro);
    let _ = fs::remove_dir_all(&dir);
}
