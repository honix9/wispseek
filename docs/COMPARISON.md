# WispSeek vs. Kensaku 同语料实测对标报告

> **测试日期**：2026-01-02（环境时钟 `2027-01-02`）  
> **对标版本**：**WispSeek `v0.4.1`**（Release LTO 编译） vs. **Kensaku `v1.0.20`**（官方 GitHub Release `kensaku-portable-1.0.20-x64.zip` + `kensaku-cli-windows-x86_64.exe`）  
> **原则声明**：同机器、同确定性合成语料、同 20 条查询集、双方均在完全隔离目录中实测（不碰本机真实索引库），**赢的如实写，输的同样如实写，不挑样本、不隐藏短板**。

---

## 1. 测试环境与可复现方法

### 1.1 硬件与系统

| 项目 | 实测环境 |
| --- | --- |
| CPU | 11th Gen Intel(R) Core(TM) i5-1135G7 @ 2.40GHz |
| 内存 | 15.7 GB |
| 操作系统 | Windows 11 (`Microsoft Windows NT 10.0.26300.0`) |
| 语义模型 | WispSeek Lite：`builtin:zh-office-v1`（零外部模型）；WispSeek Full：内置 `bge-small-zh-v1.5-int8.wsem`（22.9 MB，纯 Rust CPU 推理）；Kensaku：`potion-base-8M`（29.5 MB，SHA-256 校验通过，`model_real: true`） |

### 1.2 确定性语料与查询集（共 225 个文件）

全部由仓库内公开脚本 [`benchmarks/compare_kensaku.ps1`](../benchmarks/compare_kensaku.ps1) 动态生成，零隐私数据，任何人可一键复现：

- **Suite A — 中文精确与公文复合词（5 题）**：`.docx` / `.md` / `.txt` / `.xlsx`（查询：`廉洁从业`、`招标采购`、`安全生产应急演练`、`合同违约责任`、`差旅费报销标准`）。
- **Suite B — 英文精确与代码标识符（5 题）**：`.pdf` / `.rs` / `.md` / `.txt` / `.py`（查询：`database indexing`、`parseUserToken`、`connection reset timeout`、`vendor invoice ledger`、`authentication middleware`）。
- **Suite C — 中文语义同义召回（5 题，目标文档正文与文件名均不含查询原词）**：`辞退`→解除劳动合同、`涨薪`→薪酬调整、`停电`→电力供应中断、`搬家`→办公场所迁址、`报销`→差旅费用核销。
- **Suite D — 英文语义概念召回（5 题，目标文档正文与文件名均不含查询原词）**：`firing staff`→involuntary employment termination、`salary raise`→base compensation merit adjustment、`server crash recovery`→datacenter failover runbook、`bug report`→software defect triage、`office move`→headquarters relocation。
- **干扰文档（200 份）**：100 份中文常规简报（`.md`/`.txt`）+ 100 份英文工程笔记（`.rs`/`.md`/`.txt`）。
- **格式覆盖探针（5 份）**：各含唯一探针串的 `.docx`、`.eml`、`.epub`、`.ofd`、嵌套文本的 `.zip`。

### 1.3 一键复现命令

```powershell
# 1. 编译 WispSeek Release
cargo build --release

# 2. 下载 Kensaku v1.0.20 portable + CLI（以及可选的 potion-base-8M 语义模型）
#    来源：https://github.com/yjid/kensaku/releases/tag/v1.0.20
#    模型：https://huggingface.co/minishlab/potion-base-8M (config.json / tokenizer.json / model.safetensors)

# 3. 运行同场基准（完全隔离在临时目录，不读写 %LOCALAPPDATA%\WispSeek 或 %APPDATA%\kensaku）
.\benchmarks\compare_kensaku.ps1 `
  -WispSeekExe D:\DevCache\cargo-target\release\wispseek.exe `
  -WispSeekGuiExe D:\DevCache\cargo-target\release\wispseek-gui.exe `
  -WispSeekBgeModel .\dist\bge-small-zh-v1.5-int8.wsem `
  -KensakuPortableDir C:\path\to\kensaku-portable `
  -KensakuCliExe C:\path\to\kensaku-cli.exe `
  -KensakuModelsDir C:\path\to\potion-base-8M `
  -OutputJson .\bench_results.json
```

> **延迟测量口径说明**：双方均通过各自的回环常驻 HTTP 服务（`wispseek serve` `/api/search` vs `kensaku-cli serve` `/search`，均带 Bearer Token）进行预热后连续跑 3 轮共 60 次查询统计 P50/P95，剔除了每次命令行冷启动进程的噪声。待机内存通过 WMI `Win32_PerfFormattedData_PerfProc_Process.WorkingSetPrivate` 实测托盘静置私有工作集。

---

## 2. 核心实测结果总览

| 指标 | WispSeek v0.4.1（纯关键词） | WispSeek v0.4.1（+ `zh-office-v1`） | WispSeek v0.4.1（+ `bge-small-zh-int8`） | Kensaku v1.0.20（默认混合 + `potion-base-8M`） | 胜出方 |
| --- | ---: | ---: | ---: | ---: | --- |
| **冷建索引耗时（225 份）** | **128.3 ms** | 128.3 ms + 524.3 ms 嵌入 = 652.6 ms | 128.3 ms + **26,072.1 ms** 嵌入 | **620.5 ms**（建库+静态向量一体完成） | 纯关键词 WispSeek 快；**真语义嵌入 Kensaku 碾压（快 ~42×）** |
| **索引体积（不含模型）** | **200.0 KB** | 512.1 KB | 1,436.0 KB（含 512 维 f32 向量） | 686.4 KB（含 256B 量化静态向量） | 纯关键词 WispSeek 小 3.4×；**开启神经向量后 Kensaku 小 2.1×** |
| **附带语义模型体积** | 0 MB | 0 MB | 22.9 MB（内置于 Full 包） | 29.5 MB（按需下载 `potion-base-8M`） | WispSeek 离线开箱、体积略小 |
| **热查询延迟 P50** | **2.50 ms** | 3.66 ms | **110.53 ms** | 14.80 ms | 关键词/轻量 WispSeek 胜；**神经语义 Kensaku 快 7.5×** |
| **热查询延迟 P95** | 42.86 ms | 86.16 ms | **196.58 ms** | **24.14 ms** | **Kensaku P95 尾延迟最稳、全面胜出** |
| **托盘待机私有内存** | **2.74 MB** | **2.74 MB** | **2.74 MB**（未加载模型时） | 8.32 MB（含 `potion-base-8M`；未装模型时 5.84 MB） | **WispSeek 胜（约 1/3 内存）**；两者均 `< 10 MB` |
| **总召回 Recall@5（20 题）** | 10 / 20 | 15 / 20 | **16 / 20** | 11 / 20 | WispSeek 中文语义带动总分领先 |
| **总 Top-1 命中（20 题）** | 10 / 20 | 14 / 20 | **15 / 20** | 11 / 20 | 同上 |
| **Suite A：中文精确（5 题）** | **5 / 5**（Top-1: 5） | **5 / 5**（Top-1: 5） | **5 / 5**（Top-1: 5） | **5 / 5**（Top-1: 5） | 平手 |
| **Suite B：英文/代码精确（5 题）** | **5 / 5**（Top-1: 5） | **5 / 5**（Top-1: 5） | **5 / 5**（Top-1: 5） | **5 / 5**（Top-1: 5） | 平手 |
| **Suite C：中文语义同义（5 题）** | 0 / 5 | **5 / 5**（Top-1: 4） | **5 / 5**（Top-1: 4） | 0 / 5 | **WispSeek 胜**（Kensaku 默认模型偏英文） |
| **Suite D：英文语义概念（5 题）** | 0 / 5 | 0 / 5 | 1 / 5（Top-1: 1） | 1 / 5（Top-1: 1） | 两者均弱（1/5）；Kensaku 可另装 `bge-small-en` |
| **格式探针（5 项）** | **5 / 5**（含 `.ofd`、`.zip` 内文） | **5 / 5** | **5 / 5** | 3 / 5（`.ofd` ❌、`.zip` 内文 ❌） | **WispSeek 胜**（面向国内政务/办公格式） |

---

## 3. 逐题排名明细（`0` 表示未进入 Top-10）

| 组别 | 查询词 | 目标文件 | WispSeek 纯关键词 | WispSeek `zh-office-v1` | WispSeek `bge-small-zh` | Kensaku `potion-base-8M` |
| --- | --- | --- | :---: | :---: | :---: | :---: |
| `zh_exact` | `廉洁从业` | `zh_exact_01.docx` | #1 | #1 | #1 | #1 |
| `zh_exact` | `招标采购` | `zh_exact_02.md` | #1 | #1 | #1 | #1 |
| `zh_exact` | `安全生产应急演练` | `zh_exact_03.txt` | #1 | #1 | #1 | #1 |
| `zh_exact` | `合同违约责任` | `zh_exact_04.md` | #1 | #1 | #1 | #1 |
| `zh_exact` | `差旅费报销标准` | `zh_exact_05.xlsx` | #1 | #1 | #1 | #1 |
| `en_exact` | `database indexing` | `en_exact_01.pdf` | #1 | #1 | #1 | #1 |
| `en_exact` | `parseUserToken` | `en_exact_02.rs` | #1 | #1 | #1 | #1 |
| `en_exact` | `connection reset timeout` | `en_exact_03.md` | #1 | #1 | #1 | #1 |
| `en_exact` | `vendor invoice ledger` | `en_exact_04.txt` | #1 | #1 | #1 | #1 |
| `en_exact` | `authentication middleware` | `en_exact_05.py` | #1 | #1 | #1 | #1 |
| `zh_semantic` | `辞退` | `zh_sem_01.md`（解除劳动合同） | 0 | **#1** | **#1** | 0 |
| `zh_semantic` | `涨薪` | `zh_sem_02.txt`（薪酬调整） | 0 | **#1** | **#1** | 0 |
| `zh_semantic` | `停电` | `zh_sem_03.md`（电力供应中断） | 0 | **#1** | **#1** | 0 |
| `zh_semantic` | `搬家` | `zh_sem_04.txt`（办公场所迁址） | 0 | **#1** | **#1** | 0 |
| `zh_semantic` | `报销` | `zh_sem_05.docx`（差旅费用核销） | 0 | **#2** | **#2** | 0 |
| `en_semantic` | `firing staff` | `en_sem_01.md`（involuntary termination） | 0 | 0 | 0 | 0 |
| `en_semantic` | `salary raise` | `en_sem_02.txt`（base compensation merit） | 0 | 0 | 0 | 0 |
| `en_semantic` | `server crash recovery` | `en_sem_03.md`（datacenter failover） | 0 | 0 | **#1** | 0 |
| `en_semantic` | `bug report` | `en_sem_04.txt`（software defect triage） | 0 | 0 | 0 | 0 |
| `en_semantic` | `office move` | `en_sem_05.md`（headquarters relocation） | 0 | 0 | 0 | **#1** |

> 注：Kensaku 在未下载 `potion-base-8M`（`model_real: false`）时，同样语料下 `en_semantic` 为 `0/5`、总 Recall@5 为 `10/20`、P50 = `18.36 ms` / P95 = `25.46 ms`、托盘私有内存 `5.84 MB`。下载 `potion-base-8M` 后 `office move` 升至 `#1`，同时总数据目录从 `694 KB` 增至 `30.16 MB`、托盘内存增至 `8.32 MB`。

---

## 4. 坦诚对比：WispSeek 明确输给 Kensaku 的地方

为了避免“自己出题自己拿满分”的幻觉，以下维度 **Kensaku 明确强于 WispSeek**：

1. **神经语义嵌入速度与单次语义查询延迟（差距最大）**
   - Kensaku 采用 Model2Vec 静态词向量查表（`potion-base-8M`），225 份文档在 **620.5 ms** 内完成建库+嵌入，混合查询 **P50 = 14.80 ms、P95 = 24.14 ms**。
   - WispSeek Full 版 `bge-small-zh-v1.5-int8` 是纯 Rust CPU 上的 4 层 BERT Transformer 前向推理：225 份文档嵌入耗时 **26.07 秒**（约 8.6 docs/s，80 万库中 16 万全文文档全量嵌入预估需 ~6 小时），且每次开启语义查询都需要编码查询句，实测 **P50 = 110.53 ms、P95 = 196.58 ms**——比 Kensaku 慢 **7.5×～8.1×**。
2. **开启神经向量后的索引体积**
   - WispSeek 启用 BGE 后索引库增长至 `1,436 KB`（单文档 512 维 float32 向量），是 Kensaku（`686 KB`，256B 紧凑向量）的 **2.1×**。
3. **跨平台桌面 GUI**
   - Kensaku 基于 Tauri 2，提供 Windows（x64 + ARM64）、macOS（Universal DMG）与 Linux（AppImage/DEB/RPM）完整图形界面；WispSeek 的原生 Win32 GUI 仅限 Windows x64，macOS/Linux 仅提供 CLI 与 MCP。
4. **自然语言日期查询与拼写容错**
   - Kensaku 支持 `"screenshots from last week"` 等自然语言时间解析、英文拼写纠错，且通过 `onnxruntime.dll` 提供可选的 PP-OCRv6 / Indra 多语种 OCR 包与 Beta 视觉搜索（CLIP）；WispSeek 目前依赖结构化时间筛选与 Windows 原生 WinRT OCR（无独立多引擎 OCR 包、无 CLIP 以文搜图）。
5. **开源生态成熟度与分发体验**
   - Kensaku 采用 MIT 协议，已有 2,400+ GitHub Stars、多平台安装包（含 `install.ps1` / `install.sh` / WinGet / Scoop）及 SignPath OSS 测试签名流程落地；WispSeek 处于冷启动早期，SignPath 免费开源签名仍在申请阶段。

---

## 5. WispSeek 明确强于 Kensaku 的地方

1. **中文公文与日常办公场景的检索深度**
   - 在中文语义同义召回上 WispSeek 实测 **5/5**（`zh-office-v1` 与 `bge-small-zh-v1.5-int8` 均命中），而 Kensaku 默认 `potion-base-8M` 与可选 `bge-small-en-v1.5` 均偏英文，中文无字面重合的同义查询实测 **0/5**。
   - 内置繁简等价归一化、中文分词防跨界误召回、拼音全拼/首字母搜索，以及针对 45 项中文办公高频痛点（备份海淹没、微信副本、同名多版本）的回归基线。
2. **国内政务/办公格式与压缩包穿透**
   - 格式探针中 WispSeek 命中 **5/5**，原生提取 `.ofd`（政务电子公文）、`.wps`/`.et`/`.dps`（WPS 原生格式）以及 `.zip`/`.rar`/`.7z` 压缩包内文件正文（含 GB18030 中文文件名乱码自愈）；Kensaku 实测不支持 `.ofd` 正文且不穿透压缩包内部文本。
3. **多版本聚合 + 跨格式 Diff 工作台**
   - 针对公文/合同反复修改 `v1`/`v2`/`最终版` 的真实痛点，WispSeek 提供版本族识别、`最新` 徽章与跨格式正文比对（如 `.docx` vs `.pdf`），Kensaku 无此功能。
4. **原生 Win32 极致低内存与纯关键词 P50**
   - 托盘静置私有内存实测 **2.74 MB**（Kensaku 含模型时 8.32 MB，不含模型 5.84 MB）；纯关键词检索 P50 **2.50 ms**、索引库 **200 KB**。
5. **面向国内网络的离线与更新体验**
   - WispSeek Full 版直接内置 22.9 MB 中文语义模型，完全断网可用；自动更新支持 GitCode 国内镜像源 + Ed25519 离线验签。

---

## 6. 选型建议（一句话）

- **如果你主要处理中文公文/合同/WPS/OFD/压缩包，需要极低内存常驻、多版本对比与中文同义召回，且在 Windows 办公**：优先选 **WispSeek**（日常推荐默认关键词 + `zh-office-v1` 轻量概念语义，兼顾 3.7 ms 延迟与中文同义召回；需要开放域中文语义时再开 `bge-small-zh-v1.5-int8`）。
- **如果你需要 macOS/Linux 桌面 GUI、以英文文档/代码为主、看重极速静态向量嵌入、自然语言日期搜索或独立多引擎 OCR**：优先选 **Kensaku**。
