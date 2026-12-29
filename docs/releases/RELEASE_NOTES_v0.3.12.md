# WispSeek v0.3.12 — 面向 AI Agent 的只读 MCP & CLI 全面进化

本版本聚焦让 AI Agent（Claude Desktop、Cursor、Antigravity、本地脚本等）更省 Token、更快、更稳地调用 WispSeek，保持 MCP **100% 纯只读**且**零索引库重建成本**，升级即刻生效。

## 核心更新

### 1. 输出 Token 预算控制与翻页（告别上下文撑爆）
- MCP `wispseek_search` 新增 **`max_tokens`**（默认 `3000`）、**`snippet_chars`**（默认 `160`）与 **`offset`** 翻页参数；MCP 响应全面改为紧凑 JSON（额外节省约 25–30% token）。
- 达到预算上限时立即停止后续磁盘摘要提取，返回 `truncated: true`、`returned`、`total`、`next_offset`、`estimated_tokens`，由 Agent 按需翻页深挖。
- CLI `wispseek search` 同步支持 `--max-tokens`、`--snippet-chars`、`--offset`。

### 2. 内容哈希副本去重折叠（上下文直接省一个数量级）
- 针对微信缓存、备份目录导致同一份文档出现 6–20 份副本的真实痛点：先按字节数分桶（非重复文件零额外磁盘 IO），仅对同大小候选复用库内 `fast_hash` 或即时校验首尾 64 KiB 内容指纹（压缩包内文档按文本指纹），在提取摘要前即完成折叠。
- 自动优选最干净的主副本（分层降权 `副本`/`_copy`/`~$`、微信缓存、`backup`/`cache`、`temp` 目录），返回 `copies: N`、`other_paths`（默认上限 5 条防路径本身爆 Token）与 `other_paths_omitted`。
- MCP 默认开启（`dedup: true`），CLI 可通过 `--dedup` / `--max-other-paths` 启用。

### 3. 批量并行检索（省去多轮往返）
- MCP 新增纯只读工具 **`wispseek_search_batch`**（单次最多 20 条查询，支持纯字符串或带独立过滤条件的对象，文件索引库自动开多只读 WAL 连接并行执行，共享 `max_tokens` 总预算，单条报错不影响其余结果）。
- CLI `wispseek search` 新增 **`--queries-file <txt|json>`**，支持每行一条关键词（自动跳过空行与 `#` 注释）或 JSON 数组。

### 4. 结构化错误与零命中修复建议
- 全部 MCP 工具与 CLI `--json` 报错统一为 `{"error":{"code","message","hint"}}`（覆盖 `BAD_QUERY`、`INVALID_ARGUMENT`、`SECRET_BLOCKED`、`READ_FAILED`、`DB_ERROR`、`UNKNOWN_TOOL`）。
- 零命中保持非错误状态（`isError: false`），并按查询形态动态给出 `hint`（例如长句零命中提示拆短词+布尔组合、启用了过滤条件提示放宽 `ext`/`path_contains`、索引为空或超过 1 小时提示刷新）。

### 5. 索引新鲜度透传（无需重建旧库）
- 扫描与增量入库完成后自动记录 `meta.last_scan_at`（兼容旧库自动回退 `MAX(files.indexed_at)`）。
- `wispseek_search`、`wispseek_search_batch`、`wispseek_recent_files`、`wispseek_index_status` 及 CLI `search --json` / `status` 均透传 **`index_updated_at`**（UNIX 秒）与 **`stale_seconds`**。

### 6. CLI `--json` 全覆盖与 `0 / 1 / 2` 退出码语义
- 为 `scan`、`direct`、`reset`、`config`、`sign` 补齐 `--json`（其余已输出 JSON 的子命令亦统一接受 `--json`）。
- 统一退出码语义：**`0` = 成功 / 有命中**，**`1` = 零命中（`search` / `direct`）**，**`2` = 错误**，Agent 与脚本无需解析文本即可准确分支。

## 安装包与校验

- **国内加速下载（GitCode 镜像）**：支持客户端内自动检查更新，下载后强制校验内置 Ed25519 公钥签名（`SHA256SUMS.txt.sig`）与 SHA-256。
- **版本说明**：
  - `WispSeek-Setup-0.3.12-x64-Full.exe`（推荐）：内置 PDFium，支持全量中文 PDF 文本提取与原页渲染预览。
  - `WispSeek-Setup-0.3.12-x64-Lite.exe`：极致轻量版，适合纯文档/代码检索。
  - `WispSeek-0.3.12-windows-x64-full-pdfium.zip` / `WispSeek-0.3.12-windows-x64-portable.zip`：绿色免安装便携版。
