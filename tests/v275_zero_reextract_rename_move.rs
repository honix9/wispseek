//! Phase 3: Zero-Reextract File/Folder Move & Rename Tracking (Preserving `file_id`, `docs`, `doc_vectors`).

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use wispseek::index::Store;
use wispseek::rerank::SemanticConfig;
use wispseek::watcher::apply_changed_paths;

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek_p3_relocate_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[test]
fn moving_folder_and_files_relocates_with_zero_reextract_and_preserves_vectors() {
    let root = make_temp_dir("move_rename");
    let src_dir = root.join("drafts");
    let dst_dir = root.join("archive");
    fs::create_dir_all(&src_dir).expect("mkdir drafts");
    fs::create_dir_all(&dst_dir).expect("mkdir archive");

    let doc1 = src_dir.join("年度预算报告.md");
    let doc2 = src_dir.join("项目验收清单.txt");
    fs::write(&doc1, "2026年度港口工程预算执行与资金平衡分析报告。").expect("w1");
    fs::write(&doc2, "信息化系统二期项目竣工验收与交付清单。").expect("w2");

    let db = root.join("p3.db");
    let mut store = Store::open(&db).expect("open");
    store.add_root(&root).expect("add root");
    let first = store.scan().expect("initial scan");
    assert_eq!(first.indexed, 2);

    // Build vectors for both docs so we can prove zero vector loss after move/rename
    let sem_cfg = SemanticConfig::builtin();
    let emb = store
        .build_vectors(&sem_cfg, 100, None, None)
        .expect("embed");
    assert_eq!(emb.embedded, 2);

    let orig_id1 = store.search("预算执行", 5, 0).expect("s1").hits[0].id;
    let orig_id2 = store.search("竣工验收", 5, 0).expect("s2").hits[0].id;

    // 1) Watcher batch move (deliberately pass old_path BEFORE new_path!)
    let moved_doc1 = dst_dir.join("年度预算报告.md");
    fs::rename(&doc1, &moved_doc1).expect("move doc1");
    let ws = apply_changed_paths(&mut store, &[doc1.clone(), moved_doc1.clone()]).expect("watcher");
    assert_eq!(ws.indexed, 0, "move must NOT re-index");
    assert_eq!(ws.updated, 0, "same-name move must NOT re-extract");
    assert_eq!(ws.removed, 0, "moved file must NOT be deleted");
    assert_eq!(ws.skipped, 1, "relocated file counts as skipped");

    let after_move = store.search("预算执行", 5, 0).expect("search moved");
    assert_eq!(after_move.total, 1);
    assert_eq!(
        after_move.hits[0].id, orig_id1,
        "file_id must stay identical across move"
    );
    assert!(after_move.hits[0].path.contains("archive"));

    // 2) Full scan() folder rename (`drafts` -> `final_docs`) with zero re-extraction
    let renamed_dir = root.join("final_docs");
    fs::rename(&src_dir, &renamed_dir).expect("rename folder");
    let scan2 = store.scan().expect("scan after folder rename");
    assert_eq!(scan2.indexed, 0, "folder rename must NOT re-index");
    assert_eq!(scan2.updated, 0, "folder rename must NOT re-extract");
    assert_eq!(scan2.removed, 0, "folder rename must NOT delete rows");

    let after_dir = store.search("竣工验收", 5, 0).expect("search dir moved");
    assert_eq!(after_dir.total, 1);
    assert_eq!(after_dir.hits[0].id, orig_id2);
    assert!(after_dir.hits[0].path.contains("final_docs"));

    // 3) Filename rename (`年度预算报告.md` -> `2026定稿财务预算.md`) preserves `file_id` & vectors!
    let renamed_file = dst_dir.join("2026定稿财务预算.md");
    fs::rename(&moved_doc1, &renamed_file).expect("rename filename");
    apply_changed_paths(&mut store, &[moved_doc1.clone(), renamed_file.clone()])
        .expect("watcher rename");

    let by_new_name = store.search("定稿财务预算", 5, 0).expect("new filename");
    assert_eq!(by_new_name.total, 1);
    assert_eq!(
        by_new_name.hits[0].id, orig_id1,
        "filename rename must preserve file_id so vectors stay attached"
    );

    // Confirm ZERO re-embedding needed for either document!
    let emb2 = store
        .build_vectors(&sem_cfg, 100, None, None)
        .expect("re-embed check");
    assert_eq!(
        emb2.embedded, 0,
        "all 2 vectors must remain valid with zero re-embedding after moves & renames"
    );
    assert_eq!(emb2.skipped_up_to_date, 2);

    drop(store);
    let _ = fs::remove_dir_all(&root);
}
