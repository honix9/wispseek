//! Round-4 Item 5: Consistent Index Backup, Integrity-Verified Restore & Cross-PC Migration.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use wispseek::backup::{export_backup_archive, inspect_backup_archive, restore_backup_archive};
use wispseek::cli::run as cli_run;
use wispseek::index::Store;

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek_r4_backup_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[test]
fn backup_restore_and_cross_pc_remap_searches_immediately_with_zero_rebuild() {
    let tmp = make_temp_dir("migrate");
    let old_pc_docs = tmp.join("old_pc_docs");
    let new_pc_docs = tmp.join("new_pc_docs");
    let old_data = tmp.join("old_data");
    let new_data = tmp.join("new_data");
    fs::create_dir_all(&old_pc_docs).unwrap();
    fs::create_dir_all(&old_data).unwrap();
    fs::create_dir_all(&new_data).unwrap();

    fs::write(
        old_pc_docs.join("2027年度采购招标方案.txt"),
        "丹东港2027年度港口设备采购招标方案与预算评审要点",
    )
    .unwrap();
    fs::write(
        old_pc_docs.join("migration_canary.md"),
        "Cross-PC WispSeek zero rebuild migration verification alpha42",
    )
    .unwrap();

    let old_db = old_data.join("index.db");
    let old_cfg = old_data.join("config.json");
    let old_token = old_data.join("index.db.token");
    fs::write(&old_cfg, r#"{"lang":"zh","theme":"dark","canary":"ok"}"#).unwrap();
    fs::write(&old_token, "SECRET_LOCAL_TOKEN_MUST_NOT_MIGRATE").unwrap();

    {
        let mut store = Store::open(&old_db).expect("open old db");
        store.add_root(&old_pc_docs).expect("add root");
        let st = store.scan().expect("scan old");
        assert_eq!(st.indexed, 2);
    }

    // 1) Export consistent backup archive via library API
    let archive = tmp.join("wispseek_backup.zip");
    let bk = export_backup_archive(&old_db, &archive).expect("export backup");
    assert_eq!(bk.manifest.indexed_files, 2);
    assert_eq!(bk.manifest.docs, 2);
    assert!(bk.manifest.has_config);
    assert!(bk.archive_bytes > 0);

    // Inspect without extracting
    let mf = inspect_backup_archive(&archive).expect("inspect");
    assert_eq!(mf.sha256_db, bk.manifest.sha256_db);

    // 2) Simulate moving user documents to a brand-new folder on a new PC
    fs::rename(&old_pc_docs, &new_pc_docs).expect("move corpus to new pc");
    assert!(!old_pc_docs.exists());

    // 3) Restore to new_data\index.db with prefix remap (old_pc_docs -> new_pc_docs)
    let new_db = new_data.join("index.db");
    let remaps = vec![(
        old_pc_docs.to_string_lossy().into_owned(),
        new_pc_docs.to_string_lossy().into_owned(),
    )];
    let rr = restore_backup_archive(&archive, &new_db, &remaps).expect("restore");
    assert!(rr.integrity_ok);
    assert!(rr.config_restored);
    assert_eq!(rr.remapped_roots, 1);
    assert_eq!(rr.remapped_files, 2);
    // Machine-local API token MUST NOT be migrated
    assert!(!new_data.join("index.db.token").exists());
    let restored_cfg = fs::read_to_string(new_data.join("config.json")).expect("read restored cfg");
    assert!(restored_cfg.contains(r#""canary":"ok""#));

    // 4) Immediately search on the restored DB WITHOUT running scan/rebuild!
    let mut restored_store = Store::open(&new_db).expect("open restored db");
    let hit_zh = restored_store
        .search("采购招标 预算评审", 10, 0)
        .expect("search zh");
    assert_eq!(hit_zh.total, 1);
    assert!(
        hit_zh.hits[0]
            .path
            .starts_with(&new_pc_docs.to_string_lossy().into_owned()),
        "Expected remapped new_pc_docs path, got {}",
        hit_zh.hits[0].path
    );
    let hit_en = restored_store.search("alpha42", 10, 0).expect("search en");
    assert_eq!(hit_en.total, 1);

    // 5) Incremental scan on new PC must confirm ZERO REBUILD (indexed=0, updated=0, removed=0)!
    let inc = restored_store
        .scan()
        .expect("incremental scan after migrate");
    assert_eq!(inc.seen, 2);
    assert_eq!(inc.indexed, 0, "Restored migrated index must NOT rebuild!");
    assert_eq!(
        inc.updated, 0,
        "Restored migrated index must NOT re-extract!"
    );
    assert_eq!(inc.removed, 0);

    // 6) CLI backup / restore --json roundtrip
    drop(restored_store);
    let cli_zip = tmp.join("cli_backup.zip");
    let cli_db2 = tmp.join("cli_restored").join("index.db");
    let mut out = Vec::new();
    let mut err = Vec::new();
    let c1 = cli_run(
        &[
            "backup",
            "--db",
            &new_db.to_string_lossy(),
            "--out",
            &cli_zip.to_string_lossy(),
            "--json",
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(c1, 0, "cli backup stderr={}", String::from_utf8_lossy(&err));
    out.clear();
    err.clear();
    let c2 = cli_run(
        &[
            "restore",
            "--from",
            &cli_zip.to_string_lossy(),
            "--db",
            &cli_db2.to_string_lossy(),
            "--json",
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(
        c2,
        0,
        "cli restore stderr={}",
        String::from_utf8_lossy(&err)
    );
    let ro2 = Store::open_readonly(&cli_db2).expect("open cli restored");
    assert_eq!(ro2.search("alpha42", 5, 0).unwrap().total, 1);

    // 7) Tampered/corrupted archive must be strictly rejected without touching existing DB
    let bad_zip = tmp.join("tampered.zip");
    fs::write(&bad_zip, b"PK\x03\x04corrupted_not_a_real_backup").unwrap();
    assert!(restore_backup_archive(&bad_zip, &cli_db2, &[]).is_err());
    assert_eq!(ro2.search("alpha42", 5, 0).unwrap().total, 1);

    drop(ro2);
    let _ = fs::remove_dir_all(&tmp);
}
