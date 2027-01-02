//! Round-5 Item 6: LAN Shared Index Read-Only Prototype Security Gate Verification.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use wispseek::api::ApiServer;
use wispseek::index::Store;

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek_r5_lan_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn http_req(addr: SocketAddr, method: &str, path: &str, bearer: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect");
    let auth_hdr = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth_hdr}Connection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read");
    let status = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    let body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

#[test]
fn lan_readonly_prototype_enforces_token_auth_readonly_and_root_acl_isolation() {
    let tmp = make_temp_dir("acl");
    let shared_dir = tmp.join("shared_team_docs");
    let private_dir = tmp.join("host_private_docs");
    fs::create_dir_all(&shared_dir).unwrap();
    fs::create_dir_all(&private_dir).unwrap();

    fs::write(
        shared_dir.join("部门共享规范.txt"),
        "团队共享检索测试关键词 LAN_CANARY_TOKEN_OK",
    )
    .unwrap();
    fs::write(
        private_dir.join("宿主机私人日记.txt"),
        "团队共享检索测试关键词 HOST_PRIVATE_SECRET_999",
    )
    .unwrap();

    let db = tmp.join("index.db");
    let mut store = Store::open(&db).expect("open");
    store.add_root(&shared_dir).unwrap();
    store.add_root(&private_dir).unwrap();
    store.scan().unwrap();

    let private_id = store.search("HOST_PRIVATE_SECRET_999", 5, 0).unwrap().hits[0].id;
    let shared_id = store.search("LAN_CANARY_TOKEN_OK", 5, 0).unwrap().hits[0].id;

    let shared_store = Arc::new(Mutex::new(store));

    // 1) Weak token (<32 chars) and empty allowed_roots MUST be rejected!
    let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    assert!(ApiServer::start_lan_readonly(
        Arc::clone(&shared_store),
        bind,
        "too_short".to_string(),
        vec![shared_dir.clone()]
    )
    .is_err());
    let strong_token =
        "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90".to_string();
    assert!(ApiServer::start_lan_readonly(
        Arc::clone(&shared_store),
        bind,
        strong_token.clone(),
        vec![]
    )
    .is_err());

    // 2) Start strictly read-only LAN prototype scoped ONLY to `shared_dir`
    let server = ApiServer::start_lan_readonly(
        Arc::clone(&shared_store),
        bind,
        strong_token.clone(),
        vec![shared_dir.clone()],
    )
    .expect("start lan ro");
    let addr = server.addr();

    // 3) Unauthenticated or wrong token -> 401 Unauthorized on every endpoint
    assert_eq!(http_req(addr, "GET", "/api/health", None).0, 401);
    assert_eq!(
        http_req(
            addr,
            "GET",
            "/api/search?q=LAN_CANARY_TOKEN_OK",
            Some("wrong")
        )
        .0,
        401
    );

    // 4) Mutating POST endpoints -> 403 lan_read_only even with valid token
    assert_eq!(
        http_req(addr, "POST", "/api/reset", Some(&strong_token)).0,
        403
    );
    assert_eq!(
        http_req(addr, "POST", "/api/scan", Some(&strong_token)).0,
        403
    );

    // 5) Scoped search returns ONLY `shared_dir` hits, NEVER `private_dir`!
    let (code, body) = http_req(
        addr,
        "GET",
        "/api/search?q=%E5%9B%A2%E9%98%9F%E5%85%B1%E4%BA%AB%E6%A3%80%E7%B4%A2%E6%B5%8B%E8%AF%95%E5%85%B3%E9%94%AE%E8%AF%8D",
        Some(&strong_token),
    );
    assert_eq!(code, 200);
    let val: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(val["total"], 1, "Must filter out host_private_docs: {body}");
    assert!(val["hits"][0]["path"]
        .as_str()
        .unwrap()
        .contains("shared_team_docs"));

    // 6) Direct file preview by ID: shared allowed -> 200; private ID -> 403 forbidden_root!
    assert_eq!(
        http_req(
            addr,
            "GET",
            &format!("/api/file?id={shared_id}"),
            Some(&strong_token)
        )
        .0,
        200
    );
    assert_eq!(
        http_req(
            addr,
            "GET",
            &format!("/api/file?id={private_id}"),
            Some(&strong_token)
        )
        .0,
        403
    );

    server.stop();
    drop(shared_store);
    let _ = fs::remove_dir_all(&tmp);
}
