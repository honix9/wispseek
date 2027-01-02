//! P2.6 Parse Failure Governance regression tests:
//! - Recoverable disguised Office formats (`.docx` renamed to `.doc`, HTML-table `.xls`,
//!   RTF saved as `.doc`, CSV saved as `.xls`) are now extracted and searchable.
//! - Office `~$` lock files, 0-byte empty Office/PDF files, and Inno Setup `unins000.msg`
//!   are cleanly classified under `skipped_breakdown` (`lock_file`, `empty_file`, `unsupported`)
//!   instead of polluting `errors`.
//! - Genuine corrupted files and encrypted OOXML/OLE2 containers are classified distinctly
//!   under `error_breakdown` (`parse` vs `encrypted`) and exposed in both `Store::status()`
//!   and MCP `wispseek_index_status` / `wispseek_issue_files` (with `error_kind` filter).

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

use wispseek::index::Store;
use wispseek::mcp::serve_stdio;

fn unique_tmp(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "wispseek-v185-{tag}-{}-{nanos}",
        std::process::id()
    ))
}

fn write_minimal_docx(path: &Path, text: &str) {
    let file = File::create(path).expect("create zip");
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default();
    zip.start_file("word/document.xml", opts)
        .expect("start xml");
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:body>
</w:document>"#
    );
    zip.write_all(xml.as_bytes()).expect("write xml");
    zip.finish().expect("finish zip");
}

fn write_encrypted_ole2_ooxml(path: &Path) {
    let mut comp = cfb::create(path).expect("create cfb");
    {
        let mut s = comp.create_stream("/EncryptionInfo").expect("enc info");
        s.write_all(b"\x04\x00\x04\x00dummy-encryption-header")
            .expect("write info");
    }
    {
        let mut s = comp.create_stream("/EncryptedPackage").expect("enc pkg");
        s.write_all(b"ciphertext-bytes").expect("write pkg");
    }
    comp.flush().expect("flush cfb");
}

#[test]
fn disguised_office_files_recover_and_failure_breakdown_is_exposed_via_status_and_mcp() {
    let root = unique_tmp("governance");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir corpus");

    // 1. Disguised Office files that previously failed with `parse` errors:
    //    (a) OOXML `.docx` renamed with `.DOC` extension (real-world WeChat/OA bug)
    write_minimal_docx(
        &corpus.join("renamed_ooxml.DOC"),
        "丹东港集装箱泊位改造专项核查纪要_zip_as_doc_token",
    );
    //    (b) ERP/OA HTML table exported as `.xls`
    fs::write(
        corpus.join("erp_export.xls"),
        "<html><head><meta charset=\"utf-8\"></head><body><table><tr><th>部门</th><th>金额</th></tr><tr><td>港口财务部</td><td>html_xls_recovery_2027</td></tr></table></body></html>",
    )
    .expect("write html xls");
    //    (c) RTF saved as `.doc`
    fs::write(
        corpus.join("oa_notice.doc"),
        r"{\rtf1\ansi\ansicpg936\deff0 rtf_disguised_doc_token_8899}",
    )
    .expect("write rtf doc");
    //    (d) Plain CSV saved as `.xls`
    fs::write(
        corpus.join("plain_export.xls"),
        "编号,事项,备注\n101,csv_as_xls_recovery_token,已完成\n",
    )
    .expect("write csv xls");

    // 2. Non-error housekeeping files (must be skipped, NOT counted as parse errors):
    //    (a) Office temporary owner lock file `~$...docx`
    fs::write(
        corpus.join("~$正在编辑的合同.docx"),
        b"\x09Administrator\x00\x00\x00",
    )
    .expect("write lock file");
    //    (b) 0-byte empty Office & PDF files
    fs::write(corpus.join("zero_empty.docx"), b"").expect("write empty docx");
    fs::write(corpus.join("zero_empty.pdf"), b"").expect("write empty pdf");
    //    (c) Inno Setup uninstaller `.msg` file (not Outlook MSG)
    fs::write(
        corpus.join("unins000.msg"),
        b"Inno Setup Messages (6.0.0)\x00\x01\x02binarydata",
    )
    .expect("write inno msg");

    // 3. Genuine categorized failures (`status = 2`):
    //    (a) Password-encrypted OOXML (OLE2 `EncryptedPackage`) -> `encrypted`
    write_encrypted_ole2_ooxml(&corpus.join("secret_budget.xlsx"));
    //    (b) Genuinely corrupted PDF -> `parse`
    fs::write(
        corpus.join("broken_scan.pdf"),
        b"%PDF-1.7\n1 0 obj << /Length 999999 >> stream\n\x00\xffcorrupt",
    )
    .expect("write corrupt pdf");

    let db = root.join("index.db");
    let mut store = Store::open(&db).expect("open db");
    store.set_worker_exe(PathBuf::from(env!("CARGO_BIN_EXE_wispseek")));
    store.add_root(&corpus).expect("add root");

    let stats = store.scan().expect("scan");
    assert_eq!(
        stats.indexed, 4,
        "all 4 disguised Office files must now index cleanly: {stats:?}"
    );
    assert_eq!(
        stats.errors, 2,
        "only the encrypted xlsx + corrupt pdf should be errors: {stats:?}"
    );
    assert_eq!(
        stats.skipped, 4,
        "lock file + 2 empty files + Inno Setup msg should be skipped: {stats:?}"
    );

    // All 4 recovered disguised documents must be searchable!
    for token in [
        "zip_as_doc_token",
        "html_xls_recovery_2027",
        "rtf_disguised_doc_token_8899",
        "csv_as_xls_recovery_token",
    ] {
        let res = store.search(token, 5, 0).expect("search recovered doc");
        assert_eq!(
            res.total, 1,
            "recovered disguised Office token '{token}' should be searchable"
        );
    }

    // Status exposes exact categorized breakdowns
    let status = store.status().expect("status");
    assert_eq!(status.errors, 2);
    assert_eq!(status.error_breakdown.get("encrypted").copied(), Some(1));
    assert_eq!(status.error_breakdown.get("parse").copied(), Some(1));
    assert_eq!(status.skipped_breakdown.get("lock_file").copied(), Some(1));
    assert_eq!(status.skipped_breakdown.get("empty_file").copied(), Some(2));
    assert_eq!(
        status.skipped_breakdown.get("unsupported").copied(),
        Some(1)
    );

    // MCP `wispseek_index_status` & `wispseek_issue_files` (with and without `error_kind` filter)
    let input = format!(
        "{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"wispseek_index_status","arguments":{}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"wispseek_issue_files","arguments":{"limit":50}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"wispseek_issue_files","arguments":{"limit":50,"error_kind":"encrypted"}}}),
    );
    let mut out = Vec::new();
    serve_stdio(&store, io::Cursor::new(input.as_bytes()), &mut out).expect("serve mcp");
    let lines: Vec<Value> = String::from_utf8(out)
        .expect("utf8")
        .lines()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect();
    assert_eq!(lines.len(), 3);

    let mcp_status: Value =
        serde_json::from_str(lines[0]["result"]["content"][0]["text"].as_str().unwrap())
            .expect("status json");
    assert_eq!(mcp_status["error_breakdown"]["encrypted"], 1);
    assert_eq!(mcp_status["error_breakdown"]["parse"], 1);
    assert_eq!(mcp_status["skipped_breakdown"]["empty_file"], 2);
    assert_eq!(mcp_status["skipped_breakdown"]["lock_file"], 1);

    let mcp_all_issues: Value =
        serde_json::from_str(lines[1]["result"]["content"][0]["text"].as_str().unwrap())
            .expect("all issues json");
    assert_eq!(mcp_all_issues["total_errors"], 2);
    assert_eq!(mcp_all_issues["total_skipped"], 4);
    assert_eq!(mcp_all_issues["error_breakdown"]["encrypted"], 1);
    assert_eq!(mcp_all_issues["count"], 6);

    let mcp_enc_issues: Value =
        serde_json::from_str(lines[2]["result"]["content"][0]["text"].as_str().unwrap())
            .expect("enc issues json");
    assert_eq!(mcp_enc_issues["filter_error_kind"], "encrypted");
    assert_eq!(mcp_enc_issues["count"], 1);
    assert!(mcp_enc_issues["items"][0]["path"]
        .as_str()
        .unwrap()
        .ends_with("secret_budget.xlsx"));

    drop(store);
    let _ = fs::remove_dir_all(&root);
}
