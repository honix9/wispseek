# Code Signing & SmartScreen Reputation Policy

## Current Status: Unsigned (Ed25519 Verified; SignPath OSS CI Hook Ready)

WispSeek release binaries are **currently not Authenticode-signed** (application to the free **SignPath Foundation** open-source program is prepared and wired into GitHub Actions, pending project approval).

Because unsigned Windows executables trigger Windows Defender SmartScreen (*"Windows protected your PC"*):
1. Verify file integrity and the offline Ed25519 signature (`SHA256SUMS.txt` + `SHA256SUMS.txt.sig`) before running.
2. In SmartScreen, click **More info** → **Run anyway**（中文界面：**更多信息** → **仍要运行**）.
3. Or build directly from source: `cargo build --release`.

---

## Code Signing Options: Cost, Eligibility & SmartScreen Reputation Comparison

> **Key 2024+ Policy Fact**: Under the Microsoft Trusted Root Program updates (2024), Microsoft **deprecated instant SmartScreen bypass for EV code signing certificates**. Today, **OV, EV, and Azure Artifact Signing all start with unknown reputation** on a brand-new publisher/certificate and build SmartScreen trust through download telemetry plus optional submissions to [Microsoft Defender Security Intelligence](https://www.microsoft.com/en-us/wdsi/filesubmission).

| Option | Annual Cost (USD) | Eligibility & Real Thresholds | CI/CD Automation | SmartScreen Reputation Behavior | Recommendation for WispSeek |
|---|---:|---|---|---|---|
| **Unsigned + Ed25519 (`SHA256SUMS.txt.sig`)** *(current)* | **$0** | None; works immediately on GitHub & GitCode | Full (`wispseek sign`) | Always shows SmartScreen warning on fresh download; prevents tampering inside WispSeek auto-updater | Baseline integrity layer (always kept) |
| **SignPath Foundation (Free OSS)** | **$0** | OSI license (`MIT OR Apache-2.0`), public repo, no closed-source code, active releases, GitHub+SignPath MFA, **100% builds on GitHub-hosted runners**, manual Foundation review (typically requires real public user adoption / community traction) | **Native GitHub Action** (`signpath/github-action-submit-signing-request@v3`, already wired in `release.yml`) | Issues trusted OSS Authenticode cert from SignPath HSM; builds publisher reputation across releases without paying CA fees | **Best path (#1)** — CI already wired; apply once initial user traction is established |
| **Individual Cloud OV (e.g. Certum SimplySign)** | **~$70 – $150 / yr** | Individual passport/ID KYC + cloud/mobile OTP (CA/B Forum FIPS 140-2 L2 hardware/cloud key rule since 2023) | Semi-automated (cloud HSM / token PIN) | Eliminates "Unknown Publisher"; SmartScreen warning clears after organic download volume + Defender submissions | Fallback if immediate named-publisher signature is needed before SignPath approval |
| **Organization OV (DigiCert / Sectigo / SSL.com)** | **$150 – $350 / yr** | Registered legal entity + DUNS/phone verification + FIPS hardware token or Cloud HSM (extra fee) | Good with Cloud HSM (`eSigner` / `KeyLocker`) | Same organic reputation ramp-up as EV since 2024; publisher displays organization legal name | Only justified if backed by a registered company |
| **Organization EV** | **$300 – $650 / yr** | Strict corporate legal vetting + hardware token / Cloud HSM; **unavailable to individuals** | Cloud HSM required for unattended CI | **No longer grants day-0 SmartScreen bypass** (deprecated 2024); slightly faster reputation ramp than OV | **Not recommended** (poor ROI after 2024 Microsoft policy change) |
| **Azure Artifact Signing** *(formerly Trusted Signing)* | **$9.99 / mo** (~$120/yr, 5,000 sigs/mo) | **Strict geo lock**: Individual Public Trust is restricted to **US & Canada only**; Org Public Trust covers US/CA/EU/UK/AU/NZ/JP/KR/SG/CH/NO/IL (**Mainland China individuals/entities are ineligible**) | Excellent (`azure/trusted-signing-action`) | Organic reputation ramp-up (no instant bypass), short-lived 3-day certs auto-timestamped | **Ineligible** for China-based individual/org maintainers |

---

## SignPath Foundation Free OSS Integration & Actual Gatekeepers

`.github/workflows/release.yml` already includes an opt-in **SignPath Foundation** signing stage (`sign-windows-signpath`) that complies with SignPath's build-provenance rules:
- All Windows artifacts are built strictly on GitHub-hosted `windows-latest` runners and uploaded via `actions/upload-artifact@v4` with explicit `artifact-id` output.
- When `SIGNPATH_API_TOKEN` is **not** configured, the step is skipped cleanly with zero impact on existing releases.
- Once SignPath Foundation approves the project, enabling Authenticode signing requires **zero code changes**:
  1. Enable MFA on maintainer GitHub accounts and install the **SignPath GitHub App** on `honix9/wispseek`.
  2. Submit the free OSS application at `https://signpath.org/open-source` (real hurdles: human review queue of ~1–4 weeks, requirement that all bundled components remain OSI-open-source — `pdfium.dll` is Apache-2.0 and `bge-small-zh-v1.5` is MIT — and demonstrated real-world community adoption).
  3. Add GitHub Environment `release` secret `SIGNPATH_API_TOKEN` and repository variables `SIGNPATH_ORGANIZATION_ID`, `SIGNPATH_PROJECT_SLUG`, and `SIGNPATH_SIGNING_POLICY_SLUG`.
  4. For each newly signed release, optionally submit the installer hash to [Microsoft Defender Security Intelligence](https://www.microsoft.com/en-us/wdsi/filesubmission) as a software developer to accelerate SmartScreen reputation convergence.

---

## Integrity & Offline Signature Verification

Every official release (`v0.3.5+`) publishes both:
- `SHA256SUMS.txt` — SHA-256 hashes of all installers and portable ZIP archives.
- `SHA256SUMS.txt.sig` — offline Ed25519 signature over `SHA256SUMS.txt` verifiable against WispSeek's embedded 32-byte release public key (`5ae9b1d3b1e76ee2556d91114dfb5e114dd149536b86106fcd2b6e1a1dfb1e7f`).

```powershell
# Verify installer SHA-256 against SHA256SUMS.txt
Get-FileHash .\WispSeek-Setup-0.4.1-x64-Full.exe -Algorithm SHA256

# Verify SHA256SUMS.txt against SHA256SUMS.txt.sig using WispSeek CLI
wispseek sign --verify .\SHA256SUMS.txt .\SHA256SUMS.txt.sig
```

## Maintainers & Release Workflow
- **Maintainers**: Repository owners of [`honix9/wispseek`](https://github.com/honix9/wispseek) who review changes and publish tagged releases from `main`.
- **Signing Key Hygiene**: The Ed25519 release private key is stored offline outside the repository; Authenticode signing via SignPath will only sign tagged builds produced by reproducible GitHub-hosted CI pipelines.

## Privacy Policy
WispSeek is a **100% local, offline-first desktop document search engine**:
- **Zero Telemetry**: WispSeek does not collect, store, or transmit analytics, crash dumps, search queries, document contents, or hardware identifiers.
- **Strictly Opt-In Network Access**:
  - Automatic update checks are **disabled by default** (`update.auto_check = false`). When manually triggered or opted in, WispSeek only contacts HTTPS 443 allowlisted release endpoints (domestic GitCode mirror `honix/wispseek` with mandatory Ed25519 verification, or official GitHub Releases `honix9/wispseek`) and strictly checks `SHA256SUMS.txt` before applying any update.
  - Optional local semantic reranking strictly enforces loopback-only addresses (`127.0.0.1`, `localhost`, `::1`).
- **Secret Firewall**: Credential files (`.env`, `.pem`, `.key`, etc.) are never indexed, and inline secrets are redacted before FTS5 tokenization, snippet display, or local MCP responses.
