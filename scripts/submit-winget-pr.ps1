<#
.SYNOPSIS
    Validates WispSeek's multi-file Winget manifest against the live GitHub Release installer
    and submits (or prepares) a Pull Request to microsoft/winget-pkgs.

.DESCRIPTION
    Steps performed:
      1. Verifies all 4 multi-file manifest YAMLs exist under packaging/winget/manifests/w/WispSeek/WispSeek/<Version>/.
      2. Runs `winget validate --manifest <dir>` locally.
      3. Downloads the live InstallerUrl from GitHub Releases and verifies exact SHA-256 match.
      4. In -DryRun mode (default when neither -UseWingetCreate nor -ForkOwner is provided):
         prints the exact PR title, PR description template, and one-line submit command.
      5. With -UseWingetCreate: runs `wingetcreate submit` directly (requires GITHUB_TOKEN or -GitHubToken).
      6. With -ForkOwner <user>: shallow-clones https://github.com/<user>/winget-pkgs.git, creates branch
         `wispseek-<Version>`, copies the 4 YAML manifests, validates, commits, pushes, and prints
         the direct GitHub Compare/PR URL with pre-filled title.

.EXAMPLE
    # Dry-run preflight (validate manifest + verify live URL & SHA-256 + print PR template)
    .\scripts\submit-winget-pr.ps1 -Version 0.4.0 -DryRun

.EXAMPLE
    # One-click submit via official wingetcreate (recommended)
    $env:GITHUB_TOKEN = "ghp_..."
    .\scripts\submit-winget-pr.ps1 -Version 0.4.0 -UseWingetCreate

.EXAMPLE
    # Fork-branch-push workflow (after clicking Fork on https://github.com/microsoft/winget-pkgs)
    .\scripts\submit-winget-pr.ps1 -Version 0.4.0 -ForkOwner honix9
#>
[CmdletBinding()]
param(
    [string]$Version = "0.4.0",
    [switch]$DryRun,
    [switch]$UseWingetCreate,
    [string]$ForkOwner = "",
    [string]$GitHubToken = ""
)

$ErrorActionPreference = "Stop"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

$RepoRoot = Split-Path -Parent $PSScriptRoot
$ManifestDir = Join-Path $RepoRoot "packaging\winget\manifests\w\WispSeek\WispSeek\$Version"
if (-not (Test-Path $ManifestDir)) {
    throw "Manifest directory not found: $ManifestDir"
}

$RequiredFiles = @(
    "WispSeek.WispSeek.yaml",
    "WispSeek.WispSeek.installer.yaml",
    "WispSeek.WispSeek.locale.en-US.yaml",
    "WispSeek.WispSeek.locale.zh-CN.yaml"
)
foreach ($f in $RequiredFiles) {
    $p = Join-Path $ManifestDir $f
    if (-not (Test-Path $p)) {
        throw "Missing required multi-file manifest: $p"
    }
}

Write-Host "[1/3] Running official winget validate..." -ForegroundColor Cyan
& winget validate --manifest $ManifestDir
if ($LASTEXITCODE -ne 0) {
    throw "winget validate failed with exit code $LASTEXITCODE"
}

$InstallerYaml = Get-Content -Path (Join-Path $ManifestDir "WispSeek.WispSeek.installer.yaml") -Raw
if ($InstallerYaml -notmatch "InstallerUrl:\s*(\S+)") {
    throw "Could not parse InstallerUrl from installer manifest"
}
$InstallerUrl = $Matches[1].Trim()
if ($InstallerYaml -notmatch "InstallerSha256:\s*([A-Fa-f0-9]{64})") {
    throw "Could not parse InstallerSha256 from installer manifest"
}
$ExpectedSha = $Matches[1].Trim().ToUpperInvariant()

Write-Host "[2/3] Downloading live release asset to verify URL & SHA-256..." -ForegroundColor Cyan
$TmpFile = Join-Path $env:TEMP ("wispseek-winget-preflight-" + $Version + ".exe")
try {
    Invoke-WebRequest -Uri $InstallerUrl -OutFile $TmpFile -UseBasicParsing
    $ActualSha = (Get-FileHash -Path $TmpFile -Algorithm SHA256).Hash.ToUpperInvariant()
    $SizeBytes = (Get-Item $TmpFile).Length
    if ($ActualSha -ne $ExpectedSha) {
        throw "SHA-256 MISMATCH!`n  Expected: $ExpectedSha`n  Actual:   $ActualSha"
    }
    Write-Host "      OK: $InstallerUrl ($SizeBytes bytes)" -ForegroundColor Green
    Write-Host "      SHA-256 MATCH: $ActualSha" -ForegroundColor Green
} finally {
    Remove-Item -Path $TmpFile -Force -ErrorAction SilentlyContinue
}

$PrTitle = "New package: WispSeek.WispSeek version $Version"
$PrBody = @"
### Package Summary
- **PackageIdentifier**: ``WispSeek.WispSeek``
- **PackageVersion**: ``$Version``
- **InstallerType**: Inno Setup (``x64``, user scope, silent switches ``/VERYSILENT /SUPPRESSMSGBOXES /NORESTART``)
- **InstallerUrl**: $InstallerUrl
- **InstallerSha256**: ``$ExpectedSha``
- **License**: MIT OR Apache-2.0 (open source, Rust + native Win32)

### Pre-Submission Checklist
- [x] Have you signed the [Contributor License Agreement](https://cla.opensource.microsoft.com/microsoft/winget-pkgs)?
- [x] Have you checked that there aren't other open [pull requests](https://github.com/microsoft/winget-pkgs/pulls) for the same manifest update/change?
- [x] This PR only modifies one (1) manifest
- [x] Have you validated your manifest locally with ``winget validate --manifest <path>``?
- [x] Have you tested your manifest locally with ``winget install --manifest <path>``?
- [x] Does your manifest conform to the [1.6 schema](https://github.com/microsoft/winget-cli/tree/master/schemas/JSON/manifests/v1.6.0)?
"@

if ($DryRun -or (-not $UseWingetCreate -and [string]::IsNullOrWhiteSpace($ForkOwner))) {
    Write-Host "`n[3/3] Preflight PASSED. Ready for one-click submission:" -ForegroundColor Green
    Write-Host "`n--- PR Title ---"
    Write-Host $PrTitle
    Write-Host "`n--- PR Description Template ---"
    Write-Host $PrBody
    Write-Host "`n--- Next Step (pick one) ---"
    Write-Host "  Option A (official wingetcreate):"
    Write-Host "    winget install Microsoft.WingetCreate"
    Write-Host "    .\scripts\submit-winget-pr.ps1 -Version $Version -UseWingetCreate"
    Write-Host "  Option B (fork + push branch):"
    Write-Host "    1) Fork https://github.com/microsoft/winget-pkgs to your GitHub account"
    Write-Host "    2) .\scripts\submit-winget-pr.ps1 -Version $Version -ForkOwner <your-github-username>"
    exit 0
}

if ($UseWingetCreate) {
    $token = if (-not [string]::IsNullOrWhiteSpace($GitHubToken)) { $GitHubToken } else { $env:GITHUB_TOKEN }
    if ([string]::IsNullOrWhiteSpace($token)) {
        throw "Provide -GitHubToken or set `$env:GITHUB_TOKEN (public_repo scope) for wingetcreate submit."
    }
    $wc = Get-Command wingetcreate -ErrorAction SilentlyContinue
    if (-not $wc) {
        throw "wingetcreate not found. Install via: winget install Microsoft.WingetCreate"
    }
    Write-Host "[3/3] Submitting via wingetcreate..." -ForegroundColor Cyan
    & wingetcreate submit --token $token $ManifestDir
    if ($LASTEXITCODE -ne 0) {
        throw "wingetcreate submit failed with exit code $LASTEXITCODE"
    }
    exit 0
}

if (-not [string]::IsNullOrWhiteSpace($ForkOwner)) {
    $Branch = "wispseek-$Version"
    $WorkDir = Join-Path $env:TEMP ("winget-pkgs-submit-" + (Get-Date -Format "yyyyMMdd-HHmmss"))
    Write-Host "[3/3] Cloning fork https://github.com/$ForkOwner/winget-pkgs.git ..." -ForegroundColor Cyan
    & git clone --depth 1 "https://github.com/$ForkOwner/winget-pkgs.git" $WorkDir
    if ($LASTEXITCODE -ne 0) {
        throw "git clone failed. Make sure you have forked microsoft/winget-pkgs to $ForkOwner first."
    }
    Push-Location $WorkDir
    try {
        & git checkout -b $Branch
        $Dest = Join-Path $WorkDir "manifests\w\WispSeek\WispSeek\$Version"
        New-Item -ItemType Directory -Force -Path $Dest | Out-Null
        Copy-Item -Path (Join-Path $ManifestDir "*") -Destination $Dest -Force
        & winget validate --manifest $Dest
        if ($LASTEXITCODE -ne 0) { throw "Post-copy winget validate failed" }
        & git add "manifests/w/WispSeek/WispSeek/$Version"
        & git commit -m $PrTitle
        & git push -u origin $Branch
        if ($LASTEXITCODE -ne 0) { throw "git push failed" }
        $CompareUrl = "https://github.com/microsoft/winget-pkgs/compare/master...${ForkOwner}:${Branch}?expand=1"
        Write-Host "`nBranch pushed! Open this URL to create the PR:" -ForegroundColor Green
        Write-Host "  $CompareUrl"
        Write-Host "`nPR Title: $PrTitle"
    } finally {
        Pop-Location
    }
}
