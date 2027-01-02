//! End-to-end extraction, indexing, retrieval, and honest `unsupported`/`encrypted` reporting
//! across `.ofd`, `.wps`, `.et`, `.dps`, `.eml`, `.msg`, and `.epub`.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use wispseek::index::Store;
use wispseek::subproc::dispatch_extraction;

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek-v215-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_zip(path: &Path, files: &[(&str, &[u8])]) {
    let f = File::create(path).expect("create zip");
    let mut zw = zip::ZipWriter::new(f);
    let opts = zip::write::SimpleFileOptions::default();
    for &(name, data) in files {
        zw.start_file(name, opts).expect("start entry");
        zw.write_all(data).expect("write entry");
    }
    zw.finish().expect("finish zip");
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn utf16le_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2 + 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn write_ole_msg(path: &Path, streams: &[(&str, Vec<u8>)]) {
    let mut comp = cfb::create(path).expect("create cfb msg");
    for (name, data) in streams {
        let mut st = comp.create_stream(name).expect("create stream");
        st.write_all(data).expect("write stream");
    }
    comp.flush().expect("flush msg");
}

fn write_ole_legacy_dps(path: &Path, slide_text: &str) {
    // PowerPoint Binary Record Header (8 bytes): recVerInstance(u16)=0, recType(u16)=0x0FA0 (TextCharsAtom), recLen(u32)
    let mut payload = Vec::new();
    for u in slide_text.encode_utf16() {
        payload.extend_from_slice(&u.to_le_bytes());
    }
    let mut stream = Vec::with_capacity(8 + payload.len());
    stream.extend_from_slice(&0u16.to_le_bytes());
    stream.extend_from_slice(&0x0FA0u16.to_le_bytes());
    stream.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    stream.extend_from_slice(&payload);

    let mut comp = cfb::create(path).expect("create cfb dps");
    let mut st = comp
        .create_stream("/PowerPoint Document")
        .expect("create ppt stream");
    st.write_all(&stream).expect("write ppt stream");
    comp.flush().expect("flush dps");
}

#[test]
fn all_seven_office_email_ebook_formats_index_and_search_end_to_end() {
    let dir = make_temp_dir("all7");
    let corpus = dir.join("corpus");
    fs::create_dir_all(&corpus).unwrap();

    // 1. .ofd (GB/T 33190-2016 multi-page government official document)
    write_zip(
        &corpus.join("红头政务通知.ofd"),
        &[
            (
                "OFD.xml",
                br#"<?xml version="1.0" encoding="UTF-8"?><ofd:OFD/>"#,
            ),
            (
                "Doc_0/Pages/Page_0/Content.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content><ofd:Layer>
    <ofd:TextObject><ofd:TextCode>辽宁省港口政务公文电子印章归档规范</ofd:TextCode></ofd:TextObject>
  </ofd:Layer></ofd:Content>
</ofd:Page>"#
                    .as_bytes(),
            ),
            (
                "Doc_0/Pages/Page_1/Content.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content><ofd:Layer>
    <ofd:TextObject><ofd:TextCode>第二页包含唯一核验码OFD2027ALPHA</ofd:TextCode></ofd:TextObject>
  </ofd:Layer></ofd:Content>
</ofd:Page>"#
                    .as_bytes(),
            ),
        ],
    );

    // 2. .wps (modern WPS OOXML Writer)
    write_zip(
        &corpus.join("工作汇报.wps"),
        &[(
            "word/document.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body><w:p><w:r><w:t>金山文字原生格式专项巡检摘要WPS2027BETA</w:t></w:r></w:p></w:body>
</w:document>"#
                .as_bytes(),
        )],
    );

    // 3. .et (modern WPS OOXML Spreadsheet)
    write_zip(
        &corpus.join("财务明细.et"),
        &[
            (
                "xl/sharedStrings.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <si><t>金山表格季度预算核对清单ET2027GAMMA</t></si>
</sst>"#
                    .as_bytes(),
            ),
            (
                "xl/worksheets/sheet1.xml",
                br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData><row><c t="s"><v>0</v></c></row></sheetData>
</worksheet>"#,
            ),
        ],
    );

    // 4a. .dps (modern WPS OOXML Presentation)
    write_zip(
        &corpus.join("汇报演示.dps"),
        &[(
            "ppt/slides/slide1.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>金山演示安全生产培训课件DPS2027DELTA</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld>
</p:sld>"#
                .as_bytes(),
        )],
    );
    // 4b. .dps (legacy OLE2 binary presentation)
    write_ole_legacy_dps(
        &corpus.join("旧版演示.dps"),
        "旧版二进制金山演示文稿OLE2DPS2027",
    );

    // 5. .eml (real Chinese MIME multipart email with RFC 2047 Subject + Base64 UTF-8 + QP HTML + binary attachment)
    let subj_b64 = encode_base64("关于年度审计对账函的回复".as_bytes());
    let body_b64 =
        encode_base64("正文采用Base64编码的中文邮件内容EML2027EPSILON，请查收。".as_bytes());
    let eml_content = format!(
        "From: =?UTF-8?B?{}?= <finance@example.com>\r\n\
         To: audit@example.com\r\n\
         Subject: =?UTF-8?B?{subj_b64}?=\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"BOUND42\"\r\n\
         \r\n\
         --BOUND42\r\n\
         Content-Type: text/plain; charset=\"utf-8\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         {body_b64}\r\n\
         --BOUND42\r\n\
         Content-Type: text/html; charset=\"utf-8\"\r\n\
         Content-Transfer-Encoding: quoted-printable\r\n\
         \r\n\
         <html><body><p>HTML=E8=A1=A5=E5=85=85=E8=AF=B4=E6=98=8E</p></body></html>\r\n\
         --BOUND42\r\n\
         Content-Type: application/octet-stream; name=\"bin.dat\"\r\n\
         Content-Disposition: attachment; filename=\"bin.dat\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         U0tJUE1FQklOQVJZQVRUQUNITUVOVA==\r\n\
         --BOUND42--\r\n",
        encode_base64("财务部张经理".as_bytes())
    );
    fs::write(corpus.join("审计回复.eml"), eml_content).unwrap();

    // 6a. .msg (Outlook OLE2 Unicode Subject + Plain Body)
    write_ole_msg(
        &corpus.join("会议邀请.msg"),
        &[
            (
                "/__substg1.0_0037001F",
                utf16le_bytes("港口调度例会通知MSG2027ZETA"),
            ),
            ("/__substg1.0_0C1A001F", utf16le_bytes("调度中心")),
            (
                "/__substg1.0_1000001F",
                utf16le_bytes("请各泊位负责同志于周三上午九点准时参会。"),
            ),
        ],
    );
    // 6b. .msg (Outlook OLE2 HTML-only body, no plain body stream)
    write_ole_msg(
        &corpus.join("纯网页邮件.msg"),
        &[
            ("/__substg1.0_0037001F", utf16le_bytes("合规风控提醒")),
            (
                "/__substg1.0_1013001F",
                utf16le_bytes(
                    "<html><body><div>仅含HTML正文的邮件内容MSGHTML2027</div></body></html>",
                ),
            ),
        ],
    );

    // 7. .epub (EPUB 3 Chinese e-book)
    write_zip(
        &corpus.join("港口管理实务.epub"),
        &[
            ("mimetype", b"application/epub+zip"),
            (
                "OEBPS/ch1.xhtml",
                r#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><body>
<h1>第一章 现代化集装箱码头作业</h1>
<p>本书系统梳理了智慧港口调度与堆场优化策略EPUB2027ETA。</p>
</body></html>"#
                    .as_bytes(),
            ),
        ],
    );

    // Index all 9 real samples through Store::scan()
    let db_path = dir.join("formats.db");
    let mut store = Store::open(&db_path).unwrap();
    store.set_worker_exe(PathBuf::from(env!("CARGO_BIN_EXE_wispseek")));
    store.add_root(&corpus).unwrap();
    let stats = store.scan().unwrap();
    assert_eq!(stats.errors, 0, "all 9 valid samples must index cleanly");
    assert_eq!(stats.indexed, 9);

    let checks: &[(&str, &str)] = &[
        ("OFD2027ALPHA", "红头政务通知.ofd"),
        ("电子印章归档规范", "红头政务通知.ofd"),
        ("WPS2027BETA", "工作汇报.wps"),
        ("ET2027GAMMA", "财务明细.et"),
        ("DPS2027DELTA", "汇报演示.dps"),
        ("OLE2DPS2027", "旧版演示.dps"),
        ("年度审计对账函", "审计回复.eml"),
        ("EML2027EPSILON", "审计回复.eml"),
        ("补充说明", "审计回复.eml"),
        ("MSG2027ZETA", "会议邀请.msg"),
        ("MSGHTML2027", "纯网页邮件.msg"),
        ("EPUB2027ETA", "港口管理实务.epub"),
    ];
    for &(query, expected_file) in checks {
        let res = store.search(query, 10, 0).expect("search format");
        assert!(
            res.hits.iter().any(|h| h.path.ends_with(expected_file)),
            "query '{query}' must hit '{expected_file}', got {:?}",
            res.hits.iter().map(|h| &h.path).collect::<Vec<_>>()
        );
    }

    // Binary attachment base64 payload in .eml must NOT pollute FTS index
    let noise = store.search("SKIPMEBINARYATTACHMENT", 10, 0).unwrap();
    assert_eq!(noise.total, 0);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unsupported_and_encrypted_edge_formats_report_honest_reasons() {
    let dir = make_temp_dir("unsupported");

    // 1. Scanned / image-only OFD (zero TextCode) -> unsupported
    let scanned_ofd = dir.join("扫描件.ofd");
    write_zip(
        &scanned_ofd,
        &[(
            "Doc_0/Pages/Page_0/Content.xml",
            br#"<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016"><ofd:Content><ofd:Layer><ofd:ImageObject ID="1" ResourceID="2"/></ofd:Layer></ofd:Content></ofd:Page>"#,
        )],
    );
    let r_ofd = dispatch_extraction(&scanned_ofd, 64 * 1024);
    assert!(!r_ofd.ok);
    assert_eq!(r_ofd.error.as_ref().unwrap().kind, "unsupported");

    // 2. DRM-encrypted EPUB -> unsupported
    let drm_epub = dir.join("加密电子书.epub");
    write_zip(
        &drm_epub,
        &[
            (
                "META-INF/encryption.xml",
                br#"<encryption><EncryptedData><CipherData><CipherReference URI="OEBPS/ch1.xhtml"/></CipherData></EncryptedData></encryption>"#,
            ),
            ("OEBPS/ch1.xhtml", b"encrypted-ciphertext"),
        ],
    );
    let r_epub = dispatch_extraction(&drm_epub, 64 * 1024);
    assert!(!r_epub.ok);
    assert_eq!(r_epub.error.as_ref().unwrap().kind, "unsupported");

    // 3. S/MIME encrypted EML -> unsupported
    let smime_eml = dir.join("加密邮件.eml");
    fs::write(
        &smime_eml,
        "Content-Type: application/pkcs7-mime; smime-type=enveloped-data\r\nContent-Transfer-Encoding: base64\r\n\r\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8A\r\n",
    )
    .unwrap();
    let r_eml = dispatch_extraction(&smime_eml, 64 * 1024);
    assert!(!r_eml.ok);
    assert_eq!(r_eml.error.as_ref().unwrap().kind, "unsupported");

    // 4. S/MIME encrypted Outlook MSG -> unsupported
    let smime_msg = dir.join("加密Outlook.msg");
    write_ole_msg(
        &smime_msg,
        &[("/__substg1.0_001A001F", utf16le_bytes("IPM.Note.SMIME"))],
    );
    let r_msg = dispatch_extraction(&smime_msg, 64 * 1024);
    assert!(!r_msg.ok);
    assert_eq!(r_msg.error.as_ref().unwrap().kind, "unsupported");

    let _ = fs::remove_dir_all(&dir);
}
