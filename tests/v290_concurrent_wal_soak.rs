//! Multi-threaded concurrent WAL soak test (v290).
//!
//! Launches 6 concurrent readonly `Store` reader threads (FTS5 + filtered search + semantic
//! vector fusion + typo suggestion + MCP batch search) + 2 concurrent HTTP API client threads
//! while a writer thread continuously mutates, renames, deletes files, runs `build_vectors`,
//! and triggers `optimize()` — asserting ZERO `SQLITE_BUSY` / lock errors, ZERO panics,
//! intact DB integrity, and 100% convergence after the storm.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use wispseek::api::ApiServer;
use wispseek::index::{SearchFilter, Store};
use wispseek::mcp::{
    execute_agent_search, execute_agent_search_batch, AgentSearchOptions, BatchQuerySpec,
};
use wispseek::rerank::SemanticConfig;

struct TempDirGuard(PathBuf);
impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let p =
            std::env::temp_dir().join(format!("wispseek_{tag}_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&p).expect("create temp dir");
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn http_get_json(
    addr: std::net::SocketAddr,
    token: &str,
    path_and_query: &str,
) -> Result<String, String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("connect: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| format!("set_read_timeout: {e}"))?;
    let req = format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    let mut resp = String::new();
    stream
        .read_to_string(&mut resp)
        .map_err(|e| format!("read: {e}"))?;
    if !resp.starts_with("HTTP/1.1 200") {
        return Err(format!(
            "non-200 HTTP response: {}",
            resp.lines().next().unwrap_or("")
        ));
    }
    Ok(resp)
}

#[test]
fn eight_concurrent_readers_plus_http_survive_mutations_vectors_and_optimize_with_zero_busy() {
    let tmp = TempDirGuard::new("wal_soak_v290");
    let docs = tmp.path().join("corpus");
    fs::create_dir_all(&docs).expect("mkdir corpus");

    // Seed 120 realistic documents
    let topics = [
        ("项目验收", "2026年度港区智慧闸口项目验收会议纪要与整改清单"),
        ("费用核销", "差旅费与办公采购费用核销审批流程说明"),
        (
            "解除劳动合同",
            "人力资源部关于员工解除劳动合同与离职交接规范",
        ),
        ("安全生产", "码头作业区安全生产隐患排查与应急演练台账"),
        ("数据备份", "数据库定时备份策略与容灾恢复演练记录"),
        ("合同到期", "年度外包维保服务合同到期续签评审意见"),
    ];
    for i in 0..120usize {
        let (title, body) = topics[i % topics.len()];
        let p = docs.join(format!("doc_{i:03}_{title}.txt"));
        fs::write(
            &p,
            format!("{title} 第{i}号文档\n{body}\n编号: SOAK_SEED_{i:03}\n"),
        )
        .expect("write seed doc");
    }

    let db_path = tmp.path().join("soak.db");
    {
        let mut store = Store::open(&db_path).expect("open init store");
        store.set_worker_exe(PathBuf::from(env!("CARGO_BIN_EXE_wispseek")));
        store.add_root(&docs).expect("add root");
        let s = store.scan().expect("initial scan");
        assert_eq!(s.indexed, 120);

        let sem_cfg = SemanticConfig::builtin();
        store
            .set_semantic_config(&sem_cfg.endpoint, &sem_cfg.model)
            .expect("enable semantic config");
        let built = store
            .build_vectors(&sem_cfg, 0, None, None)
            .expect("build initial vectors");
        assert_eq!(built.embedded, 120);
    }

    // Start local loopback HTTP API server on a dedicated readonly store handle
    let api_store = Arc::new(Mutex::new(
        Store::open_readonly(&db_path).expect("open api readonly store"),
    ));
    let api_server = ApiServer::start(api_store, 0).expect("start api server");
    let api_addr = api_server.addr();
    let api_token = api_server.token().to_string();

    let stop = Arc::new(AtomicBool::new(false));
    let total_reads = Arc::new(AtomicUsize::new(0));
    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    // Spawn 6 concurrent SQLite readonly reader threads
    let mut handles = Vec::new();
    let queries = [
        "项目验收",
        "安全生产 演练",
        "费用核销",
        "合同到期",
        "数据备份",
        "解除劳动合同",
    ];

    for tid in 0..6usize {
        let db = db_path.clone();
        let stop_flag = Arc::clone(&stop);
        let reads_cnt = Arc::clone(&total_reads);
        let errs = Arc::clone(&errors);
        let q = queries[tid % queries.len()].to_string();
        handles.push(thread::spawn(move || {
            let store = match Store::open_readonly(&db) {
                Ok(s) => s,
                Err(e) => {
                    errs.lock()
                        .unwrap()
                        .push(format!("reader-{tid} open_readonly failed: {e}"));
                    return;
                }
            };
            let mut iter = 0usize;
            while !stop_flag.load(Ordering::Relaxed) {
                iter += 1;
                match iter % 4 {
                    0 => {
                        let filter = SearchFilter::default();
                        match store.search_filtered(&q, 20, 0, &filter) {
                            Ok(res) => {
                                if let Err(e) =
                                    store.fuse_with_persistent_vectors(&q, res.hits, 20, &filter)
                                {
                                    errs.lock()
                                        .unwrap()
                                        .push(format!("reader-{tid} fuse failed: {e}"));
                                    return;
                                }
                            }
                            Err(e) => {
                                errs.lock()
                                    .unwrap()
                                    .push(format!("reader-{tid} search_filtered failed: {e}"));
                                return;
                            }
                        }
                    }
                    1 => {
                        let opts = AgentSearchOptions {
                            limit: 10,
                            max_tokens: Some(1200),
                            dedup: true,
                            ..AgentSearchOptions::default()
                        };
                        if let Err(e) =
                            execute_agent_search(&store, &q, &SearchFilter::default(), &opts)
                        {
                            errs.lock()
                                .unwrap()
                                .push(format!("reader-{tid} agent_search failed: {e}"));
                            return;
                        }
                    }
                    2 => {
                        let specs = vec![
                            BatchQuerySpec {
                                query: q.clone(),
                                filter: SearchFilter::default(),
                                limit: 5,
                            },
                            BatchQuerySpec {
                                query: "安全生产".to_string(),
                                filter: SearchFilter::default(),
                                limit: 5,
                            },
                        ];
                        let batch =
                            execute_agent_search_batch(&store, &specs, Some(2000), 220, true, 4);
                        if batch.results.iter().any(|r| r.error.is_some()) {
                            errs.lock()
                                .unwrap()
                                .push(format!("reader-{tid} batch item error"));
                            return;
                        }
                    }
                    _ => {
                        // Zero-hit typo suggestion query
                        let _ = store.suggest_typo_correction("项目验修", &SearchFilter::default());
                    }
                }
                reads_cnt.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    // Spawn 2 concurrent HTTP API client threads
    for hid in 0..2usize {
        let stop_flag = Arc::clone(&stop);
        let reads_cnt = Arc::clone(&total_reads);
        let errs = Arc::clone(&errors);
        let tok = api_token.clone();
        handles.push(thread::spawn(move || {
            let mut i = 0usize;
            while !stop_flag.load(Ordering::Relaxed) {
                i += 1;
                let path = if i.is_multiple_of(3) {
                    "/api/status"
                } else {
                    "/api/search?q=SOAK_SEED_001&limit=10"
                };
                if let Err(e) = http_get_json(api_addr, &tok, path) {
                    errs.lock()
                        .unwrap()
                        .push(format!("http-{hid} {path} failed: {e}"));
                    return;
                }
                reads_cnt.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    // Writer thread: mutate, rename, delete, scan, embed, and optimize under heavy read load
    let mut writer = Store::open(&db_path).expect("open writer store");
    writer.set_worker_exe(PathBuf::from(env!("CARGO_BIN_EXE_wispseek")));
    let sem_cfg = SemanticConfig::builtin();

    for round in 0..6usize {
        // Create 5 new docs
        for k in 0..5usize {
            let p = docs.join(format!("live_r{round}_{k}.txt"));
            fs::write(
                &p,
                format!("第{round}轮新增安全生产检查记录 SOAK_LIVE_R{round}_{k}"),
            )
            .expect("write live doc");
            writer
                .upsert_or_remove_path(&p)
                .expect("writer upsert created");
        }
        // Modify an existing seed doc
        let mod_p = docs.join(format!("doc_{:03}_项目验收.txt", round * 6));
        if mod_p.exists() {
            fs::write(&mod_p, format!("项目验收 更新内容 SOAK_MODIFIED_R{round}"))
                .expect("modify seed doc");
            writer
                .upsert_or_remove_path(&mod_p)
                .expect("writer upsert modified");
        }
        // Rename a live doc
        let old_p = docs.join(format!("live_r{round}_0.txt"));
        let new_p = docs.join(format!("renamed_r{round}_0.txt"));
        fs::rename(&old_p, &new_p).expect("rename live doc");
        writer
            .upsert_or_remove_path(&new_p)
            .expect("writer upsert renamed dst");
        writer
            .upsert_or_remove_path(&old_p)
            .expect("writer remove renamed src");

        // Delete one live doc
        let del_p = docs.join(format!("live_r{round}_4.txt"));
        fs::remove_file(&del_p).expect("delete live doc");
        writer
            .upsert_or_remove_path(&del_p)
            .expect("writer remove deleted");

        // Incremental vector build + optimize while 8 readers are hammering WAL!
        writer
            .build_vectors(&sem_cfg, 0, None, None)
            .expect("writer build_vectors");
        if round % 2 == 1 {
            writer.optimize().expect("writer optimize during read load");
        }
        thread::sleep(Duration::from_millis(60));
    }

    // Ensure readers complete a substantial concurrent read workload even on fast NVMe hosts
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(3);
    while total_reads.load(Ordering::Relaxed) < 300 && std::time::Instant::now() < wait_deadline {
        thread::sleep(Duration::from_millis(10));
    }

    // Stop all readers cleanly
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().expect("reader thread panicked");
    }
    drop(api_server);

    let err_list = errors.lock().unwrap().clone();
    assert!(
        err_list.is_empty(),
        "concurrent WAL soak produced {} error(s): {err_list:#?}",
        err_list.len()
    );
    let completed_reads = total_reads.load(Ordering::Relaxed);
    assert!(
        completed_reads >= 100,
        "expected >= 100 concurrent reads during soak, got {completed_reads}"
    );

    // Verify final DB integrity and 100% convergence of mutations
    assert_eq!(
        writer.quick_integrity_check().expect("integrity check"),
        "ok",
        "SQLite integrity check must pass after concurrent WAL soak"
    );

    let exact = SearchFilter {
        skip_vector_recall: true,
        ..SearchFilter::default()
    };
    let hit_mod = writer
        .search_filtered("SOAK_MODIFIED_R5", 10, 0, &exact)
        .expect("search mod");
    assert_eq!(hit_mod.total, 1, "modified doc must converge");

    let hit_ren = writer
        .search_filtered("SOAK_LIVE_R5_0", 10, 0, &exact)
        .expect("search renamed");
    assert_eq!(hit_ren.total, 1, "renamed doc must converge");
    assert!(
        hit_ren.hits[0].path.ends_with("renamed_r5_0.txt"),
        "renamed doc path must reflect new filename: {}",
        hit_ren.hits[0].path
    );

    let hit_del = writer
        .search_filtered("SOAK_LIVE_R5_4", 10, 0, &exact)
        .expect("search deleted");
    assert_eq!(hit_del.total, 0, "deleted doc must not remain searchable");
}
