//! Regression suite for P1.3: Offline incremental OCR for images & scanned PDFs.
//!
//! Verifies:
//! 1) Offline OCR is OFF by default (`EnabledFormats::default().image_ocr == false`).
//! 2) With default settings, images and image-only scanned PDFs do NOT invoke OCR:
//!    - Filenames remain searchable in FTS5;
//!    - Scanned PDFs are cleanly recorded as `skipped (ocr_disabled)` rather than `error`;
//!    - Regular text-based PDFs continue indexing normally.
//! 3) Enabling `enable_image_ocr = true` and running an incremental `scan()` (without touching
//!    file mtimes or rebuilding the DB) backfills ONLY the skipped image/scanned PDF files into FTS5.
//! 4) A subsequent incremental `scan()` is strictly idempotent (`indexed == 0 && updated == 0`).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use wispseek::index::{EnabledFormats, Store};

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek-v170-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Builds a minimal valid 1-page PDF containing NO embedded text objects (simulating a scanned PDF).
fn write_image_only_pdf(path: &Path) {
    let pdf = b"%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R >> endobj\n\
4 0 obj << /Length 0 >> stream\n\nendstream endobj\n\
xref\n\
0 5\n\
0000000000 65535 f \n\
0000000009 00000 n \n\
0000000058 00000 n \n\
0000000115 00000 n \n\
0000000202 00000 n \n\
trailer << /Size 5 /Root 1 0 R >>\n\
startxref\n\
254\n\
%%EOF\n";
    fs::write(path, pdf).expect("write image-only pdf");
}

#[cfg(windows)]
fn render_text_png_and_scanned_pdf(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    use std::process::Command;

    let png_path = dir.join("ocr_notice_card.png");
    let jpg_path = dir.join("_tmp_scan.jpg");
    let pdf_path = dir.join("scanned_contract_memo.pdf");

    let ps = format!(
        r#"
Add-Type -AssemblyName System.Drawing
$bmp = New-Object System.Drawing.Bitmap(900, 260)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.Clear([System.Drawing.Color]::White)
$font = New-Object System.Drawing.Font("Microsoft YaHei", 32, [System.Drawing.FontStyle]::Bold)
$brush = [System.Drawing.Brushes]::Black
$g.DrawString("OCR_TEST_ALPHA 2027", $font, $brush, 40, 40)
$g.DrawString("WISPSEEK OFFLINE SCAN", $font, $brush, 40, 120)
$g.Dispose()
$bmp.Save('{}', [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Save('{}', [System.Drawing.Imaging.ImageFormat]::Jpeg)
$bmp.Dispose()
"#,
        png_path.to_string_lossy().replace('\'', "''"),
        jpg_path.to_string_lossy().replace('\'', "''"),
    );

    let ok = Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok || !png_path.exists() || !jpg_path.exists() {
        return None;
    }

    // Wrap the JPEG as a genuine image-only PDF page (zero text operators).
    let jpg = fs::read(&jpg_path).ok()?;
    let _ = fs::remove_file(&jpg_path);
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets = vec![0usize];
    let push_obj = |buf: &mut Vec<u8>, offs: &mut Vec<usize>, body: &[u8]| {
        offs.push(buf.len());
        buf.extend_from_slice(body);
    };
    push_obj(
        &mut pdf,
        &mut offsets,
        b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n",
    );
    push_obj(
        &mut pdf,
        &mut offsets,
        b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n",
    );
    push_obj(
        &mut pdf,
        &mut offsets,
        b"3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 900 260] /Resources << /XObject << /Im0 4 0 R >> >> /Contents 5 0 R >> endobj\n",
    );
    offsets.push(pdf.len());
    pdf.extend_from_slice(
        format!(
            "4 0 obj << /Type /XObject /Subtype /Image /Width 900 /Height 260 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /Length {} >> stream\n",
            jpg.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&jpg);
    pdf.extend_from_slice(b"\nendstream endobj\n");
    let content = b"q 900 0 0 260 0 0 cm /Im0 Do Q\n";
    push_obj(
        &mut pdf,
        &mut offsets,
        format!(
            "5 0 obj << /Length {} >> stream\n{}endstream endobj\n",
            content.len(),
            std::str::from_utf8(content).unwrap()
        )
        .as_bytes(),
    );
    let xref_pos = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for off in offsets.iter().skip(1) {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer << /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    fs::write(&pdf_path, &pdf).ok()?;
    Some((png_path, pdf_path))
}

#[test]
fn offline_ocr_defaults_to_off_and_backfills_incrementally_when_enabled() {
    assert!(
        !EnabledFormats::default().image_ocr,
        "offline OCR must be OFF by default"
    );

    let root = make_temp_dir("ocr-toggle");
    let db_dir = make_temp_dir("ocr-toggle-db");
    let txt_path = root.join("ordinary_note.txt");
    fs::write(&txt_path, "regular plain text document baseline").expect("write txt");

    #[cfg(windows)]
    let generated = render_text_png_and_scanned_pdf(&root);
    #[cfg(not(windows))]
    let generated: Option<(PathBuf, PathBuf)> = None;

    let scanned_pdf = if let Some((_, ref pdf)) = generated {
        pdf.clone()
    } else {
        let fallback_pdf = root.join("scanned_contract_memo.pdf");
        write_image_only_pdf(&fallback_pdf);
        fallback_pdf
    };

    let mut store = Store::open(db_dir.join("ocr.db")).expect("open db");
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_wispseek"));
    store.set_worker_exe(exe.clone());
    store.set_min_image_bytes(0);
    store.add_root(&root).expect("add root");

    // 1. Default scan (OCR OFF): plain text indexes, scanned PDF & image are skipped (not error),
    //    and filenames are still searchable.
    assert!(!store.enabled_formats().image_ocr);
    let s1 = store.scan().expect("initial scan with ocr off");
    assert_eq!(
        s1.indexed, 1,
        "only plain text should be body-indexed when OCR is off"
    );
    assert_eq!(
        s1.errors, 0,
        "OCR-disabled scanned PDF must be skipped, not error"
    );
    assert!(
        s1.skipped >= 1,
        "scanned PDF should be skipped when OCR is off"
    );

    let issues = store.list_issue_files(20).expect("list issues");
    let pdf_issue = issues
        .iter()
        .find(|it| Path::new(&it.path) == scanned_pdf.as_path())
        .expect("scanned PDF should appear in skipped issue metadata");
    assert_eq!(pdf_issue.error_kind, "ocr_disabled");

    // Filenames remain searchable even while OCR is off.
    let name_hit = store
        .search("scanned_contract_memo", 10, 0)
        .expect("filename search");
    assert_eq!(name_hit.total, 1);

    // Body OCR text is NOT indexed while OCR is off.
    let body_off = store
        .search("WISPSEEK OFFLINE SCAN", 10, 0)
        .expect("ocr off search");
    assert_eq!(body_off.total, 0);

    // 2. Turn OCR ON via settings and run incremental scan (WITHOUT touching mtime or rebuilding).
    store
        .set_setting("enable_image_ocr", "true")
        .expect("enable ocr");
    assert!(store.enabled_formats().image_ocr);

    let s2 = store.scan().expect("incremental backfill scan with ocr on");
    #[cfg(windows)]
    if let Some((ref png_path, _)) = generated {
        // Verify whether host Windows has an English WinRT OCR pack installed.
        let probe = wispseek::subproc::run_subprocess_extract_with_ocr(
            &exe,
            png_path,
            64 * 1024,
            std::time::Duration::from_secs(15),
            true,
        )
        .expect("probe ocr worker");
        if probe.ok && probe.text.to_ascii_uppercase().contains("WISPSEEK") {
            assert!(
                s2.updated >= 2,
                "expected incremental OCR backfill of both PNG and scanned PDF, got {s2:?}"
            );
            let ocr_hits = store
                .search("WISPSEEK OFFLINE SCAN", 10, 0)
                .expect("search backfilled ocr text");
            assert!(
                ocr_hits.total >= 2,
                "expected both PNG and scanned PDF searchable via FTS5 after incremental OCR backfill, got {}",
                ocr_hits.total
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = s2;
    }

    // 3. Third incremental scan must be completely idempotent (zero re-OCR work).
    let s3 = store.scan().expect("idempotent scan after backfill");
    assert_eq!(s3.indexed, 0);
    assert_eq!(s3.updated, 0);

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&db_dir);
}
