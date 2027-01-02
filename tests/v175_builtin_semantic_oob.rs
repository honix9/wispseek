//! Regression suite for P1.4: Out-of-the-box lightweight Chinese semantic search &
//! `< 100 MB` SHA-256 verified WSEM quantized model package validation.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use wispseek::cli::run as run_cli;
use wispseek::index::{SearchFilter, Store};
use wispseek::rerank::{
    cosine_similarity, embed_text_builtin, verify_model_package, write_wsem_model_package,
    SemanticConfig, BUILTIN_CLUSTER_COUNT, BUILTIN_DIM, BUILTIN_ZH_MODEL, MAX_MODEL_PACKAGE_BYTES,
};

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek-v175-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn builtin_chinese_semantic_search_recalls_zero_overlap_documents_with_rrf() {
    let root = make_temp_dir("sem-oob");
    let db_dir = make_temp_dir("sem-oob-db");

    // Zero literal character overlap with query "员工工资福利" -> uses 职工/薪酬/绩效/待遇/年假/补贴
    let target_hr = root.join("2026年职工薪酬绩效待遇方案.txt");
    fs::write(
        &target_hr,
        "关于优化在职职工薪酬结构、绩效奖金、餐补交通补及带薪年假待遇的实施细则。",
    )
    .expect("write hr");

    // Zero literal character overlap with query "廉洁风险排查" -> uses 反腐败/纪检/隐患/自查/问责
    let target_integrity = root.join("反腐败隐患自查台账.txt");
    fs::write(
        &target_integrity,
        "纪检监察室关于开展重点领域反腐败漏洞自查、执纪问责与巡察回头看工作台账。",
    )
    .expect("write integrity");

    // Unrelated distractor
    let distractor = root.join("码头泊位集装箱调度表.txt");
    fs::write(
        &distractor,
        "本月港口泊位集装箱吞吐量与散杂货船舶装卸调度明细表。",
    )
    .expect("write port");

    // Verify cosine similarity separates semantically related Chinese pairs cleanly.
    let q_hr = embed_text_builtin("员工工资福利");
    let v_hr = embed_text_builtin("在职职工薪酬绩效奖金与年假待遇");
    let v_port = embed_text_builtin("港口泊位集装箱吞吐量船舶装卸");
    assert_eq!(q_hr.len(), BUILTIN_DIM);
    assert!(
        cosine_similarity(&q_hr, &v_hr) > cosine_similarity(&q_hr, &v_port) + 0.35,
        "expected strong semantic separation: hr={} vs port={}",
        cosine_similarity(&q_hr, &v_hr),
        cosine_similarity(&q_hr, &v_port)
    );

    let db_path = db_dir.join("sem.db");
    let mut store = Store::open(&db_path).expect("open db");
    store.add_root(&root).expect("add root");
    store.scan().expect("scan");

    // Off by default until toggled on.
    assert!(!store.semantic_enabled());
    assert!(store.semantic_config().is_none());

    // Single toggle enables out-of-the-box built-in Chinese semantic model (zero external server).
    store.set_semantic_enabled(true).expect("enable semantic");
    let cfg = store.semantic_config().expect("builtin config active");
    assert_eq!(cfg, SemanticConfig::builtin());
    assert_eq!(cfg.model, BUILTIN_ZH_MODEL);

    let vstats = store
        .build_vectors(&cfg, 100, None, None)
        .expect("build builtin vectors");
    assert_eq!(vstats.embedded, 3);
    assert_eq!(vstats.failed, 0);

    // Hybrid search with zero literal overlap must recall the right Chinese document at rank #1.
    let sem_filter = SearchFilter {
        semantic_rerank: true,
        ..SearchFilter::default()
    };
    let hr_res = store
        .search_filtered("员工工资福利", 10, 0, &sem_filter)
        .expect("search hr semantically");
    assert!(!hr_res.hits.is_empty(), "expected semantic recall for HR");
    assert!(
        hr_res.hits[0]
            .path
            .ends_with("2026年职工薪酬绩效待遇方案.txt"),
        "expected HR doc at rank #1, got {:?}",
        hr_res.hits.iter().map(|h| &h.path).collect::<Vec<_>>()
    );

    let integrity_res = store
        .search_filtered("廉洁风险排查", 10, 0, &sem_filter)
        .expect("search integrity semantically");
    assert!(!integrity_res.hits.is_empty());
    assert!(
        integrity_res.hits[0]
            .path
            .ends_with("反腐败隐患自查台账.txt"),
        "expected integrity doc at rank #1, got {:?}",
        integrity_res
            .hits
            .iter()
            .map(|h| &h.path)
            .collect::<Vec<_>>()
    );

    // Turning the single toggle OFF disables semantic config immediately.
    store.set_semantic_enabled(false).expect("disable semantic");
    assert!(store.semantic_config().is_none());

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&db_dir);
}

#[test]
fn wsem_model_package_enforces_sha256_and_100mb_limit_via_api_and_cli() {
    let dir = make_temp_dir("wsem-pkg");
    let pkg_path = dir.join("zh-office-v1.wsem");

    let v1 = embed_text_builtin("工资薪酬");
    let v2 = embed_text_builtin("廉洁反腐");
    let sha = write_wsem_model_package(&pkg_path, BUILTIN_DIM, &[("工资", &v1), ("廉洁", &v2)])
        .expect("write wsem");

    let verified = verify_model_package(&pkg_path, Some(&sha)).expect("verify ok");
    assert_eq!(verified.entry_count, 2);
    assert_eq!(verified.dim, BUILTIN_DIM);
    assert!(verified.size_bytes < MAX_MODEL_PACKAGE_BYTES);

    // Tampered SHA-256 must fail cleanly.
    let bad = verify_model_package(
        &pkg_path,
        Some("0000000000000000000000000000000000000000000000000000000000000000"),
    );
    assert!(bad.is_err());

    // CLI `--verify-model --sha256` works end-to-end.
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_cli(
        &[
            "embed",
            "--verify-model",
            &pkg_path.to_string_lossy(),
            "--sha256",
            &sha,
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(code, 0, "stderr={}", String::from_utf8_lossy(&err));
    let parsed: serde_json::Value = serde_json::from_slice(&out).expect("json");
    assert_eq!(parsed["entry_count"], 2);
    assert_eq!(parsed["dim"], BUILTIN_DIM);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn expanded_64_office_concept_clusters_recall_high_frequency_synonyms() {
    const { assert!(BUILTIN_CLUSTER_COUNT >= 60) };
    let root = make_temp_dir("sem-64");
    let db_dir = make_temp_dir("sem-64-db");
    let pairs: &[(&str, &str, &str)] = &[
        (
            "c1_dismiss.txt",
            "辞退",
            "关于解除劳动合同及经济补偿金结算的通知",
        ),
        (
            "c2_layoff.txt",
            "裁员",
            "集团组织架构精简方案与冗余岗位优化分流预案",
        ),
        (
            "c3_raise.txt",
            "涨薪",
            "年度薪酬调整与专业序列薪档晋升评审公示",
        ),
        (
            "c4_power.txt",
            "停电",
            "周末配电室电力中断及备用电源柴油发电切换通知",
        ),
        (
            "c5_move.txt",
            "搬家",
            "总部办公场所整体迁址及新大楼搬迁工位安排",
        ),
        (
            "c6_net.txt",
            "网络故障",
            "生产区局域网交换机丢包及vpn掉线抢修说明",
        ),
        (
            "c7_backup.txt",
            "数据备份",
            "核心库异地容灾快照策略与季度恢复演练记录",
        ),
        (
            "c8_delay.txt",
            "项目延期",
            "主体工程工期滞后节点延误说明与赶工计划",
        ),
    ];
    for &(fname, _, body) in pairs {
        fs::write(root.join(fname), body).expect("write doc");
    }

    let mut store = Store::open(db_dir.join("sem64.db")).expect("open db");
    store.add_root(&root).expect("add root");
    store.scan().expect("scan");
    store.set_semantic_enabled(true).expect("enable semantic");
    let cfg = SemanticConfig::builtin();
    let vstats = store
        .build_vectors(&cfg, 100, None, None)
        .expect("build vectors");
    assert_eq!(vstats.embedded, pairs.len());

    let sem_filter = SearchFilter {
        semantic_rerank: true,
        ..SearchFilter::default()
    };
    for &(fname, query, _) in pairs {
        let res = store
            .search_filtered(query, 10, 0, &sem_filter)
            .expect("semantic search");
        assert!(
            res.hits.first().is_some_and(|h| h.path.ends_with(fname)),
            "expected '{query}' -> '{fname}' at #1, got {:?}",
            res.hits.iter().map(|h| &h.path).collect::<Vec<_>>()
        );
    }

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&db_dir);
}
