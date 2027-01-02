//! Regression suite for P2.5: Index freshness — every modified/saved/renamed document must be
//! searchable within <= 5 seconds across direct writes, Office/WPS atomic saves, transient
//! Windows sharing locks, and directory renames/copies.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use wispseek::index::Store;
use wispseek::watcher::{WatchConfig, WatchHandle};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek-v180-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_minimal_docx(path: &Path, body: &str) {
    let file = File::create(path).expect("create docx");
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default();
    zip.start_file("word/document.xml", opts).expect("entry");
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body><w:p><w:r><w:t>{body}</w:t></w:r></w:p></w:body>
</w:document>"#
    );
    zip.write_all(xml.as_bytes()).expect("write xml");
    zip.finish().expect("finish zip");
}

fn wait_for_search_hit(db_path: &Path, query: &str, timeout: Duration) -> (bool, Duration) {
    let t0 = Instant::now();
    while t0.elapsed() < timeout {
        if let Ok(ro) = Store::open_readonly(db_path) {
            if let Ok(res) = ro.search(query, 10, 0) {
                if res.total >= 1 {
                    return (true, t0.elapsed());
                }
            }
        }
        thread::sleep(Duration::from_millis(80));
    }
    (false, t0.elapsed())
}

#[test]
fn modified_atomic_saved_locked_and_renamed_dir_files_searchable_within_five_seconds() {
    let root = make_temp_dir("freshness-5s");
    let db_dir = make_temp_dir("freshness-5s-db");
    let db_path = db_dir.join("fresh.db");

    let doc_path = root.join("quarterly_plan.docx");
    let txt_path = root.join("memo.txt");
    write_minimal_docx(&doc_path, "初始旧版季度工作计划_OLD_ALPHA");
    fs::write(&txt_path, "初始备忘录内容_OLD_BETA").expect("write txt");

    let mut store = Store::open(&db_path).expect("open db");
    store.set_worker_exe(PathBuf::from(env!("CARGO_BIN_EXE_wispseek")));
    store.add_root(&root).expect("add root");
    let init = store.scan().expect("initial scan");
    assert_eq!(init.indexed, 2);

    let shared = Arc::new(Mutex::new(store));
    let handle = WatchHandle::start(
        Arc::clone(&shared),
        WatchConfig {
            debounce: Duration::from_millis(200),
            reconcile_interval: None,
            ..WatchConfig::default()
        },
    )
    .expect("start watcher");

    // Scenario 1: Direct plain-text modification -> searchable within 5s.
    fs::write(&txt_path, "刚刚保存的最新会议纪要_FRESH_TOKEN_001").expect("update txt");
    let (ok1, dt1) = wait_for_search_hit(&db_path, "FRESH_TOKEN_001", Duration::from_secs(5));
    assert!(ok1, "direct text edit not searchable within 5s ({dt1:?})");

    // Scenario 2: Office/WPS atomic save sequence (~$ lock + .tmp -> delete -> rename -> remove lock)
    // on a real .docx requiring inherited worker_exe!
    let lock_file = root.join("~$quarterly_plan.docx");
    let tmp_file = root.join("~WRL0401.tmp");
    fs::write(&lock_file, "lock").expect("write lock");
    write_minimal_docx(&tmp_file, "最新版修订定稿_DOCX_ATOMIC_SAVE_002");
    fs::remove_file(&doc_path).expect("remove old docx");
    fs::rename(&tmp_file, &doc_path).expect("rename tmp to docx");
    let _ = fs::remove_file(&lock_file);

    let (ok2, dt2) = wait_for_search_hit(&db_path, "DOCX_ATOMIC_SAVE_002", Duration::from_secs(5));
    assert!(
        ok2,
        "Office/WPS atomic-saved .docx not searchable within 5s ({dt2:?})"
    );

    // Scenario 3 (Windows): Transient exclusive sharing lock held for 700ms after write ->
    // watcher must retry automatically once unlocked and converge within 5s!
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let locked_path = root.join("locked_during_save.txt");
        {
            let mut f = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .share_mode(0) // Exclusive lock blocking watcher read!
                .open(&locked_path)
                .expect("open exclusive");
            f.write_all(b"LOCK_RETRY_FRESH_TOKEN_003").expect("write");
            f.flush().expect("flush");
            thread::sleep(Duration::from_millis(700));
        } // Lock released here -> watcher retry queue picks it up!
        let (ok3, dt3) = wait_for_search_hit(
            &db_path,
            "LOCK_RETRY_FRESH_TOKEN_003",
            Duration::from_secs(5),
        );
        assert!(
            ok3,
            "transiently locked file not retried and indexed within 5s ({dt3:?})"
        );
    }

    // Scenario 4: Folder created outside and moved/renamed into watched root ->
    // subtree scan indexes nested files within 5s!
    let staging = make_temp_dir("freshness-stage");
    let moved_dir = staging.join("pasted_project_folder");
    fs::create_dir_all(&moved_dir).expect("mkdir moved");
    fs::write(
        moved_dir.join("budget_2027.txt"),
        "拖入文件夹内的新增文档_SUBTREE_TOKEN_004",
    )
    .expect("write staged");
    let dest_dir = root.join("pasted_project_folder");
    fs::rename(&moved_dir, &dest_dir).expect("move dir into watched root");

    let (ok4, dt4) = wait_for_search_hit(&db_path, "SUBTREE_TOKEN_004", Duration::from_secs(5));
    assert!(
        ok4,
        "files inside moved/renamed directory not indexed within 5s ({dt4:?})"
    );

    handle.stop();
    let _ = fs::remove_dir_all(&staging);
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&db_dir);
}
