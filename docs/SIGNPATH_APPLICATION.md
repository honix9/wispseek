# SignPath Foundation Free Open-Source Code Signing Application Kit

This document contains the **ready-to-submit application text** for the [SignPath Foundation Free Open Source Code Signing Program](https://signpath.org/open-source), the exact checklist of steps the repository owner must perform personally, and the exact GitHub Secret/Variables needed to activate automated Authenticode signing in [`.github/workflows/release.yml`](../.github/workflows/release.yml) with **zero further code changes**.

---

## 1. Ready-to-Submit Application Text (Copy & Paste)

- **Project Name**: `WispSeek`
- **Public Source Repository URL**: `https://github.com/honix9/wispseek`
- **Releases URL**: `https://github.com/honix9/wispseek/releases`
- **License (OSI-approved, SPDX)**: `MIT OR Apache-2.0` (dual-licensed; no commercial dual-licensing, no closed-source components)
- **Code Signing & Privacy Policy URL**: `https://github.com/honix9/wispseek/blob/main/CODE_SIGNING.md`
- **Third-Party Licenses URL**: `https://github.com/honix9/wispseek/blob/main/THIRD_PARTY.md`
- **CI / Build System**: GitHub Actions on **100% GitHub-hosted runners** (`windows-latest`, `ubuntu-latest`, `macos-latest`), workflow `.github/workflows/release.yml`
- **Artifacts to Sign**:
  - `WispSeek-Setup-<version>-x64-Full.exe` (Inno Setup 6 Windows installer, x64)
  - `WispSeek-Setup-<version>-x64-Lite.exe` (Inno Setup 6 Windows installer, x64)
  - `wispseek.exe` and `wispseek-gui.exe` (Rust + native Win32 binaries packaged in installers & portable ZIPs)

### Project Description (copy into application form)

> **WispSeek** is a free, open-source (`MIT OR Apache-2.0`), 100% local full-text document search engine for Windows built in Rust and native Win32/GDI+ (no Electron or WebView2; ~3.4 MB tray idle RAM, 0% idle CPU). It indexes local office documents (`.docx`, `.xlsx`, `.pptx`, `.wps`, `.et`, `.dps`, `.ofd`, `.pdf`, `.rtf`), ebooks (`.epub`), emails (`.eml`, `.msg`), archives, images (via built-in Windows WinRT OCR), and source code using SQLite FTS5, and provides a strictly read-only offline MCP server for local AI assistants.
>
> **Privacy & Security**: Zero telemetry, zero background analytics, automatic Secret Firewall blocking credential files (`.env`, `*.pem`, `*.key`), and strictly opt-in HTTPS updates verified by an offline Ed25519 signature (`SHA256SUMS.txt.sig`).
>
> **Build Provenance & Open-Source Purity**: All release binaries are built reproducibly on GitHub-hosted `windows-latest` runners via `.github/workflows/release.yml` from tagged commits (`v*`) on `main` after passing 3-OS CI (`ci.yml`). Bundled optional third-party components in the Full edition are strictly OSI-approved open source: `pdfium.dll` (Apache-2.0, downloaded directly from `bblanchon/pdfium-binaries` releases) and `BAAI/bge-small-zh-v1.5` quantized weights (MIT).

### Maintainer Roles (fill in your details before submitting)

- **Repository Owner / Committer / Approver**: `honix9` (`<填写你的真实姓名与常用联系邮箱>`)
- **Signing Policy**: Only tagged releases (`refs/tags/v*`) built on GitHub-hosted `windows-latest` runners after full CI passes are submitted for release signing.

---

## 2. Steps That Require the Repository Owner Personally

The automated pipeline is already prepared, but SignPath Foundation requires human identity and account-level actions from the repository owner (`honix9`):

1. **Confirm GitHub MFA (2FA)** is enabled on your GitHub account (`Settings → Password and authentication`).
2. **Submit the SignPath OSS Application** at `https://signpath.org/open-source` using the copy-paste text in Section 1 (typical human review time: **1–4 weeks**; note that SignPath may evaluate public user adoption/stars and active release history).
3. **Create SignPath Account & Enable MFA** once the approval email arrives.
4. **Install the SignPath GitHub App** on `honix9/wispseek` (follow the link in the SignPath dashboard so SignPath can independently verify GitHub Actions build provenance).
5. **Configure Project & Artifact Configuration in SignPath Dashboard**:
   - Create a Project (e.g., slug `wispseek`) linked to `honix9/wispseek` and `.github/workflows/release.yml`.
   - Create a Signing Policy (e.g., slug `release-signing`) restricted to `refs/tags/v*` and require maintainer approval if desired.
   - Configure Artifact Configuration to sign `*.exe` files inside the uploaded GitHub workflow artifact (`release-assets-x86_64-pc-windows-msvc`).
   - Generate an API Token for the CI user scoped strictly to submitting signing requests for this project.
6. **Add the 1 Secret + 3 Variables to GitHub** (Section 3 below).

---

## 3. Exact GitHub Secrets & Variables to Fill After Approval (Zero Code Changes Required)

`.github/workflows/release.yml` (`publish-release` job, environment `release`) already checks for all 4 values below. When any value is empty, SignPath signing is skipped cleanly; **the moment all 4 values are set, every future `v*` tag automatically Authenticode-signs the Windows installers, verifies `Get-AuthenticodeSignature == Valid`, and then generates `SHA256SUMS.txt` + Ed25519 signature over the signed binaries**.

| GitHub Location | Exact Name | Example / Where to Get It |
|---|---|---|
| **Settings → Environments → `release` → Environment secrets** | `SIGNPATH_API_TOKEN` | API token created in SignPath Dashboard → Users → CI User |
| **Settings → Secrets and variables → Actions → Variables** | `SIGNPATH_ORGANIZATION_ID` | UUID shown in SignPath Dashboard → Organization Settings |
| **Settings → Secrets and variables → Actions → Variables** | `SIGNPATH_PROJECT_SLUG` | Project slug created in SignPath (e.g. `wispseek`) |
| **Settings → Secrets and variables → Actions → Variables** | `SIGNPATH_SIGNING_POLICY_SLUG` | Signing policy slug (e.g. `release-signing`) |

> **Also remember** (for full end-to-end automated tag publishing): keep `WISPSEEK_ED25519_KEY` (your offline Ed25519 private key) and `GITCODE_TOKEN` in the protected `release` Environment Secrets so GitHub Actions signs `SHA256SUMS.txt.sig` over the **Authenticode-signed** installers and mirrors identical bytes to GitCode CDN.

---

## 4. Verification Checklist on First Signed Release

After filling the 4 entries above and pushing a test/release tag `vX.Y.Z`:
1. Confirm `publish-release` step `Check SignPath Foundation configuration` outputs `enabled=true`.
2. Confirm `Authenticode sign Windows assets via SignPath Foundation` succeeds and `Verify Authenticode signatures on Windows installers` prints `Valid` for both `WispSeek-Setup-*-Full.exe` and `WispSeek-Setup-*-Lite.exe`.
3. Download the published installer on a clean Windows machine and run:
   ```powershell
   Get-AuthenticodeSignature .\WispSeek-Setup-X.Y.Z-x64-Full.exe | Format-List Status, SignerCertificate
   ```
4. Submit the signed installer hash once to [Microsoft Defender Security Intelligence](https://www.microsoft.com/en-us/wdsi/filesubmission) (as *Software developer*) to accelerate SmartScreen reputation convergence.
