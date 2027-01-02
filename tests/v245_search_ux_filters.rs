//! Round-5 Item 2: Search UX Verification (Type + Time + Folder Combined Filters,
//! Term Highlighting, and 800k-Row Combined Filter Latency P95 < 200ms).

use std::fs;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use wispseek::index::{SearchFilter, SortOrder, Store};
use wispseek::tokenizer::{highlight_span, tokenize};

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek_r5_ux_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[test]
fn combined_type_time_folder_filters_and_term_highlighting_work_together() {
    let tmp = make_temp_dir("filters");
    let dir_a = tmp.join("部门A");
    let dir_b = tmp.join("部门B");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();

    fs::write(
        dir_a.join("季度预算汇报.txt"),
        "2027年第一季度港口安全生产专项整改与预算审批报告",
    )
    .unwrap();
    fs::write(
        dir_b.join("季度预算汇报.md"),
        "2027年第一季度港口安全生产专项整改与预算审批报告",
    )
    .unwrap();

    let db = tmp.join("index.db");
    let mut store = Store::open(&db).expect("open");
    store.add_root(&dir_a).unwrap();
    store.add_root(&dir_b).unwrap();
    store.scan().unwrap();

    // 1) Folder filter narrows strictly to 部门A
    let f_dir = SearchFilter {
        path_contains: Some(dir_a.to_string_lossy().into_owned()),
        ext_group: Some("text".to_string()),
        min_mtime: Some(1_000_000_000.0),
        sort_by: SortOrder::Relevance,
        ..SearchFilter::default()
    };
    let r = store
        .search_filtered("安全生产 预算审批", 20, 0, &f_dir)
        .expect("search");
    assert_eq!(r.total, 1);
    assert!(r.hits[0].path.contains("部门A"));

    // 2) Highlighting accurately spans matched Chinese keywords
    let terms = vec!["安全生产".to_string()];
    let span = highlight_span(&r.hits[0].snippet, &terms, 120);
    assert!(
        span.contains("安全生产"),
        "Expected highlight span for '安全生产' in snippet: {}",
        r.hits[0].snippet
    );

    // 3) Future min_mtime excludes older files cleanly
    let f_future = SearchFilter {
        min_mtime: Some(9_999_999_999.0),
        ..f_dir
    };
    let r_empty = store
        .search_filtered("安全生产 预算审批", 20, 0, &f_future)
        .expect("search future");
    assert_eq!(r_empty.total, 0);

    drop(store);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
#[ignore = "heavy 800k combined filter P95 < 200ms verification (run with --release -- --ignored --nocapture)"]
fn benchmark_800k_combined_type_time_folder_filters_under_200ms() {
    let tmp = make_temp_dir("800k_ux");
    let db = tmp.join("index.db");
    let store = Store::open(&db).expect("open");
    drop(store);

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
        let mut ins_d = conn
            .prepare("INSERT INTO docs(rowid, name_tokens, tokens) VALUES(?1, ?2, ?3)")
            .unwrap();
        let tok_hit = tokenize("安全生产 专项整改 预算审批 年度计划").join(" ");
        let tok_bg = tokenize("日常 工作 记录 台账 汇总").join(" ");
        let tok_name_cw = tokenize("doc 财务部 预算").join(" ");
        let tok_name_zh = tokenize("doc 综合部 预算").join(" ");
        for i in 1..=800_000i64 {
            let is_ft = i <= 160_000;
            let grp = match i % 4 {
                0 => "office",
                1 => "pdf",
                2 => "text",
                _ => "image",
            };
            let is_cw = i % 10 == 0;
            let dept = if is_cw { "财务部" } else { "综合部" };
            let path = format!(r"D:\Work\{dept}\doc_{i:06}.txt");
            let mtime = 1_700_000_000.0 + (i % 50_000) as f64;
            ins_f
                .execute(rusqlite::params![
                    i,
                    path,
                    mtime,
                    grp,
                    if is_ft { 0 } else { 1 }
                ])
                .unwrap();
            let body = if is_ft && (i % 50 == 0 || i % 50 == 2 || i % 50 == 3) {
                tok_hit.as_str()
            } else if is_ft {
                tok_bg.as_str()
            } else {
                ""
            };
            let ntok = if is_cw {
                tok_name_cw.as_str()
            } else {
                tok_name_zh.as_str()
            };
            ins_d.execute(rusqlite::params![i, ntok, body]).unwrap();
        }
    }
    conn.execute_batch("COMMIT; INSERT INTO docs(docs) VALUES('optimize');")
        .unwrap();
    drop(conn);

    let ro = Store::open_readonly(&db).expect("open ro");
    ro.warmup_fts_cache();

    let filters = [
        SearchFilter {
            ext_group: Some("docs".to_string()),
            min_mtime: Some(1_700_020_000.0),
            path_contains: Some("财务部".to_string()),
            ..SearchFilter::default()
        },
        SearchFilter {
            ext_group: Some("text".to_string()),
            path_contains: Some("综合部".to_string()),
            ..SearchFilter::default()
        },
        SearchFilter {
            min_mtime: Some(1_700_010_000.0),
            ..SearchFilter::default()
        },
    ];

    let mut lats = Vec::new();
    for _round in 0..5 {
        for f in &filters {
            let t0 = Instant::now();
            let res = ro
                .search_filtered("安全生产 预算审批", 50, 0, f)
                .expect("filtered search");
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            lats.push(ms);
            assert!(res.total > 0);
        }
    }
    lats.sort_by(|a, b| a.total_cmp(b));
    let p50 = lats[lats.len() / 2];
    let p95 = lats[((lats.len() as f64) * 0.95).ceil() as usize - 1];
    let max = *lats.last().unwrap();
    println!("UX_800K_COMBINED_FILTERS: P50={p50:.2}ms P95={p95:.2}ms Max={max:.2}ms");
    assert!(
        p95 < 200.0,
        "Expected 800k combined filter P95 < 200ms, got {p95:.2}ms"
    );

    drop(ro);
    let _ = fs::remove_dir_all(&tmp);
}
