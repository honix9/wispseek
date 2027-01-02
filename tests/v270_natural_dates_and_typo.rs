//! Phase 2: Natural-Language ZH/EN Date Queries & Zero-Hit Edit-Distance-1 Typo Recovery.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use wispseek::index::{SearchFilter, Store};
use wispseek::mcp::{execute_agent_search, AgentSearchOptions};

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek_p2_nl_typo_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[test]
fn natural_language_dates_and_zero_hit_typo_suggestions_work_end_to_end() {
    let root = make_temp_dir("e2e");
    let corpus = root.join("docs");
    fs::create_dir_all(&corpus).expect("mkdir corpus");

    let recent_zh = corpus.join("党群工作部会议纪要.txt");
    let old_zh = corpus.join("2023年旧会议纪要.txt");
    let recent_en = corpus.join("vendor_invoice_2026.md");
    let old_en = corpus.join("vendor_invoice_2022.md");
    let pinyin_doc = corpus.join("公文写作规范.txt");
    let cjk_doc = corpus.join("丹东港年度计划汇报.txt");

    fs::write(&recent_zh, "2026年最新会议纪要：重点督办清单。").expect("w1");
    fs::write(&old_zh, "2023年历史归档会议纪要。").expect("w2");
    fs::write(
        &recent_en,
        "Cloud invoice ledger and database authentication notes.",
    )
    .expect("w3");
    fs::write(&old_en, "Historical invoice archive from four years ago.").expect("w4");
    fs::write(&pinyin_doc, "机关公文格式要求与审批流程。").expect("w5");
    fs::write(&cjk_doc, "丹东港2026年度经营计划汇报。").expect("w6");

    let db = root.join("p2.db");
    let mut store = Store::open(&db).expect("open");
    store.add_root(&corpus).expect("roots");
    store.scan().expect("scan");

    // Backdate the two old files to 2022-01-01 in SQLite mtime so date filters are deterministic
    let old_ts = 1_640_995_200.0f64;
    let conn = rusqlite::Connection::open(&db).expect("raw conn");
    conn.execute(
        "UPDATE files SET mtime = ?1 WHERE path LIKE '%2023%' OR path LIKE '%2022%'",
        rusqlite::params![old_ts],
    )
    .expect("backdate");
    drop(conn);

    // 1) Chinese natural-language date prefix `上周的会议纪要` & `会议纪要 最近7天`
    let r1 = store.search("上周的会议纪要", 10, 0).expect("zh nl date 1");
    assert_eq!(r1.total, 1, "only recent meeting minutes should match");
    assert!(r1.hits[0].path.contains("党群工作部会议纪要"));

    let r2 = store
        .search("会议纪要 最近7天", 10, 0)
        .expect("zh nl date 2");
    assert_eq!(r2.total, 1);

    // 2) English natural-language date `invoice from last week` & `before:2024-01-01`
    let r3 = store
        .search("invoice from last week", 10, 0)
        .expect("en nl date");
    assert_eq!(r3.total, 1);
    assert!(r3.hits[0].path.contains("vendor_invoice_2026"));

    let r4 = store
        .search("invoice before:2024-01-01", 10, 0)
        .expect("before date");
    assert_eq!(r4.total, 1);
    assert!(r4.hits[0].path.contains("vendor_invoice_2022"));

    // 3) Zero-hit typo recovery (English, Pinyin, CJK) without breaking strict FTS5 total == 0
    let f = SearchFilter::default();
    assert_eq!(store.search("databse", 5, 0).expect("s").total, 0);
    assert_eq!(
        store.suggest_typo_correction("databse", &f).as_deref(),
        Some("database")
    );

    assert_eq!(
        store.suggest_typo_correction("invoce", &f).as_deref(),
        Some("invoice")
    );

    assert_eq!(
        store.suggest_typo_correction("gonwen", &f).as_deref(),
        Some("gongwen")
    );

    assert_eq!(store.search("丹东冈", 5, 0).expect("cjk strict").total, 0);
    assert_eq!(
        store.suggest_typo_correction("丹东冈", &f).as_deref(),
        Some("丹东港")
    );

    // 4) MCP / Agent response surfaces `did_you_mean` + enriched zero-hit hint cleanly
    let agent_res = execute_agent_search(&store, "databse", &f, &AgentSearchOptions::default())
        .expect("agent search");
    assert_eq!(agent_res.total, 0);
    assert_eq!(agent_res.did_you_mean.as_deref(), Some("database"));
    assert!(
        agent_res.hint.as_deref().unwrap_or("").contains("database"),
        "hint should include did_you_mean suggestion: {:?}",
        agent_res.hint
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}
