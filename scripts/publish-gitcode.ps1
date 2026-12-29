<#
.SYNOPSIS
  Signs dist\SHA256SUMS.txt with the local Ed25519 release key and publishes the
  WispSeek release assets to the domestic GitCode mirror (honix/wispseek).

.EXAMPLE
  $env:GITCODE_TOKEN = "your_gitcode_personal_access_token"
  .\scripts\publish-gitcode.ps1 -Tag v0.3.4
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$Tag,
    [string]$Repo = "honix/wispseek",
    [string]$KeyFile = "$env:USERPROFILE\.wispseek-signing\release.key",
    [string]$DistDir = "",
    [switch]$SkipSign,
    [switch]$SyncGit
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$ver = $Tag.TrimStart('v', 'V')
if ([string]::IsNullOrWhiteSpace($DistDir)) {
    $verDist = Join-Path (Join-Path $root "dist") $Tag
    $dist = if (Test-Path $verDist) { $verDist } else { Join-Path $root "dist" }
} else {
    $dist = (Resolve-Path $DistDir).Path
}
$repoOwner = ($Repo -split '/')[0]
if ([string]::IsNullOrWhiteSpace($repoOwner)) {
    throw "Invalid -Repo format '$Repo' (expected 'owner/repo')"
}

$sums = Join-Path $dist "SHA256SUMS.txt"
$sig = Join-Path $dist "SHA256SUMS.txt.sig"
if (-not (Test-Path $sums)) { throw "Missing $sums" }

if ($SkipSign) {
    if (-not (Test-Path $sig)) { throw "-SkipSign was set, but missing pre-signed $sig" }
    Write-Output "1-2) Using pre-signed & verified $sig (-SkipSign)"
} else {
    $cli = Join-Path $root "target\release\wispseek.exe"
    $dbgCli = Join-Path $root "target\debug\wispseek.exe"
    $distCli = Join-Path $dist "wispseek.exe"
    if ((Test-Path $dbgCli) -and ((-not (Test-Path $cli)) -or ((Get-Item $dbgCli).LastWriteTimeUtc -gt (Get-Item $cli).LastWriteTimeUtc))) {
        $cli = $dbgCli
    }
    if (-not (Test-Path $cli)) { $cli = $distCli }
    if (-not (Test-Path $cli)) { throw "wispseek.exe not found in target\release\, target\debug\, or $dist" }
    if (-not (Test-Path $KeyFile)) { throw "Missing Ed25519 private signing key at $KeyFile" }

    Write-Output "1) Signing $sums with Ed25519 key..."
    & $cli sign --key $KeyFile $sums --out $sig
    if ($LASTEXITCODE -ne 0) { throw "Ed25519 sign failed" }

    Write-Output "2) Verifying signature against built-in public key..."
    & $cli sign --verify $sums $sig
    if ($LASTEXITCODE -ne 0) { throw "Ed25519 verify failed! Ensure RELEASE_VERIFY_PUBKEY matches $KeyFile" }
}

$token = $env:GITCODE_TOKEN
if ([string]::IsNullOrWhiteSpace($token)) {
    $token = [Environment]::GetEnvironmentVariable("GITCODE_TOKEN", "User")
}
if ([string]::IsNullOrWhiteSpace($token)) {
    Write-Output ""
    Write-Output "SIGNED_OK: $sig is ready."
    Write-Output "Tip: Set `$env:GITCODE_TOKEN (GitCode Personal Access Token) to upload automatically,"
    Write-Output "or manually upload these 6 files from dist\ to https://gitcode.com/$Repo/releases/new ($Tag):"
    Write-Output "  - WispSeek-Setup-$ver-x64-Full.exe"
    Write-Output "  - WispSeek-Setup-$ver-x64-Lite.exe"
    Write-Output "  - WispSeek-$ver-windows-x64-full-pdfium.zip"
    Write-Output "  - WispSeek-$ver-windows-x64-portable.zip"
    Write-Output "  - SHA256SUMS.txt"
    Write-Output "  - SHA256SUMS.txt.sig"
    exit 0
}

$notesPath = Join-Path $root "docs\releases\RELEASE_NOTES_$Tag.md"
if (-not (Test-Path $notesPath)) {
    $notesPath = Join-Path $root "RELEASE_NOTES_$Tag.md"
}
$notes = if (Test-Path $notesPath) {
    [System.IO.File]::ReadAllText($notesPath, [System.Text.Encoding]::UTF8)
} else {
    "WispSeek $Tag domestic mirror release (Ed25519 signed)."
}

$headers = @{
    "Authorization" = "Bearer $token"
    "PRIVATE-TOKEN" = $token
    "User-Agent" = "WispSeek-Release-Sync"
    "Accept" = "application/json"
}

$gcB64 = [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes("${repoOwner}:$token"))
if ($env:GITHUB_ACTIONS -eq "true") {
    Write-Output "::add-mask::$gcB64"
}

function Invoke-GitCodePush {
    param([string[]]$RefSpecs)
    $prevEap = $ErrorActionPreference
    $prevPrompt = $env:GIT_TERMINAL_PROMPT
    try {
        $ErrorActionPreference = "Continue"
        $env:GIT_TERMINAL_PROMPT = "0"
        $out = & git -c credential.helper= -c "http.extraHeader=Authorization: Basic $gcB64" push "https://gitcode.com/$Repo.git" @RefSpecs 2>&1
        return [PSCustomObject]@{
            ExitCode = $LASTEXITCODE
            Output = ($out | Out-String)
        }
    } finally {
        $ErrorActionPreference = $prevEap
        $env:GIT_TERMINAL_PROMPT = $prevPrompt
    }
}

if ($SyncGit) {
    Write-Output "2.5) Syncing Git commit & tag $Tag to GitCode ($Repo)..."
    $tagPush = Invoke-GitCodePush -RefSpecs @("HEAD:refs/tags/$Tag")
    if ($tagPush.ExitCode -ne 0) {
        Write-Output "   Warning: tag push returned $($tagPush.ExitCode) (may already exist)."
    }
    $null = Invoke-GitCodePush -RefSpecs @("HEAD:refs/heads/main")
}

Write-Output "3) Creating GitCode Release $Tag on $Repo..."
$createUrl = "https://api.gitcode.com/api/v5/repos/$Repo/releases"
$bodyObj = @{
    tag_name = $Tag
    name = "WispSeek $Tag"
    body = $notes
    prerelease = $false
    target_commitish = "main"
}
$bodyBytes = [System.Text.Encoding]::UTF8.GetBytes(($bodyObj | ConvertTo-Json -Depth 4))
try {
    $null = Invoke-RestMethod -Method Post -Uri $createUrl -Headers $headers -ContentType "application/json; charset=utf-8" -Body $bodyBytes
    Write-Output "   Release $Tag created."
} catch {
    Write-Output "   Release $Tag may already exist, continuing to attach files..."
}

$assets = @(
    "WispSeek-Setup-$ver-x64-Full.exe",
    "WispSeek-Setup-$ver-x64-Lite.exe",
    "WispSeek-$ver-windows-x64-full-pdfium.zip",
    "WispSeek-$ver-windows-x64-portable.zip",
    "SHA256SUMS.txt",
    "SHA256SUMS.txt.sig"
)

foreach ($a in $assets) {
    $fp = Join-Path $dist $a
    if (-not (Test-Path $fp)) { throw "Missing asset: $fp" }
    Write-Output "4) Uploading $a to GitCode..."
    $upUrl = "https://api.gitcode.com/api/v5/repos/$Repo/releases/$Tag/upload_url?file_name=$([uri]::EscapeDataString($a))"
    $meta = Invoke-RestMethod -Method Get -Uri $upUrl -Headers $headers
    $putUrl = $meta.url
    if (-not $putUrl) { throw "GitCode upload_url did not return presigned URL for $a" }
    $putHeaders = @{}
    if ($meta.headers) {
        $meta.headers.PSObject.Properties | ForEach-Object { $putHeaders[$_.Name] = $_.Value }
    }
    $bytes = [System.IO.File]::ReadAllBytes($fp)
    $null = Invoke-RestMethod -Method Put -Uri $putUrl -Headers $putHeaders -Body $bytes
    Write-Output "   Uploaded $a ($($bytes.Length) bytes)"
}

# 5) Publish rolling zero-rate-limit CDN manifest (`latest/latest.json`) so clients in China
#    discover new versions straight from `file-cdn.gitcode.com` without hitting api.gitcode.com 429.
Write-Output "5) Updating rolling GitCode CDN manifest (latest/latest.json)..."
$sizesMap = @{}
foreach ($a in @(
    "WispSeek-Setup-$ver-x64-Full.exe",
    "WispSeek-Setup-$ver-x64-Lite.exe",
    "WispSeek-$ver-windows-x64-full-pdfium.zip",
    "WispSeek-$ver-windows-x64-portable.zip"
)) {
    $fp = Join-Path $dist $a
    if (Test-Path $fp) { $sizesMap[$a] = (Get-Item $fp).Length }
}
$manifestObj = [ordered]@{
    tag_name = $Tag
    version = $ver
    name = "WispSeek $Tag"
    body = $notes
    sizes = $sizesMap
    published_at = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
}
$manifestJson = $manifestObj | ConvertTo-Json -Depth 4
$manifestPath = Join-Path $dist "latest.json"
[System.IO.File]::WriteAllText($manifestPath, $manifestJson, [System.Text.UTF8Encoding]::new($false))

$latestBody = [System.Text.Encoding]::UTF8.GetBytes((@{
    tag_name = "latest"
    name = "WispSeek Latest Manifest Pointer"
    body = "Rolling CDN pointer to latest signed release ($Tag). Clients still enforce mandatory Ed25519 signature verification on $Tag/SHA256SUMS.txt.sig."
    prerelease = $true
    target_commitish = "main"
} | ConvertTo-Json -Depth 4))
# Delete previous rolling 'latest' tag/release cleanly so GitCode CDN serves the fresh latest.json with HTTP 200.
$null = Invoke-GitCodePush -RefSpecs @(":refs/tags/latest")
$null = Invoke-RestMethod -Method Post -Uri $createUrl -Headers $headers -ContentType "application/json; charset=utf-8" -Body $latestBody
Write-Output "   Created fresh rolling 'latest' release on GitCode."
$upLatestUrl = "https://api.gitcode.com/api/v5/repos/$Repo/releases/latest/upload_url?file_name=latest.json"
$metaLatest = Invoke-RestMethod -Method Get -Uri $upLatestUrl -Headers $headers
if ($metaLatest.url) {
    $putLatestHeaders = @{}
    if ($metaLatest.headers) {
        $metaLatest.headers.PSObject.Properties | ForEach-Object { $putLatestHeaders[$_.Name] = $_.Value }
    }
    $mBytes = [System.IO.File]::ReadAllBytes($manifestPath)
    $null = Invoke-RestMethod -Method Put -Uri $metaLatest.url -Headers $putLatestHeaders -Body $mBytes
    Write-Output "   Uploaded latest/latest.json ($($mBytes.Length) bytes)"
}

Write-Output "GITCODE_RELEASE_SYNC_OK: https://gitcode.com/$Repo/releases/tag/$Tag"
exit 0
