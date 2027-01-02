<#
.SYNOPSIS
    Reproducible head-to-head benchmark: WispSeek vs Kensaku on an identical
    deterministic ZH/EN mixed corpus and query suite.
.DESCRIPTION
    Generates a fixed 225-file synthetic corpus (20 ground-truth docs across
    ZH-exact, EN-exact/code, ZH-semantic, EN-semantic + 200 distractors +
    5 format probes), indexes it cleanly in isolated directories for both
    WispSeek and Kensaku (never touching user AppData/index.db), and measures:
      1. Indexing time & index disk footprint
      2. Recall@5 & Top-1 accuracy across all 4 suites (20 queries)
      3. Format support probe (DOCX, EML, EPUB, OFD, nested ZIP)
      4. Warm HTTP API search latency (P50 / P95) via `serve`
      5. Idle tray/background Private Working Set RAM (MB)
.EXAMPLE
    .\benchmarks\compare_kensaku.ps1 -WispSeekExe D:\DevCache\cargo-target\release\wispseek.exe -KensakuPortableDir C:\path\to\kensaku-portable -KensakuCliExe C:\path\to\kensaku-cli.exe
#>
[CmdletBinding()]
param(
    [string]$WispSeekExe = "D:\DevCache\cargo-target\release\wispseek.exe",
    [string]$WispSeekGuiExe = "D:\DevCache\cargo-target\release\wispseek-gui.exe",
    [string]$WispSeekBgeModel = "C:\work\docsift\dist\bge-small-zh-v1.5-int8.wsem",
    [string]$KensakuPortableDir = "",
    [string]$KensakuCliExe = "",
    [string]$KensakuModelsDir = "",
    [string]$WorkDir = "",
    [string]$OutputJson = ""
)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

if ([string]::IsNullOrWhiteSpace($WorkDir)) {
    $WorkDir = Join-Path ([System.IO.Path]::GetTempPath()) ("wispseek-vs-kensaku-" + [DateTime]::UtcNow.ToString("yyyyMMdd-HHmmss"))
}
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null
$CorpusDir = Join-Path $WorkDir "corpus"
New-Item -ItemType Directory -Force -Path $CorpusDir | Out-Null

function Write-Utf8NoBom([string]$Path, [string]$Text) {
    $dir = Split-Path -Parent $Path
    if (-not (Test-Path $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    $enc = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($Path, $Text, $enc)
}

function Write-ZipEntries([string]$ZipPath, [hashtable]$Entries) {
    $dir = Split-Path -Parent $ZipPath
    if (-not (Test-Path $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    if (Test-Path $ZipPath) { Remove-Item $ZipPath -Force }
    $fs = [System.IO.File]::Open($ZipPath, [System.IO.FileMode]::Create)
    $zip = New-Object System.IO.Compression.ZipArchive($fs, [System.IO.Compression.ZipArchiveMode]::Create)
    $enc = New-Object System.Text.UTF8Encoding($false)
    try {
        foreach ($k in $Entries.Keys) {
            $e = $zip.CreateEntry($k)
            $sw = New-Object System.IO.StreamWriter($e.Open(), $enc)
            $sw.Write($Entries[$k])
            $sw.Dispose()
        }
    } finally {
        $zip.Dispose()
        $fs.Dispose()
    }
}

function Write-MinimalDocx([string]$Path, [string]$Paragraph) {
    $esc = [System.Security.SecurityElement]::Escape($Paragraph)
    $docXml = @"
<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>$esc</w:t></w:r></w:p>
  </w:body>
</w:document>
"@
    $ctXml = @"
<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>
"@
    $relsXml = @"
<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>
"@
    Write-ZipEntries $Path @{
        "[Content_Types].xml" = $ctXml
        "_rels/.rels" = $relsXml
        "word/document.xml" = $docXml
    }
}

function Write-MinimalXlsx([string]$Path, [string[]]$Cells) {
    $siItems = ($Cells | ForEach-Object { "<si><t>" + [System.Security.SecurityElement]::Escape($_) + "</t></si>" }) -join ""
    $rowCells = for ($i = 0; $i -lt $Cells.Length; $i++) { "<c r=`"A$($i+1)`" t=`"s`"><v>$i</v></c>" }
    $sheetRows = ($rowCells | ForEach-Object { "<row>$_</row>" }) -join ""
    Write-ZipEntries $Path @{
        "[Content_Types].xml" = '<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/></Types>'
        "_rels/.rels" = '<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>'
        "xl/workbook.xml" = '<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>'
        "xl/_rels/workbook.xml.rels" = '<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>'
        "xl/sharedStrings.xml" = "<?xml version=`"1.0`" encoding=`"UTF-8`"?><sst xmlns=`"http://schemas.openxmlformats.org/spreadsheetml/2006/main`" count=`"$($Cells.Length)`" uniqueCount=`"$($Cells.Length)`">$siItems</sst>"
        "xl/worksheets/sheet1.xml" = "<?xml version=`"1.0`" encoding=`"UTF-8`"?><worksheet xmlns=`"http://schemas.openxmlformats.org/spreadsheetml/2006/main`"><sheetData>$sheetRows</sheetData></worksheet>"
    }
}

function Write-MinimalAsciiPdf([string]$Path, [string]$Text) {
    $safe = $Text.Replace('\', '\\').Replace('(', '\(').Replace(')', '\)')
    $stream = "BT /F1 12 Tf 72 720 Td ($safe) Tj ET`n"
    $objs = @(
        "1 0 obj`n<< /Type /Catalog /Pages 2 0 R >>`nendobj`n",
        "2 0 obj`n<< /Type /Pages /Kids [3 0 R] /Count 1 >>`nendobj`n",
        "3 0 obj`n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>`nendobj`n",
        "4 0 obj`n<< /Length $($stream.Length) >>`nstream`n${stream}endstream`nendobj`n",
        "5 0 obj`n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>`nendobj`n"
    )
    $sb = New-Object System.Text.StringBuilder
    [void]$sb.Append("%PDF-1.4`n")
    $offsets = @()
    foreach ($o in $objs) {
        $offsets += $sb.Length
        [void]$sb.Append($o)
    }
    $xrefPos = $sb.Length
    [void]$sb.Append("xref`n0 $($objs.Count + 1)`n0000000000 65535 f `n")
    foreach ($off in $offsets) {
        [void]$sb.Append(("{0:D10} 00000 n `n" -f $off))
    }
    [void]$sb.Append("trailer`n<< /Size $($objs.Count + 1) /Root 1 0 R >>`nstartxref`n$xrefPos`n%%EOF`n")
    [System.IO.File]::WriteAllBytes($Path, [System.Text.Encoding]::ASCII.GetBytes($sb.ToString()))
}

Write-Host ">>> Generating deterministic 225-file corpus in $CorpusDir ..."

# --- Suite A: ZH Exact & Office Compound (5 docs) ---
Write-MinimalDocx (Join-Path $CorpusDir "targets\zh_exact_01.docx") "关于开展2026年度廉洁从业专项监督检查的通知。各直属单位党委须重点排查关键岗位风险，落实廉洁从业各项规定。"
Write-Utf8NoBom (Join-Path $CorpusDir "targets\zh_exact_02.md") "# 港口工程招标采购全流程合规审查指引`n`n本文档规范公开招标采购、竞争性谈判及评标专家抽取的监督留痕要求。"
Write-Utf8NoBom (Join-Path $CorpusDir "targets\zh_exact_03.txt") "码头危化品堆场安全生产应急演练方案：每季度开展一次消防与泄漏联防实战演练，确保应急响应时间控制在五分钟内。"
Write-Utf8NoBom (Join-Path $CorpusDir "targets\zh_exact_04.md") "# 供应商框架协议条款`n`n第八条 合同违约责任：任何一方无故逾期交付超过十五日的，应按合同总额每日千分之三支付违约金。"
Write-MinimalXlsx (Join-Path $CorpusDir "targets\zh_exact_05.xlsx") @("财务制度表", "差旅费报销标准", "省内住宿上限450元/天", "市内交通包干80元/天")

# --- Suite B: EN Exact / Code / Technical (5 docs) ---
Write-MinimalAsciiPdf (Join-Path $CorpusDir "targets\en_exact_01.pdf") "Architecture notes on database indexing with SQLite FTS5 and inverted B-Tree segment merging."
Write-Utf8NoBom (Join-Path $CorpusDir "targets\en_exact_02.rs") "pub fn parseUserToken(header: &str) -> Option<String> { header.strip_prefix(`"Bearer `").map(str::to_string) }`n"
Write-Utf8NoBom (Join-Path $CorpusDir "targets\en_exact_03.md") "# Postmortem 2026-09`n`nRoot cause: upstream gateway emitted connection reset timeout errors under burst load.`n"
Write-Utf8NoBom (Join-Path $CorpusDir "targets\en_exact_04.txt") "Q4 vendor invoice ledger summary: cloud compute billing reconciled against purchase orders."
Write-Utf8NoBom (Join-Path $CorpusDir "targets\en_exact_05.py") "def verify_session(req):`n    # authentication middleware validates bearer token and loopback origin`n    return req.headers.get('Authorization') is not None`n"

# --- Suite C: ZH Semantic / Synonym (ZERO exact query word in filename or body!) ---
Write-Utf8NoBom (Join-Path $CorpusDir "targets\zh_sem_01.md") "# 人力资源管理规定`n`n关于依法解除劳动合同、单方终止聘用关系以及经济补偿金核算的标准化操作流程。"
Write-Utf8NoBom (Join-Path $CorpusDir "targets\zh_sem_02.txt") "2026年度员工薪酬调整与绩效晋级方案：根据年度考评等级核定岗位工资上调幅度与职级津贴。"
Write-Utf8NoBom (Join-Path $CorpusDir "targets\zh_sem_03.md") "# 港区动力保障预案`n`n变电所突发电力供应中断及双回路失电后的应急处置与柴油发电机切换步骤。"
Write-Utf8NoBom (Join-Path $CorpusDir "targets\zh_sem_04.txt") "行政综合通知：公司总部办公场所迁址至新综合大楼，请各部门本周五前完成档案装箱与工位交接。"
Write-MinimalDocx (Join-Path $CorpusDir "targets\zh_sem_05.docx") "财务审批指引：公务接待及差旅费用核销须附电子发票、审批单与行程单，经财务部复核入账。"

# --- Suite D: EN Semantic / Conceptual (ZERO exact query word in filename or body!) ---
Write-Utf8NoBom (Join-Path $CorpusDir "targets\en_sem_01.md") "# HR Separation Policy`n`nGuidelines for involuntary employment termination, notice period, and severance package disbursement."
Write-Utf8NoBom (Join-Path $CorpusDir "targets\en_sem_02.txt") "Annual base compensation merit adjustment committee review and market equity band calibration."
Write-Utf8NoBom (Join-Path $CorpusDir "targets\en_sem_03.md") "# SRE Continuity Guide`n`nProduction datacenter failover runbook for restoring database replicas after an unexpected node outage."
Write-Utf8NoBom (Join-Path $CorpusDir "targets\en_sem_04.txt") "Engineering QA handbook: critical software defect triage priority matrix and customer escalation path."
Write-Utf8NoBom (Join-Path $CorpusDir "targets\en_sem_05.md") "# Facilities Plan`n`nCorporate headquarters relocation timeline, furniture logistics, and commercial lease handover milestones."

# --- 200 Realistic Distractors (100 ZH + 100 EN) ---
$zhTopics = @("月度例会纪要", "港口吞吐量统计", "年度培训计划", "信息系统巡检日志", "档案室借阅登记", "工会活动通知", "党风建设学习心得", "设备点检台账", "港区绿化维护报告", "值班排班表")
for ($i = 1; $i -le 100; $i++) {
    $t = $zhTopics[$i % $zhTopics.Length]
    $ext = if ($i % 2 -eq 0) { "md" } else { "txt" }
    Write-Utf8NoBom (Join-Path $CorpusDir ("distractors\zh_memo_{0:D3}.$ext" -f $i)) "第 $i 号内部工作简报（$t）：本周各科室按既定计划推进常规业务运转，总体平稳有序，无异常情况需特别汇报。"
}
$enTopics = @("quarterly metrics", "sprint planning", "release checklist", "onboarding guide", "cache telemetry", "build pipeline", "inventory audit", "customer feedback", "design tokens", "test fixtures")
for ($i = 1; $i -le 100; $i++) {
    $t = $enTopics[$i % $enTopics.Length]
    $ext = if ($i % 3 -eq 0) { "rs" } elseif ($i % 2 -eq 0) { "md" } else { "txt" }
    Write-Utf8NoBom (Join-Path $CorpusDir ("distractors\en_note_{0:D3}.$ext" -f $i)) "// Doc #$i - $t`nRoutine operational summary covering scheduled maintenance windows, baseline health checks, and team capacity tracking.`n"
}

# --- 5 Format Support Probes ---
Write-MinimalDocx (Join-Path $CorpusDir "formats\probe_docx.docx") "DOCX format extraction probe PROBE_FMT_DOCX_9912"
Write-Utf8NoBom (Join-Path $CorpusDir "formats\probe_eml.eml") "From: sender@example.com`r`nTo: receiver@example.com`r`nSubject: Format Probe`r`nDate: Thu, 01 Jan 2026 09:00:00 +0800`r`n`r`nEmail body probe PROBE_FMT_EML_9912`r`n"
Write-ZipEntries (Join-Path $CorpusDir "formats\probe_epub.epub") @{
    "mimetype" = "application/epub+zip"
    "META-INF/container.xml" = '<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>'
    "OEBPS/content.opf" = '<?xml version="1.0" encoding="utf-8"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><manifest><item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="ch1"/></spine></package>'
    "OEBPS/ch1.xhtml" = '<html xmlns="http://www.w3.org/1999/xhtml"><body><p>EPUB chapter probe PROBE_FMT_EPUB_9912</p></body></html>'
}
Write-ZipEntries (Join-Path $CorpusDir "formats\probe_ofd.ofd") @{
    "OFD.xml" = '<?xml version="1.0" encoding="UTF-8"?><ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" Version="1.1"><ofd:DocBody><ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot></ofd:DocBody></ofd:OFD>'
    "Doc_0/Pages/Page_0/Content.xml" = '<?xml version="1.0" encoding="UTF-8"?><ofd:Page xmlns:ofd="http://www.ofdspec.org/2016"><ofd:Content><ofd:Layer><ofd:TextObject><ofd:TextCode>公文版式探针 PROBE_FMT_OFD_9912</ofd:TextCode></ofd:TextObject></ofd:Layer></ofd:Content></ofd:Page>'
}
Write-ZipEntries (Join-Path $CorpusDir "formats\probe_zip.zip") @{
    "nested_doc.txt" = "Nested ZIP archive content probe PROBE_FMT_ZIP_9912"
}

$totalFiles = (Get-ChildItem $CorpusDir -Recurse -File).Count
Write-Host ">>> Corpus ready: $totalFiles files."

# --- Query Suite Definition (20 queries across 4 suites) ---
$Queries = @(
    @{ suite="zh_exact"; q="廉洁从业"; target="zh_exact_01.docx" },
    @{ suite="zh_exact"; q="招标采购"; target="zh_exact_02.md" },
    @{ suite="zh_exact"; q="安全生产应急演练"; target="zh_exact_03.txt" },
    @{ suite="zh_exact"; q="合同违约责任"; target="zh_exact_04.md" },
    @{ suite="zh_exact"; q="差旅费报销标准"; target="zh_exact_05.xlsx" },

    @{ suite="en_exact"; q="database indexing"; target="en_exact_01.pdf" },
    @{ suite="en_exact"; q="parseUserToken"; target="en_exact_02.rs" },
    @{ suite="en_exact"; q="connection reset timeout"; target="en_exact_03.md" },
    @{ suite="en_exact"; q="vendor invoice ledger"; target="en_exact_04.txt" },
    @{ suite="en_exact"; q="authentication middleware"; target="en_exact_05.py" },

    @{ suite="zh_semantic"; q="辞退"; target="zh_sem_01.md" },
    @{ suite="zh_semantic"; q="涨薪"; target="zh_sem_02.txt" },
    @{ suite="zh_semantic"; q="停电"; target="zh_sem_03.md" },
    @{ suite="zh_semantic"; q="搬家"; target="zh_sem_04.txt" },
    @{ suite="zh_semantic"; q="报销"; target="zh_sem_05.docx" },

    @{ suite="en_semantic"; q="firing staff"; target="en_sem_01.md" },
    @{ suite="en_semantic"; q="salary raise"; target="en_sem_02.txt" },
    @{ suite="en_semantic"; q="server crash recovery"; target="en_sem_03.md" },
    @{ suite="en_semantic"; q="bug report"; target="en_sem_04.txt" },
    @{ suite="en_semantic"; q="office move"; target="en_sem_05.md" }
)

$FormatProbes = @(
    @{ ext="docx"; q="PROBE_FMT_DOCX_9912"; target="probe_docx.docx" },
    @{ ext="eml";  q="PROBE_FMT_EML_9912";  target="probe_eml.eml" },
    @{ ext="epub"; q="PROBE_FMT_EPUB_9912"; target="probe_epub.epub" },
    @{ ext="ofd";  q="PROBE_FMT_OFD_9912";  target="probe_ofd.ofd" },
    @{ ext="zip";  q="PROBE_FMT_ZIP_9912";  target="probe_zip.zip" }
)

function Get-Percentile([double[]]$Values, [double]$Pct) {
    $sorted = $Values | Sort-Object
    if ($sorted.Count -eq 0) { return 0.0 }
    $idx = [Math]::Ceiling(($Pct / 100.0) * $sorted.Count) - 1
    $idx = [Math]::Max(0, [Math]::Min($sorted.Count - 1, $idx))
    return [Math]::Round($sorted[$idx], 2)
}

function Get-PrivateWorkingSetMB([int]$ProcessId) {
    try {
        $p = Get-CimInstance Win32_PerfFormattedData_PerfProc_Process -Filter "IDProcess = $ProcessId" -ErrorAction Stop
        if ($p -and $p.WorkingSetPrivate) {
            return [Math]::Round([double]$p.WorkingSetPrivate / 1MB, 2)
        }
    } catch {}
    $proc = Get-Process -Id $ProcessId -ErrorAction SilentlyContinue
    if ($proc) { return [Math]::Round([double]$proc.PrivateMemorySize64 / 1MB, 2) }
    return -1.0
}

function Summarize-SuiteResults($Rows) {
    $bySuite = @{}
    foreach ($s in @("zh_exact","en_exact","zh_semantic","en_semantic")) {
        $sub = @($Rows | Where-Object { $_.suite -eq $s })
        $r5 = @($sub | Where-Object { $_.rank -gt 0 -and $_.rank -le 5 }).Count
        $r1 = @($sub | Where-Object { $_.rank -eq 1 }).Count
        $bySuite[$s] = @{ total = $sub.Count; recall_at_5 = $r5; top1 = $r1 }
    }
    $allR5 = @($Rows | Where-Object { $_.rank -gt 0 -and $_.rank -le 5 }).Count
    $allR1 = @($Rows | Where-Object { $_.rank -eq 1 }).Count
    return @{
        total_queries = @($Rows).Count
        recall_at_5 = $allR5
        top1 = $allR1
        by_suite = $bySuite
        details = $Rows
    }
}

$Report = [ordered]@{
    generated_utc = [DateTime]::UtcNow.ToString("o")
    corpus_files = $totalFiles
    host = @{
        os = [System.Environment]::OSVersion.VersionString
        cpu = (Get-CimInstance Win32_Processor | Select-Object -First 1).Name.Trim()
        ram_gb = [Math]::Round(((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1GB), 1)
    }
    engines = [ordered]@{}
}

# ============================================================================
# 1. WispSeek Benchmark (Keyword + Lite zh-office-v1 + Full bge-small-zh-v1.5)
# ============================================================================
Write-Host ">>> Benchmarking WispSeek ($WispSeekExe) ..."
$wsDir = Join-Path $WorkDir "wispseek"
New-Item -ItemType Directory -Force -Path $wsDir | Out-Null
$wsDb = Join-Path $wsDir "index.db"

$sw = [System.Diagnostics.Stopwatch]::StartNew()
& $WispSeekExe index --db $wsDb --roots $CorpusDir --json | Out-Null
$sw.Stop()
$wsIndexMs = [Math]::Round($sw.Elapsed.TotalMilliseconds, 1)
$wsDbBytes = (Get-ChildItem $wsDir -File | Measure-Object -Property Length -Sum).Sum

function Run-WispSeekHttpBench([string]$DbPath, [int]$Port, [string]$Label, [bool]$Semantic = $false) {
    $outLog = Join-Path $wsDir "serve_${Label}_out.log"
    $errLog = Join-Path $wsDir "serve_${Label}_err.log"
    $semSuffix = if ($Semantic) { "&semantic=1" } else { "" }
    $proc = Start-Process -FilePath $WispSeekExe -ArgumentList @("serve","--db",$DbPath,"--port","$Port") -NoNewWindow -PassThru -RedirectStandardOutput $outLog -RedirectStandardError $errLog
    try {
        $token = ""
        for ($w = 0; $w -lt 50; $w++) {
            Start-Sleep -Milliseconds 100
            if (Test-Path $outLog) {
                $line = Get-Content $outLog -Raw -ErrorAction SilentlyContinue
                if ($line -match 'token_file=([^\r\n]+)') {
                    $tf = $Matches[1].Trim()
                    if (Test-Path $tf) {
                        $token = (Get-Content $tf -Raw).Trim()
                        break
                    }
                }
            }
        }
        $headers = @{ "Authorization" = "Bearer $token" }
        # Warmup
        $null = Invoke-RestMethod -Uri ("http://127.0.0.1:$Port/api/search?q=database&limit=10$semSuffix") -Headers $headers -TimeoutSec 15

        $rows = @()
        $latencies = @()
        foreach ($item in $Queries) {
            $encQ = [System.Uri]::EscapeDataString($item.q)
            $t = [System.Diagnostics.Stopwatch]::StartNew()
            $res = Invoke-RestMethod -Uri ("http://127.0.0.1:$Port/api/search?q=$encQ&limit=10$semSuffix") -Headers $headers -TimeoutSec 20
            $t.Stop()
            $ms = [Math]::Round($t.Elapsed.TotalMilliseconds, 2)
            $latencies += $ms
            $rank = 0
            $idx = 0
            foreach ($hit in $res.hits) {
                $idx++
                if ($hit.path -like ("*" + $item.target + "*")) { $rank = $idx; break }
            }
            $rows += [ordered]@{ suite=$item.suite; query=$item.q; target=$item.target; rank=$rank; ms=$ms; hit_count=$res.hits.Count }
        }
        # Additional 2x pass for stable P50/P95
        for ($pass = 1; $pass -le 2; $pass++) {
            foreach ($item in $Queries) {
                $encQ = [System.Uri]::EscapeDataString($item.q)
                $t = [System.Diagnostics.Stopwatch]::StartNew()
                $null = Invoke-RestMethod -Uri ("http://127.0.0.1:$Port/api/search?q=$encQ&limit=10$semSuffix") -Headers $headers -TimeoutSec 20
                $t.Stop()
                $latencies += [Math]::Round($t.Elapsed.TotalMilliseconds, 2)
            }
        }
        $fmtResults = [ordered]@{}
        foreach ($fp in $FormatProbes) {
            $encQ = [System.Uri]::EscapeDataString($fp.q)
            $res = Invoke-RestMethod -Uri ("http://127.0.0.1:$Port/api/search?q=$encQ&limit=5") -Headers $headers -TimeoutSec 10
            $found = $false
            foreach ($hit in $res.hits) {
                if ($hit.path -like ("*" + $fp.target + "*")) { $found = $true; break }
            }
            $fmtResults[$fp.ext] = $found
        }
        return [ordered]@{
            p50_ms = Get-Percentile $latencies 50
            p95_ms = Get-Percentile $latencies 95
            summary = Summarize-SuiteResults $rows
            formats = $fmtResults
        }
    } finally {
        if ($proc -and -not $proc.HasExited) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
    }
}

$wsKeyword = Run-WispSeekHttpBench $wsDb 18766 "kw" $false

# WispSeek + Lite builtin:zh-office-v1
$swEmbLite = [System.Diagnostics.Stopwatch]::StartNew()
& $WispSeekExe embed --db $wsDb --builtin --model "builtin:zh-office-v1" --limit 500 --json | Out-Null
$swEmbLite.Stop()
$wsLiteDbBytes = (Get-ChildItem $wsDir -File -Filter "index.db*" | Measure-Object -Property Length -Sum).Sum
$wsLite = Run-WispSeekHttpBench $wsDb 18767 "lite" $true

# WispSeek + Full builtin:bge-small-zh-v1.5-int8 (if bundled model exists)
$wsBge = $null
$wsBgeEmbedMs = $null
$wsBgeDbBytes = $null
if (-not [string]::IsNullOrWhiteSpace($WispSeekBgeModel) -and (Test-Path $WispSeekBgeModel)) {
    $bgeDb = Join-Path $wsDir "index_bge.db"
    Copy-Item $wsDb $bgeDb -Force
    $oldBgeEnv = $env:WISPSEEK_BGE_MODEL
    $env:WISPSEEK_BGE_MODEL = $WispSeekBgeModel
    try {
        $swBge = [System.Diagnostics.Stopwatch]::StartNew()
        $null = & $WispSeekExe embed --db $bgeDb --builtin --model "builtin:bge-small-zh-v1.5-int8" --limit 500 --json 2>&1
        $swBge.Stop()
        if ($LASTEXITCODE -eq 0) {
            $wsBgeEmbedMs = [Math]::Round($swBge.Elapsed.TotalMilliseconds, 1)
            $wsBgeDbBytes = (Get-ChildItem $wsDir -File -Filter "index_bge.db*" | Measure-Object -Property Length -Sum).Sum
            $wsBge = Run-WispSeekHttpBench $bgeDb 18768 "bge" $true
        }
    } finally {
        $env:WISPSEEK_BGE_MODEL = $oldBgeEnv
    }
}

# Measure WispSeek GUI idle Private Working Set in isolated LOCALAPPDATA
$wsIdleRamMb = $null
if (Test-Path $WispSeekGuiExe) {
    $wsGuiLocal = Join-Path $wsDir "gui_localappdata"
    New-Item -ItemType Directory -Force -Path (Join-Path $wsGuiLocal "WispSeek") | Out-Null
    Copy-Item $wsDb (Join-Path $wsGuiLocal "WispSeek\index.db") -Force
    $oldLocal = $env:LOCALAPPDATA
    $env:LOCALAPPDATA = $wsGuiLocal
    $guiProc = Start-Process -FilePath $WispSeekGuiExe -ArgumentList @("--minimized") -PassThru
    $env:LOCALAPPDATA = $oldLocal
    try {
        Start-Sleep -Seconds 6
        if (-not $guiProc.HasExited) {
            $wsIdleRamMb = Get-PrivateWorkingSetMB $guiProc.Id
        }
    } finally {
        if ($guiProc -and -not $guiProc.HasExited) { Stop-Process -Id $guiProc.Id -Force -ErrorAction SilentlyContinue }
    }
}

$Report.engines["wispseek"] = [ordered]@{
    version = (& $WispSeekExe --version 2>&1 | Out-String).Trim()
    index_ms = $wsIndexMs
    index_bytes = $wsDbBytes
    lite_embed_ms = [Math]::Round($swEmbLite.Elapsed.TotalMilliseconds, 1)
    lite_index_bytes = $wsLiteDbBytes
    bge_embed_ms = $wsBgeEmbedMs
    bge_index_bytes = $wsBgeDbBytes
    idle_tray_private_ram_mb = $wsIdleRamMb
    keyword_only = $wsKeyword
    semantic_zh_office_v1 = $wsLite
    semantic_bge_int8 = $wsBge
}

# ============================================================================
# 2. Kensaku Live Benchmark (isolated KENSAKU_DATA_DIR)
# ============================================================================
if (-not [string]::IsNullOrWhiteSpace($KensakuPortableDir) -and (Test-Path (Join-Path $KensakuPortableDir "kensaku.exe")) -and (Test-Path $KensakuCliExe)) {
    Write-Host ">>> Benchmarking Kensaku ($KensakuPortableDir) ..."
    $ksData = Join-Path $WorkDir "kensaku_data"
    New-Item -ItemType Directory -Force -Path $ksData | Out-Null
    if (-not [string]::IsNullOrWhiteSpace($KensakuModelsDir) -and (Test-Path $KensakuModelsDir)) {
        $dstModels = Join-Path $ksData "models"
        New-Item -ItemType Directory -Force -Path $dstModels | Out-Null
        Copy-Item (Join-Path $KensakuModelsDir "*") $dstModels -Recurse -Force
    }

    $ksConfig = @{
        watched_dirs = @($CorpusDir)
        excluded_dirs = @(".git", "node_modules", "target")
        excluded_extensions = @("exe", "dll", "db", "sqlite")
        shortcut = "Ctrl+Alt+Shift+F12"
        max_results = 50
        is_setup_complete = $true
        first_scan_done = $false
        skip_hidden = $true
        semantic_enabled = $true
        semantic_model = "static"
        crawl_mode = "full"
        ocr_enabled = $false
        close_to_background = $true
        auto_update = $false
    } | ConvertTo-Json -Depth 5
    Write-Utf8NoBom (Join-Path $ksData "config.json") $ksConfig

    $oldKsDir = $env:KENSAKU_DATA_DIR
    $env:KENSAKU_DATA_DIR = $ksData
    $ksGui = Start-Process -FilePath (Join-Path $KensakuPortableDir "kensaku.exe") -WorkingDirectory $KensakuPortableDir -PassThru
    $swKs = [System.Diagnostics.Stopwatch]::StartNew()
    $ksReady = $false
    $ksStateObj = $null
    try {
        for ($w = 0; $w -lt 120; $w++) {
            Start-Sleep -Milliseconds 500
            $stRaw = & $KensakuCliExe state --json 2>$null
            if ($LASTEXITCODE -eq 0 -and $stRaw) {
                try {
                    $ksStateObj = $stRaw | ConvertFrom-Json
                    $indexed = 0
                    if ($ksStateObj.files) { $indexed = [int]$ksStateObj.files }
                    elseif ($ksStateObj.indexed_files) { $indexed = [int]$ksStateObj.indexed_files }
                    $contentDocs = 0
                    if ($ksStateObj.content_docs) { $contentDocs = [int]$ksStateObj.content_docs }
                    $reconciled = 0
                    if ($ksStateObj.last_reconcile) { $reconciled = [long]$ksStateObj.last_reconcile }
                    if ($indexed -ge 225 -and $contentDocs -ge 200 -and $reconciled -gt 0) {
                        $ksReady = $true
                        break
                    }
                } catch {}
            }
        }
        $swKs.Stop()
        Start-Sleep -Seconds 3
        $ksIdleRamMb = $null
        if (-not $ksGui.HasExited) {
            # Sum main process + any WebView2 child processes spawned by Kensaku
            $ksMainRam = Get-PrivateWorkingSetMB $ksGui.Id
            $ksChildren = Get-CimInstance Win32_Process -Filter "ParentProcessId = $($ksGui.Id)" -ErrorAction SilentlyContinue
            $ksChildRam = 0.0
            foreach ($c in $ksChildren) {
                $r = Get-PrivateWorkingSetMB $c.ProcessId
                if ($r -gt 0) { $ksChildRam += $r }
            }
            $ksIdleRamMb = @{
                main_exe_mb = $ksMainRam
                child_webview_mb = [Math]::Round($ksChildRam, 2)
                total_tree_mb = [Math]::Round($ksMainRam + $ksChildRam, 2)
            }
        }
    } finally {
        if ($ksGui -and -not $ksGui.HasExited) {
            $ksChildren = Get-CimInstance Win32_Process -Filter "ParentProcessId = $($ksGui.Id)" -ErrorAction SilentlyContinue
            Stop-Process -Id $ksGui.Id -Force -ErrorAction SilentlyContinue
            foreach ($c in $ksChildren) { Stop-Process -Id $c.ProcessId -Force -ErrorAction SilentlyContinue }
        }
    }

    Start-Sleep -Milliseconds 500
    $ksDataBytes = (Get-ChildItem $ksData -Recurse -File | Measure-Object -Property Length -Sum).Sum
    $ksIndexBytesOnly = (Get-ChildItem $ksData -Recurse -File | Where-Object { $_.FullName -notlike "*models*" -and $_.Name -notlike "*.onnx" } | Measure-Object -Property Length -Sum).Sum

    # Start kensaku-cli serve for apples-to-apples warm HTTP search latency + recall
    $ksServeOut = Join-Path $WorkDir "ks_serve_out.log"
    $ksServeErr = Join-Path $WorkDir "ks_serve_err.log"
    $ksServe = Start-Process -FilePath $KensakuCliExe -ArgumentList @("serve","--port","18765") -NoNewWindow -PassThru -RedirectStandardOutput $ksServeOut -RedirectStandardError $ksServeErr
    $ksBench = $null
    try {
        $ksToken = ""
        $tf = Join-Path $ksData "http.token"
        for ($w = 0; $w -lt 50; $w++) {
            Start-Sleep -Milliseconds 100
            if (Test-Path $tf) {
                $ksToken = (Get-Content $tf -Raw).Trim()
                if ($ksToken.Length -gt 0) { break }
            }
        }
        $ksHeaders = @{ "Authorization" = "Bearer $ksToken" }
        # Wait until /health responds
        for ($w = 0; $w -lt 40; $w++) {
            try {
                $null = Invoke-RestMethod -Uri "http://127.0.0.1:18765/health" -Headers $ksHeaders -TimeoutSec 3
                break
            } catch { Start-Sleep -Milliseconds 150 }
        }
        # Warmup
        $null = Invoke-RestMethod -Uri "http://127.0.0.1:18765/search?q=database" -Headers $ksHeaders -TimeoutSec 10

        $rows = @()
        $latencies = @()
        foreach ($item in $Queries) {
            $encQ = [System.Uri]::EscapeDataString($item.q)
            $t = [System.Diagnostics.Stopwatch]::StartNew()
            $res = Invoke-RestMethod -Uri ("http://127.0.0.1:18765/search?q=$encQ") -Headers $ksHeaders -TimeoutSec 15
            $t.Stop()
            $ms = [Math]::Round($t.Elapsed.TotalMilliseconds, 2)
            $latencies += $ms
            $hits = @()
            if ($res.results) { $hits = $res.results }
            elseif ($res.hits) { $hits = $res.hits }
            elseif ($res.files) { $hits = $res.files }
            elseif ($res -is [array]) { $hits = $res }
            $rank = 0
            $idx = 0
            foreach ($hit in $hits) {
                $idx++
                $p = if ($hit.path) { $hit.path } elseif ($hit.file_path) { $hit.file_path } else { "$hit" }
                if ($p -like ("*" + $item.target + "*")) { $rank = $idx; break }
            }
            $rows += [ordered]@{ suite=$item.suite; query=$item.q; target=$item.target; rank=$rank; ms=$ms; hit_count=$hits.Count }
        }
        for ($pass = 1; $pass -le 2; $pass++) {
            foreach ($item in $Queries) {
                $encQ = [System.Uri]::EscapeDataString($item.q)
                $t = [System.Diagnostics.Stopwatch]::StartNew()
                $null = Invoke-RestMethod -Uri ("http://127.0.0.1:18765/search?q=$encQ") -Headers $ksHeaders -TimeoutSec 15
                $t.Stop()
                $latencies += [Math]::Round($t.Elapsed.TotalMilliseconds, 2)
            }
        }
        $fmtResults = [ordered]@{}
        foreach ($fp in $FormatProbes) {
            $encQ = [System.Uri]::EscapeDataString($fp.q)
            $res = Invoke-RestMethod -Uri ("http://127.0.0.1:18765/search?q=$encQ") -Headers $ksHeaders -TimeoutSec 10
            $hits = if ($res.results) { $res.results } elseif ($res.hits) { $res.hits } else { @() }
            $found = $false
            foreach ($hit in $hits) {
                $p = if ($hit.path) { $hit.path } elseif ($hit.file_path) { $hit.file_path } else { "$hit" }
                if ($p -like ("*" + $fp.target + "*")) { $found = $true; break }
            }
            $fmtResults[$fp.ext] = $found
        }
        $ksBench = [ordered]@{
            p50_ms = Get-Percentile $latencies 50
            p95_ms = Get-Percentile $latencies 95
            summary = Summarize-SuiteResults $rows
            formats = $fmtResults
        }
    } finally {
        if ($ksServe -and -not $ksServe.HasExited) { Stop-Process -Id $ksServe.Id -Force -ErrorAction SilentlyContinue }
        $env:KENSAKU_DATA_DIR = $oldKsDir
    }

    $Report.engines["kensaku"] = [ordered]@{
        version = "v1.0.20"
        ready = $ksReady
        state = $ksStateObj
        index_ms = [Math]::Round($swKs.Elapsed.TotalMilliseconds, 1)
        data_total_bytes = $ksDataBytes
        index_bytes_excl_models = $ksIndexBytesOnly
        idle_ram_mb = $ksIdleRamMb
        hybrid_default = $ksBench
    }
}

$jsonOut = $Report | ConvertTo-Json -Depth 8
if (-not [string]::IsNullOrWhiteSpace($OutputJson)) {
    Write-Utf8NoBom $OutputJson $jsonOut
}
Write-Output $jsonOut
