//! Tests and empirical benchmark for WSEM v2 pure-Rust INT8 BGE Chinese semantic model.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use wispseek::bge_int8::{
    get_or_load_bge_model_from_path, is_bge_model_loaded, unload_cached_bge_model, BgeInt8Model,
    BUILTIN_BGE_MODEL,
};
use wispseek::index::{SearchFilter, Store};
use wispseek::rerank::{cosine_similarity, verify_model_package, SemanticConfig};

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek-v200-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Builds a tiny valid WSEM v2 file (hidden=16, layers=1, heads=2, inter=32, max_pos=16, vocab=8)
/// so CI verifies the full WSEM v2 loader, tokenizer, forward pass, and verifier without needing
/// the 23 MB production model artifact.
fn write_tiny_wsem_v2(path: &Path) {
    let h: usize = 16;
    let layers: usize = 1;
    let heads: usize = 2;
    let inter: usize = 32;
    let max_pos: usize = 16;
    let vocab_words = ["[PAD]", "[UNK]", "[CLS]", "[SEP]", "辞", "退", "报", "销"];
    let vocab_size = vocab_words.len();
    let vocab_blob = vocab_words.join("\n").into_bytes();

    let mut f = fs::File::create(path).expect("create tiny wsem v2");
    f.write_all(b"WSEM").unwrap();
    f.write_all(&2u16.to_le_bytes()).unwrap();
    f.write_all(&(h as u16).to_le_bytes()).unwrap();
    f.write_all(&(layers as u16).to_le_bytes()).unwrap();
    f.write_all(&(heads as u16).to_le_bytes()).unwrap();
    f.write_all(&(inter as u16).to_le_bytes()).unwrap();
    f.write_all(&(max_pos as u16).to_le_bytes()).unwrap();
    f.write_all(&(vocab_size as u32).to_le_bytes()).unwrap();
    f.write_all(&2u32.to_le_bytes()).unwrap(); // CLS
    f.write_all(&3u32.to_le_bytes()).unwrap(); // SEP
    f.write_all(&1u32.to_le_bytes()).unwrap(); // UNK
    f.write_all(&(vocab_blob.len() as u32).to_le_bytes())
        .unwrap();
    f.write_all(&vocab_blob).unwrap();

    let write_qmat = |out: &mut fs::File, rows: usize, cols: usize, seed: u8| {
        for r in 0..rows {
            let scale = 0.01f32 * ((r % 5) as f32 + 1.0);
            out.write_all(&scale.to_le_bytes()).unwrap();
        }
        let mut q = vec![0u8; rows * cols];
        let mut st = (seed as u32).wrapping_mul(2654435761) ^ 0x9E37_79B9;
        for slot in q.iter_mut() {
            st = st.wrapping_mul(1664525).wrapping_add(1013904223);
            let v = (((st >> 24) as i8) / 2).clamp(-60, 60);
            *slot = v as u8;
        }
        out.write_all(&q).unwrap();
    };
    let write_f32s = |out: &mut fs::File, n: usize, val: f32| {
        for _ in 0..n {
            out.write_all(&val.to_le_bytes()).unwrap();
        }
    };

    write_qmat(&mut f, vocab_size, h, 3); // word_emb
    write_qmat(&mut f, max_pos, h, 7); // pos_emb
    write_f32s(&mut f, h, 0.0); // tok_type_0
    write_f32s(&mut f, h, 1.0); // emb_ln w
    write_f32s(&mut f, h, 0.0); // emb_ln b

    for l in 0..layers {
        let s = (l as u8) * 11 + 13;
        write_qmat(&mut f, h, h, s); // q
        write_f32s(&mut f, h, 0.0);
        write_qmat(&mut f, h, h, s + 1); // k
        write_f32s(&mut f, h, 0.0);
        write_qmat(&mut f, h, h, s + 2); // v
        write_f32s(&mut f, h, 0.0);
        write_qmat(&mut f, h, h, s + 3); // attn_out
        write_f32s(&mut f, h, 0.0);
        write_f32s(&mut f, h, 1.0); // attn_ln w
        write_f32s(&mut f, h, 0.0); // attn_ln b
        write_qmat(&mut f, inter, h, s + 4); // inter
        write_f32s(&mut f, inter, 0.0);
        write_qmat(&mut f, h, inter, s + 5); // out
        write_f32s(&mut f, h, 0.0);
        write_f32s(&mut f, h, 1.0); // out_ln w
        write_f32s(&mut f, h, 0.0); // out_ln b
    }
    f.flush().unwrap();
}

#[test]
fn wsem_v2_tiny_model_loads_verifies_embeds_and_unloads_cleanly() {
    let dir = make_temp_dir("tiny-v2");
    let model_path = dir.join("tiny-bge.wsem");
    write_tiny_wsem_v2(&model_path);

    let verified = verify_model_package(&model_path, None).expect("verify wsem v2");
    assert_eq!(verified.dim, 16);
    assert_eq!(verified.entry_count, 8);
    assert!(verify_model_package(&model_path, Some(&verified.sha256)).is_ok());

    let model = BgeInt8Model::load(&model_path).expect("load tiny wsem v2");
    let ids = model.tokenize("辞退 报销", 16);
    assert_eq!(ids, vec![2, 4, 5, 6, 7, 3]);

    let v1 = model.embed("辞退");
    let v2 = model.embed("报销");
    assert_eq!(v1.len(), 16);
    let norm: f32 = v1.iter().map(|x| x * x).sum::<f32>().sqrt();
    assert!(
        (norm - 1.0).abs() < 1e-4,
        "expected unit L2 norm, got {norm}"
    );
    assert!(
        cosine_similarity(&v1, &v1) > 0.999 && cosine_similarity(&v1, &v2) < 0.999,
        "distinct inputs should produce distinct embeddings"
    );

    // Verify lazy cache load + explicit tray unload
    let cached = get_or_load_bge_model_from_path(&model_path).expect("cache load");
    assert_eq!(cached.hidden_size, 16);
    assert!(is_bge_model_loaded());
    unload_cached_bge_model();
    assert!(!is_bge_model_loaded());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "empirical benchmark requiring dist/bge-small-zh-v1.5-int8.wsem"]
fn empirical_bge_small_zh_int8_recall_and_latency_benchmark() {
    let model_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("dist")
        .join("bge-small-zh-v1.5-int8.wsem");
    assert!(
        model_path.is_file(),
        "missing model at {}",
        model_path.display()
    );

    let size_bytes = fs::metadata(&model_path).unwrap().len();
    let verified = verify_model_package(&model_path, None).expect("verify prod wsem v2");
    println!(
        "MODEL: {} ({:.2} MiB, dim={}, vocab={}, sha256={})",
        model_path.display(),
        size_bytes as f64 / (1024.0 * 1024.0),
        verified.dim,
        verified.entry_count,
        verified.sha256
    );

    let t_load = Instant::now();
    std::env::set_var("WISPSEEK_BGE_MODEL", &model_path);
    let model = wispseek::bge_int8::get_or_load_bge_model().expect("load bge");
    let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
    println!("COLD_LOAD_MS: {:.2}", load_ms);

    // Build corpus combining:
    // Part A (15 docs): previous round's 5 office queries + 10 strictly out-of-cluster office/life queries
    // Part B (10 docs): 10 brand-new open-domain synonym queries (zero literal overlap)
    let cases: &[(&str, &str, &str, &str)] = &[
        // --- Part A1: Previous round office synonyms (5) ---
        (
            "A_office",
            "a01_dismiss.txt",
            "辞退",
            "关于与违纪人员解除劳动合同及经济补偿金核算的通知",
        ),
        (
            "A_office",
            "a02_layoff.txt",
            "裁员",
            "集团组织架构精简方案与冗余岗位优化分流预案",
        ),
        (
            "A_office",
            "a03_raise.txt",
            "涨薪",
            "年度薪酬调整与专业序列薪档晋升评审公示",
        ),
        (
            "A_office",
            "a04_power.txt",
            "停电",
            "周末配电室电力中断及备用电源柴油发电切换通知",
        ),
        (
            "A_office",
            "a05_move.txt",
            "搬家",
            "总部办公场所整体迁址及新大楼工位安排方案",
        ),
        // --- Part A2: Previous round strictly out-of-cluster queries (scored 0/10 on concept clusters) ---
        (
            "A_ooc",
            "a06_patent.txt",
            "买菜做饭",
            "周末去农贸市场采购新鲜蔬菜食材回家下厨烹饪指南",
        ),
        (
            "A_ooc",
            "a07_pet.txt",
            "宠物看病",
            "小狗发烧呕吐去动物医院打疫苗与驱虫诊疗记录",
        ),
        (
            "A_ooc",
            "a08_flight.txt",
            "航班延误",
            "因暴雨天气导致机场起降受阻飞机晚点改签退票攻略",
        ),
        (
            "A_ooc",
            "a09_sleep.txt",
            "失眠多梦",
            "长期入睡困难神经衰弱改善夜间睡眠质量的作息建议",
        ),
        (
            "A_ooc",
            "a10_car.txt",
            "汽车爆胎",
            "高速行驶中轮胎扎钉漏气更换备胎与道路救援流程",
        ),
        // --- Part B: 10 brand-new open-domain synonym queries (zero literal char overlap) ---
        (
            "B_open",
            "b01_med.txt",
            "感冒发烧",
            "上呼吸道病毒感染引起体温升高咽喉肿痛的退热用药指南",
        ),
        (
            "B_open",
            "b02_weather.txt",
            "台风暴雨",
            "强热带气旋登陆沿海带来大风强降水与城市内涝预警",
        ),
        (
            "B_open",
            "b03_edu.txt",
            "高考志愿",
            "普通高等学校招生全国统一考试分数线与本科专业填报参考",
        ),
        (
            "B_open",
            "b04_sport.txt",
            "马拉松跑步",
            "长距离有氧耐力竞速赛事赛前配速训练与补给策略",
        ),
        (
            "B_open",
            "b05_music.txt",
            "古典交响乐",
            "维也纳爱乐管弦乐团贝多芬命运协奏曲现场音乐会曲目单",
        ),
        (
            "B_open",
            "b06_house.txt",
            "二手房按揭",
            "存量商品住宅交易商业住房抵押贷款首付比例与月供测算",
        ),
        (
            "B_open",
            "b07_tech.txt",
            "人工智能大模型",
            "基于Transformer架构的生成式神经网络预训练与推理加速白皮书",
        ),
        (
            "B_open",
            "b08_agri.txt",
            "水稻病虫害",
            "稻田稻飞虱与稻瘟病绿色生物防治及农药科学喷洒手册",
        ),
        (
            "B_open",
            "b09_photo.txt",
            "单反摄影构图",
            "数码相机光圈快门感光度曝光三角与人像景深拍摄技巧",
        ),
        (
            "B_open",
            "b10_law.txt",
            "交通事故理赔",
            "机动车道路碰撞定责后交强险与商业三者险保险赔付流程",
        ),
    ];

    let root = make_temp_dir("bge-corpus");
    let db_dir = make_temp_dir("bge-db");
    for &(_, fname, _, body) in cases {
        fs::write(root.join(fname), body).unwrap();
    }

    let mut store = Store::open(db_dir.join("bge.db")).unwrap();
    store.add_root(&root).unwrap();
    store.scan().unwrap();
    store.set_semantic_enabled(true).unwrap();
    let cfg = SemanticConfig::builtin_bge();
    assert_eq!(cfg.model, BUILTIN_BGE_MODEL);

    let t_idx = Instant::now();
    let vstats = store.build_vectors(&cfg, 100, None, None).unwrap();
    let idx_ms = t_idx.elapsed().as_secs_f64() * 1000.0;
    println!(
        "INDEX_VECTORS: embedded={} failed={} total_ms={:.2} avg_ms_per_doc={:.2}",
        vstats.embedded,
        vstats.failed,
        idx_ms,
        idx_ms / (vstats.embedded.max(1) as f64)
    );

    let sem_filter = SearchFilter {
        semantic_rerank: true,
        ..SearchFilter::default()
    };

    let mut query_latencies = Vec::new();
    let mut hit_top1 = 0usize;
    let mut hit_top3 = 0usize;
    let mut b_top1 = 0usize;
    let mut b_top3 = 0usize;
    let mut a_ooc_top1 = 0usize;

    for &(group, fname, query, body) in cases {
        let t_q = Instant::now();
        let res = store.search_filtered(query, 10, 0, &sem_filter).unwrap();
        let q_ms = t_q.elapsed().as_secs_f64() * 1000.0;
        query_latencies.push(q_ms);

        // Compute direct cosine similarity for diagnostics
        let qv = model.embed_query(query);
        let dv = model.embed(&format!("{fname}\n{body}"));
        let sim = cosine_similarity(&qv, &dv);

        let rank = res
            .hits
            .iter()
            .position(|h| h.path.ends_with(fname))
            .map(|p| p + 1);
        if rank == Some(1) {
            hit_top1 += 1;
            if group == "B_open" {
                b_top1 += 1;
            }
            if group == "A_ooc" {
                a_ooc_top1 += 1;
            }
        }
        if rank.is_some_and(|r| r <= 3) {
            hit_top3 += 1;
            if group == "B_open" {
                b_top3 += 1;
            }
        }
        println!(
            "[{group}] query='{query}' -> target={fname} rank={rank:?} sim={sim:.4} latency={q_ms:.2}ms"
        );
    }

    query_latencies.sort_by(|a, b| a.total_cmp(b));
    let p50 = query_latencies[query_latencies.len() / 2];
    let p95 = query_latencies[(query_latencies.len() * 95) / 100];
    let avg = query_latencies.iter().sum::<f64>() / (query_latencies.len() as f64);
    println!(
        "SUMMARY: total_top1={}/{} total_top3={}/{} a_ooc_top1={}/5 b_open_top1={}/10 b_open_top3={}/10 query_avg={:.2}ms p50={:.2}ms p95={:.2}ms",
        hit_top1,
        cases.len(),
        hit_top3,
        cases.len(),
        a_ooc_top1,
        b_top1,
        b_top3,
        avg,
        p50,
        p95
    );

    unload_cached_bge_model();
    std::env::remove_var("WISPSEEK_BGE_MODEL");
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&db_dir);
    assert!(
        hit_top1 >= 18,
        "expected >=18/20 Top-1 recall, got {hit_top1}/20"
    );
}
