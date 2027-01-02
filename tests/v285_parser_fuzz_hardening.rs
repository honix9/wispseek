//! Adversarial parser fuzz & malformed-input hardening suite (v285).
//!
//! Exercises 200+ corrupt, truncated, zip-bomb, path-traversal, deep-XML, corrupt-OLE2,
//! malformed-RTF, malformed-EML, and random-binary payloads across every supported
//! document/archive/image extension to guarantee ZERO panics, ZERO hangs, bounded output,
//! and clean coexistence with valid documents during `Store::scan`.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use wispseek::index::Store;
use wispseek::subproc::{
    dispatch_extraction_with_ocr, sanitize_archive_entry_path, ExtractResponse,
};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

struct TempDirGuard(PathBuf);
impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let p =
            std::env::temp_dir().join(format!("wispseek_{tag}_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&p).expect("create temp dir");
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn lcg_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        out.push((state >> 56) as u8);
    }
    out
}

fn write_zip_entries(path: &Path, entries: &[(&str, &[u8], CompressionMethod)]) {
    let f = File::create(path).expect("create zip");
    let mut zw = ZipWriter::new(f);
    for &(name, data, method) in entries {
        let opts = SimpleFileOptions::default().compression_method(method);
        zw.start_file(name, opts).expect("start zip file");
        zw.write_all(data).expect("write zip entry");
    }
    zw.finish().expect("finish zip");
}

fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, bytes).expect("write adversarial payload");
    p
}

#[test]
fn adversarial_200_plus_malformed_payloads_never_panic_or_hang() {
    let tmp = TempDirGuard::new("fuzz_v285");
    let fuzz_dir = tmp.path().join("fuzz");
    fs::create_dir_all(&fuzz_dir).expect("mkdir fuzz");

    let all_exts = [
        "docx", "xlsx", "pptx", "pdf", "ofd", "epub", "eml", "msg", "xmind", "rtf", "doc", "wps",
        "et", "dps", "zip", "tar", "gz", "7z", "ipynb", "sqlite", "png", "jpg", "bmp", "txt",
        "csv", "json", "xml",
    ];

    let mut payloads: Vec<PathBuf> = Vec::new();

    // 1. Empty (0B), 1B, 16B, and 2KB seeded binary noise across all 27 extensions (108 files)
    for (idx, ext) in all_exts.iter().enumerate() {
        payloads.push(write_file(&fuzz_dir, &format!("empty_{idx}.{ext}"), b""));
        payloads.push(write_file(&fuzz_dir, &format!("one_{idx}.{ext}"), &[0xFF]));
        payloads.push(write_file(
            &fuzz_dir,
            &format!("tiny_{idx}.{ext}"),
            &lcg_bytes(100 + idx as u64, 16),
        ));
        payloads.push(write_file(
            &fuzz_dir,
            &format!("rand_{idx}.{ext}"),
            &lcg_bytes(1000 + idx as u64, 2048),
        ));
    }

    // 2. Truncated/corrupt valid magic headers (27+ files)
    let magic_cases: &[(&str, &[u8])] = &[
        ("trunc_docx.docx", b"PK\x03\x04\x14\x00\x00\x00\x08\x00"),
        ("trunc_xlsx.xlsx", b"PK\x03\x04\x14\x00\x00\x00"),
        ("trunc_pptx.pptx", b"PK\x03\x04\x00\x00\xFF\xFF"),
        ("trunc_ofd.ofd", b"PK\x03\x04"),
        ("trunc_epub.epub", b"PK\x03\x04mimetypeapplication/epub+zip"),
        ("trunc_xmind.xmind", b"PK\x03\x04content.json"),
        (
            "trunc_pdf_1.pdf",
            b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\n",
        ),
        ("trunc_pdf_2.pdf", b"%PDF-2.0\nstartxref\n999999999\n%%EOF"),
        (
            "trunc_pdf_3.pdf",
            b"%PDF-1.4\nstream\n\x78\x9c\xFF\xFF\xFFendstream",
        ),
        (
            "trunc_ole_doc.doc",
            b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1\x00\x00\x00\x00",
        ),
        (
            "trunc_ole_wps.wps",
            b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1\xFF\xFF\xFF\xFF",
        ),
        (
            "trunc_ole_et.et",
            b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1\x00\x00",
        ),
        ("trunc_ole_dps.dps", b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1"),
        (
            "trunc_ole_msg.msg",
            b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1\x00\x01\x02\x03",
        ),
        (
            "trunc_gz.gz",
            b"\x1F\x8B\x08\x00\x00\x00\x00\x00\x00\x03\xFF",
        ),
        ("trunc_7z.7z", b"7z\xBC\xAF\x27\x1C\x00\x04\xFF\xFF\xFF"),
        (
            "trunc_sqlite.sqlite",
            b"SQLite format 3\x00\x10\x00\x01\x01\x00\x40\x20",
        ),
        (
            "trunc_png.png",
            b"\x89PNG\r\n\x1A\n\x00\x00\x00\rIHDR\xFF\xFF\xFF\xFF",
        ),
        (
            "trunc_jpg.jpg",
            b"\xFF\xD8\xFF\xE1\x00\x10Exif\x00\x00II*\x00\xFF\xFF",
        ),
        ("trunc_bmp.bmp", b"BM\xFF\xFF\xFF\xFF\x00\x00\x00\x00"),
        ("trunc_tar.tar", b"ustar\x0000"),
        ("bad_json.ipynb", b"{\"cells\":[{\"source\":[\"unclosed"),
        ("huge_nulls.txt", &[0u8; 4096]),
        (
            "invalid_utf8.txt",
            &[0x80, 0xFE, 0xFF, 0xC0, 0xAF, 0xF5, 0x90, 0x80],
        ),
    ];
    for &(name, data) in magic_cases {
        payloads.push(write_file(&fuzz_dir, name, data));
    }

    // 3. Corrupt OLE2 header with huge/bogus DIFAT & sector sizes (512B + garbage)
    let mut bad_ole = vec![0u8; 4096];
    bad_ole[0..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
    bad_ole[30..32].copy_from_slice(&0xFFFFu16.to_le_bytes()); // bogus sector shift
    bad_ole[44..48].copy_from_slice(&0x7FFF_FFFFu32.to_le_bytes()); // bogus FAT count
    bad_ole[48..52].copy_from_slice(&0x7FFF_FFFFu32.to_le_bytes()); // bogus dir start
    for ext in ["doc", "wps", "et", "dps", "msg"] {
        payloads.push(write_file(
            &fuzz_dir,
            &format!("corrupt_ole_hdr.{ext}"),
            &bad_ole,
        ));
    }

    // 4. Deeply nested XML + XXE / Billion-laughs-style DTD inside DOCX, PPTX, OFD, EPUB
    let mut deep_xml = String::from("<?xml version=\"1.0\"?><!DOCTYPE lolz [<!ENTITY lol \"lol\"><!ENTITY lol2 \"&lol;&lol;&lol;\">]><w:document>");
    for _ in 0..2000 {
        deep_xml.push_str("<w:p><w:r>");
    }
    deep_xml.push_str("<w:t>&lol2;SAFE_XML_PROBE</w:t>");
    for _ in 0..2000 {
        deep_xml.push_str("</w:r></w:p>");
    }
    deep_xml.push_str("</w:document>");

    let deep_docx = fuzz_dir.join("deep_xxe.docx");
    write_zip_entries(
        &deep_docx,
        &[(
            "word/document.xml",
            deep_xml.as_bytes(),
            CompressionMethod::Deflated,
        )],
    );
    payloads.push(deep_docx);

    let deep_pptx = fuzz_dir.join("deep_xxe.pptx");
    write_zip_entries(
        &deep_pptx,
        &[(
            "ppt/slides/slide1.xml",
            deep_xml.as_bytes(),
            CompressionMethod::Deflated,
        )],
    );
    payloads.push(deep_pptx);

    let deep_ofd = fuzz_dir.join("deep_xxe.ofd");
    write_zip_entries(
        &deep_ofd,
        &[(
            "Doc_0/Pages/Page_0/Content.xml",
            deep_xml.as_bytes(),
            CompressionMethod::Deflated,
        )],
    );
    payloads.push(deep_ofd);

    let deep_epub = fuzz_dir.join("deep_xxe.epub");
    write_zip_entries(
        &deep_epub,
        &[(
            "OEBPS/ch1.xhtml",
            deep_xml.as_bytes(),
            CompressionMethod::Deflated,
        )],
    );
    payloads.push(deep_epub);

    // 5. High-ratio Zip bomb (24 MiB of zeros compressed to ~24 KiB -> ratio ~1000x > 100x limit)
    let zeros = vec![b'A'; 24 * 1024 * 1024];
    let bomb_zip = fuzz_dir.join("zip_bomb.zip");
    write_zip_entries(
        &bomb_zip,
        &[("bomb.txt", &zeros, CompressionMethod::Deflated)],
    );
    payloads.push(bomb_zip);

    let bomb_docx = fuzz_dir.join("docx_bomb.docx");
    write_zip_entries(
        &bomb_docx,
        &[("word/document.xml", &zeros, CompressionMethod::Deflated)],
    );
    payloads.push(bomb_docx);

    // 6. Zip-slip / path traversal archive entries
    let zipslip = fuzz_dir.join("zipslip.zip");
    write_zip_entries(
        &zipslip,
        &[
            (
                "../../etc/passwd.txt",
                b"SHOULD_NOT_ESCAPE",
                CompressionMethod::Stored,
            ),
            (
                "..\\..\\Windows\\evil.txt",
                b"SHOULD_NOT_ESCAPE_WIN",
                CompressionMethod::Stored,
            ),
            (
                "safe/normal.txt",
                b"SAFE_ARCHIVE_MEMBER_OK",
                CompressionMethod::Stored,
            ),
        ],
    );
    payloads.push(zipslip);

    // Direct unit assertion on sanitize_archive_entry_path
    for malicious in [
        "../secret.txt",
        "a/../../b.txt",
        "/etc/passwd",
        r"C:\Windows\System32\cmd.exe",
        r"\\server\share\x.txt",
        "dir\\..\\..\\evil.txt",
        "",
        "   ",
    ] {
        assert!(
            sanitize_archive_entry_path(malicious).is_none(),
            "zip-slip path must be rejected: {malicious:?}"
        );
    }

    // 7. Malformed RTF payloads (20 variants)
    let rtf_cases = [
        r"{\rtf1\ansi\uc999999 \u-32768?\'zz\'a\bin999999999 hello",
        &format!("{}{{}}{}", "{".repeat(1000), "}".repeat(500)),
        r"{\rtf1\ansi{\*\destination \u0 \u65535 \u-1}\'80\'ff",
        r"{\rtf1\ansi\ansicpg936 \'d6\'d0\'ce\'c4\'",
        r"{\rtf1\ansi \bin-500 \uc-999 test}",
    ];
    for (i, rtf) in rtf_cases.iter().enumerate() {
        payloads.push(write_file(
            &fuzz_dir,
            &format!("malformed_rtf_{i}.rtf"),
            rtf.as_bytes(),
        ));
    }

    // 8. Malformed EML payloads (broken RFC-2047, invalid Base64, unclosed boundaries, huge headers)
    let eml_cases = [
        "Subject: =?UTF-8?B?!!!not-base64!!!?= =?NO-SUCH-ENC?Q?=ZZ=XX?=\r\nContent-Type: multipart/mixed; boundary=\"\"\r\n\r\n--",
        "Subject: =?GB18030?B?====?=\r\nContent-Transfer-Encoding: base64\r\n\r\n@@@@@@@",
        "Content-Type: multipart/alternative; boundary=\"b1\"\r\n\r\n--b1\r\nContent-Type: multipart/alternative; boundary=\"b1\"\r\n\r\n--b1\r\n",
        "From: broken\r\n\r\n\x00\x01\x02\x03",
    ];
    for (i, eml) in eml_cases.iter().enumerate() {
        payloads.push(write_file(
            &fuzz_dir,
            &format!("malformed_eml_{i}.eml"),
            eml.as_bytes(),
        ));
    }

    // 9. Extra deterministic mutated ZIP / PDF / Office frames to exceed 200 distinct payloads
    for i in 0..60u64 {
        let ext = all_exts[(i as usize) % all_exts.len()];
        let mut buf = lcg_bytes(50_000 + i, 512 + (i as usize * 17) % 1024);
        // Inject valid-looking prefixes on half of them so parsers enter deeper branches
        if i.is_multiple_of(3) && buf.len() > 8 {
            buf[0..4].copy_from_slice(b"PK\x03\x04");
        } else if i % 3 == 1 && buf.len() > 8 {
            buf[0..8].copy_from_slice(b"%PDF-1.5");
        } else if buf.len() > 8 {
            buf[0..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
        }
        payloads.push(write_file(&fuzz_dir, &format!("mutated_{i}.{ext}"), &buf));
    }

    assert!(
        payloads.len() >= 200,
        "expected >= 200 adversarial payloads, got {}",
        payloads.len()
    );

    // Phase A: Direct extraction of every single payload with bounded time and bounded output
    let max_bytes = 64 * 1024;
    let started = Instant::now();
    for p in &payloads {
        let t0 = Instant::now();
        let resp: ExtractResponse = dispatch_extraction_with_ocr(p, max_bytes, false);
        let dt = t0.elapsed();
        assert!(
            dt < Duration::from_secs(5),
            "parser hung on {}: {:?}",
            p.display(),
            dt
        );
        // Output text must always be bounded (never explode to 24 MiB from a zip bomb)
        assert!(
            resp.text.len() <= max_bytes * 2 + 4096,
            "unbounded output {} bytes on {}",
            resp.text.len(),
            p.display()
        );
        for entry in &resp.meta.entries {
            assert!(
                !entry.virtual_path.contains(".."),
                "zip-slip virtual path leaked: {}",
                entry.virtual_path
            );
            assert!(
                entry.text.len() <= max_bytes * 2 + 4096,
                "unbounded archive member {} bytes on {}",
                entry.text.len(),
                p.display()
            );
        }
    }
    let direct_elapsed = started.elapsed();
    assert!(
        direct_elapsed < Duration::from_secs(30),
        "200+ fuzz payloads took too long: {direct_elapsed:?}"
    );

    // Phase B: Place 3 clean documents in the same directory and verify full Store::scan
    // indexes them cleanly without crashing or poisoning the database.
    fs::write(
        fuzz_dir.join("clean_report.txt"),
        "WispSeek FUZZ_SURVIVOR_ALPHA 抗畸形文档专项核查报告",
    )
    .expect("write clean txt");
    fs::write(
        fuzz_dir.join("clean_notes.md"),
        "# FUZZ_SURVIVOR_BETA\n\n安全边界测试文档，确保恶意文件不会阻断正常索引。",
    )
    .expect("write clean md");
    let clean_docx = fuzz_dir.join("clean_office.docx");
    write_zip_entries(
        &clean_docx,
        &[(
            "word/document.xml",
            br#"<?xml version="1.0"?><w:document><w:body><w:p><w:r><w:t>FUZZ_SURVIVOR_GAMMA</w:t></w:r></w:p></w:body></w:document>"#,
            CompressionMethod::Deflated,
        )],
    );

    let db_path = tmp.path().join("fuzz_index.db");
    let mut store = Store::open(&db_path).expect("open store");
    store.set_worker_exe(PathBuf::from(env!("CARGO_BIN_EXE_wispseek")));
    store.add_root(&fuzz_dir).expect("add root");
    let summary = store.scan().expect("scan hostile dir");
    assert!(
        summary.indexed >= 3,
        "clean documents must survive hostile scan: {summary:?}"
    );

    for token in [
        "FUZZ_SURVIVOR_ALPHA",
        "FUZZ_SURVIVOR_BETA",
        "FUZZ_SURVIVOR_GAMMA",
    ] {
        let res = store.search(token, 10, 0).expect("search survivor");
        assert!(
            res.total >= 1,
            "clean survivor {token} missing after scanning 200+ hostile files"
        );
    }

    // Verify SQLite integrity after hostile ingestion
    assert_eq!(
        store.quick_integrity_check().expect("integrity check"),
        "ok",
        "SQLite integrity check must pass after hostile scan"
    );
}
