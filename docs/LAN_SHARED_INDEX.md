# 局域网共享索引设计文档与安全边界（`LAN_SHARED_INDEX.md`）

## 1. 设计目标与默认安全基线

面向小团队/科室共享资料库（如部门公文库、项目归档库），允许一台宿主机建库后，局域网内同事通过轻量 HTTP 只读协议检索共享目录，无需每台电脑重复拉取和索引几百 GB 共享盘。

**不可妥协的安全红线（默认关闭）**：
1. **默认彻底关闭**：常规桌面版 `wispseek-gui` 与默认 `wispseek serve` 永远仅绑定 `127.0.0.1` 回环地址，绝不监听局域网网卡。仅当管理员显式调用 `ApiServer::start_lan_readonly(...)`（或后续显式 CLI 开关）且指定共享白名单目录与高熵令牌时才启用。
2. **严格只读协议**：局域网模式强制屏蔽所有写操作（`POST /api/scan`、`POST /api/roots`、`POST /api/reset`、`POST /api/optimize` 等全部返回 `403 Forbidden`），且底层直接打开只读 SQLite 连接或只读路由表，客户端无法修改索引、无法触发全盘扫描、无法删除任何文件。
3. **全请求强制高熵令牌鉴权**：包括 `GET /api/search`、`GET /api/file`、`GET /api/status` 在内的**每一个**局域网端点都必须携带 `Authorization: Bearer <token>`（最小长度 ≥ 32 字节，推荐 64 位随机十六进制），服务端采用**恒定时间字节比较**（防计时侧信道）校验，无令牌或错误令牌一律返回 `401 Unauthorized`。
4. **目录级最小权限隔离（Root ACL）**：必须显式传入 `allowed_roots` 白名单目录。查询自动注入前缀过滤，`/api/file?id=` 二次核验目标路径是否落在 `allowed_roots` 内；宿主机上的桌面、个人文档、其他盘符对局域网客户端完全不可见（越权读取返回 `403 Forbidden`）。
5. **隐私与防泄露双闸门**：
   - 所有命中摘要与原文预览继续强制经过 **Secret Firewall**（拦截 `.env`/`*.key`/`*.pem`/`id_rsa` 等凭证文件，并对正文内联密钥自动打码）；
   - 云盘按需占位符保护继续生效，防止局域网查询触发宿主机静默下载云盘文件；
   - `index.db.token`（宿主机本地控制令牌）与局域网只读令牌完全分离，绝不复用。

---

## 2. 局域网只读协议定义

| 方法与路径 | 鉴权要求 | 行为说明 |
|---|---|---|
| `GET /api/health` | 需 `Bearer <lan_token>` | 返回 `{"ok":true,"mode":"lan_readonly","version":"..."}` |
| `GET /api/status` | 需 `Bearer <lan_token>` | 返回索引计数、新鲜度与已授权共享根目录数（不暴露宿主机非共享根目录） |
| `GET /api/search?q=...&limit=...` | 需 `Bearer <lan_token>` | 仅在 `allowed_roots` 范围内检索，结果经 Secret Firewall 脱敏 |
| `GET /api/file?id=<id>` | 需 `Bearer <lan_token>` | 校验 `id` 对应文件严格位于 `allowed_roots` 内且非凭证/云盘占位符后返回脱敏正文 |
| 所有 `POST` / 其他写路由 | 拒绝 | 统一返回 `403 {"error":"lan_read_only"}` |

---

## 3. 最小原型实现与诚实安全边界说明

本仓库已在 `src/api.rs` 实现最小只读原型 **`ApiServer::start_lan_readonly(store, bind_addr, lan_token, allowed_roots)`** 并通过 [v265_lan_shared_readonly.rs](../tests/v265_lan_shared_readonly.rs) 安全门禁测试（验证未鉴权 401、错令牌 401、写接口 403、越权目录隔离、凭证文件拦截、恒定时间比较）。

> **诚实声明（为何暂不直接放开 GUI 一键局域网开关）**：
> 为守住 WispSeek 零外部 TLS 库依赖与 `~5.6 MB` 极致体积，当前原型为 **明文 HTTP**，**尚未内置原生 TLS/mTLS 加密传输**。
> - **可安全使用场景**：受信内网 + 前置反向代理终止 HTTPS（如 Caddy / Nginx + 内网证书），或运行在 WireGuard / Tailscale 加密组网之上；
> - **禁止直接裸奔场景**：不可在公共 Wi-Fi、不可信办公网段或公网直接裸露明文 HTTP 端口（明文传输会导致局域网嗅探截获 Bearer Token 与检索正文）。
> 因此现阶段仅作为实验性受控 API + 设计规范保留，GUI 默认不提供一键裸开入口，待未来评估引入轻量 TLS 或 Tailscale/反向代理向导后再决定是否产品化。
