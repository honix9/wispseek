# WispSeek 插件接口评估与架构决策（`PLUGIN_DESIGN.md`）

## 一、明确结论：**当前阶段不做通用插件系统（No-Go）**

在 `v0.4.x – v0.5.x` 阶段，**明确不实现**进程内动态库（DLL/SO）、脚本引擎（Lua/JS）或 WASM 通用插件系统；仅继续保留当前已有的轻量外部命令槽位（`plugins/7z.exe`、`plugins/unrar.exe` 与 `pdfium.dll`）。

只有在满足下文「第四节：重启触发门槛」时，才按「第五节：最小子进程 JSONL 协议草案」实现**仅限文本提取层**的进程外插件。

---

## 二、为什么现在不做（4 条硬理由）

1. **守住体积与低内存核心护城河**
   - WispSeek 的核心差异化是 **Lite 安装包 ~5.6 MB、托盘私有内存 ~3.4 MB、闲置 CPU 0%、零运行时依赖**。
   - 引入 Wasmtime / QuickJS / LuaJIT 等嵌入式运行环境会直接带来 4–18 MB 体积膨胀与常驻内存开销，得不偿失。
2. **安全边界与崩溃隔离不可退让**
   - WispSeek 当前所有二进制文档解析都运行在带 **30 秒超时 + Windows Job Object 1 GB 内存上限** 的隔离子进程池中，并统一经过 **Secret Firewall**（拦截 `.env`/`*.key` 与内联密钥脱敏）和**云盘占位符保护**。
   - 若开放进程内 DLL 插件加载到 `wispseek-gui.exe`，单个第三方插件崩溃或内存泄漏就会直接拖死主界面，且破坏 SignPath / SmartScreen 签名信誉审查（「不含闭源不可信二进制」）。
3. **办公刚需格式覆盖已达 95%+，缺口并非靠插件解决**
   - `.docx/.xlsx/.pptx/.doc/.xls/.xlsb/.ppt/.wps/.et/.dps/.ofd/.pdf(PDFium+OCR)/.eml/.msg/.epub/.zip/.7z/.tar.gz/.xmind/.ipynb/.sqlite` 与各类代码/文本已全部原生内置。
   - 相比写一套没人维护的插件市场，**大库性能、首次体验、备份迁移、签名信誉与中文召回精度**的投入产出比高出一个数量级。
4. **过早设计 ABI 会产生长期维护债**
   - 在没有外部插件作者生态之前强行冻结插件 API，既会锁死内部重构（如流式分块提取、页码坐标回传），又会增加测试矩阵和文档负担。

---

## 三、方案对比

| 方案 | 体积/内存影响 | 崩溃与安全隔离 | 跨语言门槛 | 结论 |
|---|---:|---|---|---|
| **进程内 C-ABI DLL / Rust cdylib** | 低 | **差**（直接崩溃宿主、绕过 Secret Firewall、影响签名审查） | 高（ABI/内存所有权脆弱） | **否决** |
| **内嵌 WASM（Wasmtime / Wasmer）** | **高**（+10–18 MB 体积） | 好（沙箱强） | 中（需编译 WASI） | **否决（违背极致轻量定位）** |
| **内嵌脚本引擎（QuickJS / Lua）** | 中（+2–5 MB） | 中（仍共享进程内存） | 低，但缺乏二进制文档解析生态 | **否决** |
| **进程外 Stdio JSONL 提取器（复用现有 Worker 沙箱）** | **零新增依赖（+0 MB）** | **强**（独立进程 + 1 GB Job Object + 30s 超时 + 宿主统一 Secret Firewall） | **极低**（Python/Go/Rust/C++ 任意 exe 均可写） | **唯一候选（达门槛再做）** |

---

## 四、何时重启实现（量化触发门槛）

满足以下**任意一条**才立项实现「进程外提取器插件 v1」：
1. 真实用户 Issue 中出现 **≥ 3 类无法内置的垂直专有格式刚需**（例如：CAD `.dwg`/`.dxf`、知网 `.caj`、行业专用加密归档、本地 OneNote `.one`），且因许可证或体积过大（> 50 MB）不宜直接打进 WispSeek 安装包；
2. 出现明确的企业内网定制需求（例如需要把内部专用文档格式接入 WispSeek 索引，且客户团队愿意自维护一个命令行提取器）。

---

## 五、若未来触发：最小进程外插件协议草案（Extractor Contract v1）

核心原则：**不开放 UI 插件、不开放排序权重插件、不开放网络插件**，仅开放「文件路径 → 纯文本」的只读提取能力，100% 复用 `src/subproc.rs` 现有沙箱机制。

### 5.1 发现与信任机制（默认关闭 + SHA-256 钉扎）
- 目录：`%LOCALAPPDATA%\WispSeek\plugins\<plugin-id>\plugin.json`
- 必须由用户在设置页显式启用，且 `plugin.json` 必须声明可执行文件的 `sha256`，宿主启动前校验一致才允许拉起：

```json
{
  "contract_version": 1,
  "id": "caj-extractor",
  "extensions": [".caj"],
  "executable": "caj2txt-worker.exe",
  "sha256": "<64-hex-sha256>",
  "timeout_ms": 30000,
  "max_output_bytes": 4194304
}
```

### 5.2 Stdio JSON-Lines 交互协议
- 宿主写入 1 行请求到插件 `stdin`：
  ```json
  {"id":1,"path":"D:\\Papers\\demo.caj","max_bytes":4194304}
  ```
- 插件返回 1 行结果到 `stdout`：
  ```json
  {"id":1,"ok":true,"text":"提取出的纯文本内容...","error_kind":"","error_msg":""}
  ```

### 5.3 不可违背的安全硬约束
1. **宿主前置拦截**：云盘未落盘占位符、Secret Firewall 黑名单路径、超限大文件在调用插件前即由宿主截断，绝不交给插件打开。
2. **资源强隔离**：子进程挂入 Windows Job Object（`1 GB` 内存上限、`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`）与单文件 30 秒超时强杀。
3. **宿主后置脱敏**：插件返回的 `text` 仍强制经过 `crate::secrets::redact_secrets` 与截断上限后，才允许进入 FTS5 分词器。
4. **零退化保证**：插件崩溃或超时仅记录对应文件的 `error_kind = "parse"` / `"timeout"`，绝不影响主索引与关键词排序权重。
