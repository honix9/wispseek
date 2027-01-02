//! Round-5 Item 3: Resumable Embedding Checkpoint, Live Progress + ETA, Non-Blocking Search,
//! and Real-Hardware 800k-Corpus (160,000 Full-Text Docs) Embedding Throughput Benchmark.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use wispseek::index::{clear_vector_cache, Store, VectorBuildProgress};
use wispseek::rerank::SemanticConfig;

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek_r5_embed_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[test]
fn resumable_embedding_persists_checkpoint_reports_eta_and_keeps_search_responsive() {
    let tmp = make_temp_dir("resume");
    let corpus = tmp.join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    for i in 0..64 {
        fs::write(
            corpus.join(format!("memo_{i:02}.txt")),
            format!("2027年季度港口安全生产整改方案与预算核销台账 第{i}份"),
        )
        .unwrap();
    }
    let db = tmp.join("index.db");
    let mut store = Store::open(&db).expect("open");
    store.add_root(&corpus).unwrap();
    store.scan().unwrap();

    // Pass 1: Cancel cleanly right after batch #2 (32 / 64 docs persisted).
    let cfg = SemanticConfig::builtin();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_cb = Arc::clone(&cancel);
    let pass1_events: Arc<Mutex<Vec<VectorBuildProgress>>> = Arc::new(Mutex::new(Vec::new()));
    let p1_ref = Arc::clone(&pass1_events);

    let mut cb1 = |p: VectorBuildProgress| {
        p1_ref.lock().unwrap().push(p);
        if p.done >= 32 {
            cancel_cb.store(true, Ordering::Relaxed);
        }
    };
    let s1 = store
        .build_vectors(&cfg, 0, Some(&cancel), Some(&mut cb1))
        .expect("pass1");
    assert!(s1.cancelled, "Pass 1 must stop early when cancelled");
    assert_eq!(s1.embedded, 32, "Pass 1 must persist exactly 32 vectors");
    assert!(
        pass1_events
            .lock()
            .unwrap()
            .iter()
            .all(|e| e.eta_secs.is_some()),
        "Every progress event must include computed ETA"
    );

    // Concurrent read-only keyword search stays fast & accurate while Pass 2 resumes.
    let db_ro = db.clone();
    let handle = std::thread::spawn(move || {
        let ro = Store::open_readonly(&db_ro).expect("open ro");
        let t0 = Instant::now();
        let res = ro.search("安全生产 预算核销", 10, 0).expect("kw search");
        (res.total, t0.elapsed().as_secs_f64() * 1000.0)
    });

    // Pass 2: Resume without cancel -> must skip the 32 already-embedded docs (zero duplicate work)!
    let pass2_events: Arc<Mutex<Vec<VectorBuildProgress>>> = Arc::new(Mutex::new(Vec::new()));
    let p2_ref = Arc::clone(&pass2_events);
    let mut cb2 = |p: VectorBuildProgress| {
        p2_ref.lock().unwrap().push(p);
    };
    let s2 = store
        .build_vectors(&cfg, 0, None, Some(&mut cb2))
        .expect("pass2 resume");
    assert!(!s2.cancelled);
    assert_eq!(
        s2.skipped_up_to_date, 32,
        "Must resume and skip 32 committed docs"
    );
    assert_eq!(
        s2.candidates, 32,
        "Only 32 remaining docs should be embedded"
    );
    assert_eq!(s2.embedded, 32);
    let last_ev = pass2_events
        .lock()
        .unwrap()
        .last()
        .copied()
        .expect("progress");
    assert_eq!(last_ev.done, 32);
    assert_eq!(last_ev.eta_secs, Some(0.0));

    let (kw_total, kw_ms) = handle.join().expect("kw join");
    assert_eq!(kw_total, 64);
    assert!(
        kw_ms < 200.0,
        "Keyword search delayed during resume: {kw_ms:.2}ms"
    );

    // Pass 3: Idempotent re-run -> 0 candidates!
    let s3 = store.build_vectors(&cfg, 0, None, None).expect("pass3");
    assert_eq!(s3.candidates, 0);
    assert_eq!(s3.embedded, 0);
    assert_eq!(s3.skipped_up_to_date, 64);

    clear_vector_cache();
    drop(store);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
#[ignore = "empirical embedding throughput for 800k corpus projection (run with --release -- --ignored --nocapture)"]
fn empirical_800k_embedding_throughput_and_eta_projection() {
    let tmp = make_temp_dir("throughput");
    let corpus = tmp.join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    let sample_n = 200usize;
    for i in 0..sample_n {
        fs::write(
            corpus.join(format!("office_doc_{i:04}.txt")),
            format!(
                "关于印发2027年度第{i}号安全生产专项整改与预算审批管理办法的通知。\
                 各部门应严格落实岗位职责、加强合同履约审计与信息化数据备份。"
            ),
        )
        .unwrap();
    }
    let db = tmp.join("index.db");
    let mut store = Store::open(&db).expect("open");
    store.add_root(&corpus).unwrap();
    store.scan().unwrap();

    // 1) Lightweight concept semantics (builtin:zh-office-v1)
    let t0 = Instant::now();
    let s_lite = store
        .build_vectors(&SemanticConfig::builtin(), 0, None, None)
        .expect("lite embed");
    let lite_s = t0.elapsed().as_secs_f64();
    let lite_dps = (s_lite.embedded as f64) / lite_s.max(0.001);
    let lite_160k_min = (160_000.0 / lite_dps) / 60.0;
    println!(
        "EMBED_LITE_THROUGHPUT: {} docs in {:.2}s ({:.1} docs/s) -> 800k DB (160k full-text) est: {:.1} min",
        s_lite.embedded, lite_s, lite_dps, lite_160k_min
    );

    // 2) Bundled INT8 BGE neural model (if dist/bge-small-zh-v1.5-int8.wsem exists)
    let model_path = PathBuf::from("dist/bge-small-zh-v1.5-int8.wsem");
    if model_path.is_file() {
        std::env::set_var("WISPSEEK_BGE_MODEL", &model_path);
        let t1 = Instant::now();
        let s_bge = store
            .build_vectors(&SemanticConfig::builtin_bge(), 32, None, None)
            .expect("bge embed");
        let bge_s = t1.elapsed().as_secs_f64();
        let bge_dps = (s_bge.embedded as f64) / bge_s.max(0.001);
        let bge_160k_hrs = (160_000.0 / bge_dps) / 3600.0;
        println!(
            "EMBED_BGE_INT8_THROUGHPUT: {} docs in {:.2}s ({:.2} docs/s) -> 800k DB (160k full-text) est: {:.2} hours (resumable in background)",
            s_bge.embedded, bge_s, bge_dps, bge_160k_hrs
        );
        wispseek::bge_int8::unload_cached_bge_model();
    }

    clear_vector_cache();
    drop(store);
    let _ = fs::remove_dir_all(&tmp);
}
