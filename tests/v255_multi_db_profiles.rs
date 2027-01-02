//! Round-5 Item 4: Multi-DB Profiles (Work / Personal / Custom) Data Isolation & Zero-Rebuild Switch.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use wispseek::cli::run as cli_run;
use wispseek::index::Store;
use wispseek::profiles::{
    list_profiles, load_active_profile_name, resolve_profile_db_path, sanitize_profile_name,
    save_active_profile_name, PERSONAL_PROFILE, WORK_PROFILE,
};

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek_r5_prof_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[test]
fn work_and_personal_profiles_are_strictly_isolated_and_switch_without_rebuild() {
    let tmp = make_temp_dir("iso");
    let data_root = tmp.join("appdata");
    let work_docs = tmp.join("work_docs");
    let personal_docs = tmp.join("personal_docs");
    fs::create_dir_all(&data_root).unwrap();
    fs::create_dir_all(&work_docs).unwrap();
    fs::create_dir_all(&personal_docs).unwrap();

    fs::write(
        work_docs.join("集团董事会纪要_绝密.txt"),
        "丹东港2027年战略投资与港口基建招标评审纪要 WORK_ONLY_CANARY_888",
    )
    .unwrap();
    fs::write(
        personal_docs.join("家庭旅行清单.txt"),
        "国庆全家自驾游行李清单与酒店预订记录 PERSONAL_ONLY_CANARY_999",
    )
    .unwrap();

    // 1) Reject path-traversal profile names
    assert!(sanitize_profile_name("../escape").is_err());
    assert!(sanitize_profile_name("work/sub").is_err());
    assert!(sanitize_profile_name("").is_err());

    let dd_str = data_root.to_string_lossy().into_owned();
    let wd_str = work_docs.to_string_lossy().into_owned();
    let pd_str = personal_docs.to_string_lossy().into_owned();

    // 2) Index Work profile via CLI `--profile work --data-dir ...`
    let mut out = Vec::new();
    let mut err = Vec::new();
    let c_w = cli_run(
        &[
            "index",
            "--profile",
            WORK_PROFILE,
            "--data-dir",
            &dd_str,
            "--roots",
            &wd_str,
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(c_w, 0, "work index err={}", String::from_utf8_lossy(&err));

    // 3) Index Personal profile via CLI `--profile personal --data-dir ...`
    out.clear();
    err.clear();
    let c_p = cli_run(
        &[
            "index",
            "--profile",
            PERSONAL_PROFILE,
            "--data-dir",
            &dd_str,
            "--roots",
            &pd_str,
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(
        c_p,
        0,
        "personal index err={}",
        String::from_utf8_lossy(&err)
    );

    // 4) Strict data isolation checks via CLI `--profile`
    out.clear();
    err.clear();
    let s_w_ok = cli_run(
        &[
            "search",
            "--profile",
            WORK_PROFILE,
            "--data-dir",
            &dd_str,
            "--json",
            "WORK_ONLY_CANARY_888",
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(s_w_ok, 0);
    let v_w: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v_w["total"], 1);

    // Work profile MUST NOT see Personal docs (exit 1 = zero hits)
    out.clear();
    err.clear();
    let s_w_iso = cli_run(
        &[
            "search",
            "--profile",
            WORK_PROFILE,
            "--data-dir",
            &dd_str,
            "--json",
            "PERSONAL_ONLY_CANARY_999",
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(s_w_iso, 1, "Work profile leaked Personal data!");

    // Personal profile MUST see Personal docs & MUST NOT see Work docs
    out.clear();
    err.clear();
    let s_p_ok = cli_run(
        &[
            "search",
            "--profile",
            PERSONAL_PROFILE,
            "--data-dir",
            &dd_str,
            "--json",
            "PERSONAL_ONLY_CANARY_999",
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(s_p_ok, 0);
    out.clear();
    err.clear();
    let s_p_iso = cli_run(
        &[
            "search",
            "--profile",
            PERSONAL_PROFILE,
            "--data-dir",
            &dd_str,
            "--json",
            "WORK_ONLY_CANARY_888",
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(s_p_iso, 1, "Personal profile leaked Work data!");

    // 5) Switching work -> personal -> work incurs ZERO rebuild!
    save_active_profile_name(&data_root, WORK_PROFILE).unwrap();
    assert_eq!(load_active_profile_name(&data_root), WORK_PROFILE);
    save_active_profile_name(&data_root, PERSONAL_PROFILE).unwrap();
    assert_eq!(load_active_profile_name(&data_root), PERSONAL_PROFILE);

    let work_db = resolve_profile_db_path(&data_root, WORK_PROFILE).unwrap();
    let mut work_store = Store::open(&work_db).unwrap();
    let inc = work_store.scan().unwrap();
    assert_eq!(
        inc.indexed, 0,
        "Switching back to Work profile must NOT rebuild"
    );
    assert_eq!(inc.updated, 0);
    assert_eq!(
        work_store
            .search("WORK_ONLY_CANARY_888", 5, 0)
            .unwrap()
            .total,
        1
    );

    // 6) `wispseek profile list --json` reports both initialized profiles
    out.clear();
    err.clear();
    let c_list = cli_run(
        &["profile", "list", "--data-dir", &dd_str, "--json"],
        &mut out,
        &mut err,
    );
    assert_eq!(c_list, 0);
    let plist: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(plist["active"], PERSONAL_PROFILE);
    let profiles = list_profiles(&data_root);
    assert!(profiles
        .iter()
        .any(|p| p.name == WORK_PROFILE && p.initialized));
    assert!(profiles
        .iter()
        .any(|p| p.name == PERSONAL_PROFILE && p.initialized));

    drop(work_store);
    let _ = fs::remove_dir_all(&tmp);
}
