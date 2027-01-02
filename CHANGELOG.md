# Changelog

All notable changes to **WispSeek** are documented in this file.
Format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and Semantic Versioning.

---

## [Unreleased]

### Added
- **AVX2 4-Token INT8 GEMM (`12.57×` Faster BGE), Shared Snippet Worker LRU, HTTP `TCP_NODELAY`, & AVX2 `Q8` Vector Engine (`src/bge_int8.rs`, `src/subproc.rs`, `src/api.rs`, `src/rerank.rs`, `src/index/{mod,vectors}.rs`)**:
  - Upgraded the INT8 BGE encoder with a bit-exact **4-token × 2-row AVX2 INT8×INT8→INT32 GEMM** microkernel (4× lower weight bandwidth), `[7/6]` Padé rational `fast_tanh` GELU, 4-core token-parallel single-query forward, final-layer CLS-only token pruning, and a 64-entry query vector LRU cache (auto-cleared on hide-to-tray).
  - Replaced per-query snippet subprocess spawning with a process-shared lazy `PersistentWorker` + 128-entry `(path, size, mtime_ms)` LRU cache (`run_cached_snippet_extract`, shut down unconditionally in `trim_idle_memory()` / `Store::shrink_memory()`), and enabled `TCP_NODELAY` + single-frame HTTP response writes in `src/api.rs`.
  - Added backward-compatible **`Q8` compact INT8 vector persistence** (`6 + dim` bytes vs `dim * 4`, zero schema change), 16-wide **AVX2 `Q8` dot product**, and bit-exact 64-dim/iter **AVX2 `_mm256_cmpgt_epi8` + `_mm256_movemask_epi8` BQ packing**:
    - `bge-small-zh-v1.5-int8` throughput jumped `7.27` → **`91.41 docs/s` (`12.57×`)** (`98.8 docs/s` on 225 mixed docs; 800k DB / 160k full-text projection `6.11 h` → **`29.2 min`**).
    - 225-doc warm HTTP search latency dropped to **P50 `2.42 ms` / P95 `4.31 ms`** (keyword, `11.6×` faster P95), **P50 `2.65 ms` / P95 `4.80 ms`** (Lite semantic, `17.5×` faster P95), and **P50 `5.10 ms` / P95 `15.06 ms`** (Full BGE int8, `21.7×` faster P50 / `13.1×` faster P95 — faster than Kensaku v1.0.20's `15.57 / 25.31 ms`).
    - 800k-row (160k × 512-dim) `Q8` DB shrank from `734.5 MiB` (f32) → **`199.6 MiB` (`-72.8%`)** with cold BQ cache build dropping from `1,406.5 ms` → **`138.71 ms` (`10.1×`)** and warm P50 **`5.52 ms`** / P95 **`6.67 ms`**; tray idle RAM held at **`2.75 MB`** (`0%` CPU).
- **True Incremental NTFS USN Journal Delta Reader (`src/usn.rs`, `src/index/mod.rs`)**:
  - Upgraded background reconciles on elevated Windows sessions from all-or-nothing quiet skips to real **`FSCTL_READ_USN_JOURNAL`** delta reads (`USN_RECORD_V2` strict bounds-checked parser + `OpenFileById` / `GetFinalPathNameByHandleW` parent-cached path resolution) so bounded volume mutations sync in milliseconds without walking unchanged trees; non-admin users, journal wrap-arounds, and directory renames fall back cleanly to standard incremental walking.
- **Deep Office Hidden-Section Extraction (`src/subproc.rs`, `tests/v280_office_parser_deep.rs`)**:
  - Extended OOXML extractors to index `.docx`/`.docm` comments, endnotes, footnotes, headers/footers, and SmartArt diagrams (`word/diagrams/data*.xml`) plus `<w:br/>`/`<w:tab/>`, `.pptx`/`.pptm` speaker notes (`notesSlides`), comments, and SmartArt, and `.xlsx`/`.xlsm` cell comments (`xl/comments*.xml`) appended cleanly after worksheet cells.
- **GUI Zero-Hit `did_you_mean` Recovery, Natural-Date Telemetry & Async Readonly Vectors (`src/bin/wispseek-gui/main.rs`)**:
  - Wired background-thread zero-hit spelling recovery into the empty state (clickable with `IDC_HAND` or `Tab`-accepted to immediately re-search), surfaced `· 已按时间筛选 / · Date filter` badge on natural-language dates, switched async GUI vector recall to `Store::open_readonly`, and wired `shutdown_shared_snippet_worker()` into `trim_idle_memory()`.
- **Adversarial Parser Fuzz, 8-Reader Concurrent WAL Soak & Full CLI/MCP Surface Hardening (`tests/v285_parser_fuzz_hardening.rs`, `tests/v290_concurrent_wal_soak.rs`, `tests/v295_cli_mcp_full_surface.rs`, `src/subproc.rs`, `src/cli.rs`)**:
  - Added 200+ corrupt/truncated/zip-bomb/deep-XML/OLE2/RTF/EML fuzz payloads (fixing whitespace/trailing-space Zip Slip edge case in `sanitize_archive_entry_path`), an 8-reader + HTTP API concurrent WAL soak test during live mutations/`build_vectors`/`optimize` (0 `SQLITE_BUSY`), and a full 13-subcommand CLI + live stdio MCP JSON-RPC contract suite (plus `--root` alias parity across `scan`/`index`/`direct`).
- **Modularization & Win32 GDI RAII Expansion (`src/index/{vectors,maintenance,search_regex}.rs`, `src/bin/wispseek-gui/{format_helpers,gdi_raii,gfx,diff_ui,launcher}.rs`)**:
  - Extracted `vectors.rs`, `maintenance.rs`, and `search_regex.rs` from `src/index/mod.rs`, extracted `format_helpers.rs` (with unit tests) from `wispseek-gui/main.rs`, and migrated `gfx.rs`, `diff_ui.rs`, and `launcher.rs` transient GDI brush/pen lifecycles to RAII guards.
- **ZH/EN Natural-Language Date Filters & Zero-Hit Damerau-Levenshtein-1 Typo Suggestions (`src/query.rs`, `src/index/typo.rs`, `src/mcp.rs`, `src/api.rs`, `tests/v270_natural_dates_and_typo.rs`)**:
  - Added unambiguous natural-language date expressions (`上周的会议纪要`, `最近7天`, `上个月`, `invoice from last week`, `before:YYYY-MM-DD`) while keeping quoted literals (`"上周"`, `"last week"`) and standalone `今天` literal.
  - Added `< 5 ms` zero-hit edit-distance-1 spelling suggestions (`databse`→`database`, `invoce`→`invoice`, `gonwen`→`gongwen`, `丹东冈`→`丹东港`) surfaced via `did_you_mean` in MCP, CLI `--json`, and `/api/search` without altering strict FTS5 zero-hit semantics or ranking weights.
- **Zero-Reextract Move & Folder-Rename Tracking (`src/index/mod.rs`, `src/watcher.rs`, `tests/v275_zero_reextract_rename_move.rs`)**:
  - Reordered coalesced watcher batches (existing files & directory subtrees before vanished paths) and added `(size, mtime, inode, fast_hash)` relocation so moving files or renaming entire folders updates `files.path` in place with `indexed = 0, updated = 0, removed = 0` and 100% preserved `file_id`, `docs`, `media_meta`, and `doc_vectors`.
- **Chronological 1-Click Cross-Format "Compare with Previous Version" UX (`src/diff.rs`, `src/bin/wispseek-gui/main.rs`)**:
  - Added `resolve_chronological_diff_pair` resolving folded multi-version previous revisions from `prev_version_paths` + `raw_hits` and strictly ordering `(older -> left, newer -> right)` across context menu, preview header button, and `Ctrl+D`.
- **Monolith Slimming & Red-Team Expansion to `55/55` (`build.rs`, `data/cjk_lexicon.txt`, `src/cjk_seg.rs`, `src/index/{mod,types,typo}.rs`, `src/bin/wispseek-gui/gdi_raii.rs`, `tests/v150_ranking_redteam.rs`)**:
  - Extracted the 15,065-entry Chinese lexicon out of `src/cjk_seg.rs` (`15,521` → `326` lines, `-97.9%`) into `data/cjk_lexicon.txt` + compile-time sorted `build.rs` (zero runtime heap allocation).
  - Split `src/index.rs` into `src/index/{mod,types,typo}.rs`, added Win32 GDI RAII guards (`gdi_raii.rs`), fixed cross-platform backslash Secret Firewall handling in `src/events.rs`, and expanded the adversarial red-team suite from `45/45` to **`55/55 PASS`** with zero ranking weight changes.
- **SignPath OSS Code Signing Application Kit & Release Pipeline Hardening (`docs/SIGNPATH_APPLICATION.md`, `.github/workflows/release.yml`)**:
  - Prepared copy-paste SignPath Foundation application materials, owner-only setup steps, exact GitHub Secrets/Variables matrix (`SIGNPATH_API_TOKEN` + `SIGNPATH_ORGANIZATION_ID` / `SIGNPATH_PROJECT_SLUG` / `SIGNPATH_SIGNING_POLICY_SLUG`), and upgraded `release.yml` to unpack signed outputs and enforce `(Get-AuthenticodeSignature).Status -eq 'Valid'` prior to `SHA256SUMS.txt` + Ed25519 signing.
- **Search UX: Type Grouping, Persistent Folder Filter Bar & 800k P95 Verification (`src/bin/wispseek-gui/facets.rs`, `src/bin/wispseek-gui/main.rs`, `tests/v245_search_ux_filters.rs`)**:
  - Added lossless result grouping by file type (`Ctrl+G`, preserving intra-group relevance order with zero ranking weight change), persistent scope-bar Folder Filter dropdown (`Ctrl+Shift+D`, `全部目录 / All Folders`), keyboard shortcut `Ctrl+T` for time filter, and verified 800,000-row combined Type + Time + Folder filter latency at **P50 `103.10 ms` / P95 `137.24 ms`** (`< 200 ms`) with zero high-DPI overlap across 100%/150%/200% ZH/EN.
- **Resumable Full-Corpus Embedding, Live ETA & 800k Timing Projection (`src/index.rs`, `src/bin/wispseek-gui/main.rs`, `tests/v250_resumable_embedding_eta.rs`, `docs/BENCHMARK.md`)**:
  - Added per-16-doc resumable checkpointing (`max_docs == 0` unbounded batching) and live elapsed/throughput/ETA (`elapsed_secs`, `docs_per_sec`, `eta_secs`) surfaced in the GUI status bar while keeping concurrent keyword search unblocked. Empirically benchmarked Release throughput (`zh-office-v1`: `5,896.4 docs/s` → ~0.5 min for 160k full-text rows; `bge-small-zh-v1.5-int8`: `7.27 docs/s` → ~6.11 h resumable).
- **Multi-DB Profiles (Work / Personal / Custom) with Zero-Rebuild Switching (`src/profiles.rs`, `src/cli.rs`, `src/bin/wispseek-gui/main.rs`, `tests/v255_multi_db_profiles.rs`)**:
  - Added isolated profile databases (`default` → `index.db`, named profiles → `profiles/<name>/index.db`), transparent `--profile <name>` support across all CLI/MCP/serve subcommands plus `wispseek profile list|path`, and GUI `...` menu switching (`默认库` / `工作库` / `个人库`) with strict bidirectional data isolation and zero rebuild (`indexed = 0, updated = 0`).
- **Debounced Resumable Change Subscription API (`src/events.rs`, `src/index.rs`, `src/mcp.rs`, `src/api.rs`, `tests/v260_change_subscription_storm.rs`)**:
  - Added `ChangeEventLog` with mutation coalescing, disconnect/reconnect cursor resumption, and Secret Firewall filtering; exposed read-only MCP tool `wispseek_watch_changes` (7th MCP tool) and HTTP `GET /api/events?since_cursor=...`, verified under a 1,000-mutation storm with 0 drops and low CPU.
- **LAN Shared Index Security Design & Opt-In Read-Only Prototype (`docs/LAN_SHARED_INDEX.md`, `src/api.rs`, `tests/v265_lan_shared_readonly.rs`)**:
  - Documented the complete security/privacy/default-off design (explicitly noting plain-HTTP TLS requirement so GUI stays locked OFF behind reverse-proxy/WireGuard guidance) and implemented opt-in `ApiServer::start_lan_readonly` enforcing `>= 32`-char Bearer token, constant-time auth, strict read-only (`403`), mandatory `allowed_roots` ACL scoping, and Secret Firewall.
- **Scoop & Chocolatey Distribution Manifests (`packaging/scoop/wispseek.json`, `packaging/chocolatey/*`, `docs/PACKAGE_MANAGERS.md`)**:
  - Updated Scoop manifest to `v0.4.1` with live-verified URL/SHA-256 and created full Chocolatey `.nuspec` + install/uninstall/VERIFICATION scripts; documented live external gates (`ScoopInstaller/Extras` 75-star notability threshold & Chocolatey maintainer API key).
- **Official Bilingual GitHub Pages Landing Site (`docs/index.html`, `docs/.nojekyll`)**:
  - Deployed ZH/EN bilingual site at `https://honix9.github.io/wispseek/` with GitCode/GitHub download links, verified metrics, and honest competitor comparison table (verified live HTTP 200).
- **Reproducible WispSeek vs. Kensaku v1.0.20 Head-to-Head Benchmark (`benchmarks/compare_kensaku.ps1`, `docs/COMPARISON.md`)**:
  - Benchmarked WispSeek `v0.4.1` against Kensaku `v1.0.20` (with real `potion-base-8M` model) on the identical 225-file deterministic ZH/EN corpus & 20-query suite, honestly documenting both WispSeek's advantages (ZH semantic `5/5` vs `0/5`, `.ofd`/`.zip` format coverage `5/5` vs `3/5`, tray RAM `2.74 MB` vs `8.32 MB`, pure keyword P50 `2.50 ms`) and where WispSeek loses (neural BGE embedding speed `26.1 s` vs `0.62 s`, neural query latency P50 `110.5 ms` / P95 `196.6 ms` vs `14.8 ms` / `24.1 ms`, index size with BGE `1.44 MB` vs `0.69 MB`, macOS/Linux GUI, natural-language date queries).
- **800k-Row Semantic Scaling (`185×` Speedup) & Non-Blocking Embedding Progress (`src/index.rs`, `src/bin/wispseek-gui/main.rs`, `tests/v230_semantic_scale_800k.rs`, `docs/BENCHMARK.md`)**:
  - Replaced full-table SQLite vector scans on large corpora (`> 2,048` vectors) with a lazy-loaded, mean-centered **1-bit Binary Quantization (POPCNT Hamming) → Top-M Exact `f32` Rerank** engine keyed by O(1) `PRAGMA data_version` + `VECTOR_WRITE_GEN`, cutting 800,000-row (160,000 × 512-dim) vector search from **P50 `870.70 ms` / Max `1,030.13 ms`** down to **P50 `4.71 ms` / P95 `7.25 ms` / Max `7.46 ms`** (auto-unloaded on hide-to-tray via `clear_vector_cache()`).
  - Batched vector writes per transaction and wired live progress percentage (`done/total (%)`) to the GUI status bar while concurrent read-only keyword search stays completely unblocked.
- **One-Click Index Backup, Integrity-Verified Restore & Cross-PC Migration Wizard (`src/backup.rs`, `src/cli.rs`, `src/bin/wispseek-gui/main.rs`, `tests/v235_backup_restore_migrate.rs`)**:
  - Added WAL-consistent `VACUUM INTO` snapshot packaging (`wispseek backup` / GUI `...` → *Backup Index Archive*), SHA-256 + `PRAGMA integrity_check` verification, machine-local token isolation, and interactive cross-PC root prefix remapping (`wispseek restore --remap old=new` / GUI Migration Wizard) enabling immediate search on a new PC with zero FTS5 rebuild (`indexed = 0, updated = 0`).
- **One-Click Sanitized Diagnostic Bundle (`src/diag.rs`, `src/cli.rs`, `src/bin/wispseek-gui/main.rs`, `tests/v240_diagnostic_bundle.rs`)**:
  - Added `wispseek diag --db ... --out ... [--json]` and GUI `...` → *Export Sanitized Diagnostic Bundle* exporting `summary.json`, `issues_sanitized.json`, `config_sanitized.json`, `logs_tail.txt`, and `README_DIAGNOSTICS.txt` with verified zero leakage of usernames, hostnames, raw filenames, document contents, or credentials.
- **First-Run Onboarding & Uninstall Data Safety (`src/disks.rs`, `src/bin/wispseek-gui/main.rs`, `installer/wispseek.iss`, `installer/wispseek-full.iss`, `scripts/verify-install-uninstall.ps1`)**:
  - Resolved redirected Windows Shell Known Folders (`SHGetKnownFolderPath` for Desktop/Documents/Downloads moved to `D:\` or enterprise OneDrive), added live initial-scan empty-state messaging, enabled `DisableReadyPage=yes`, and switched uninstallers to preserve `%LOCALAPPDATA%\WispSeek` by default (interactive prompt or explicit `/PURGEDATA=1`).
- **Code Signing Reputation Matrix, Gated SignPath CI Hook, MCP Examples & Plugin Architecture Evaluation (`CODE_SIGNING.md`, `.github/workflows/release.yml`, `docs/MCP_EXAMPLES.md`, `docs/PLUGIN_DESIGN.md`)**:
  - Documented OV / EV / Azure Artifact Signing / SignPath OSS cost & post-2024 SmartScreen reputation comparison and wired an opt-in `signpath/github-action-submit-signing-request@v3` stage into `release.yml`.
  - Added 3 copy-paste, live-tested MCP client recipes (`Claude Desktop`, `Cursor/VS Code/Antigravity`, `Claude Code CLI`) in `docs/MCP_EXAMPLES.md` and the explicit No-Go / future subprocess contract evaluation in `docs/PLUGIN_DESIGN.md`.

---

## [0.4.1] - 2027-01-02

### Added
- **Bundled Pure-Rust INT8 Chinese Neural Semantic Model for Full Edition (`src/bge_int8.rs`, `scripts/convert_bge_wsem.py`, `installer/wispseek-full.iss`, `tests/v200_bge_int8_semantic.rs`)**:
  - Built a zero-external-DLL pure-Rust INT8 BERT/BGE encoder (`WSEM` v2) for `BAAI/bge-small-zh-v1.5` (`22.93 MiB` raw / `19.32 MiB` LZMA-compressed, MIT license, `< 60 MB` target). Full edition auto-activates `builtin:bge-small-zh-v1.5-int8` behind the single semantic toggle; Lite edition keeps `builtin:zh-office-v1` (64 concept clusters) with optional SHA-256-verified model drop-in (`%LOCALAPPDATA%\WispSeek\models\`).
  - Lazily loaded on demand (`13.15 ms` cold load, `59.14 ms` median / `98.38 ms` P95 query latency, `26.82 MiB` peak private RAM during inference) and automatically unloaded on hide-to-tray (`trim_idle_memory`) so tray idle RAM remains `< 10 MB`. Empirical zero-literal-overlap benchmark: **19/20 Top-1, 20/20 Top-3** (`5/5` on previous out-of-cluster queries, `10/10` Top-1 on brand-new open-domain Chinese synonym queries).
- **Duplicate Files Manager GUI with Safe Recycle Bin Cleanup (`src/dedup.rs`, `src/bin/wispseek-gui/dedup_ui.rs`, `src/bin/wispseek-gui/main.rs`, `tests/v220_dedup_recycle_bin.rs`)**:
  - Added native Win32 **Duplicate Files Manager** (`...` → *重复文件治理 / Duplicate Files Manager*) verifying byte-identical groups via size pre-bucketing + streaming SHA-256, live retention policy toggle (*Keep Newest* vs *Keep Shortest Clean Path*), and one-click move strictly to the **Windows Recycle Bin** (`SHFileOperationW` + `FOF_ALLOWUNDO`, never permanent delete) with mandatory secondary confirmation and index database protection.
- **3-Round Crash & Simulated Power-Loss Recovery Suite (`tests/v225_crash_recovery.rs`)**:
  - Verified mid-indexing hard kill (`3.48 ms` recovery, `512/3,500` committed preserved, `0` rebuilt), hard kill + deleted `-wal`/`-shm` simulated power loss (`2.70 ms` recovery, `600/3,000` checkpointed preserved, `0` rebuilt), and corrupted trailing `-wal` torn-write (`1.87 ms` recovery, `1,000/1,000` intact), all converging to 100% searchability with `PRAGMA integrity_check = ok`.
- **Per-Monitor DPI V2, Dynamic `WM_DPICHANGED` & Full Keyboard Accessibility (`src/bin/wispseek-gui/main.rs`)**:
  - Upgraded from legacy `SetProcessDPIAware()` to `SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)` with live `WM_DPICHANGED` font & layout rebuild, DPI-scaled minimum clamps and widened EN/ZH controls (zero overlap/clipping verified at 100% / 150% / 200% DPI), full keyboard `Tab`/`Shift+Tab` focus ring (`Search ↔ List ↔ Preview`), `PageUp`/`PageDown` scrolling in both text & visual PDF previews, and crisp visible focus rings on segmented controls, primary buttons, and active panes.
- **Compound & Polyphone Pinyin Search + 45-Case Red-Team Suite (`src/tokenizer.rs`, `tests/v150_ranking_redteam.rs`)**:
  - Added 2–3 char sliding-window full pinyin & word-aligned initials (e.g. `gongwen`/`gw` recalling `公文写作` and `2026年公文处理规范`) plus 40 high-frequency office polyphones (`银行`/`会计`/`重庆`/`差旅`/`调度`/`出差` etc.) without changing `TOKENIZER_VERSION` or ranking weights; expanded red-team suite to **45/45 PASS** with a 2-letter English stopword/acronym false-recall audit (`0` false hits on 10 English stopwords; literal code files stay `#1`).
- **Offline Image & Scanned-PDF OCR Toggle with Incremental Backfill & WinRT Accuracy Fixes (`src/subproc.rs`, `src/index.rs`, `src/bin/wispseek-gui/main.rs`, `tests/v170_offline_ocr_toggle.rs`)**:
  - Defaulted offline OCR (`enable_image_ocr`) to **OFF** on fresh installs to protect scan speed and battery life while still indexing filenames and EXIF dimensions.
  - Added explicit `ocr_enabled` propagation to the isolated persistent worker (`ExtractRequest`) so image-only PDFs record `error_kind = "ocr_disabled"` when OCR is off, and enabling OCR later incrementally backfills ONLY previously OCR-skipped images and scanned PDFs (bypassing NTFS USN all-quiet shortcut only when pending backfill rows exist).
  - Upgraded scanned-PDF WinRT rendering from blurry 96 DPI default to ~216 DPI (`PdfPageRenderOptions`, capped within `OcrEngine::MaxImageDimension`) and normalized WinRT Chinese OCR's `囗` (U+56D7) → `口` (U+53E3) lookalike confusion + extraneous CJK punctuation spacing, lifting end-to-end search recall on real Chinese screenshots & scanned PDFs from `4/6` to `6/6`.
- **Out-of-the-Box Lightweight Concept Semantics (`builtin:zh-office-v1`, 64 Orthogonal Clusters) & `<100 MB` Model Verifier (`src/rerank.rs`, `src/index.rs`, `src/cli.rs`, `src/bin/wispseek-gui/main.rs`, `tests/v175_builtin_semantic_oob.rs`)**:
  - Shipped and expanded the zero-dependency built-in **lightweight concept semantic** encoder from 30 to **64 orthogonal Chinese office concept clusters** (HR dismissal/layoff/raise, power outage, office relocation, leave/overtime/business travel, meeting minutes, contract expiry, equipment repair, network outage, account permissions, backup/DR, project delay, budget overrun, acceptance, rectification, workplace safety, emergency drills, expense write-off, seals, litigation, IP, infosec, invoices, outsourcing, etc.), mapped cleanly to 192 non-overlapping axes (`64 × 3`) + 64-dim CJK bigram hashing with zero resident RAM and unchanged RRF (`RRF_K = 60.0`).
  - Explicitly documented its capability boundary (`13/13` recall on in-cluster office queries, `0/10` on out-of-cluster open-domain synonyms — connect local loopback Ollama/`bge-m3` for full dense vector semantics).
  - Added a single master semantic toggle in GUI Settings (`semantic.enabled`) and a compact `WSEM` v1 quantized model package verifier (`wispseek embed --verify-model <path> [--sha256 <hex>]`) enforcing `< 100 MB` package size and SHA-256 integrity.
- **40-Case Red-Team Ranking & Recall Suite + Recall/Noise Fixes (`tests/v150_ranking_redteam.rs`, `src/tokenizer.rs`, `src/query.rs`, `src/index.rs`)**:
  - Expanded the independent red-team suite from `19` to **`40/40 PASS`** without modifying any ranking weights or schema/tokenizer version, covering multi-version revision ladders, cross-format version families, 820-backup sea flooding, WeChat duplicate chains, Pinyin initials/full-spelling, spaced official red-head titles (`提 醒 函`, `通  知`), Traditional↔Simplified phrases (`帳戶→账户`), `after:` date modifier alias, `*备份` duplicate-copy suffix alignment, and exact FTS5 typo boundary verification.
- **Winget v0.4.0 Executable PR Kit, Colleague One-Page Trial Guide & Real-Hardware Benchmark Report (`scripts/submit-winget-pr.ps1`, `docs/WINGET_PUBLISH.md`, `docs/同事试用指南.md`, `docs/BENCHMARK.md`)**:
  - Added one-click preflight & submission script `scripts/submit-winget-pr.ps1` (live URL + SHA-256 check, `winget validate`, `wingetcreate` / fork-push modes, and copy-paste `microsoft/winget-pkgs` PR title/body template).
  - Added non-technical one-page Chinese onboarding guide `docs/同事试用指南.md` (GitCode mirror priority, SmartScreen walkthrough, first-time index, 3 search tips, FAQ) and full real-hardware benchmark report `docs/BENCHMARK.md` (2.69 GB production DB P50/P95/Max latencies, GUI cold start & `3.48 MB` tray RAM / `0 ms` idle CPU, 50k throughput, OCR timings, and `-73.99%` `optimize` compaction).

### Security
- **Security Audit Round 2 Hardening (`src/subproc.rs`, `src/index.rs`, `src/api.rs`, `src/mcp.rs`, `src/cli.rs`, `tests/v195_security_audit_r2.rs`)**:
  - Added `sanitize_archive_entry_path` across `.zip`, `.7z`, `.tar`/`.tar.gz`, `.rar`, and archive preview to block Zip Slip (`..`, leading `/`, Windows drive prefixes, NUL bytes), `7z`/`unrar` `-` flag injection, oversized archive entry counts (`MAX_ARCHIVE_ENTRIES = 10_000`), and credential files hidden inside archives (`backup.zip!/.env`, `id_rsa`).
  - Closed Secret Firewall, cloud-placeholder, and inline-secret redaction gaps on `Store::read_file_preview` (`GET /api/file?id=`).
  - Hardened loopback HTTP API (`127.0.0.1`) with bounded request-line (`8 KiB`) and header (`32 KiB` / 64 headers) reads, DNS-rebinding `Host` header validation, and `2048`-char query cap; hardened MCP stdio with `2 MiB` line cap, `2048`-char query cap, NUL-byte/traversal rejection, and CLI `--queries-file` with `1 MiB` size cap.
- **Storage Composition Analyzer & Incremental Self-Slimming (`src/index.rs`, `src/tokenizer.rs`, `src/cli.rs`, `tests/v190_index_slimming.rs`)**:
  - Added read-only `Store::storage_breakdown()` and `wispseek optimize --analyze --db <path>` reporting exact disk size, dead `freelist` pages, `auto_vacuum` mode, FTS5 `docs_data` rows/segments/bytes, metadata, vectors, and orphan rows.
  - Upgraded `Store::optimize()` to prune orphaned `media_meta`/`doc_vectors` rows, cap `query_history` to newest 500 entries, merge FTS5 segments, switch existing databases to `PRAGMA auto_vacuum = INCREMENTAL` in-place via `VACUUM` (zero schema or `TOKENIZER_VERSION` change), and added periodic `INSERT INTO docs(docs, rank) VALUES('merge', ...)` + `PRAGMA incremental_vacuum(...)` during bulk/high-churn scans.
  - Filtered unsearchable `>= 96`-char opaque base64/hex blobs in `fts_tokens` while keeping UUIDs, MD5, SHA-1, SHA-256 (64-char), and camelCase identifiers intact.
- **Winget v0.4.0 Manifest Verification & Submission Runbook (`docs/WINGET_PUBLISH.md`, `docs/DISTRIBUTION_GUIDE.md`)**:
  - Verified live `v0.4.0` GitHub Release installer URL and SHA-256 (`15383E3E...37CF41A`) against `packaging/winget/manifests/w/WispSeek/WispSeek/0.4.0/` with `winget validate`, and documented the complete `winget-pkgs` PR workflow.

### Fixed
- **800k-Row Large-DB Search Latency Optimization (`src/index.rs`, `docs/BENCHMARK.md`, `tests/v205_large_db_perf.rs`)**:
  - Cut 800,000-row realistic corpus query latency from **P50 `520.17 ms` / P95 `1,636.71 ms` / Max `1,658.78 ms`** down to **P50 `76.11 ms` / P95 `137.24 ms` / Max `162.43 ms`** (every query type strictly `< 200 ms`, zero ranking weight or schema changes) via pure-FTS5 `COUNT(*)`, FTS5-only Top-K subqueries, deferred final-page `media_meta` hydration, index-only `NEAR` rowid scans & anti-flooding lane pruning, `PRAGMA mmap_size=256 MiB`, `warmup_fts_cache()`, and single `PersistentWorker` reuse for CLI/MCP heavy snippets.
- **Auto-Updater Anti-Downgrade, Truncation Guard & Atomic Rollback (`src/updater.rs`, `tests/v210_updater_resilience.rs`)**:
  - Enforced strict SemVer upgrade monotonicity in `download_and_verify_update`, `Content-Length` truncation detection in WinHTTP transport, SQLite `index.db` overwrite refusal in portable ZIP swaps, and automatic `restore_portable_from_old()` rollback on relaunch failure; verified live GitCode CDN + Ed25519 signature + SHA-256 download (`8.26 MB` in `3.56 s`) plus all 4 fault scenarios (offline, bad signature, corrupted download, downgrade/rollback).
- **Format Extraction Completeness & Honest `unsupported` Reporting (`src/subproc.rs`, `tests/v215_formats_e2e.rs`)**:
  - Upgraded `.eml` to full RFC 5322/2047 MIME multipart decoding (Base64, Quoted-Printable, GB18030/UTF-8 headers & HTML bodies, binary attachment skipping), upgraded `.msg` to Unicode/ANSI/HTML-only body streams, and added honest `unsupported`/`encrypted` detection for scanned image-only `.ofd`, encrypted `.ofd`, DRM `.epub`, and S/MIME encrypted `.eml`/`.msg` with 7-format end-to-end tests.
- **English Locale Completeness & Dual-README Alignment (`src/bin/wispseek-gui/main.rs`, `src/bin/wispseek-gui/diff_ui.rs`, `README.md`, `README_ZH.md`)**:
  - Eliminated remaining Chinese UI strings in English mode (filter syntax templates, CSV export, batch archive, folder picker, settings/vector dialogs, background scan progress, diff thread errors) and aligned `README.md` with `README_ZH.md` across all features, installer sizes, and real-hardware metrics.
- **Cross-Platform CI Release Publish (`afb05be`, `.github/workflows/release.yml`, `src/bin/wispseek-gui/pdf_visual.rs`)**:
  - Fixed non-Windows Clippy `dead_code` in `pdf_visual.rs` and split Release builds into `build-windows` (required) + `build-unix` (optional) with `if: always()` on `publish-release` plus `workflow_dispatch` `attach_tag` support, so Linux & macOS tarballs attach cleanly without overwriting locally signed Windows packages.
- **Real-Time Watcher Freshness Blind Spots (`e4039fa`, `src/watcher.rs`, `src/index.rs`, `tests/v180_watcher_freshness_5s.rs`)**:
  - Propagated `worker_exe` from the caller `Store` into the background watcher `Store` (fixing newly edited `.docx`/`.pdf` files failing extraction in real-time watch mode).
  - Added bounded exponential-backoff retry queue (`500ms -> 1100ms -> 2000ms`, max 3 retries) for transient Office/WPS exclusive sharing locks and `SQLITE_BUSY` without increasing idle wakeups.
  - Replaced drive-root directory mutation no-ops with bounded `Store::scan_directory_subtree(&dir, 4_000)` and tightened `mtime` prune precision to `1e-7`, verified by a 4-scenario `<= 5s` freshness regression test.
- **Parse Failure Governance & Disguised Office Recovery (`d4d588d`, `src/subproc.rs`, `src/index.rs`, `src/mcp.rs`, `tests/v185_parse_failure_governance.rs`)**:
  - Fixed `.docx`/`.xlsx`/`.pptx` files renamed to `.doc`/`.xls`/`.ppt` (which previously failed `no recognizable document XML/HTML text parts found`), and added magic-header recovery for ERP/OA HTML-table `.xls`, RTF-disguised `.doc`, and tabular CSV/TSV `.xls`/`.et`.
  - Reclassified Office `~$` temporary lock files (`lock_file`), 0-byte Office/PDF files (`empty_file`), and Inno Setup `unins*.msg` files (`unsupported`) out of parse errors, and properly classified password-protected PDFs, OLE2 `EncryptedPackage` OOXML files, and encrypted ZIPs under `encrypted`.
  - Exposed categorized `error_breakdown` and `skipped_breakdown` maps in `IndexStatus` (`wispseek status`, MCP `wispseek_index_status`) and `wispseek_issue_files` (with optional `error_kind` filter).

---

## [0.4.0] — 2027-01-02 (PDFium Multi-Page High-DPI Highlight Rendering & End-to-End Cloud-Only Placeholder Download Protection)

### Added
- **PDFium Multi-Page High-DPI Visual Preview & Normalized In-Page Highlight Boxes (`src/bin/wispseek-gui/pdf_visual.rs`, `src/bin/wispseek-gui/main.rs`)**:
  - Replaced the static fixed-size `SS_BITMAP` thumbnail preview with an Apple Preview–style custom double-buffered scrollable/zoomable/pannable canvas featuring Fit-Width × zoom high-DPI rendering (`FPDF_ANNOT | FPDF_LCD_TEXT` for crisp CJK text & PDF annotations/stamps), subtle paper drop-shadow, overlay scrollbar, smooth wheel scroll with automatic page turn at top/bottom, `Ctrl + Wheel` zoom (`50%–250%`, `Ctrl+0` reset), drag-to-pan, and `PageUp`/`PageDown` navigation.
  - Added full-page UTF-16 normalized highlight span locator (`find_pdf_page_match_spans`) supporting line-wrapped/spaced CJK terms (`提 醒\r\n函`), Traditional↔Simplified equivalence, case-insensitive Western phrases, regex `/pattern/` matches, and `FPDFText_GetCharBox` fallback, rendered with a multiply highlighter-pen blend so dark text stays sharp.
  - Added automatic jump to the first hit page & auto-scroll to the first highlight box when opening Visual Page mode, plus a clickable amber `Hit Pg X/Y · N matches` pill (left-click next hit page, right-click previous, synced with `F3` / `Shift+F3`) and instant `HBITMAP` release on hide-to-tray (`WM_CLOSE`) to keep idle memory low.
- **End-to-End Cloud-Only Placeholder Download Protection (`src/scanner.rs`, `src/index.rs`, `src/diff.rs`, `src/mcp.rs`, `src/cli.rs`, `src/bin/wispseek-gui/main.rs`, `tests/v160_pdf_visual_and_cloud_guard.rs`)**:
  - Closed all downstream body-reading entry points for Windows cloud-only placeholders (`FILE_ATTRIBUTE_OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS`, including virtual archive paths `archive.zip!/inner`) across `compute_fast_hash`, `extract_snippet_source_text`, `hydrate_hit_snippet`, `read_excerpt_for_embedding`, `read_file_text_by_path`, `search_regex_filtered`, `diff::extract_document_for_diff`, MCP `wispseek_read_excerpt` (structured `CLOUD_PLACEHOLDER` error) & `deduplicate_hits`, CLI `direct` (`cloud_skipped`), and GUI text/visual previews.
  - Added zero-extra-scan `cloud_placeholders` count to `IndexStatus` (zero DB schema or tokenizer rebuild required).

---

## [0.3.15] — 2027-01-02 (Deep Stability Audit, Zero UI-Thread SQLite Blocking & 19-Case Red-Team Relevance Ranking Hardening)

### Improved
- **Comprehensive Relevance Ranking & Pagination Hardening (`src/index.rs`, `src/query.rs`, `src/tokenizer.rs`, `tests/v150_ranking_redteam.rs`)**:
  - Added 19-case adversarial office ranking, pagination, and MCP red-team test suite (`tests/v150_ranking_redteam.rs`), bringing recall & ranking accuracy from `7/19` baseline to `19/19 PASS` with zero schema/tokenizer rebuilds (`TOKENIZER_VERSION = "nfkc-cjk-seg-v2"` preserved).
  - Widened paragraph-level `NEAR` proximity window to 120 tokens, enabled CamelCase identifier & bounded `OR`-branch `NEAR` proximity matching, and added logical AND slot counting for filename coverage.
  - Added deterministic version maturity ranking (`终稿 > 定稿 > v2 > v1 > 终稿 (1) > 初稿`), CJK Traditional↔Simplified filename normalization, segmented CJK sub-word pinyin initials/full-pinyin filename matching, hard demotion for `~$`/`~wrl`/`.~lock.` temp lock files, and root-relative 5-tier path noise scoring that protects `WorklinkCache` and host `%TEMP%` directories.
  - Fixed pagination consistency (`RERANK_WINDOW = 800`), moved deterministic filename CJK boundary boost pre-slice, added `name_tokens` all-terms AND recall lane + clean-path recall lane when >450 backup copies flood FTS5 candidates, and replaced 200 per-row `media_meta` N+1 queries with a single `LEFT JOIN`.
- **MCP Dedup & Global Batch Token Budget (`src/mcp.rs`)**:
  - Switched parallel batch search readers to `Store::open_readonly`, aligned dedup canonical path priority (`kingsoft\office6\backup > WeChat Files`) plus `(1)`/`副本` tie-break penalties, and enforced 3-stage global `total_max_tokens` capping across batch results.

### Fixed
- **Read-Only WAL Concurrency & Zero UI-Thread SQLite Blocking (`src/index.rs`, `src/bin/wispseek-gui/main.rs`)**:
  - Added `Store::open_readonly` (`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only=ON`, zero DDL/meta writes) and a read-only `already_v3` fast path in `Store::init`, eliminating hidden write-lock contention on read paths during `VACUUM`/scan.
  - Eliminated all remaining Win32 UI-thread `.store.lock()` calls in `main.rs` (`refresh_index_counts`, `render_visual_for_current` serialized with `PDFIUM_RENDER_LOCK`, `probe_local_endpoint`, CSV export, batch archive, wake reconcile, onboarding, settings writes, and post-search history recording).
  - Merged `Store::status()` 4 full-table scans into 1 single SQL query and restored `busy_timeout(30s)` after `Store::optimize()`.
- **Zero Idle CPU Polling & Low-Memory Trim (`src/api.rs`, `src/watcher.rs`)**:
  - Switched loopback API listener to blocking `accept()` with loopback self-connect wake on stop (eliminating 20/sec idle wakeups) and async `icacls`.
  - Parked watcher on long idle waits when `pending` is empty (eliminating 12.5/sec idle wakeups), capped background SQLite cache to 1 MB, and invoked `shrink_memory()` after flush/reconcile (`~7.9 MB` visible / `~3.0 MB` tray private RAM, `0%` idle CPU).
- **`RefCell` Re-Entrancy & GDI / `unsafe` Hygiene (`src/bin/wispseek-gui/*.rs`)**:
  - Eliminated `RefCell` re-entrancy `panic = "abort"` risks in `diff_ui.rs`, `launcher.rs`, and `main.rs` by releasing `borrow_mut()` before synchronous Win32 calls and using `try_borrow()` in WndProc/draw paths.
  - Restored `old_font` in custom button painters, replaced raw `*const Gdip` with `Option<Rc<Gdip>>`, added clipboard `GlobalFree` and explicit `shutdown_diff_resources()`, unified `gfx::OffscreenCanvas`, pre-resolved graphics symbols before startup, and paired `GetModuleHandleW`/`FreeLibrary` to prevent DLL refcount leaks.

---

## [0.3.14] — 2026-12-31 (Zero-Blocking Main Window Close & Async UI Preference Persistence During DB Optimize)

### Fixed
- **Eliminated Main Window `X` Freeze While Optimizing DB (`src/bin/wispseek-gui/main.rs`)**:
  - Previously, clicking the main window's `X` (`WM_CLOSE`) while background `VACUUM` / `optimize` held SQLite's exclusive write lock ran 5 synchronous `set_setting` calls inside `save_window_layout`, stalling the Win32 UI thread for up to 25 seconds (`5 × 5s busy_timeout`).
  - Added `persist_settings_async_from_state()` so window layout, dark mode, preview font zoom, sort order, fold-versions toggle, split layout, language, and update preferences persist asynchronously off the UI thread and automatically skip write contention during `optimizing || resetting`.
  - Updated `WM_CLOSE` to close any open Settings dialog and hide the main window immediately (`< 1 ms`) before non-blocking `try_lock()` memory trimming; `WM_OPTIMIZE_DONE` now updates the status bar without trapping a modal `MessageBoxW` behind a tray-hidden window, and `save_settings_from_dialog` guards against saving mid-`VACUUM`.

---

## [0.3.13] — 2026-12-30 (Multi-Term Proximity Relevance Ranking & Non-Blocking Background DB Optimization)

### Improved
- **Multi-Signal Relevance Ranking with Native FTS5 `NEAR` Proximity, Filename Boost & Backup Demotion (`src/query.rs`, `src/index.rs`)**:
  - Added multi-lane recall for `SortOrder::Relevance` (no index rebuild required on existing 800k-file databases): native FTS5 `NEAR(..., 15)` tight proximity (`-16.0`), `NEAR(..., 60)` same-paragraph proximity (`-7.0`), explicit filename-hit recall & prefix boost (`-13.5` to `-27.5`), and a 3-tier path demotion curve (`working docs > temp/cache > WeChat cache / backup > WPS office6 auto-backup / ~$`) that never hides files while preventing auto-backups from burying real documents.
  - Tuned cross-document recency boost from `1.35x` to a balanced `1.15x` (90-day half-life) so newer revisions of the same document still rank first without letting loosely related recent spreadsheets outrank strongly associated older memos.
  - Eliminated N+1 per-row `files` metadata lookups during search by projecting `size`, `mtime`, and `status` directly in the primary SQL join.
  - Added `golden_07_multiterm_proximity_filename_and_backup_demotion` regression test (`tests/golden_baseline.rs`).

### Fixed
- **Non-Blocking Background "Optimize DB" & "Clear Index" (`src/bin/wispseek-gui/main.rs`, `src/index.rs`)**:
  - Moved `ID_SET_BTN_OPTIMIZE` and `ID_SET_BTN_RESET` off the Win32 UI thread onto low-priority background threads using independent WAL connections, pausing the live watcher during `VACUUM` and notifying the UI via `WM_OPTIMIZE_DONE` / `WM_RESET_DONE` with clear progress labels (`整理中...` / `清空中...`) and scan-conflict guards—completely eliminating GUI freezes (`未响应`) on large databases.
  - Hardened `Store::optimize()` with a 15-second `busy_timeout` and post-`VACUUM` `PRAGMA wal_checkpoint(TRUNCATE)` so WAL space is fully reclaimed and verified via `optimize_succeeds_from_second_wal_connection_without_busy`.

---

## [0.3.12] — 2026-12-30 (AI-Agent-Native Read-Only MCP & CLI Upgrade: Token Budgets, Content-Hash Dedup, Parallel Batch Queries, Structured Hints, Freshness & Exit Codes)

### Added
- **Output Token Budget Control & Compact JSON (`src/mcp.rs`, `src/cli.rs`)**:
  - Added `max_tokens` (default `3000`), `snippet_chars` (default `160`), and `offset` pagination to MCP `wispseek_search` (plus `--max-tokens` / `--snippet-chars` / `--offset` in CLI `search`).
  - Switched MCP tool payloads to compact JSON (~25–30% token savings), stopping disk snippet hydration immediately once the budget is reached and returning `truncated: true`, `returned`, `total`, `next_offset`, and `estimated_tokens`.
- **Zero-Rebuild Content-Hash Duplicate Folding (`src/index.rs`, `src/mcp.rs`, `src/cli.rs`)**:
  - Buckets hits by byte size (zero extra disk I/O for unique-size files), folds identical copies via stored `fast_hash` or on-the-fly 64 KiB head+tail content fingerprinting (and extracted-text hashing for archive members) *before* snippet hydration.
  - Selects the cleanest canonical primary copy (deprioritizing `副本`/`_copy`/`~$`, WeChat cache, `backup`/`cache`, and `temp` directories) and attaches `copies`, capped `other_paths`, `other_paths_omitted`, and top-level `dedup_folded`. Enabled by default in MCP (`dedup: true`) and available via `--dedup` in CLI.
- **Parallel Batch Search (`wispseek_search_batch` & `--queries-file`) (`src/mcp.rs`, `src/cli.rs`)**:
  - Added read-only MCP tool `wispseek_search_batch` (up to 20 queries per request, parallelized across independent read-only SQLite WAL connections on file-backed DBs, sharing a combined `max_tokens` budget, with per-query error isolation).
  - Added `wispseek search --queries-file <txt|json>` supporting line-delimited queries (`#` comments ignored) or JSON arrays.
- **Structured Errors `{code, message, hint}` & Smart Zero-Hit Hints (`src/mcp.rs`, `src/cli.rs`)**:
  - Standardized all MCP errors and CLI `--json` errors to `{"error":{"code","message","hint"}}` (`BAD_QUERY`, `INVALID_ARGUMENT`, `SECRET_BLOCKED`, `READ_FAILED`, `DB_ERROR`, `UNKNOWN_TOOL`).
  - Zero-hit responses remain non-error (`isError: false`) and include dynamic recovery hints (e.g. splitting long sentences into short terms + boolean, relaxing active filters, or refreshing stale/empty indexes).
- **Zero-Schema-Change Index Freshness Passthrough (`src/index.rs`, `src/mcp.rs`, `src/cli.rs`)**:
  - Persists `meta.last_scan_at` on scan and incremental updates (falling back to `MAX(files.indexed_at)` on existing DBs) and includes `index_updated_at` and `stale_seconds` in search, batch search, recent files, and status responses.
- **Full CLI `--json` Coverage & `0/1/2` Exit Code Semantics (`src/cli.rs`)**:
  - Added `--json` to `scan`, `direct`, `reset`, `config`, and `sign` (and accepted `--json` uniformly across all JSON-native subcommands).
  - Standardized exit codes: `0` = success / hits found, `1` = zero hits (`search` / `direct`), `2` = error (invalid args, syntax error, DB/IO failure).

---

## [0.3.11] — 2026-12-29 (AnyTXT Parity Milestone: MS-DOC PieceTable, GBK RTF, Wildcard/Exclusion Syntax, Interactive Preview Jump, Multi-Version Folding & Security Hardening)

### Added
- **Genuine MS-DOC Binary Piece Table, GBK RTF & Slide-Aware PPT Extractors (`src/subproc.rs`)**:
  - Implemented `[MS-DOC]` FIB + `0Table`/`1Table` + `Clx`/`PlcPcd` Piece Table parser for legacy `.doc` files, accurately decoding both compressed CP1252 and UTF-16LE pieces in reading order, stripping hidden field instructions (`HYPERLINK`, `TOC`, `PAGEREF`), detecting encrypted `.doc` files cleanly, and falling back gracefully on non-standard legacy `.wps` streams.
  - Upgraded `.rtf` extraction with full `\ansicpg` codepage decoding (`936` GB18030, `950` Big5, `932` Shift-JIS, `949` EUC-KR, `65001` UTF-8, plus auto-GB18030 detection), group-scoped `\ucN` Unicode fallback skipping, and `\binN` / metadata destination skipping.
  - Upgraded `.ppt` extraction with GB18030 `TextBytesAtom` decoding and slide boundary banners (`--- [幻灯片 N] ---`).
- **AnyTXT / Everything-Compatible Query Syntax (`src/query.rs`)**:
  - Added `-排除词` / `-"短语"` minus-exclusion shorthand (preserving internal hyphens like `2025-2026`), uppercase `AND` / `OR` / `NOT` boolean keywords, `*.pdf` / `*.docx` extension glob shorthands, and leading/infix wildcards (`*预算*`, `2026*报告`) with clean highlight term extraction.
- **Interactive Preview Jump, Large-File Hit Window & Full Archive Inner-Document Preview (`src/extractor.rs`, `src/subproc.rs`, `main.rs`)**:
  - Double-clicking any match block in「命中汇总」(Matches Summary) immediately switches to「全文预览」and scrolls directly to the corresponding match offset.
  - Large plain-text/log/CSV files (`> 2 MB`) whose first match lies past the head window now stream-scan (UTF-8 & GB18030, up to 64 MiB) and display a hit-centered preview window automatically.
  - Clicking an archive hit (`archive.zip!/inner.doc`) now extracts and previews the complete inner document instead of a short snippet.
- **Multi-Version Family Folding (`合并旧版`) & One-Click「比对旧版」(`facets.rs`, `main.rs`)**:
  - Added a persisted one-click `合并旧版 · N` (`Fold Old · N`) pill on the Facet bar whenever duplicate/older versions of the same document family appear, collapsing old revisions into crisp `最新 +N` cards in `< 1 ms`.
  - When a selected hit has an older same-family revision, the preview header Diff button upgrades to `比对旧版` (`Diff Prev`) and launches cross-format Diff (`previous ↔ latest`) in a single click.

### Security & Stability
- **Batch 1 Security Dependency Upgrade (0 Reachable High CVEs)**:
  - Upgraded `rusqlite 0.32 -> 0.44` (`libsqlite3-sys 0.41`, fixing `CVE-2026-119375`), `calamine 0.30 -> 0.41` (fixing `RUSTSEC-2026-0436/0628`), `lopdf 0.34 -> 0.48` (fixing `RUSTSEC-2026-0187` and dropping unused `chrono`), migrated unmaintained `sevenz-rust` to `sevenz-rust2 0.30`, and upgraded `zip 2 -> 9.10`, `quick-xml 0.36 -> 0.43`, `cfb 0.10 -> 0.17`, `pinyin 0.10 -> 0.11`.
- **Zero-Race Windows IOCP Watcher Startup (`src/watcher.rs`)**:
  - Synchronized `WatcherBackend::start` with initial `ReadDirectoryChangesW` IRP arming before lowering thread priority, eliminating startup event races on busy hosts and CI runners.

---

## [0.3.10] — 2026-12-29 (Zero-Spin Windows IOCP Watcher, Big-Index Idle CPU Fix & Rich-Text Update Notes)

### Fixed
- **Zero-Spin Native Windows IOCP Directory Watcher (`src/watcher.rs`, `Cargo.toml`)**:
  - Replaced `notify 6.1.1`'s Windows `ReadDirectoryChangesW` APC backend (which could spin at ~40% single-core CPU with 0 disk IO when a watched folder/USB/KVM handle became invalid) with a native zero-spin `CreateIoCompletionPort` + `ReadDirectoryChangesW` listener that strictly closes broken/disconnected directory handles, omits noisy `ATTRIBUTES`/`SECURITY`/`CREATION` flags, enforces overflow & event-storm circuit breakers, and runs at Windows `THREAD_MODE_BACKGROUND_BEGIN` low priority.
- **Eliminated Heavy 10-Minute & Wake Full-Disk Background Reconciles (`src/watcher.rs`, `src/bin/wispseek-gui/main.rs`)**:
  - Added `should_skip_background_full_reconcile()` to skip periodic and sleep-wake full rescans when watching full drive roots or large indexes (`> 25,000` files), relying on real-time incremental events and explicit user-triggered refreshes. Extended small-folder periodic reconcile to 2 hours and reset the timer after scan completion.
  - Cleaned up stale archive child entries even when re-extracting a corrupt/empty archive (`src/index.rs`) and relaxed loopback API idle polling from `15 ms` to `50 ms` (`src/api.rs`).

### Improved
- **Rich-Text Markdown Release Notes in Update Dialog (`src/bin/wispseek-gui/update_ui.rs`)**:
  - Upgraded the update dialog changelog pane from plain `EDIT` to native `RICHEDIT50W` with structured Markdown rendering (hierarchical headings, hanging-indent bullet lists, bold/italic, monospace inline code badges, clean tables, dark/light surface matching, and automatic plain-text fallback with zero raw `#`/`**`/`` ` ``/`---` clutter).
- **Release Pipeline & Repository Hygiene (`.github/workflows/release.yml`, `scripts/publish-gitcode.ps1`, `docs/releases/`)**:
  - Aligned GitHub Actions release asset names, Inno Setup packaging, SHA-256 checksums, Ed25519 signing hooks, draft-first atomic publishing, and GitCode tag/mirror sync; archived historical `RELEASE_NOTES_v*.md` under `docs/releases/`.

---

## [0.3.9] — 2026-12-28 (Zero-Rate-Limit Pure Domestic CDN Auto-Update Channel)

### Added
- **Pure-CDN Domestic Update Discovery (`src/updater.rs`, `scripts/publish-gitcode.ps1`)**:
  - Added zero-rate-limit static manifest discovery via `https://gitcode.com/honix/wispseek/releases/download/latest/latest.json` (`file-cdn.gitcode.com`), completely bypassing anonymous `api.gitcode.com` HTTP 429 rate limits on shared corporate/office NAT IPs while continuing to enforce strict SemVer tag validation and mandatory offline Ed25519 signature verification against `SHA256SUMS.txt.sig`.
- **Cross-Source Domestic CDN Binary Acceleration (`src/updater.rs`)**:
  - Even when a release tag is discovered via GitHub in `Auto` mode, WispSeek probes for the matching Ed25519-signed package on GitCode CDN and accelerates the multi-MB download through `file-cdn.gitcode.com` automatically.

---

## [0.3.8] — 2026-12-28 (Real-User Pilot Polish: GBK ZIP Filenames, Full-Name Tooltips, Middle Ellipsis & Time-Aware Multi-Version Ranking)

### Added
- **Time-Aware Multi-Version Ranking, Persisted Sort & `最新` Badge (`src/index.rs`, `main.rs`, `tests/golden_baseline.rs`)**:
  - Upgraded default `综合排序` (`SortOrder::Relevance`) to smooth time-decayed BM25 (90-day half-window, up to 1.35× recency boost + `f.mtime DESC` tie-breaker) so the latest revision of a repeatedly edited document ranks first while high-relevance older documents still beat low-relevance today noise.
  - Persisted user sort selection (`ui.sort_by`) in SQLite so switching to strict `最新修改优先` stays across restarts.
  - Automatically tags the newest revision inside multi-version document families (via `diff::normalize_version_stem`) with a subtle green **`最新`** (`NEW`) badge on result cards, alongside friendly relative timestamps (`今天 HH:MM`, `昨天 HH:MM`, `N 天前`).
- **Native Full-Filename Hover Tooltips & Finder-Style Middle Ellipsis (`main.rs`)**:
  - Added native Win32 multi-line hover tooltips (`tooltips_class32`) on both the left result list and the right preview title/path header displaying the complete untruncated filename, full path (including archive inner paths), size, and timestamp.
  - Switched overflowing filenames in both left cards and right preview title to pixel-measured middle ellipsis (`丹东港口集团…（纪委书记-钟声）.xlsx`) so shared-prefix office documents are immediately distinguishable even before hovering.

### Fixed
- **Chinese Windows GBK/GB18030 ZIP / TAR / RAR Entry Filenames + Legacy Auto-Heal (`src/subproc.rs`, `src/index.rs`, `tests/golden_baseline.rs`)**:
  - Decodes raw ZIP (`entry.name_raw()`), TAR (`entry.path_bytes()`), and external 7z/UnRAR listing bytes as UTF-8 first with automatic `GB18030` fallback, eliminating CP437 box-drawing mojibake (`╕╜╝■4ú║...` → `附件4：...`).
  - Automatically detects and re-extracts ONLY legacy archives containing garbled CP437/replacement child paths on the next incremental `更新索引` without rebuilding unaffected files.
- **Excel Card Snippets & Preview Toolbar Sync (`main.rs`)**:
  - Stripped ASCII table-border separator lines (`-----+-----`) from compact 2-line left-list card snippets so Excel hits display real matched cells while preserving aligned tables in the full-text preview.
  - Re-runs preview toolbar layout whenever the match-counter button changes visibility to eliminate duplicate `1 / N` overlap artifacts.

---

## [0.3.7] — 2026-12-26 (Code Identifier Recall, Watcher Pruning, Golden Baseline & Open-Source Benchmark)

### Added
- **`camelCase` / `PascalCase` / `Acronym` / `snake_case` Identifier Recall (`src/tokenizer.rs`, `src/query.rs`)**:
  - Splits mixed-case code identifiers at case and acronym boundaries (`getUserProfile` → `get user profile`, `HTTPTimeoutMs` → `http timeout ms`, `OrderController` → `order controller`) while keeping the compound token intact and avoiding bloat on normal prose or `ISO27001`/`f001`.
  - Uses backward-compatible query expansion (`("userprofile" OR "user profile")`) so existing index databases never require a forced rebuild and cross-convention queries (`UserProfile` ↔ `user_profile`, `HTTPTimeout` ↔ `HTTP_TIMEOUT_MS`) work immediately.
- **Deterministic Golden Baseline CI Suite (`tests/golden_baseline.rs`, now 7/7 integration tests) & 3-OS Green CI (`.github/workflows/ci.yml`, `release.yml`)**:
  - Added programmatic synthetic DOCX/WPS/XLSX/OFD/PDF/MD/TXT/Code CI regression suite (initially 3 integration test cases covering 22 fixed query assertions, later expanded to **7/7** integration test cases across v0.3.8–v0.3.13: CJK phrase recall/anti-noise, incremental lifecycle, rename/move/delete convergence, GBK ZIP auto-heal, multi-version recency, legacy format parity, and multi-term `NEAR` proximity).
  - Added blocking CI verification gate before release builds; verified all-green across `ubuntu-latest`, `macos-latest`, and `windows-latest`.
- **Open-Source Reproducible CLI Benchmark (`benchmarks/run_benchmark.ps1`, 12/12 golden queries) & Multi-File Winget Manifest**:
  - Published zero-dependency PowerShell CLI benchmark script generating real multi-format documents, running **12 fixed end-to-end golden queries (`12/12 PASS`)**, and reporting honest live host RAM alongside Windows Search / AnyTXT if present.
  - Added `winget validate`-verified multi-file Winget community manifests (`en-US` + `zh-CN`).

### Fixed
- **Watcher Event Coalescing, `mtime/size` Pruning & Deleted-Directory Cleanup (`src/watcher.rs`, `src/index.rs`)**:
  - Added `(size, mtime, inode, fast_hash)` unchanged pruning inside `upsert_or_remove_path` to eliminate redundant Office/PDF re-extraction on spurious OS touch events.
  - Filtered read-only `Access` events and transient Office/WPS lock & browser partial files (`~$*`, `~WRL*.tmp`, `*.tmp`, `*.crdownload`, `*.part`), added `max_coalesce` cap to prevent log-write starvation, and added immediate prefix cleanup when a watched directory is deleted or moved away.
- **Credibility & License Alignment (`CODE_SIGNING.md`, `LICENSE-APACHE`, `LICENSE-MIT`, `README*.md`)**:
  - Aligned GitHub SPDX license detection (`Apache-2.0` / `MIT OR Apache-2.0`), unified documentation claims with measured numbers (`~9 MB` private RAM), and explicitly documented unsigned SmartScreen guidance and Ed25519 verification.

---

## [0.3.6] — 2026-12-25 (Engineering Floor Hardening: Persistent Worker Pool, 4-Lane Indexing, Instant Diff & Smooth Alt+Q)

### Added
- **Persistent Isolated Extractor Worker Pool (`src/subproc.rs`, `src/cli.rs`, `src/index.rs`)**:
  - Added `--extract-worker-batch` framed stdio protocol and `PersistentWorker` reusing up to 4 isolated worker processes across bulk Office/WPS/OFD/PDF/Archive indexing—eliminating tens of thousands of per-file `CreateProcessW` and `pdfium.dll` reload overheads (**1,042 DOCX/s** measured in release) while preserving full OS crash isolation, 1 GiB Windows Job Object memory caps, per-file hard timeouts, automatic crash/hang respawn, and proactive 250-task hygiene recycling.
- **Parallel Directory Scanner & Zero-Waste Syscalls (`src/scanner.rs`)**:
  - Eliminated 3 redundant `.wispseekignore` pre-stat syscalls per directory and cached Windows cloud-placeholder flags directly from directory-walk metadata (eliminating hundreds of thousands of `symlink_metadata` calls on large drives).
  - Added bounded 4-thread parallel subtree traversal with streaming discovery progress.
- **4-Lane Priority Indexing & Periodic Non-Blocking WAL Checkpoints (`src/index.rs`)**:
  - Split scanning into **Lane 0 (filename-only fallback, 2,000 rows/batch)** → **Lane 1 (pure text/code, 512 rows/batch)** → **Lane 2 (persistent worker pool Office/PDF/Archive, 64 rows/batch)** → **Lane 3 (heavy ≥4 MiB & OCR)**, so full-disk filename/pinyin search becomes usable within seconds before heavy docs finish.
  - Added periodic `PRAGMA wal_checkpoint(PASSIVE)` every 5,000 committed rows to prevent WAL bloat during massive full-disk scans.
- **Windows Sleep / Wake Self-Healing (`src/bin/wispseek-gui/main.rs`)**:
  - Handles `WM_POWERBROADCAST` resume events by quietly restarting directory watchers and running an incremental reconcile after a 5-second settle delay.

### Fixed
- **Instant Cross-Format Diff Window Launch (`src/diff.rs`, `src/bin/wispseek-gui/diff_ui.rs`, `main.rs`)**:
  - Eliminated multi-second stall when clicking「对比」by moving sibling version suggestion off the UI thread, replacing 200 redundant `Path::is_file()` syscalls with cached `DirEntry::file_type()`, reusing a process-cached `Gdip` instance, extracting both documents in parallel (`thread::scope`), and computing diffs off the UI thread.
- **Zero-Stutter `Alt+Q` Quick Launcher Chinese Typing (`src/bin/wispseek-gui/launcher.rs`)**:
  - Removed keystroke 90 ms synchronous debounce search that stuttered during Chinese IME input; switched to explicit **Enter to search (async WAL reader + `skip_heavy_snippets: true`) → Enter again to open / fill file dialog**, with live searching / empty status rows.

---

## [0.3.5] — 2026-12-25 (Domestic GitCode Mirror Auto-Fallback & Ed25519 Offline Signature Verification)

### Added
- **Domestic China Update Mirror + Automatic GitHub Fallback (`src/updater.rs`, `src/cli.rs`, `update_ui.rs`, `main.rs`)**:
  - Added official domestic mirror support (`https://gitcode.com/honix/wispseek`) with 4-second fast failover to official GitHub Releases (`honix9/wispseek`). Users on corporate/office networks in China can check and download updates directly at multi-MB/s without proxy or GitHub timeouts.
  - Added Settings toggle (`更新源：国内镜像优先（自动回退）` / `仅 GitCode 国内镜像` / `仅 GitHub 官方`) persisted under `update.source`, plus CLI flag `wispseek update --source auto|gitcode|github`.
  - Update dialog displays active mirror & offline verification badge (`GitCode 国内镜像（Ed25519 离线验签）` / `GitHub 官方源`).
- **Mandatory Ed25519 Offline Release Signature Verification (`src/updater.rs`, `src/cli.rs`)**:
  - Embedded official 32-byte Ed25519 verifying public key (`RELEASE_VERIFY_PUBKEY`) into WispSeek (`ed25519-dalek` strict RFC 8032 verification).
  - Every release now publishes `SHA256SUMS.txt.sig` alongside `SHA256SUMS.txt`. All domestic mirror downloads **must** pass offline Ed25519 verification before verifying package SHA-256 and applying updates—guaranteeing mirror security identical to GitHub official releases.
  - Added `wispseek sign --pubkey|--key|--verify` CLI utilities and `scripts/publish-gitcode.ps1` dual-publish automation.

### Fixed
- **Tray-Safe Silent Installer Upgrades (`installer/wispseek.iss`, `installer/wispseek-full.iss`)**:
  - Added `PrepareToInstall` cleanup so upgrading over a tray-minimized `wispseek-gui.exe` never stalls on locked executables.

---

## [0.3.4] — 2026-12-25 (Non-Blocking Async Two-Phase Search, Explicit Search Button & Chinese Whole-Word Precision)

### Added
- **Explicit Apple System Blue「搜索」Primary Button (`main.rs`)**:
  - Replaced auto-search-on-keystroke debounce with an explicit blue `搜索` button beside the search capsule (press `Enter` or click `搜索` to execute; clearing input returns immediately to the welcome screen; clicking category/filter/facet controls re-runs the active search). Friendly for deliberate / slow Chinese IME typing without premature mid-word searches.
- **Two-Phase Non-Blocking Async Search & Scroll-Driven Snippet Hydration (`src/index.rs`, `main.rs`)**:
  - Moved `perform_search()` and `load_more_hits()` completely off the Win32 UI thread onto dedicated SQLite WAL reader connections with generation-based cancellation (`search_gen`), eliminating UI freezes and `(未响应)` even while full-disk indexing writes concurrently.
  - Added `SearchFilter.skip_heavy_snippets` so Stage-A FTS5 lookup returns ranked Top-200 hits in **milliseconds** instead of spawning 200 sequential PDF/Office subprocesses synchronously.
  - Added Stage-B viewport-first 3-worker concurrent snippet hydration with a bounded 64-entry / 4 MiB `(path, mtime)` LRU cache, live per-row repaint (`LVM_REDRAWITEMS`), and on-demand hydration when scrolling directly to rows 65..200+.
- **Live Searching Status & Dynamic Unclipped Result Telemetry (`main.rs`)**:
  - Displays Apple Blue `搜索中...` inside the search capsule and `正在检索「xxx」...` in the empty stage while a search is running, plus `正在提取命中片段...` on pending result cards.
  - Replaced the hardcoded `108 dip` telemetry width with dynamic `GetTextExtentPoint32W` measurement synced with the search edit box right margin, and smart `ms` / `s` units so large hit counts (`12,345 项 · 42 ms`) are never clipped even at minimum window width (840px).

### Fixed
- **Chinese Whole-Word Precision & Highlight Purity (`src/tokenizer.rs`, `src/query.rs`, `src/index.rs`)**:
  - Fixed `collect_highlight_terms` to preserve whole user-entered phrases (`年会`, `丹东港`) instead of pushing split single CJK characters into multi-color highlight slots—eliminating single-character rainbow confetti and unrelated lone-character snippet highlights.
  - Added a lightweight CJK clause-break barrier (`xbk`) in `fts_tokens` / `filename_fts_tokens` whenever CJK runs are separated by punctuation, brackets, whitespace, or newlines, preventing false phrase bridges such as `2025年，会上` matching `年会`.
  - Enabled trailing FTS5 prefix on 3+ char CJK proper nouns ending in an unmerged single char (`丹东港` → `"丹 东 港*"`) so compound continuations like `丹东港口有限公司` recall cleanly without matching unrelated `辽宁港口`.
  - Preserved `TOKENIZER_VERSION = "nfkc-cjk-seg-v2"` so large existing indexes are **not** forced to rebuild on upgrade, while Stage-B `SnippetHydration::FalsePositive` automatically filters legacy cross-punctuation noise rows on the fly.

---

## [0.3.3] — 2026-12-25 (Cross-Format Document Diff, 10-Second Onboarding, Facet Chips & Preview Ctrl+F)

### Added
- **Cross-Format Multi-Version Document Diff (`src/diff.rs`, `src/bin/wispseek-gui/diff_ui.rs`)**:
  - Compare any two local documents across **different formats** (`.docx` vs `.pdf`, `.wps` vs `.docx`, `.ofd` vs `.pdf`, `.xlsx` vs `.csv`, `.md` vs `.txt`, etc.) completely offline using WispSeek's isolated extraction pipeline.
  - **Apple HIG Native Diff Workbench**: Side-by-Side (`左右对照`) and Unified (`上下合并`) views, `仅看差异` folding of unchanged blocks, `忽略空白排版` cross-format normalization, Myers line diff + adjacent modified-line pairing with **inline character & complete-number boundary highlights** (e.g. `120` → `158`), `⇄` swap, `F7`/`Shift+F7` hunk navigation, `Ctrl+Wheel` zoom, drag-and-drop files onto Left/Right sides, real-time Light/Dark theme sync, and one-click **Copy Markdown Diff Report**.
  - **Smart Sibling Version Discovery**: strips Chinese/English draft/final suffixes (`_初稿`, `_终稿`, `_审定版`, `_v2`, `(2)`, dates) to suggest likely counterpart versions right in the results context menu (`一键对比疑似版本：「xxx」`).
  - **Multiple Frictionless Entrypoints**: multi-select 2 hits → right-click `一键对比选中的 2 份文档`; Preview header `对比` button; `...` menu; global `Ctrl+D`; CLI `wispseek diff <left> <right> [--json] [--markdown] [--exact-ws]`; GUI launch flag `wispseek-gui --diff <left> <right>`.
- **10-Second Quick-Start Onboarding (`src/disks.rs`, `main.rs`)**:
  - Empty-state primary Apple Blue pill `极速开始（桌面 + 文档 + 下载）` automatically resolves direct & OneDrive-redirected user folders and starts indexing in one click, alongside `自选目录 / 全盘...`.
  - Demoted Settings local vector/Ollama panel to an optional advanced section (`高级 · 可选本地向量搜索（普通办公可忽略）`).
- **Sidebar Smart Result Facet Chips (`src/bin/wispseek-gui/facets.rs`)**:
  - Automatically summarizes Top-3 file extensions + Top-2 parent folders as clickable Apple rounded filter pills above search results (`hits >= 6` or facet active) without mutating query text.
- **Preview In-Document Find Bar (`src/bin/wispseek-gui/preview_find.rs`)**:
  - Dedicated `Ctrl+F` (inside preview) / `Ctrl+Shift+F` (global) / Mode Bar `页内查找` secondary search bar with live match counter (`current / total`), `Enter`/`Shift+Enter` navigation, and `Esc` close restoring global multi-color highlights.
- **Open-Source Trust & Distribution Docs (`CODE_SIGNING.md`, `docs/DISTRIBUTION_GUIDE.md`)**:
  - Added SignPath Foundation code-signing policy and step-by-step Winget / Scoop / SignPath distribution documentation.

---

## [0.3.2] — 2026-12-24 (Apple HIG macOS Finder & Notes Workbench Redesign)

### Changed
- **Apple HIG Visual Redesign (`theme.rs`, `gfx.rs`, `main.rs`)**:
  - **Semantic Light & Dark Palettes (WCAG AA >= 4.5:1)**: `#F5F5F7` soft macOS sidebar/toolbar + `#FFFFFF` pure archival reading sheet + `#007AFF`/`#0071EC` Apple System Blue in Light Mode; `#1C1C1E` elevated sidebar/chrome + `#141416` calm dark paper + `#0A84FF`/`#0974DF` Dark System Blue in Dark Mode.
  - **Full-Pill Spotlight Search Capsule & Borderless Toolbar**: recessed `#E9E9EE` resting search capsule elevating to pure `#FFFFFF` with soft drop shadow and crisp `2px` Apple Blue focus ring when active; borderless quiet toolbar pills (`索引目录`, `...`, and right-side filters).
  - **Authentic Apple Recessed Segmented Controls (`NSSegmentedControl`)**: both Category Scope Bar (`全部 / 办公文档 / 纯文本 / 图片 / 压缩包`) and Preview Mode Bar (`全文预览 / 命中汇总 / 原页预览`) upgraded from underline tabs to recessed tracks (`#E5E5EA` / `#2C2C2E`) with floating shadow-lifted active capsules and vertical micro-dividers.
  - **Finder / Notes Inset Rounded Result Cards & 1px Thin Split Divider**: left results list moves onto calm sidebar tone with `8px`-inset `10px`-radius soft-blue selection pills and inset hairline separators; vertical split divider refined to Apple HIG 1px thin style with full invisible drag hit-target; unified pure-paper right reading pane.
  - **Instant Child Repaint on Theme Toggle**: `apply_theme` invokes `RedrawWindow(..., RDW_ALLCHILDREN | RDW_UPDATENOW)` so all owner-drawn controls repaint synchronously when switching Light/Dark appearance.

---

## [0.3.1] — 2026-12-24 (Privacy-First Native Auto-Updater)

### Added
- **Zero-Bloat Native Auto-Updater (`src/updater.rs`, `src/bin/wispseek-gui/update_ui.rs`)**:
  - Uses Windows native `WinHTTP` (`WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY`) to automatically inherit system proxy/PAC/TLS settings with near-zero binary overhead (~42 KB CLI).
  - **Strict Security**: enforces HTTPS-only + GitHub host allowlist (`api.github.com`, `github.com`, `*.githubusercontent.com`) across the initial request and every manual redirect hop, plus mandatory pure-Rust FIPS 180-4 SHA-256 verification against `SHA256SUMS.txt` before applying any package.
  - **Edition-Aware Seamless Upgrade**: auto-detects Installed/Portable & Full/Lite builds so Full (PDFium) users never downgrade to Lite. Installed builds run UAC-free silent Inno Setup upgrade with automatic relaunch (`/WISPSEEK_AUTOUPDATE=1`); Portable builds perform path-traversal-checked ZIP extraction and `.old` atomic binary swap with automatic rollback and `--cleanup-old` startup cleanup.
  - **Privacy-First UX**: opt-in background startup check (`update.auto_check`, **OFF by default**, 24-hour throttle, zero telemetry); non-intrusive clickable footer badge (`↑ 新版本 vX.Y.Z`); manual check entries in `...` menu, tray menu, Settings footer, and CLI (`wispseek update [--check] [--json]`); dedicated native Update Dialog with release notes, live download progress/cancel, skip-version, and GitHub browser fallback.

---

## [0.3.0] — 2026-12-23 (Preview Reading Polish, Chinese Precision & Persistent Local Vector Hybrid Search, Quick Launcher & File Dialog Sync)

### Added
- **Preview & Reading Experience Polish**:
  - **`Ctrl + Mouse Wheel` Preview Font Zoom** (`Ctrl+0` reset, `Ctrl+=/-` step, 8–28 pt) persisted via `ui.preview_font_pt` without losing reading scroll position.
  - **Multi-Keyword Distinct Highlight Colors (5-Color Optical Palette)**: distinct keywords (e.g. `预算 合同`) are color-coded (Warm Amber, Soft Cyan, Soft Mint, Soft Rose, Soft Lavender) consistently across result cards, RichEdit full-text/matches summary previews, and PDF visual page boxes.
  - **Excel / CSV True Column-Aligned Grid View**: East-Asian display-width column alignment (` │ ` separators + `───┼───` header dividers) rendered in fixed-width 2:1 `NSimSun` with horizontal scroll enabled strictly for aligned spreadsheets (`.xlsx`/`.xls`/`.xlsb`/`.ods`/`.et`/`.csv`/`.tsv`).
  - **PDF In-Page Match Bounding-Box Highlights**: dynamically invokes PDFium `FPDFText_LoadPage` / `FPDFText_FindStart` / `FPDFText_GetRect` / `FPDF_PageToDevice` to alpha-blend translucent color-coded match boxes directly onto rendered PDF pages.
- **Chinese Precision & True Offline Hybrid Vector Search**:
  - **Zero-Idle-RAM On-Demand Chinese Segmentation (`src/cjk_seg.rs`)**: static `.rodata` Chinese lexicon + Bidirectional Maximum Matching (BiMM) filters bigram cross-word-boundary false hits (e.g. searching `合作` no longer falsely hits `联合|作业`) with 0 B heap allocation at idle (`cjk_boundary_filter`, ON by default).
  - **Persistent Local SQLite Vector Store (`doc_vectors`) & True Hybrid Recall**: stores L2-normalized document embeddings inside `index.db` via strictly loopback-only local servers (Ollama `/api/embed` or `llama.cpp` `/v1/embeddings`); fuses BM25 + streamed SQLite vector recall via RRF so zero-keyword-overlap conceptual queries (e.g. `报销流程` → `费用审批办法`) work 100% offline. Added `wispseek embed` CLI, one-click `构建向量库` in Settings, and live Ollama/OpenAI model discovery in `探测连接`.
- **Spotlight Quick Launcher & Workflow Integration**:
  - **Global Spotlight / Listary Quick Launcher (`src/bin/wispseek-gui/launcher.rs`)**: `Alt+Q` opens a frameless Win11 rounded floating search bar centered on the active monitor (`Enter` open, `Ctrl+Enter` folder, `Tab` expand seamlessly to full workbench, `Esc` or click-outside instant hide).
  - **Windows Open/Save File Dialog Linkage**: pressing `Alt+Q` inside any standard Windows `#32770` Open/Save dialog automatically links to it; hitting `Enter` fills the chosen file path directly into the dialog!
  - **Copy File (`CF_HDROP`), Markdown Citation & Copy for AI**: right-click context menu adds native `CF_HDROP` file copy (paste straight into WeChat / WPS / Explorer), `复制为 Markdown 引用`, and `整理为「发给 AI」摘录` (automatically passed through Secret Firewall redaction).

---

## [0.2.0] — 2026-12-23 (Aesthetic Overhaul, Master-Detail Reader & Smart Full-Disk Dual-Layer Index)

### Added
- **Native Aesthetic Overhaul ("Archival Vellum & Prussian Ink" / "Darkroom Loupe & Cobalt Blueprint")**:
  - Anti-aliased GDI+ vector chrome (`gfx.rs`), double-buffered `WM_PAINT`, cohesive Light & Dark theme token system (`theme.rs`), custom-drawn virtual ListView headers & rows, micro file-type badges (`PDF`/`DOC`/`XLS`/`PPT`/`MD`/`SRC`/`IMG`/`VID`/`AUD`/`CAD`/`APP`/`FILE`), and redesigned Settings dialog.
- **AnyTXT-Inspired Side-by-Side Master-Detail Workbench & 3-Mode Document Reader**:
  - Default **Left-Right Split Workbench** with rich multi-line result cards (badge + filename + size, 2-line highlighted snippet, parent path + date) and resizable vertical splitter, plus one-click toggle (`上下分栏` / `左右分栏`) to switch back to classic 5-column stack anytime.
  - **2-Line Document Dossier Header** (`打开文件` / `目录` / `复制` + full path/metadata) and **3-Mode Reading Strip**:
    - **`全文预览`**: automatic word wrap (`EM_SETTARGETDEVICE`), styled `--- [...] ---` section/page/sheet banners, warm optical highlights, and 32-bit `EM_EXLINEFROMCHAR` auto-scroll positioning the first match ~3 lines below top.
    - **`命中汇总 (N)`**: stacked all-matches context overview (±2 surrounding lines, coalesced windows, clickable navigation).
    - **`原页预览`**: full-pane high-resolution PDF page (`pdfium.dll`) & Image (`gdiplus.dll`) viewer with page controls and auto page sync.
  - Structured preview extraction for Excel (`calamine` sheet tables with `--- [工作表: ...] ---` & `  |  ` columns), natural-sorted PPT slides, OFD pages, and DOCX tables.
- **Smart Full-Disk Dual-Layer Indexing (Plan B — Full-Disk Filename Fallback + Full-Text Docs)**:
  - **All-files filename & pinyin fallback** (`index_all_filenames`, default ON): non-text files (`.mp4`, `.dwg`, `.psd`, `.exe`, images with OCR off) are indexed by filename & pinyin with zero body reads on the fast lane, paired with archival file dossier previews.
  - **Local Drive Discovery & One-Click Full-Disk (`src/disks.rs`)**: native Win32 fixed drive checkboxes + one-click **`一键全盘`** in Settings.
  - **Anti-Storm System Drive Watching & Windows Special-Dir Skipping**: `C:\` watch targets automatically expand to non-excluded user folders (`Desktop`, `Documents`, `Downloads`, etc.) and custom top-level folders, skipping `Windows`, `Program Files`, `AppData`, NTFS junctions (`ReparsePoint`), `Hidden+System` OS dirs, dot-prefixed tool caches, and cloud-only placeholders (OneDrive/WPS Cloud).
- **P0 Core Desktop UX Upgrades**:
  - Non-blocking async document preview (`WM_PREVIEW_READY`) + 16-entry / 3 MiB LRU cache.
  - Search-box `↑` / `↓` / `Enter` / `Shift+Enter` navigation without losing typing focus.
  - Native Windows Shell OLE `CF_HDROP` drag-and-drop (`src/bin/wispseek-gui/drag.rs`).
  - Virtual infinite scroll pagination (`WM_LOAD_MORE_HITS`, up to 10,000 hits).
  - Clickable in-document match jump popover (`N / M`) + zero-console-flash subprocess spawning (`CREATE_NO_WINDOW`).

### Fixed
- **Zero-Freeze Concurrency**: Isolated background scans, file watcher writes, and periodic reconciles onto dedicated SQLite WAL writer connections so GUI search and interaction stay 100% responsive during 100,000+ file full-disk scans; moved watcher restarts off the UI thread.
- **Concurrent Upsert Safety**: Replaced plain `INSERT INTO files` with idempotent `ON CONFLICT(path) DO UPDATE ... RETURNING id` + deduplication and 30s WAL `busy_timeout`, eliminating `UNIQUE constraint failed: files.path` errors under concurrent full-disk scanning.
- **Safe Script Opening**: Opening `.js` / `.mjs` / `.vbs` / `.ps1` / `.bat` / `.cmd` / `.sh` files from search now opens in VS Code / Cursor / Notepad++ / Notepad instead of executing via Windows Script Host.

---

## [0.1.0] — 2026-12-20 (First Public Preview)

### Added
- **Core Local Full-Text Search Engine (Rust + SQLite FTS5)**:
  - Contentless FTS5 index (no duplicated raw `bodies` table; snippets read on demand), whitelist root directories, per-directory `.wispseekignore`, and zero-write `wispseek direct` mode.
  - Two-lane incremental indexing (Fast lane for text/Office/OFD/ebooks/small PDFs; Slow lane for image OCR & `>= 4 MiB` files), safe mid-scan cancellation, battery-aware deferral, optional NTFS USN change check, `wispseek optimize`, and `wispseek doctor` self-diagnostics.
- **Secret Firewall (`src/secrets.rs`)**:
  - Automatically skips sensitive credential/key files (`.env`, `.env.*` except `.example`/`.sample`/`.template`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `id_rsa`, `id_ed25519`, `credentials.json`, `service-account*.json`, etc.) during scanning and blocks them in MCP `wispseek_read_excerpt`.
  - Redacts high-confidence inline secrets (PEM private keys, GitHub PATs, AWS keys, API keys, Slack/Google tokens, DB URLs with passwords) before FTS5 indexing, in search snippets, in `wispseek direct`, and in MCP outputs.
- **Format Extractors (Subprocess-Isolated)**:
  - Office/WPS/OFD/XMind (`.docx`, `.xlsx`, `.pptx`, `.doc`, `.xls`, `.xlsb`, `.ppt`, `.wps`, `.et`, `.dps`, `.odt`, `.ods`, `.odp`, `.rtf`, `.ofd`, `.xmind`), PDF (dynamic Apache-2.0 `pdfium.dll` + pure-Rust `lopdf` + WinRT scanned PDF OCR), images (WinRT offline OCR + EXIF), ebooks (`.epub`, `.mobi`, `.azw3`, `.prc`, `.chm`), email (`.eml`, `.msg`), `.ipynb`, `.sqlite`, source code (auto UTF-8/UTF-16/GB18030), and archives (`.zip` nested docs, `.7z`, `.tar`, `.tar.gz`, optional external `7z.exe`/`unrar.exe` for `.rar`).
- **Chinese & Power Search**:
  - Pinyin full-spelling and initials filename search, Traditional↔Simplified normalization with regional phrase mapping, boolean/phrase/prefix wildcard/linear-time regex, and inline operators (`ext:`, `path:`, `name:`, `size:`, `mtime:`, `/regex/`).
- **Minimalist Native Win32 Desktop GUI (`wispseek-gui.exe`)**:
  - Windows 11 ComCtl v6 Fluent UI (~3 MB idle PrivateBytes, zero Electron/WebView2), clean 3-button hero bar (`Refresh` / `Folders` / `⋯`), one-click category pill tabs, Light & Dark themes, live Chinese/English switching, native GDI+ image & PDFium Page-1 visual thumbnail previews, `Alt+Q` global hotkey, and Explorer folder context menu.
- **Offline MCP Server (`wispseek mcp`) & Loopback HTTP API (`wispseek serve`)**:
  - Stdio JSON-RPC 2.0 server with 5 tools + strictly loopback-only optional Hybrid BM25+RRF semantic reranker.
- **Hardening & Packaging**:
  - Adversarial malformed document fuzz tests (18 formats), query/ReDoS fuzz tests, legacy SQLite schema migration test, Lite & Full (PDFium) Inno Setup installers with zero-residue uninstall verification, Scoop & Winget manifest templates, and 3-OS GitHub Actions CI.
