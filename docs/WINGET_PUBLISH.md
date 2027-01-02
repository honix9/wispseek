# WispSeek Winget 清单核对与上架提交流程

本文档说明如何校验并提交 WispSeek 的官方多文件 Winget 清单至 [`microsoft/winget-pkgs`](https://github.com/microsoft/winget-pkgs)，打通 `winget install WispSeek.WispSeek` 一行命令安装体验。

---

## 一、v0.4.0 清单实测核对结果

清单目录：[`packaging/winget/manifests/w/WispSeek/WispSeek/0.4.0/`](../packaging/winget/manifests/w/WispSeek/WispSeek/0.4.0/)（4 文件 Schema `1.6.0`，符合 `microsoft/winget-pkgs` 官方 PR 规范）：

| 文件 | 作用 | 状态 |
|---|---|---|
| `WispSeek.WispSeek.yaml` | 版本索引（`PackageVersion: 0.4.0`） | 已通过 `winget validate` |
| `WispSeek.WispSeek.installer.yaml` | 安装器地址、SHA-256、Inno `ProductCode` 与静默参数 | 已实时下载核对一致 |
| `WispSeek.WispSeek.locale.en-US.yaml` | 英文默认元信息与发布说明链接 | 已通过 `winget validate` |
| `WispSeek.WispSeek.locale.zh-CN.yaml` | 中文元信息与发布说明链接 | 已通过 `winget validate` |

### 实测下载校验信息（`v0.4.0`）
- **InstallerUrl**：`https://github.com/honix9/wispseek/releases/download/v0.4.0/WispSeek-Setup-0.4.0-x64-Full.exe`（HTTP 200，`8,626,962 bytes`）
- **InstallerSha256**：`15383E3E19A9A0F7D2EE0D708F3F2B2BB9AF509868B2D68A9EADF04E137CF41A`（与线上实时下载及 `dist/SHA256SUMS.txt` 逐字符一致）
- **ReleaseDate**：`2027-01-02`（与 GitHub Release `published_at` 一致）
- **AppsAndFeaturesEntries / ProductCode**：`{B7F4D8C1-92A4-4E6B-8D1E-5A9F2C4E1088}_is1`（对应 `installer/wispseek-full.iss` 的 `AppId`）

---

## 二、提交前本地必跑验证（2 条命令）

```powershell
# 1. 官方 Schema 与语法校验
winget validate --manifest packaging\winget\manifests\w\WispSeek\WispSeek\0.4.0

# 2. （推荐）本地沙盒试装校验（确保静默安装与 ARP 卸载注册表项与清单完全匹配）
winget settings --enable LocalManifestFiles
winget install --manifest packaging\winget\manifests\w\WispSeek\WispSeek\0.4.0
```

如需复核线上安装包与清单 SHA-256 一致性，可直接运行：
```powershell
$url = "https://github.com/honix9/wispseek/releases/download/v0.4.0/WispSeek-Setup-0.4.0-x64-Full.exe"
$tmp = Join-Path $env:TEMP "wispseek-winget-check.exe"
Invoke-WebRequest -Uri $url -OutFile $tmp -UseBasicParsing
(Get-FileHash $tmp -Algorithm SHA256).Hash.ToUpperInvariant()
Remove-Item $tmp -Force
```

---

## 三、向 `microsoft/winget-pkgs` 提交 PR（一键可执行清单）

本仓库已提供自动化预检与提交流水线脚本 [`scripts/submit-winget-pr.ps1`](../scripts/submit-winget-pr.ps1)，自动串联 **`winget validate` → 线上安装包实测下载校验 SHA-256 → 生成 PR 标题/描述或直接提交**。

### Step 0：一键预检（随时可跑，零副作用）
```powershell
.\scripts\submit-winget-pr.ps1 -Version 0.4.0 -DryRun
```

### 方式 A：使用微软官方 `wingetcreate` 一键提 PR（推荐，最省事）

1. 安装 `Microsoft.WingetCreate`：
   ```powershell
   winget install Microsoft.WingetCreate
   ```
2. 准备具备 `public_repo` 权限的 GitHub Personal Access Token 并执行：
   ```powershell
   $env:GITHUB_TOKEN = "<YOUR_GITHUB_PAT>"
   .\scripts\submit-winget-pr.ps1 -Version 0.4.0 -UseWingetCreate
   ```
3. 后续发布新版本（如 `0.4.1`）时，直接更新清单并提 PR：
   ```powershell
   wingetcreate update WispSeek.WispSeek `
     -v 0.4.1 `
     -u https://github.com/honix9/wispseek/releases/download/v0.4.1/WispSeek-Setup-0.4.1-x64-Full.exe `
     -s --token $env:GITHUB_TOKEN
   ```

### 方式 B：手动 Fork + 脚本自动建分支推送（不依赖 `wingetcreate`）

1. 浏览器打开 [`https://github.com/microsoft/winget-pkgs`](https://github.com/microsoft/winget-pkgs) 点击右上角 **Fork** 到个人账号（如 `honix9`）。
2. 执行脚本自动克隆、拷入 4 文件清单、复检 `winget validate`、提交并推送 `wispseek-0.4.0` 分支：
   ```powershell
   .\scripts\submit-winget-pr.ps1 -Version 0.4.0 -ForkOwner honix9
   ```
3. 打开脚本输出的一键 PR 链接（`https://github.com/microsoft/winget-pkgs/compare/master...honix9:wispseek-0.4.0?expand=1`），粘贴下方模板发起 PR。
4. 首次向 `microsoft/winget-pkgs` 提 PR 时，微软机器人会自动评论一条 CLA 签署链接，点进去用 GitHub 授权一次即可，随后等待 Azure Pipelines 沙盒安装验证 + 维护者合并（通常 1–3 个工作日）。

---

## 四、PR 标题与描述模板（直接复制）

**PR Title**：
```text
New package: WispSeek.WispSeek version 0.4.0
```

**PR Description**：
```markdown
### Package Summary
- **PackageIdentifier**: `WispSeek.WispSeek`
- **PackageVersion**: `0.4.0`
- **InstallerType**: Inno Setup (`x64`, user scope, silent switches `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART`)
- **InstallerUrl**: https://github.com/honix9/wispseek/releases/download/v0.4.0/WispSeek-Setup-0.4.0-x64-Full.exe
- **InstallerSha256**: `15383E3E19A9A0F7D2EE0D708F3F2B2BB9AF509868B2D68A9EADF04E137CF41A`
- **License**: MIT OR Apache-2.0 (open source, Rust + native Win32)

### Pre-Submission Checklist
- [x] Have you signed the [Contributor License Agreement](https://cla.opensource.microsoft.com/microsoft/winget-pkgs)?
- [x] Have you checked that there aren't other open [pull requests](https://github.com/microsoft/winget-pkgs/pulls) for the same manifest update/change?
- [x] This PR only modifies one (1) manifest
- [x] Have you validated your manifest locally with `winget validate --manifest <path>`?
- [x] Have you tested your manifest locally with `winget install --manifest <path>`?
- [x] Does your manifest conform to the [1.6 schema](https://github.com/microsoft/winget-cli/tree/master/schemas/JSON/manifests/v1.6.0)?
```

---

## 五、常见审核驳回项自检

- **必须用多文件清单**：`microsoft/winget-pkgs` 不再接受单文件 singleton YAML（`packaging/winget/WispSeek.yaml` 仅供本地参考，提 PR 一律用 `manifests/w/WispSeek/WispSeek/<version>/`）。
- **Installers URL 必须为已公开的正式 Release（非 Draft）** 且与 `InstallerSha256` 完全一致。
- **`AppsAndFeaturesEntries.DisplayName` / `ProductCode`** 必须与 Inno Setup 写入卸载表项一致（本仓库已按 `installer/wispseek-full.iss` 对齐为 `WispSeek (Full PDFium Edition) version <ver>` 与 `{B7F4D8C1-92A4-4E6B-8D1E-5A9F2C4E1088}_is1`）。
- **SmartScreen / 签名说明**：未签名的开源安装包在 `winget-pkgs` 允许上架，但需通过 Windows Defender 病毒扫描且无恶意行为；同步推进 [DISTRIBUTION_GUIDE.md](DISTRIBUTION_GUIDE.md) 中的 SignPath 免费签名可进一步提升下载转化率。
