//! Breakthrough B: Deep Chinese Office Parser Coverage (DOCX comments/endnotes/SmartArt/br/tab,
//! PPTX speaker notes/comments/SmartArt, XLSX cell comments, and EML RFC-2047 UTF-8/Base64).

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use wispseek::index::Store;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek_b_parsers_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn write_zip(path: &Path, entries: &[(&str, &str)]) {
    let f = File::create(path).expect("create zip");
    let mut z = ZipWriter::new(f);
    let opts = SimpleFileOptions::default();
    for (name, body) in entries {
        z.start_file(*name, opts).expect("start entry");
        z.write_all(body.as_bytes()).expect("write entry");
    }
    z.finish().expect("finish zip");
}

#[test]
fn office_parsers_extract_comments_endnotes_speaker_notes_smartart_and_eml_rfc2047() {
    let root = make_temp_dir("deep");
    let docs = root.join("docs");
    fs::create_dir_all(&docs).expect("mkdir docs");

    // 1) DOCX with <w:br/>, <w:tab/>, header, comments.xml, endnotes.xml, and SmartArt diagram
    write_zip(
        &docs.join("红头制度评审稿.docx"),
        &[
            (
                "word/document.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
                <w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
                  <w:body>
                    <w:p><w:r><w:t>第一条</w:t><w:tab/><w:t>港口合规管理</w:t><w:br/><w:t>软换行独立段落</w:t></w:r></w:p>
                  </w:body>
                </w:document>"#,
            ),
            (
                "word/header1.xml",
                r#"<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:p><w:r><w:t>丹港纪发2026页眉编号</w:t></w:r></w:p></w:hdr>"#,
            ),
            (
                "word/comments.xml",
                r#"<w:comments xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:comment w:id="1" w:author="分管领导"><w:p><w:r><w:t>领导批注：请补充招标限额条款</w:t></w:r></w:p></w:comment></w:comments>"#,
            ),
            (
                "word/endnotes.xml",
                r#"<w:endnotes xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:endnote w:id="1"><w:p><w:r><w:t>尾注说明：参照国资委2026号指引</w:t></w:r></w:p></w:endnote></w:endnotes>"#,
            ),
            (
                "word/diagrams/data1.xml",
                r#"<dgm:dataModel xmlns:dgm="http://schemas.openxmlformats.org/drawingml/2006/diagram" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:t>SmartArt审批节点：纪检监察室复核</a:t></dgm:dataModel>"#,
            ),
        ],
    );

    // 2) PPTX with slide + speaker notes + comment + SmartArt
    write_zip(
        &docs.join("年度汇报演示.pptx"),
        &[
            (
                "ppt/slides/slide1.xml",
                r#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:t>2026年度工作汇报主标题</a:t></p:sld>"#,
            ),
            (
                "ppt/notesSlides/notesSlide1.xml",
                r#"<p:notes xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:t>演讲者口播备注：重点强调吞吐量同比增长18%</a:t></p:notes>"#,
            ),
            (
                "ppt/comments/comment1.xml",
                r#"<p:cmLst xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:cm><p:text>PPT审稿意见：更新第三页图表口径</p:text></p:cm></p:cmLst>"#,
            ),
            (
                "ppt/diagrams/data1.xml",
                r#"<dgm:dataModel xmlns:dgm="http://schemas.openxmlformats.org/drawingml/2006/diagram" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:t>战略推进流程图：智慧港口一期</a:t></dgm:dataModel>"#,
            ),
        ],
    );

    // 3) XLSX with worksheet + cell comment (`xl/comments1.xml`)
    write_zip(
        &docs.join("预算核对表.xlsx"),
        &[
            (
                "[Content_Types].xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/></Types>"#,
            ),
            (
                "_rels/.rels",
                r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="预算明细" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>"#,
            ),
            (
                "xl/sharedStrings.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="2" uniqueCount="2"><si><t>项目名称</t></si><si><t>岸桥改造工程</t></si></sst>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row><c r="A1" t="s"><v>0</v></c></row><row><c r="A2" t="s"><v>1</v></c></row></sheetData></worksheet>"#,
            ),
            (
                "xl/comments1.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><comments xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><commentList><comment ref="A2"><text><t>财务复核批注：需补附立项批复扫描件</t></text></comment></commentList></comments>"#,
            ),
        ],
    );

    // 4) EML with RFC-2047 UTF-8 Base64 subject (`紧急整改通知`) + Base64 UTF-8 body
    // `紧急整改通知` in UTF-8 Base64 = `57Sn5oCl5pW05pS56YCa55+l`
    // `请各科室本周五前反馈整改台账` in UTF-8 Base64 = `6K+35ZCE56eR5a6k5pys5ZGo5LqU5YmN5Y+N6aaI5pW05pS55Y+w6LSm`
    fs::write(
        docs.join("audit_notice.eml"),
        "From: audit@example.com\r\n\
         To: team@example.com\r\n\
         Subject: =?UTF-8?B?57Sn5oCl5pW05pS56YCa55+l?=\r\n\
         Content-Type: text/plain; charset=UTF-8\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n\
         6K+35ZCE56eR5a6k5pys5ZGo5LqU5YmN5Y+N6aaI5pW05pS55Y+w6LSm\r\n",
    )
    .expect("write eml");

    let db = root.join("parsers.db");
    let mut store = Store::open(&db).expect("open");
    store.set_worker_exe(PathBuf::from(env!("CARGO_BIN_EXE_wispseek")));
    store.add_root(&docs).expect("add root");
    let stats = store.scan().expect("scan");
    assert_eq!(stats.indexed, 4, "all 4 rich office/mail files must index");

    // Verify DOCX comments, endnotes, header, SmartArt, and soft-break separation
    for q in [
        "丹港纪发2026页眉编号",
        "招标限额条款",
        "国资委2026号指引",
        "纪检监察室复核",
        "软换行独立段落",
    ] {
        let r = store.search(q, 5, 0).expect("docx search");
        assert_eq!(r.total, 1, "DOCX query `{q}` must recall");
    }

    // Verify PPTX slide, speaker notes, comments, and SmartArt
    for q in [
        "年度工作汇报主标题",
        "吞吐量同比增长18%",
        "更新第三页图表口径",
        "智慧港口一期",
    ] {
        let r = store.search(q, 5, 0).expect("pptx search");
        assert_eq!(r.total, 1, "PPTX query `{q}` must recall");
    }

    // Verify XLSX sheet cell + cell comment
    for q in ["岸桥改造工程", "补附立项批复扫描件"] {
        let r = store.search(q, 5, 0).expect("xlsx search");
        assert_eq!(r.total, 1, "XLSX query `{q}` must recall");
    }

    // Verify EML RFC-2047 Chinese subject + Base64 body
    for q in ["紧急整改通知", "反馈整改台账"] {
        let r = store.search(q, 5, 0).expect("eml search");
        assert_eq!(r.total, 1, "EML query `{q}` must recall");
    }

    drop(store);
    let _ = fs::remove_dir_all(&root);
}
