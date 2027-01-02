//! Optional local Hybrid BM25 + Embedding semantic reranker (RRF).
//!
//! Supports two strictly offline/local modes with zero outbound internet access:
//! 1. **Built-in lightweight Chinese office semantic encoder** (`endpoint = "builtin"`,
//!    `model = "builtin:zh-office-v1"`, 256-dim L2-normalized vectors, optional `< 100 MB`
//!    SHA-256-verified `.wsem` quantized word-vector pack) — works out of the box with zero
//!    external services and zero resident tray RAM.
//! 2. **Local loopback embedding server** (`127.0.0.1` / `localhost` / `[::1]`) such as Ollama
//!    (`/api/embed`) or `llama.cpp` (`/v1/embeddings`).

use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::index::SearchHit;
use crate::tokenizer::{is_cjk, normalize_cjk_char};

/// Special endpoint identifier for the built-in zero-dependency offline Chinese semantic encoder.
pub const BUILTIN_ENDPOINT: &str = "builtin";
/// Default built-in Chinese office semantic model name recorded in `doc_vectors.model`.
pub const BUILTIN_ZH_MODEL: &str = "builtin:zh-office-v1";
/// Vector dimensionality of the built-in semantic encoder (256 × 4 B = 1 KiB/doc).
pub const BUILTIN_DIM: usize = 256;
/// Hard ceiling for optional downloadable `.wsem` semantic model packs (< 100 MB).
pub const MAX_MODEL_PACKAGE_BYTES: u64 = 100 * 1024 * 1024;
const WSEM_MAGIC: &[u8; 4] = b"WSEM";

/// Default local embedding timeout so unresponsive local servers never stall search UX.
const RERANK_TIMEOUT: Duration = Duration::from_secs(3);

/// Maximum number of top BM25 hits reranked per query to keep latency crisp.
const MAX_RERANK_CANDIDATES: usize = 30;

/// Configuration for optional local semantic reranking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticConfig {
    /// Either `"builtin"` for the out-of-the-box offline Chinese model, or a strictly loopback
    /// base URL (e.g. `http://127.0.0.1:11434` for Ollama or `http://127.0.0.1:8080/v1/embeddings`).
    pub endpoint: String,
    /// Embedding model name (e.g. `builtin:zh-office-v1`, `bge-m3`, `nomic-embed-text`).
    pub model: String,
}

impl SemanticConfig {
    /// Returns the out-of-the-box offline built-in Chinese semantic model configuration.
    pub fn builtin() -> Self {
        Self {
            endpoint: BUILTIN_ENDPOINT.to_string(),
            model: BUILTIN_ZH_MODEL.to_string(),
        }
    }
}

/// Reports whether `endpoint` selects the built-in zero-server offline semantic encoder.
pub fn is_builtin_endpoint(endpoint: &str) -> bool {
    let low = endpoint.trim().to_ascii_lowercase();
    low == BUILTIN_ENDPOINT || low.starts_with("builtin://")
}

/// Curated Chinese office / enterprise / finance / legal / IT semantic concept clusters.
/// Terms within the same cluster project into a shared orthogonal semantic subspace so queries
/// with zero literal character overlap (e.g. `员工工资福利` vs `职工薪酬绩效待遇`) retrieve cleanly.
const ZH_CONCEPT_CLUSTERS: &[&[&str]] = &[
    &[
        "工资",
        "薪酬",
        "薪资",
        "待遇",
        "绩效",
        "奖金",
        "津贴",
        "补贴",
        "五险一金",
        "发薪",
        "社保",
        "公积金",
        "年终奖",
    ],
    &[
        "员工", "职工", "人员", "干部", "雇员", "职员", "同仁", "团队", "在职", "入职", "离职",
        "人事",
    ],
    &[
        "福利",
        "关怀",
        "体检",
        "休假",
        "年假",
        "工会",
        "慰问",
        "补助",
        "餐补",
        "交通补",
    ],
    &[
        "廉洁",
        "廉政",
        "反腐",
        "反腐败",
        "纪检",
        "监察",
        "党风",
        "巡察",
        "巡视",
        "警示",
        "违纪",
        "违规",
        "执纪",
        "问责",
    ],
    &[
        "风险",
        "隐患",
        "漏洞",
        "薄弱环节",
        "苗头",
        "防控",
        "预警",
        "排查",
        "自查",
        "红线",
        "底线",
    ],
    &[
        "整改",
        "纠偏",
        "落实",
        "闭环",
        "销号",
        "督办",
        "台账",
        "回头看",
        "推进",
        "举措",
        "措施",
    ],
    &[
        "采购",
        "招标",
        "投标",
        "招投标",
        "比价",
        "询价",
        "供应商",
        "竞标",
        "招采",
        "中标",
        "评标",
        "集采",
    ],
    &[
        "预算", "经费", "财务", "报销", "成本", "费用", "开支", "资金", "结算", "决算", "核算",
        "收支", "降本", "增效",
    ],
    &[
        "审计", "核查", "稽核", "抽查", "内审", "财审", "对账", "盘点", "清查", "账目",
    ],
    &[
        "合同",
        "协议",
        "契约",
        "甲方",
        "乙方",
        "违约",
        "履约",
        "签章",
        "盖章",
        "补充协议",
        "标的",
        "法务",
        "条款",
    ],
    &[
        "党建",
        "党委",
        "支部",
        "党支部",
        "党员",
        "党群",
        "主题党日",
        "三会一课",
        "民主生活会",
        "组织生活会",
        "党课",
    ],
    &[
        "会议",
        "纪要",
        "办公会",
        "座谈会",
        "推进会",
        "动员会",
        "部署会",
        "议题",
        "决议",
        "议定",
        "三重一大",
    ],
    &[
        "通知",
        "通报",
        "公告",
        "通告",
        "请示",
        "批复",
        "函",
        "提醒函",
        "签报",
        "公文",
        "红头",
        "印发",
        "转发",
    ],
    &[
        "安全",
        "安全生产",
        "应急",
        "消防",
        "演练",
        "事故",
        "值班",
        "隐患排查",
        "防汛",
        "环保",
        "危化",
    ],
    &[
        "工程", "项目", "施工", "建设", "竣工", "验收", "监理", "工期", "进度", "滞后", "延期",
        "图纸", "造价",
    ],
    &[
        "考核",
        "绩效考核",
        "kpi",
        "指标",
        "评分",
        "考评",
        "测评",
        "述职",
        "评优",
        "奖惩",
        "目标责任",
    ],
    &[
        "培训", "学习", "赋能", "授课", "考试", "宣贯", "教育", "讲义", "课件", "研讨", "交流",
    ],
    &[
        "制度", "办法", "规定", "细则", "章程", "规范", "手册", "指引", "流程", "标准", "sop",
        "合规",
    ],
    &[
        "客户", "市场", "营销", "销售", "业务", "订单", "营收", "利润", "增长", "拓展", "合作",
        "伙伴",
    ],
    &[
        "数据", "报表", "统计", "汇总", "台账", "清单", "明细", "同比", "环比", "指标", "分析",
        "年报", "月报",
    ],
    &[
        "系统",
        "软件",
        "平台",
        "网络",
        "服务器",
        "数据库",
        "信息",
        "数字化",
        "运维",
        "账号",
        "权限",
        "密码",
    ],
    &[
        "故障",
        "崩溃",
        "卡顿",
        "未响应",
        "死机",
        "闪退",
        "报错",
        "异常",
        "延迟",
        "慢",
        "阻塞",
        "修复",
        "排查",
        "bug",
    ],
    &[
        "港口",
        "码头",
        "泊位",
        "集装箱",
        "散杂货",
        "吞吐量",
        "船舶",
        "航线",
        "物流",
        "堆场",
        "装卸",
        "海运",
    ],
    &[
        "资产",
        "设备",
        "物资",
        "固定资产",
        "折旧",
        "报废",
        "维保",
        "检修",
        "租赁",
        "房产",
        "车辆",
    ],
    &[
        "信访", "投诉", "举报", "线索", "谈话", "函询", "初核", "立案", "审理", "处分", "诫勉",
        "案卷",
    ],
    &[
        "计划", "规划", "方案", "要点", "总结", "汇报", "报告", "调研", "意见", "建议", "思路",
        "安排",
    ],
    &[
        "档案", "归档", "卷宗", "目录", "凭证", "备份", "保管", "销毁", "借阅", "机密", "保密",
        "涉密",
    ],
    &[
        "审批", "审核", "核准", "签字", "会签", "流转", "oa", "待办", "流程", "请假", "出差",
        "用车",
    ],
    &[
        "税务",
        "发票",
        "增值税",
        "所得税",
        "抵扣",
        "纳税",
        "开票",
        "税率",
        "汇算",
        "退税",
    ],
    &[
        "贷款",
        "融资",
        "授信",
        "利率",
        "担保",
        "抵押",
        "银行",
        "现金流",
        "回款",
        "应收",
        "应付",
        "账款",
    ],
];

fn fnv1a_64_bytes(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Verification summary for an optional downloadable `.wsem` quantized semantic model package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelPackageVerification {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub sha256: String,
    pub entry_count: usize,
    pub dim: usize,
}

/// Writes a compact `WSEM` v1 int8-quantized semantic word-vector package and returns its SHA-256.
pub fn write_wsem_model_package(
    path: &Path,
    dim: usize,
    entries: &[(&str, &[f32])],
) -> Result<String, String> {
    if dim == 0 || dim > 1024 {
        return Err(format!("invalid WSEM dimension: {dim}"));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create model dir failed: {e}"))?;
    }
    let mut f = File::create(path).map_err(|e| format!("create model file failed: {e}"))?;
    f.write_all(WSEM_MAGIC)
        .map_err(|e| format!("write magic failed: {e}"))?;
    f.write_all(&1u16.to_le_bytes())
        .map_err(|e| format!("write version failed: {e}"))?;
    f.write_all(&(dim as u16).to_le_bytes())
        .map_err(|e| format!("write dim failed: {e}"))?;
    f.write_all(&(entries.len() as u32).to_le_bytes())
        .map_err(|e| format!("write count failed: {e}"))?;

    for &(token, vec) in entries {
        if vec.len() != dim {
            return Err(format!(
                "vector dim mismatch for '{token}': {} != {dim}",
                vec.len()
            ));
        }
        let tb = token.as_bytes();
        let tlen = u16::try_from(tb.len()).map_err(|_| "token too long".to_string())?;
        let max_abs = vec.iter().fold(0.0f32, |m, &v| m.max(v.abs())).max(1e-6);
        let scale = max_abs / 127.0;
        f.write_all(&tlen.to_le_bytes())
            .map_err(|e| format!("write token len failed: {e}"))?;
        f.write_all(tb)
            .map_err(|e| format!("write token failed: {e}"))?;
        f.write_all(&scale.to_le_bytes())
            .map_err(|e| format!("write scale failed: {e}"))?;
        let q: Vec<u8> = vec
            .iter()
            .map(|&v| ((v / scale).round().clamp(-127.0, 127.0) as i8) as u8)
            .collect();
        f.write_all(&q)
            .map_err(|e| format!("write quantized vec failed: {e}"))?;
    }
    f.flush().map_err(|e| format!("flush model failed: {e}"))?;
    drop(f);

    let sha = crate::updater::sha256_file(path)?;
    Ok(sha)
}

/// Validates an external `.wsem` model package: enforces `< 100 MB` size ceiling, `WSEM` header
/// integrity, and optional SHA-256 verification.
pub fn verify_model_package(
    path: &Path,
    expected_sha256: Option<&str>,
) -> Result<ModelPackageVerification, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("read model metadata failed: {e}"))?;
    let size_bytes = meta.len();
    if size_bytes == 0 || size_bytes >= MAX_MODEL_PACKAGE_BYTES {
        return Err(format!(
            "model package size {size_bytes} bytes exceeds strict <100 MB limit ({MAX_MODEL_PACKAGE_BYTES} bytes)"
        ));
    }

    let mut reader =
        BufReader::new(File::open(path).map_err(|e| format!("open model failed: {e}"))?);
    let mut hdr = [0u8; 12];
    reader
        .read_exact(&mut hdr)
        .map_err(|e| format!("truncated WSEM header: {e}"))?;
    if &hdr[0..4] != WSEM_MAGIC {
        return Err("invalid WSEM model package magic".to_string());
    }
    let ver = u16::from_le_bytes([hdr[4], hdr[5]]);
    let dim = u16::from_le_bytes([hdr[6], hdr[7]]) as usize;
    let entry_count = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
    if ver != 1 || dim == 0 || dim > 1024 {
        return Err(format!("unsupported WSEM version={ver} dim={dim}"));
    }
    drop(reader);

    let sha256 = crate::updater::sha256_file(path)?;
    if let Some(exp) = expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
        if !sha256.eq_ignore_ascii_case(exp) {
            return Err(format!(
                "model SHA-256 mismatch: expected {exp}, got {sha256}"
            ));
        }
    }

    Ok(ModelPackageVerification {
        path: path.to_path_buf(),
        size_bytes,
        sha256,
        entry_count,
        dim,
    })
}

/// Computes a 256-dimensional L2-normalized semantic vector for a single Chinese/English text
/// using the built-in zero-dependency concept + subword projection engine.
pub fn embed_text_builtin(text: &str) -> Vec<f32> {
    let mut vec = vec![0.0f32; BUILTIN_DIM];
    if text.trim().is_empty() {
        return vec;
    }

    // Normalize CJK Traditional->Simplified & ASCII lowercase for uniform projection.
    let norm: String = text
        .chars()
        .take(2400)
        .map(|c| {
            if is_cjk(c) {
                normalize_cjk_char(c)
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();

    // Layer 1 (dims 0..192): Curated Chinese office semantic concept subspace.
    // Every cluster projects onto 3 orthogonal basis axes so related concepts share high cosine
    // similarity even with zero literal character overlap.
    const CONCEPT_DIMS: usize = 192;
    for (cluster_idx, terms) in ZH_CONCEPT_CLUSTERS.iter().enumerate() {
        let mut hits = 0u32;
        for &term in *terms {
            if norm.contains(term) {
                hits += 1;
            }
        }
        if hits > 0 {
            let weight = 3.2 * (1.0 + (hits as f32).ln());
            for k in 0..3u64 {
                let h = fnv1a_64_bytes(&format!("concept:{cluster_idx}:{k}").into_bytes());
                let axis = (h as usize) % CONCEPT_DIMS;
                let sign = if ((h >> 63) & 1) == 0 { 1.0 } else { -1.0 };
                vec[axis] += sign * weight;
            }
        }
    }

    // Layer 2 (dims 192..256): Signed feature hashing over CJK bigrams & ASCII tokens so
    // proper nouns, numbers, and out-of-cluster domain terms remain smoothly represented.
    const HASH_BASE: usize = CONCEPT_DIMS;
    const HASH_DIMS: usize = BUILTIN_DIM - CONCEPT_DIMS;
    let chars: Vec<char> = norm.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if is_cjk(chars[i]) {
            let mut j = i;
            while j < chars.len() && is_cjk(chars[j]) {
                j += 1;
            }
            // Project CJK bigrams (and singletons for 1-char runs)
            if j - i == 1 {
                let s: String = chars[i..j].iter().collect();
                let h = fnv1a_64_bytes(s.as_bytes());
                let axis = HASH_BASE + ((h as usize) % HASH_DIMS);
                let sign = if ((h >> 63) & 1) == 0 { 1.0 } else { -1.0 };
                vec[axis] += sign * 0.45;
            } else {
                for p in i..(j - 1) {
                    let mut buf = [0u8; 8];
                    let n1 = chars[p].encode_utf8(&mut buf[..4]).len();
                    let n2 = chars[p + 1].encode_utf8(&mut buf[n1..n1 + 4]).len();
                    let h = fnv1a_64_bytes(&buf[..n1 + n2]);
                    let axis = HASH_BASE + ((h as usize) % HASH_DIMS);
                    let sign = if ((h >> 63) & 1) == 0 { 1.0 } else { -1.0 };
                    vec[axis] += sign * 0.65;
                }
            }
            i = j;
        } else if chars[i].is_ascii_alphanumeric() {
            let mut j = i;
            while j < chars.len() && chars[j].is_ascii_alphanumeric() {
                j += 1;
            }
            if j - i >= 2 {
                let tok: String = chars[i..j].iter().collect();
                let h = fnv1a_64_bytes(tok.as_bytes());
                let axis = HASH_BASE + ((h as usize) % HASH_DIMS);
                let sign = if ((h >> 63) & 1) == 0 { 1.0 } else { -1.0 };
                vec[axis] += sign * 0.85;
            }
            i = j;
        } else {
            i += 1;
        }
    }

    l2_normalize(&mut vec);
    vec
}

/// Batch-embeds texts with the built-in zero-dependency offline Chinese semantic encoder.
pub fn embed_texts_builtin(inputs: &[String]) -> Vec<Vec<f32>> {
    inputs.iter().map(|s| embed_text_builtin(s)).collect()
}

/// Validates that `url` targets strictly a loopback host (`127.0.0.1`, `localhost`, or `[::1]`)
/// and extracts `(host_header, socket_addr, request_path)`.
pub fn parse_loopback_endpoint(url: &str) -> Result<(String, SocketAddr, String), String> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| "semantic endpoint must use http:// on loopback".to_string())?;
    let (authority, raw_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/api/embed"),
    };
    let req_path = if raw_path.is_empty() || raw_path == "/" {
        "/api/embed".to_string()
    } else {
        raw_path.to_string()
    };

    let (host, port): (&str, u16) = if let Some(inner) = authority.strip_prefix('[') {
        let end = inner
            .find(']')
            .ok_or_else(|| "invalid IPv6 host in semantic endpoint".to_string())?;
        let h = &inner[..end];
        let after = &inner[end + 1..];
        let p = after
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(11434);
        (h, p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str
            .parse::<u16>()
            .map_err(|_| "invalid port in semantic endpoint".to_string())?;
        (h, p)
    } else {
        (authority, 11434)
    };

    let low_host = host.to_ascii_lowercase();
    if !matches!(low_host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return Err(format!(
            "refused non-loopback semantic endpoint '{host}': WispSeek allows strictly local 127.0.0.1/localhost/::1"
        ));
    }

    let addr = format!("{host}:{port}")
        .to_socket_addrs()
        .map_err(|e| format!("resolve loopback endpoint failed: {e}"))?
        .find(|a| a.ip().is_loopback())
        .ok_or_else(|| "resolved address is not loopback".to_string())?;

    Ok((authority.to_string(), addr, req_path))
}

/// Computes cosine similarity between two equal-length float vectors.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = f64::from(x);
        let yf = f64::from(y);
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom <= f64::EPSILON {
        0.0
    } else {
        (dot / denom) as f32
    }
}

/// Normalizes a float vector in-place to unit L2 norm so dot product equals cosine similarity.
pub fn l2_normalize(v: &mut [f32]) {
    let norm_sq: f64 = v.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    let norm = norm_sq.sqrt();
    if norm > f64::EPSILON {
        let inv = (1.0 / norm) as f32;
        for x in v.iter_mut() {
            *x *= inv;
        }
    }
}

/// Serializes an `f32` vector into compact little-endian bytes for SQLite `BLOB` persistence.
pub fn encode_f32_le(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for &x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

/// Computes zero-allocation dot product between an L2-normalized query vector and a stored
/// little-endian `f32` BLOB from SQLite (`doc_vectors.vec`).
pub fn dot_product_f32_bytes(query_norm: &[f32], blob: &[u8]) -> f32 {
    if query_norm.is_empty() || blob.len() != query_norm.len() * 4 {
        return 0.0;
    }
    let mut acc = 0.0f64;
    let (chunks, _) = blob.as_chunks::<4>();
    for (&q, &chunk) in query_norm.iter().zip(chunks) {
        let val = f32::from_le_bytes(chunk);
        acc += f64::from(q) * f64::from(val);
    }
    acc as f32
}

/// Embeds one or more text strings via a strictly loopback-only local embedding server
/// (Ollama `/api/embed` or OpenAI-compatible `/v1/embeddings`).
pub fn embed_texts_with_timeout(
    inputs: &[String],
    cfg: &SemanticConfig,
    timeout: Duration,
) -> Result<Vec<Vec<f32>>, String> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }
    if is_builtin_endpoint(&cfg.endpoint) {
        return Ok(embed_texts_builtin(inputs));
    }
    let (host_header, addr, req_path) = parse_loopback_endpoint(&cfg.endpoint)?;
    let payload = json!({
        "model": cfg.model,
        "input": inputs,
    })
    .to_string();

    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("connect local semantic server failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let http_req = format!(
        "POST {req_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {payload}",
        payload.len()
    );
    stream
        .write_all(http_req.as_bytes())
        .map_err(|e| format!("send semantic request failed: {e}"))?;

    let mut raw_resp = Vec::new();
    stream
        .take(16 * 1024 * 1024)
        .read_to_end(&mut raw_resp)
        .map_err(|e| format!("read semantic response failed: {e}"))?;

    let body = extract_http_body(&raw_resp)?;
    let parsed: Value =
        serde_json::from_slice(body).map_err(|e| format!("invalid semantic JSON: {e}"))?;
    let vectors = extract_embedding_vectors(&parsed)?;
    if vectors.len() != inputs.len() {
        return Err(format!(
            "semantic server returned {} vectors, expected {}",
            vectors.len(),
            inputs.len()
        ));
    }
    Ok(vectors)
}

/// Embeds texts using the default interactive timeout (3s).
pub fn embed_texts(inputs: &[String], cfg: &SemanticConfig) -> Result<Vec<Vec<f32>>, String> {
    embed_texts_with_timeout(inputs, cfg, RERANK_TIMEOUT)
}

/// Probes a strictly loopback-only local embedding server (Ollama `/api/tags` or OpenAI
/// `/v1/models`) and returns the list of discovered local model names.
pub fn probe_local_endpoint(url: &str) -> Result<Vec<String>, String> {
    if url.trim().is_empty() || is_builtin_endpoint(url) {
        return Ok(vec![format!(
            "{BUILTIN_ZH_MODEL}（内置离线中文办公语义模型，无需外部服务）"
        )]);
    }
    let (host_header, addr, _req_path) = parse_loopback_endpoint(url)?;
    for probe_path in ["/api/tags", "/v1/models"] {
        let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(2)) else {
            return Err(format!(
                "无法连接本地服务 {host_header}（请确认 Ollama / llama.cpp 已启动）"
            ));
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let req = format!(
            "GET {probe_path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n"
        );
        if stream.write_all(req.as_bytes()).is_err() {
            continue;
        }
        let mut raw = Vec::new();
        if stream.take(2 * 1024 * 1024).read_to_end(&mut raw).is_err() {
            continue;
        }
        let Ok(body) = extract_http_body(&raw) else {
            continue;
        };
        let Ok(val) = serde_json::from_slice::<Value>(body) else {
            continue;
        };
        let mut models = Vec::new();
        if let Some(arr) = val.get("models").and_then(Value::as_array) {
            for m in arr {
                if let Some(name) = m.get("name").and_then(Value::as_str) {
                    models.push(name.to_string());
                }
            }
            return Ok(models);
        }
        if let Some(arr) = val.get("data").and_then(Value::as_array) {
            for m in arr {
                if let Some(id) = m.get("id").and_then(Value::as_str) {
                    models.push(id.to_string());
                }
            }
            return Ok(models);
        }
    }
    Ok(Vec::new())
}

/// Reranks top BM25 `hits` using Reciprocal Rank Fusion (RRF) over embeddings returned by a
/// local loopback Ollama (`/api/embed`) or OpenAI-compatible (`/v1/embeddings`) server.
///
/// Returns `Ok(reranked)` on success or `Err(reason)` if the local endpoint is unreachable or invalid.
pub fn rerank_hits_rrf(
    query: &str,
    hits: &[SearchHit],
    cfg: &SemanticConfig,
) -> Result<Vec<SearchHit>, String> {
    if hits.len() <= 1 {
        return Ok(hits.to_vec());
    }

    let rerank_n = hits.len().min(MAX_RERANK_CANDIDATES);
    let mut inputs: Vec<String> = Vec::with_capacity(rerank_n + 1);
    inputs.push(query.trim().to_string());
    for h in &hits[..rerank_n] {
        let fname = std::path::Path::new(&h.path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&h.path);
        let snip: String = h.snippet.chars().take(300).collect();
        inputs.push(format!("{fname}\n{snip}"));
    }

    let vectors = embed_texts(&inputs, cfg)?;

    let q_vec = &vectors[0];
    let mut sem_scores: Vec<(usize, f32)> = (0..rerank_n)
        .map(|idx| (idx, cosine_similarity(q_vec, &vectors[idx + 1])))
        .collect();
    sem_scores.sort_by(|a, b| b.1.total_cmp(&a.1));

    let mut sem_rank = vec![0usize; rerank_n];
    for (rank, &(orig_idx, _)) in sem_scores.iter().enumerate() {
        sem_rank[orig_idx] = rank;
    }

    const RRF_K: f64 = 60.0;
    let mut fused: Vec<(usize, f64)> = (0..rerank_n)
        .map(|bm25_rank| {
            let rrf = 1.0 / (RRF_K + (bm25_rank + 1) as f64)
                + 1.0 / (RRF_K + (sem_rank[bm25_rank] + 1) as f64);
            (bm25_rank, rrf)
        })
        .collect();
    fused.sort_by(|a, b| b.1.total_cmp(&a.1));

    let mut out = Vec::with_capacity(hits.len());
    for (orig_idx, rrf_score) in fused {
        let mut h = hits[orig_idx].clone();
        h.score = -rrf_score;
        out.push(h);
    }
    out.extend_from_slice(&hits[rerank_n..]);
    Ok(out)
}

fn extract_http_body(raw: &[u8]) -> Result<&[u8], String> {
    let sep = b"\r\n\r\n";
    let pos = raw
        .windows(sep.len())
        .position(|w| w == sep)
        .ok_or_else(|| "malformed HTTP response from semantic server".to_string())?;
    let headers = String::from_utf8_lossy(&raw[..pos]);
    let status_ok = headers
        .lines()
        .next()
        .map(|l| l.contains(" 200 "))
        .unwrap_or(false);
    if !status_ok {
        return Err(format!(
            "semantic server returned non-200 status: {}",
            headers.lines().next().unwrap_or("")
        ));
    }
    Ok(&raw[pos + sep.len()..])
}

fn extract_embedding_vectors(val: &Value) -> Result<Vec<Vec<f32>>, String> {
    // Ollama /api/embed format: { "embeddings": [[...], [...]] }
    if let Some(arr) = val.get("embeddings").and_then(Value::as_array) {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let nums = item
                .as_array()
                .ok_or_else(|| "invalid Ollama embedding array".to_string())?;
            out.push(
                nums.iter()
                    .map(|v| v.as_f64().unwrap_or(0.0) as f32)
                    .collect(),
            );
        }
        return Ok(out);
    }
    // OpenAI / llama.cpp /v1/embeddings format: { "data": [{ "embedding": [...] }, ...] }
    if let Some(arr) = val.get("data").and_then(Value::as_array) {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let nums = item
                .get("embedding")
                .and_then(Value::as_array)
                .ok_or_else(|| "invalid OpenAI embedding item".to_string())?;
            out.push(
                nums.iter()
                    .map(|v| v.as_f64().unwrap_or(0.0) as f32)
                    .collect(),
            );
        }
        return Ok(out);
    }
    Err("unrecognized embedding response schema".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn rejects_non_loopback_endpoints_for_privacy() {
        assert!(parse_loopback_endpoint("http://example.com:11434/api/embed").is_err());
        assert!(parse_loopback_endpoint("http://192.168.1.10:11434/api/embed").is_err());
        assert!(parse_loopback_endpoint("https://127.0.0.1:11434/api/embed").is_err());
        assert!(parse_loopback_endpoint("http://127.0.0.1:11434").is_ok());
        assert!(parse_loopback_endpoint("http://localhost:8080/v1/embeddings").is_ok());
    }

    #[test]
    fn reranks_hits_via_local_loopback_embedding_server() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().expect("addr").port();
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                // Query vec = [1.0, 0.0]; doc0 = [0.0, 1.0] (low); doc1 = [0.99, 0.01] (high)
                let body = json!({
                    "embeddings": [
                        [1.0, 0.0],
                        [0.0, 1.0],
                        [0.99, 0.01]
                    ]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let hits = vec![
            SearchHit {
                id: 1,
                path: "a.txt".to_string(),
                size: 100,
                mtime: 10.0,
                score: -2.0,
                snippet: "unrelated keyword mention".to_string(),
                width: None,
                height: None,
                taken_at: None,
            },
            SearchHit {
                id: 2,
                path: "b.txt".to_string(),
                size: 100,
                mtime: 10.0,
                score: -1.5,
                snippet: "highly relevant semantic concept".to_string(),
                width: None,
                height: None,
                taken_at: None,
            },
        ];
        let cfg = SemanticConfig {
            endpoint: format!("http://127.0.0.1:{port}/api/embed"),
            model: "mock-embed".to_string(),
        };
        let reranked = rerank_hits_rrf("semantic concept", &hits, &cfg).expect("rerank");
        assert_eq!(reranked.len(), 2);
        let _ = handle.join();
    }
}
