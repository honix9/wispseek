//! End-to-end resilience & fault-injection suite for WispSeek auto-updater:
//! 1. Live GitCode CDN + Ed25519 signature full download/verify (`#[ignore]` live test)
//! 2. Offline / cancelled download
//! 3. Bad Ed25519 signature / tampered SHA256SUMS.txt / missing `.sig` on mirror
//! 4. Corrupted / truncated download (SHA-256 mismatch)
//! 5. Version downgrade / replay attack rejection + atomic rollback preserving `index.db`

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

use wispseek::index::Store;
use wispseek::updater::{
    apply_portable_zip_swap, check_for_update_with_source, download_and_verify_update,
    ed25519_pubkey_from_seed, ed25519_sign_bytes, evaluate_gitcode_cdn_manifest,
    restore_portable_from_old, sha256_file, verify_update_artifacts, verify_version_upgrade,
    InstallEdition, ReleaseInfo, ReleaseSource, UpdateCheckOutcome, UpdateSourcePref,
};

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek-v210-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn build_portable_zip(zip_path: &Path, entries: &[(&str, &[u8])]) {
    let f = File::create(zip_path).expect("create zip");
    let mut zw = zip::ZipWriter::new(f);
    let opts = zip::write::SimpleFileOptions::default();
    for &(name, data) in entries {
        zw.start_file(name, opts).expect("start zip file");
        zw.write_all(data).expect("write zip data");
    }
    zw.finish().expect("finish zip");
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[test]
fn updater_fault_matrix_blocks_bad_sig_corrupt_pkg_downgrade_and_preserves_index() {
    let base = make_temp_dir("fault-matrix");
    let app_dir = base.join("app");
    let corpus_dir = base.join("corpus");
    fs::create_dir_all(&app_dir).unwrap();
    fs::create_dir_all(&corpus_dir).unwrap();

    // Seed old binaries + live portable index.db inside app_dir
    fs::write(app_dir.join("wispseek-gui.exe"), b"OLD-GUI-v0.4.0").unwrap();
    fs::write(app_dir.join("wispseek.exe"), b"OLD-CLI-v0.4.0").unwrap();
    fs::write(
        corpus_dir.join("重要公文.txt"),
        "这是不可丢失的索引测试文档",
    )
    .unwrap();
    let db_path = app_dir.join("index.db");
    {
        let mut store = Store::open(&db_path).unwrap();
        store.add_root(&corpus_dir).unwrap();
        store.scan().unwrap();
        assert_eq!(store.search("不可丢失", 10, 0).unwrap().total, 1);
    }

    // Generate deterministic Ed25519 test keypair
    let seed = [0x42u8; 32];
    let pubkey = ed25519_pubkey_from_seed(&seed);

    let asset_name = "WispSeek-0.4.1-windows-x64-portable.zip";
    let valid_zip = base.join(asset_name);
    build_portable_zip(
        &valid_zip,
        &[
            ("wispseek-gui.exe", b"NEW-GUI-v0.4.1"),
            ("wispseek.exe", b"NEW-CLI-v0.4.1"),
        ],
    );
    let good_sha = sha256_file(&valid_zip).unwrap();
    let sums_bytes = format!("{good_sha}  {asset_name}\n").into_bytes();
    let good_sig = encode_hex(&ed25519_sign_bytes(&seed, &sums_bytes)).into_bytes();

    let manifest_json = format!(
        r#"{{"tag_name":"v0.4.1","name":"WispSeek v0.4.1","body":"ok","sizes":{{"{asset_name}":1234}}}}"#
    );
    let info = match evaluate_gitcode_cdn_manifest(
        manifest_json.as_bytes(),
        "0.4.0",
        InstallEdition::PortableLite,
    )
    .expect("manifest ok")
    {
        UpdateCheckOutcome::UpdateAvailable(r) => r,
        _ => panic!("expected UpdateAvailable"),
    };
    assert_eq!(info.source, ReleaseSource::GitCode);

    // --- Fault 1: Offline / Cancelled download ---
    let cancel = AtomicBool::new(true);
    let err_cancel = download_and_verify_update(&info, "0.4.0", &cancel, |_, _| {});
    assert!(err_cancel.is_err(), "cancelled/offline download must fail");
    assert_eq!(
        fs::read(app_dir.join("wispseek-gui.exe")).unwrap(),
        b"OLD-GUI-v0.4.0"
    );

    // --- Fault 2: Bad Ed25519 signature / missing sig / tampered SHA256SUMS ---
    let part_sig_bad = base.join("sig_bad.part");
    fs::copy(&valid_zip, &part_sig_bad).unwrap();
    let mut bad_sig = good_sig.clone();
    bad_sig[0] = if bad_sig[0] == b'0' { b'1' } else { b'0' };
    let res_bad_sig = verify_update_artifacts(
        &info,
        "0.4.0",
        &sums_bytes,
        Some(&bad_sig),
        &part_sig_bad,
        &pubkey,
    );
    assert!(
        res_bad_sig.is_err(),
        "bad Ed25519 signature must be rejected"
    );
    assert!(!part_sig_bad.exists(), "bad package must be deleted");

    let part_sig_missing = base.join("sig_missing.part");
    fs::copy(&valid_zip, &part_sig_missing).unwrap();
    let res_no_sig = verify_update_artifacts(
        &info,
        "0.4.0",
        &sums_bytes,
        None,
        &part_sig_missing,
        &pubkey,
    );
    assert!(
        res_no_sig.is_err(),
        "missing sig on GitCode mirror must be rejected"
    );
    assert!(
        !part_sig_missing.exists(),
        "unverified package must be deleted"
    );

    let part_sums_tampered = base.join("sums_tampered.part");
    fs::copy(&valid_zip, &part_sums_tampered).unwrap();
    let mut tampered_sums = sums_bytes.clone();
    tampered_sums.push(b' ');
    let res_tampered = verify_update_artifacts(
        &info,
        "0.4.0",
        &tampered_sums,
        Some(&good_sig),
        &part_sums_tampered,
        &pubkey,
    );
    assert!(
        res_tampered.is_err(),
        "tampered SHA256SUMS must fail Ed25519 verification"
    );
    assert!(!part_sums_tampered.exists());

    // --- Fault 3: Corrupted / truncated download (SHA-256 mismatch) ---
    let part_corrupt = base.join("corrupt.part");
    let mut raw = fs::read(&valid_zip).unwrap();
    raw.truncate(raw.len() / 2); // simulate truncated network download
    fs::write(&part_corrupt, &raw).unwrap();
    let res_corrupt = verify_update_artifacts(
        &info,
        "0.4.0",
        &sums_bytes,
        Some(&good_sig),
        &part_corrupt,
        &pubkey,
    );
    assert!(
        res_corrupt.is_err(),
        "truncated/corrupted package must fail SHA-256"
    );
    assert!(
        !part_corrupt.exists(),
        "corrupted download must be auto-deleted"
    );

    // --- Fault 4a: Version downgrade / replay attack ---
    assert!(verify_version_upgrade("0.3.9", "0.4.0").is_err());
    assert!(verify_version_upgrade("0.4.0", "0.4.0").is_err());
    let downgrade_manifest = br#"{"tag_name":"v0.3.9","name":"Old","body":"old"}"#;
    assert!(matches!(
        evaluate_gitcode_cdn_manifest(downgrade_manifest, "0.4.0", InstallEdition::PortableLite)
            .unwrap(),
        UpdateCheckOutcome::UpToDate { .. }
    ));
    let mut downgrade_info: ReleaseInfo = info.clone();
    downgrade_info.version = "0.3.9".to_string();
    let part_down = base.join("downgrade.part");
    fs::copy(&valid_zip, &part_down).unwrap();
    assert!(verify_update_artifacts(
        &downgrade_info,
        "0.4.0",
        &sums_bytes,
        Some(&good_sig),
        &part_down,
        &pubkey
    )
    .is_err());
    assert!(!part_down.exists());

    // --- Fault 4b: Malicious ZIP trying to overwrite index.db ---
    let evil_db_zip = base.join("evil_db.zip");
    build_portable_zip(
        &evil_db_zip,
        &[("wispseek-gui.exe", b"EVIL-GUI"), ("index.db", b"WIPED")],
    );
    assert!(
        apply_portable_zip_swap(&evil_db_zip, &app_dir).is_err(),
        "must refuse portable ZIP that tries to touch index.db"
    );
    assert_eq!(
        fs::read(app_dir.join("wispseek-gui.exe")).unwrap(),
        b"OLD-GUI-v0.4.0"
    );

    // --- Happy path verification + swap + atomic rollback to previous version ---
    let part_good = base.join("good.part");
    fs::copy(&valid_zip, &part_good).unwrap();
    let verified_sha = verify_update_artifacts(
        &info,
        "0.4.0",
        &sums_bytes,
        Some(&good_sig),
        &part_good,
        &pubkey,
    )
    .expect("valid signed package passes");
    assert_eq!(verified_sha, good_sha);

    apply_portable_zip_swap(&part_good, &app_dir).expect("atomic swap succeeds");
    assert_eq!(
        fs::read(app_dir.join("wispseek-gui.exe")).unwrap(),
        b"NEW-GUI-v0.4.1"
    );
    assert_eq!(
        fs::read(app_dir.join("wispseek-gui.exe.old")).unwrap(),
        b"OLD-GUI-v0.4.0"
    );

    // Simulate user/launcher rollback restoring old version
    let restored = restore_portable_from_old(&app_dir).expect("rollback succeeds");
    assert_eq!(restored, 2);
    assert_eq!(
        fs::read(app_dir.join("wispseek-gui.exe")).unwrap(),
        b"OLD-GUI-v0.4.0"
    );
    assert_eq!(
        fs::read(app_dir.join("wispseek.exe")).unwrap(),
        b"OLD-CLI-v0.4.0"
    );

    // Index database MUST remain 100% intact and queryable across every fault and rollback
    let store_after = Store::open(&db_path).expect("index.db still healthy");
    assert!(store_after.integrity_check().unwrap());
    assert_eq!(store_after.search("不可丢失", 10, 0).unwrap().total, 1);

    let _ = fs::remove_dir_all(&base);
}

#[test]
#[ignore = "live network end-to-end check against GitCode CDN + Ed25519 signature"]
fn live_gitcode_mirror_ed25519_end_to_end_check_and_download() {
    let dir = make_temp_dir("live-gitcode");
    // Simulate PortableLite running older v0.3.9 so live GitCode v0.4.0 is detected as newer
    let outcome = check_for_update_with_source("0.3.9", &dir, UpdateSourcePref::GitCode)
        .expect("GitCode CDN check must succeed");
    let info = match outcome {
        UpdateCheckOutcome::UpdateAvailable(r) => r,
        UpdateCheckOutcome::UpToDate { current, latest } => {
            panic!("expected live update > 0.3.9, got current={current} latest={latest}")
        }
    };
    assert_eq!(info.source, ReleaseSource::GitCode);
    println!(
        "LIVE_GITCODE_CHECK: version={} asset={} size={} url={}",
        info.version, info.asset_name, info.asset_size, info.asset_url
    );

    let cancel = AtomicBool::new(false);
    let mut last_bytes = 0u64;
    let pkg = download_and_verify_update(&info, "0.3.9", &cancel, |done, _| {
        last_bytes = done;
    })
    .expect("live GitCode download + Ed25519 verify + SHA-256 verify must pass");
    println!(
        "LIVE_GITCODE_VERIFIED: path={} bytes={} sha256={}",
        pkg.path.display(),
        last_bytes,
        pkg.sha256_hex
    );
    assert!(pkg.path.is_file());
    assert!(last_bytes > 1_000_000);
    let _ = fs::remove_file(&pkg.path);
    let _ = fs::remove_dir_all(&dir);
}
