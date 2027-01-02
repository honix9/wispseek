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
    /// Returns the lightweight 64-cluster built-in Chinese office semantic model configuration.
    pub fn builtin() -> Self {
        Self {
            endpoint: BUILTIN_ENDPOINT.to_string(),
            model: BUILTIN_ZH_MODEL.to_string(),
        }
    }

    /// Returns the Full Edition offline neural INT8 BGE model configuration.
    pub fn builtin_bge() -> Self {
        Self {
            endpoint: BUILTIN_ENDPOINT.to_string(),
            model: crate::bge_int8::BUILTIN_BGE_MODEL.to_string(),
        }
    }

    /// Returns the best available offline built-in semantic model for the current installation:
    /// `builtin:bge-small-zh-v1.5-int8` when the Full Edition model file is installed, or
    /// `builtin:zh-office-v1` (lightweight 64-cluster concept semantics) on Lite Edition.
    pub fn builtin_auto() -> Self {
        if crate::bge_int8::is_bge_model_available() {
            Self::builtin_bge()
        } else {
            Self::builtin()
        }
    }
}

/// Returns the default built-in model identifier for the current installation.
pub fn default_builtin_model() -> &'static str {
    if crate::bge_int8::is_bge_model_available() {
        crate::bge_int8::BUILTIN_BGE_MODEL
    } else {
        BUILTIN_ZH_MODEL
    }
}

/// Reports whether `endpoint` selects the built-in zero-server offline semantic encoder.
pub fn is_builtin_endpoint(endpoint: &str) -> bool {
    let low = endpoint.trim().to_ascii_lowercase();
    low == BUILTIN_ENDPOINT || low.starts_with("builtin://")
}

/// Curated Chinese office / enterprise / finance / legal / HR / admin / IT concept clusters (64 clusters).
/// Terms within the same cluster project onto 3 dedicated orthogonal basis axes in dims `0..192`
/// (`64 * 3 = 192`, zero cross-cluster axis collision) so zero-overlap queries inside a cluster
/// retrieve cleanly while keeping out-of-cluster noise strictly zero.
pub const BUILTIN_CLUSTER_COUNT: usize = ZH_CONCEPT_CLUSTERS.len();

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
    // --- Expanded clusters 30..63 (high-frequency office/HR/admin/IT/finance/safety scenarios) ---
    // 30: 辞退 / 解除劳动合同
    &[
        "辞退",
        "解除劳动合同",
        "开除",
        "解雇",
        "劝退",
        "经济补偿",
        "离职补偿",
        "违纪解除",
        "解除聘用",
        "辞退通知",
    ],
    // 31: 裁员 / 组织精简
    &[
        "裁员",
        "精简",
        "组织架构精简",
        "岗位优化",
        "分流",
        "减员",
        "缩编",
        "人员优化",
        "转岗分流",
        "末位淘汰",
    ],
    // 32: 涨薪 / 调薪晋档
    &[
        "涨薪",
        "调薪",
        "加薪",
        "薪酬调整",
        "职级调整",
        "薪档",
        "薪级",
        "晋升",
        "普调",
        "调资",
    ],
    // 33: 停电 / 供电故障
    &[
        "停电",
        "断电",
        "电力中断",
        "供电故障",
        "配电室",
        "备用电源",
        "柴油发电",
        "发电机",
        "拉闸",
        "限电",
    ],
    // 34: 搬家 / 办公迁址
    &[
        "搬家",
        "迁址",
        "搬迁",
        "新大楼",
        "工位调整",
        "办公场所",
        "乔迁",
        "腾退",
        "整体搬迁",
        "场地变更",
    ],
    // 35: 请假 / 休假考勤
    &[
        "请假",
        "年假",
        "病假",
        "事假",
        "调休",
        "产假",
        "婚假",
        "陪产假",
        "丧假",
        "销假",
        "假条",
        "考勤",
    ],
    // 36: 加班 / 值班倒班
    &[
        "加班",
        "值班",
        "倒班",
        "延时工作",
        "周末值守",
        "节假日值守",
        "夜班",
        "加班费",
        "补休",
        "轮班",
    ],
    // 37: 出差 / 差旅商旅
    &[
        "出差",
        "差旅",
        "商旅",
        "外派",
        "机票",
        "高铁",
        "住宿",
        "公出",
        "差旅费",
        "差补",
    ],
    // 38: 会议纪要 / 议定记录
    &[
        "会议纪要",
        "议定事项",
        "会签纪要",
        "办公会记录",
        "党委会纪要",
        "总办会纪要",
        "会议记录",
        "备忘录",
        "决定事项",
        "纪要印发",
    ],
    // 39: 合同到期 / 续签终止
    &[
        "合同到期",
        "续签",
        "续约",
        "履约期满",
        "到期提醒",
        "终止协议",
        "解除合同",
        "期满",
        "自动续期",
        "合同终止",
    ],
    // 40: 设备维修 / 报修保养
    &[
        "设备维修",
        "报修",
        "抢修",
        "保养",
        "备件",
        "更换配件",
        "设备故障",
        "维修单",
        "巡检维修",
        "大修",
    ],
    // 41: 网络故障 / 断网异常
    &[
        "网络故障",
        "断网",
        "内网中断",
        "宽带异常",
        "路由故障",
        "vpn",
        "掉线",
        "丢包",
        "交换机",
        "局域网",
    ],
    // 42: 账号权限 / 开通重置
    &[
        "账号权限",
        "开通账号",
        "权限申请",
        "角色分配",
        "密码重置",
        "销户",
        "禁用账号",
        "授权",
        "管理员权限",
        "单点登录",
    ],
    // 43: 数据备份 / 容灾恢复
    &[
        "数据备份",
        "容灾",
        "异地备份",
        "快照",
        "恢复演练",
        "冷备",
        "热备",
        "定时备份",
        "数据恢复",
        "灾备",
    ],
    // 44: 项目延期 / 工期滞后
    &[
        "项目延期",
        "工期滞后",
        "进度延误",
        "逾期",
        "超期",
        "顺延",
        "未按期",
        "延误说明",
        "赶工",
        "节点滞后",
    ],
    // 45: 预算超支 / 费用超标
    &[
        "预算超支",
        "费用超标",
        "超预算",
        "资金缺口",
        "成本突破",
        "超额开支",
        "超支说明",
        "追加预算",
        "预算调整",
        "超限",
    ],
    // 46: 验收通过 / 竣工结项
    &[
        "验收通过",
        "竣工验收",
        "终验",
        "初验",
        "交付验收",
        "评审通过",
        "结项",
        "验收合格",
        "验收报告",
        "完工验收",
    ],
    // 47: 整改落实 / 闭环销号
    &[
        "整改落实",
        "整改销号",
        "闭环整改",
        "问题清零",
        "纠偏落实",
        "整改台账",
        "整改报告",
        "立行立改",
        "逐项销号",
        "整改完成",
    ],
    // 48: 安全生产 / 作业安全
    &[
        "安全生产",
        "作业安全",
        "动火作业",
        "高空作业",
        "受限空间",
        "安全责任",
        "安全操作",
        "防事故",
        "违章作业",
        "班前会",
    ],
    // 49: 应急演练 / 防汛消防
    &[
        "应急演练",
        "防汛抗台",
        "消防演练",
        "突发事件",
        "应急预案",
        "抢险救灾",
        "疏散演练",
        "应急物资",
        "应急处置",
        "防灾减灾",
    ],
    // 50: 费用核销 / 冲账凭单
    &[
        "报销",
        "核销",
        "冲账",
        "凭单",
        "原始凭证",
        "报销单",
        "费用核销",
        "冲抵",
        "备用金",
        "借款核销",
    ],
    // 51: 入职 / 转正试用
    &[
        "入职",
        "转正",
        "试用期",
        "录用",
        "offer",
        "报到",
        "导师制",
        "入职体检",
        "新员工",
        "转正答辩",
    ],
    // 52: 招聘 / 面试录用
    &[
        "招聘",
        "面试",
        "简历",
        "校招",
        "社招",
        "笔试",
        "背调",
        "岗位需求",
        "编制申请",
        "猎头",
    ],
    // 53: 印章 / 公章用印
    &[
        "印章",
        "公章",
        "用印",
        "合同章",
        "财务章",
        "法人章",
        "用印申请",
        "刻章",
        "印鉴",
        "骑缝章",
    ],
    // 54: 公务用车 / 派车调度
    &[
        "公务车",
        "派车",
        "用车申请",
        "油费",
        "etc",
        "过路费",
        "车辆调度",
        "私车公用",
        "年检",
        "车险",
    ],
    // 55: 食堂 / 就餐餐饮
    &[
        "食堂",
        "菜谱",
        "就餐",
        "餐卡",
        "伙食",
        "食品留样",
        "餐饮安全",
        "工作餐",
        "客饭",
        "饭补",
    ],
    // 56: 物业 / 后勤水电
    &[
        "物业",
        "保洁",
        "空调",
        "供暖",
        "电梯",
        "水电",
        "门禁",
        "安保",
        "绿化",
        "办公环境",
    ],
    // 57: 招投标异常 / 废标流标
    &[
        "废标",
        "流标",
        "围标",
        "串标",
        "质疑",
        "资格预审",
        "单一来源",
        "竞争性谈判",
        "磋商",
        "中标候选",
    ],
    // 58: 诉讼 / 仲裁纠纷
    &[
        "诉讼",
        "仲裁",
        "律师函",
        "纠纷",
        "起诉",
        "应诉",
        "判决",
        "调解",
        "执行异议",
        "法律意见书",
    ],
    // 59: 知识产权 / 专利软著
    &[
        "知识产权",
        "专利",
        "商标",
        "版权",
        "软著",
        "著作权",
        "侵权",
        "发明专利",
        "实用新型",
        "技术秘密",
    ],
    // 60: 环保 / 节能减排
    &[
        "排污",
        "碳排放",
        "双碳",
        "节能",
        "减排",
        "危废",
        "固废",
        "环评",
        "废水",
        "废气",
    ],
    // 61: 信息安全 / 等保防钓鱼
    &[
        "信息安全",
        "网络安全",
        "数据泄露",
        "等保",
        "钓鱼邮件",
        "弱口令",
        "渗透测试",
        "漏洞扫描",
        "防火墙",
        "终端安全",
    ],
    // 62: 发票作废 / 红冲数电票
    &[
        "红冲",
        "发票作废",
        "专票",
        "普票",
        "电子发票",
        "数电票",
        "红字信息表",
        "验真",
        "勾选认证",
        "错票",
    ],
    // 63: 外包 / 劳务派遣
    &[
        "外包",
        "劳务派遣",
        "驻场",
        "第三方服务",
        "服务商",
        "承揽",
        "外协",
        "劳务费",
        "运维外包",
        "人力外包",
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
    let mut prefix = [0u8; 6];
    reader
        .read_exact(&mut prefix)
        .map_err(|e| format!("truncated WSEM header: {e}"))?;
    if &prefix[0..4] != WSEM_MAGIC {
        return Err("invalid WSEM model package magic".to_string());
    }
    let ver = u16::from_le_bytes([prefix[4], prefix[5]]);
    let (dim, entry_count) = match ver {
        1 => {
            let mut rest = [0u8; 6];
            reader
                .read_exact(&mut rest)
                .map_err(|e| format!("truncated WSEM v1 header: {e}"))?;
            let dim = u16::from_le_bytes([rest[0], rest[1]]) as usize;
            let entry_count = u32::from_le_bytes([rest[2], rest[3], rest[4], rest[5]]) as usize;
            if dim == 0 || dim > 1024 {
                return Err(format!("unsupported WSEM v1 dim={dim}"));
            }
            (dim, entry_count)
        }
        2 => {
            let h2 = crate::bge_int8::read_wsem_v2_header_after_version(&mut reader)?;
            (h2.hidden_size, h2.vocab_size)
        }
        _ => return Err(format!("unsupported WSEM version={ver}")),
    };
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
    // All 64 clusters map to 3 dedicated non-overlapping orthogonal axes (`cluster_idx * 3 + k`),
    // eliminating cross-cluster hash collisions while preserving high cosine similarity inside each cluster.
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
            for k in 0..3usize {
                let h = fnv1a_64_bytes(&format!("concept:{cluster_idx}:{k}").into_bytes());
                let axis = if cluster_idx * 3 + k < CONCEPT_DIMS {
                    cluster_idx * 3 + k
                } else {
                    (h as usize) % CONCEPT_DIMS
                };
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

/// Magic header identifying compact symmetric INT8 quantized vector BLOBs (`Q8` + `f32` scale
/// + `dim` `i8` values = `6 + dim` bytes, ~74.7% smaller than `f32` with `>0.9999` cosine parity).
pub const COMPACT_VEC_Q8_MAGIC: &[u8; 2] = b"Q8";

/// Serializes an `f32` vector into compact little-endian bytes for SQLite `BLOB` persistence.
pub fn encode_f32_le(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for &x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

/// Serializes a normalized `f32` vector into compact symmetric INT8 format (`6 + dim` bytes),
/// cutting `doc_vectors` SQLite storage by ~75% while preserving `>0.9999` cosine similarity
/// and remaining 100% backward-compatible with existing `f32` BLOBs (`schema_version = 3`).
pub fn encode_compact_i8_vec(v: &[f32]) -> Vec<u8> {
    if v.len() < 16 {
        return encode_f32_le(v);
    }
    let mut max_abs = 0.0f32;
    for &x in v {
        let a = x.abs();
        if a > max_abs {
            max_abs = a;
        }
    }
    let scale = if max_abs < 1e-12 {
        0.0f32
    } else {
        max_abs / 127.0
    };
    let inv_scale = if scale > 0.0 { 127.0 / max_abs } else { 0.0 };
    let mut out = Vec::with_capacity(6 + v.len());
    out.extend_from_slice(COMPACT_VEC_Q8_MAGIC);
    out.extend_from_slice(&scale.to_le_bytes());
    for &x in v {
        let q = (x * inv_scale).round().clamp(-127.0, 127.0) as i8;
        out.push(q as u8);
    }
    out
}

/// Computes zero-allocation dot product between an L2-normalized query vector and a stored
/// vector BLOB from SQLite (`doc_vectors.vec`), transparently supporting both legacy
/// little-endian `f32` BLOBs (`dim * 4` bytes) and compact `Q8` INT8 BLOBs (`6 + dim` bytes).
pub fn dot_product_f32_bytes(query_norm: &[f32], blob: &[u8]) -> f32 {
    if query_norm.is_empty() {
        return 0.0;
    }
    if blob.len() == query_norm.len() + 6 && &blob[0..2] == COMPACT_VEC_Q8_MAGIC {
        let scale = f32::from_le_bytes([blob[2], blob[3], blob[4], blob[5]]);
        if scale == 0.0 {
            return 0.0;
        }
        let q_bytes = &blob[6..];
        #[cfg(target_arch = "x86_64")]
        {
            if query_norm.len() >= 16 && std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 availability verified above; query_norm.len() == q_bytes.len().
                return unsafe { dot_product_q8_avx2(query_norm, q_bytes) } * scale;
            }
        }
        return dot_product_q8_scalar(query_norm, q_bytes) * scale;
    }
    if blob.len() != query_norm.len() * 4 {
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

#[inline]
fn dot_product_q8_scalar(query_norm: &[f32], q_bytes: &[u8]) -> f32 {
    let mut acc = 0.0f64;
    for (&q, &b) in query_norm.iter().zip(q_bytes.iter()) {
        acc += f64::from(q) * f64::from(b as i8);
    }
    acc as f32
}

/// 16-wide dual-accumulator AVX2 `f32 × i8` dot product for compact `Q8` vector scoring.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dot_product_q8_avx2(query_norm: &[f32], q_bytes: &[u8]) -> f32 {
    use std::arch::x86_64::*;

    let n = query_norm.len();
    let simd_n = n & !15;
    let q_ptr = query_norm.as_ptr();
    let b_ptr = q_bytes.as_ptr();

    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i < simd_n {
        let q0 = _mm256_loadu_ps(q_ptr.add(i));
        let b0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
            b_ptr.add(i) as *const __m128i
        )));
        acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(q0, b0));

        let q1 = _mm256_loadu_ps(q_ptr.add(i + 8));
        let b1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
            b_ptr.add(i + 8) as *const __m128i
        )));
        acc1 = _mm256_add_ps(acc1, _mm256_mul_ps(q1, b1));
        i += 16;
    }

    let sum256 = _mm256_add_ps(acc0, acc1);
    let hi = _mm256_extractf128_ps::<1>(sum256);
    let lo = _mm256_castps256_ps128(sum256);
    let sum128 = _mm_add_ps(lo, hi);
    let shuf = _mm_movehdup_ps(sum128);
    let sums = _mm_add_ps(sum128, shuf);
    let shuf2 = _mm_movehl_ps(shuf, sums);
    let mut total = _mm_cvtss_f32(_mm_add_ss(sums, shuf2));

    while i < n {
        total += *q_ptr.add(i) * f32::from(*b_ptr.add(i) as i8);
        i += 1;
    }
    total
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
        if cfg.model == crate::bge_int8::BUILTIN_BGE_MODEL {
            let model = crate::bge_int8::get_or_load_bge_model()?;
            return Ok(model.embed_batch(inputs));
        }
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

/// Embeds a single search query, applying BGE's official Chinese retrieval query prefix when
/// using the bundled INT8 BGE neural model.
pub fn embed_query(query: &str, cfg: &SemanticConfig) -> Result<Vec<f32>, String> {
    if is_builtin_endpoint(&cfg.endpoint) && cfg.model == crate::bge_int8::BUILTIN_BGE_MODEL {
        let model = crate::bge_int8::get_or_load_bge_model()?;
        return Ok(model.embed_query(query));
    }
    let mut vecs = embed_texts(&[query.trim().to_string()], cfg)?;
    Ok(vecs.pop().unwrap_or_default())
}

/// Probes a strictly loopback-only local embedding server (Ollama `/api/tags` or OpenAI
/// `/v1/models`) and returns the list of discovered local model names.
pub fn probe_local_endpoint(url: &str) -> Result<Vec<String>, String> {
    if url.trim().is_empty() || is_builtin_endpoint(url) {
        if crate::bge_int8::is_bge_model_available() {
            return Ok(vec![
                format!(
                    "{}（内置离线 INT8 中文向量模型，Full 版开箱即用）",
                    crate::bge_int8::BUILTIN_BGE_MODEL
                ),
                format!("{BUILTIN_ZH_MODEL}（轻量概念语义，64 组办公同义词）"),
            ]);
        }
        return Ok(vec![format!(
            "{BUILTIN_ZH_MODEL}（Lite 版轻量概念语义，无需外部服务）"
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
    let mut doc_inputs: Vec<String> = Vec::with_capacity(rerank_n);
    for h in &hits[..rerank_n] {
        let fname = std::path::Path::new(&h.path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&h.path);
        let snip: String = h.snippet.chars().take(300).collect();
        doc_inputs.push(format!("{fname}\n{snip}"));
    }

    let (q_vec, doc_vecs) =
        if is_builtin_endpoint(&cfg.endpoint) && cfg.model == crate::bge_int8::BUILTIN_BGE_MODEL {
            let qv = embed_query(query, cfg)?;
            let dvs = embed_texts(&doc_inputs, cfg)?;
            (qv, dvs)
        } else {
            let mut inputs = Vec::with_capacity(rerank_n + 1);
            inputs.push(query.trim().to_string());
            inputs.extend(doc_inputs);
            let mut all = embed_texts(&inputs, cfg)?;
            let qv = all.remove(0);
            (qv, all)
        };

    let mut sem_scores: Vec<(usize, f32)> = (0..rerank_n)
        .map(|idx| (idx, cosine_similarity(&q_vec, &doc_vecs[idx])))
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
    fn compact_q8_vector_blob_saves_75pct_and_matches_f32_cosine() {
        let mut a: Vec<f32> = (0..512).map(|i| ((i as f32) * 0.13).sin()).collect();
        let mut b: Vec<f32> = (0..512).map(|i| ((i as f32) * 0.13 + 0.3).sin()).collect();
        l2_normalize(&mut a);
        l2_normalize(&mut b);

        let f32_blob = encode_f32_le(&b);
        let q8_blob = encode_compact_i8_vec(&b);
        assert_eq!(f32_blob.len(), 2048);
        assert_eq!(q8_blob.len(), 518);
        assert_eq!(&q8_blob[0..2], COMPACT_VEC_Q8_MAGIC);

        let sim_f32 = dot_product_f32_bytes(&a, &f32_blob);
        let sim_q8 = dot_product_f32_bytes(&a, &q8_blob);
        assert!(
            (sim_f32 - sim_q8).abs() < 0.005,
            "Q8 cosine drift too large: f32={sim_f32} q8={sim_q8}"
        );

        // Verify AVX2 and scalar Q8 dot products agree within f32 precision across odd tail dims
        for dim in [16usize, 37, 256, 512, 533] {
            let mut q: Vec<f32> = (0..dim).map(|i| ((i as f32) * 0.21).cos()).collect();
            let mut d: Vec<f32> = (0..dim).map(|i| ((i as f32) * 0.17 - 0.5).sin()).collect();
            l2_normalize(&mut q);
            l2_normalize(&mut d);
            let q8 = encode_compact_i8_vec(&d);
            let scale = f32::from_le_bytes([q8[2], q8[3], q8[4], q8[5]]);
            let scalar = dot_product_q8_scalar(&q, &q8[6..]) * scale;
            let fast = dot_product_f32_bytes(&q, &q8);
            assert!(
                (scalar - fast).abs() < 1e-5,
                "AVX2 Q8 dot drift at dim={dim}: scalar={scalar} fast={fast}"
            );
        }
    }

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
