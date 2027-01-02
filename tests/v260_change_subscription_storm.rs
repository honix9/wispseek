//! Round-5 Item 5: Change Subscription API (Debounce + Reconnect Resume + 1,000-Event Storm Test).

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use wispseek::events::{ChangeEventLog, ChangeKind, DEFAULT_EVENT_RING_CAP};
use wispseek::index::Store;
use wispseek::mcp::handle_jsonrpc_message;

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek_r5_ev_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[test]
fn change_event_log_coalesces_1000_mutation_storm_resumes_after_disconnect_and_blocks_secrets() {
    let mut log = ChangeEventLog::new(Duration::from_millis(25), DEFAULT_EVENT_RING_CAP);

    // 1) Burst storm: 500 distinct files x 2 rapid overwrites = 1,000 mutations + secret decoys
    let t0 = Instant::now();
    for round in 0..2 {
        for i in 0..500 {
            log.record(
                ChangeKind::Upserted,
                &format!(r"D:\Work\storm_{i:04}.txt"),
                1_700_000_000.0 + (round * 1000 + i) as f64,
                1024 + round as u64 * 128,
            );
        }
        log.record(ChangeKind::Upserted, r"D:\Work\.env", 1_700_000_001.0, 64);
        log.record(
            ChangeKind::Upserted,
            r"D:\Work\id_rsa",
            1_700_000_002.0,
            2048,
        );
    }
    let ingest_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(
        log.pending_len(),
        500,
        "1,000 storm mutations across 500 files must debounce to exactly 500 pending entries"
    );

    // Wait past debounce window, then drain across a simulated disconnect/reconnect resume
    std::thread::sleep(Duration::from_millis(35));
    let page1 = log.poll_since(0, 200);
    assert_eq!(page1.events.len(), 200);
    assert!(page1.has_more);
    assert_eq!(page1.dropped_before_seq, 0);

    let mut seen_paths: HashSet<String> = page1.events.into_iter().map(|e| e.path).collect();
    let mut cursor = page1.next_seq;
    loop {
        let page = log.poll_since(cursor, 150);
        for ev in page.events {
            assert!(
                !ev.path.ends_with(".env") && !ev.path.ends_with("id_rsa"),
                "Secret Firewall leaked {}",
                ev.path
            );
            seen_paths.insert(ev.path);
        }
        cursor = page.next_seq;
        if !page.has_more {
            break;
        }
    }

    assert_eq!(
        seen_paths.len(),
        500,
        "Zero distinct files may be lost across storm debounce + reconnect resume"
    );
    assert!(
        ingest_ms < 200.0,
        "1,000-event storm ingestion consumed too much CPU: {ingest_ms:.2}ms"
    );
}

#[test]
fn mcp_watch_changes_supports_resumable_cursor_across_disconnects() {
    let tmp = make_temp_dir("mcp_watch");
    let corpus = tmp.join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    fs::write(corpus.join("alpha.txt"), "first batch document alpha").unwrap();
    fs::write(corpus.join("beta.txt"), "first batch document beta").unwrap();

    let db = tmp.join("index.db");
    let mut store = Store::open(&db).expect("open");
    store.add_root(&corpus).unwrap();
    store.scan().unwrap();

    let req1 = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "wispseek_watch_changes",
            "arguments": { "limit": 10 }
        }
    });
    let resp1 = handle_jsonrpc_message(&store, &req1).unwrap();
    assert_eq!(resp1["result"]["isError"], false);
    let p1: Value =
        serde_json::from_str(resp1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(p1["events"].as_array().unwrap().len(), 2);
    let cursor1 = p1["next_cursor"].as_str().unwrap().to_string();

    // Simulate disconnect + new file arriving later with newer mtime
    std::thread::sleep(Duration::from_millis(50));
    fs::write(corpus.join("gamma_new.txt"), "second batch document gamma").unwrap();
    store.scan().unwrap();

    let req2 = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "wispseek_watch_changes",
            "arguments": { "since_cursor": cursor1, "limit": 10 }
        }
    });
    let resp2 = handle_jsonrpc_message(&store, &req2).unwrap();
    assert_eq!(resp2["result"]["isError"], false);
    let p2: Value =
        serde_json::from_str(resp2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let evs2 = p2["events"].as_array().unwrap();
    assert_eq!(evs2.len(), 1);
    assert!(evs2[0]["path"].as_str().unwrap().ends_with("gamma_new.txt"));

    drop(store);
    let _ = fs::remove_dir_all(&tmp);
}
