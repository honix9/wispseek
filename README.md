<p align="center">
  <img src="assets/wispseek-logo-256.png" width="96" alt="WispSeek Logo" />
</p>

<h1 align="center">WispSeek</h1>

<p align="center">
  <strong>Lightweight, local-only full-text document search for Windows (~3.5 MB tray / ~9 MB active private RAM, native Rust + Win32)</strong><br/>
  SQLite FTS5 · Office / WPS / OFD / PDF / OCR · Offline INT8 Chinese Vectors · Cross-Format Diff · Duplicate Recycle Manager · Built-in Secret Firewall &amp; Offline MCP · MIT OR Apache-2.0
</p>

<p align="center">
  <a href="README_ZH.md">中文文档 (README_ZH.md)</a> ·
  <a href="CHANGELOG.md">Changelog</a> ·
  <a href="FAQ.md">FAQ</a> ·
  <a href="CONTRIBUTING.md">Contributing</a> ·
  <a href="SECURITY.md">Security</a> ·
  <a href="CODE_SIGNING.md">Code Signing &amp; Verification</a> ·
  <a href="THIRD_PARTY.md">Third-Party Licenses</a>
</p>

> **Current Release (`v0.4.1`)**: Pure-local Windows desktop document search workbench + AI-Agent-ready read-only CLI/MCP. Built on true contentless FTS5 (`content='', contentless_delete=1`) with native multi-term `NEAR` proximity, version-maturity & filename-boost ranking, **12× faster 800k-row query latency (P95 137 ms)**, **bundled pure-Rust INT8 `bge-small-zh-v1.5` offline Chinese semantic model (Full edition)**, **offline image & scanned-PDF OCR toggle**, **full-spelling & initials Pinyin search**, **native `.ofd`/`.wps`/`.eml`/`.msg`/`.epub` extraction**, **SHA-256 Duplicate Files Manager GUI (Recycle Bin only)**, **PDFium multi-page high-DPI visual rendering with highlight boxes**, **end-to-end cloud-only placeholder protection**, **Per-Monitor DPI V2**, and zero-rate-limit Ed25519-verified domestic CDN updates.

---

## Screenshots

| Light Mode | Dark Mode |
|---|---|
| ![WispSeek Light Mode](assets/screenshot-light.png) | ![WispSeek Dark Mode](assets/screenshot-dark.png) |

---

## What WispSeek Does

- **Small footprint (~3.5 MB tray / ~9 MB active private RAM measured on Windows 11 x64, 0% idle CPU)**: Pure Rust core (`rusqlite` bundled SQLite FTS5) + native Win32 UI with **Per-Monitor DPI V2** (crisp at 100% / 150% / 200% scaling) and full keyboard navigation (`Tab`/`Shift+Tab`, `↑`/`↓`, `PageUp`/`PageDown`, `Enter`, `F3`, visible focus rings). No Electron or WebView2. Installers weigh **5.5 MB (Lite)** or **8.2 MB (Full PDFium; ~27.6 MB when bundled with INT8 `bge-small-zh-v1.5`)**.
- **Disk-friendly 4-lane indexing & non-blocking search**:
  - Whitelist root folders (plus optional one-click drive selection) and per-directory `.wispseekignore` rules;
  - Contentless FTS5 design — does not duplicate raw document bodies in a separate table; snippets hydrate lazily for visible rows;
  - 4-lane priority scheduling (filename-only fallback → pure text/code → Office/WPS/OFD/PDF via persistent isolated worker pool → heavy `>= 4 MiB` & OCR), periodic non-blocking WAL checkpoints, battery-aware deferral, sleep/wake watcher recovery, and `wispseek optimize`.
- **Cross-Format Multi-Version Document Diff & Duplicate File Governance**:
  - Compare any two local documents across formats (`.docx` vs `.pdf`, `.wps` vs `.docx`, `.ofd` vs `.pdf`, `.md` vs `.txt`, etc.) completely offline with inline character & complete-number highlights, sibling version auto-suggestion, and one-click Markdown report copy.
  - Built-in **Duplicate Files Manager GUI** (`...` → *Duplicate Files Manager*): verifies byte-identical groups via streaming SHA-256, recommends retention (*Keep Newest* or *Keep Shortest Clean Path*), and moves redundant copies strictly to the **Windows Recycle Bin** (never permanent deletion) after secondary confirmation.
- **Practical Chinese & Office format coverage** (binary parsers run inside isolated `--extract-worker-batch` subprocesses with 30s per-file timeout and 1 GB Windows Job Object memory cap):
  - Office & WPS/OFD: `.docx` (body + headers/footers/footnotes/endnotes/comments/SmartArt), `.xlsx` (sheets + cell comments), `.pptx` (slides + speaker notes/comments/SmartArt), `.doc`, `.xls`, `.xlsb`, `.ppt`, `.wps`, `.et`, `.dps`, `.odt`, `.ods`, `.odp`, `.rtf`, `.ofd`, `.xmind`
  - PDF & OCR: Dynamic Apache-2.0 `pdfium.dll` (Full edition) or pure-Rust `lopdf` (Lite) + Windows built-in WinRT OCR for scanned PDFs and images (`.png`, `.jpg`, `.bmp`, `.tif`, `.gif`, `.webp` with EXIF)
  - Ebooks, Email & Dev Data: `.epub` (with DRM detection), `.mobi`, `.azw3`, `.prc`, `.chm`, `.eml` (full MIME multipart, RFC 2047 Chinese headers, Base64/Quoted-Printable, GB18030), `.msg` (Outlook OLE2 Unicode/ANSI + HTML body), `.ipynb`, `.sqlite`/`.sqlite3` (with self-index guard), plus source code/Markdown/CSV/JSON/logs (UTF-8/UTF-16/GB18030 detection)
  - Archives: `.zip` (including nested documents), `.7z`, `.tar`, `.tar.gz`, plus optional external `7z.exe`/`unrar.exe` lookup for `.rar`
  - Chinese & natural-language search helpers: Pinyin full-spelling & initials filename recall (`gongwen`/`gw` → `公文写作`, `cwbb` → `财务报表.xlsx`, plus high-frequency office polyphones), Traditional↔Simplified normalization, ZH/EN natural-language date filters (`上周的会议纪要`, `最近7天`, `近三个月`, `invoice from last week`), zero-hit Damerau-Levenshtein-1 `did_you_mean` spelling recovery, CJK clause-break barrier, and whole-phrase multi-color highlights
- **Spotlight Quick Launcher (`Alt+Q`) & Secret Firewall**:
  - Frameless floating bar with Enter-to-search async query, Enter-to-open, and overwrite-safe Windows Open/Save file dialog path fill.
  - Automatically skips credential files (`.env`, `*.pem`, `*.key`, `id_rsa`, `credentials.json`, etc.) and redacts inline secrets before indexing, snippet display, or MCP responses.
- **Offline MCP Server (`wispseek mcp`) & Loopback API**:
  - Stdio JSON-RPC 2.0 server exposing 7 read-only tools (`wispseek_search`, `wispseek_search_batch`, `wispseek_read_excerpt`, `wispseek_recent_files`, `wispseek_index_status`, `wispseek_issue_files`, and resumable `wispseek_watch_changes`) for local AI tools. Ready-to-paste configs & prompt recipes: [docs/MCP_EXAMPLES.md](docs/MCP_EXAMPLES.md).

---

## Lite vs Full Edition (Windows, `v0.4.0+`)

| Edition | Installer | Portable Zip | PDF Engine, Visual Preview & Offline Semantics |
|---|---:|---:|---|
| **Full (PDFium + INT8 BGE)** | 8.2 MB (~27.6 MB with INT8 BGE) | 11.7 MB | Bundles dynamic `pdfium.dll` (Apache-2.0) for CJK/CID PDF extraction + multi-page native visual preview with in-page highlight boxes, plus pure-Rust INT8 `bge-small-zh-v1.5` (`22.93 MiB`, MIT, lazy-loaded & auto-unloaded on tray hide) |
| **Lite** | 5.5 MB | 7.9 MB | Zero external DLLs; uses pure-Rust `lopdf` + WinRT OCR for scanned PDFs and 64-cluster lightweight concept semantics (`builtin:zh-office-v1`; drop `pdfium.dll` or `bge-small-zh-v1.5-int8.wsem` anytime to upgrade) |

---

## Format Support Matrix & Known Limits

All binary parsers run inside isolated worker subprocesses (30s timeout + 1 GB Windows Job Object memory cap) so a malformed file never crashes the GUI or corrupts the index.

| Category | Formats | Support Depth | Known Limits |
|---|---|---|---|
| **Plain Text & Code** | `.txt`, `.md`, `.rs`, `.py`, `.js`, `.ts`, `.go`, `.java`, `.c`/`.h`, `.json`, `.yaml`, `.toml`, `.csv`, `.log`, `.html`, `.xml`, `.tex`, etc. | **Native** (UTF-8 / UTF-16 / GB18030 detection) | Binary files with NUL bytes skipped; credential files (`.env`, `*.pem`, `*.key`, etc.) blocked by Secret Firewall |
| **Modern Office, WPS & OFD** | `.docx`, `.xlsx`, `.pptx`, `.odt`, `.ods`, `.odp`, `.rtf`, `.ofd`, `.xmind`, `.wps`/`.et`/`.dps` (XML/ZIP) | **Native structured XML** | Password-encrypted documents are recorded as `encrypted` (cannot extract without key) |
| **Legacy OLE2 Office / WPS** | `.doc`, `.xls`, `.xlsb`, `.ppt`, legacy binary `.wps`/`.et`/`.dps` | **`.xls`/`.xlsb` native (`calamine`); `.doc`/`.ppt`/legacy `.wps` best-effort OLE2/CFB text recovery** | Complex legacy `.doc`/`.ppt` layouts or unusual encodings may have incomplete text compared to modern OOXML |
| **PDF** | `.pdf` | **Full**: dynamic Apache-2.0 `pdfium.dll` (CJK/CID + native page preview)<br>**Lite**: pure-Rust `lopdf`<br>**Scanned PDFs**: Windows WinRT OCR fallback | Scanned PDF OCR is capped at 30 pages/file by default; Lite `lopdf` has weaker CJK CID font coverage than Full PDFium |
| **Images (OCR & EXIF)** | `.png`, `.jpg`/`.jpeg`, `.bmp`, `.tif`/`.tiff`, `.gif`, `.webp` | **Windows WinRT offline OCR** + pure-Rust dimension/EXIF header parser (Linux/macOS falls back to `tesseract` if installed) | Skips tiny images `< 8 KB` by default; OCR accuracy depends on installed Windows OCR language packs |
| **Ebooks, Email & Dev Data** | `.epub`, `.mobi`, `.azw3`, `.prc`, `.chm`, `.eml`, `.msg`, `.ipynb`, `.sqlite`/`.sqlite3` | **Native pure-Rust** (`.chm` optionally uses `7z.exe` if present; `.sqlite` skips self-index DBs) | DRM-encrypted ebooks and S/MIME-encrypted emails are not decrypted |
| **Archives** | `.zip` (including nested Office/text docs), `.7z`, `.tar`, `.tar.gz`/`.tgz`, `.rar` | **`.zip`/`.7z`/`.tar.gz` native**; **`.rar` via optional external `7z.exe`/`unrar.exe`** in `plugins/` or `PATH` | Zip-bomb decompression size cap enforced; `.rar` requires user-supplied `7z.exe` or `unrar.exe` |

---

## Windows SmartScreen & Integrity Verification

WispSeek release binaries are **currently unsigned** (Authenticode certificate application planned; see [CODE_SIGNING.md](CODE_SIGNING.md)). Windows Defender SmartScreen may display *"Windows protected your PC"* on first run.

1. **Verify integrity before running** against `SHA256SUMS.txt` and `SHA256SUMS.txt.sig` from the release:
   ```powershell
   Get-FileHash .\WispSeek-Setup-0.4.1-x64-Full.exe -Algorithm SHA256
   ```
2. **Proceed in SmartScreen**: click **More info** → **Run anyway**.
3. **Prefer building yourself?** Compile directly from source: `cargo build --release`.

---

## Reproducible Local Benchmarks

WispSeek ships a built-in benchmark subcommand so you can measure throughput and query latency directly on your own hardware:

```powershell
# Generates a synthetic corpus, indexes it, rescans with 0 changes, and runs 1,000 queries
wispseek bench --files 50000
wispseek bench --files 100000
```

Reference run on Windows 11 x64 (i5-1135G7, NVMe SSD, Release build; full honest tables including slow tails in [`docs/BENCHMARK.md`](docs/BENCHMARK.md)):
- **800,000-row realistic corpus** (160k full-text + 640k filename-only, 12 query categories × 3 rounds): **P50 `76.11 ms` / P95 `137.24 ms` / Max `162.43 ms`** (down from `520.17 / 1,636.71 / 1,658.78 ms` before optimization), cold read-only open **`1.68 ms`**, `optimize` **`6.24 s`**.
- **Synthetic 50,000-file write/rescan** (`wispseek bench --files 50000`): cold index **`8.41 s`** (`5,943 files/s`), 0-change rescan **`0.43 s`**, 1,000 queries **P50 `7.14 ms` / P95 `45.94 ms`**.
- **Real 2.69 GB production DB slimming (`wispseek optimize`)**: **`2.69 GB → 0.70 GB` (`-73.99%`)** in `46.39 s` with 100% Top-5 search parity.
- **3-round crash & power-loss recovery** (`tests/v225_crash_recovery.rs`): mid-index hard kill (`3.48 ms` recover), WAL-deleted sudden power-loss (`2.70 ms` recover), and torn-WAL tail (`1.87 ms` recover) — 0% committed data loss, 0 full rebuilds, `PRAGMA integrity_check = ok`.
- **Adversarial ranking red-team suite** ([`tests/v150_ranking_redteam.rs`](tests/v150_ranking_redteam.rs)): **55/55 PASS** (19 core + 21 Chinese office scenarios + 5 Pinyin/false-recall audits + 10 deep edge-case & version-family regressions).
- **800k-row Compact `Q8` AVX2 vector scale** (`tests/v230_semantic_scale_800k.rs`): 160,000 × 512-dim vectors in **`199.6 MiB`** DB (`-72.8%` vs `734.5 MiB` f32), cold BQ cache build **`138.71 ms`**, warm semantic P50 **`5.52 ms`** / P95 **`6.67 ms`**, BGE embed throughput **`91.41 docs/s`** (`~29.2 min` resumable for 160k full-text docs).
- **Parser fuzz & 8-reader WAL concurrency hardening** (`tests/v285_parser_fuzz_hardening.rs`, `tests/v290_concurrent_wal_soak.rs`): 200+ corrupt/zip-bomb/deep-XML/OLE2 payloads with 0 panics/hangs; 8 concurrent readers + HTTP API during live writes/vectors/`optimize` with 0 `SQLITE_BUSY` errors.
- **CI golden regression suite** ([`tests/golden_baseline.rs`](tests/golden_baseline.rs)): **7/7 PASS**.
- **Open-source multi-format CLI golden benchmark** ([`benchmarks/run_benchmark.ps1`](benchmarks/run_benchmark.ps1), **12/12 fixed golden queries**): `Scale=100` (608 DOCX/WPS/XLSX/OFD/MD/Code files): cold index **`0.22 s`** (`2,775 files/s`), 0-change rescan **`0.04 s`**, DB **`0.43 MB`**, **12/12 PASS**.

*Note: Real-world mixed corpora containing heavy PDFs and OCR images will index slower than plain text; 4-lane scheduling ensures filenames and standard documents become searchable before slow OCR/large files finish.*

---

## Quick Start

```powershell
# Index specific folders (whitelist mode)
wispseek index --db "%LOCALAPPDATA%\WispSeek\index.db" --roots "D:\Documents" "D:\Projects"

# Search with boolean operators or inline filters
wispseek search --db "%LOCALAPPDATA%\WispSeek\index.db" "ext:pdf,docx contract & 2026"

# Cross-format document diff
wispseek diff "D:\draft_v1.docx" "D:\final_v2.pdf" --markdown

# Zero-write direct search (no index DB created)
wispseek direct "HT-\d{4}" --roots "D:\Temp" --regex

# Self-diagnostics (SQLite quick_check, PDFium/OCR availability, missing roots)
wispseek doctor --db "%LOCALAPPDATA%\WispSeek\index.db"

# Compact FTS5 index & reclaim space
wispseek optimize --db "%LOCALAPPDATA%\WispSeek\index.db"

# Start offline MCP server over stdio
wispseek mcp --db "%LOCALAPPDATA%\WispSeek\index.db"
```

### Build from Source

```powershell
cargo build --release
# Windows builds target/release/wispseek.exe and target/release/wispseek-gui.exe
# Linux/macOS builds target/release/wispseek (CLI, HTTP API, MCP server)
```

---

## Experimental Features & Known Limitations

- **Offline Semantic Search (`builtin:bge-small-zh-v1.5-int8` in Full vs. `builtin:zh-office-v1` in Lite)**:
  - **Full Edition (out-of-the-box neural vectors)**: Bundles a pure-Rust INT8-quantized `BAAI/bge-small-zh-v1.5` (`WSEM` v2, **22.93 MiB** on disk, ~19.3 MiB LZMA-compressed, MIT license, zero external DLLs). Single toggle in Settings; lazy-loaded on first semantic query (~13 ms cold load, ~59 ms median query latency) and automatically unloaded when minimized to tray so idle tray RAM stays `< 10 MB`. Empirical zero-overlap test: **19/20 Top-1, 20/20 Top-3** across office & open-domain Chinese synonym queries (`10/10` Top-1 on open-domain queries).
  - **Lite Edition (lightweight concept clusters)**: Uses **`builtin:zh-office-v1`** (**64 curated Chinese office concept clusters**, zero extra model bytes) by default — zero-overlap queries inside those 64 clusters rank `#1`, while out-of-cluster open-domain synonyms are not recalled. Lite users can optionally place `bge-small-zh-v1.5-int8.wsem` into `%LOCALAPPDATA%\WispSeek\models\` (verified via `wispseek embed --verify-model <path> --sha256 <hash>`).
  - **Custom Local Loopback Embeddings**: Both editions also support strictly loopback `Ollama` / `llama.cpp` (`127.0.0.1` / `localhost` / `::1`, e.g. `bge-m3`). Disabled by default.
- **Experimental — NTFS USN Volume Probe**: In elevated Windows sessions, WispSeek checks the NTFS USN Journal cursor to skip completely unmodified volumes; full USN record-level delta sync is not yet implemented, and non-admin sessions use standard parallel incremental scanning.
- **Cross-Platform GUI**: The native desktop GUI (`wispseek-gui`) currently targets Windows (Win32). Linux and macOS are supported via CLI, HTTP API (`wispseek serve`), and MCP (`wispseek mcp`).

---

## License

Dual-licensed under either of:

- **Apache License, Version 2.0** ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- **MIT License** ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option. All statically linked Rust crates are strictly permissive (MIT / Apache-2.0 / BSD / CC0 / Public Domain) with zero GPL/LGPL dependencies. See [THIRD_PARTY.md](THIRD_PARTY.md).
