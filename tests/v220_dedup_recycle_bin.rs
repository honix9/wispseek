//! Regression & integration tests for Duplicate File Governance (content-hash grouping,
//! Newest vs ShortestCleanPath keep recommendations, safety guardrails, and Recycle Bin move).

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use wispseek::dedup::{
    collect_redundant_paths, find_duplicate_groups, move_paths_to_recycle_bin, reapply_keep_policy,
    KeepPolicy,
};
use wispseek::index::Store;

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek-v220-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn duplicate_groups_verify_sha256_policies_and_safe_recycle_bin_cleanup() {
    let dir = make_temp_dir("dedup");
    let work_dir = dir.join("work");
    let backup_dir = dir.join("kingsoft").join("office6").join("backup");
    fs::create_dir_all(&work_dir).unwrap();
    fs::create_dir_all(&backup_dir).unwrap();

    let payload_a = "这是三份完全相同内容的年度工作报告正文，用于验证 SHA-256 精确去重。";
    let payload_same_len_diff =
        "这是三份完全不同内容的年度工作报告正文，用于验证 SHA-256 精确去重。";
    assert_eq!(payload_a.len(), payload_same_len_diff.len());

    let clean_orig = work_dir.join("报告.txt");
    let copy_in_work = work_dir.join("报告 (1).txt");
    let copy_in_backup = backup_dir.join("报告_备份副本.txt");
    let diff_same_size = work_dir.join("同长度异内容.txt");

    fs::write(&clean_orig, payload_a).unwrap();
    fs::write(&copy_in_work, payload_a).unwrap();
    fs::write(&copy_in_backup, payload_a).unwrap();
    fs::write(&diff_same_size, payload_same_len_diff).unwrap();

    let db_path = dir.join("dedup.db");
    let mut store = Store::open(&db_path).unwrap();
    store.add_root(&dir).unwrap();
    store.scan().unwrap();

    // Give `copy_in_backup` a newer mtime in SQLite so Newest vs ShortestCleanPath clearly differ!
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE files SET mtime = 1800000000.0 WHERE path = ?1",
            [copy_in_backup.to_string_lossy().as_ref()],
        )
        .unwrap();
        conn.execute(
            "UPDATE files SET mtime = 1700000000.0 WHERE path = ?1",
            [clean_orig.to_string_lossy().as_ref()],
        )
        .unwrap();
        conn.execute(
            "UPDATE files SET mtime = 1750000000.0 WHERE path = ?1",
            [copy_in_work.to_string_lossy().as_ref()],
        )
        .unwrap();
    }

    // 1. Policy = Newest -> recommends newest mtime (`copy_in_backup`), excludes `diff_same_size`!
    let mut report = find_duplicate_groups(&store, 100, 1, KeepPolicy::Newest).unwrap();
    assert_eq!(
        report.groups.len(),
        1,
        "same-size different-content file must NOT be grouped"
    );
    assert_eq!(report.groups[0].entries.len(), 3);
    assert_eq!(report.total_redundant_files, 2);
    assert_eq!(report.total_reclaimable_bytes, (payload_a.len() as u64) * 2);
    let kept_newest = &report.groups[0].entries[report.groups[0].recommended_keep_idx];
    assert_eq!(PathBuf::from(&kept_newest.path), copy_in_backup);

    // 2. Policy = ShortestCleanPath -> instantly switches recommendation to `work/报告.txt`!
    reapply_keep_policy(&mut report, KeepPolicy::ShortestCleanPath);
    let kept_clean = &report.groups[0].entries[report.groups[0].recommended_keep_idx];
    assert_eq!(PathBuf::from(&kept_clean.path), clean_orig);

    // 3. Safety guardrail: protected DB file & virtual archive paths are ALWAYS skipped.
    let guard_res = move_paths_to_recycle_bin(&[
        db_path.clone(),
        PathBuf::from(format!("{}!/inner.txt", clean_orig.display())),
    ]);
    assert!(guard_res.moved.is_empty());
    assert_eq!(guard_res.skipped.len(), 2);
    assert!(db_path.is_file());

    // 4. Move the 2 redundant copies strictly to the OS Recycle Bin and update Store
    let redundant = collect_redundant_paths(&report);
    assert_eq!(redundant.len(), 2);
    assert!(!redundant.contains(&clean_orig));

    let recycle_res = move_paths_to_recycle_bin(&redundant);
    assert_eq!(
        recycle_res.moved.len(),
        2,
        "failed={:?} skipped={:?}",
        recycle_res.failed,
        recycle_res.skipped
    );
    assert!(
        clean_orig.is_file(),
        "recommended keep file must stay untouched"
    );
    assert!(!copy_in_work.exists());
    assert!(!copy_in_backup.exists());

    let removed = store.remove_indexed_paths(&recycle_res.moved).unwrap();
    assert_eq!(removed, 2);

    // Re-scanning duplicate groups now reports 0 duplicates while original stays searchable!
    let after = find_duplicate_groups(&store, 100, 1, KeepPolicy::ShortestCleanPath).unwrap();
    assert_eq!(after.groups.len(), 0);
    assert_eq!(store.search("完全相同", 10, 0).unwrap().total, 1);
    assert_eq!(store.search("完全不同", 10, 0).unwrap().total, 1);

    drop(store);
    let _ = fs::remove_dir_all(&dir);
}
