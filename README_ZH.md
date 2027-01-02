<p align="center">
  <img src="assets/wispseek-logo-256.png" width="96" alt="WispSeek 图标" />
</p>

<h1 align="center">WispSeek</h1>

<p align="center">
  <strong>轻量、纯本地、护盘友好的 Windows 文档全文检索工具（托盘约 3.5 MB / 活跃约 9 MB 私有内存 · 原生 Rust + Win32）</strong><br/>
  SQLite FTS5 · Office / WPS / OFD / PDF / OCR · 离线 INT8 中文向量 · 跨格式文档对比 · 重复文件回收站治理 · 内置 Secret Firewall 与离线 MCP · MIT OR Apache-2.0
</p>

<p align="center">
  <a href="README.md">English README</a> ·
  <a href="CHANGELOG.md">更新日志</a> ·
  <a href="FAQ.md">常见问题</a> ·
  <a href="CONTRIBUTING.md">参与贡献</a> ·
  <a href="SECURITY.md">安全策略</a> ·
  <a href="CODE_SIGNING.md">签名与校验说明</a> ·
  <a href="THIRD_PARTY.md">第三方许可</a>
</p>

> **当前版本（`v0.4.1`）**：纯本地 Windows 原生桌面全文检索工作台 + 面向 AI Agent 优化的纯只读 CLI/MCP。基于真无冗余内容表 FTS5（`content='', contentless_delete=1`）与多词 `NEAR` 词距/版本成熟度/文件名加权精排，内置 **80 万级大库提速 12 倍（P95 降至 137 ms）与 `optimize` 索引瘦身**、**Full 版自带纯 Rust 离线 INT8 中文语义模型（`bge-small-zh-v1.5`）**、**图片与扫描 PDF 离线 OCR 一键开关**、**全拼与首字母拼音检索**、**`.ofd`/`.wps`/`.eml`/`.msg`/`.epub` 全格式补齐**、**SHA-256 重复文件治理（仅移回收站）**、**PDFium 多页原版荧光高亮渲染**、**全链路云盘按需占位符防误下载保护**、**Per-Monitor DPI V2 高分屏适配**，以及零限流 Ed25519 离线验签的国内 CDN 自动更新。

---

## 实机界面预览

| 浅色主题 | 深色主题 |
|---|---|
| ![WispSeek 浅色模式](assets/screenshot-light.png) | ![WispSeek 深色模式](assets/screenshot-dark.png) |

---

## 核心特性

- **轻巧体积与低内存（Windows 11 x64 实测托盘约 3.5 MB / 活跃约 9 MB 私有内存，闲置 CPU 0%）**：纯 Rust 核心 + Windows 原生 Win32 界面，支持 **Per-Monitor DPI V2**（100% / 150% / 200% 缩放清晰不糊不截断）与全键盘无障碍操作（`Tab`/`Shift+Tab` 三栏焦点循环、`↑`/`↓`、`PageUp`/`PageDown`、`Enter`、`F3` 与清晰焦点框），不依赖 Electron / WebView2。安装包 **5.5 MB（Lite 版）** / **8.2 MB（Full PDFium 版；内置 INT8 `bge-small-zh-v1.5` 约 27.6 MB）**。
- **四通道护盘建库与非阻塞检索**：
  - 默认采用白名单目录模式（亦支持一键勾选磁盘）并遵循目录级 `.wispseekignore` 规则；
  - 无冗余正文表 FTS5 设计（不把全量原文二次拷贝进数据库），列表秒出后按视口懒加载高亮片段；
  - 四通道调度（全盘文件名兜底 → 纯文本/代码 → 常驻隔离子进程池办公文档 → `>= 4 MiB` 大文件与 OCR），内置每 5,000 条非阻塞 WAL Checkpoint、笔记本电池延后、休眠唤醒自动恢复监听与 `wispseek optimize`。
- **跨格式多版本文档一键对比与重复文件治理**：
  - 支持任意两份本地文档跨格式离线对比（`.docx` vs `.pdf`、`.wps` vs `.docx`、`.ofd` vs `.pdf`、`.md` vs `.txt` 等），行内字符与完整数字高亮、疑似版本自动匹配与一键复制 Markdown 差异报告。
  - 内置 **重复文件治理窗口**（右上角 `...` →「重复文件治理」）：按文件大小 + 流式 SHA-256 精确识别内容完全一致的重复组，支持实时切换「保留最新修改 / 保留路径最短」建议，一键将冗余副本**仅移至 Windows 回收站（绝不直接永久删除）**并强制二次确认。
- **面向中文办公场景的格式覆盖**（二进制解析统一运行在带 30 秒超时与 1 GB Windows Job Object 内存上限的 `--extract-worker-batch` 常驻隔离子进程池中）：
  - 办公与国产格式：`.docx`（含正文、页眉页脚、脚注尾注、批注与 SmartArt）/ `.xlsx`（含工作表与单元格批注）/ `.pptx`（含幻灯片、演讲者备注、批注与 SmartArt）/ `.doc` / `.xls` / `.xlsb` / `.ppt` / `.wps` / `.et` / `.dps` / `.odt` / `.ods` / `.odp` / `.rtf` / `.ofd` / `.xmind`
  - PDF 与离线 OCR：Full 版动态加载 Apache-2.0 `pdfium.dll`（支持复杂中文 PDF 与原页可视化预览），Lite 版使用纯 Rust `lopdf`；扫描版 PDF 与图片（`.png`/`.jpg`/`.bmp`/`.tif`/`.gif`/`.webp`）调用 Windows 系统自带离线 WinRT OCR
  - 电子书、邮件与开发数据：`.epub`（含 DRM 加密识别）、`.mobi` / `.azw3` / `.prc` / `.chm` / `.eml`（完整 MIME 多部分、RFC 2047 中文头、Base64/Quoted-Printable 与 GB18030 解码）、`.msg`（Outlook OLE2 Unicode/ANSI 与纯 HTML 正文）、`.ipynb` / `.sqlite`（含防自索引保护）及常见代码/文本（自动探测 UTF-8 / UTF-16 / GB18030）
  - 压缩包：`.zip`（含包内文档）、`.7z`、`.tar`、`.tar.gz`，可自动调用本机 `7z.exe`/`unrar.exe` 解析 `.rar`
  - 中文与自然语言检索体验：文件名全拼与拼音首字母召回（如 `gongwen`/`gw` → `公文写作`、`cwbb` → `财务报表.xlsx`，内置高频办公多音字）、简繁双向互通、中英自然语言时间筛选（`上周的会议纪要`、`最近7天`、`近三个月`、`invoice from last week`）、零命中编辑距离 1 拼写纠错建议（`did_you_mean`）、标点断句屏障与多词分色整词高亮
- **极速悬浮条（`Alt+Q`）与 Secret Firewall**：
  - 无边框悬浮搜索条（回车异步检索 → 再回车直开文件），自动联动 Windows 打开/保存文件对话框（保存框防误覆盖）。
  - 扫描与 MCP 读取默认拦截 `.env`、`*.pem`、`*.key`、`id_rsa`、`credentials.json` 等敏感凭证文件，并在入库、摘要与 MCP 输出前自动脱敏内联密钥。
- **离线 MCP Server（`wispseek mcp`）与纯回环本地服务**：
  - 通过 stdio JSON-RPC 2.0 向本地 AI 助手暴露 7 个只读工具（`wispseek_search`、`wispseek_search_batch`、`wispseek_read_excerpt`、`wispseek_recent_files`、`wispseek_index_status`、`wispseek_issue_files` 与断点续传变更订阅 `wispseek_watch_changes`）。开箱即抄的 Claude Desktop / Cursor / Claude Code 配置与提问示例见 [docs/MCP_EXAMPLES.md](docs/MCP_EXAMPLES.md)。

---

## 版本选择（Windows，`v0.4.0+`）

| 版本 | 安装包 | 便携 zip | PDF 引擎、原页预览与离线语义 |
|---|---:|---:|---|
| **Full (PDFium + INT8 BGE)** | 8.2 MB（含 INT8 BGE 约 27.6 MB） | 11.7 MB | 内置动态 `pdfium.dll`（Apache-2.0，复杂中文 PDF 提取与多页原版荧光高亮预览），并支持内置纯 Rust INT8 `bge-small-zh-v1.5` 离线向量模型（`22.93 MiB`，MIT，按需懒加载、藏至托盘自动卸载） |
| **Lite 版** | 5.5 MB | 7.9 MB | 零外置 DLL，纯 Rust `lopdf` + 系统 WinRT 扫描 OCR + 64 组轻量概念语义（`builtin:zh-office-v1`，随时可按需放入 `pdfium.dll` 或 `bge-small-zh-v1.5-int8.wsem` 升级） |

---

## 格式支持矩阵与已知边界

所有二进制文档解析均在独立隔离子进程内执行（单文件 30 秒超时 + Windows Job Object 1 GB 内存上限），异常损坏文件不会拖垮界面或损坏索引库。

| 类别 | 格式 | 支持深度 | 已知边界 |
|---|---|---|---|
| **纯文本与代码** | `.txt`、`.md`、`.rs`、`.py`、`.js`、`.ts`、`.go`、`.java`、`.c`/`.h`、`.json`、`.yaml`、`.toml`、`.csv`、`.log`、`.html`、`.xml`、`.tex` 等 | **原生支持**（自动识别 UTF-8 / UTF-16 / GB18030） | 含 NUL 字节的二进制文件自动跳过；`.env`、`*.pem`、`*.key` 等凭证文件由 Secret Firewall 默认拦截 |
| **现代办公、WPS 与 OFD** | `.docx`、`.xlsx`、`.pptx`、`.odt`、`.ods`、`.odp`、`.rtf`、`.ofd`、`.xmind`、新版 XML/ZIP 格式 `.wps`/`.et`/`.dps` | **原生结构化 XML 解析** | 带打开密码的加密文档记为 `encrypted`（不破解密码） |
| **旧版二进制 OLE2 Office / WPS** | `.doc`、`.xls`、`.xlsb`、`.ppt`、旧版二进制 `.wps`/`.et`/`.dps` | **`.xls`/`.xlsb` 原生解析（`calamine`）；`.doc`/`.ppt`/旧 `.wps` 为尽力而为（Best-effort）OLE2/CFB 文本提取** | 复杂排版的极旧版 `.doc`/`.ppt` 提取完整度弱于现代 `.docx`/`.pptx` |
| **PDF** | `.pdf` | **Full 版**：动态 Apache-2.0 `pdfium.dll`（中文 CID 字体 + 原页预览）<br>**Lite 版**：纯 Rust `lopdf`<br>**扫描版 PDF**：自动回退 Windows WinRT 离线 OCR | 扫描版 PDF 默认每份最多 OCR 前 30 页；Lite 版 `lopdf` 对复杂中文 CID 字体 PDF 提取弱于 Full PDFium 版 |
| **图片（OCR 与 EXIF）** | `.png`、`.jpg`/`.jpeg`、`.bmp`、`.tif`/`.tiff`、`.gif`、`.webp` | **Windows 系统内置 WinRT 离线 OCR** + 纯 Rust 尺寸/EXIF 头解析（Linux/macOS 自动探测外部 `tesseract`） | 默认跳过 `< 8 KB` 小图标；识别语种取决于系统已安装的 Windows OCR 语言包 |
| **电子书、邮件与开发数据** | `.epub`、`.mobi`、`.azw3`、`.prc`、`.chm`、`.eml`、`.msg`、`.ipynb`、`.sqlite`/`.sqlite3` | **纯 Rust 原生解析**（`.chm` 在存在本机 `7z.exe` 时自动加速；`.sqlite` 自动防自索引） | 不支持 DRM 加密电子书与 S/MIME 加密邮件 |
| **压缩包** | `.zip`（含包内 Office/文本文档）、`.7z`、`.tar`、`.tar.gz`/`.tgz`、`.rar` | **`.zip`/`.7z`/`.tar.gz` 原生支持**；**`.rar` 通过外部 `7z.exe`/`unrar.exe` 插件槽**（自动探测 `plugins/` 或 `PATH`） | 内置防 Zip-Bomb 解压字节上限；`.rar` 需本机已安装 7-Zip 或 UnRAR |

---

## Windows SmartScreen 提示与校验说明

本项目安装包**目前尚未签署 Authenticode 代码签名证书**（开源代码签名证书尚在计划申请中，详见 [CODE_SIGNING.md](CODE_SIGNING.md)），首次在 Windows 运行时系统可能会弹出 SmartScreen“Windows 已保护你的电脑”提示。

1. **运行前先核对校验值**（对照 Release 中的 `SHA256SUMS.txt` 与 Ed25519 签名 `SHA256SUMS.txt.sig`）：
   ```powershell
   Get-FileHash .\WispSeek-Setup-0.4.1-x64-Full.exe -Algorithm SHA256
   ```
2. **确认哈希一致后放行**：在 SmartScreen 弹窗点击 **更多信息** → **仍要运行**。
3. **更放心的方式**：随时从源码自行编译：`cargo build --release`。

---

## 可复现的本地基准测试

仓库内置 `wispseek bench` 子命令，可在自己的机器上直接复现：

```powershell
# 自动生成合成语料、首次建库、零变更增量复扫并执行 1,000 次查询
wispseek bench --files 50000
wispseek bench --files 100000
```

本机实测数据（Windows 11 x64，i5-1135G7，NVMe SSD，Release 构建；完整含慢查询长尾的数据表见 [`docs/BENCHMARK.md`](docs/BENCHMARK.md)）：
- **80 万行真实结构合成库**（16 万全文 + 64 万文件名兜底，12 类查询 × 3 轮）：**P50 `76.11 ms` / P95 `137.24 ms` / Max `162.43 ms`**（优化前 `520.17 / 1,636.71 / 1,658.78 ms`），冷只读开库 **`1.68 ms`**，`optimize` 耗时 **`6.24 s`**。
- **5 万份合成文本写入/复扫**（`wispseek bench --files 50000`）：首次写入 **`8.41 s`**（`5,943 文件/秒`），零变更复扫 **`0.43 s`**，千次查询 **P50 `7.14 ms` / P95 `45.94 ms`**。
- **真实 2.69 GB 生产库瘦身（`wispseek optimize`）**：**`2.69 GB → 0.70 GB`（`-73.99%`）**，耗时 `46.39 s`，Top-5 检索 100% 一致。
- **三轮崩溃与断电恢复实测**（`tests/v225_crash_recovery.rs`）：索引中途强杀（恢复 `3.48 ms`）、杀进程+删 WAL 断电模拟（恢复 `2.70 ms`）、WAL 尾字节撕裂模拟（恢复 `1.87 ms`）——已提交数据 0 丢失、0 全库重建、`PRAGMA integrity_check = ok`。
- **排序红蓝对抗套件**（[`tests/v150_ranking_redteam.rs`](tests/v150_ranking_redteam.rs)）：**55/55 全过**（19 组核心 + 21 组中文办公场景 + 5 组拼音与误召回审计 + 10 组深度边界与版本族回归）。
- **80 万行库 Compact `Q8` AVX2 向量规模化实测**（`tests/v230_semantic_scale_800k.rs`）：16 万 × 512 维向量库体积 **`199.6 MiB`**（较 `734.5 MiB` f32 瘦身 `-72.8%`），冷建 BQ 缓存 **`138.71 ms`**，热语义检索 P50 **`5.52 ms`** / P95 **`6.67 ms`**，BGE 嵌入吞吐 **`91.41 docs/s`**（16 万全文约 `29.2 分钟` 断点续嵌）。
- **解析器 Fuzz 抗崩溃与 8 线程 WAL 并发压测**（`tests/v285_parser_fuzz_hardening.rs`、`tests/v290_concurrent_wal_soak.rs`）：200+ 畸形/炸弹/深层 XML/损坏 OLE2 样本 0 崩溃 0 卡死；8 并发读写/HTTP/向量/`optimize` 压测 0 `SQLITE_BUSY`。
- **CI 集成黄金回归套件**（[`tests/golden_baseline.rs`](tests/golden_baseline.rs)）：**7/7 全过**。
- **开源多格式 CLI 黄金基准**（[`benchmarks/run_benchmark.ps1`](benchmarks/run_benchmark.ps1)，**12/12 条端到端黄金查询**）：`Scale=100`（608 份 DOCX/WPS/XLSX/OFD/MD/代码）：冷建库 **`0.22 s`**（`2,775 份/秒`）、零变更复扫 **`0.04 s`**、索引库 **`0.43 MB`**、**12/12 全过**。

*说明：真实盘中若含大量扫描 PDF、大体积 Office 与图片 OCR，吞吐会低于纯文本合成语料；四通道调度会优先让文件名与常规文档先可检索。*

---

## 快速使用

```powershell
# 对指定目录建库（白名单护盘模式）
wispseek index --db "%LOCALAPPDATA%\WispSeek\index.db" --roots "D:\工作文档" "D:\项目资料"

# 组合布尔与内联语法搜索
wispseek search --db "%LOCALAPPDATA%\WispSeek\index.db" "ext:pdf,ofd 合同 & 2026"

# 跨格式文档对比
wispseek diff "D:\方案初稿.docx" "D:\方案终稿.pdf" --markdown

# 临时目录零写盘正则直搜（不生成索引库）
wispseek direct "HT-\d{4}" --roots "D:\临时目录" --regex

# 一键体检（SQLite quick_check、PDFium/OCR 可用状态、缺失目录排查）
wispseek doctor --db "%LOCALAPPDATA%\WispSeek\index.db"

# 压缩整理 FTS5 索引与 WAL 碎片
wispseek optimize --db "%LOCALAPPDATA%\WispSeek\index.db"

# 作为离线 MCP Server 启动
wispseek mcp --db "%LOCALAPPDATA%\WispSeek\index.db"
```

### 从源码编译

```powershell
cargo build --release
# Windows 构建出 target/release/wispseek.exe 与 target/release/wispseek-gui.exe
# Linux/macOS 构建出 target/release/wispseek（CLI、HTTP API 与离线 MCP Server）
```

---

## 实验特性与已知局限

- **离线中文语义检索（Full 版真向量模型 vs. Lite 版轻量概念语义）**：
  - **Full 版（开箱即用离线向量模型）**：内置纯 Rust INT8 量化版 `BAAI/bge-small-zh-v1.5`（`WSEM` v2 格式，原始体积 **22.93 MiB**，安装包 LZMA 压缩后约 +19.3 MiB，MIT 协议，零外部推理 DLL）。设置中单开关启用，首次触发按需懒加载（实测加载 ~13 ms，单条查询中位数 ~59 ms），最小化到托盘时自动卸载释放内存，不影响 `< 10 MB` 托盘红线；20 组零字面重叠中文同义实测 **Top-1 19/20、Top-3 20/20**（其中 10 组开放域查询 **10/10 排 #1**）。
  - **Lite 版（轻量概念语义）**：默认保持零额外体积的 **`builtin:zh-office-v1`**（**64 组政企办公概念簇**，簇内可稳定召回、簇外开放域同义不召回）；如需离线真向量模型，可按需下载 `bge-small-zh-v1.5-int8.wsem` 并用 `wispseek embed --verify-model <路径> --sha256 <校验值>` 验签后放入 `%LOCALAPPDATA%\WispSeek\models\` 自动激活。
  - **自定义本机向量服务**：两个版本均支持接入本机回环 `Ollama` / `llama.cpp`（严格限定 `127.0.0.1` / `localhost` / `::1`，如 `bge-m3`）。默认关闭。
- **实验特性 — NTFS USN 卷变更探测**：在管理员提权会话下仅检查卷级 USN 游标以跳过完全无改动的盘符；尚未实现 USN 记录级精细增量，非提权场景走标准并发增量扫描。
- **跨平台桌面端**：目前原生 GUI（`wispseek-gui`）仅支持 Windows（Win32）；Linux / macOS 目前通过 CLI、HTTP API 与 MCP Server 使用。

---

## 开源许可

本项目采用 **MIT OR Apache-2.0** 双许可，你可以任选其一遵守：

- **Apache License, Version 2.0**（[LICENSE-APACHE](LICENSE-APACHE)）
- **MIT License**（[LICENSE-MIT](LICENSE-MIT)）

所有静态链接的 Rust 依赖均为宽松许可，不含任何 GPL/LGPL 依赖。详见 [THIRD_PARTY.md](THIRD_PARTY.md)。
