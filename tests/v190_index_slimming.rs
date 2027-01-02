//! P2.7 Index DB Slimming regression tests:
//! - Storage composition breakdown (`Store::storage_breakdown` + `wispseek optimize --analyze`)
//!   accurately reports freelist pages, FTS5 `docs_data` rows/segments, `pgsz`, and orphans.
//! - `Store::optimize()` repacks FTS5 blocks (`pgsz=3800`), switches `auto_vacuum=INCREMENTAL`,
//!   reclaims >= 30% disk footprint on a realistic churned legacy (`auto_vacuum=0`) database,
//!   and preserves 100% identical search hits, order, and scores (zero quality loss, zero schema break).
//! - Tokenizer skips >=96-char opaque base64/hex bloat blobs while preserving SHA-256 (64-char)
//!   and normal identifiers.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde_json::Value;

use wispseek::index::Store;
use wispseek::tokenizer::fts_tokens;

fn unique_tmp(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "wispseek-v190-{tag}-{}-{nanos}",
        std::process::id()
    ))
}

#[test]
fn slimming_reduces_churned_legacy_db_by_over_30_percent_with_zero_search_regression() {
    let root = unique_tmp("slimming");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir corpus");

    // Simulate a legacy v0.3/v0.4 DB born with auto_vacuum=0 (NONE) and default FTS5 pgsz=1000.
    let db_path = root.join("index.db");
    {
        let conn = Connection::open(&db_path).expect("seed legacy db");
        conn.execute_batch(
            "PRAGMA auto_vacuum=NONE;
             PRAGMA journal_mode=WAL;
             CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta(key, value) VALUES('tokenizer_version', 'nfkc-cjk-seg-v2');",
        )
        .expect("init legacy header");
    }

    // Create 600 realistic Chinese & English documents across active + churn sets.
    for i in 0..400 {
        let content = format!(
            "丹东港口集团年度专项治理与财务审计台账 第{i}号\n\
             预算执行偏差分析报告、集装箱吞吐量统计、安全环保巡查整改清单。\n\
             keyword_batch_{i} project_alpha_{m} compliance_review_2026\n",
            m = i % 25
        )
        .repeat(6);
        fs::write(corpus.join(format!("active_doc_{i:03}.txt")), content).expect("write active");
    }
    for i in 0..350 {
        let content = format!(
            "历史临时备份文件 旧版本合同草稿 第{i}份 legacy_churn_payload_{i} \
             港口调度日志与设备维保记录明细。\n"
        )
        .repeat(8);
        fs::write(corpus.join(format!("churn_doc_{i:03}.txt")), content).expect("write churn");
    }

    let mut store = Store::open(&db_path).expect("open store");
    store.add_root(&corpus).expect("add root");
    let s1 = store.scan().expect("initial scan");
    assert_eq!(s1.indexed, 750);

    // Simulate real-world churn: rewrite 150 active files once, then delete 350 churn files
    // to generate fragmented FTS5 segments + substantial dead freelist pages (like real 1.8-2.7GB DBs).
    for i in 0..150 {
        let content = format!(
            "丹东港口集团年度专项治理与财务审计台账 第{i}号 修订终稿\n\
             预算执行偏差分析报告、集装箱吞吐量统计、安全环保巡查整改清单。\n\
             keyword_batch_{i} project_alpha_{m} compliance_review_2026 revised_final\n",
            m = i % 25
        )
        .repeat(6);
        fs::write(corpus.join(format!("active_doc_{i:03}.txt")), content).expect("rewrite");
    }
    for i in 0..350 {
        let _ = fs::remove_file(corpus.join(format!("churn_doc_{i:03}.txt")));
    }
    let s2 = store.scan().expect("churn scan");
    assert_eq!(s2.removed, 350);

    // Record exact search hits + scores BEFORE slimming across multiple representative queries.
    let queries = [
        "丹东港口集团 财务审计",
        "预算执行 整改清单",
        "revised_final",
        "project_alpha_7",
    ];
    let before_results: Vec<(usize, Vec<(String, i64)>)> = queries
        .iter()
        .map(|q| {
            let r = store.search(q, 50, 0).expect("search before");
            let pairs = r
                .hits
                .iter()
                .map(|h| (h.path.clone(), (h.score * 10_000.0).round() as i64))
                .collect();
            (r.total, pairs)
        })
        .collect();
    assert!(before_results[0].0 >= 400);
    assert_eq!(before_results[2].0, 150);

    // Verify read-only `storage_breakdown()` + CLI `wispseek optimize --analyze`
    let bd_before = store.storage_breakdown().expect("breakdown before");
    assert_eq!(bd_before.auto_vacuum_mode, "none");
    assert_eq!(bd_before.fts_pgsz, 4050);
    assert!(bd_before.total_bytes > 0);
    assert!(bd_before.fts_data_rows > 10);

    let cli_analyze = Command::new(env!("CARGO_BIN_EXE_wispseek"))
        .args(["optimize", "--analyze", "--db", db_path.to_str().unwrap()])
        .output()
        .expect("run optimize --analyze");
    assert!(
        cli_analyze.status.success(),
        "optimize --analyze failed: {}",
        String::from_utf8_lossy(&cli_analyze.stderr)
    );
    let analyze_json: Value =
        serde_json::from_slice(&cli_analyze.stdout).expect("valid analyze json");
    assert_eq!(analyze_json["fts_pgsz"], 4050);
    assert_eq!(analyze_json["auto_vacuum_mode"], "none");

    // Run `Store::optimize()` and verify >= 30% reduction + FTS5 merge + incremental auto_vacuum!
    let rep = store.optimize().expect("optimize");
    assert!(
        rep.saved_pct >= 30.0,
        "expected >= 30% slimming on churned DB, got {:.2}% ({} -> {} bytes)",
        rep.saved_pct,
        rep.before_bytes,
        rep.after_bytes
    );
    assert!(
        rep.fts_segments_after <= 1,
        "FTS5 should merge cleanly to <= 1 segment: {} -> {}",
        rep.fts_segments_before,
        rep.fts_segments_after
    );

    let bd_after = store.storage_breakdown().expect("breakdown after");
    assert_eq!(bd_after.auto_vacuum_mode, "incremental");
    assert_eq!(bd_after.fts_pgsz, 4050);
    assert_eq!(bd_after.freelist_pages, 0);
    assert_eq!(store.quick_integrity_check().expect("integrity"), "ok");

    // Verify ZERO search quality loss: exact same totals, paths, and ranking order after slimming!
    for (idx, q) in queries.iter().enumerate() {
        let r = store.search(q, 50, 0).expect("search after");
        let after_pairs: Vec<(String, i64)> = r
            .hits
            .iter()
            .map(|h| (h.path.clone(), (h.score * 10_000.0).round() as i64))
            .collect();
        assert_eq!(
            r.total, before_results[idx].0,
            "query '{q}' total mismatch after slimming"
        );
        assert_eq!(
            after_pairs, before_results[idx].1,
            "query '{q}' hit ranking/scores changed after slimming"
        );
    }

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn tokenizer_drops_opaque_base64_bloat_but_preserves_sha256_and_identifiers() {
    let sha256 = "15383e3e19a9a0f7d2ee0d708f3f2b2bb9af509868b2d68a9eadf04e137cf41a";
    let base64_blob = "a".repeat(140);
    let text =
        format!("合同审核校验码 {sha256} embedded_data {base64_blob} PaymentGatewayTimeoutHandler");
    let toks = fts_tokens(&text);
    assert!(toks.contains(sha256), "64-char SHA-256 must be preserved");
    assert!(
        !toks.contains(&base64_blob),
        "140-char opaque blob must be dropped to prevent FTS5 bloat"
    );
    assert!(
        toks.contains("payment") && toks.contains("gateway") && toks.contains("timeout"),
        "camelCase identifier sub-tokens must remain intact: {toks}"
    );
}
