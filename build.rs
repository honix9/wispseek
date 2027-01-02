//! Embeds the multi-resolution WispSeek Windows icon (`assets/wispseek.ico`) into Windows binaries
//! using the Windows SDK `rc.exe` with zero third-party build dependencies.

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=data/cjk_lexicon.txt");
    println!("cargo:rerun-if-changed=assets/wispseek.rc");
    println!("cargo:rerun-if-changed=assets/wispseek.ico");
    println!("cargo:rerun-if-changed=assets/wispseek.manifest");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap_or_default());
    generate_cjk_lexicon(&manifest_dir, &out_dir);

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let rc_file = manifest_dir.join("assets").join("wispseek.rc");
    if !rc_file.is_file() {
        return;
    }

    let Some(rc_exe) = find_rc_exe() else {
        return;
    };

    let res_file = out_dir.join("wispseek.res");

    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_file)
        .arg(&rc_file)
        .status();

    if let Ok(st) = status {
        if st.success() && res_file.is_file() {
            println!("cargo:rustc-link-arg-bins={}", res_file.display());
        }
    }
}

/// Generates a compile-time sorted, deduplicated `.rodata` slice (`OUT_DIR/cjk_lexicon.rs`)
/// from `data/cjk_lexicon.txt` so `cjk_seg` requires zero heap allocation even on first query.
fn generate_cjk_lexicon(manifest_dir: &Path, out_dir: &Path) {
    let lex_path = manifest_dir.join("data").join("cjk_lexicon.txt");
    let raw = fs::read_to_string(&lex_path).unwrap_or_else(|e| {
        panic!("failed to read {}: {e}", lex_path.display());
    });
    let mut words: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
        .collect();
    words.sort_unstable();
    words.dedup();

    let dest = out_dir.join("cjk_lexicon.rs");
    let mut f = fs::File::create(&dest).unwrap_or_else(|e| {
        panic!("failed to create {}: {e}", dest.display());
    });
    writeln!(f, "const CJK_LEXICON: &[&str] = &[").expect("write header");
    for w in words {
        writeln!(f, "    {w:?},").expect("write word");
    }
    writeln!(f, "];").expect("write footer");
}

fn find_rc_exe() -> Option<PathBuf> {
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join("rc.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let kits_root = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = std::fs::read_dir(kits_root) {
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        versions.sort();
        for dir in versions.into_iter().rev() {
            let cand = dir.join("x64").join("rc.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}
