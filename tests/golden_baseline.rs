//! WispSeek Golden Baseline Suite (Step 2 — Reproducible Recall, Incremental & Mutation Gate).
//!
//! Programmatically generates a deterministic multi-format corpus (DOCX, WPS, XLSX, OFD, PDF,
//! Chinese Markdown/Text noise traps, and Rust/TypeScript/Python code files) and verifies:
//!   1. Chinese phrase recall & cross-boundary/cross-punctuation precision across all formats.
//!   2. Incremental update lifecycle (0-change idempotency, modify old->new with zero stale ghosts, add).
//!   3. File rename, directory move, and deletion convergence with SQLite integrity check.
//!
//! Run solo before any tokenizer or index change:
//!   `cargo test --test golden_baseline -- --nocapture`

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use wispseek::index::{SearchFilter, Store};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek-golden-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_ooxml_word_doc(path: &Path, paragraphs: &[&str]) {
    let f = File::create(path).expect("create docx/wps");
    let mut z = ZipWriter::new(f);
    let opts = SimpleFileOptions::default();
    z.start_file("[Content_Types].xml", opts).expect("ct");
    z.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#,
    )
    .expect("ct write");
    z.start_file("word/document.xml", opts).expect("doc");
    let mut body = String::new();
    for p in paragraphs {
        body.push_str("<w:p><w:r><w:t>");
        body.push_str(p);
        body.push_str("</w:t></w:r></w:p>");
    }
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>{body}</w:body>
</w:document>"#
    );
    z.write_all(xml.as_bytes()).expect("doc write");
    z.finish().expect("finish docx/wps");
}

fn write_minimal_xlsx(path: &Path, shared_strings: &[&str]) {
    let f = File::create(path).expect("create xlsx");
    let mut z = ZipWriter::new(f);
    let opts = SimpleFileOptions::default();
    z.start_file("[Content_Types].xml", opts).expect("ct");
    z.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>
</Types>"#,
    )
    .expect("ct write");
    z.start_file("_rels/.rels", opts).expect("rels");
    z.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#,
    )
    .expect("rels write");
    z.start_file("xl/_rels/workbook.xml.rels", opts)
        .expect("wb rels");
    z.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>
</Relationships>"#,
    )
    .expect("wb rels write");
    z.start_file("xl/workbook.xml", opts).expect("wb");
    z.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Summary" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#,
    )
    .expect("wb write");

    z.start_file("xl/sharedStrings.xml", opts).expect("ss");
    let mut ss = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="{0}" uniqueCount="{0}">"#,
        shared_strings.len()
    );
    for s in shared_strings {
        ss.push_str("<si><t>");
        ss.push_str(s);
        ss.push_str("</t></si>");
    }
    ss.push_str("</sst>");
    z.write_all(ss.as_bytes()).expect("ss write");

    z.start_file("xl/worksheets/sheet1.xml", opts)
        .expect("sheet1");
    let mut rows = String::new();
    for (idx, _) in shared_strings.iter().enumerate() {
        let r = idx + 1;
        rows.push_str(&format!(
            r#"<row r="{r}"><c r="A{r}" t="s"><v>{idx}</v></c></row>"#
        ));
    }
    let sheet = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>{rows}</sheetData></worksheet>"#
    );
    z.write_all(sheet.as_bytes()).expect("sheet1 write");
    z.finish().expect("finish xlsx");
}

fn write_minimal_ofd(path: &Path, lines: &[&str]) {
    let f = File::create(path).expect("create ofd");
    let mut z = ZipWriter::new(f);
    let opts = SimpleFileOptions::default();
    z.start_file("OFD.xml", opts).expect("ofd.xml");
    z.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" Version="1.1">
  <ofd:DocBody><ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot></ofd:DocBody>
</ofd:OFD>"#,
    )
    .expect("ofd.xml write");
    z.start_file("Doc_0/Pages/Page_0/Content.xml", opts)
        .expect("content.xml");
    let mut objs = String::new();
    for (i, line) in lines.iter().enumerate() {
        objs.push_str(&format!(
            r#"<ofd:TextObject ID="{i}"><ofd:TextCode>{line}</ofd:TextCode></ofd:TextObject>"#
        ));
    }
    let content = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content><ofd:Layer ID="1">{objs}</ofd:Layer></ofd:Content>
</ofd:Page>"#
    );
    z.write_all(content.as_bytes()).expect("content write");
    z.finish().expect("finish ofd");
}

/// Writes a valid, cross-platform PDF 1.5 file using `lopdf` extractable identically by
/// both `lopdf` (Linux/macOS/Lite) and `pdfium.dll` (Windows Full).
fn write_minimal_pdf(path: &Path, ascii_lines: &[&str]) {
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};

    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font_id },
    });

    let mut ops = Vec::new();
    for (idx, line) in ascii_lines.iter().enumerate() {
        let y = 720 - (idx as i32) * 20;
        ops.push(Operation::new("BT", vec![]));
        ops.push(Operation::new("Tf", vec!["F1".into(), 12.into()]));
        ops.push(Operation::new("Td", vec![50.into(), y.into()]));
        ops.push(Operation::new("Tj", vec![Object::string_literal(*line)]));
        ops.push(Operation::new("ET", vec![]));
    }

    let content = Content { operations: ops };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
        "Resources" => resources_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
    });
    let pages = dictionary! {
        "Type" => "Pages",
        "Kids" => vec![page_id.into()],
        "Count" => 1,
    };
    doc.objects.insert(pages_id, Object::Dictionary(pages));
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    doc.save(path).expect("save pdf");
}

fn populate_golden_corpus(corpus: &Path) {
    let office_dir = corpus.join("office");
    let gov_dir = corpus.join("gov");
    let code_dir = corpus.join("code");
    let notes_dir = corpus.join("notes");
    fs::create_dir_all(&office_dir).expect("mkdir office");
    fs::create_dir_all(&gov_dir).expect("mkdir gov");
    fs::create_dir_all(&code_dir).expect("mkdir code");
    fs::create_dir_all(&notes_dir).expect("mkdir notes");

    // 1) DOCX (Chinese office report)
    write_ooxml_word_doc(
        &office_dir.join("2026年丹东港年度预算执行方案_终稿.docx"),
        &[
            "丹东港口集团2026年度预算执行与合规治理专项方案",
            "各部门严格落实旧审批条款与安全生产责任制，推动战略合作协议落地。",
        ],
    );

    // 2) WPS (modern XML/ZIP `.wps` Chinese SOE meeting minutes)
    write_ooxml_word_doc(
        &gov_dir.join("党委会纪要_三重一大制度落实.wps"),
        &[
            "专题审议三重一大决策清单与年度工作会议部署要求",
            "建立廉洁风险防控机制与巡察整改台账闭环销号制度。",
        ],
    );

    // 3) XLSX (Chinese financial summary — also tests pinyin `cwbb` & T2S `財務報表`)
    write_minimal_xlsx(
        &office_dir.join("2026财务报表_季度汇总.xlsx"),
        &[
            "2026年一季度财务报表汇总",
            "营业收入同比增长",
            "归母净利润专项核算",
            "资产负债率控制目标",
        ],
    );

    // 4) OFD (Chinese government standard electronic document)
    write_minimal_ofd(
        &gov_dir.join("关于开展安全隐患排查的通知.ofd"),
        &[
            "丹东港口集团有限公司关于开展安全隐患排查的通知",
            "请各基层单位于月底前完成应急预案演练并报送整改台账。",
        ],
    );

    // 5) PDF (cross-platform extractable PDF 1.4)
    write_minimal_pdf(
        &office_dir.join("port_contract_2026.pdf"),
        &[
            "Contract ID: PORT-2026-AUDIT-8841",
            "ISO27001 Security Compliance Review for DandongPort",
        ],
    );

    // 6) Chinese positive document (genuine phrase occurrences)
    fs::write(
        notes_dir.join("positive_cjk.txt"),
        "2026年公司年会筹备方案已经批准。\n推动高质量发展，深化上海港口集团战略合作项目。\n",
    )
    .expect("write positive_cjk");

    // 7) Chinese noise-trap document (cross-punctuation & cross-word bigram glue traps)
    fs::write(
        notes_dir.join("noise_traps.md"),
        "# 历史记录\n2025年，会上讨论了港区联合作业安全规范。\n最新成果研发展示中心发布了网上海报宣传物料。\n",
    )
    .expect("write noise_traps");

    // 8) Source code corpus (baseline for exact identifiers & future camelCase/snake_case work)
    fs::write(
        code_dir.join("user_service.rs"),
        "pub fn sync_ledger_records(batch_size: usize) -> usize { batch_size }\nconst HTTP_TIMEOUT_MS: u64 = 4000;\n",
    )
    .expect("write rust file");

    fs::write(
        code_dir.join("OrderController.ts"),
        "export async function getUserProfile(orderId: string) { return parseInvoicePdf(orderId); }\n",
    )
    .expect("write ts file");
}

fn open_golden_store(db_path: &Path, corpus: &Path) -> Store {
    let mut store = Store::open(db_path).expect("open store");
    store.set_worker_exe(PathBuf::from(env!("CARGO_BIN_EXE_wispseek")));
    store.add_root(corpus).expect("add root");
    store
}

fn hit_basenames(store: &Store, query: &str) -> Vec<String> {
    let res = store
        .search_filtered(query, 50, 0, &SearchFilter::default())
        .unwrap_or_else(|e| panic!("search failed for `{query}`: {e:?}"));
    res.hits
        .into_iter()
        .map(|h| {
            Path::new(&h.path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&h.path)
                .to_string()
        })
        .collect()
}

#[test]
fn golden_01_cjk_phrase_recall_and_precision_baseline() {
    let root = unique_temp_dir("recall");
    let corpus = root.join("corpus");
    let db_path = root.join("golden.db");
    populate_golden_corpus(&corpus);

    let mut store = open_golden_store(&db_path, &corpus);
    let t0 = Instant::now();
    let stats = store.scan_with_control(false, None, None).expect("scan");
    let index_ms = t0.elapsed().as_millis();

    assert_eq!(stats.seen, 9, "expected all 9 synthetic golden files seen");
    assert_eq!(
        stats.indexed, 9,
        "expected all 9 golden files indexed cleanly without errors (errors={})",
        stats.errors
    );

    struct GoldenCase<'a> {
        query: &'a str,
        must_include: &'a [&'a str],
        must_exclude: &'a [&'a str],
    }

    let cases = [
        // Multi-format Chinese & office recall
        GoldenCase {
            query: "年度预算",
            must_include: &["2026年丹东港年度预算执行方案_终稿.docx"],
            must_exclude: &["noise_traps.md"],
        },
        GoldenCase {
            query: "三重一大",
            must_include: &["党委会纪要_三重一大制度落实.wps"],
            must_exclude: &[],
        },
        GoldenCase {
            query: "廉洁风险防控",
            must_include: &["党委会纪要_三重一大制度落实.wps"],
            must_exclude: &[],
        },
        GoldenCase {
            query: "归母净利润",
            must_include: &["2026财务报表_季度汇总.xlsx"],
            must_exclude: &[],
        },
        GoldenCase {
            query: "安全隐患排查",
            must_include: &["关于开展安全隐患排查的通知.ofd"],
            must_exclude: &[],
        },
        GoldenCase {
            query: "PORT-2026-AUDIT-8841",
            must_include: &["port_contract_2026.pdf"],
            must_exclude: &[],
        },
        // Proper noun recall across formats
        GoldenCase {
            query: "丹东港",
            must_include: &[
                "2026年丹东港年度预算执行方案_终稿.docx",
                "关于开展安全隐患排查的通知.ofd",
            ],
            must_exclude: &["noise_traps.md"],
        },
        // Pinyin initials filename recall + Traditional-to-Simplified recall
        GoldenCase {
            query: "cwbb",
            must_include: &["2026财务报表_季度汇总.xlsx"],
            must_exclude: &[],
        },
        GoldenCase {
            query: "財務報表",
            must_include: &["2026财务报表_季度汇总.xlsx"],
            must_exclude: &[],
        },
        // Chinese clause-barrier & cross-word boundary precision (ZERO false noise!)
        GoldenCase {
            query: "年会",
            must_include: &["positive_cjk.txt"],
            must_exclude: &["noise_traps.md"],
        },
        GoldenCase {
            query: "合作",
            must_include: &["positive_cjk.txt", "2026年丹东港年度预算执行方案_终稿.docx"],
            must_exclude: &["noise_traps.md"],
        },
        GoldenCase {
            query: "发展",
            must_include: &["positive_cjk.txt"],
            must_exclude: &["noise_traps.md"],
        },
        GoldenCase {
            query: "上海",
            must_include: &["positive_cjk.txt"],
            must_exclude: &["noise_traps.md"],
        },
        // Code exact identifier baseline
        GoldenCase {
            query: "sync_ledger_records",
            must_include: &["user_service.rs"],
            must_exclude: &[],
        },
        GoldenCase {
            query: "getUserProfile",
            must_include: &["OrderController.ts"],
            must_exclude: &[],
        },
        // Step 3.1: camelCase / PascalCase / snake_case / cross-convention code identifier recall
        GoldenCase {
            query: "UserProfile",
            must_include: &["OrderController.ts"],
            must_exclude: &[],
        },
        GoldenCase {
            query: "InvoicePdf",
            must_include: &["OrderController.ts"],
            must_exclude: &[],
        },
        GoldenCase {
            query: "Controller",
            must_include: &["OrderController.ts"],
            must_exclude: &[],
        },
        GoldenCase {
            query: "ledger",
            must_include: &["user_service.rs"],
            must_exclude: &[],
        },
        GoldenCase {
            query: "Timeout",
            must_include: &["user_service.rs"],
            must_exclude: &[],
        },
        GoldenCase {
            query: "HTTPTimeout",
            must_include: &["user_service.rs"],
            must_exclude: &[],
        },
        GoldenCase {
            query: "user_profile",
            must_include: &["OrderController.ts"],
            must_exclude: &[],
        },
    ];

    let q_start = Instant::now();
    for c in &cases {
        let hits = hit_basenames(&store, c.query);
        for req in c.must_include {
            assert!(
                hits.iter().any(|h| h == req),
                "GOLDEN RECALL FAIL: query `{}` missed expected `{req}` (got: {hits:?})",
                c.query
            );
        }
        for bad in c.must_exclude {
            assert!(
                !hits.iter().any(|h| h == bad),
                "GOLDEN PRECISION FAIL: query `{}` returned forbidden noise `{bad}` (got: {hits:?})",
                c.query
            );
        }
    }
    let q_ms = q_start.elapsed().as_millis();
    println!(
        "GOLDEN_BASELINE_01_PASS: corpus=9_files index_ms={index_ms} queries={} query_total_ms={q_ms}",
        cases.len()
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn golden_02_incremental_update_lifecycle() {
    let root = unique_temp_dir("incremental");
    let corpus = root.join("corpus");
    let db_path = root.join("golden.db");
    populate_golden_corpus(&corpus);

    let mut store = open_golden_store(&db_path, &corpus);
    let s1 = store
        .scan_with_control(false, None, None)
        .expect("initial scan");
    assert_eq!(s1.indexed, 9);

    // 1) Zero-change rescan must be strictly idempotent.
    let s2 = store
        .scan_with_control(false, None, None)
        .expect("no-op rescan");
    assert_eq!(s2.indexed, 0);
    assert_eq!(s2.updated, 0);
    assert_eq!(s2.removed, 0);

    // 2) Modify existing DOCX + TXT (ensure size & mtime advance) and add a brand-new OFD.
    let docx_path = corpus
        .join("office")
        .join("2026年丹东港年度预算执行方案_终稿.docx");
    write_ooxml_word_doc(
        &docx_path,
        &[
            "丹东港口集团2026年度预算执行与合规治理专项方案（修订版）",
            "已废止旧条文，全面执行新修订合规细则2026与数字化监管要求。",
        ],
    );
    let txt_path = corpus.join("notes").join("positive_cjk.txt");
    fs::write(
        &txt_path,
        "2026年公司年会筹备方案已更新为冬季港区专项保障会。\n新增增量索引验证关键词：翡翠湾码头扩建工程。\n",
    )
    .expect("update txt");
    let new_ofd = corpus.join("gov").join("新增应急预案2026.ofd");
    write_minimal_ofd(
        &new_ofd,
        &["2026年冬季防寒防冻应急预案正式发布，强化码头巡检。"],
    );

    let s3 = store
        .scan_with_control(false, None, None)
        .expect("incremental rescan");
    assert_eq!(s3.updated, 2, "expected 2 updated files, got {:?}", s3);
    assert_eq!(s3.indexed, 1, "expected 1 newly added file, got {:?}", s3);
    assert_eq!(s3.removed, 0);

    // Old removed text MUST NOT linger as stale ghost hits.
    assert!(
        hit_basenames(&store, "旧审批条款").is_empty(),
        "stale text `旧审批条款` leaked after DOCX update"
    );
    // Updated & added texts MUST be recalled immediately.
    assert!(hit_basenames(&store, "新修订合规细则2026")
        .contains(&"2026年丹东港年度预算执行方案_终稿.docx".to_string()));
    assert!(hit_basenames(&store, "翡翠湾码头扩建工程").contains(&"positive_cjk.txt".to_string()));
    assert!(hit_basenames(&store, "防寒防冻应急预案").contains(&"新增应急预案2026.ofd".to_string()));
    assert_eq!(
        store.quick_integrity_check().expect("integrity check"),
        "ok"
    );

    println!("GOLDEN_BASELINE_02_PASS: noop=0 updated=2 added=1 stale_ghosts=0");
    drop(store);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn golden_03_rename_move_and_delete_convergence() {
    let root = unique_temp_dir("rename-delete");
    let corpus = root.join("corpus");
    let db_path = root.join("golden.db");
    populate_golden_corpus(&corpus);

    let mut store = open_golden_store(&db_path, &corpus);
    let s1 = store
        .scan_with_control(false, None, None)
        .expect("initial scan");
    assert_eq!(s1.indexed, 9);

    // 1) Rename + move `notes/positive_cjk.txt` -> `archive/2026_年会终版_renamed.txt`
    let archive_dir = corpus.join("archive");
    fs::create_dir_all(&archive_dir).expect("mkdir archive");
    let old_txt = corpus.join("notes").join("positive_cjk.txt");
    let moved_txt = archive_dir.join("2026_年会终版_renamed.txt");
    fs::rename(&old_txt, &moved_txt).expect("rename & move txt");

    // 2) Delete XLSX and PDF files
    fs::remove_file(corpus.join("office").join("2026财务报表_季度汇总.xlsx")).expect("rm xlsx");
    fs::remove_file(corpus.join("office").join("port_contract_2026.pdf")).expect("rm pdf");

    let s2 = store
        .scan_with_control(false, None, None)
        .expect("post-mutation scan");
    assert_eq!(s2.seen, 7, "9 initial - 2 deleted = 7 remaining files");
    assert_eq!(
        s2.indexed, 1,
        "renamed/moved file should be indexed at its new path"
    );
    assert_eq!(
        s2.removed, 3,
        "1 old moved path + 2 deleted files = 3 removed entries"
    );

    // Renamed/moved file must appear ONLY at the new path, zero duplicates!
    let moved_hits = hit_basenames(&store, "高质量发展");
    assert_eq!(
        moved_hits,
        vec!["2026_年会终版_renamed.txt".to_string()],
        "expected only the new moved path without old duplicate"
    );
    assert!(
        hit_basenames(&store, "年会终版").contains(&"2026_年会终版_renamed.txt".to_string()),
        "new filename should be searchable immediately"
    );

    // Deleted files must yield zero hits.
    assert!(hit_basenames(&store, "PORT-2026-AUDIT-8841").is_empty());
    assert!(hit_basenames(&store, "归母净利润").is_empty());

    // Database integrity must remain spotless.
    assert_eq!(
        store.quick_integrity_check().expect("integrity check"),
        "ok"
    );
    assert_eq!(store.status().expect("status").files, 7);

    println!("GOLDEN_BASELINE_03_PASS: renamed_moved=1 deleted=2 duplicates=0 integrity=ok");
    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Writes a minimal valid stored (method 0) ZIP archive whose entry filename uses raw GBK bytes
/// with UTF-8 general-purpose bit 11 CLEARED (`flags = 0x0000`), matching Chinese Windows Explorer /
/// WinRAR / 360Zip archives that previously displayed CP437 box-drawing mojibake (`╕╜╝■4ú║...`).
fn write_raw_gbk_zip(path: &Path, raw_name_bytes: &[u8], body: &[u8]) {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    let crc = crc32(body);
    let name_len = raw_name_bytes.len() as u16;
    let data_len = body.len() as u32;
    let mut buf: Vec<u8> = Vec::new();

    // Local File Header (UTF-8 flag bit 11 = 0)
    buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
    buf.extend_from_slice(&0u16.to_le_bytes()); // flags = 0 (non-UTF8 GBK!)
    buf.extend_from_slice(&0u16.to_le_bytes()); // method = store
    buf.extend_from_slice(&0u16.to_le_bytes()); // mod time
    buf.extend_from_slice(&0u16.to_le_bytes()); // mod date
    buf.extend_from_slice(&crc.to_le_bytes());
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(&name_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
    buf.extend_from_slice(raw_name_bytes);
    buf.extend_from_slice(body);

    // Central Directory Header
    let cd_offset = buf.len() as u32;
    buf.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    buf.extend_from_slice(&20u16.to_le_bytes()); // version made by
    buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
    buf.extend_from_slice(&0u16.to_le_bytes()); // flags = 0 (non-UTF8 GBK!)
    buf.extend_from_slice(&0u16.to_le_bytes()); // method = store
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&crc.to_le_bytes());
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(&name_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes()); // extra
    buf.extend_from_slice(&0u16.to_le_bytes()); // comment
    buf.extend_from_slice(&0u16.to_le_bytes()); // disk start
    buf.extend_from_slice(&0u16.to_le_bytes()); // internal attr
    buf.extend_from_slice(&0u32.to_le_bytes()); // external attr
    buf.extend_from_slice(&0u32.to_le_bytes()); // local header offset
    buf.extend_from_slice(raw_name_bytes);
    let cd_size = (buf.len() as u32) - cd_offset;

    // End of Central Directory Record
    buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&cd_size.to_le_bytes());
    buf.extend_from_slice(&cd_offset.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());

    fs::write(path, &buf).expect("write raw gbk zip");
}

#[test]
fn golden_04_gbk_zip_chinese_filenames_and_legacy_auto_heal() {
    // Unit-check the exact CP437-vs-GB18030 mojibake bytes reported by real users:
    // GBK `附件4：` = [0xB8, 0xBD, 0xBC, 0xFE, 0x34, 0xA3, 0xBA] (decoded as `╕╜╝■4ú║` in CP437).
    assert_eq!(
        wispseek::subproc::decode_archive_entry_name(
            b"\xB8\xBD\xBC\xFE4\xA3\xBA\xB9\xD8\xD3\xDA.txt",
            "╕╜╝■4ú║╣╪╙┌.txt"
        ),
        "附件4：关于.txt"
    );
    // Genuine Western CP437 bytes invalid in GB18030 preserve fallback cleanly.
    assert_eq!(
        wispseek::subproc::decode_archive_entry_name(b"caf\x82.txt", "café.txt"),
        "café.txt"
    );

    let root = unique_temp_dir("gbk-zip");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir corpus");
    let db_path = root.join("golden.db");

    // Encode `附件4：案件审理工作规范.txt` as raw GBK bytes with UTF-8 flag bit 11 cleared.
    let (gbk_name, _, had_err) = encoding_rs::GB18030.encode("附件4：案件审理工作规范.txt");
    assert!(!had_err);
    let zip_path = corpus.join("制度通知+附件.zip");
    write_raw_gbk_zip(
        &zip_path,
        &gbk_name,
        "第五章 案件审理与归档\n第二十条 凡经立案审查调查需要追究党纪政纪责任的案件，都要进行案件审理。\n".as_bytes(),
    );

    let mut store = open_golden_store(&db_path, &corpus);
    let s1 = store.scan_with_control(false, None, None).expect("scan 1");
    assert_eq!(s1.indexed, 1);

    let hits = store
        .search_filtered("案件审理", 20, 0, &SearchFilter::default())
        .expect("search");
    let inner_hit = hits
        .hits
        .iter()
        .find(|h| h.path.contains("!/"))
        .expect("expected virtual inner archive hit");
    assert!(
        inner_hit.path.ends_with("!/附件4：案件审理工作规范.txt"),
        "expected clean Chinese archive entry path, got: {}",
        inner_hit.path
    );
    assert!(
        !inner_hit.path.contains('╕'),
        "CP437 mojibake must not appear: {}",
        inner_hit.path
    );

    // Preview read on the decoded virtual path must return the clean body text.
    let preview = store
        .read_file_text_by_path(&inner_hit.path, 16 * 1024)
        .expect("preview inner zip entry");
    assert!(preview.contains("案件审理与归档"), "preview={preview}");

    // Simulate a legacy DB indexed BEFORE this fix (garbled CP437 child path, unchanged zip mtime/size),
    // and verify incremental scan auto-heals ONLY that archive without touching the zip file!
    drop(store);
    {
        let conn = rusqlite::Connection::open(&db_path).expect("raw sqlite");
        let garbled = format!("{}!/╕╜╝■4ú║案件.txt", zip_path.to_string_lossy());
        conn.execute(
            "UPDATE files SET path = ?1 WHERE path LIKE '%!/%'",
            [&garbled],
        )
        .expect("inject legacy garbled path");
    }

    let mut store2 = open_golden_store(&db_path, &corpus);
    let s2 = store2
        .scan_with_control(false, None, None)
        .expect("auto-heal scan");
    assert_eq!(
        s2.updated, 1,
        "archive with legacy CP437 child row should auto-heal on incremental scan"
    );

    let tracked = store2.list_tracked_files().expect("tracked");
    assert!(
        tracked.iter().all(|(p, _)| !p.contains('╕')),
        "all garbled CP437 rows must be gone after auto-heal: {tracked:?}"
    );
    assert!(
        tracked
            .iter()
            .any(|(p, _)| p.ends_with("!/附件4：案件审理工作规范.txt")),
        "clean Chinese child row must exist after auto-heal: {tracked:?}"
    );

    println!("GOLDEN_BASELINE_04_PASS: gbk_zip_decoded=ok preview=ok legacy_auto_heal=ok");
    drop(store2);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn golden_05_time_aware_multiversion_ranking() {
    let root = unique_temp_dir("recency-rank");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir corpus");
    let db_path = root.join("golden.db");

    let shared_body =
        "丹东港口集团有限公司非经理层经营考核表\n受约人：钟声\n纪律建设与作风建设考核指标。\n";
    let f_old = corpus.join("经营考核表_2024初稿_钟声.txt");
    let f_mid = corpus.join("经营考核表_2025修改稿_钟声.txt");
    let f_new = corpus.join("经营考核表_2026终稿_钟声.txt");
    let f_noise = corpus.join("日常杂项日志.txt");
    fs::write(&f_old, shared_body).expect("write old");
    fs::write(&f_mid, shared_body).expect("write mid");
    fs::write(&f_new, shared_body).expect("write new");
    let filler = "系统例行巡检正常记录完成无异常情况汇总说明。\n".repeat(40);
    fs::write(&f_noise, format!("{filler}备注：钟声出席例会。\n{filler}")).expect("write noise");

    let mut store = open_golden_store(&db_path, &corpus);
    let s1 = store.scan_with_control(false, None, None).expect("scan");
    assert_eq!(s1.indexed, 4);
    drop(store);

    // Assign deterministic timestamps: old (-400d), mid (-120d), new (-1d), noise (-10s)
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs_f64();
    {
        let conn = rusqlite::Connection::open(&db_path).expect("raw sqlite");
        for (p, mtime) in [
            (&f_old, now - 400.0 * 86400.0),
            (&f_mid, now - 120.0 * 86400.0),
            (&f_new, now - 1.0 * 86400.0),
            (&f_noise, now - 10.0),
        ] {
            let ps = p.to_string_lossy().into_owned();
            conn.execute(
                "UPDATE files SET mtime = ?1 WHERE path = ?2",
                rusqlite::params![mtime, ps],
            )
            .expect("update mtime");
        }
    }

    let store2 = open_golden_store(&db_path, &corpus);
    let rel_hits = hit_basenames(&store2, "钟声");
    assert_eq!(rel_hits.len(), 4, "got: {rel_hits:?}");
    // Blended relevance+recency: newest version MUST rank #1, older revisions follow in recency order,
    // and low-relevance noise touched 10s ago MUST NOT hijack #1!
    assert_eq!(
        rel_hits[0], "经营考核表_2026终稿_钟声.txt",
        "got: {rel_hits:?}"
    );
    assert_eq!(
        rel_hits[1], "经营考核表_2025修改稿_钟声.txt",
        "got: {rel_hits:?}"
    );
    assert_eq!(
        rel_hits[2], "经营考核表_2024初稿_钟声.txt",
        "got: {rel_hits:?}"
    );
    assert_eq!(rel_hits[3], "日常杂项日志.txt", "got: {rel_hits:?}");

    // Strict MtimeDesc sort puts the 10-second-old noise file #1.
    let mtime_res = store2
        .search_filtered(
            "钟声",
            20,
            0,
            &SearchFilter {
                sort_by: wispseek::index::SortOrder::MtimeDesc,
                ..SearchFilter::default()
            },
        )
        .expect("mtime sort");
    let mtime_names: Vec<String> = mtime_res
        .hits
        .iter()
        .map(|h| {
            Path::new(&h.path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&h.path)
                .to_string()
        })
        .collect();
    assert_eq!(mtime_names[0], "日常杂项日志.txt", "got: {mtime_names:?}");
    assert_eq!(
        mtime_names[1], "经营考核表_2026终稿_钟声.txt",
        "got: {mtime_names:?}"
    );

    println!("GOLDEN_BASELINE_05_PASS: multiversion_blended_rank=ok strict_mtime_sort=ok");
    drop(store2);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn golden_06_anytxt_parity_legacy_formats_syntax_and_archive_preview() {
    let root = unique_temp_dir("anytxt-parity");
    let corpus = root.join("corpus");
    let db_path = root.join("golden.db");
    fs::create_dir_all(&corpus).expect("mkdir corpus");

    // 1) GBK (\ansicpg936) Chinese RTF file + \uc2 Unicode escape (预算发 + 2026)
    let rtf_path = corpus.join("2026预算执行说明.rtf");
    let rtf_bytes = br#"{\rtf1\ansi\ansicpg936{\fonttbl{\f0 SimSun;}}\uc2\'d4\'a4\'cb\'e3\u21457\'b7\'a2\par 2026 OK\par}"#;
    fs::write(&rtf_path, rtf_bytes).expect("write gbk rtf");

    // 2) Draft document to verify `-草稿` and `NOT` exclusion syntax
    let draft_path = corpus.join("2026预算_草稿.txt");
    fs::write(&draft_path, "2026年度预算草稿版本，尚未定稿。").expect("write draft");

    // 3) Formal contract document to verify `OR` + `*.txt` + `*infix*` wildcards
    let contract_path = corpus.join("港口协议_正式版.txt");
    fs::write(&contract_path, "丹东港口合作协议已正式签章生效，归档备查。")
        .expect("write contract");

    // 4) ZIP archive with nested Chinese document to verify full inner-document preview
    let zip_path = corpus.join("归档附件包.zip");
    {
        let f = fs::File::create(&zip_path).expect("create zip");
        let mut zw = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zw.start_file("附件1_专项审查办法.txt", opts)
            .expect("start zip entry");
        zw.write_all(
            "第一章 总则\n本专项审查办法全文用于验证压缩包内文档完整预览功能。\n第二章 附则\n"
                .as_bytes(),
        )
        .expect("write zip entry");
        zw.finish().expect("finish zip");
    }

    let mut store = open_golden_store(&db_path, &corpus);
    store
        .scan_with_control(false, None, None)
        .expect("scan parity corpus");

    // A) GBK RTF decoded and searchable by Chinese phrase
    let rtf_hits = hit_basenames(&store, "*.rtf 预算");
    assert_eq!(
        rtf_hits,
        vec!["2026预算执行说明.rtf".to_string()],
        "*.rtf glob + GBK RTF Chinese decoding failed: {rtf_hits:?}"
    );

    // B) Minus exclusion `-草稿` excludes draft while keeping formal RTF
    let no_draft = hit_basenames(&store, "预算 -草稿");
    assert!(
        no_draft.contains(&"2026预算执行说明.rtf".to_string())
            && !no_draft.contains(&"2026预算_草稿.txt".to_string()),
        "minus exclusion `-草稿` failed: {no_draft:?}"
    );

    // C) Uppercase OR + NOT boolean keywords + `*infix*` wildcard
    let bool_hits = hit_basenames(&store, "(*预算* OR 协议) NOT 草稿");
    assert!(
        bool_hits.contains(&"2026预算执行说明.rtf".to_string())
            && bool_hits.contains(&"港口协议_正式版.txt".to_string())
            && !bool_hits.contains(&"2026预算_草稿.txt".to_string()),
        "boolean OR/NOT + infix wildcard failed: {bool_hits:?}"
    );

    // D) Full archive inner document preview (not truncated 5-line snippet!)
    let inner_full = wispseek::subproc::extract_archive_inner_preview(
        &zip_path,
        "附件1_专项审查办法.txt",
        None,
        512 * 1024,
    )
    .expect("extract full inner document from zip");
    assert!(
        inner_full.contains("第一章 总则")
            && inner_full.contains("压缩包内文档完整预览功能")
            && inner_full.contains("第二章 附则"),
        "archive inner preview incomplete: {inner_full}"
    );

    println!(
        "GOLDEN_BASELINE_06_PASS: gbk_rtf=ok minus_exclude=ok ext_glob=ok infix_wildcard=ok archive_full_preview=ok"
    );
    drop(store);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn golden_07_multiterm_proximity_filename_and_backup_demotion() {
    let root = unique_temp_dir("golden-07");
    let work_dir = root.join("WorklinkCache");
    let kpi_dir = root.join("监察部KPI");
    let wps_backup_dir = root.join("kingsoft").join("office6").join("backup");
    let wechat_dir = root.join("wechat").join("xwechat_files").join("2026-07");
    fs::create_dir_all(&work_dir).expect("mkdir work");
    fs::create_dir_all(&kpi_dir).expect("mkdir kpi");
    fs::create_dir_all(&wps_backup_dir).expect("mkdir wps backup");
    fs::create_dir_all(&wechat_dir).expect("mkdir wechat");

    // 1) The exact target document: older (2024), filename starts with 提醒函, and 提醒函 + 党群工作部 are adjacent.
    let target_memo = work_dir.join("提醒函（丹港纪提醒字2024第9号）.txt");
    fs::write(
        &target_memo,
        "丹港纪提醒字〔2024〕009号\n提醒函\n党群工作部：\n近期，丹东港纪委在日常监督过程中，发现发展党员和新任职支部书记培训工作需要进一步重视和加强。",
    )
    .expect("write target memo");

    // 2) A brand-new 2026 KPI spreadsheet repeating 党群工作部 25 times far away from a lone mention of 提醒函.
    let mut kpi_body =
        String::from("丹东港口集团2026年度党建工作暨党风廉政建设关键业绩指标KPI情况汇总表\n");
    for i in 1..=25 {
        kpi_body.push_str(&format!(
            "第{i}项 落实全面从严治党主体责任与廉洁风险防控任务 | 责任部门：党群工作部 | 配合部门：行政部 | 完成时限：2026.12.31\n"
        ));
    }
    kpi_body.push_str(&"常规日常督导检查与季度台账核对情况说明。\n".repeat(40));
    kpi_body.push_str("备注：全年累计向相关单位发出提醒函3份并完成整改闭环。\n");

    let kpi_file = kpi_dir.join("附件1：关于丹东港口集团2026年度KPI情况（全年）.txt");
    fs::write(&kpi_file, &kpi_body).expect("write kpi");

    // 3) Multiple WPS office6 auto-backup & WeChat cache copies with brand-new timestamps.
    let wps_bak = wps_backup_dir.join("附件1_07140659128.txt");
    fs::write(&wps_bak, &kpi_body).expect("write wps backup");
    let wechat_copy = wechat_dir.join("附件：丹东港7月20日(1).txt");
    fs::write(&wechat_copy, &kpi_body).expect("write wechat copy");

    // 4) A document where 提醒函 and 党群工作部 appear in the same paragraph (medium proximity), filename unrelated.
    let para_doc = kpi_dir.join("日常监督工作台账.txt");
    fs::write(
        &para_doc,
        "2025年日常监督台账：针对基层党建检查发现的问题，纪委向党群工作部下发了书面提醒函，要求限期整改。",
    )
    .expect("write para doc");

    // Make target_memo artificially older (2024) than the brand-new 2026 KPI & backup files.
    let old_mtime = filetime_secs(1_720_079_100); // 2024-07-04
    let _ = set_file_mtime(&target_memo, old_mtime);

    let db_path = root.join("golden07.db");
    let mut store = Store::open(&db_path).expect("open db");
    store.add_root(&root).expect("add root");
    store.scan().expect("scan");

    let res = store.search("提醒函 党群工作部", 10, 0).expect("search");
    let ranked: Vec<String> = res
        .hits
        .iter()
        .map(|h| {
            Path::new(&h.path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&h.path)
                .to_string()
        })
        .collect();

    assert_eq!(
        ranked.first().map(String::as_str),
        Some("提醒函（丹港纪提醒字2024第9号）.txt"),
        "expected tight-proximity + filename-matched 2024 memo at Rank #1, got: {ranked:?}"
    );
    let pos_para = ranked
        .iter()
        .position(|n| n == "日常监督工作台账.txt")
        .expect("para doc present");
    let pos_kpi = ranked
        .iter()
        .position(|n| n == "附件1：关于丹东港口集团2026年度KPI情况（全年）.txt")
        .expect("kpi present");
    let pos_wechat = ranked
        .iter()
        .position(|n| n == "附件：丹东港7月20日(1).txt")
        .expect("wechat copy present");
    let pos_wps_bak = ranked
        .iter()
        .position(|n| n == "附件1_07140659128.txt")
        .expect("wps backup present");
    assert!(
        pos_para < pos_kpi,
        "same-paragraph strong association should outrank distant KPI spam: {ranked:?}"
    );
    assert!(
        pos_kpi < pos_wechat,
        "working directory KPI should outrank WeChat cache copy: {ranked:?}"
    );
    assert!(
        pos_wechat < pos_wps_bak,
        "WeChat cache should still outrank kingsoft/office6/backup auto-backup: {ranked:?}"
    );

    println!("GOLDEN_BASELINE_07_PASS: ranked={ranked:?}");
    drop(store);
    let _ = fs::remove_dir_all(&root);
}

fn filetime_secs(unix_secs: u64) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_secs(unix_secs)
}

fn set_file_mtime(path: &Path, time: std::time::SystemTime) -> std::io::Result<()> {
    let f = fs::File::options().write(true).open(path)?;
    f.set_modified(time)
}
