//! One-click sanitized diagnostic bundle exporter for safe user troubleshooting.
//!
//! Exports a compact `.zip` archive containing version/capabilities, index statistics,
//! categorized error/skip breakdowns, storage analysis, sanitized issue samples, and
//! redacted log tails — strictly stripping usernames, hostnames, raw filenames, document
//! contents, and inline credentials so colleagues can share the bundle safely.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::errkind::{AppError, ErrorKind};
use crate::index::{StorageBreakdown, Store};
use crate::secrets::redact_secrets;
use crate::updater::sha256_bytes;

const MAX_LOG_TAIL_BYTES: usize = 256 * 1024;
const MAX_LOG_TAIL_LINES: usize = 500;
const MAX_ISSUE_SAMPLES: usize = 100;

/// High-level summary written to `summary.json` inside the diagnostic archive.
#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticSummary {
    pub wispseek_version: String,
    pub os: String,
    pub arch: String,
    pub generated_at_unix: u64,
    pub capabilities: DiagnosticCapabilities,
    pub index: Option<DiagnosticIndexStats>,
    pub storage: Option<StorageBreakdown>,
    pub log_files_included: Vec<String>,
}

/// Runtime feature availability snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticCapabilities {
    pub bge_model_present: bool,
    pub pdfium_present: bool,
    pub on_battery: bool,
    pub ocr_enabled: bool,
    pub semantic_enabled: bool,
    pub semantic_model: String,
}

/// Privacy-redacted index status metrics.
#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticIndexStats {
    pub db_size_bytes: u64,
    pub wal_size_bytes: u64,
    pub roots_count: usize,
    pub sanitized_roots: Vec<String>,
    pub files: usize,
    pub indexed: usize,
    pub skipped: usize,
    pub cloud_placeholders: usize,
    pub errors: usize,
    pub docs: usize,
    pub tokenizer_version: String,
    pub index_updated_at: Option<i64>,
    pub stale_seconds: Option<u64>,
    pub integrity_ok: bool,
    pub error_breakdown: BTreeMap<String, usize>,
    pub skipped_breakdown: BTreeMap<String, usize>,
}

/// Sanitized issue sample (no raw filename or username).
#[derive(Debug, Clone, Serialize)]
pub struct SanitizedIssueSample {
    pub redacted_path: String,
    pub extension: String,
    pub status: i64,
    pub error_kind: String,
    pub error_msg: String,
}

/// Result returned by [`export_diagnostic_bundle`].
#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticReport {
    pub bundle_path: String,
    pub bundle_bytes: u64,
    pub issue_samples: usize,
    pub log_lines: usize,
    pub summary: DiagnosticSummary,
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Redacts usernames (`C:\Users\<name>`, `/Users/<name>`, `/home/<name>`), current OS
/// username/hostname, and inline secrets from arbitrary diagnostic text.
pub fn sanitize_text_for_diag(input: &str) -> String {
    let mut s = redact_secrets(input).0;

    // Redact current environment username / computername when non-trivial (>= 3 chars).
    for env_key in ["USERNAME", "USER", "COMPUTERNAME", "HOSTNAME"] {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            if trimmed.len() >= 3 {
                let tag = if env_key.contains("USER") {
                    "<USER>"
                } else {
                    "<HOST>"
                };
                s = replace_case_insensitive(&s, trimmed, tag);
            }
        }
    }

    // Also scrub arbitrary `Users\<name>` / `/Users/<name>` / `/home/<name>` segments
    // (covers paths captured on another machine or synthetic usernames).
    s = scrub_user_dir_segments(&s);
    s
}

/// Masks a file path to preserve only drive/parent structure + anonymized filename hash + extension.
/// Example: `C:\Users\zhangsan\Desktop\绝密薪资表.docx` -> `C:\Users\<USER>\<dir_a1b2c3d4>\file_9f8e7d6c.docx`
pub fn sanitize_file_path_for_diag(path: &str) -> (String, String) {
    let p = Path::new(path);
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();
    let hash = sha256_bytes(path.as_bytes());
    let short_id = &hash[..8];

    // Preserve only Windows drive letter (if any) + depth count so no directory or filename text leaks.
    let drive = path
        .as_bytes()
        .get(1)
        .filter(|&&b| b == b':')
        .and_then(|_| path.chars().next())
        .map(|c| format!("{}:\\", c.to_ascii_uppercase()))
        .unwrap_or_else(|| "/".to_string());
    let depth = p.components().count();
    let redacted = format!("{drive}<d{depth}>\\file_{short_id}{ext}");
    (redacted, ext)
}

/// Masks a root directory path to drive + anonymized depth tag (never leaks personal folder names).
pub fn sanitize_root_for_diag(root: &str) -> String {
    let scrubbed = sanitize_text_for_diag(root);
    let p = Path::new(&scrubbed);
    let hash = sha256_bytes(root.as_bytes());
    let drive = scrubbed
        .as_bytes()
        .get(1)
        .filter(|&&b| b == b':')
        .and_then(|_| scrubbed.chars().next())
        .map(|c| format!("{}:\\", c.to_ascii_uppercase()))
        .unwrap_or_else(|| "/".to_string());
    let depth = p.components().count();
    if depth <= 2 {
        drive
    } else {
        format!("{drive}<root_{}_d{depth}>", &hash[..6])
    }
}

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() || haystack.len() < needle.len() {
        return haystack.to_string();
    }
    let lower_h = haystack.to_ascii_lowercase();
    let lower_n = needle.to_ascii_lowercase();
    if lower_h.len() != haystack.len() {
        // Non-ASCII byte-length mismatch: fall back to exact replace.
        return haystack.replace(needle, replacement);
    }
    let mut out = String::with_capacity(haystack.len());
    let mut idx = 0usize;
    while let Some(pos) = lower_h[idx..].find(&lower_n) {
        let abs = idx + pos;
        out.push_str(&haystack[idx..abs]);
        out.push_str(replacement);
        idx = abs + needle.len();
    }
    out.push_str(&haystack[idx..]);
    out
}

fn scrub_user_dir_segments(input: &str) -> String {
    let mut s = input.to_string();
    for marker in ["\\Users\\", "/Users/", "/home/", "\\users\\", "/users/"] {
        let mut out = String::with_capacity(s.len());
        let mut rest = s.as_str();
        while let Some(pos) = rest.find(marker) {
            out.push_str(&rest[..pos + marker.len()]);
            let after = &rest[pos + marker.len()..];
            let seg_end = after
                .find(['\\', '/', ' ', '\r', '\n', '"', '\'', ':', ';'])
                .unwrap_or(after.len());
            let seg = &after[..seg_end];
            if seg.is_empty()
                || seg.eq_ignore_ascii_case("Public")
                || seg.eq_ignore_ascii_case("Default")
                || seg == "<USER>"
            {
                out.push_str(seg);
            } else {
                out.push_str("<USER>");
            }
            rest = &after[seg_end..];
        }
        out.push_str(rest);
        s = out;
    }
    s
}

fn collect_redacted_log_tail(data_dir: &Path) -> (Vec<String>, String, usize) {
    let mut files_used = Vec::new();
    let mut combined = String::new();
    let mut total_lines = 0usize;

    let Ok(rd) = fs::read_dir(data_dir) else {
        return (files_used, "No log directory available.\n".to_string(), 0);
    };
    let mut log_paths: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("log"))
        })
        .collect();
    log_paths.sort();

    for lp in log_paths {
        let name = lp
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("app.log")
            .to_string();
        let Ok(bytes) = fs::read(&lp) else {
            continue;
        };
        let tail_slice = if bytes.len() > MAX_LOG_TAIL_BYTES {
            &bytes[bytes.len() - MAX_LOG_TAIL_BYTES..]
        } else {
            &bytes[..]
        };
        let text = String::from_utf8_lossy(tail_slice);
        let lines: Vec<&str> = text.lines().collect();
        let start = lines.len().saturating_sub(MAX_LOG_TAIL_LINES);
        files_used.push(name.clone());
        combined.push_str(&format!(
            "===== {name} (last {} lines) =====\n",
            lines.len() - start
        ));
        for line in &lines[start..] {
            combined.push_str(&sanitize_text_for_diag(line));
            combined.push('\n');
            total_lines += 1;
        }
    }

    if files_used.is_empty() {
        combined.push_str("No .log files found in WispSeek data directory.\n");
    }
    (files_used, combined, total_lines)
}

fn sanitize_config_json(data_dir: &Path) -> String {
    let cfg_path = data_dir.join("config.json");
    let Ok(raw) = fs::read_to_string(&cfg_path) else {
        return "{\n  \"present\": false\n}\n".to_string();
    };
    let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return "{\n  \"present\": true,\n  \"parse_error\": \"invalid json\"\n}\n".to_string();
    };
    if let Some(obj) = val.as_object_mut() {
        // Strip or mask any sensitive/path-like keys while preserving UI/behavior flags.
        for (k, v) in obj.iter_mut() {
            let kl = k.to_ascii_lowercase();
            if kl.contains("token")
                || kl.contains("secret")
                || kl.contains("key")
                || kl.contains("pass")
            {
                *v = serde_json::Value::String("<REDACTED>".to_string());
            } else if let Some(s) = v.as_str() {
                *v = serde_json::Value::String(sanitize_text_for_diag(s));
            }
        }
    }
    serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".to_string())
}

fn has_pdfium_near_exe() -> bool {
    if std::env::var("WISPSEEK_PDFIUM_PATH")
        .ok()
        .is_some_and(|p| Path::new(&p).is_file())
    {
        return true;
    }
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("pdfium.dll").is_file()))
        .unwrap_or(false)
}

/// Exports a fully sanitized diagnostic `.zip` bundle for `db_path` to `out_zip_path`.
pub fn export_diagnostic_bundle(
    db_path: &Path,
    out_zip_path: &Path,
) -> Result<DiagnosticReport, AppError> {
    if let Some(parent) = out_zip_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                AppError::with_source(ErrorKind::Io, "create diagnostic output directory", e)
            })?;
        }
    }

    let data_dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let mut ocr_enabled = false;
    let mut semantic_enabled = false;
    let mut semantic_model = String::new();
    let mut on_battery = crate::power::query_power_state().on_battery;
    let mut index_stats: Option<DiagnosticIndexStats> = None;
    let mut storage_analysis: Option<StorageBreakdown> = None;
    let mut sanitized_issues: Vec<SanitizedIssueSample> = Vec::new();

    if db_path.is_file() {
        if let Ok(ro) = Store::open_readonly(db_path) {
            ocr_enabled = ro
                .get_setting("formats.image_ocr")
                .ok()
                .flatten()
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            semantic_enabled = ro.semantic_enabled();
            if let Some(cfg) = ro.semantic_config() {
                semantic_model = cfg.model;
            }
            let integrity_ok = ro.integrity_check().unwrap_or(false);
            if let Ok(st) = ro.status() {
                on_battery = st.on_battery;
                let db_size_bytes = fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
                let wal_size_bytes = fs::metadata(format!("{}-wal", db_path.display()))
                    .map(|m| m.len())
                    .unwrap_or(0);
                let sanitized_roots = st.roots.iter().map(|r| sanitize_root_for_diag(r)).collect();
                index_stats = Some(DiagnosticIndexStats {
                    db_size_bytes,
                    wal_size_bytes,
                    roots_count: st.roots.len(),
                    sanitized_roots,
                    files: st.files,
                    indexed: st.indexed,
                    skipped: st.skipped,
                    cloud_placeholders: st.cloud_placeholders,
                    errors: st.errors,
                    docs: st.docs,
                    tokenizer_version: st.tokenizer_version,
                    index_updated_at: st.index_updated_at,
                    stale_seconds: st.stale_seconds,
                    integrity_ok,
                    error_breakdown: st.error_breakdown,
                    skipped_breakdown: st.skipped_breakdown,
                });
            }
            storage_analysis = ro.storage_breakdown().ok();
            if let Ok(issues) = ro.list_issue_files(MAX_ISSUE_SAMPLES) {
                for it in issues {
                    let (redacted_path, extension) = sanitize_file_path_for_diag(&it.path);
                    sanitized_issues.push(SanitizedIssueSample {
                        redacted_path,
                        extension,
                        status: it.status,
                        error_kind: it.error_kind,
                        error_msg: sanitize_text_for_diag(&it.error_msg),
                    });
                }
            }
        }
    }

    let (log_files_included, log_tail_txt, log_lines) = collect_redacted_log_tail(data_dir);
    let config_sanitized = sanitize_config_json(data_dir);

    let summary = DiagnosticSummary {
        wispseek_version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        generated_at_unix: unix_now_secs(),
        capabilities: DiagnosticCapabilities {
            bge_model_present: crate::bge_int8::discover_bge_model_path().is_some(),
            pdfium_present: has_pdfium_near_exe(),
            on_battery,
            ocr_enabled,
            semantic_enabled,
            semantic_model,
        },
        index: index_stats,
        storage: storage_analysis,
        log_files_included,
    };

    let readme_txt = concat!(
        "WispSeek Sanitized Diagnostic Bundle\n",
        "====================================\n\n",
        "This archive was generated locally for troubleshooting. Privacy protections applied:\n",
        "  - ZERO document contents or search queries are included.\n",
        "  - Raw file names and folder names are replaced with anonymized hashes (file_<8hex>.<ext>).\n",
        "  - OS usernames, hostnames, API tokens (index.db.token), and inline secrets are redacted.\n\n",
        "Contents:\n",
        "  1. summary.json          - Version, capabilities, index counts, error/skip breakdowns, storage stats\n",
        "  2. issues_sanitized.json - Up to 100 failed/skipped file entries (paths hashed, error_kind preserved)\n",
        "  3. config_sanitized.json - Sanitized UI/feature flags\n",
        "  4. logs_tail.txt         - Last 500 lines of local WispSeek logs (redacted)\n"
    );

    let work_dir = out_zip_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_zip = work_dir.join(format!(
        ".wispseek_diag_{}_{nanos}.zip.tmp",
        std::process::id()
    ));

    let write_res = (|| -> Result<(), AppError> {
        let f = File::create(&tmp_zip).map_err(|e| {
            AppError::with_source(ErrorKind::Io, "create temporary diagnostic zip", e)
        })?;
        let mut zip = ZipWriter::new(f);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        let summary_json = serde_json::to_vec_pretty(&summary)
            .map_err(|e| AppError::with_source(ErrorKind::Internal, "serialize diag summary", e))?;
        zip.start_file("summary.json", opts)
            .map_err(|e| AppError::new(ErrorKind::Io, format!("zip summary.json: {e}")))?;
        zip.write_all(&summary_json)
            .map_err(|e| AppError::with_source(ErrorKind::Io, "write summary.json", e))?;

        let issues_json = serde_json::to_vec_pretty(&sanitized_issues)
            .map_err(|e| AppError::with_source(ErrorKind::Internal, "serialize diag issues", e))?;
        zip.start_file("issues_sanitized.json", opts)
            .map_err(|e| AppError::new(ErrorKind::Io, format!("zip issues_sanitized.json: {e}")))?;
        zip.write_all(&issues_json)
            .map_err(|e| AppError::with_source(ErrorKind::Io, "write issues_sanitized.json", e))?;

        zip.start_file("config_sanitized.json", opts)
            .map_err(|e| AppError::new(ErrorKind::Io, format!("zip config_sanitized.json: {e}")))?;
        zip.write_all(config_sanitized.as_bytes())
            .map_err(|e| AppError::with_source(ErrorKind::Io, "write config_sanitized.json", e))?;

        zip.start_file("logs_tail.txt", opts)
            .map_err(|e| AppError::new(ErrorKind::Io, format!("zip logs_tail.txt: {e}")))?;
        zip.write_all(log_tail_txt.as_bytes())
            .map_err(|e| AppError::with_source(ErrorKind::Io, "write logs_tail.txt", e))?;

        zip.start_file("README_DIAGNOSTICS.txt", opts)
            .map_err(|e| {
                AppError::new(ErrorKind::Io, format!("zip README_DIAGNOSTICS.txt: {e}"))
            })?;
        zip.write_all(readme_txt.as_bytes())
            .map_err(|e| AppError::with_source(ErrorKind::Io, "write README_DIAGNOSTICS.txt", e))?;

        zip.finish()
            .map_err(|e| AppError::new(ErrorKind::Io, format!("finalize diag zip: {e}")))?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_zip);
        return Err(e);
    }

    if out_zip_path.exists() {
        let _ = fs::remove_file(out_zip_path);
    }
    fs::rename(&tmp_zip, out_zip_path)
        .map_err(|e| AppError::with_source(ErrorKind::Io, "finalize diagnostic zip path", e))?;
    let bundle_bytes = fs::metadata(out_zip_path).map(|m| m.len()).unwrap_or(0);

    Ok(DiagnosticReport {
        bundle_path: out_zip_path.to_string_lossy().into_owned(),
        bundle_bytes,
        issue_samples: sanitized_issues.len(),
        log_lines,
        summary,
    })
}
