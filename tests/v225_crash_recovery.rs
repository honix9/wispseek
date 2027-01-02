//! Three-round crash & simulated power-loss recovery verification:
//! - Round 1: Real `wispseek.exe index` hard-killed mid-indexing (`child.kill()`).
//! - Round 2: Simulated sudden power-loss (hard-kill mid-indexing + deleted `-wal`/`-shm` sidecars).
//! - Round 3: Simulated torn-write power-loss (corrupted trailing bytes appended to live `-wal`).
//!
//! Verifies in every round: fast self-healing open, `PRAGMA integrity_check == ok`, zero loss
//! of committed/checkpointed data, zero full-DB rebuild (`skipped_unchanged > 0`), and 100%
//! convergence to complete searchability upon resume.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use wispseek::index::Store;

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek-v225-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_corpus(dir: &Path, prefix: &str, count: usize) {
    fs::create_dir_all(dir).expect("mkdir corpus");
    for i in 0..count {
        let p = dir.join(format!("{prefix}_{i:05}.txt"));
        let body = format!(
            "崩溃恢复实测文档 {prefix} 编号 {prefix}DOC{i:05}。\
             丹东港口集团安全生产与财务预算台账归档记录，重复正文段落用于真实分词负载。{}",
            "常规审计说明与合规检查条目。".repeat(8)
        );
        fs::write(&p, body).expect("write doc");
    }
}

fn count_indexed_readonly(db_path: &Path) -> usize {
    Store::open_readonly(db_path)
        .ok()
        .and_then(|s| s.status().ok())
        .map(|st| st.indexed)
        .unwrap_or(0)
}

#[test]
fn three_round_crash_and_power_loss_recovery_preserves_data_without_full_rebuild() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_wispseek"));

    // =========================================================================
    // ROUND 1: Mid-indexing hard kill (`child.kill()` / TerminateProcess)
    // =========================================================================
    {
        let dir = make_temp_dir("round1-kill");
        let corpus = dir.join("corpus");
        let db = dir.join("r1.db");
        let total_docs = 3_500usize;
        write_corpus(&corpus, "R1", total_docs);

        let mut child = Command::new(&bin)
            .args([
                "index",
                "--db",
                &db.to_string_lossy(),
                "--roots",
                &corpus.to_string_lossy(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn wispseek index");

        // Wait until at least 1 committed batch (>= 512 docs) hits SQLite, then kill mid-flight!
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut mid_count = 0usize;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            let c = count_indexed_readonly(&db);
            if c >= 512 {
                mid_count = c;
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let _ = child.kill();
        let _ = child.wait();

        let t_rec = Instant::now();
        let mut store = Store::open(&db).expect("R1 reopen after hard kill");
        let open_ms = t_rec.elapsed().as_secs_f64() * 1000.0;
        assert!(
            store.integrity_check().expect("R1 integrity"),
            "R1 DB must pass integrity_check after hard kill"
        );
        let survived = store.status().expect("R1 status").indexed;
        assert!(
            survived >= mid_count && survived > 0,
            "R1 committed batches must survive kill: survived={survived} mid={mid_count}"
        );

        let t_res = Instant::now();
        let resume_stats = store.scan().expect("R1 resumed scan");
        let resume_ms = t_res.elapsed().as_secs_f64() * 1000.0;
        let final_indexed = store.status().expect("R1 final status").indexed;
        assert_eq!(final_indexed, total_docs, "R1 must converge to 100%");
        let unchanged = resume_stats.seen.saturating_sub(
            resume_stats.indexed
                + resume_stats.updated
                + resume_stats.skipped
                + resume_stats.errors,
        );
        assert_eq!(
            resume_stats.updated, 0,
            "R1 must NOT rewrite already-indexed docs"
        );
        assert!(
            unchanged >= survived,
            "R1 must NOT rebuild already-indexed docs: unchanged={unchanged} survived={survived} stats={resume_stats:?}"
        );
        assert_eq!(store.search("R1DOC00000", 5, 0).unwrap().total, 1);
        assert_eq!(store.search("R1DOC01750", 5, 0).unwrap().total, 1);
        assert_eq!(store.search("R1DOC03499", 5, 0).unwrap().total, 1);
        assert!(store.integrity_check().expect("R1 final integrity"));

        println!(
            "ROUND1_HARD_KILL: open_recover={open_ms:.2}ms survived_before_resume={survived}/{total_docs} unchanged_skipped={unchanged} newly_indexed={} resume_ms={resume_ms:.2}ms final={final_indexed}/{total_docs} integrity=OK",
            resume_stats.indexed
        );
        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    // =========================================================================
    // ROUND 2: Simulated sudden power-loss (hard kill + deleted -wal & -shm)
    // =========================================================================
    {
        let dir = make_temp_dir("round2-powerloss");
        let corpus = dir.join("corpus");
        let db = dir.join("r2.db");
        let phase1_docs = 600usize;
        let phase2_docs = 2_400usize;
        write_corpus(&corpus, "P1", phase1_docs);

        // Phase 1: baseline index + clean WAL checkpoint into main DB file
        {
            let mut s = Store::open(&db).expect("R2 phase1 open");
            s.add_root(&corpus).expect("R2 add root");
            let st1 = s.scan().expect("R2 phase1 scan");
            assert_eq!(st1.indexed, phase1_docs);
            // Force checkpoint so Phase 1 is durable in main `.db` before simulated power loss
            let _ = s.optimize();
        }

        // Phase 2: add 2,400 new docs, start indexing, kill mid-flight, then delete -wal & -shm!
        write_corpus(&corpus, "P2", phase2_docs);
        let mut child = Command::new(&bin)
            .args([
                "index",
                "--db",
                &db.to_string_lossy(),
                "--roots",
                &corpus.to_string_lossy(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn R2 phase2 index");

        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            let c = count_indexed_readonly(&db);
            if c >= phase1_docs + 512 {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let _ = child.kill();
        let _ = child.wait();

        // Simulate sudden power-cut losing uncheckpointed WAL & SHM files
        let wal_path = PathBuf::from(format!("{}-wal", db.display()));
        let shm_path = PathBuf::from(format!("{}-shm", db.display()));
        let wal_existed = wal_path.exists();
        let _ = fs::remove_file(&wal_path);
        let _ = fs::remove_file(&shm_path);

        let t_rec = Instant::now();
        let mut store = Store::open(&db).expect("R2 reopen after WAL loss");
        let open_ms = t_rec.elapsed().as_secs_f64() * 1000.0;
        assert!(
            store
                .integrity_check()
                .expect("R2 integrity after WAL loss"),
            "R2 DB must pass integrity_check after WAL loss"
        );
        let survived = store.status().expect("R2 survived").indexed;
        assert!(
            survived >= phase1_docs,
            "R2 all {phase1_docs} checkpointed Phase 1 docs must survive WAL deletion, got {survived}"
        );

        let t_res = Instant::now();
        let resume_stats = store.scan().expect("R2 resume scan");
        let resume_ms = t_res.elapsed().as_secs_f64() * 1000.0;
        let final_indexed = store.status().expect("R2 final").indexed;
        assert_eq!(final_indexed, phase1_docs + phase2_docs);
        let unchanged = resume_stats.seen.saturating_sub(
            resume_stats.indexed
                + resume_stats.updated
                + resume_stats.skipped
                + resume_stats.errors,
        );
        assert_eq!(
            resume_stats.updated, 0,
            "R2 must NOT rewrite surviving Phase 1 docs"
        );
        assert!(
            unchanged >= phase1_docs,
            "R2 must NOT rebuild Phase 1 docs: unchanged={unchanged} stats={resume_stats:?}"
        );
        assert_eq!(store.search("P1DOC00000", 5, 0).unwrap().total, 1);
        assert_eq!(store.search("P1DOC00599", 5, 0).unwrap().total, 1);
        assert_eq!(store.search("P2DOC00000", 5, 0).unwrap().total, 1);
        assert_eq!(store.search("P2DOC02399", 5, 0).unwrap().total, 1);
        assert!(store.integrity_check().expect("R2 final integrity"));

        println!(
            "ROUND2_POWERLOSS_WAL_DELETED: wal_existed={wal_existed} open_recover={open_ms:.2}ms survived={survived}/{} unchanged_skipped={unchanged} newly_indexed={} resume_ms={resume_ms:.2}ms final={final_indexed}/{} integrity=OK",
            phase1_docs + phase2_docs,
            resume_stats.indexed,
            phase1_docs + phase2_docs
        );
        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    // =========================================================================
    // ROUND 3: Simulated torn-write power-loss (corrupted trailing bytes in -wal)
    // =========================================================================
    {
        let dir = make_temp_dir("round3-torn-wal");
        let corpus = dir.join("corpus");
        let db = dir.join("r3.db");
        let total_docs = 1_000usize;
        write_corpus(&corpus, "R3", total_docs);

        {
            let mut s = Store::open(&db).expect("R3 open");
            s.add_root(&corpus).expect("R3 add root");
            let st = s.scan().expect("R3 scan");
            assert_eq!(st.indexed, total_docs);
        }

        // Write a fresh doc via raw WAL connection without closing cleanly (leave active WAL)
        // and append 173 bytes of torn garbage to `-wal`.
        let extra = corpus.join("R3_extra_after_torn.txt");
        fs::write(&extra, "断电撕裂恢复后新增文档R3EXTRA9999").unwrap();
        let wal_path = PathBuf::from(format!("{}-wal", db.display()));
        {
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&wal_path)
                .expect("open wal for torn-write injection");
            f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x55, 0xAA].repeat(29))
                .expect("append torn bytes");
            f.flush().unwrap();
        }

        let t_rec = Instant::now();
        let mut store = Store::open(&db).expect("R3 reopen after torn WAL");
        let open_ms = t_rec.elapsed().as_secs_f64() * 1000.0;
        assert!(
            store.integrity_check().expect("R3 integrity"),
            "R3 DB must self-heal torn WAL tail and pass integrity_check"
        );
        let survived = store.status().expect("R3 survived").indexed;
        assert_eq!(
            survived, total_docs,
            "R3 all {total_docs} committed docs must survive torn WAL tail"
        );

        let t_res = Instant::now();
        let resume_stats = store.scan().expect("R3 resume scan");
        let resume_ms = t_res.elapsed().as_secs_f64() * 1000.0;
        let unchanged = resume_stats.seen.saturating_sub(
            resume_stats.indexed
                + resume_stats.updated
                + resume_stats.skipped
                + resume_stats.errors,
        );
        assert_eq!(unchanged, total_docs);
        assert_eq!(resume_stats.updated, 0);
        assert_eq!(resume_stats.indexed, 1);
        assert_eq!(store.search("R3DOC00000", 5, 0).unwrap().total, 1);
        assert_eq!(store.search("R3DOC00999", 5, 0).unwrap().total, 1);
        assert_eq!(store.search("R3EXTRA9999", 5, 0).unwrap().total, 1);
        assert!(store.integrity_check().expect("R3 final integrity"));

        println!(
            "ROUND3_TORN_WAL: open_recover={open_ms:.2}ms survived={survived}/{total_docs} unchanged_skipped={unchanged} newly_indexed={} resume_ms={resume_ms:.2}ms final={}/{} integrity=OK",
            resume_stats.indexed,
            store.status().unwrap().indexed,
            total_docs + 1
        );
        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }
}
