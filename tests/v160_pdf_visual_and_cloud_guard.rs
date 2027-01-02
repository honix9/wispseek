//! Regression suite for v0.4.0:
//! 1) End-to-end cloud-only placeholder download protection across scan, snippet hydration,
//!    regex search, file text read, cross-format Diff, MCP (read_excerpt + dedup), and CLI direct.
//! 2) IndexStatus `cloud_placeholders` telemetry accuracy without breaking existing schema.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use serde_json::json;
#[cfg(windows)]
use std::path::Path;
#[cfg(windows)]
use std::time::Duration;
#[cfg(windows)]
use wispseek::cli::run as run_cli;
#[cfg(windows)]
use wispseek::diff::{diff_files, DiffOptions};
use wispseek::index::Store;
#[cfg(windows)]
use wispseek::index::{hydrate_hit_snippet, SnippetHydration};
#[cfg(windows)]
use wispseek::mcp::handle_jsonrpc_message;
use wispseek::scanner::{is_cloud_placeholder, is_cloud_placeholder_path};

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek-v160-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[cfg(windows)]
fn set_offline_attr(path: &Path, offline: bool) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileAttributesW, SetFileAttributesW, FILE_ATTRIBUTE_OFFLINE, INVALID_FILE_ATTRIBUTES,
    };
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let cur = GetFileAttributesW(wide.as_ptr());
        if cur == INVALID_FILE_ATTRIBUTES {
            return false;
        }
        let next = if offline {
            cur | FILE_ATTRIBUTE_OFFLINE
        } else {
            cur & !FILE_ATTRIBUTE_OFFLINE
        };
        SetFileAttributesW(wide.as_ptr(), next) != 0
    }
}

#[cfg(windows)]
#[test]
fn cloud_placeholder_files_are_protected_across_every_read_path() {
    let root = make_temp_dir("cloud-guard");
    let db_dir = make_temp_dir("cloud-guard-db");

    let normal_path = root.join("local_budget_report.txt");
    let cloud_path = root.join("cloud_budget_secret_file.txt");
    let cloud_dup_path = root.join("cloud_budget_secret_copy.txt");

    fs::write(&normal_path, "年度预算审批正式通知：本地已下载文档。").expect("write normal");
    let sentinel = "CLOUD_BODY_SENTINEL_NEVER_READ_99887766";
    fs::write(&cloud_path, sentinel).expect("write cloud 1");
    fs::write(&cloud_dup_path, sentinel).expect("write cloud 2");

    assert!(
        set_offline_attr(&cloud_path, true) && set_offline_attr(&cloud_dup_path, true),
        "failed to set FILE_ATTRIBUTE_OFFLINE on temp test files"
    );

    // 1. Metadata detection (including virtual archive member paths).
    assert!(!is_cloud_placeholder(&normal_path));
    assert!(is_cloud_placeholder(&cloud_path));
    assert!(is_cloud_placeholder_path(&PathBuf::from(format!(
        "{}!/nested.docx",
        cloud_path.display()
    ))));

    // 2. Scan indexes filename only, skips body, and tracks cloud_placeholders count.
    let mut store = Store::open(db_dir.join("idx.db")).expect("open db");
    store.add_root(&root).expect("add root");
    let stats = store.scan().expect("scan");
    assert_eq!(
        stats.indexed, 1,
        "only the local file should be body-indexed"
    );
    assert_eq!(
        stats.skipped, 2,
        "both cloud placeholders should be skipped"
    );

    let status = store.status().expect("status");
    assert_eq!(status.cloud_placeholders, 2);

    // Body sentinel must NEVER be indexed.
    let body_res = store.search(sentinel, 10, 0).expect("search sentinel");
    assert_eq!(body_res.total, 0, "cloud placeholder body must not be read");

    // Filename recall MUST still work.
    let name_res = store
        .search("cloud_budget_secret_file", 10, 0)
        .expect("search filename");
    assert_eq!(name_res.total, 1);
    assert_eq!(PathBuf::from(&name_res.hits[0].path), cloud_path);

    // 3. Snippet hydration must not read cloud body.
    let hyd = hydrate_hit_snippet(
        &cloud_path,
        &["cloud_budget_secret_file".to_string()],
        None,
        None,
        Duration::from_secs(5),
    );
    match hyd {
        SnippetHydration::FilenameOnly(s) => {
            assert!(s.contains("云端按需文件"), "unexpected snippet: {s}");
            assert!(!s.contains(sentinel));
        }
        other => panic!("expected FilenameOnly cloud guard, got {other:?}"),
    }

    // 4. Direct Store text reader must refuse cloud placeholder.
    let read_err = store
        .read_file_text_by_path(&cloud_path.to_string_lossy(), 64 * 1024)
        .expect_err("read_file_text_by_path must block cloud placeholder");
    assert!(
        read_err.to_string().contains("cloud_placeholder"),
        "unexpected error: {read_err}"
    );

    // 5. Regex search must never open cloud body, while still matching filename.
    let re_body = store
        .search("/CLOUD_BODY_SENTINEL_NEVER_READ/", 10, 0)
        .expect("regex body");
    assert_eq!(re_body.total, 0);
    let re_name = store
        .search("/cloud_budget_secret_file/", 10, 0)
        .expect("regex filename");
    assert_eq!(re_name.total, 1);
    assert!(re_name.hits[0].snippet.contains("云端按需文件"));

    // 6. Cross-format Diff must refuse cloud placeholder without reading body.
    let diff_err = diff_files(&cloud_path, &normal_path, None, DiffOptions::default())
        .expect_err("diff_files must block cloud placeholder");
    assert!(
        diff_err.contains("云端按需文件"),
        "unexpected diff error: {diff_err}"
    );

    // 7. MCP read_excerpt must return structured CLOUD_PLACEHOLDER error.
    let mcp_read_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "wispseek_read_excerpt",
            "arguments": { "path": cloud_path.to_string_lossy() }
        }
    });
    let mcp_read_resp = handle_jsonrpc_message(&store, &mcp_read_req).expect("mcp read response");
    assert_eq!(mcp_read_resp["result"]["isError"], true);
    let err_text = mcp_read_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        err_text.contains("CLOUD_PLACEHOLDER"),
        "expected CLOUD_PLACEHOLDER error code, got: {err_text}"
    );

    // 8. MCP search with dedup=true on two same-size cloud files must not hash-fold by reading disk.
    let mcp_search_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "wispseek_search",
            "arguments": { "query": "cloud_budget_secret", "dedup": true }
        }
    });
    let mcp_search_resp =
        handle_jsonrpc_message(&store, &mcp_search_req).expect("mcp search response");
    let search_text = mcp_search_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    let parsed: serde_json::Value = serde_json::from_str(search_text).expect("valid mcp json");
    assert_eq!(parsed["dedup_folded"], 0);
    assert_eq!(parsed["returned"], 2);

    // 9. CLI `direct` must skip cloud placeholders and report cloud_skipped=2.
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_cli(
        &[
            "direct",
            "--roots",
            &root.to_string_lossy(),
            "--json",
            sentinel,
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(code, 1, "direct search must find 0 hits for cloud sentinel");
    let direct_json: serde_json::Value = serde_json::from_slice(&out).expect("valid direct json");
    assert_eq!(direct_json["total"], 0);
    assert_eq!(direct_json["cloud_skipped"], 2);

    // Cleanup: clear OFFLINE attribute before removing temp files.
    let _ = set_offline_attr(&cloud_path, false);
    let _ = set_offline_attr(&cloud_dup_path, false);
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&db_dir);
}

#[test]
fn non_cloud_local_files_report_zero_cloud_placeholders() {
    let root = make_temp_dir("local-ok");
    let db_dir = make_temp_dir("local-ok-db");
    let f = root.join("ordinary.txt");
    fs::write(&f, "普通本地办公文档内容").expect("write");

    assert!(!is_cloud_placeholder(&f));
    assert!(!is_cloud_placeholder_path(&f));

    let mut store = Store::open(db_dir.join("idx.db")).expect("open");
    store.add_root(&root).expect("add root");
    store.scan().expect("scan");
    let st = store.status().expect("status");
    assert_eq!(st.indexed, 1);
    assert_eq!(st.cloud_placeholders, 0);

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&db_dir);
}
