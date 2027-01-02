# WispSeek MCP 实战示例（开箱即抄 + 实测跑通）

WispSeek 内置纯离线、**严格只读**的 MCP（Model Context Protocol）JSON-RPC 2.0 服务端（`wispseek mcp`），默认自动带 **Token 预算控制**（`max_tokens`）、**内容哈希重复折叠**（`copies` + `other_paths`）、**索引新鲜度透传**（`index_updated_at` / `stale_seconds`）与 **Secret Firewall**（自动拦截 `.env` / `*.key` / 凭证文件并脱敏内联密钥）。

> **前置条件**：已安装 WispSeek（默认 CLI 路径 `C:\Users\<你的用户名>\AppData\Local\Programs\WispSeek\wispseek.exe`，默认索引库 `C:\Users\<你的用户名>\AppData\Local\WispSeek\index.db`），且已在 GUI 中完成至少一次建库（或执行 `wispseek index --db <db> --roots <目录>`）。

---

## 示例 1：Claude Desktop —— 跨文档查证、自动折叠重复副本并提取原文

适用场景：办公文档散落在桌面、微信文件夹、历年备份里，让 AI 自动去重找到最新版本，并读取关键条款起草汇总材料。

### 1.1 直接抄入配置

编辑 `%APPDATA%\Claude\claude_desktop_config.json`（把 `<你的用户名>` 换成你的 Windows 用户名，例如 `Administrator`）：

```json
{
  "mcpServers": {
    "wispseek": {
      "command": "C:\\Users\\<你的用户名>\\AppData\\Local\\Programs\\WispSeek\\wispseek.exe",
      "args": [
        "mcp",
        "--db",
        "C:\\Users\\<你的用户名>\\AppData\\Local\\WispSeek\\index.db"
      ]
    }
  }
}
```

重启 Claude Desktop 后，在对话框工具图标中即可看到 6 个只读工具：`wispseek_search`、`wispseek_search_batch`、`wispseek_read_excerpt`、`wispseek_recent_files`、`wispseek_index_status`、`wispseek_issue_files`。

### 1.2 直接可用的提问模板

> 帮我用 `wispseek_search` 查一下本机关于「安全生产 整改方案」的文档（开启 `dedup: true`、`max_tokens: 2000`，按修改时间或相关度排前面）。找出最新一份正文后，调用 `wispseek_read_excerpt` 读取前 3000 字，按「存在问题、整改措施、责任部门、完成时限」四栏整理成一张 Markdown 汇总表，并标注引用的原文件路径。

### 1.3 底层 MCP 调用示例（实测已验证）

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"claude-desktop","version":"1.0"}}}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"wispseek_search","arguments":{"query":"安全生产 整改方案","dedup":true,"max_tokens":2000,"snippet_chars":160,"limit":10}}}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"wispseek_read_excerpt","arguments":{"path":"<上一步返回的 hits[0].path>","offset_chars":0,"max_chars":3000}}}
```

预期返回特征：
- 相同内容的多份微信/备份副本会被折叠为 1 条主命中，并附带 `"copies": N` 与 `"other_paths": [...]`，大幅节省上下文 Token；
- 返回顶层自带 `index_updated_at` 与 `stale_seconds`，AI 可据此判断索引是否新鲜。

---

## 示例 2：Cursor / VS Code / Antigravity —— 并行批量查多专题 + 近期修改联动

适用场景：写方案、做调研或排查跨项目历史资料时，一次需要查 3–5 个不同关键词，用 `wispseek_search_batch` 单次并行并发查询，避免多轮往返拖慢响应。

### 2.1 直接抄入配置

在项目根目录创建 `.cursor/mcp.json`（Cursor）或在 VS Code / Antigravity 的 MCP 配置文件中加入：

```json
{
  "mcpServers": {
    "wispseek": {
      "command": "C:\\Users\\<你的用户名>\\AppData\\Local\\Programs\\WispSeek\\wispseek.exe",
      "args": [
        "mcp",
        "--db",
        "C:\\Users\\<你的用户名>\\AppData\\Local\\WispSeek\\index.db"
      ]
    }
  }
}
```

### 2.2 直接可用的提问模板

> 我正在起草年度工作总结，请只调用一次 `wispseek_search_batch` 并行检索以下 3 个专题（共享预算 `max_tokens: 4500`，每个专题最多返回 5 条、自动去重）：
> 1. `年度预算 审批`（限定 `ext: ".docx"` 或不限后缀）
> 2. `招标采购 合同`
> 3. `cwbb`（按文件名拼音首字母 `name_only: true` 找财务报表）
>
> 同时调用 `wispseek_recent_files` 查看最近修改的 10 份文档，结合两者列出一份「可用参考素材清单（含路径与修改时间）」。

### 2.3 底层 MCP 调用示例（实测已验证）

```json
{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"wispseek_search_batch","arguments":{"queries":[{"query":"年度预算 审批","limit":5},{"query":"招标采购 合同","limit":5},{"query":"cwbb","name_only":true,"limit":5}],"max_tokens":4500,"dedup":true}}}
{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"wispseek_recent_files","arguments":{"limit":10}}}
```

预期返回特征：
- 单次往返返回 `query_count: 3` 与按顺序排列的 `results[]`，共享 Token 预算并在超预算时精确标记 `truncated: true`；
- 某一条查询若语法有误仅该条返回结构化 `{code, message, hint}`，不会连累其余并发查询。

---

## 示例 3：Claude Code CLI / 通用 Stdio 客户端 —— 索引健康巡检与解析失败排查

适用场景：终端 Agent 接入本地文档库前先做「可信度检查」——确认索引多久前更新、覆盖了哪些目录、有哪些加密/损坏/未开 OCR 的文件没进库，避免漏检而不自知。

### 3.1 直接抄入配置（一行命令行）

在 PowerShell 中直接注册到 Claude Code（其他支持 Stdio MCP 的 CLI 客户端同理，直接指定命令与参数即可）：

```powershell
claude mcp add wispseek -- "C:\Users\$env:USERNAME\AppData\Local\Programs\WispSeek\wispseek.exe" mcp --db "C:\Users\$env:USERNAME\AppData\Local\WispSeek\index.db"
```

### 3.2 直接可用的提问模板

> 先帮我体检一下本地 WispSeek 索引库：
> 1. 调用 `wispseek_index_status` 汇报已索引目录、全文文档数、最近更新距今秒数（`stale_seconds`）以及是否处于电池模式；
> 2. 调用 `wispseek_issue_files`（`limit: 20`）按分类汇报被跳过或解析失败的文件（如 `encrypted` 加密文档、`ocr_disabled` 未开 OCR 扫描件、`parse` 损坏文件），给出处理建议；
> 3. 再测试检索一个较生僻的关键词，如果零命中，把工具返回的 `hint` 原样解释给我。

### 3.3 底层 MCP 调用示例（实测已验证）

```json
{"jsonrpc":"2.0","id":20,"method":"tools/call","params":{"name":"wispseek_index_status","arguments":{}}}
{"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"wispseek_issue_files","arguments":{"limit":20}}}
{"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"wispseek_search","arguments":{"query":"完全不存在的九十九字超长无空格整句检索测试"}}}
```

预期返回特征：
- `wispseek_index_status` 返回 `roots`、`indexed`、`docs`、`cloud_placeholders`、`error_breakdown`、`skipped_breakdown`、`index_updated_at`、`stale_seconds`；
- `wispseek_issue_files` 返回按原因归类的明细列表（可加 `"error_kind": "encrypted"` 等过滤）；
- 零命中时响应自动附带可操作 `hint`（例如提示拆分为 2–3 个核心短词组合或改用 `name_only: true`）。

---

## 常见问题排查

| 现象 | 排查与解决 |
|---|---|
| 客户端报 `ENOENT` / 找不到命令 | 检查 `command` 路径中的反斜杠是否写成双反斜杠 `\\`，以及 `wispseek.exe` 是否确实存在（便携版填写你解压后的实际路径）。 |
| 返回 `indexed: 0` 或零命中 | 检查 `--db` 路径是否与 GUI 实际使用的索引库一致（默认 `%LOCALAPPDATA%\WispSeek\index.db`），可先在 GUI 点一次「更新索引」。 |
| 读某文件报 `SECRET_BLOCKED` | 这是 WispSeek Secret Firewall 的主动保护（拦截 `.env`、`*.key`、`*.pem`、`credentials.json` 等凭证文件），防止本地私钥泄露给外部模型。 |
| 读云盘文件报 `CLOUD_PLACEHOLDER` | 该文件仅存在于云端（OneDrive / 坚果云 / WPS 云盘按需占位符），WispSeek 主动拦截防止触发静默大流量下载；如需读取请在资源管理器中先下载到本地。 |
