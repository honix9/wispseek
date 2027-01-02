//! Round-4 Item 6: One-Click Sanitized Diagnostic Bundle Verification (Zero PII/Secret Leakage).

use std::fs::{self, File};
use std::io::Read;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use wispseek::cli::run as cli_run;
use wispseek::diag::export_diagnostic_bundle;
use wispseek::index::Store;
use zip::ZipArchive;

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek_r4_diag_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[test]
fn diagnostic_bundle_exports_stats_errors_logs_and_redacts_all_pii_and_secrets() {
    let tmp = make_temp_dir("sanitize");
    let data_dir = tmp.join("data");
    let corpus = tmp.join("corpus");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&corpus).unwrap();

    fs::write(
        corpus.join("常规工作通知.txt"),
        "这是一份正常入库的办公文档，正文不应出现在诊断包里 SECRET_BODY_CANARY_999",
    )
    .unwrap();

    let db = data_dir.join("index.db");
    {
        let mut store = Store::open(&db).expect("open");
        store.add_root(&corpus).expect("add root");
        store.scan().expect("scan");
    }

    // Plant a synthetic issue record containing a sensitive username & confidential Chinese filename
    // and an inline token in error_msg.
    {
        let conn = Connection::open(&db).expect("conn");
        conn.execute(
            "INSERT INTO files(path, mtime, size, ext_group, status, error_kind, error_msg) \
             VALUES(?1, 1700000000.0, 4096, 'office', 2, 'encrypted', ?2)",
            rusqlite::params![
                r"C:\Users\zhangsan_secret\Desktop\绝密薪资与人事档案.docx",
                r"failed reading C:\Users\zhangsan_secret\Desktop\key.txt with api_key=sk-1234567890abcdef1234567890abcdef"
            ],
        )
        .unwrap();
    }

    // Plant config.json with a sensitive key + local index.db.token + wispseek.log with secrets & user path.
    fs::write(
        data_dir.join("config.json"),
        r#"{"lang":"zh","theme":"light","api_token":"SUPER_SECRET_CONFIG_TOKEN_777"}"#,
    )
    .unwrap();
    fs::write(
        data_dir.join("index.db.token"),
        "LOCAL_LOOPBACK_TOKEN_MUST_NEVER_LEAK",
    )
    .unwrap();
    fs::write(
        data_dir.join("wispseek.log"),
        "2027-01-02 INFO startup ok\n\
         2027-01-02 WARN open C:\\Users\\zhangsan_secret\\Documents\\private.pdf failed\n\
         2027-01-02 ERROR bearer ghp_1234567890abcdefghijklmnopqrstuvwxyz12 rejected\n",
    )
    .unwrap();

    // 1) Export via library API
    let out_zip = tmp.join("WispSeek-Diagnostics.zip");
    let rep = export_diagnostic_bundle(&db, &out_zip).expect("export diag");
    assert!(rep.bundle_bytes > 0);
    assert_eq!(rep.issue_samples, 1);
    assert_eq!(rep.log_lines, 3);
    assert_eq!(rep.summary.wispseek_version, env!("CARGO_PKG_VERSION"));
    let idx = rep.summary.index.as_ref().expect("index stats");
    assert_eq!(idx.indexed, 1);
    assert_eq!(idx.errors, 1);
    assert_eq!(idx.error_breakdown.get("encrypted").copied(), Some(1));
    assert!(idx.integrity_ok);

    // 2) Inspect EVERY entry in the ZIP and verify ZERO PII / secret / document-body leakage!
    let f = File::open(&out_zip).expect("open diag zip");
    let mut zip = ZipArchive::new(f).expect("zip");
    let mut names = Vec::new();
    let mut all_text = String::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).expect("entry");
        names.push(entry.name().expect("entry name").into_owned());
        let mut buf = String::new();
        entry.read_to_string(&mut buf).expect("read entry");
        all_text.push_str(&buf);
        all_text.push('\n');
    }

    for expected in [
        "summary.json",
        "issues_sanitized.json",
        "config_sanitized.json",
        "logs_tail.txt",
        "README_DIAGNOSTICS.txt",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "Missing {expected} in diagnostic zip: {names:?}"
        );
    }

    for forbidden in [
        "zhangsan_secret",
        "绝密薪资与人事档案",
        "SECRET_BODY_CANARY_999",
        "SUPER_SECRET_CONFIG_TOKEN_777",
        "LOCAL_LOOPBACK_TOKEN_MUST_NEVER_LEAK",
        "sk-1234567890abcdef1234567890abcdef",
        "ghp_1234567890abcdefghijklmnopqrstuvwxyz12",
    ] {
        assert!(
            !all_text.contains(forbidden),
            "PRIVACY LEAK: diagnostic bundle must NOT contain '{forbidden}'!"
        );
    }

    // Confirm useful diagnostic context WAS preserved
    assert!(all_text.contains("encrypted"));
    assert!(all_text.contains(".docx"));
    assert!(all_text.contains("<USER>"));
    assert!(all_text.contains("startup ok"));

    // 3) CLI `wispseek diag --json` roundtrip
    let cli_zip = tmp.join("cli_diag.zip");
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = cli_run(
        &[
            "diag",
            "--db",
            &db.to_string_lossy(),
            "--out",
            &cli_zip.to_string_lossy(),
            "--json",
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(code, 0, "cli diag stderr={}", String::from_utf8_lossy(&err));
    assert!(cli_zip.is_file());

    let _ = fs::remove_dir_all(&tmp);
}
