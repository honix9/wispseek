//! Full-surface CLI & MCP stdio contract hardening suite (v295).
//!
//! Spawns the real compiled `wispseek` binary across every primary subcommand
//! (`index`, `status`, `search`, `search --queries-file`, `embed`, `optimize`, `doctor`,
//! `diag`, `backup`, `restore --remap`, `diff`, `direct`, `profile`, `reset`, and `mcp`)
//! verifying JSON schema validity, strict exit codes (`0=hit/ok`, `1=zero-hit`, `2=error`),
//! natural-language date filters, `did_you_mean` recovery, and malformed JSON-RPC resilience.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

struct TempDirGuard(PathBuf);
impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let p =
            std::env::temp_dir().join(format!("wispseek_{tag}_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&p).expect("create temp dir");
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_cli(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_wispseek"))
        .args(args)
        .output()
        .expect("spawn wispseek CLI");
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    (code, stdout, stderr)
}

#[test]
fn cli_full_surface_subcommands_json_and_exit_codes_hold() {
    let tmp = TempDirGuard::new("cli_surface_v295");
    let docs = tmp.path().join("docs");
    let remapped_docs = tmp.path().join("docs_migrated");
    fs::create_dir_all(&docs).expect("mkdir docs");
    fs::create_dir_all(&remapped_docs).expect("mkdir docs_migrated");

    let f_v1 = docs.join("采购制度_v1.md");
    let f_v2 = docs.join("采购制度_v2.md");
    let f_safety = docs.join("安全生产演练纪要.txt");
    fs::write(
        &f_v1,
        "# 采购制度 v1\n招标限额：50万元。\n审批部门：财务部。",
    )
    .expect("write v1");
    fs::write(
        &f_v2,
        "# 采购制度 v2\n招标限额：100万元。\n审批部门：纪检与财务联审。",
    )
    .expect("write v2");
    fs::write(
        &f_safety,
        "2026年度港区安全生产应急演练总结报告\n本次演练验证了消防与防汛联动机制。",
    )
    .expect("write safety");
    // Mirror files in remapped_docs so restore --remap can verify immediate snippet hydration
    for name in ["采购制度_v1.md", "采购制度_v2.md", "安全生产演练纪要.txt"] {
        fs::copy(docs.join(name), remapped_docs.join(name)).expect("copy to remapped");
    }

    let db = tmp.path().join("main.db");
    let db_s = db.to_string_lossy().into_owned();
    let docs_s = docs.to_string_lossy().into_owned();

    // 1. index --json -> exit 0
    let (code, out, err) = run_cli(&["index", "--db", &db_s, "--root", &docs_s, "--json"]);
    assert_eq!(code, 0, "index failed: {err}");
    let v: Value = serde_json::from_str(&out).expect("index json");
    assert_eq!(v["stats"]["indexed"].as_u64(), Some(3));

    // 2. status --json -> exit 0
    let (code, out, err) = run_cli(&["status", "--db", &db_s, "--json"]);
    assert_eq!(code, 0, "status failed: {err}");
    let v: Value = serde_json::from_str(&out).expect("status json");
    assert_eq!(v["indexed"].as_u64(), Some(3));

    // 3a. search --json with hit -> exit 0
    let (code, out, err) = run_cli(&["search", "--db", &db_s, "--json", "安全生产"]);
    assert_eq!(code, 0, "search hit failed: {err}");
    let v: Value = serde_json::from_str(&out).expect("search json");
    assert!(v["total"].as_u64().unwrap_or(0) >= 1);

    // 3b. search --json with natural-language date filter -> exit 0
    let (code, out, err) = run_cli(&["search", "--db", &db_s, "--json", "最近7天 安全生产"]);
    assert_eq!(code, 0, "natural date search failed: {err}");
    let v: Value = serde_json::from_str(&out).expect("natural date json");
    assert!(v["total"].as_u64().unwrap_or(0) >= 1);

    // 3c. search --json with zero-hit typo -> exit 1 + did_you_mean + hint
    let (code, out, err) = run_cli(&["search", "--db", &db_s, "--json", "采购制变"]);
    assert_eq!(code, 1, "zero-hit search must return exit 1, stderr={err}");
    let v: Value = serde_json::from_str(&out).expect("zero-hit json");
    assert_eq!(v["total"].as_u64(), Some(0));
    assert!(v["hint"].as_str().is_some());
    assert_eq!(v["did_you_mean"].as_str(), Some("采购制度"));

    // 3d. search --json with syntax error -> exit 2 + structured JSON error
    let (code, _out, err) = run_cli(&["search", "--db", &db_s, "--json", "\"unclosed"]);
    assert_eq!(code, 2, "syntax error must return exit 2");
    let ev: Value = serde_json::from_str(err.trim()).expect("structured error json on stderr");
    assert!(ev["error"]["code"].as_str().is_some());
    assert!(ev["error"]["hint"].as_str().is_some());

    // 4. search --queries-file -> exit 0
    let qfile = tmp.path().join("queries.txt");
    fs::write(&qfile, "安全生产\n采购制度\n").expect("write qfile");
    let qfile_s = qfile.to_string_lossy().into_owned();
    let (code, out, err) = run_cli(&[
        "search",
        "--db",
        &db_s,
        "--queries-file",
        &qfile_s,
        "--json",
    ]);
    assert_eq!(code, 0, "queries-file failed: {err}");
    let v: Value = serde_json::from_str(&out).expect("batch json");
    assert_eq!(v["query_count"].as_u64(), Some(2));

    // 5. embed --builtin --json -> exit 0
    let (code, out, err) = run_cli(&[
        "embed",
        "--db",
        &db_s,
        "--builtin",
        "--model",
        "builtin:zh-office-v1",
        "--json",
    ]);
    assert_eq!(code, 0, "embed failed: {err}");
    let v: Value = serde_json::from_str(&out).expect("embed json");
    assert_eq!(v["embedded"].as_u64(), Some(3));

    // 6. optimize --json -> exit 0
    let (code, out, err) = run_cli(&["optimize", "--db", &db_s, "--json"]);
    assert_eq!(code, 0, "optimize failed: {err}");
    let v: Value = serde_json::from_str(&out).expect("optimize json");
    assert!(v["after_bytes"].as_u64().unwrap_or(0) > 0);

    // 7. doctor --json -> exit 0 + integrity == "ok"
    let (code, out, err) = run_cli(&["doctor", "--db", &db_s, "--json"]);
    assert_eq!(code, 0, "doctor failed: {err}");
    let v: Value = serde_json::from_str(&out).expect("doctor json");
    assert_eq!(v["db"]["integrity"].as_str(), Some("ok"));

    // 8. diag --json -> exit 0 + zip created
    let diag_zip = tmp.path().join("diag.zip");
    let diag_s = diag_zip.to_string_lossy().into_owned();
    let (code, out, err) = run_cli(&["diag", "--db", &db_s, "--out", &diag_s, "--json"]);
    assert_eq!(code, 0, "diag failed: {err}");
    assert!(diag_zip.is_file());
    let v: Value = serde_json::from_str(&out).expect("diag json");
    assert!(v["bundle_bytes"].as_u64().unwrap_or(0) > 0);

    // 9. backup + restore --remap -> immediate search works with zero rebuild
    let bak_zip = tmp.path().join("backup.zip");
    let bak_s = bak_zip.to_string_lossy().into_owned();
    let (code, _out, err) = run_cli(&["backup", "--db", &db_s, "--out", &bak_s, "--json"]);
    assert_eq!(code, 0, "backup failed: {err}");

    let restored_db = tmp.path().join("restored.db");
    let restored_s = restored_db.to_string_lossy().into_owned();
    let remap_arg = format!("{docs_s}={}", remapped_docs.to_string_lossy());
    let (code, _out, err) = run_cli(&[
        "restore",
        "--from",
        &bak_s,
        "--db",
        &restored_s,
        "--remap",
        &remap_arg,
        "--json",
    ]);
    assert_eq!(code, 0, "restore failed: {err}");
    let (code, out, err) = run_cli(&["search", "--db", &restored_s, "--json", "安全生产"]);
    assert_eq!(code, 0, "search restored db failed: {err}");
    let v: Value = serde_json::from_str(&out).expect("restored search json");
    let hit_path = v["hits"][0]["path"].as_str().unwrap_or("");
    assert!(
        hit_path.contains("docs_migrated"),
        "restored path should be remapped: {hit_path}"
    );

    // 10. diff --json -> exit 0
    let v1_s = f_v1.to_string_lossy().into_owned();
    let v2_s = f_v2.to_string_lossy().into_owned();
    let (code, out, err) = run_cli(&["diff", &v1_s, &v2_s, "--json"]);
    assert_eq!(code, 0, "diff failed: {err}");
    let v: Value = serde_json::from_str(&out).expect("diff json");
    assert!(
        v["stats"]["changed_lines"].as_u64().unwrap_or(0) > 0
            || v["stats"]["added_lines"].as_u64().unwrap_or(0) > 0
    );

    // 11. direct --json -> hit exit 0, miss exit 1
    let (code, out, err) = run_cli(&["direct", "--root", &docs_s, "消防", "--json"]);
    assert_eq!(code, 0, "direct hit failed: {err}");
    let v: Value = serde_json::from_str(&out).expect("direct json");
    assert!(
        v["total"].as_u64().unwrap_or(0) >= 1
            || v["hits"].as_array().is_some_and(|a| !a.is_empty())
    );
    let (code, _, _) = run_cli(&[
        "direct",
        "--root",
        &docs_s,
        "绝对不存在的词XYZ999",
        "--json",
    ]);
    assert_eq!(code, 1, "direct miss must exit 1");

    // 12. profile list --json -> exit 0
    let prof_dir = tmp.path().join("profiles_root");
    let prof_s = prof_dir.to_string_lossy().into_owned();
    let (code, out, err) = run_cli(&["profile", "list", "--data-dir", &prof_s, "--json"]);
    assert_eq!(code, 0, "profile list failed: {err}");
    let v: Value = serde_json::from_str(&out).expect("profile json");
    assert!(v["profiles"].is_array());

    // 13. reset --json -> exit 0 and 0 indexed files afterwards
    let (code, _out, err) = run_cli(&["reset", "--db", &db_s, "--json"]);
    assert_eq!(code, 0, "reset failed: {err}");
    let (code, out, _) = run_cli(&["status", "--db", &db_s, "--json"]);
    assert_eq!(code, 0);
    let v: Value = serde_json::from_str(&out).expect("status after reset");
    assert_eq!(v["indexed"].as_u64(), Some(0));
}

#[test]
fn mcp_stdio_process_handles_all_tools_and_malformed_jsonrpc_gracefully() {
    let tmp = TempDirGuard::new("mcp_surface_v295");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).expect("mkdir docs");
    fs::write(
        docs.join("合规手册.md"),
        "国有企业合规管理体系建设指引与廉洁风险防控清单",
    )
    .expect("write doc");

    let db = tmp.path().join("mcp.db");
    let db_s = db.to_string_lossy().into_owned();
    let docs_s = docs.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["index", "--db", &db_s, "--root", &docs_s, "--json"]);
    assert_eq!(code, 0, "index failed: {err}");

    let mut child = Command::new(env!("CARGO_BIN_EXE_wispseek"))
        .args(["mcp", "--db", &db_s])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn wispseek mcp");

    let session_lines = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"wispseek_search","arguments":{"query":"合规管理"}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"wispseek_search","arguments":{"query":"合规管变"}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"wispseek_status","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"wispseek_recent","arguments":{"limit":5}}}"#,
        r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"wispseek_watch_changes","arguments":{"since_id":0,"limit":10}}}"#,
        r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"nonexistent_tool","arguments":{}}}"#,
        r#"{not valid json!!!"#,
        r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"wispseek_search","arguments":{"query":"廉洁风险"}}}"#,
    ];

    {
        let mut stdin = child.stdin.take().expect("mcp stdin");
        for line in &session_lines {
            writeln!(stdin, "{line}").expect("write jsonrpc line");
        }
    }

    let output = child.wait_with_output().expect("wait mcp child");
    assert!(
        output.status.success(),
        "mcp process exited non-zero: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let responses: Vec<Value> = stdout_str
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid jsonrpc response line"))
        .collect();

    assert_eq!(
        responses.len(),
        session_lines.len(),
        "every JSON-RPC request (including malformed JSON) must yield a response: {stdout_str}"
    );
    // id=1 initialize
    assert!(responses[0]["result"]["serverInfo"]["name"].is_string());
    // id=2 tools/list exposes at least 6 tools
    assert!(
        responses[1]["result"]["tools"]
            .as_array()
            .map_or(0, Vec::len)
            >= 6
    );
    // id=3 search hit
    let hit_payload: Value = serde_json::from_str(
        responses[2]["result"]["content"][0]["text"]
            .as_str()
            .expect("search text"),
    )
    .expect("parse search payload");
    assert_eq!(hit_payload["total"].as_u64(), Some(1));
    // id=4 zero-hit typo -> did_you_mean
    let typo_payload: Value = serde_json::from_str(
        responses[3]["result"]["content"][0]["text"]
            .as_str()
            .expect("typo text"),
    )
    .expect("parse typo payload");
    assert_eq!(typo_payload["total"].as_u64(), Some(0));
    assert_eq!(typo_payload["did_you_mean"].as_str(), Some("合规管理"));
    // id=8 unknown tool returns error (or isError=true)
    assert!(
        responses[7]["error"].is_object()
            || responses[7]["result"]["isError"].as_bool() == Some(true)
    );
    // Malformed JSON yields -32700 parse error without killing session
    assert_eq!(responses[8]["error"]["code"].as_i64(), Some(-32700));
    // id=9 subsequent search still succeeds cleanly!
    let after_err: Value = serde_json::from_str(
        responses[9]["result"]["content"][0]["text"]
            .as_str()
            .expect("post-error search text"),
    )
    .expect("parse post-error search");
    assert_eq!(after_err["total"].as_u64(), Some(1));
}
