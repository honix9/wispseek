# Windows Package Manager Distribution (Winget / Scoop / Chocolatey)

## 1. Winget (`microsoft/winget-pkgs`)
- **Manifests**: `packaging/winget/manifests/w/WispSeek/WispSeek/0.4.1/` (`winget validate` passed, live SHA-256 verified).
- **Status**: PR submitted → [`microsoft/winget-pkgs#525517`](https://github.com/microsoft/winget-pkgs/pull/525517).

## 2. Scoop (`packaging/scoop/wispseek.json`)
- **Asset**: `WispSeek-0.4.1-windows-x64-full-pdfium.zip`
- **SHA-256**: `715309d572499697bf62fd2d9ee771b7beb30e904943379f7c9ddd5e42c21d1c` (verified live against GitHub Release `v0.4.1`).
- **Immediate Zero-Gate Install (works right now)**:
  ```powershell
  scoop install https://raw.githubusercontent.com/honix9/wispseek/main/packaging/scoop/wispseek.json
  ```
- **Submitting to Official `ScoopInstaller/Extras` Bucket (Actual Gate)**:
  - `ScoopInstaller/Extras` enforces an automated notability threshold (**≥ 75 GitHub stars** or equivalent community adoption); PRs below 75 stars are auto-closed by the Scoop bot.
  - Once `honix9/wispseek` reaches ≥ 75 stars, fork `ScoopInstaller/Extras`, copy `packaging/scoop/wispseek.json` to `bucket/wispseek.json`, run `.\bin\checkver.ps1 wispseek -u`, and open PR `wispseek: Add version 0.4.1`.

## 3. Chocolatey (`packaging/chocolatey/`)
- **Files Ready**: `wispseek.nuspec`, `tools/chocolateyInstall.ps1`, `tools/chocolateyUninstall.ps1`, `tools/VERIFICATION.txt`.
- **Asset**: `WispSeek-Setup-0.4.1-x64-Full.exe`
- **SHA-256**: `16DA939B81E0C1A7E88832B88B0EE7DEE9A4C559907A02DA3D8ED8D7106EDF98` (verified live against GitHub Release `v0.4.1`).
- **Submission Gate (requires maintainer's Chocolatey Community account + API key)**:
  ```powershell
  cd packaging\chocolatey
  choco pack
  choco push .\wispseek.0.4.1.nupkg --source https://push.chocolatey.org/ --api-key <YOUR_CHOCO_API_KEY>
  ```
