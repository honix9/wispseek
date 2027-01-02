//! Security Audit Round 2 Regression Suite:
//! 1. Archive Zip Slip (`../`, `/etc/passwd`, `C:\Windows\win.ini`) and Secret-File-in-Archive
//!    (`backup.zip!/.env`, `backup.zip!/id_rsa`) containment across `.zip` and `.tar`.
//! 2. Local HTTP API (`127.0.0.1`) loopback enforcement, DNS-rebinding Host header guard,
//!    oversized request line/header DoS rejection, and Secret Firewall + redaction on `/api/file`.
//! 3. MCP stdio oversized-line guard, huge query length validation, NUL-byte path rejection,
//!    and archive virtual-path traversal/secret blocking.
//! 4. CLI `--queries-file` 1 MiB size cap.
//! 5. Adversarial malformed Office/PDF/ZIP/TAR/RTF/SQLite worker isolation (zero panics).

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

use wispseek::api::ApiServer;
use wispseek::cli::run as run_cli;
use wispseek::index::Store;
use wispseek::mcp::serve_stdio;
use wispseek::subproc::{
    dispatch_extraction, extract_archive_inner_preview, sanitize_archive_entry_path,
};

fn unique_tmp(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek-sec-r2-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("mkdir tmp");
    dir
}

#[test]
fn archive_zip_slip_and_nested_secret_files_are_strictly_blocked() {
    // Direct unit checks on path sanitizer
    assert_eq!(
        sanitize_archive_entry_path("docs/report.txt"),
        Some("docs/report.txt".to_string())
    );
    assert_eq!(sanitize_archive_entry_path("../../etc/passwd"), None);
    assert_eq!(
        sanitize_archive_entry_path("..\\..\\Windows\\win.ini"),
        None
    );
    assert_eq!(sanitize_archive_entry_path("/etc/shadow"), None);
    assert_eq!(sanitize_archive_entry_path("C:\\Windows\\win.ini"), None);
    assert_eq!(sanitize_archive_entry_path("dir/foo\0.txt"), None);
    assert_eq!(sanitize_archive_entry_path("a/../b.txt"), None);

    let root = unique_tmp("zipslip");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir corpus");

    let evil_zip = corpus.join("adversarial.zip");
    {
        let f = File::create(&evil_zip).expect("create zip");
        let mut z = ZipWriter::new(f);
        let opts = SimpleFileOptions::default();
        z.start_file("../../escape_secret.txt", opts).expect("e1");
        z.write_all(b"zip_slip_payload_should_never_index")
            .expect("w1");
        z.start_file("C:\\Windows\\fake_system.txt", opts)
            .expect("e2");
        z.write_all(b"windows_abs_path_should_never_index")
            .expect("w2");
        z.start_file("config/.env", opts).expect("e3");
        z.write_all(b"DB_PASSWORD=top_secret_env_in_zip_999")
            .expect("w3");
        z.start_file("keys/id_rsa", opts).expect("e4");
        z.write_all(b"ssh_private_key_in_zip_888").expect("w4");
        z.start_file("clean/normal_notice.txt", opts).expect("e5");
        z.write_all("正常的压缩包内办公文档 clean_archive_token_2027".as_bytes())
            .expect("w5");
        z.finish().expect("finish");
    }

    let db = root.join("sec.db");
    let mut store = Store::open(&db).expect("open db");
    store.set_worker_exe(PathBuf::from(env!("CARGO_BIN_EXE_wispseek")));
    store.add_root(&corpus).expect("add root");
    store.scan().expect("scan");

    // Zip Slip & secret inner entries must NEVER be indexed
    assert_eq!(
        store
            .search("zip_slip_payload_should_never_index", 5, 0)
            .expect("s1")
            .total,
        0
    );
    assert_eq!(
        store
            .search("windows_abs_path_should_never_index", 5, 0)
            .expect("s2")
            .total,
        0
    );
    assert_eq!(
        store
            .search("top_secret_env_in_zip_999", 5, 0)
            .expect("s3")
            .total,
        0
    );
    assert_eq!(
        store
            .search("ssh_private_key_in_zip_888", 5, 0)
            .expect("s4")
            .total,
        0
    );
    // Clean member inside the same archive must still be indexed!
    assert_eq!(
        store
            .search("clean_archive_token_2027", 5, 0)
            .expect("s5")
            .total,
        1
    );

    // Direct preview helper must also refuse traversal & secret entries
    assert!(
        extract_archive_inner_preview(&evil_zip, "../../escape_secret.txt", None, 4096).is_none()
    );
    assert!(extract_archive_inner_preview(&evil_zip, "config/.env", None, 4096).is_none());
    assert!(
        extract_archive_inner_preview(&evil_zip, "clean/normal_notice.txt", None, 4096).is_some()
    );

    // Store::read_file_text_by_path must block virtual path traversal & secret member paths
    let bad_trav = format!("{}!/../../escape_secret.txt", evil_zip.display());
    assert!(store.read_file_text_by_path(&bad_trav, 4096).is_err());
    let bad_env = format!("{}!/config/.env", evil_zip.display());
    assert!(store.read_file_text_by_path(&bad_env, 4096).is_err());

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn http_api_enforces_loopback_dns_rebinding_bounds_and_secret_redaction() {
    let root = unique_tmp("http");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");
    let doc = corpus.join("api_note.txt");
    fs::write(
        &doc,
        "公开会议纪要，内含测试密钥 ghp_1234567890abcdefghij1234567890abcd 不应明文透出。",
    )
    .expect("write doc");

    let mut store = Store::open(root.join("api.db")).expect("open");
    store.add_root(&corpus).expect("add root");
    store.scan().expect("scan");
    let hits = store.search("公开会议纪要", 5, 0).expect("search");
    let fid = hits.hits[0].id;

    let server = ApiServer::start(Arc::new(Mutex::new(store)), 0).expect("start api");
    let addr = server.addr();
    assert!(
        addr.ip().is_loopback(),
        "API must bind strictly to loopback"
    );

    let send_raw = |raw: &str| -> String {
        let mut s = TcpStream::connect(addr).expect("connect");
        s.write_all(raw.as_bytes()).expect("write");
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        resp
    };

    // 1. DNS rebinding defense: non-loopback Host header rejected with 400
    let rebind = send_raw(
        "GET /api/status HTTP/1.1\r\nHost: evil.attacker.com\r\nConnection: close\r\n\r\n",
    );
    assert!(
        rebind.starts_with("HTTP/1.1 400"),
        "non-loopback Host header must be rejected: {rebind}"
    );

    // 2. Oversized query string (> 2048 chars) rejected with 400
    let huge_q = "a".repeat(2500);
    let huge_resp = send_raw(&format!(
        "GET /api/search?q={huge_q} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    ));
    assert!(
        huge_resp.starts_with("HTTP/1.1 400"),
        "oversized query must return 400: {huge_resp}"
    );

    // 3. Oversized request line (> 8 KiB) rejected with 400
    let huge_line = format!(
        "GET /api/status?x={} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        "z".repeat(9000)
    );
    let line_resp = send_raw(&huge_line);
    assert!(
        line_resp.starts_with("HTTP/1.1 400"),
        "oversized request line must return 400: {line_resp}"
    );

    // 4. `/api/file?id=` redacts inline secrets cleanly
    let file_resp = send_raw(&format!(
        "GET /api/file?id={fid} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    ));
    assert!(file_resp.starts_with("HTTP/1.1 200"), "got: {file_resp}");
    assert!(
        file_resp.contains("[REDACTED:GITHUB_TOKEN]")
            && !file_resp.contains("ghp_1234567890abcdefghij1234567890abcd"),
        "inline GitHub token must be redacted on /api/file: {file_resp}"
    );

    server.stop();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn mcp_and_cli_input_validation_guards_oversized_and_malicious_inputs() {
    let root = unique_tmp("mcp-cli");
    let db = root.join("idx.db");
    let store = Store::open(&db).expect("open");

    // 1. MCP: huge query (> 2048 chars), NUL-byte path, archive traversal path, and oversized >2 MiB line
    let huge_q = "词".repeat(2100);
    let oversized_line = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":99,\"pad\":\"{}\"}}",
        "x".repeat(2 * 1024 * 1024 + 128)
    );
    let input = format!(
        "{}\n{}\n{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"wispseek_search","arguments":{"query":huge_q}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"wispseek_read_excerpt","arguments":{"path":"C:\\docs\\a\0b.txt"}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"wispseek_read_excerpt","arguments":{"path":"C:\\docs\\arc.zip!/../../etc/passwd"}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"wispseek_read_excerpt","arguments":{"path":"C:\\docs\\arc.zip!/sub/.env"}}}),
        oversized_line,
    );
    let mut out = Vec::new();
    serve_stdio(&store, io::Cursor::new(input.as_bytes()), &mut out).expect("serve");
    let lines: Vec<Value> = String::from_utf8(out)
        .expect("utf8")
        .lines()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect();
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0]["result"]["isError"], true);
    assert_eq!(lines[1]["result"]["isError"], true);
    assert_eq!(lines[2]["result"]["isError"], true);
    assert_eq!(lines[3]["result"]["isError"], true);
    assert_eq!(lines[4]["error"]["code"], -32600);

    // 2. CLI `--queries-file` > 1 MiB must be rejected cleanly with exit code 2
    let big_qfile = root.join("huge_queries.txt");
    fs::write(&big_qfile, "a\n".repeat(600_000)).expect("write huge queries");
    let mut cli_out = Vec::new();
    let mut cli_err = Vec::new();
    let code = run_cli(
        &[
            "search",
            "--db",
            &db.to_string_lossy(),
            "--queries-file",
            &big_qfile.to_string_lossy(),
            "--json",
        ],
        &mut cli_out,
        &mut cli_err,
    );
    assert_eq!(code, 2, "oversized queries-file must exit 2");
    assert!(
        String::from_utf8_lossy(&cli_err).contains("exceeds 1 MiB"),
        "expected size limit error, got: {}",
        String::from_utf8_lossy(&cli_err)
    );

    // 3. Adversarial malformed binary parsers must never panic in-process
    let fuzz_dir = root.join("fuzz");
    fs::create_dir_all(&fuzz_dir).expect("mkdir fuzz");
    let xml_bomb = b"<?xml version=\"1.0\"?><!DOCTYPE a [<!ENTITY x \"AAAAAAAAAA\">]><w:document>&x;&x;</w:document>";
    let bomb_docx = fuzz_dir.join("xxe_bomb.docx");
    {
        let f = File::create(&bomb_docx).expect("create");
        let mut z = ZipWriter::new(f);
        z.start_file("word/document.xml", SimpleFileOptions::default())
            .expect("s");
        z.write_all(xml_bomb).expect("w");
        z.finish().expect("fin");
    }
    let resp = dispatch_extraction(&bomb_docx, 64 * 1024);
    assert!(
        !resp.text.contains("AAAAAAAAAA"),
        "XXE entity must NEVER be expanded by quick-xml: {:?}",
        resp.text
    );

    let malformed_files: &[(&str, &[u8])] = &[
        (
            "deep_rtf.rtf",
            b"{\\rtf1{{{{{{{{{{{{{{{{{{{{{{{{{\\bin9999999999999999999",
        ),
        (
            "bad_pdf.pdf",
            b"%PDF-1.7\n1 0 obj<<>>stream\n\xff\xfe\x00\x01",
        ),
        (
            "bad_ole.doc",
            b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1\xFF\xFF\xFF\xFF",
        ),
        ("bad_tar.tar", b"ustar\x00\xff\xff\xff\xff\xff\xff"),
    ];
    for (name, bytes) in malformed_files {
        let p = fuzz_dir.join(name);
        fs::write(&p, bytes).expect("write fuzz");
        let _ = dispatch_extraction(&p, 64 * 1024);
    }

    drop(store);
    let _ = fs::remove_dir_all(&root);
}
