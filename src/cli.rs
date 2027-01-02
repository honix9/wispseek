//! Command-line dispatcher for `wispseek`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};

use crate::api::ApiServer;
use crate::extractor::{extract_text_file, is_text_like, DEFAULT_MAX_BYTES};
use crate::index::{SearchFilter, SortOrder, Store};
use crate::mcp::{
    execute_agent_search, execute_agent_search_batch, structured_search_error, AgentSearchOptions,
    BatchQuerySpec, StructuredError, DEFAULT_MAX_OTHER_PATHS, DEFAULT_SNIPPET_CHARS,
};
use crate::scanner::{scan_roots, ScanConfig};
use crate::tokenizer::{highlight_regex_span, highlight_span};
use crate::watcher::{WatchConfig, WatchHandle};

fn emit_cli_error(
    stderr: &mut impl Write,
    json_mode: bool,
    code: &str,
    message: impl Into<String>,
    hint: impl Into<String>,
) {
    let msg = message.into();
    if json_mode {
        let err = StructuredError::new(code, msg, hint);
        if let Ok(s) = serde_json::to_string(&err.to_json_value()) {
            let _ = writeln!(stderr, "{s}");
        }
    } else {
        let _ = writeln!(stderr, "{msg}");
    }
}

/// Returns the top-level CLI usage text listing available subcommands.
pub const fn usage_text() -> &'static str {
    concat!(
        "wispseek - lightweight, low-memory local full-text search engine\n\n",
        "Usage:\n",
        "  wispseek <command> [flags]\n\n",
        "Commands:\n",
        "  scan     Walk roots and report discovered files (supports --dry-run, --json)\n",
        "  index    Scan configured roots and update the local search index\n",
        "  search   Execute queries against the index (--json, --dedup, --max-tokens, --queries-file)\n",
        "  status   Show index database counts, freshness, and configured roots\n",
        "  profile  List or resolve isolated multi-DB profiles (default / work / personal)\n",
        "  config   Export or import readable JSON configuration (roots/exclusions/settings)\n",
        "  reset    One-click clear of all indexed entries while keeping settings\n",
        "  optimize Compact FTS5 inverted index segments and VACUUM SQLite database\n",
        "  backup   Create a consistent, SHA-256-verified .zip backup of the index & config\n",
        "  restore  Restore or migrate a backup archive with optional --remap old=new paths\n",
        "  embed    Build or refresh persistent local document vectors (loopback server)\n",
        "  diff     Cross-format document diff (e.g. .docx vs .pdf, .wps vs .md)\n",
        "  update   Check domestic mirror / GitHub Releases for updates (HTTPS + Ed25519)\n",
        "  sign     Sign or inspect Ed25519 release signature for SHA256SUMS.txt\n",
        "  doctor   Run self-diagnostics on runtime capabilities and SQLite index health\n",
        "  diag     Export a sanitized .zip diagnostic bundle (version/stats/errors/log tail)\n",
        "  direct   Zero-write streaming text search over a directory (no index DB, supports --json)\n",
        "  bench    Generate synthetic corpus and benchmark write/query latency\n",
        "  serve    Start the loopback-only HTTP API service (127.0.0.1)\n",
        "  mcp      Start the read-only offline MCP JSON-RPC server over stdio\n\n",
        "Flags:\n",
        "  -h, --help          Show this help message\n",
        "  -V, --version       Show WispSeek version\n",
        "  --profile <name>    Target an isolated index profile (default / work / personal / custom)\n",
        "  --json              Structured JSON output (supported by all query/management subcommands)\n\n",
        "Exit Codes:\n",
        "  0   Success (and at least one hit for search / direct)\n",
        "  1   Zero hits (search / direct completed cleanly with no matches)\n",
        "  2   Error (invalid flags, query syntax error, or DB/IO failure)\n",
    )
}

/// Dispatches CLI arguments and returns a POSIX-style process exit code.
pub fn run<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let Some(first) = args.first() else {
        let _ = stdout.write_all(usage_text().as_bytes());
        return 0;
    };

    if first.as_ref() == "profile" {
        return run_profile(&args[1..], stdout, stderr);
    }

    // Rewrite optional `--profile <name>` (and optional `--data-dir <dir>`) into `--db <path>`
    // so every subcommand (`index`, `search`, `status`, `mcp`, `serve`, `backup`, `diag`, ...)
    // transparently supports isolated multi-DB profiles.
    let expanded = match expand_profile_flag(args) {
        Ok(v) => v,
        Err(msg) => {
            let json_mode = args.iter().any(|a| a.as_ref() == "--json");
            emit_cli_error(
                stderr,
                json_mode,
                "INVALID_PROFILE",
                msg,
                "Use an alphanumeric profile name like --profile work or --profile personal.",
            );
            return 2;
        }
    };
    let args_ref: Vec<&str> = expanded.iter().map(String::as_str).collect();
    let Some(cmd) = args_ref.first().copied() else {
        let _ = stdout.write_all(usage_text().as_bytes());
        return 0;
    };

    match cmd {
        "-h" | "--help" | "help" => {
            let _ = stdout.write_all(usage_text().as_bytes());
            0
        }
        "-V" | "--version" | "version" => {
            let _ = writeln!(stdout, "WispSeek {}", env!("CARGO_PKG_VERSION"));
            0
        }
        "--extract-worker" => crate::subproc::run_worker_stdio(),
        "--extract-worker-batch" => crate::subproc::run_worker_batch_stdio(),
        "scan" => run_scan(&args_ref[1..], stdout, stderr),
        "index" => run_index(&args_ref[1..], stdout, stderr),
        "search" => run_search(&args_ref[1..], stdout, stderr),
        "status" => run_status(&args_ref[1..], stdout, stderr),
        "config" => run_config(&args_ref[1..], stdout, stderr),
        "reset" => run_reset(&args_ref[1..], stdout, stderr),
        "optimize" => run_optimize(&args_ref[1..], stdout, stderr),
        "backup" => run_backup(&args_ref[1..], stdout, stderr),
        "restore" => run_restore(&args_ref[1..], stdout, stderr),
        "embed" => run_embed(&args_ref[1..], stdout, stderr),
        "diff" => run_diff(&args_ref[1..], stdout, stderr),
        "update" => run_update(&args_ref[1..], stdout, stderr),
        "sign" => run_sign(&args_ref[1..], stdout, stderr),
        "doctor" => run_doctor(&args_ref[1..], stdout, stderr),
        "diag" => run_diag(&args_ref[1..], stdout, stderr),
        "direct" => run_direct(&args_ref[1..], stdout, stderr),
        "bench" => run_bench(&args_ref[1..], stdout, stderr),
        "serve" => run_serve(&args_ref[1..], stdout, stderr),
        "mcp" => run_mcp(&args_ref[1..], stderr),
        unknown => {
            let _ = writeln!(stderr, "unknown command \"{unknown}\"\n");
            let _ = stderr.write_all(usage_text().as_bytes());
            2
        }
    }
}

fn expand_profile_flag<S: AsRef<str>>(args: &[S]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(args.len() + 2);
    let mut profile: Option<String> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut has_db = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_ref();
        if a == "--db" {
            has_db = true;
            out.push(a.to_string());
        } else if a == "--profile" {
            i += 1;
            if i >= args.len() {
                return Err("--profile requires a profile name (e.g. work, personal)".to_string());
            }
            profile = Some(args[i].as_ref().to_string());
        } else if a == "--data-dir" {
            i += 1;
            if i >= args.len() {
                return Err("--data-dir requires a directory path".to_string());
            }
            data_dir = Some(PathBuf::from(args[i].as_ref()));
        } else {
            out.push(a.to_string());
        }
        i += 1;
    }
    if let Some(p) = profile {
        let base = data_dir.unwrap_or_else(crate::profiles::default_data_root);
        let resolved =
            crate::profiles::resolve_profile_db_path(&base, &p).map_err(|e| e.to_string())?;
        if !has_db {
            if let Some(parent) = resolved.parent() {
                let _ = fs::create_dir_all(parent);
            }
            out.push("--db".to_string());
            out.push(resolved.to_string_lossy().into_owned());
        }
    }
    Ok(out)
}

fn run_profile<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut json_mode = false;
    let mut data_dir: Option<PathBuf> = None;
    let mut positional: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_ref() {
            "--json" => json_mode = true,
            "--data-dir" => {
                i += 1;
                if i < args.len() {
                    data_dir = Some(PathBuf::from(args[i].as_ref()));
                }
            }
            "-h" | "--help" => {
                let _ = writeln!(
                    stdout,
                    "Usage: wispseek profile [list | path <name>] [--data-dir <dir>] [--json]"
                );
                return 0;
            }
            other => positional.push(other),
        }
        i += 1;
    }
    let base = data_dir.unwrap_or_else(crate::profiles::default_data_root);
    match positional.first().copied().unwrap_or("list") {
        "list" => {
            let list = crate::profiles::list_profiles(&base);
            let active = crate::profiles::load_active_profile_name(&base);
            if json_mode {
                let payload = json!({ "active": active, "profiles": list });
                if let Ok(s) = serde_json::to_string_pretty(&payload) {
                    let _ = writeln!(stdout, "{s}");
                }
            } else {
                for p in list {
                    let mark = if p.name == active { "*" } else { " " };
                    let _ = writeln!(
                        stdout,
                        "{mark} {:12} ({})  {}",
                        p.name,
                        if p.initialized { "ready" } else { "new" },
                        p.db_path.display()
                    );
                }
            }
            0
        }
        "path" => {
            let Some(name) = positional.get(1) else {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "MISSING_PROFILE",
                    "profile path requires <name>",
                    "Example: wispseek profile path work",
                );
                return 2;
            };
            match crate::profiles::resolve_profile_db_path(&base, name) {
                Ok(p) => {
                    if json_mode {
                        let _ = writeln!(stdout, "{}", json!({ "profile": name, "db_path": p }));
                    } else {
                        let _ = writeln!(stdout, "{}", p.display());
                    }
                    0
                }
                Err(e) => {
                    emit_cli_error(
                        stderr,
                        json_mode,
                        "INVALID_PROFILE",
                        e.to_string(),
                        "Use only a-z, 0-9, '-' or '_' for profile names.",
                    );
                    2
                }
            }
        }
        other => {
            emit_cli_error(
                stderr,
                json_mode,
                "UNKNOWN_SUBCOMMAND",
                format!("unknown profile subcommand: {other}"),
                "Use `wispseek profile list` or `wispseek profile path <name>`.",
            );
            2
        }
    }
}

fn run_diff<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut as_json = false;
    let mut as_markdown = false;
    let mut exact_ws = false;
    let mut en = false;

    for a in args {
        match a.as_ref() {
            "-h" | "--help" => {
                let _ = writeln!(
                    stdout,
                    "Usage: wispseek diff <left_file> <right_file> [--json] [--markdown] [--exact-ws] [--en]\n\
                     Compares two documents across any supported formats (.docx/.wps/.pdf/.ofd/.xlsx/.md/.txt...)."
                );
                return 0;
            }
            "--json" => as_json = true,
            "--markdown" | "--md" => as_markdown = true,
            "--exact-ws" => exact_ws = true,
            "--en" => en = true,
            other if !other.starts_with('-') => paths.push(PathBuf::from(other)),
            other => {
                let _ = writeln!(stderr, "unknown flag for diff: {other}");
                return 2;
            }
        }
    }

    if paths.len() != 2 {
        let _ = writeln!(
            stderr,
            "diff requires exactly two file paths: wispseek diff <left_file> <right_file>"
        );
        return 2;
    }

    let opts = crate::diff::DiffOptions {
        ignore_whitespace: !exact_ws,
        ignore_blank_lines: !exact_ws,
        context_lines: 3,
    };

    match crate::diff::diff_files(&paths[0], &paths[1], None, opts) {
        Ok(report) => {
            if as_json {
                let _ = writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else if as_markdown {
                let _ = stdout.write_all(report.to_markdown(en).as_bytes());
            } else {
                let _ = writeln!(
                    stdout,
                    "WispSeek Diff: {} [{}] <-> {} [{}]",
                    report.left.file_name,
                    report.left.format_label,
                    report.right.file_name,
                    report.right.format_label
                );
                let _ = writeln!(
                    stdout,
                    "Similarity: {:.1}% | {} hunks | +{} added | -{} removed | ~{} modified | {} unchanged",
                    report.stats.similarity_pct,
                    report.stats.hunk_count,
                    report.stats.added_lines,
                    report.stats.removed_lines,
                    report.stats.changed_lines,
                    report.stats.unchanged_lines
                );
                if report.is_identical() {
                    let _ = writeln!(stdout, "(No differences found)");
                } else {
                    for item in report.visible_items(true, opts.context_lines) {
                        match item {
                            crate::diff::DisplayItem::Folded { hidden_lines, .. } => {
                                let _ = writeln!(
                                    stdout,
                                    "... ({hidden_lines} unchanged lines folded) ..."
                                );
                            }
                            crate::diff::DisplayItem::Row(idx) => {
                                let row = &report.rows[idx];
                                match row.kind {
                                    crate::diff::DiffRowKind::Equal => {
                                        let _ = writeln!(stdout, "  {}", row.left_text);
                                    }
                                    crate::diff::DiffRowKind::Removed => {
                                        let _ = writeln!(stdout, "- {}", row.left_text);
                                    }
                                    crate::diff::DiffRowKind::Added => {
                                        let _ = writeln!(stdout, "+ {}", row.right_text);
                                    }
                                    crate::diff::DiffRowKind::Changed => {
                                        let _ = writeln!(stdout, "- {}", row.left_text);
                                        let _ = writeln!(stdout, "+ {}", row.right_text);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            0
        }
        Err(err) => {
            emit_cli_error(
                stderr,
                as_json,
                "DIFF_FAILED",
                format!("diff failed: {err}"),
                "确认两个文件路径存在且为受支持的文档格式。",
            );
            2
        }
    }
}

fn run_sign<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut key_file: Option<PathBuf> = None;
    let mut pubkey_only = false;
    let mut verify_mode = false;
    let mut json_mode = false;
    let mut out_file: Option<PathBuf> = None;
    let mut positional: Vec<PathBuf> = Vec::new();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_ref() {
            "-h" | "--help" => {
                let _ = writeln!(
                    stdout,
                    "Usage:\n  wispseek sign --pubkey <key_file> [--json]\n  wispseek sign --key <key_file> <input_file> [--out <sig_file>] [--json]\n  wispseek sign --verify <input_file> <sig_file> [--json]"
                );
                return 0;
            }
            "--json" => {
                json_mode = true;
                i += 1;
            }
            "--pubkey" if i + 1 < args.len() => {
                pubkey_only = true;
                key_file = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--key" if i + 1 < args.len() => {
                key_file = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--out" if i + 1 < args.len() => {
                out_file = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--verify" => {
                verify_mode = true;
                i += 1;
            }
            other if !other.starts_with('-') => {
                positional.push(PathBuf::from(other));
                i += 1;
            }
            other => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "INVALID_ARGUMENT",
                    format!("unknown flag for sign: {other}"),
                    "运行 `wispseek sign --help` 查看可用参数。",
                );
                return 2;
            }
        }
    }

    if pubkey_only {
        let Some(kf) = key_file else {
            emit_cli_error(
                stderr,
                json_mode,
                "INVALID_ARGUMENT",
                "--pubkey requires <key_file>",
                "用法：wispseek sign --pubkey <key_file>",
            );
            return 2;
        };
        return match crate::updater::read_pubkey_from_key_file(&kf) {
            Ok((bytes, hex)) => {
                if json_mode {
                    let _ = writeln!(stdout, "{}", json!({ "ok": true, "pubkey_hex": hex }));
                } else {
                    let arr: Vec<String> = bytes.iter().map(|b| format!("0x{b:02x}")).collect();
                    let _ = writeln!(stdout, "PUBKEY_HEX={hex}");
                    let _ = writeln!(stdout, "PUBKEY_RUST=[{}]", arr.join(", "));
                }
                0
            }
            Err(e) => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "SIGN_FAILED",
                    e.to_string(),
                    "检查 Ed25519 私钥文件路径与格式。",
                );
                2
            }
        };
    }

    if verify_mode {
        if positional.len() != 2 {
            emit_cli_error(
                stderr,
                json_mode,
                "INVALID_ARGUMENT",
                "Usage: wispseek sign --verify <input_file> <sig_file>",
                "请同时提供待验签文件与 .sig 签名文件路径。",
            );
            return 2;
        }
        return match crate::updater::verify_file_signature(
            &positional[0],
            &positional[1],
            &crate::updater::RELEASE_VERIFY_PUBKEY,
        ) {
            Ok(()) => {
                if json_mode {
                    let _ = writeln!(
                        stdout,
                        "{}",
                        json!({
                            "ok": true,
                            "verified": true,
                            "input": positional[0].display().to_string(),
                            "signature": positional[1].display().to_string()
                        })
                    );
                } else {
                    let _ = writeln!(stdout, "Ed25519 signature OK");
                }
                0
            }
            Err(e) => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "VERIFY_FAILED",
                    format!("signature verification failed: {e}"),
                    "文件内容与 Ed25519 签名不匹配，可能被篡改或使用了不匹配的密钥。",
                );
                2
            }
        };
    }

    let Some(kf) = key_file else {
        emit_cli_error(
            stderr,
            json_mode,
            "INVALID_ARGUMENT",
            "sign requires --key <key_file> <input_file>",
            "用法：wispseek sign --key <key_file> <input_file> [--out <sig_file>]",
        );
        return 2;
    };
    let Some(input) = positional.first() else {
        emit_cli_error(
            stderr,
            json_mode,
            "INVALID_ARGUMENT",
            "sign requires <input_file>",
            "请传入要签名的文件路径。",
        );
        return 2;
    };
    let sig_out = out_file.unwrap_or_else(|| PathBuf::from(format!("{}.sig", input.display())));
    match crate::updater::sign_file_with_key_file(&kf, input, &sig_out) {
        Ok(sig_hex) => {
            if json_mode {
                let _ = writeln!(
                    stdout,
                    "{}",
                    json!({
                        "ok": true,
                        "input": input.display().to_string(),
                        "output": sig_out.display().to_string(),
                        "signature_hex": sig_hex
                    })
                );
            } else {
                let _ = writeln!(
                    stdout,
                    "Signed {} -> {}",
                    input.display(),
                    sig_out.display()
                );
                let _ = writeln!(stdout, "SIG={sig_hex}");
            }
            0
        }
        Err(e) => {
            emit_cli_error(
                stderr,
                json_mode,
                "SIGN_FAILED",
                format!("sign failed: {e}"),
                "确认私钥与输入文件可读且输出目录可写。",
            );
            2
        }
    }
}

fn run_update<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut as_json = false;
    let mut source_pref = crate::updater::UpdateSourcePref::Auto;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_ref() {
            "-h" | "--help" => {
                let _ = writeln!(
                    stdout,
                    "Usage: wispseek update [--check] [--source auto|gitcode|github] [--json]\nChecks GitCode CN mirror (Ed25519 signed) with GitHub fallback for updates matching this edition."
                );
                return 0;
            }
            "--check" => i += 1,
            "--json" => {
                as_json = true;
                i += 1;
            }
            "--source" if i + 1 < args.len() => {
                source_pref = crate::updater::UpdateSourcePref::parse(Some(args[i + 1].as_ref()));
                i += 2;
            }
            other => {
                let _ = writeln!(stderr, "unknown flag for update: {other}");
                return 2;
            }
        }
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let current = env!("CARGO_PKG_VERSION");
    match crate::updater::check_for_update_with_source(current, &exe_dir, source_pref) {
        Ok(crate::updater::UpdateCheckOutcome::UpToDate { current, latest }) => {
            if as_json {
                let _ = writeln!(
                    stdout,
                    "{{\"status\":\"up_to_date\",\"current\":\"{current}\",\"latest\":\"{latest}\",\"source\":\"{}\"}}",
                    source_pref.as_setting()
                );
            } else {
                let _ = writeln!(
                    stdout,
                    "WispSeek v{current} is already up to date (latest: v{latest})."
                );
            }
            0
        }
        Ok(crate::updater::UpdateCheckOutcome::UpdateAvailable(info)) => {
            if as_json {
                let val = serde_json::json!({
                    "status": "update_available",
                    "current": current,
                    "latest": info.version,
                    "asset": info.asset_name,
                    "size": info.asset_size,
                    "source": format!("{:?}", info.source),
                    "signed": info.sha256sums_sig_url.is_some(),
                    "url": info.html_url,
                });
                let _ = writeln!(stdout, "{val}");
            } else {
                let _ = writeln!(
                    stdout,
                    "Update available ({:?}): v{current} -> v{} ({}, {} bytes)\n{}",
                    info.source, info.version, info.asset_name, info.asset_size, info.html_url
                );
            }
            0
        }
        Err(e) => {
            emit_cli_error(
                stderr,
                as_json,
                "UPDATE_CHECK_FAILED",
                format!("update check failed: {e}"),
                "检查网络连接或尝试 `--source gitcode` / `--source github`。",
            );
            2
        }
    }
}

fn run_embed<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut db = if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local).join("WispSeek").join("index.db")
    } else {
        PathBuf::from("wispseek.db")
    };
    let mut endpoint_opt: Option<String> = None;
    let mut model_opt: Option<String> = None;
    let mut verify_model_path: Option<PathBuf> = None;
    let mut verify_sha256: Option<String> = None;
    let mut use_builtin = false;
    let mut max_docs: usize = 2000;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_ref() {
            "--db" if i + 1 < args.len() => {
                db = PathBuf::from(args[i + 1].as_ref());
                i += 2;
            }
            "--endpoint" if i + 1 < args.len() => {
                endpoint_opt = Some(args[i + 1].as_ref().to_string());
                i += 2;
            }
            "--model" if i + 1 < args.len() => {
                model_opt = Some(args[i + 1].as_ref().to_string());
                i += 2;
            }
            "--builtin" => {
                use_builtin = true;
                i += 1;
            }
            "--verify-model" if i + 1 < args.len() => {
                verify_model_path = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--sha256" if i + 1 < args.len() => {
                verify_sha256 = Some(args[i + 1].as_ref().to_string());
                i += 2;
            }
            "--limit" if i + 1 < args.len() => {
                max_docs = args[i + 1].as_ref().parse::<usize>().unwrap_or(2000);
                i += 2;
            }
            "--json" => i += 1,
            _ => i += 1,
        }
    }

    if let Some(mpath) = verify_model_path {
        return match crate::rerank::verify_model_package(&mpath, verify_sha256.as_deref()) {
            Ok(info) => {
                let _ = writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string_pretty(&info).unwrap_or_default()
                );
                0
            }
            Err(err) => {
                emit_cli_error(
                    stderr,
                    true,
                    "MODEL_VERIFY_FAILED",
                    err,
                    "确认模型包为合法 WSEM v1/v2 格式、体积 <100 MB 且 SHA-256 与预期一致。",
                );
                2
            }
        };
    }

    let mut store = match Store::open(&db) {
        Ok(s) => s,
        Err(err) => {
            emit_cli_error(
                stderr,
                true,
                "DB_ERROR",
                format!("open db failed: {err}"),
                "确认 --db 路径可访问且未被损坏。",
            );
            return 2;
        }
    };
    if use_builtin {
        let mdl = model_opt
            .as_deref()
            .unwrap_or(crate::rerank::default_builtin_model());
        let _ = store.set_semantic_config(crate::rerank::BUILTIN_ENDPOINT, mdl);
    } else if let Some(ref ep) = endpoint_opt {
        let mdl = model_opt.as_deref().unwrap_or("bge-m3");
        if let Err(err) = store.set_semantic_config(ep, mdl) {
            let _ = writeln!(stderr, "invalid loopback semantic config: {err}");
            return 2;
        }
    }
    let cfg = match store.semantic_config() {
        Some(c) => c,
        None => {
            // Out-of-the-box default: Full edition uses bundled INT8 BGE, Lite uses concept clusters.
            let _ = store.set_semantic_enabled(true);
            crate::rerank::SemanticConfig::builtin_auto()
        }
    };

    match store.build_vectors(&cfg, max_docs, None, None) {
        Ok(stats) => {
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(&stats).unwrap_or_default()
            );
            0
        }
        Err(err) => {
            emit_cli_error(
                stderr,
                true,
                "EMBED_FAILED",
                format!("build vectors failed: {err}"),
                "确认本地 Ollama / llama.cpp 服务已运行在回环地址。",
            );
            2
        }
    }
}

fn run_scan<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut cfg = ScanConfig::default();
    let mut dry_run = false;
    let mut json_mode = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_ref() {
            "-h" | "--help" => {
                let _ = writeln!(
                    stdout,
                    "Usage: wispseek scan --roots <dir...> [--dry-run] [--exclude-dir <name>] [--exclude-ext <ext>] [--json]"
                );
                return 0;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--json" => {
                json_mode = true;
                i += 1;
            }
            "--root" | "--roots" => {
                i += 1;
                while i < args.len() && !args[i].as_ref().starts_with("--") {
                    roots.push(PathBuf::from(args[i].as_ref()));
                    i += 1;
                }
            }
            "--exclude-dir" if i + 1 < args.len() => {
                cfg.exclude_dir(args[i + 1].as_ref());
                i += 2;
            }
            "--exclude-ext" if i + 1 < args.len() => {
                cfg.exclude_ext(args[i + 1].as_ref());
                i += 2;
            }
            other if !other.starts_with('-') => {
                roots.push(PathBuf::from(other));
                i += 1;
            }
            unknown => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "INVALID_ARGUMENT",
                    format!("unknown flag for scan: {unknown}"),
                    "运行 `wispseek scan --help` 查看可用参数。",
                );
                return 2;
            }
        }
    }

    if roots.is_empty() {
        emit_cli_error(
            stderr,
            json_mode,
            "INVALID_ARGUMENT",
            "scan requires at least one root path",
            "用法：wispseek scan --roots <目录> [--dry-run] [--json]",
        );
        return 2;
    }

    let out = scan_roots(&roots, &cfg);
    if json_mode {
        let _ = writeln!(
            stdout,
            "{}",
            json!({
                "dry_run": dry_run,
                "files": out.files.len(),
                "excluded": out.excluded,
                "symlinks_skipped": out.symlinks_skipped,
                "issues": out.issues.len()
            })
        );
    } else {
        let _ = writeln!(
            stdout,
            "dry_run={} files={} excluded={} symlinks_skipped={} issues={}",
            dry_run,
            out.files.len(),
            out.excluded,
            out.symlinks_skipped,
            out.issues.len()
        );
    }
    0
}

fn run_index<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut db_path: Option<PathBuf> = None;
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut exclude_dirs: Vec<String> = Vec::new();
    let mut exclude_exts: Vec<String> = Vec::new();
    let mut fast_hash = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_ref() {
            "--db" if i + 1 < args.len() => {
                db_path = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--root" | "--roots" => {
                i += 1;
                while i < args.len() && !args[i].as_ref().starts_with("--") {
                    roots.push(PathBuf::from(args[i].as_ref()));
                    i += 1;
                }
            }
            "--exclude-dir" if i + 1 < args.len() => {
                exclude_dirs.push(args[i + 1].as_ref().to_string());
                i += 2;
            }
            "--exclude-ext" if i + 1 < args.len() => {
                exclude_exts.push(args[i + 1].as_ref().to_string());
                i += 2;
            }
            "--fast-hash" => {
                fast_hash = true;
                i += 1;
            }
            "--json" => {
                i += 1;
            }
            unknown => {
                let _ = writeln!(stderr, "unknown or incomplete flag for index: {unknown}");
                return 2;
            }
        }
    }

    let Some(db) = db_path else {
        let _ = writeln!(stderr, "index requires --db <path>");
        return 2;
    };

    let mut store = match Store::open(&db) {
        Ok(s) => s,
        Err(err) => {
            let _ = writeln!(stderr, "failed to open db: {err}");
            return 2;
        }
    };

    if fast_hash {
        store.set_fast_hash(true);
    }
    for dir in exclude_dirs {
        let _ = store.add_exclusion("dir", &dir);
    }
    for ext in exclude_exts {
        let _ = store.add_exclusion("ext", &ext);
    }
    for root in &roots {
        if let Err(err) = store.add_root(root) {
            let _ = writeln!(stderr, "failed to add root {}: {err}", root.display());
            return 2;
        }
    }

    let started = Instant::now();
    let stats = match store.scan() {
        Ok(s) => s,
        Err(err) => {
            let _ = writeln!(stderr, "scan failed: {err}");
            return 2;
        }
    };
    let elapsed_secs = started.elapsed().as_secs_f64();
    let status = match store.status() {
        Ok(s) => s,
        Err(err) => {
            let _ = writeln!(stderr, "status failed: {err}");
            return 2;
        }
    };

    #[derive(Serialize)]
    struct IndexReport<S, T> {
        seconds: f64,
        stats: S,
        status: T,
    }

    let report = IndexReport {
        seconds: (elapsed_secs * 100.0).round() / 100.0,
        stats,
        status,
    };
    if let Ok(json) = serde_json::to_string_pretty(&report) {
        let _ = writeln!(stdout, "{json}");
    }
    0
}

fn parse_queries_file(
    path: &Path,
    default_filter: &SearchFilter,
    default_limit: usize,
) -> Result<Vec<BatchQuerySpec>, String> {
    const MAX_QUERIES_FILE_BYTES: u64 = 1024 * 1024;
    let meta = fs::metadata(path).map_err(|e| format!("failed to stat queries file: {e}"))?;
    if meta.len() > MAX_QUERIES_FILE_BYTES {
        return Err(format!(
            "queries file size ({} bytes) exceeds 1 MiB limit",
            meta.len()
        ));
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("failed to read queries file: {e}"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("queries file is empty".to_string());
    }

    if trimmed.starts_with('[') {
        let arr: Vec<Value> = serde_json::from_str(trimmed)
            .map_err(|e| format!("invalid JSON array in queries file: {e}"))?;
        let mut out = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            if let Some(q) = item.as_str() {
                let qt = q.trim();
                if !qt.is_empty() {
                    out.push(BatchQuerySpec {
                        query: qt.to_string(),
                        filter: default_filter.clone(),
                        limit: default_limit,
                    });
                }
            } else if let Some(obj) = item.as_object() {
                let Some(q) = obj.get("query").and_then(Value::as_str) else {
                    return Err(format!("queries[{idx}] missing string field 'query'"));
                };
                let mut f = default_filter.clone();
                if let Some(ext) = obj.get("ext").and_then(Value::as_str) {
                    f.ext = Some(ext.to_string());
                }
                if let Some(p) = obj.get("path_contains").and_then(Value::as_str) {
                    f.path_contains = Some(p.to_string());
                }
                if let Some(no) = obj.get("name_only").and_then(Value::as_bool) {
                    f.name_only = no;
                }
                if let Some(re) = obj.get("regex").and_then(Value::as_bool) {
                    f.regex_mode = re;
                }
                if let Some(sort) = obj.get("sort").and_then(Value::as_str) {
                    f.sort_by = SortOrder::from_label(sort);
                }
                let lim = obj
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|v| (v as usize).clamp(1, 200))
                    .unwrap_or(default_limit);
                out.push(BatchQuerySpec {
                    query: q.to_string(),
                    filter: f,
                    limit: lim,
                });
            } else {
                return Err(format!("queries[{idx}] must be a string or object"));
            }
        }
        return Ok(out);
    }

    let mut out = Vec::new();
    for line in raw.lines() {
        let lt = line.trim();
        if lt.is_empty() || lt.starts_with('#') {
            continue;
        }
        out.push(BatchQuerySpec {
            query: lt.to_string(),
            filter: default_filter.clone(),
            limit: default_limit,
        });
    }
    if out.is_empty() {
        return Err("queries file contained no non-empty queries".to_string());
    }
    Ok(out)
}

fn run_search<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut db_path: Option<PathBuf> = None;
    let mut queries_file: Option<PathBuf> = None;
    let mut limit: usize = 20;
    let mut offset: usize = 0;
    let mut max_tokens: Option<usize> = None;
    let mut snippet_chars: usize = DEFAULT_SNIPPET_CHARS;
    let mut dedup = false;
    let mut max_other_paths: usize = DEFAULT_MAX_OTHER_PATHS;
    let mut min_width: Option<u32> = None;
    let mut min_height: Option<u32> = None;
    let mut ext_group: Option<String> = None;
    let mut ext: Option<String> = None;
    let mut path_contains: Option<String> = None;
    let mut min_mtime: Option<f64> = None;
    let mut name_only = false;
    let mut regex_mode = false;
    let mut semantic_rerank = false;
    let mut sort_by = SortOrder::Relevance;
    let mut json_mode = false;
    let mut query_parts: Vec<String> = Vec::new();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_ref() {
            "-h" | "--help" => {
                let _ = writeln!(
                    stdout,
                    "Usage: wispseek search --db <path> [options] <query>\n\
                     Batch: wispseek search --db <path> --queries-file <txt|json> [options]\n\n\
                     Options:\n\
                       --limit <n>            Max hits to return (1..200, default 20)\n\
                       --offset <n>           Pagination offset (default 0)\n\
                       --max-tokens <n>       Approximate token budget (truncates with truncated=true)\n\
                       --snippet-chars <n>    Max snippet characters (default 160)\n\
                       --dedup / --no-dedup   Fold identical file copies by content hash\n\
                       --max-other-paths <n>  Max duplicate paths listed per folded hit (default 5)\n\
                       --ext <ext>            Filter by extension (e.g. .pdf)\n\
                       --ext-group <group>    Filter by format group (docs/text/pdf/office/image/archive)\n\
                       --path <substr>        Filter by path substring\n\
                       --days <n>             Filter to files modified within N days\n\
                       --name-only            Search filenames & Pinyin only\n\
                       --regex                Treat query as regular expression\n\
                       --semantic             Enable local loopback semantic rerank\n\
                       --sort <mode>          relevance | mtime | size | name\n\
                       --json                 Output structured JSON (with freshness & hints)\n\n\
                     Exit codes: 0 = hits found, 1 = zero hits, 2 = error"
                );
                return 0;
            }
            "--db" if i + 1 < args.len() => {
                db_path = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--queries-file" if i + 1 < args.len() => {
                queries_file = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--limit" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].as_ref().parse::<usize>() else {
                    emit_cli_error(
                        stderr,
                        json_mode,
                        "INVALID_ARGUMENT",
                        "invalid --limit value",
                        "请传入正整数（如 --limit 20）。",
                    );
                    return 2;
                };
                limit = v;
                i += 2;
            }
            "--offset" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].as_ref().parse::<usize>() else {
                    emit_cli_error(
                        stderr,
                        json_mode,
                        "INVALID_ARGUMENT",
                        "invalid --offset value",
                        "请传入非负整数（如 --offset 20）。",
                    );
                    return 2;
                };
                offset = v;
                i += 2;
            }
            "--max-tokens" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].as_ref().parse::<usize>() else {
                    emit_cli_error(
                        stderr,
                        json_mode,
                        "INVALID_ARGUMENT",
                        "invalid --max-tokens value",
                        "请传入正整数（如 --max-tokens 3000）。",
                    );
                    return 2;
                };
                max_tokens = Some(v.max(100));
                i += 2;
            }
            "--snippet-chars" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].as_ref().parse::<usize>() else {
                    emit_cli_error(
                        stderr,
                        json_mode,
                        "INVALID_ARGUMENT",
                        "invalid --snippet-chars value",
                        "请传入正整数（如 --snippet-chars 160）。",
                    );
                    return 2;
                };
                snippet_chars = v.clamp(20, 4000);
                i += 2;
            }
            "--dedup" => {
                dedup = true;
                i += 1;
            }
            "--no-dedup" => {
                dedup = false;
                i += 1;
            }
            "--max-other-paths" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].as_ref().parse::<usize>() else {
                    emit_cli_error(
                        stderr,
                        json_mode,
                        "INVALID_ARGUMENT",
                        "invalid --max-other-paths value",
                        "请传入非负整数（如 --max-other-paths 5）。",
                    );
                    return 2;
                };
                max_other_paths = v.min(50);
                i += 2;
            }
            "--min-width" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].as_ref().parse::<u32>() else {
                    emit_cli_error(
                        stderr,
                        json_mode,
                        "INVALID_ARGUMENT",
                        "invalid --min-width value",
                        "请传入非负像素整数。",
                    );
                    return 2;
                };
                min_width = Some(v);
                i += 2;
            }
            "--min-height" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].as_ref().parse::<u32>() else {
                    emit_cli_error(
                        stderr,
                        json_mode,
                        "INVALID_ARGUMENT",
                        "invalid --min-height value",
                        "请传入非负像素整数。",
                    );
                    return 2;
                };
                min_height = Some(v);
                i += 2;
            }
            "--ext-group" if i + 1 < args.len() => {
                ext_group = Some(args[i + 1].as_ref().to_lowercase());
                i += 2;
            }
            "--ext" if i + 1 < args.len() => {
                ext = Some(args[i + 1].as_ref().to_lowercase());
                i += 2;
            }
            "--path" if i + 1 < args.len() => {
                path_contains = Some(args[i + 1].as_ref().to_string());
                i += 2;
            }
            "--days" if i + 1 < args.len() => {
                if let Ok(days) = args[i + 1].as_ref().parse::<f64>() {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0);
                    min_mtime = Some((now - days * 86_400.0).max(0.0));
                }
                i += 2;
            }
            "--name-only" => {
                name_only = true;
                i += 1;
            }
            "--regex" => {
                regex_mode = true;
                i += 1;
            }
            "--semantic" => {
                semantic_rerank = true;
                i += 1;
            }
            "--sort" if i + 1 < args.len() => {
                sort_by = SortOrder::from_label(args[i + 1].as_ref());
                i += 2;
            }
            "--json" => {
                json_mode = true;
                i += 1;
            }
            "--" => {
                i += 1;
                while i < args.len() {
                    query_parts.push(args[i].as_ref().to_string());
                    i += 1;
                }
            }
            other if !other.starts_with("--") => {
                query_parts.push(other.to_string());
                i += 1;
            }
            unknown => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "INVALID_ARGUMENT",
                    format!("unknown or incomplete flag for search: {unknown}"),
                    "运行 `wispseek search --help` 查看全部支持的参数。",
                );
                return 2;
            }
        }
    }

    let Some(db) = db_path else {
        emit_cli_error(
            stderr,
            json_mode,
            "INVALID_ARGUMENT",
            "search requires --db <path>",
            "请传入 SQLite 索引库路径，如 `wispseek search --db index.db 关键词`。",
        );
        return 2;
    };

    let store = match Store::open(&db) {
        Ok(s) => s,
        Err(err) => {
            emit_cli_error(
                stderr,
                json_mode,
                "DB_ERROR",
                format!("failed to open db: {err}"),
                "确认索引库路径存在且可访问，可运行 `wispseek doctor --db <db>` 检查。",
            );
            return 2;
        }
    };

    let filter = SearchFilter {
        ext_group,
        ext,
        path_contains,
        min_mtime,
        min_width,
        min_height,
        name_only,
        regex_mode,
        semantic_rerank,
        sort_by,
        ..SearchFilter::default()
    };

    // Batch mode via `--queries-file <txt|json>`
    if let Some(qf) = queries_file {
        let specs = match parse_queries_file(&qf, &filter, limit) {
            Ok(s) => s,
            Err(msg) => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "INVALID_QUERIES_FILE",
                    msg,
                    "queries-file 支持每行一条关键词（# 开头为注释）或 JSON 数组。",
                );
                return 2;
            }
        };
        if specs.len() > 200 {
            emit_cli_error(
                stderr,
                json_mode,
                "INVALID_ARGUMENT",
                format!("queries-file contains {} queries (max 200)", specs.len()),
                "请将批量查询文件拆分为每批不超过 200 条。",
            );
            return 2;
        }
        let batch = execute_agent_search_batch(
            &store,
            &specs,
            max_tokens,
            snippet_chars,
            dedup,
            max_other_paths,
        );
        let all_errored =
            !batch.results.is_empty() && batch.results.iter().all(|r| r.error.is_some());
        if json_mode {
            if let Ok(json) = serde_json::to_string(&batch) {
                let _ = writeln!(stdout, "{json}");
            }
        } else {
            let _ = writeln!(
                stdout,
                "batch queries: {} | total returned: {} | truncated: {}",
                batch.query_count, batch.total_returned, batch.truncated
            );
            for item in &batch.results {
                let _ = writeln!(stdout, "\n=== Query: {} ===", item.query);
                if let Some(ref err) = item.error {
                    let _ = writeln!(
                        stdout,
                        "  ERROR [{}]: {} ({})",
                        err.code, err.message, err.hint
                    );
                } else if let Some(ref res) = item.result {
                    let _ = writeln!(stdout, "  hits: {} (showing {})", res.total, res.returned);
                    if let Some(ref hint) = res.hint {
                        let _ = writeln!(stdout, "  hint: {hint}");
                    }
                    for hit in &res.hits {
                        let one_line = hit.snippet.replace(['\r', '\n'], " ");
                        if let Some(c) = hit.copies {
                            let _ =
                                writeln!(stdout, "  [{:.3}] {} (x{c} copies)", hit.score, hit.path);
                        } else {
                            let _ = writeln!(stdout, "  [{:.3}] {}", hit.score, hit.path);
                        }
                        if !one_line.is_empty() {
                            let _ = writeln!(stdout, "    {one_line}");
                        }
                    }
                }
            }
        }
        return if all_errored {
            2
        } else if batch.total_returned > 0 {
            0
        } else {
            1
        };
    }

    let query = query_parts.join(" ");
    let opts = AgentSearchOptions {
        limit,
        offset,
        max_tokens,
        snippet_chars,
        dedup,
        max_other_paths,
    };

    let result = match execute_agent_search(&store, &query, &filter, &opts) {
        Ok(r) => r,
        Err(err) => {
            let se = structured_search_error(&err);
            emit_cli_error(stderr, json_mode, &se.code, se.message, se.hint);
            return 2;
        }
    };

    if json_mode {
        if let Ok(json) = serde_json::to_string(&result) {
            let _ = writeln!(stdout, "{json}");
        }
    } else {
        let _ = writeln!(
            stdout,
            "hits: {} (showing {}, offset {})",
            result.total, result.returned, result.offset
        );
        if let Some(ref hint) = result.hint {
            let _ = writeln!(stdout, "hint: {hint}");
        }
        for hit in &result.hits {
            let one_line = hit.snippet.replace(['\r', '\n'], " ");
            if let Some(c) = hit.copies {
                let _ = writeln!(stdout, "\n[{:.3}] {} (x{c} copies)", hit.score, hit.path);
            } else {
                let _ = writeln!(stdout, "\n[{:.3}] {}", hit.score, hit.path);
            }
            if !one_line.is_empty() {
                let _ = writeln!(stdout, "  {one_line}");
            }
        }
    }

    if result.total > 0 {
        0
    } else {
        1
    }
}

fn run_status<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut db_path: Option<PathBuf> = None;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_ref() {
            "--db" if i + 1 < args.len() => {
                db_path = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--json" => i += 1,
            unknown => {
                let _ = writeln!(stderr, "unknown or incomplete flag for status: {unknown}");
                return 2;
            }
        }
    }

    let Some(db) = db_path else {
        let _ = writeln!(stderr, "status requires --db <path>");
        return 2;
    };

    let store = match Store::open(&db) {
        Ok(s) => s,
        Err(err) => {
            let _ = writeln!(stderr, "failed to open db: {err}");
            return 2;
        }
    };

    match store.status() {
        Ok(st) => {
            if let Ok(json) = serde_json::to_string_pretty(&st) {
                let _ = writeln!(stdout, "{json}");
            }
            0
        }
        Err(err) => {
            let _ = writeln!(stderr, "status failed: {err}");
            2
        }
    }
}

fn run_config<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    if args.is_empty() {
        let _ = writeln!(
            stderr,
            "usage: wispseek config <export|import|set-semantic> --db <path> [--file <json>] [--json]"
        );
        return 2;
    }
    let action = args[0].as_ref();
    let mut db_path: Option<PathBuf> = None;
    let mut file_path: Option<PathBuf> = None;
    let mut endpoint: Option<String> = None;
    let mut model: Option<String> = None;
    let mut json_mode = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_ref() {
            "--db" if i + 1 < args.len() => {
                db_path = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--file" if i + 1 < args.len() => {
                file_path = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--endpoint" if i + 1 < args.len() => {
                endpoint = Some(args[i + 1].as_ref().to_string());
                i += 2;
            }
            "--model" if i + 1 < args.len() => {
                model = Some(args[i + 1].as_ref().to_string());
                i += 2;
            }
            "--json" => {
                json_mode = true;
                i += 1;
            }
            unknown => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "INVALID_ARGUMENT",
                    format!("unknown flag for config: {unknown}"),
                    "用法：wispseek config <export|import|set-semantic> --db <path> [--file <json>] [--json]",
                );
                return 2;
            }
        }
    }

    let Some(db) = db_path else {
        emit_cli_error(
            stderr,
            json_mode,
            "INVALID_ARGUMENT",
            "config requires --db <path>",
            "请传入 --db <SQLite路径>。",
        );
        return 2;
    };
    let mut store = match Store::open(&db) {
        Ok(s) => s,
        Err(err) => {
            emit_cli_error(
                stderr,
                json_mode,
                "DB_ERROR",
                format!("failed to open db: {err}"),
                "确认数据库路径可访问。",
            );
            return 2;
        }
    };

    match action {
        "export" => match store.export_config_json() {
            Ok(json) => {
                if let Some(fp) = file_path {
                    if let Err(err) = fs::write(&fp, &json) {
                        emit_cli_error(
                            stderr,
                            json_mode,
                            "IO_ERROR",
                            format!("write config failed: {err}"),
                            "检查输出文件路径与写入权限。",
                        );
                        return 2;
                    }
                    if json_mode {
                        let _ = writeln!(
                            stdout,
                            "{}",
                            json!({ "ok": true, "action": "export", "file": fp.display().to_string() })
                        );
                    } else {
                        let _ = writeln!(stdout, "exported config to {}", fp.display());
                    }
                } else {
                    let _ = writeln!(stdout, "{json}");
                }
                0
            }
            Err(err) => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "CONFIG_ERROR",
                    format!("export failed: {err}"),
                    "检查索引库完整性。",
                );
                2
            }
        },
        "import" => {
            let Some(fp) = file_path else {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "INVALID_ARGUMENT",
                    "config import requires --file <json>",
                    "请传入由 `config export` 导出的 JSON 文件路径。",
                );
                return 2;
            };
            let raw = match fs::read_to_string(&fp) {
                Ok(s) => s,
                Err(err) => {
                    emit_cli_error(
                        stderr,
                        json_mode,
                        "IO_ERROR",
                        format!("read config failed: {err}"),
                        "检查配置文件路径与读取权限。",
                    );
                    return 2;
                }
            };
            if let Err(err) = store.import_config_json(&raw) {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "CONFIG_ERROR",
                    format!("import failed: {err}"),
                    "确认配置文件为合法 JSON。",
                );
                return 2;
            }
            if json_mode {
                let _ = writeln!(
                    stdout,
                    "{}",
                    json!({ "ok": true, "action": "import", "file": fp.display().to_string() })
                );
            } else {
                let _ = writeln!(stdout, "imported config from {}", fp.display());
            }
            0
        }
        "set-semantic" => {
            let ep = endpoint.as_deref().unwrap_or("");
            let mdl = model.as_deref().unwrap_or("bge-m3");
            if let Err(err) = store.set_semantic_config(ep, mdl) {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "INVALID_ARGUMENT",
                    format!("set-semantic failed: {err}"),
                    "仅允许本机回环地址（http://127.0.0.1:... 或 http://localhost:...）。",
                );
                return 2;
            }
            if json_mode {
                let _ = writeln!(
                    stdout,
                    "{}",
                    json!({
                        "ok": true,
                        "action": "set-semantic",
                        "enabled": !ep.is_empty(),
                        "endpoint": ep,
                        "model": mdl
                    })
                );
            } else if ep.is_empty() {
                let _ = writeln!(stdout, "semantic rerank disabled");
            } else {
                let _ = writeln!(stdout, "semantic rerank configured: {ep} (model={mdl})");
            }
            0
        }
        other => {
            emit_cli_error(
                stderr,
                json_mode,
                "INVALID_ARGUMENT",
                format!("unknown config action: {other}"),
                "支持的子操作：export、import、set-semantic。",
            );
            2
        }
    }
}

fn run_reset<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut db_path: Option<PathBuf> = None;
    let mut json_mode = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_ref() {
            "--db" if i + 1 < args.len() => {
                db_path = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--json" => {
                json_mode = true;
                i += 1;
            }
            unknown => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "INVALID_ARGUMENT",
                    format!("unknown flag for reset: {unknown}"),
                    "用法：wispseek reset --db <path> [--json]",
                );
                return 2;
            }
        }
    }
    let Some(db) = db_path else {
        emit_cli_error(
            stderr,
            json_mode,
            "INVALID_ARGUMENT",
            "reset requires --db <path>",
            "请传入 --db <SQLite路径>。",
        );
        return 2;
    };
    let mut store = match Store::open(&db) {
        Ok(s) => s,
        Err(err) => {
            emit_cli_error(
                stderr,
                json_mode,
                "DB_ERROR",
                format!("failed to open db: {err}"),
                "确认数据库路径可访问。",
            );
            return 2;
        }
    };
    if let Err(err) = store.reset_index() {
        emit_cli_error(
            stderr,
            json_mode,
            "DB_ERROR",
            format!("reset failed: {err}"),
            "检查数据库是否被其他进程独占锁定。",
        );
        return 2;
    }
    if json_mode {
        let _ = writeln!(
            stdout,
            "{}",
            json!({ "ok": true, "action": "reset", "db": db.display().to_string() })
        );
    } else {
        let _ = writeln!(stdout, "index reset completed");
    }
    0
}

fn run_optimize<S: AsRef<str>>(
    args: &[S],
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> i32 {
    let mut db_path: Option<PathBuf> = None;
    let mut analyze_only = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_ref() {
            "--db" if i + 1 < args.len() => {
                db_path = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--analyze" => {
                analyze_only = true;
                i += 1;
            }
            "--json" => i += 1,
            unknown => {
                let _ = writeln!(stderr, "unknown flag for optimize: {unknown}");
                return 2;
            }
        }
    }
    let Some(db) = db_path else {
        let _ = writeln!(stderr, "optimize requires --db <path> [--analyze]");
        return 2;
    };
    let mut store = match Store::open(&db) {
        Ok(s) => s,
        Err(err) => {
            let _ = writeln!(stderr, "failed to open db: {err}");
            return 2;
        }
    };
    if analyze_only {
        return match store.storage_breakdown() {
            Ok(bd) => {
                if let Ok(json) = serde_json::to_string_pretty(&bd) {
                    let _ = writeln!(stdout, "{json}");
                }
                0
            }
            Err(err) => {
                let _ = writeln!(stderr, "optimize --analyze failed: {err}");
                2
            }
        };
    }
    match store.optimize() {
        Ok(rep) => {
            if let Ok(json) = serde_json::to_string_pretty(&rep) {
                let _ = writeln!(stdout, "{json}");
            }
            0
        }
        Err(err) => {
            let _ = writeln!(stderr, "optimize failed: {err}");
            2
        }
    }
}

fn run_doctor<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut db_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_ref() {
            "--db" if i + 1 < args.len() => {
                db_path = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--json" => i += 1,
            unknown => {
                let _ = writeln!(stderr, "unknown flag for doctor: {unknown}");
                return 2;
            }
        }
    }

    #[derive(Serialize)]
    struct DbHealth {
        path: String,
        size_bytes: u64,
        integrity: String,
        indexed: usize,
        skipped: usize,
        errors: usize,
        roots_total: usize,
        missing_roots: Vec<String>,
    }

    #[derive(Serialize)]
    struct DoctorReport {
        version: &'static str,
        os: &'static str,
        arch: &'static str,
        pdfium_dll: Option<String>,
        winrt_ocr_available: bool,
        on_battery: bool,
        db: Option<DbHealth>,
    }

    let db_health = if let Some(db) = db_path {
        match Store::open(&db) {
            Ok(store) => {
                let integrity = store
                    .quick_integrity_check()
                    .unwrap_or_else(|e| format!("error: {e}"));
                let st = store.status().ok();
                let missing_roots: Vec<String> = st
                    .as_ref()
                    .map(|s| {
                        s.roots
                            .iter()
                            .filter(|r| !Path::new(r).exists())
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                let main_sz = fs::metadata(&db).map(|m| m.len()).unwrap_or(0);
                let wal_sz = fs::metadata(format!("{}-wal", db.display()))
                    .map(|m| m.len())
                    .unwrap_or(0);
                Some(DbHealth {
                    path: db.to_string_lossy().into_owned(),
                    size_bytes: main_sz.saturating_add(wal_sz),
                    integrity,
                    indexed: st.as_ref().map(|s| s.indexed).unwrap_or(0),
                    skipped: st.as_ref().map(|s| s.skipped).unwrap_or(0),
                    errors: st.as_ref().map(|s| s.errors).unwrap_or(0),
                    roots_total: st.as_ref().map(|s| s.roots.len()).unwrap_or(0),
                    missing_roots,
                })
            }
            Err(err) => {
                let _ = writeln!(stderr, "doctor failed to open db: {err}");
                return 2;
            }
        }
    } else {
        None
    };

    let pwr = crate::power::query_power_state();
    let report = DoctorReport {
        version: env!("CARGO_PKG_VERSION"),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        pdfium_dll: crate::subproc::detect_pdfium_path().map(|p| p.to_string_lossy().into_owned()),
        winrt_ocr_available: cfg!(windows),
        on_battery: pwr.on_battery,
        db: db_health,
    };
    if let Ok(json) = serde_json::to_string_pretty(&report) {
        let _ = writeln!(stdout, "{json}");
    }
    0
}

fn run_direct<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut limit: usize = 50;
    let mut regex_mode = false;
    let mut json_mode = false;
    let mut needle_parts: Vec<String> = Vec::new();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_ref() {
            "-h" | "--help" => {
                let _ = writeln!(
                    stdout,
                    "Usage: wispseek direct --roots <dir...> [--regex] [--limit <n>] [--json] <query>\n\
                     Exit codes: 0 = hits found, 1 = zero hits, 2 = error"
                );
                return 0;
            }
            "--root" if i + 1 < args.len() => {
                roots.push(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--roots" => {
                i += 1;
                while i < args.len() && !args[i].as_ref().starts_with("--") {
                    let candidate = args[i].as_ref();
                    if !roots.is_empty() && !Path::new(candidate).exists() {
                        break;
                    }
                    roots.push(PathBuf::from(candidate));
                    i += 1;
                }
            }
            "--query" if i + 1 < args.len() => {
                needle_parts.push(args[i + 1].as_ref().to_string());
                i += 2;
            }
            "--regex" => {
                regex_mode = true;
                i += 1;
            }
            "--json" => {
                json_mode = true;
                i += 1;
            }
            "--limit" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].as_ref().parse::<usize>() else {
                    emit_cli_error(
                        stderr,
                        json_mode,
                        "INVALID_ARGUMENT",
                        "invalid --limit value",
                        "请传入正整数（如 --limit 50）。",
                    );
                    return 2;
                };
                limit = v.max(1);
                i += 2;
            }
            "--" => {
                i += 1;
                while i < args.len() {
                    needle_parts.push(args[i].as_ref().to_string());
                    i += 1;
                }
            }
            other if !other.starts_with("--") => {
                needle_parts.push(other.to_string());
                i += 1;
            }
            unknown => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "INVALID_ARGUMENT",
                    format!("unknown flag for direct: {unknown}"),
                    "运行 `wispseek direct --help` 查看可用参数。",
                );
                return 2;
            }
        }
    }

    let needle = needle_parts.join(" ");
    if roots.is_empty() || needle.trim().is_empty() {
        emit_cli_error(
            stderr,
            json_mode,
            "INVALID_ARGUMENT",
            "direct requires --roots <dir...> and a search term",
            "用法：wispseek direct --roots <目录> <关键词> [--json]",
        );
        return 2;
    }

    let compiled_re = if regex_mode {
        match regex::RegexBuilder::new(&needle)
            .case_insensitive(true)
            .size_limit(4 * 1024 * 1024)
            .build()
        {
            Ok(re) => Some(re),
            Err(err) => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "BAD_QUERY",
                    format!("invalid regex: {err}"),
                    "检查正则括号、转义符是否配对，或去掉 --regex 使用字面检索。",
                );
                return 2;
            }
        }
    } else {
        None
    };

    let scan = scan_roots(&roots, &ScanConfig::default());
    let needle_low = needle.to_lowercase();
    let hl = vec![needle.clone()];
    let mut hits = 0usize;
    let mut cloud_skipped = 0usize;
    let mut json_hits: Vec<Value> = Vec::new();

    for file in &scan.files {
        if file.is_cloud {
            cloud_skipped += 1;
            continue;
        }
        if !is_text_like(&file.path) {
            continue;
        }
        let Ok(extracted) = extract_text_file(&file.path, DEFAULT_MAX_BYTES) else {
            continue;
        };
        let (safe_text, _) = crate::secrets::redact_secrets(&extracted.text);
        let matched_snip = if let Some(ref re) = compiled_re {
            highlight_regex_span(&safe_text, re, 80).map(|s| s.replace(['\r', '\n'], " "))
        } else if safe_text.to_lowercase().contains(&needle_low) {
            Some(highlight_span(&safe_text, &hl, 80).replace(['\r', '\n'], " "))
        } else {
            None
        };
        if let Some(snippet) = matched_snip {
            hits += 1;
            if hits <= limit {
                if json_mode {
                    json_hits.push(json!({
                        "path": file.path.display().to_string(),
                        "snippet": snippet
                    }));
                } else {
                    let _ = writeln!(stdout, "{}\n  {}", file.path.display(), snippet);
                }
            }
        }
    }
    if json_mode {
        let truncated = hits > json_hits.len();
        let mut payload = json!({
            "total": hits,
            "returned": json_hits.len(),
            "truncated": truncated,
            "cloud_skipped": cloud_skipped,
            "zero_index_writes": true,
            "hits": json_hits
        });
        if hits == 0 {
            payload["hint"] = json!(
                "direct 仅扫描纯文本文件；若需检索 PDF/Word/WPS/Excel 等二进制文档，请使用 `wispseek index` + `wispseek search`。"
            );
        }
        let _ = writeln!(stdout, "{payload}");
    } else {
        let _ = writeln!(stdout, "\ndirect hits: {hits} (zero index writes)");
    }
    if hits > 0 {
        0
    } else {
        1
    }
}

fn run_mcp<S: AsRef<str>>(args: &[S], stderr: &mut impl Write) -> i32 {
    let mut db_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_ref() {
            "--db" if i + 1 < args.len() => {
                db_path = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            unknown => {
                let _ = writeln!(stderr, "unknown flag for mcp: {unknown}");
                return 2;
            }
        }
    }
    let resolved_db = db_path.unwrap_or_else(|| {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            PathBuf::from(local).join("WispSeek").join("index.db")
        } else {
            PathBuf::from("wispseek.db")
        }
    });
    crate::mcp::run_mcp_process(&resolved_db)
}

fn run_bench<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut db_path: Option<PathBuf> = None;
    let mut files_count: usize = 5_000;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_ref() {
            "--db" if i + 1 < args.len() => {
                db_path = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--files" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].as_ref().parse::<usize>() else {
                    let _ = writeln!(stderr, "invalid --files value");
                    return 2;
                };
                files_count = v.max(1);
                i += 2;
            }
            "--json" => i += 1,
            unknown => {
                let _ = writeln!(stderr, "unknown flag for bench: {unknown}");
                return 2;
            }
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_root =
        std::env::temp_dir().join(format!("wispseek-bench-{}-{nanos}", std::process::id()));
    let corpus_dir = tmp_root.join("corpus");
    if let Err(err) = fs::create_dir_all(&corpus_dir) {
        let _ = writeln!(stderr, "failed to create bench dir: {err}");
        return 1;
    }

    // Spread files across 32 subdirectories to avoid single-folder NTFS bottlenecks.
    let buckets = 32usize;
    for b in 0..buckets {
        let _ = fs::create_dir_all(corpus_dir.join(format!("b{b:02}")));
    }

    let vocab = [
        "alpha", "beta", "gamma", "delta", "epsilon", "机器", "学习", "检索", "索引", "文本",
    ];
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
    for idx in 0..files_count {
        let mut content = String::with_capacity(640);
        // Include a selective topic tag (~0.2% selectivity) plus common words for realistic P95 testing.
        content.push_str(&format!("topic_{:03} 项目_{:03}", idx % 500, idx % 200));
        for _ in 0..78 {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let word = vocab[((rng >> 33) as usize) % vocab.len()];
            content.push(' ');
            content.push_str(word);
        }
        let path = corpus_dir
            .join(format!("b{:02}", idx % buckets))
            .join(format!("f{idx:06}.txt"));
        if let Err(err) = fs::write(&path, content) {
            let _ = writeln!(stderr, "failed to write bench file: {err}");
            let _ = fs::remove_dir_all(&tmp_root);
            return 1;
        }
    }

    let effective_db = db_path.unwrap_or_else(|| tmp_root.join("bench.db"));
    let _ = fs::remove_file(&effective_db);
    let _ = fs::remove_file(Path::new(&format!("{}-wal", effective_db.display())));
    let _ = fs::remove_file(Path::new(&format!("{}-shm", effective_db.display())));

    let mut store = match Store::open(&effective_db) {
        Ok(s) => s,
        Err(err) => {
            let _ = writeln!(stderr, "failed to open bench db: {err}");
            let _ = fs::remove_dir_all(&tmp_root);
            return 1;
        }
    };
    if let Err(err) = store.add_root(&corpus_dir) {
        let _ = writeln!(stderr, "failed to add bench root: {err}");
        let _ = fs::remove_dir_all(&tmp_root);
        return 1;
    }

    let t_write = Instant::now();
    let stats = match store.scan() {
        Ok(s) => s,
        Err(err) => {
            let _ = writeln!(stderr, "bench scan failed: {err}");
            let _ = fs::remove_dir_all(&tmp_root);
            return 1;
        }
    };
    let write_s = t_write.elapsed().as_secs_f64();

    let t_rescan = Instant::now();
    let rescan_stats = store.scan().unwrap_or_default();
    let rescan_s = t_rescan.elapsed().as_secs_f64();

    // Measure cold restart -> first query latency (ACCEPTANCE D: <= 3000 ms).
    drop(store);
    let t_cold = Instant::now();
    let store = match Store::open(&effective_db) {
        Ok(s) => s,
        Err(err) => {
            let _ = writeln!(stderr, "failed to reopen bench db: {err}");
            let _ = fs::remove_dir_all(&tmp_root);
            return 1;
        }
    };
    let first_res = store.search("topic_042 & alpha", 20, 0).ok();
    let cold_start_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    let sample_hits = first_res.map(|r| r.total).unwrap_or(0);

    // Measure 1,000 realistic selective queries (ACCEPTANCE D: P95 <= 100 ms).
    let mut latencies_ms = Vec::with_capacity(1_000);
    for i in 0..1_000usize {
        let q = match i % 5 {
            0 => format!("topic_{:03} & alpha", i % 500),
            1 => format!("topic_{:03} | topic_{:03}", i % 500, (i + 7) % 500),
            2 => format!("topic_{:03} & !epsilon", i % 500),
            3 => format!("项目_{:03} & 学习", i % 200),
            _ => format!("f{:06}", (i * 37) % files_count),
        };
        let t_q = Instant::now();
        let _ = store.search(&q, 20, 0);
        latencies_ms.push(t_q.elapsed().as_secs_f64() * 1000.0);
    }
    latencies_ms.sort_by(|a, b| a.total_cmp(b));
    let p50_ms = latencies_ms[latencies_ms.len() / 2];
    let p95_idx = ((latencies_ms.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(latencies_ms.len() - 1);
    let p95_ms = latencies_ms[p95_idx];

    let db_bytes = fs::metadata(&effective_db).map(|m| m.len()).unwrap_or(0);

    #[derive(Serialize)]
    struct BenchReport<S> {
        files: usize,
        write_seconds: f64,
        files_per_second: f64,
        rescan_seconds: f64,
        rescan_updated: usize,
        cold_start_ms: f64,
        query_1000_p50_ms: f64,
        query_1000_p95_ms: f64,
        sample_hits: usize,
        db_size_mb: f64,
        stats: S,
    }

    let fps = if write_s > 0.0 {
        files_count as f64 / write_s
    } else {
        0.0
    };
    let report = BenchReport {
        files: files_count,
        write_seconds: (write_s * 100.0).round() / 100.0,
        files_per_second: (fps * 10.0).round() / 10.0,
        rescan_seconds: (rescan_s * 100.0).round() / 100.0,
        rescan_updated: rescan_stats.updated,
        cold_start_ms: (cold_start_ms * 100.0).round() / 100.0,
        query_1000_p50_ms: (p50_ms * 100.0).round() / 100.0,
        query_1000_p95_ms: (p95_ms * 100.0).round() / 100.0,
        sample_hits,
        db_size_mb: ((db_bytes as f64 / (1024.0 * 1024.0)) * 100.0).round() / 100.0,
        stats,
    };

    if let Ok(json) = serde_json::to_string_pretty(&report) {
        let _ = writeln!(stdout, "{json}");
    }

    drop(store);
    let _ = fs::remove_dir_all(&tmp_root);
    0
}

fn run_serve<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut db_path: Option<PathBuf> = None;
    let mut port: u16 = 0;
    let mut watch_enabled = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_ref() {
            "--db" if i + 1 < args.len() => {
                db_path = Some(PathBuf::from(args[i + 1].as_ref()));
                i += 2;
            }
            "--port" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].as_ref().parse::<u16>() else {
                    let _ = writeln!(stderr, "invalid --port value");
                    return 2;
                };
                port = v;
                i += 2;
            }
            "--watch" => {
                watch_enabled = true;
                i += 1;
            }
            unknown => {
                let _ = writeln!(stderr, "unknown or incomplete flag for serve: {unknown}");
                return 2;
            }
        }
    }

    let Some(db) = db_path else {
        let _ = writeln!(stderr, "serve requires --db <path>");
        return 2;
    };

    let store = match Store::open(&db) {
        Ok(s) => Arc::new(Mutex::new(s)),
        Err(err) => {
            let _ = writeln!(stderr, "failed to open db: {err}");
            return 1;
        }
    };

    let _watch_guard = if watch_enabled {
        match WatchHandle::start(Arc::clone(&store), WatchConfig::default()) {
            Ok(h) => Some(h),
            Err(err) => {
                let _ = writeln!(stderr, "failed to start watcher: {err}");
                return 1;
            }
        }
    } else {
        None
    };

    let server = match ApiServer::start(store, port) {
        Ok(s) => s,
        Err(err) => {
            let _ = writeln!(stderr, "failed to start HTTP API: {err}");
            return 1;
        }
    };

    let _ = writeln!(
        stdout,
        "listening http://{} token_file={}",
        server.addr(),
        server
            .token_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<memory>".to_string())
    );
    let _ = stdout.flush();

    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn run_backup<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut db_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut json_mode = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_ref() {
            "--db" => {
                i += 1;
                if i < args.len() {
                    db_path = Some(PathBuf::from(args[i].as_ref()));
                }
            }
            "--out" | "-o" => {
                i += 1;
                if i < args.len() {
                    out_path = Some(PathBuf::from(args[i].as_ref()));
                }
            }
            "--json" => json_mode = true,
            "-h" | "--help" => {
                let _ = writeln!(
                    stdout,
                    "Usage: wispseek backup --db <index.db> --out <backup.zip> [--json]"
                );
                return 0;
            }
            other => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "INVALID_ARGUMENT",
                    format!("unknown flag for backup: {other}"),
                    "Usage: wispseek backup --db <index.db> --out <backup.zip> [--json]",
                );
                return 2;
            }
        }
        i += 1;
    }

    let Some(db) = db_path else {
        emit_cli_error(
            stderr,
            json_mode,
            "MISSING_DB",
            "backup requires --db <path>",
            "Pass --db \"%LOCALAPPDATA%\\WispSeek\\index.db\" --out backup.zip",
        );
        return 2;
    };
    let Some(out) = out_path else {
        emit_cli_error(
            stderr,
            json_mode,
            "MISSING_OUT",
            "backup requires --out <archive.zip>",
            "Pass --out WispSeek-Backup.zip",
        );
        return 2;
    };

    match crate::backup::export_backup_archive(&db, &out) {
        Ok(report) => {
            if json_mode {
                if let Ok(s) = serde_json::to_string_pretty(&report) {
                    let _ = writeln!(stdout, "{s}");
                }
            } else {
                let _ = writeln!(
                    stdout,
                    "Backup created: {} ({:.2} MiB, {} indexed / {} docs, sha256={})",
                    report.archive_path,
                    report.archive_bytes as f64 / (1024.0 * 1024.0),
                    report.manifest.indexed_files,
                    report.manifest.docs,
                    report.manifest.sha256_db
                );
            }
            0
        }
        Err(err) => {
            emit_cli_error(
                stderr,
                json_mode,
                "BACKUP_FAILED",
                err.to_string(),
                "Verify the source index.db exists and the output directory is writable.",
            );
            2
        }
    }
}

fn run_restore<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut db_path: Option<PathBuf> = None;
    let mut from_path: Option<PathBuf> = None;
    let mut remaps: Vec<(String, String)> = Vec::new();
    let mut inspect_only = false;
    let mut json_mode = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_ref() {
            "--db" => {
                i += 1;
                if i < args.len() {
                    db_path = Some(PathBuf::from(args[i].as_ref()));
                }
            }
            "--from" | "-i" => {
                i += 1;
                if i < args.len() {
                    from_path = Some(PathBuf::from(args[i].as_ref()));
                }
            }
            "--remap" => {
                i += 1;
                if i < args.len() {
                    let spec = args[i].as_ref();
                    if let Some((old, new)) = spec.split_once('=') {
                        remaps.push((old.to_string(), new.to_string()));
                    } else {
                        emit_cli_error(
                            stderr,
                            json_mode,
                            "INVALID_REMAP",
                            format!("invalid --remap value '{spec}' (expected old=new)"),
                            "Example: --remap \"D:\\OldDocs=E:\\NewDocs\"",
                        );
                        return 2;
                    }
                }
            }
            "--inspect" => inspect_only = true,
            "--json" => json_mode = true,
            "-h" | "--help" => {
                let _ = writeln!(
                    stdout,
                    "Usage: wispseek restore --from <backup.zip> [--db <index.db>] [--remap <old>=<new> ...] [--inspect] [--json]"
                );
                return 0;
            }
            other => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "INVALID_ARGUMENT",
                    format!("unknown flag for restore: {other}"),
                    "Usage: wispseek restore --from <backup.zip> --db <index.db> [--remap old=new] [--json]",
                );
                return 2;
            }
        }
        i += 1;
    }

    let Some(from) = from_path else {
        emit_cli_error(
            stderr,
            json_mode,
            "MISSING_FROM",
            "restore requires --from <backup.zip>",
            "Pass --from WispSeek-Backup.zip --db \"%LOCALAPPDATA%\\WispSeek\\index.db\"",
        );
        return 2;
    };

    if inspect_only {
        match crate::backup::inspect_backup_archive(&from) {
            Ok(mf) => {
                if json_mode {
                    if let Ok(s) = serde_json::to_string_pretty(&mf) {
                        let _ = writeln!(stdout, "{s}");
                    }
                } else {
                    let _ = writeln!(
                        stdout,
                        "WispSeek v{} backup: {} indexed / {} docs, roots={:?}, sha256={}",
                        mf.wispseek_version, mf.indexed_files, mf.docs, mf.roots, mf.sha256_db
                    );
                }
                return 0;
            }
            Err(err) => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "INSPECT_FAILED",
                    err.to_string(),
                    "Ensure the archive is a valid WispSeek backup ZIP.",
                );
                return 2;
            }
        }
    }

    let Some(db) = db_path else {
        emit_cli_error(
            stderr,
            json_mode,
            "MISSING_DB",
            "restore requires --db <target_index.db> (or pass --inspect)",
            "Pass --db \"%LOCALAPPDATA%\\WispSeek\\index.db\"",
        );
        return 2;
    };

    match crate::backup::restore_backup_archive(&from, &db, &remaps) {
        Ok(report) => {
            if json_mode {
                if let Ok(s) = serde_json::to_string_pretty(&report) {
                    let _ = writeln!(stdout, "{s}");
                }
            } else {
                let _ = writeln!(
                    stdout,
                    "Restored {} ({} indexed / {} docs, remapped {} roots / {} files, config_restored={}, integrity_ok={})",
                    report.db_path,
                    report.manifest.indexed_files,
                    report.manifest.docs,
                    report.remapped_roots,
                    report.remapped_files,
                    report.config_restored,
                    report.integrity_ok
                );
            }
            0
        }
        Err(err) => {
            emit_cli_error(
                stderr,
                json_mode,
                "RESTORE_FAILED",
                err.to_string(),
                "Verify archive integrity and close running WispSeek instances before restoring.",
            );
            2
        }
    }
}

fn run_diag<S: AsRef<str>>(args: &[S], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let mut db_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut json_mode = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_ref() {
            "--db" => {
                i += 1;
                if i < args.len() {
                    db_path = Some(PathBuf::from(args[i].as_ref()));
                }
            }
            "--out" | "-o" => {
                i += 1;
                if i < args.len() {
                    out_path = Some(PathBuf::from(args[i].as_ref()));
                }
            }
            "--json" => json_mode = true,
            "-h" | "--help" => {
                let _ = writeln!(
                    stdout,
                    "Usage: wispseek diag --db <index.db> --out <WispSeek-Diagnostics.zip> [--json]"
                );
                return 0;
            }
            other => {
                emit_cli_error(
                    stderr,
                    json_mode,
                    "INVALID_ARGUMENT",
                    format!("unknown flag for diag: {other}"),
                    "Usage: wispseek diag --db <index.db> --out <WispSeek-Diagnostics.zip> [--json]",
                );
                return 2;
            }
        }
        i += 1;
    }

    let Some(db) = db_path else {
        emit_cli_error(
            stderr,
            json_mode,
            "MISSING_DB",
            "diag requires --db <path>",
            "Pass --db \"%LOCALAPPDATA%\\WispSeek\\index.db\" --out WispSeek-Diagnostics.zip",
        );
        return 2;
    };
    let Some(out) = out_path else {
        emit_cli_error(
            stderr,
            json_mode,
            "MISSING_OUT",
            "diag requires --out <bundle.zip>",
            "Pass --out WispSeek-Diagnostics.zip",
        );
        return 2;
    };

    match crate::diag::export_diagnostic_bundle(&db, &out) {
        Ok(rep) => {
            if json_mode {
                if let Ok(s) = serde_json::to_string_pretty(&rep) {
                    let _ = writeln!(stdout, "{s}");
                }
            } else {
                let _ = writeln!(
                    stdout,
                    "Sanitized diagnostic bundle exported: {} ({} bytes, {} issue samples, {} log lines)",
                    rep.bundle_path, rep.bundle_bytes, rep.issue_samples, rep.log_lines
                );
            }
            0
        }
        Err(err) => {
            emit_cli_error(
                stderr,
                json_mode,
                "DIAG_FAILED",
                err.to_string(),
                "Ensure the output directory is writable.",
            );
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "wispseek-cli-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn help_lists_core_subcommands() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(&["--help"], &mut out, &mut err);
        assert_eq!(code, 0);

        let text = String::from_utf8(out).expect("utf-8 stdout");
        for sub in ["index", "search", "serve", "status", "bench"] {
            assert!(
                text.contains(sub),
                "expected --help to contain {sub:?}, got:\n{text}"
            );
        }
    }

    #[test]
    fn unknown_subcommand_returns_error() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(&["nonexistent"], &mut out, &mut err);
        assert_ne!(code, 0);

        let text = String::from_utf8(err).expect("utf-8 stderr");
        assert!(text.contains("unknown command"));
    }

    #[test]
    fn cli_end_to_end_index_search_status_and_direct() {
        let root = make_temp_dir("e2e");
        let db_dir = make_temp_dir("e2e-db");
        let db = db_dir.join("test.db");
        fs::write(root.join("doc1.txt"), "rust alpha beta 机器学习引擎").expect("doc1");
        fs::write(root.join("doc2.txt"), "only gamma delta").expect("doc2");

        let db_str = db.to_string_lossy().into_owned();
        let root_str = root.to_string_lossy().into_owned();

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(
                &["index", "--db", &db_str, "--roots", &root_str],
                &mut out,
                &mut err
            ),
            0
        );

        out.clear();
        assert_eq!(
            run(
                &["search", "--db", &db_str, "alpha & 学习"],
                &mut out,
                &mut err
            ),
            0
        );
        let search_out = String::from_utf8(out).expect("utf8");
        assert!(search_out.contains("doc1.txt"));
        assert!(search_out.contains("学习"));

        let mut st_out = Vec::new();
        assert_eq!(run(&["status", "--db", &db_str], &mut st_out, &mut err), 0);
        let st_text = String::from_utf8(st_out).expect("utf8");
        assert!(st_text.contains("\"indexed\": 2"));

        let mut dir_out = Vec::new();
        assert_eq!(
            run(
                &["direct", "--roots", &root_str, "学习"],
                &mut dir_out,
                &mut err
            ),
            0
        );
        assert!(String::from_utf8(dir_out)
            .expect("utf8")
            .contains("doc1.txt"));

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&db_dir);
    }

    #[test]
    fn cli_agent_exit_codes_json_coverage_dedup_and_queries_file() {
        let root = make_tmp_dir_agent("agent-cli");
        let db_dir = make_tmp_dir_agent("agent-cli-db");
        let db = db_dir.join("idx.db");
        let dup_dir = root.join("backup");
        fs::create_dir_all(&dup_dir).expect("mkdir");

        let shared = "集团2026年度安全生产巡察整改台账与预算审批细则";
        fs::write(root.join("台账.txt"), shared).expect("main");
        fs::write(dup_dir.join("台账_副本1.txt"), shared).expect("dup1");
        fs::write(dup_dir.join("台账_副本2.txt"), shared).expect("dup2");
        fs::write(root.join("合同.txt"), "工程招投标合同审批单").expect("c");

        let db_str = db.to_string_lossy().into_owned();
        let root_str = root.to_string_lossy().into_owned();

        // 1) scan --json
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(
                &["scan", "--roots", &root_str, "--json"],
                &mut out,
                &mut err
            ),
            0
        );
        let scan_val: Value = serde_json::from_slice(&out).expect("scan json");
        assert_eq!(scan_val["files"], 4);

        // 2) index --json
        out.clear();
        err.clear();
        assert_eq!(
            run(
                &["index", "--db", &db_str, "--roots", &root_str, "--json"],
                &mut out,
                &mut err
            ),
            0
        );

        // 3) search --json --dedup -> exit 0, copies=3, freshness present
        out.clear();
        err.clear();
        let code_hit = run(
            &[
                "search",
                "--db",
                &db_str,
                "--json",
                "--dedup",
                "--max-tokens",
                "3000",
                "安全生产",
            ],
            &mut out,
            &mut err,
        );
        assert_eq!(code_hit, 0);
        let hit_val: Value = serde_json::from_slice(&out).expect("search json");
        assert_eq!(hit_val["total"], 3);
        assert_eq!(hit_val["returned"], 1);
        assert_eq!(hit_val["dedup_folded"], 2);
        assert_eq!(hit_val["hits"][0]["copies"], 3);
        assert!(hit_val["index_updated_at"].as_i64().unwrap_or(0) > 0);
        assert!(hit_val["stale_seconds"].as_u64().is_some());

        // 4) search zero hits -> exit 1 + actionable hint
        out.clear();
        err.clear();
        let code_zero = run(
            &[
                "search",
                "--db",
                &db_str,
                "--json",
                "不存在的超级长句子零命中测试",
            ],
            &mut out,
            &mut err,
        );
        assert_eq!(code_zero, 1);
        let zero_val: Value = serde_json::from_slice(&out).expect("zero json");
        assert_eq!(zero_val["total"], 0);
        assert!(zero_val["hint"].as_str().unwrap().contains("短词"));

        // 5) search syntax error -> exit 2 + structured JSON error on stderr
        out.clear();
        err.clear();
        let code_err = run(
            &["search", "--db", &db_str, "--json", "(unclosed"],
            &mut out,
            &mut err,
        );
        assert_eq!(code_err, 2);
        let err_val: Value = serde_json::from_slice(&err).expect("structured stderr json");
        assert_eq!(err_val["error"]["code"], "BAD_QUERY");
        assert!(err_val["error"]["hint"].as_str().is_some());

        // 6) search --queries-file (line-delimited) -> exit 0
        let qfile = db_dir.join("queries.txt");
        fs::write(&qfile, "# comment\n安全生产\n招投标\n不存在词\n").expect("qfile");
        let qfile_str = qfile.to_string_lossy().into_owned();
        out.clear();
        err.clear();
        let code_batch = run(
            &[
                "search",
                "--db",
                &db_str,
                "--queries-file",
                &qfile_str,
                "--dedup",
                "--json",
            ],
            &mut out,
            &mut err,
        );
        assert_eq!(code_batch, 0);
        let batch_val: Value = serde_json::from_slice(&out).expect("batch json");
        assert_eq!(batch_val["query_count"], 3);
        assert_eq!(batch_val["total_returned"], 2);

        // 7) direct --json -> exit 0 on hit, exit 1 on zero hits
        out.clear();
        err.clear();
        assert_eq!(
            run(
                &["direct", "--roots", &root_str, "--json", "招投标"],
                &mut out,
                &mut err
            ),
            0
        );
        let d_hit: Value = serde_json::from_slice(&out).expect("direct json");
        assert_eq!(d_hit["total"], 1);
        out.clear();
        err.clear();
        assert_eq!(
            run(
                &["direct", "--roots", &root_str, "--json", "完全不存在"],
                &mut out,
                &mut err
            ),
            1
        );

        // 8) reset --json
        out.clear();
        err.clear();
        assert_eq!(
            run(&["reset", "--db", &db_str, "--json"], &mut out, &mut err),
            0
        );
        let r_val: Value = serde_json::from_slice(&out).expect("reset json");
        assert_eq!(r_val["ok"], true);

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&db_dir);
    }

    fn make_tmp_dir_agent(label: &str) -> PathBuf {
        make_temp_dir(label)
    }
}
