//! Large-DB (800,000-row) query latency benchmark & query-path optimization equivalence tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};
use wispseek::index::{SearchFilter, Store};
use wispseek::tokenizer::{filename_fts_tokens, fts_tokens};

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek-v205-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Populates a realistic multi-tier SQLite DB directly using WispSeek's exact v3 schema
/// (20% full-text indexed docs across office/pdf/text + 80% filename-only entries, matching
/// real 800k-file Windows workstations: ~160k full-text + ~640k filename-only = 800,000 rows).
fn build_800k_synthetic_db(db_path: &Path, total_rows: usize) -> f64 {
    let t0 = Instant::now();
    // Initialize exact v3 schema via Store::open
    {
        let _store = Store::open(db_path).expect("init v3 schema");
    }

    let mut conn = Connection::open(db_path).expect("open raw conn");
    conn.execute_batch(
        "PRAGMA synchronous=OFF;
         PRAGMA journal_mode=WAL;
         PRAGMA temp_store=MEMORY;
         PRAGMA cache_size=-32000;",
    )
    .unwrap();

    let topics = [
        (
            "年度财务预算执行分析报告",
            "财务 预算 执行 审批 成本 费用 决算 审计 资金 拨付",
        ),
        (
            "安全生产隐患排查治理台账",
            "安全生产 隐患 排查 整改 闭环 销号 消防 演练 应急 值班",
        ),
        (
            "党风廉政建设纪检监察通报",
            "廉政 纪检 监察 案件 审理 提醒函 问责 巡察 整改 党风",
        ),
        (
            "集装箱码头泊位生产调度计划",
            "港口 码头 泊位 集装箱 吞吐量 船舶 装卸 堆场 物流 航线",
        ),
        (
            "招标采购合同履约验收纪要",
            "采购 招标 供应商 合同 履约 竣工 验收 会议 纪要 审批",
        ),
        (
            "信息系统架构运维故障排查手册",
            "系统 服务 数据库 网络 故障 排查 延迟 缓存 性能优化 SearchEngine parseConfigFile",
        ),
        (
            "人力资源薪酬绩效考核办法",
            "员工 薪酬 绩效 考核 招聘 入职 培训 休假 社保 公积金",
        ),
        (
            "办公大楼搬迁后勤保障方案",
            "搬迁 迁址 工位 物业 水电 空调 门禁 食堂 资产 设备",
        ),
    ];
    let exts = [
        (".docx", "office"),
        (".pdf", "pdf"),
        (".xlsx", "office"),
        (".txt", "text"),
        (".md", "text"),
        (".rs", "text"),
    ];

    // Pre-tokenize the 8 templates so 800,000 inserts finish quickly (~10-15s).
    let pre_body: Vec<String> = topics
        .iter()
        .map(|(title, kw)| {
            fts_tokens(&format!(
                "{title}。本文详细记录了{kw}等重点工作的推进情况与责任分工。"
            ))
        })
        .collect();
    let pre_name: Vec<Vec<String>> = topics
        .iter()
        .map(|(title, _)| {
            exts.iter()
                .map(|(ext, _)| filename_fts_tokens(&format!("{title}{ext}")))
                .collect()
        })
        .collect();

    let base_mtime = 1_760_000_000.0f64;
    let tx = conn.transaction().unwrap();
    {
        let mut ins_file = tx
            .prepare_cached(
                "INSERT INTO files(path, mtime, size, ext_group, status, indexed_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .unwrap();
        let mut ins_doc = tx
            .prepare_cached(
                "INSERT INTO docs(rowid, path, name_tokens, tokens) VALUES(?1, ?2, ?3, ?4)",
            )
            .unwrap();

        for i in 0..total_rows {
            let t_idx = i % topics.len();
            let e_idx = (i / topics.len()) % exts.len();
            let (title, _) = topics[t_idx];
            let (ext, grp) = exts[e_idx];
            let folder = if i % 17 == 0 {
                format!("D:\\Kingsoft\\office6\\backup\\b{}", i % 200)
            } else if i % 19 == 0 {
                format!(
                    "D:\\WeChat Files\\wxid_demo\\FileStorage\\File\\2026-{:02}",
                    (i % 12) + 1
                )
            } else {
                format!("D:\\WorkDocs\\Dept{:02}\\Proj{:03}", i % 24, i % 120)
            };
            let is_fulltext = i % 5 == 0; // 20% full-text (160k), 80% filename-only (640k)
            let path = if is_fulltext {
                format!("{folder}\\{title}_{i:06}{ext}")
            } else {
                format!("{folder}\\归档附件_{t_idx}_{i:06}.dat")
            };
            let status: i64 = if is_fulltext { 0 } else { 1 };
            let mtime = base_mtime - ((i % 3650) as f64) * 86400.0;
            let size = 4096 + ((i % 500) * 1024) as i64;
            ins_file
                .execute(params![path, mtime, size, grp, status, base_mtime])
                .unwrap();
            let rowid = tx.last_insert_rowid();
            if is_fulltext {
                // Inject 12 targeted rare docs so multi-term & rare queries also have exact hits
                let body = if i < 240 && i % 20 == 0 {
                    fts_tokens(
                        "丹东港集团2026年度安全生产隐患排查治理专项行动方案与财务预算审批台账",
                    )
                } else {
                    pre_body[t_idx].clone()
                };
                ins_doc
                    .execute(params![rowid, path, pre_name[t_idx][e_idx], body])
                    .unwrap();
            } else {
                ins_doc
                    .execute(params![
                        rowid,
                        path,
                        format!("gui dang fu jian gdfj {i}"),
                        ""
                    ])
                    .unwrap();
            }
        }
    }
    tx.commit().unwrap();
    t0.elapsed().as_secs_f64()
}

#[test]
fn fast_count_and_near_lane_parity_with_filters() {
    let dir = make_temp_dir("parity");
    let root = dir.join("corpus");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("财务预算执行报告.txt"),
        "本年度财务预算执行情况良好，财务预算审批流程规范透明。",
    )
    .unwrap();
    fs::write(
        root.join("安全生产隐患台账.txt"),
        "重点排查安全生产隐患并建立整改闭环台账。",
    )
    .unwrap();
    fs::write(
        root.join("远距离提及.txt"),
        format!(
            "财务工作总结。{}预算执行说明。",
            "常规文字填充段落。".repeat(80)
        ),
    )
    .unwrap();

    let db_path = dir.join("parity.db");
    let mut store = Store::open(&db_path).unwrap();
    store.add_root(&root).unwrap();
    store.scan().unwrap();

    // Multi-term tight proximity beats far distance
    let r = store
        .search_filtered(
            "财务 预算",
            10,
            0,
            &SearchFilter {
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        )
        .unwrap();
    assert_eq!(r.total, 2);
    assert!(r.hits[0].path.ends_with("财务预算执行报告.txt"));

    // Zero-hit query returns cleanly
    let z = store
        .search_filtered(
            "完全不存在的火星词汇",
            10,
            0,
            &SearchFilter {
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        )
        .unwrap();
    assert_eq!(z.total, 0);
    assert!(z.hits.is_empty());

    // Filtered query respects ext_group and path_contains
    let f = store
        .search_filtered(
            "安全 隐患",
            10,
            0,
            &SearchFilter {
                ext_group: Some("text".to_string()),
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        )
        .unwrap();
    assert_eq!(f.total, 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "heavy 800,000-row benchmark"]
fn benchmark_800k_rows_query_latency() {
    let dir = make_temp_dir("800k");
    let db_path = dir.join("bench800k.db");
    let build_s = build_800k_synthetic_db(&db_path, 800_000);
    let db_mb = fs::metadata(&db_path).unwrap().len() as f64 / (1024.0 * 1024.0);
    println!("BUILD_800K: {build_s:.2}s db_size={db_mb:.2} MiB");

    let queries: &[(&str, &str, SearchFilter)] = &[
        (
            "single_common_cjk",
            "预算",
            SearchFilter {
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        ),
        (
            "single_common_cjk2",
            "安全",
            SearchFilter {
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        ),
        (
            "two_term_cjk",
            "财务 预算",
            SearchFilter {
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        ),
        (
            "three_term_cjk",
            "安全 隐患 排查",
            SearchFilter {
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        ),
        (
            "rare_multi_cjk",
            "丹东港 财务 预算",
            SearchFilter {
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        ),
        (
            "phrase_cjk",
            "\"预算执行\"",
            SearchFilter {
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        ),
        (
            "camel_code",
            "parseConfigFile",
            SearchFilter {
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        ),
        (
            "ext_filtered",
            "ext:pdf 报告",
            SearchFilter {
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        ),
        (
            "path_filtered",
            "path:Dept01 财务",
            SearchFilter {
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        ),
        (
            "name_only",
            "财务预算",
            SearchFilter {
                name_only: true,
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        ),
        (
            "negation",
            "预算 -搬迁",
            SearchFilter {
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        ),
        (
            "zero_hit",
            "火星基地绝密协议",
            SearchFilter {
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        ),
    ];

    let measure_suite = |label: &str, do_warmup: bool| {
        let t_open = Instant::now();
        let store = Store::open_readonly(&db_path).expect("open ro");
        let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;
        let warmup_ms = if do_warmup {
            let tw = Instant::now();
            let _ = store.warmup_fts_cache();
            tw.elapsed().as_secs_f64() * 1000.0
        } else {
            0.0
        };
        println!("=== {label} (open={open_ms:.2}ms warmup={warmup_ms:.2}ms) ===");
        let mut all_ms = Vec::new();
        for &(tag, q, ref flt) in queries {
            let mut runs = Vec::new();
            let mut total_hits = 0usize;
            for _ in 0..3 {
                let tq = Instant::now();
                let res = store.search_filtered(q, 50, 0, flt).unwrap();
                let ms = tq.elapsed().as_secs_f64() * 1000.0;
                total_hits = res.total;
                runs.push(ms);
                all_ms.push(ms);
            }
            runs.sort_by(|a, b| a.total_cmp(b));
            println!(
                "  {tag:<20} q={q:<20} hits={total_hits:<8} min={:.2}ms med={:.2}ms max={:.2}ms",
                runs[0], runs[1], runs[2]
            );
        }
        all_ms.sort_by(|a, b| a.total_cmp(b));
        let p50 = all_ms[all_ms.len() / 2];
        let p95 = all_ms[(all_ms.len() * 95) / 100];
        let max = *all_ms.last().unwrap();
        println!("SUMMARY_{label}: P50={p50:.2}ms P95={p95:.2}ms Max={max:.2}ms");
    };

    measure_suite("BEFORE_OPTIMIZE_DB", false);

    // Run Store::optimize (FTS5 segment merge + incremental vacuum)
    let t_opt = Instant::now();
    {
        let mut rw = Store::open(&db_path).unwrap();
        let _ = rw.optimize();
    }
    let opt_s = t_opt.elapsed().as_secs_f64();
    let opt_mb = fs::metadata(&db_path).unwrap().len() as f64 / (1024.0 * 1024.0);
    println!("OPTIMIZE_800K: {opt_s:.2}s db_size={opt_mb:.2} MiB");

    measure_suite("AFTER_OPTIMIZE_DB", true);

    let _ = fs::remove_dir_all(&dir);
}
