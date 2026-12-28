# WispSeek v0.3.9 — 国内纯 CDN 零限流极速更新通道

本版本专门彻底解决国内办公/单位出口 IP 在「检查更新」时触发 GitCode API `HTTP 429` 限流、被迫回退慢速 GitHub 下载安装包的问题：

## 核心更新

### 1. 国内纯 CDN 静态发现通道（零 API 限流）
- 检查更新改为优先直连 `https://gitcode.com/honix/wispseek/releases/download/latest/latest.json`（302 直达 `file-cdn.gitcode.com`），彻底绕开 `api.gitcode.com` 的匿名限流，毫秒级发现新版本。
- 严格校验 SemVer 版本标签防路径穿越，并在下载安装前**强制离线验证 `SHA256SUMS.txt.sig` 的 Ed25519 签名**与安装包 SHA-256 哈希，安全等级与 GitHub 官方源完全一致。

### 2. 跨源国内 CDN 下载加速
- 在默认「国内镜像优先（自动回退）」模式下，即便版本号通过 GitHub 发现，下载 7.5 MB 安装包前也会自动探测国内 CDN 是否已有带 Ed25519 签名的同版本包，自动切换国内满速下载。

### 3. 包含 `v0.3.8` 全部一线试用改进
- 修复国内 Windows `.zip` / `.tar` / `.rar` 中文文件名 CP437 乱码并支持旧库无痛自动自愈；
- 左右面板鼠标悬停完整文件名+路径气泡提示 + Finder 风格中间省略；
- 默认「综合排序（相关度 + 时间加权）」、持久化记忆排序偏好、同文档绿色「最新」微标。

---

## 安装与下载
- **国内 CDN 直连（推荐，2 秒下完）**：`https://gitcode.com/honix/wispseek/releases/download/v0.3.9/WispSeek-Setup-0.3.9-x64-Full.exe`
- **GitHub 官方 Release**：`https://github.com/honix9/wispseek/releases/tag/v0.3.9`
- **SmartScreen 说明**：安装包目前未购买商业代码签名证书，首次运行若弹出「Windows 已保护你的电脑」，核对 `SHA256SUMS.txt` 与 `SHA256SUMS.txt.sig` 后点 **更多信息 → 仍要运行** 即可。
