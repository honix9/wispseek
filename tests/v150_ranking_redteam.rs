//! WispSeek Independent Red-Team Ranking & Recall Adversarial Suite (40 Cases).
//!
//! 40 high-difficulty adversarial ranking, recall, pagination, multi-format, and MCP
//! test cases grounded in real Chinese SOE / government office document workflows
//! (original 19 ranking red-team cases + 21 expanded Chinese office recall/noise/edge cases).
//!
//! Run:
//!   `cargo test --test v150_ranking_redteam -- --nocapture`

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use wispseek::index::{SearchFilter, SearchHit, Store};
use wispseek::mcp::{
    execute_agent_search, execute_agent_search_batch, AgentSearchOptions, BatchQuerySpec,
};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wispseek-redteam-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn set_file_mtime(path: &Path, unix_secs: u64) {
    let t = UNIX_EPOCH + Duration::from_secs(unix_secs);
    let f = fs::File::options()
        .write(true)
        .open(path)
        .expect("open file for mtime");
    f.set_modified(t).expect("set file mtime");
}

fn set_db_mtime(db_path: &Path, file_path: &Path, mtime_secs: f64) {
    let conn = rusqlite::Connection::open(db_path).expect("open raw sqlite");
    let ps = file_path.to_string_lossy().into_owned();
    let updated = conn
        .execute(
            "UPDATE files SET mtime = ?1 WHERE path = ?2",
            rusqlite::params![mtime_secs, ps],
        )
        .expect("update mtime");
    assert!(
        updated >= 1,
        "failed to update mtime for {}",
        file_path.display()
    );
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs_f64()
}

fn open_store(db_path: &Path, root: &Path) -> Store {
    let mut store = Store::open(db_path).expect("open store");
    store.set_worker_exe(PathBuf::from(env!("CARGO_BIN_EXE_wispseek")));
    store.add_root(root).expect("add root");
    store
}

fn hit_name(hit: &SearchHit) -> String {
    Path::new(&hit.path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&hit.path)
        .to_string()
}

fn format_ranked(hits: &[SearchHit]) -> String {
    hits.iter()
        .enumerate()
        .map(|(i, h)| format!("#{} {} (score={:.2})", i + 1, hit_name(h), h.score))
        .collect::<Vec<_>>()
        .join(", ")
}

fn write_ooxml_word_doc(path: &Path, paragraphs: &[&str]) {
    let f = File::create(path).expect("create docx");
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
    z.finish().expect("finish docx");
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
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2006">
  <ofd:Content><ofd:Layer ID="1">{objs}</ofd:Layer></ofd:Content>
</ofd:Page>"#
    );
    z.write_all(content.as_bytes()).expect("content write");
    z.finish().expect("finish ofd");
}

fn write_ole_doc(path: &Path, text: &str) {
    let mut comp = cfb::create(path).expect("create cfb doc");
    let mut stream = comp.create_stream("/WordDocument").expect("stream");
    stream.write_all(&[0u8; 32]).expect("hdr");
    for unit in text.encode_utf16() {
        stream.write_all(&unit.to_le_bytes()).expect("u16");
    }
    stream.write_all(&[0u8; 8]).expect("tail");
}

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

    buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    buf.extend_from_slice(&20u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&crc.to_le_bytes());
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(&name_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(raw_name_bytes);
    buf.extend_from_slice(body);

    let cd_offset = buf.len() as u32;
    buf.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    buf.extend_from_slice(&20u16.to_le_bytes());
    buf.extend_from_slice(&20u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&crc.to_le_bytes());
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(&name_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(raw_name_bytes);
    let cd_size = (buf.len() as u32) - cd_offset;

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

fn encode_gbk_rtf(text: &str) -> Vec<u8> {
    let (gbk, _, _) = encoding_rs::GB18030.encode(text);
    let mut out = Vec::from(&b"{\\rtf1\\ansi\\ansicpg936{\\fonttbl{\\f0 SimSun;}}"[..]);
    for &b in gbk.as_ref() {
        if b < 0x80 && b != b'\\' && b != b'{' && b != b'}' {
            out.push(b);
        } else {
            out.extend_from_slice(format!("\\'{b:02x}").as_bytes());
        }
    }
    out.extend_from_slice(b"\\par}");
    out
}

/// Case 01: 3-term tight co-occurrence vs huge high-TF summary table keyword stuffing.
#[test]
fn redteam_01_three_term_tight_cooccurrence_beats_huge_table_spam() {
    let root = unique_temp_dir("rt01");
    let corpus = root.join("docs");
    fs::create_dir_all(&corpus).expect("mkdir");

    let target = corpus.join("工作备忘录.txt");
    fs::write(
        &target,
        "2024年专题记录：纪检监察室对巡察整改台账实施闭环销号管理，逐项验收。",
    )
    .expect("write target");
    set_file_mtime(&target, 1_710_000_000); // older (2024)

    let medium = corpus.join("季度汇报.txt");
    fs::write(
        &medium,
        format!(
            "2025年一季度工作汇报：纪检监察部门牵头推进各项监督任务，{}重点围绕巡察整改落实情况开展复核，{}确保全部问题完成销号。",
            "开展日常检查与制度完善工作。".repeat(3),
            "各单位按节点报送佐证材料。".repeat(3)
        ),
    )
    .expect("write medium");

    let mut spam = String::from("2026年度全集团台账汇总表\n");
    for i in 1..=35 {
        spam.push_str(&format!(
            "第{i}行 | 牵头：纪检监察室 | 事项：巡察整改阶段性推进情况填报 | 责任人：办公室\n"
        ));
    }
    spam.push_str(&"常规行政后勤调度与会议签到记录无异常说明。\n".repeat(45));
    spam.push_str("备注：历史归档台账已完成销号。\n");
    let spam_file = corpus.join("2026年度全集团台账汇总表.txt");
    fs::write(&spam_file, spam).expect("write spam");

    let db = root.join("rt01.db");
    let mut store = open_store(&db, &corpus);
    store.scan().expect("scan");

    let res = store
        .search("纪检监察 巡察整改 销号", 10, 0)
        .expect("search");
    let names: Vec<String> = res.hits.iter().map(hit_name).collect();
    println!("RT01 ranked: {}", format_ranked(&res.hits));

    assert_eq!(
        names.first().map(String::as_str),
        Some("工作备忘录.txt"),
        "RT01 FAIL: 3-term tight co-occurrence memo must beat huge table spam: {}",
        format_ranked(&res.hits)
    );
    let pos_med = names.iter().position(|n| n == "季度汇报.txt").expect("med");
    let pos_spam = names
        .iter()
        .position(|n| n == "2026年度全集团台账汇总表.txt")
        .expect("spam");
    assert!(
        pos_med < pos_spam,
        "RT01 FAIL: medium paragraph proximity must beat distant table spam: {}",
        format_ranked(&res.hits)
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 02: Large result set (>450 docs) where high-TF backup/WeChat floods Lane 1 (400) & Lane 2 (200) NEAR!
#[test]
fn redteam_02_large_result_set_over_450_docs_backup_flood_recall_leak() {
    let root = unique_temp_dir("rt02");
    let corpus = root.join("corpus");
    let work_dir = corpus.join("正式公文");
    let wps_bak = corpus.join("kingsoft").join("office6").join("backup");
    let wechat_dir = corpus
        .join("WeChat Files")
        .join("wxid_port")
        .join("FileStorage")
        .join("File")
        .join("2026-07");
    fs::create_dir_all(&work_dir).expect("mkdir work");
    fs::create_dir_all(&wps_bak).expect("mkdir wps");
    fs::create_dir_all(&wechat_dir).expect("mkdir wechat");

    // 250 WPS auto-backup files with high TF + tight NEAR (floods both BM25 top-400 & NEAR-15 top-200)
    let bak_body = format!(
        "{}提醒函：党群工作部党建考核台账备份记录。\n",
        "党群工作部日常考核指标填报提醒函核对项。\n".repeat(12)
    );
    for i in 0..250 {
        fs::write(
            wps_bak.join(format!("台账备份_{i:03}.txt")),
            format!("{bak_body}备份序号={i}\n"),
        )
        .expect("write bak");
    }

    // 210 WeChat cache files with high TF + distant co-occurrence
    let wc_body = format!(
        "{}{}\n备注：全年发出提醒函汇总。\n",
        "责任部门：党群工作部 年度党建指标填报。\n".repeat(10),
        "日常例行调度巡检无异常情况记录说明。\n".repeat(25)
    );
    for i in 0..210 {
        fs::write(
            wechat_dir.join(format!("群转发台账_{i:03}.txt")),
            format!("{wc_body}转发序号={i}\n"),
        )
        .expect("write wc");
    }

    // 1 genuine working-directory formal document (longer body -> lower raw BM25, tight NEAR, unrelated filename)
    let target = work_dir.join("2024年监督执纪专题记录.txt");
    let formal_pad = "会议研究了年度安全生产责任制落实、港口吞吐量调度、预算执行进度以及合规内控体系建设等例行议题。\n".repeat(35);
    fs::write(
        &target,
        format!("{formal_pad}专题事项：纪委向党群工作部发出书面提醒函，要求限期整改基层党建问题。\n{formal_pad}"),
    )
    .expect("write target");

    let db = root.join("rt02.db");
    let mut store = open_store(&db, &corpus);
    let stats = store.scan().expect("scan");
    assert_eq!(stats.indexed, 461);

    let res = store.search("提醒函 党群工作部", 10, 0).expect("search");
    println!(
        "RT02 total={} top5: {}",
        res.total,
        format_ranked(&res.hits[..res.hits.len().min(5)])
    );
    assert_eq!(res.total, 461);

    assert_eq!(
        res.hits.first().map(hit_name).as_deref(),
        Some("2024年监督执纪专题记录.txt"),
        "RT02 FAIL: genuine working-dir tight-cooccurrence doc leaked out of >450 recall pool! top5={}",
        format_ranked(&res.hits[..res.hits.len().min(5)])
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 03: Large result set (>450 docs) where 250 single-term filename matches crowd out full-filename match in Lane 4.
#[test]
fn redteam_03_large_result_set_over_450_filename_lane_crowdout() {
    let root = unique_temp_dir("rt03");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    // 250 files with `党群工作部` in filename + high TF in short body (high BM25!) + distant `提醒函`
    for i in 0..250 {
        fs::write(
            corpus.join(format!("党群工作部_月度例会_{i:03}.txt")),
            format!(
                "{}{}备注：年度提醒函统计第{i}期。\n",
                "党群工作部例会纪要与党建考核推进。\n".repeat(15),
                "常规行政事务安排与后勤保障记录。\n".repeat(30)
            ),
        )
        .expect("write partial");
    }

    // 200 body-only spam files with high TF
    for i in 0..200 {
        fs::write(
            corpus.join(format!("集团综合台账_{i:03}.txt")),
            format!(
                "{}{}附录：发出提醒函记录第{i}条。\n",
                "党群工作部党建工作量化指标核算。\n".repeat(14),
                "日常值班巡查与公文流转登记。\n".repeat(30)
            ),
        )
        .expect("write spam");
    }

    // 1 core target file with BOTH terms in filename, longer formal text (so lower raw BM25), older mtime
    let target = corpus.join("提醒函_党群工作部_2024第9号.txt");
    let long_context = "依据集团党委年度监督工作部署，围绕制度执行、干部培训、基层支部规范化建设与风险排查等环节形成以下专题意见。\n".repeat(45);
    fs::write(
        &target,
        format!(
            "丹港纪提醒字2024第9号\n提醒函\n党群工作部：\n请对照整改清单落实。\n{long_context}"
        ),
    )
    .expect("write target");
    set_file_mtime(&target, 1_710_000_000);

    let db = root.join("rt03.db");
    let mut store = open_store(&db, &corpus);
    let stats = store.scan().expect("scan");
    assert_eq!(stats.indexed, 451);

    let res = store.search("提醒函 党群工作部", 10, 0).expect("search");
    println!(
        "RT03 total={} top5: {}",
        res.total,
        format_ranked(&res.hits[..res.hits.len().min(5)])
    );
    assert_eq!(res.total, 451);

    assert_eq!(
        res.hits.first().map(hit_name).as_deref(),
        Some("提醒函_党群工作部_2024第9号.txt"),
        "RT03 FAIL: full-filename match crowded out by 250 single-term filename hits! top5={}",
        format_ranked(&res.hits[..res.hits.len().min(5)])
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 04: 3-char Chinese proper noun + pinyin initials mixed query (`丹东港 cwbb`).
#[test]
fn redteam_04_proper_noun_plus_pinyin_initials_mixed_ranking() {
    let root = unique_temp_dir("rt04");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    // Subcase A: Underscore-separated filename (already indexed as `cwbb` in legacy 800k DBs!)
    // Tests whether `name_bonus` recognizes pinyin initials match in filename!
    let target_xlsx_a = corpus.join("丹东港_2026_财务报表.xlsx");
    write_minimal_xlsx(
        &target_xlsx_a,
        &[
            "丹东港口集团2026年度财务报表",
            "营业收入与利润总额核算",
            "资产负债率控制指标",
        ],
    );
    set_file_mtime(&target_xlsx_a, 1_710_000_000);

    // Subcase B: Natural Chinese filename without underscore (`丹东港2026年财务报表.xlsx`)
    // Tests whether `filename_fts_tokens` emits phrase pinyin `cwbb` despite leading `年`.
    let target_xlsx_b = corpus.join("丹东港2026年财务报表.xlsx");
    write_minimal_xlsx(
        &target_xlsx_b,
        &["丹东港口集团2026年度合并财务报表", "归母净利润专项核算"],
    );
    set_file_mtime(&target_xlsx_b, 1_710_000_000);

    // Distractor 1: high-TF `丹东港` + literal ASCII debug token `cwbb` in body
    let noise_literal = corpus.join("2026年丹东港信息系统日志.txt");
    fs::write(
        &noise_literal,
        format!(
            "{}系统调试日志：丹东港接口参数 code=cwbb 返回成功。\n",
            "丹东港港区信息化运维巡检正常。\n".repeat(12)
        ),
    )
    .expect("write noise");

    // Distractor 2: filename has `财务报表` (`cwbb`) only, body mentions `丹东港` far away
    let partial_doc = corpus.join("财务报表_2026集团汇总.txt");
    fs::write(
        &partial_doc,
        format!(
            "集团财务报表总表\n{}附注：含丹东港分公司数据。\n",
            "各子公司月度财务核算指标汇总表。\n".repeat(25)
        ),
    )
    .expect("write partial");

    let db = root.join("rt04.db");
    let mut store = open_store(&db, &corpus);
    store.scan().expect("scan");

    let res = store.search("丹东港 cwbb", 10, 0).expect("search");
    println!("RT04 ranked: {}", format_ranked(&res.hits));

    let names: Vec<String> = res.hits.iter().map(hit_name).collect();
    assert!(
        names.iter().any(|n| n == "丹东港2026年财务报表.xlsx"),
        "RT04 FAIL: natural Chinese filename `丹东港2026年财务报表.xlsx` was NOT even recalled by `丹东港 cwbb` (run_initials emitted `ncwbb` instead of `cwbb`)! got: {}",
        format_ranked(&res.hits)
    );
    assert!(
        matches!(
            names.first().map(String::as_str),
            Some("丹东港_2026_财务报表.xlsx" | "丹东港2026年财务报表.xlsx")
        ),
        "RT04 FAIL: proper noun + pinyin initials XLSX must rank #1 ahead of literal-ASCII log noise: {}",
        format_ranked(&res.hits)
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 05: 3-char proper noun + camelCase (`丹东港 WorkLink`) & acronym (`丹东港 KPI`) proximity.
#[test]
fn redteam_05_proper_noun_plus_camelcase_and_acronym_proximity() {
    let root = unique_temp_dir("rt05");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    // Subcase A: `丹东港 WorkLink` (camelCase/PascalCase)
    let wl_target = corpus.join("协同平台上线记录.txt");
    fs::write(
        &wl_target,
        "2024年推进记录：丹东港全面上线WorkLink协同办公门户，实现移动审批。",
    )
    .expect("write wl target");
    set_file_mtime(&wl_target, 1_710_000_000);

    let wl_spam = corpus.join("2026集团数字化月报大全.txt");
    fs::write(
        &wl_spam,
        format!(
            "{}{}附录：客户端支持WorkLink扫码登录。\n",
            "丹东港数字化转型与智慧码头建设进度周报。\n".repeat(25),
            "机房服务器巡检与网络带宽监控指标正常。\n".repeat(45)
        ),
    )
    .expect("write wl spam");

    // Subcase B: `丹东港 KPI` (uppercase acronym)
    let kpi_target = corpus.join("绩效考核纪要.txt");
    fs::write(
        &kpi_target,
        "2024年考核会议：丹东港口集团KPI指标体系正式下发执行。",
    )
    .expect("write kpi target");
    set_file_mtime(&kpi_target, 1_710_000_000);

    let kpi_spam = corpus.join("2026港区生产经营流水汇总.txt");
    fs::write(
        &kpi_spam,
        format!(
            "{}{}备注：年底对照KPI考核台账核验。\n",
            "丹东港集装箱吞吐量与散货作业生产统计。\n".repeat(25),
            "设备维护班组值守与安全交底常规记录。\n".repeat(45)
        ),
    )
    .expect("write kpi spam");

    let db = root.join("rt05.db");
    let mut store = open_store(&db, &corpus);
    store.scan().expect("scan");

    let res_wl = store.search("丹东港 WorkLink", 10, 0).expect("search wl");
    println!("RT05a (WorkLink) ranked: {}", format_ranked(&res_wl.hits));
    assert_eq!(
        res_wl.hits.first().map(hit_name).as_deref(),
        Some("协同平台上线记录.txt"),
        "RT05a FAIL: camelCase term `WorkLink` broke NEAR proximity! got: {}",
        format_ranked(&res_wl.hits)
    );

    let res_kpi = store.search("丹东港 KPI", 10, 0).expect("search kpi");
    println!("RT05b (KPI) ranked: {}", format_ranked(&res_kpi.hits));
    assert_eq!(
        res_kpi.hits.first().map(hit_name).as_deref(),
        Some("绩效考核纪要.txt"),
        "RT05b FAIL: proper noun + acronym tight proximity must beat spam! got: {}",
        format_ranked(&res_kpi.hits)
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 06: Filename full+prefix vs full non-prefix vs body tight co-occurrence vs partial-filename distant spam.
#[test]
fn redteam_06_filename_full_prefix_partial_vs_body_tight_balance() {
    let root = unique_temp_dir("rt06");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    let f_full_prefix = corpus.join("合规治理专项方案_2026.txt");
    fs::write(
        &f_full_prefix,
        "关于印发合规治理专项方案的通知：各部门严格按节点落实合规治理要求。",
    )
    .expect("write 1");

    let f_full_mid = corpus.join("2026年丹东港合规治理专项方案.txt");
    fs::write(
        &f_full_mid,
        "关于印发合规治理专项方案的通知：各部门严格按节点落实合规治理要求。",
    )
    .expect("write 2");

    let f_body_tight = corpus.join("年度重点工作汇报.txt");
    fs::write(
        &f_body_tight,
        "一、重点任务：全面推进合规治理专项方案落地实施，建立合规治理专项方案季度督导台账。",
    )
    .expect("write 3");

    let f_partial_distant = corpus.join("合规治理_日常会议纪要大全.txt");
    fs::write(
        &f_partial_distant,
        format!(
            "{}{}附录第99条：另行研究防汛应急专项方案。\n",
            "合规治理例会签到与常规工作传达。\n".repeat(12),
            "后勤保障与车辆调度常规登记记录。\n".repeat(45)
        ),
    )
    .expect("write 4");

    let f_distant_none = corpus.join("综合情况汇总表.txt");
    fs::write(
        &f_distant_none,
        format!(
            "全年合规治理例行检查情况。{}年底汇总其他专项方案清单。\n",
            "常规业务流水记录无异常。\n".repeat(45)
        ),
    )
    .expect("write 5");

    let db = root.join("rt06.db");
    let mut store = open_store(&db, &corpus);
    store.scan().expect("scan");
    drop(store);

    // Equal mtime for clean weight comparison
    let t = now_secs() - 86_400.0;
    for p in [
        &f_full_prefix,
        &f_full_mid,
        &f_body_tight,
        &f_partial_distant,
        &f_distant_none,
    ] {
        set_db_mtime(&db, p, t);
    }

    let store = open_store(&db, &corpus);
    let res = store.search("合规治理 专项方案", 10, 0).expect("search");
    let names: Vec<String> = res.hits.iter().map(hit_name).collect();
    println!("RT06 ranked: {}", format_ranked(&res.hits));

    assert_eq!(names.len(), 5);
    assert_eq!(
        names[0],
        "合规治理专项方案_2026.txt",
        "RT06 FAIL: full+prefix filename match must be #1: {}",
        format_ranked(&res.hits)
    );
    assert_eq!(
        names[1],
        "2026年丹东港合规治理专项方案.txt",
        "RT06 FAIL: full non-prefix filename match must be #2: {}",
        format_ranked(&res.hits)
    );
    let pos_tight = names
        .iter()
        .position(|n| n == "年度重点工作汇报.txt")
        .expect("tight");
    let pos_partial = names
        .iter()
        .position(|n| n == "合规治理_日常会议纪要大全.txt")
        .expect("partial");
    let pos_none = names
        .iter()
        .position(|n| n == "综合情况汇总表.txt")
        .expect("none");
    assert!(
        pos_tight < pos_partial,
        "RT06 FAIL: focused tight body co-occurrence should beat distant partial-filename spam: {}",
        format_ranked(&res.hits)
    );
    assert!(
        pos_partial < pos_none,
        "RT06 FAIL: partial filename should beat unrelated distant doc: {}",
        format_ranked(&res.hits)
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 07: Extension keyword in query (`合规审计 docx`) — genuine `.docx` vs `.txt` mentioning "docx" in body.
#[test]
fn redteam_07_filename_extension_match_vs_body_literal_ext_mention() {
    let root = unique_temp_dir("rt07");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    let real_docx = corpus.join("合规审计报告.docx");
    write_ooxml_word_doc(
        &real_docx,
        &["2026年度合规审计报告正式版，涵盖财务内控与采购流程审查结论。"],
    );
    set_file_mtime(&real_docx, 1_710_000_000);

    // A .txt file whose body happens to say `合规审计` tightly adjacent to `docx`!
    let txt_mention = corpus.join("格式转换备忘.txt");
    fs::write(
        &txt_mention,
        "请把合规审计docx模板转换成PDF后上传OA系统，确认合规审计docx排版无误。",
    )
    .expect("write txt");

    let db = root.join("rt07.db");
    let mut store = open_store(&db, &corpus);
    store.scan().expect("scan");

    let res = store.search("合规审计 docx", 10, 0).expect("search");
    println!("RT07 ranked: {}", format_ranked(&res.hits));

    assert_eq!(
        res.hits.first().map(hit_name).as_deref(),
        Some("合规审计报告.docx"),
        "RT07 FAIL: real `.docx` matching stem+extension lost to `.txt` mentioning `docx` in body: {}",
        format_ranked(&res.hits)
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 08: Office `~$` temporary lock file must NEVER outrank valid real documents!
#[test]
fn redteam_08_lockfile_tilde_dollar_never_beats_real_documents() {
    let root = unique_temp_dir("rt08");
    let corpus = root.join("正式目录");
    fs::create_dir_all(&corpus).expect("mkdir");

    // 1) Real full-match DOCX
    let real_full = corpus.join("丹东港合规审计报告.docx");
    write_ooxml_word_doc(
        &real_full,
        &["丹东港合规审计专项报告：围绕物资采购与工程招投标开展全面核查。"],
    );
    set_file_mtime(&real_full, 1_710_000_000);

    // 2) Real body-tight DOCX (unrelated filename, older mtime)
    let real_body = corpus.join("年度工作总结.docx");
    write_ooxml_word_doc(
        &real_body,
        &["2024年重点成效：圆满完成丹东港合规审计专项核查任务，形成闭环整改清单。"],
    );
    set_file_mtime(&real_body, 1_710_000_000);

    // 3) Real-world 162-byte Word/WPS `~$` lock file (corrupt/binary non-zip, filename-only fallback, brand-new)
    let lock_file = corpus.join("~$丹东港合规审计报告.docx");
    let mut lock_bytes = vec![0x0A, 0x41, 0x64, 0x6D, 0x69, 0x6E];
    lock_bytes.resize(162, 0x00);
    fs::write(&lock_file, &lock_bytes).expect("write lock file");

    let db = root.join("rt08.db");
    let mut store = open_store(&db, &corpus);
    store.scan().expect("scan");

    let res = store.search("丹东港 合规审计", 10, 0).expect("search");
    let names: Vec<String> = res.hits.iter().map(hit_name).collect();
    println!("RT08 ranked: {}", format_ranked(&res.hits));

    assert_eq!(
        names.first().map(String::as_str),
        Some("丹东港合规审计报告.docx"),
        "RT08 FAIL: real full DOCX must be #1: {}",
        format_ranked(&res.hits)
    );
    let pos_body = names
        .iter()
        .position(|n| n == "年度工作总结.docx")
        .expect("real body doc must be present");
    if let Some(pos_lock) = names.iter().position(|n| n == "~$丹东港合规审计报告.docx") {
        assert!(
            pos_body < pos_lock,
            "RT08 FAIL: corrupt `~$` Office lock file outranked valid real document `年度工作总结.docx`! {}",
            format_ranked(&res.hits)
        );
    }

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 09: Noise path hierarchy + innocent directory containing `Cache` (`WorklinkCache`).
#[test]
fn redteam_09_noise_paths_hierarchy_and_worklinkcache_innocence() {
    let root = unique_temp_dir("rt09");
    let d_work = root.join("正式工作");
    let d_worklink = root.join("WorklinkCache");
    let d_cache = root.join("SomeApp").join("Cache");
    let d_wechat = root
        .join("WeChat Files")
        .join("wxid_abc")
        .join("FileStorage")
        .join("File")
        .join("2026-07");
    let d_wps_bak = root.join("kingsoft").join("office6").join("backup");
    for d in [&d_work, &d_worklink, &d_cache, &d_wechat, &d_wps_bak] {
        fs::create_dir_all(d).expect("mkdir");
    }

    let body = "关于健全廉洁风险防控机制的实施意见：构建全流程廉洁风险防控机制闭环。";
    let f_work = d_work.join("廉洁风险防控机制.txt");
    let f_worklink = d_worklink.join("廉洁风险防控机制.txt");
    let f_cache = d_cache.join("廉洁风险防控机制.txt");
    let f_wechat = d_wechat.join("廉洁风险防控机制.txt");
    let f_wps_bak = d_wps_bak.join("廉洁风险防控机制.txt");
    for f in [&f_work, &f_worklink, &f_cache, &f_wechat, &f_wps_bak] {
        fs::write(f, body).expect("write");
    }

    let db = root.join("rt09.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");
    drop(store);

    // Give noise directories brand-new timestamps while WorklinkCache is 30 days older!
    let now = now_secs();
    set_db_mtime(&db, &f_work, now - 10.0 * 86_400.0);
    set_db_mtime(&db, &f_worklink, now - 30.0 * 86_400.0);
    set_db_mtime(&db, &f_cache, now - 60.0);
    set_db_mtime(&db, &f_wechat, now - 30.0);
    set_db_mtime(&db, &f_wps_bak, now - 10.0);

    let store = open_store(&db, &root);
    let res = store.search("廉洁风险 防控机制", 10, 0).expect("search");
    println!("RT09 ranked:");
    for (i, h) in res.hits.iter().enumerate() {
        println!("  #{} {} (score={:.2})", i + 1, h.path, h.score);
    }

    let pos_of = |needle: &str| {
        res.hits
            .iter()
            .position(|h| h.path.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle}"))
    };
    let p_work = pos_of("正式工作");
    let p_wl = pos_of("WorklinkCache");
    let p_cache = pos_of("SomeApp");
    let p_wc = pos_of("WeChat Files");
    let p_bak = pos_of("kingsoft");

    assert!(
        p_work < p_wl && p_wl < p_cache && p_cache < p_wc && p_wc < p_bak,
        "RT09 FAIL: expected 正式工作 < WorklinkCache < Cache < WeChat Files < kingsoft backup, got positions ({p_work}, {p_wl}, {p_cache}, {p_wc}, {p_bak})"
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 10: Same-name multi-version family (`_v1`/`_v2`/`_初稿`/`_定稿`/`_终稿`/`(1)`).
#[test]
fn redteam_10_multiversion_family_final_v2_beat_v1_draft_and_copy1() {
    let root = unique_temp_dir("rt10");
    let corpus = root.join("制度文件");
    fs::create_dir_all(&corpus).expect("mkdir");

    let body =
        "丹东港口集团2026年安全生产考核办法：明确安全生产责任制、隐患排查治理与月度考核细则。";
    let f_draft = corpus.join("2026年安全生产考核办法_初稿.txt");
    let f_v1 = corpus.join("2026年安全生产考核办法_v1.txt");
    let f_v2 = corpus.join("2026年安全生产考核办法_v2.txt");
    let f_dinggao = corpus.join("2026年安全生产考核办法_定稿.txt");
    let f_zhonggao = corpus.join("2026年安全生产考核办法_终稿.txt");
    let f_copy1 = corpus.join("2026年安全生产考核办法_终稿 (1).txt");

    for f in [&f_draft, &f_v1, &f_v2, &f_dinggao, &f_zhonggao, &f_copy1] {
        fs::write(f, body).expect("write version");
    }

    let db = root.join("rt10.db");
    let mut store = open_store(&db, &corpus);
    store.scan().expect("scan");
    drop(store);

    // Same-day / synced-folder timestamps, except browser duplicate `(1)` is 1 hour NEWER!
    let base_t = now_secs() - 3.0 * 86_400.0;
    for f in [&f_draft, &f_v1, &f_v2, &f_dinggao, &f_zhonggao] {
        set_db_mtime(&db, f, base_t);
    }
    set_db_mtime(&db, &f_copy1, base_t + 3600.0);

    let store = open_store(&db, &corpus);
    let res = store.search("安全生产考核办法", 10, 0).expect("search");
    let names: Vec<String> = res.hits.iter().map(hit_name).collect();
    println!("RT10 ranked: {}", format_ranked(&res.hits));

    let pos = |name: &str| {
        names
            .iter()
            .position(|n| n == name)
            .unwrap_or_else(|| panic!("missing {name}"))
    };
    let p_zg = pos("2026年安全生产考核办法_终稿.txt");
    let p_dg = pos("2026年安全生产考核办法_定稿.txt");
    let p_v2 = pos("2026年安全生产考核办法_v2.txt");
    let p_v1 = pos("2026年安全生产考核办法_v1.txt");
    let p_draft = pos("2026年安全生产考核办法_初稿.txt");
    let p_copy1 = pos("2026年安全生产考核办法_终稿 (1).txt");

    assert!(
        p_zg < p_copy1,
        "RT10 FAIL: clean `_终稿.txt` must beat duplicate `_终稿 (1).txt` even when `(1)` is 1h newer! {}",
        format_ranked(&res.hits)
    );
    assert!(
        p_zg < p_v2 && p_dg < p_v2,
        "RT10 FAIL: `_终稿`/`_定稿` must outrank `_v2` when mtime is equal! {}",
        format_ranked(&res.hits)
    );
    assert!(
        p_v2 < p_v1 && p_v1 < p_draft,
        "RT10 FAIL: expected `_v2` > `_v1` > `_初稿`! {}",
        format_ranked(&res.hits)
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 11: `OR` + `AND` query (`(提醒函 OR 督办函 OR 警示函) 党群工作部`) proximity & filename coverage.
#[test]
fn redteam_11_or_query_proximity_and_filename_coverage() {
    let root = unique_temp_dir("rt11");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    // 1) Target with full logical filename match (`提醒函` + `党群工作部`), older 2024
    let target_name = corpus.join("提醒函_党群工作部.txt");
    fs::write(
        &target_name,
        "提醒函：党群工作部请于本周五前报送党建自查台账。",
    )
    .expect("write 1");
    set_file_mtime(&target_name, 1_710_000_000);

    // 2) Body tight co-occurrence using second OR branch (`督办函` + `党群工作部`), realistic length, older 2024
    let body_tight = corpus.join("日常纪检记录.txt");
    let log_pad =
        "本周例行开展基层走访调研、制度学习与日常公文流转核查，未见异常情况。\n".repeat(25);
    fs::write(
        &body_tight,
        format!("{log_pad}2024年监督日志：针对专项检查问题，向党群工作部下发督办函一份并跟踪落实。\n{log_pad}"),
    )
    .expect("write 2");
    set_file_mtime(&body_tight, 1_710_000_000);

    // 3) Huge high-TF spam doc using third OR branch (`警示函` far from 25x `党群工作部`), brand-new 2026
    let body_spam = corpus.join("2026全年党建台账汇总.txt");
    fs::write(
        &body_spam,
        format!(
            "{}{}备注：全年累计发出警示函共两份。\n",
            "责任部门：党群工作部 落实党建与思想政治工作指标。\n".repeat(25),
            "例行会议签到与常规行政流转正常记录。\n".repeat(45)
        ),
    )
    .expect("write 3");

    let db = root.join("rt11.db");
    let mut store = open_store(&db, &corpus);
    store.scan().expect("scan");

    let res = store
        .search("(提醒函 OR 督办函 OR 警示函) 党群工作部", 10, 0)
        .expect("search");
    let names: Vec<String> = res.hits.iter().map(hit_name).collect();
    println!("RT11 ranked: {}", format_ranked(&res.hits));

    assert_eq!(
        names.first().map(String::as_str),
        Some("提醒函_党群工作部.txt"),
        "RT11 FAIL: filename-matched OR-branch target must be #1: {}",
        format_ranked(&res.hits)
    );
    let pos_tight = names
        .iter()
        .position(|n| n == "日常纪检记录.txt")
        .expect("tight");
    let pos_spam = names
        .iter()
        .position(|n| n == "2026全年党建台账汇总.txt")
        .expect("spam");
    assert!(
        pos_tight < pos_spam,
        "RT11 FAIL: OR-branch tight body co-occurrence (`督办函`+`党群工作部`) lost to huge distant spam! {}",
        format_ranked(&res.hits)
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 12: `*.docx` glob + `-草稿 -模板` exclusions + multi-term proximity ranking.
#[test]
fn redteam_12_exclusion_minus_and_ext_glob_with_proximity() {
    let root = unique_temp_dir("rt12");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    let formal_docx = corpus.join("丹东港2026预算执行方案_正式.docx");
    write_ooxml_word_doc(
        &formal_docx,
        &["丹东港2026年度预算执行专项方案正式印发实施。"],
    );
    set_file_mtime(&formal_docx, 1_710_000_000);

    let spam_docx = corpus.join("集团综合财务说明.docx");
    let mut spam_paras: Vec<String> = (1..=25)
        .map(|i| format!("第{i}条 丹东港财务核算常规明细数据核对。"))
        .collect();
    for _ in 0..40 {
        spam_paras.push("常规行政经费与差旅报销登记流水说明。".to_string());
    }
    spam_paras.push("附录：全年预算执行率达标。".to_string());
    let spam_refs: Vec<&str> = spam_paras.iter().map(String::as_str).collect();
    write_ooxml_word_doc(&spam_docx, &spam_refs);

    let draft_docx = corpus.join("丹东港2026预算执行方案_草稿.docx");
    write_ooxml_word_doc(&draft_docx, &["丹东港预算执行方案草稿，暂未定稿。"]);

    let tpl_docx = corpus.join("丹东港预算执行模板.docx");
    write_ooxml_word_doc(&tpl_docx, &["丹东港预算执行填报模板。"]);

    let formal_txt = corpus.join("丹东港2026预算执行方案_正式.txt");
    fs::write(&formal_txt, "丹东港预算执行方案纯文本备份。").expect("write txt");

    let db = root.join("rt12.db");
    let mut store = open_store(&db, &corpus);
    store.scan().expect("scan");

    let res = store
        .search("*.docx 丹东港 预算执行 -草稿 -模板", 10, 0)
        .expect("search");
    let names: Vec<String> = res.hits.iter().map(hit_name).collect();
    println!("RT12 ranked: {}", format_ranked(&res.hits));

    assert_eq!(
        names,
        vec![
            "丹东港2026预算执行方案_正式.docx".to_string(),
            "集团综合财务说明.docx".to_string()
        ],
        "RT12 FAIL: expected exact 2 .docx hits ranked formal > spam, got: {}",
        format_ranked(&res.hits)
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 13: Quoted phrase + term (`"三重一大" 廉洁风险`) proximity ranking & phrase integrity.
#[test]
fn redteam_13_quoted_phrase_plus_term_proximity_ranking() {
    let root = unique_temp_dir("rt13");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    let target = corpus.join("制度汇编.txt");
    fs::write(
        &target,
        "核心要求：严格执行三重一大决策程序与廉洁风险防控机制。",
    )
    .expect("write target");
    set_file_mtime(&target, 1_710_000_000);

    let spam = corpus.join("2026工作报告大全.txt");
    fs::write(
        &spam,
        format!(
            "{}{}第九章附则：加强日常廉洁风险排查。\n",
            "深入落实三重一大决策制度清单与党委前置研究程序。\n".repeat(20),
            "生产调度与码头吞吐量季度例行通报内容。\n".repeat(45)
        ),
    )
    .expect("write spam");

    // Broken phrase: has `三重` and `一大` far apart + `廉洁风险` -> MUST NOT match `"三重一大"`
    let broken = corpus.join("散词噪声.txt");
    fs::write(
        &broken,
        "建立三重保障体系后形成一大批优秀成果，同时做好廉洁风险评估。",
    )
    .expect("write broken");

    let db = root.join("rt13.db");
    let mut store = open_store(&db, &corpus);
    store.scan().expect("scan");

    let res = store
        .search("\"三重一大\" 廉洁风险", 10, 0)
        .expect("search");
    let names: Vec<String> = res.hits.iter().map(hit_name).collect();
    println!("RT13 ranked: {}", format_ranked(&res.hits));

    assert_eq!(
        names,
        vec![
            "制度汇编.txt".to_string(),
            "2026工作报告大全.txt".to_string()
        ],
        "RT13 FAIL: quoted phrase + term ranking/precision failed: {}",
        format_ranked(&res.hits)
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 14: Traditional/Simplified Chinese mixed queries (`財務報表 審計` & `軟體開發 專案`) filename boost & proximity.
#[test]
fn redteam_14_traditional_simplified_mixed_filename_and_proximity() {
    let root = unique_temp_dir("rt14");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    // Subcase A: Traditional character query `財務報表 審計` against Simplified files
    let simp_fname = corpus.join("2026年财务报表审计报告.txt");
    fs::write(
        &simp_fname,
        "丹东港口集团财务报表审计结论为标准无保留意见。",
    )
    .expect("write simp fname");
    set_file_mtime(&simp_fname, 1_710_000_000);

    let simp_tight = corpus.join("党委会纪要.txt");
    fs::write(&simp_tight, "专题审议年度财务报表审计整改落实情况。").expect("write simp tight");

    let simp_spam = corpus.join("集团年度综合汇编.txt");
    fs::write(
        &simp_spam,
        format!(
            "{}{}附录：待外部机构审计复核。\n",
            "集团季度财务报表编制规范与数据填报。\n".repeat(25),
            "后勤保障与物业管理常规巡检记录。\n".repeat(45)
        ),
    )
    .expect("write simp spam");

    // Subcase B: Regional Traditional phrase `軟體開發 專案` against Simplified files
    let tw_fname = corpus.join("软件开发项目实施方案.txt");
    fs::write(&tw_fname, "港口调度软件开发项目进度里程碑与验收标准。").expect("write tw fname");
    set_file_mtime(&tw_fname, 1_710_000_000);

    let tw_spam = corpus.join("信息化周报汇总.txt");
    fs::write(
        &tw_spam,
        format!(
            "{}{}备注：下月启动新项目立项。\n",
            "软件开发团队每周代码评审与缺陷修复记录。\n".repeat(20),
            "机房空调巡检与UPS电源切换测试。\n".repeat(40)
        ),
    )
    .expect("write tw spam");

    let db = root.join("rt14.db");
    let mut store = open_store(&db, &corpus);
    store.scan().expect("scan");

    let res_a = store.search("財務報表 審計", 10, 0).expect("search trad");
    let names_a: Vec<String> = res_a.hits.iter().map(hit_name).collect();
    println!(
        "RT14a (財務報表 審計) ranked: {}",
        format_ranked(&res_a.hits)
    );

    assert_eq!(
        names_a,
        vec![
            "2026年财务报表审计报告.txt".to_string(),
            "党委会纪要.txt".to_string(),
            "集团年度综合汇编.txt".to_string()
        ],
        "RT14a FAIL: Traditional query must trigger Simplified filename boost & proximity! {}",
        format_ranked(&res_a.hits)
    );
    // Verify the Simplified filename actually received significant filename bonus over body-only tight match!
    let score_gap = res_a.hits[1].score - res_a.hits[0].score;
    assert!(
        score_gap >= 10.0,
        "RT14a FAIL: Traditional query `財務報表 審計` gave insufficient filename bonus to Simplified filename `2026年财务报表审计报告.txt` (gap={score_gap:.2}, expected >=10.0): {}",
        format_ranked(&res_a.hits)
    );

    let res_b = store.search("軟體開發 專案", 10, 0).expect("search tw");
    println!(
        "RT14b (軟體開發 專案) ranked: {}",
        format_ranked(&res_b.hits)
    );
    assert_eq!(
        res_b.hits.first().map(hit_name).as_deref(),
        Some("软件开发项目实施方案.txt"),
        "RT14b FAIL: Regional Traditional phrase query failed to rank Simplified target #1: {}",
        format_ranked(&res_b.hits)
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 15: Mixed enterprise formats — GBK `.zip` inner Chinese file + legacy `.doc` + GBK `.rtf` + `.docx` + `.ofd` + `.xlsx`.
#[test]
fn redteam_15_mixed_formats_zip_gbk_doc_rtf_docx_xlsx_ofd_ranking() {
    let root = unique_temp_dir("rt15");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    // 1) DOCX (full filename + tight body)
    write_ooxml_word_doc(
        &corpus.join("港口安全专项督查方案.docx"),
        &["2026年港口安全专项督查工作方案，全面排查危险品堆场隐患。"],
    );

    // 2) OFD (full filename + tight body)
    write_minimal_ofd(
        &corpus.join("关于开展港口安全专项督查的通知.ofd"),
        &["丹东港集团关于开展港口安全专项督查的正式通知。"],
    );

    // 3) Legacy GBK RTF (full filename + tight body)
    fs::write(
        corpus.join("2026港口安全专项督查说明.rtf"),
        encode_gbk_rtf("2026年港口安全专项督查现场检查要点与评分细则。"),
    )
    .expect("write rtf");

    // 4) Legacy OLE2 .doc (full filename + tight body)
    write_ole_doc(
        &corpus.join("港口安全专项督查历史底稿.doc"),
        "历史归档：港口安全专项督查复查验收意见书。",
    );

    // 5) Raw GBK ZIP with Chinese inner filename (full inner filename + tight body)
    let (gbk_inner, _, had_err) = encoding_rs::GB18030.encode("附件2：港口安全专项督查报告.txt");
    assert!(!had_err);
    write_raw_gbk_zip(
        &corpus.join("督查材料打包.zip"),
        &gbk_inner,
        "附件2：港口安全专项督查综合评估报告，附整改台账。\n".as_bytes(),
    );

    // 6) XLSX spam table (30 rows repeating `港口安全`, `专项督查` once far away in row 35, unrelated filename)
    let mut ss: Vec<String> = (1..=30)
        .map(|i| format!("第{i}项 港口安全常规巡检打卡记录无异常"))
        .collect();
    for i in 1..=20 {
        ss.push(format!("后勤车辆与食堂卫生例行检查第{i}条"));
    }
    ss.push("年度备注：配合上级完成一次专项督查迎检".to_string());
    let ss_refs: Vec<&str> = ss.iter().map(String::as_str).collect();
    write_minimal_xlsx(&corpus.join("2026港区月度巡检汇总.xlsx"), &ss_refs);

    let db = root.join("rt15.db");
    let mut store = open_store(&db, &corpus);
    store.scan().expect("scan");

    let res = store.search("港口安全 专项督查", 20, 0).expect("search");
    println!("RT15 total={} ranked:", res.total);
    for (i, h) in res.hits.iter().enumerate() {
        println!("  #{} {} (score={:.2})", i + 1, h.path, h.score);
    }

    assert_eq!(
        res.hits.len(),
        6,
        "RT15 FAIL: expected all 6 formats (.docx/.ofd/.rtf/.doc/.zip!/inner/.xlsx) recalled, got {}",
        res.hits.len()
    );
    // Verify ZIP inner Chinese filename has ZERO CP437 mojibake
    let zip_hit = res
        .hits
        .iter()
        .find(|h| h.path.contains("!/"))
        .expect("zip inner hit present");
    assert!(
        zip_hit.path.ends_with("!/附件2：港口安全专项督查报告.txt"),
        "RT15 FAIL: GBK zip inner path garbled: {}",
        zip_hit.path
    );
    // The distant-spam XLSX must rank LAST (all 5 focused docs above it!)
    assert_eq!(
        res.hits.last().map(hit_name).as_deref(),
        Some("2026港区月度巡检汇总.xlsx"),
        "RT15 FAIL: distant spam XLSX should rank below all 5 focused/filename-matched formats!"
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 16: Pagination consistency (`offset=0,limit=5` + `offset=5,limit=5` + `offset=10,limit=5` == `offset=0,limit=15`)
/// AND ranking parity between `skip_heavy_snippets=false` (CLI) and `skip_heavy_snippets=true` (GUI/MCP).
#[test]
fn redteam_16_pagination_consistency_and_skip_heavy_snippets_parity() {
    let root = unique_temp_dir("rt16");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    // Create documents with closely spaced scores around the page-1/page-2 boundary (rank 5-6),
    // mixing filename-only pinyin/text hits and body-only exact-word hits so Stage-2 post-slice
    // `-1.5` re-ranking & `skip_heavy_snippets` CLI-vs-GUI divergence are directly tested!
    for i in 0..8 {
        // Real text docs with unrelated filename (NO `合规`/`审查` in filename!) and tight body match.
        // Stage-2 applies `-1.5` ONLY when snippet is hydrated (`skip_heavy_snippets=false`)!
        let pad = "日常行政会议纪要及例行情况通报说明。".repeat(30 + i * 2);
        fs::write(
            corpus.join(format!("工作记录_{i:02}.txt")),
            format!("专题研究：合规审查工作同步推进。{pad}"),
        )
        .expect("write txt");
    }
    for i in 0..8 {
        // Real text docs where `合规` and `审查` are tightly adjacent inside a longer doc AND filename
        // does NOT trigger ExactWord (only generic name), plus slightly higher raw BM25 (2 occurrences)
        // vs docs whose filename has non-boundary match or distant body.
        let pad = "常规业务巡查登记无异常。".repeat(6 + i);
        fs::write(
            corpus.join(format!("台账资料_{i:02}.txt")),
            format!("合规建设方案推进。{}审查流程核验说明。", pad.repeat(6)),
        )
        .expect("write txt2");
    }
    // 5 binary files named with `合规` + `审查` in filename -> strong filename match, status=SKIPPED (empty snippet)
    for i in 0..5 {
        fs::write(
            corpus.join(format!("年度归档审查合规_{i:02}.bin")),
            b"\x00\x01\x02\x03BINARY_BLOB",
        )
        .expect("write bin");
    }
    // 4 text docs where `合规`+`审查` appear ONLY via pinyin/body-distant + tight body boundary competitor:
    // Give them tight NEAR in body with NO ExactWord in filename AND make `合规`+`审查` appear ONLY
    // past 260 KiB (> SNIPPET_READ_LIMIT = 256 KiB) so hydrated snippet does NOT contain `合规`/`审查`!
    let big_pad = "港区常规调度记录与日常值守日志无异常情况汇总说明。\n".repeat(4_000); // ~300 KiB
    for i in 0..4 {
        fs::write(
            corpus.join(format!("长卷档案_{i:02}.txt")),
            format!("{big_pad}卷尾附注：完成合规审查闭环核验第{i}项。\n"),
        )
        .expect("write long");
    }

    let db = root.join("rt16.db");
    let mut store = open_store(&db, &corpus);
    store.scan().expect("scan");

    let full = store.search("合规 审查", 15, 0).expect("full 0..15");
    let p1 = store.search("合规 审查", 5, 0).expect("page 1");
    let p2 = store.search("合规 审查", 5, 5).expect("page 2");
    let p3 = store.search("合规 审查", 5, 10).expect("page 3");

    let full_ids: Vec<i64> = full.hits.iter().map(|h| h.id).collect();
    let paged_hits: Vec<SearchHit> = p1
        .hits
        .iter()
        .chain(p2.hits.iter())
        .chain(p3.hits.iter())
        .cloned()
        .collect();
    let paged_ids: Vec<i64> = paged_hits.iter().map(|h| h.id).collect();

    println!("RT16 full(0..15):  {}", format_ranked(&full.hits));
    println!("RT16 paged(5+5+5): {}", format_ranked(&paged_hits));

    // 1) No duplicates across pages
    let uniq: HashSet<i64> = paged_ids.iter().copied().collect();
    assert_eq!(
        uniq.len(),
        paged_ids.len(),
        "RT16 FAIL: duplicate hits found across pages! paged_ids={paged_ids:?}"
    );

    // 2) Exact sequence equality between paged (0..5 + 5..10 + 10..15) and single query (0..15)
    assert_eq!(
        paged_ids, full_ids,
        "RT16 FAIL: paged results diverge from single-page results (Stage-2 post-slice re-sort bug)!\nfull ={}\npaged={}",
        format_ranked(&full.hits),
        format_ranked(&paged_hits)
    );

    // 3) Monotonic non-decreasing scores across page boundaries
    for win in paged_hits.windows(2) {
        assert!(
            win[0].score <= win[1].score + 1e-9,
            "RT16 FAIL: non-monotonic score across pagination boundary: {} ({:.2}) > {} ({:.2})",
            hit_name(&win[0]),
            win[0].score,
            hit_name(&win[1]),
            win[1].score
        );
    }

    // 4) Parity between CLI (`skip_heavy_snippets=false`) and GUI/MCP (`skip_heavy_snippets=true`)
    let fast_full = store
        .search_filtered(
            "合规 审查",
            15,
            0,
            &SearchFilter {
                skip_heavy_snippets: true,
                ..SearchFilter::default()
            },
        )
        .expect("fast full");
    let fast_ids: Vec<i64> = fast_full.hits.iter().map(|h| h.id).collect();
    assert_eq!(
        fast_ids, full_ids,
        "RT16 FAIL: GUI/MCP (`skip_heavy_snippets=true`) ranking differs from CLI (`skip_heavy_snippets=false`)!\ncli ={}\nfast={}",
        format_ranked(&full.hits),
        format_ranked(&fast_full.hits)
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 17: Pagination consistency across the `offset = 400` reranker cliff (430 docs).
#[test]
fn redteam_17_pagination_consistency_across_400_boundary() {
    let root = unique_temp_dir("rt17");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    // 10 high-TF docs in `kingsoft\office6\backup` (raw BM25 ranks them high, multi-signal rerank demotes them!)
    // + 5 top-ranked working docs + 415 regular docs = 430 total docs.
    let wps_bak = corpus.join("kingsoft").join("office6").join("backup");
    fs::create_dir_all(&wps_bak).expect("mkdir wps");
    for i in 0..10 {
        fs::write(
            wps_bak.join(format!("备份台账_{i:02}.txt")),
            format!(
                "{}备份记录第{i}条。\n",
                "合规检查与安全巡检汇总数据。\n".repeat(12)
            ),
        )
        .expect("write bak");
    }
    for i in 0..5 {
        fs::write(
            corpus.join(format!("合规巡检专项报告_{i:02}.txt")),
            format!("合规巡检专项报告第{i}份：全面落实合规巡检整改要求。"),
        )
        .expect("write top");
    }
    for i in 0..415 {
        fs::write(
            corpus.join(format!("日常记录_{i:03}.txt")),
            format!(
                "例行合规工作登记第{i}条。{}月底完成巡检复核。\n",
                "常规运营调度记录无异常。".repeat(8 + (i % 5))
            ),
        )
        .expect("write reg");
    }

    let db = root.join("rt17.db");
    let mut store = open_store(&db, &corpus);
    let stats = store.scan().expect("scan");
    assert_eq!(stats.indexed, 430);

    let fast = SearchFilter {
        skip_heavy_snippets: true,
        ..SearchFilter::default()
    };

    // Collect ALL 400 hits from offset=0..400 (two pages of 200)
    let page_0_200 = store
        .search_filtered("合规 巡检", 200, 0, &fast)
        .expect("page 0..200");
    let page_200_400 = store
        .search_filtered("合规 巡检", 200, 200, &fast)
        .expect("page 200..400");
    let seen_0_400: HashSet<i64> = page_0_200
        .hits
        .iter()
        .chain(page_200_400.hits.iter())
        .map(|h| h.id)
        .collect();

    // Now fetch across the 400 boundary: offset=395 (5 hits) and offset=400 (5 hits)
    let page_395 = store
        .search_filtered("合规 巡检", 5, 395, &fast)
        .expect("page 395");
    let page_400 = store
        .search_filtered("合规 巡检", 5, 400, &fast)
        .expect("page 400");

    println!("RT17 offset=0..5: {}", format_ranked(&page_0_200.hits[..5]));
    println!("RT17 offset=395:  {}", format_ranked(&page_395.hits));
    println!("RT17 offset=400:  {}", format_ranked(&page_400.hits));

    assert_eq!(page_395.hits.len(), 5);
    assert_eq!(page_400.hits.len(), 5);

    // Zero overlap between page_400 and ANY hit already returned in offset=0..400!
    let dup_with_earlier: Vec<String> = page_400
        .hits
        .iter()
        .filter(|h| seen_0_400.contains(&h.id))
        .map(hit_name)
        .collect();

    assert!(
        dup_with_earlier.is_empty(),
        "RT17 FAIL: offset=400 boundary cliff re-emitted hits already shown in offset=0..400! duplicates={dup_with_earlier:?}"
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 18: MCP duplicate-copy folding primary selection adversarial (working dir vs `(1)` vs `- 副本` vs WeChat vs WPS backup vs Cache).
#[test]
fn redteam_18_mcp_dedup_folding_primary_selection_adversarial() {
    let root = unique_temp_dir("rt18");
    let d_work = root.join("正式目录");
    let d_worklink = root.join("WorklinkCache");
    let d_cache = root.join("App").join("Cache");
    let d_wechat = root
        .join("WeChat Files")
        .join("wxid_01")
        .join("FileStorage")
        .join("File")
        .join("2026-07");
    let d_wps_bak = root.join("kingsoft").join("office6").join("backup");
    for d in [&d_work, &d_worklink, &d_cache, &d_wechat, &d_wps_bak] {
        fs::create_dir_all(d).expect("mkdir");
    }

    // Bucket 1: 7 byte-identical copies
    let body1 = "丹东港口集团预算审批管理办法：所有超预算支出须经财务总监与党委会前置审议批准。";
    let b1_work = d_work.join("预算审批制度.txt");
    let b1_copy1 = d_work.join("预算审批制度 (1).txt");
    let b1_fuben = d_work.join("预算审批制度 - 副本.txt");
    let b1_worklink = d_worklink.join("预算审批制度.txt");
    let b1_cache = d_cache.join("预算审批制度.txt");
    let b1_wechat = d_wechat.join("预算审批制度.txt");
    let b1_wps = d_wps_bak.join("预算审批制度_0714.txt");
    for p in [
        &b1_work,
        &b1_copy1,
        &b1_fuben,
        &b1_worklink,
        &b1_cache,
        &b1_wechat,
        &b1_wps,
    ] {
        fs::write(p, body1).expect("write b1");
    }

    // Bucket 2: 2 byte-identical copies ONLY in WeChat Files and kingsoft\office6\backup
    let body2 = "专项采购招投标异常线索核查记录表：独立样本内容用于测试噪声路径主本优先级。";
    let b2_wechat = d_wechat.join("采购核查记录.txt");
    let b2_wps = d_wps_bak.join("采购核查记录_0714.txt");
    fs::write(&b2_wechat, body2).expect("write b2 wc");
    fs::write(&b2_wps, body2).expect("write b2 wps");

    let db = root.join("rt18.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");
    drop(store);

    // Deliberately make noisy/duplicate copies NEWER than the clean original!
    let now = now_secs();
    set_db_mtime(&db, &b1_work, now - 10.0 * 86_400.0);
    set_db_mtime(&db, &b1_worklink, now - 20.0 * 86_400.0);
    set_db_mtime(&db, &b1_copy1, now - 3600.0);
    set_db_mtime(&db, &b1_fuben, now - 1800.0);
    set_db_mtime(&db, &b1_wechat, now - 300.0);
    set_db_mtime(&db, &b1_wps, now - 60.0);
    set_db_mtime(&db, &b1_cache, now - 10.0);
    set_db_mtime(&db, &b2_wechat, now - 300.0);
    set_db_mtime(&db, &b2_wps, now - 10.0);

    let store = open_store(&db, &root);
    let opts = AgentSearchOptions {
        limit: 10,
        offset: 0,
        max_tokens: Some(3000),
        snippet_chars: 120,
        dedup: true,
        max_other_paths: 3,
    };

    let res1 = execute_agent_search(&store, "预算审批", &SearchFilter::default(), &opts)
        .expect("mcp search 1");
    println!(
        "RT18a primary={} copies={:?} folded={} others={:?} omitted={:?}",
        res1.hits[0].path,
        res1.hits[0].copies,
        res1.dedup_folded,
        res1.hits[0].other_paths,
        res1.hits[0].other_paths_omitted
    );
    assert_eq!(res1.returned, 1, "all 7 copies must fold into 1 hit");
    assert_eq!(res1.hits[0].copies, Some(7));
    assert_eq!(res1.dedup_folded, 6);
    assert_eq!(
        res1.hits[0].other_paths.as_ref().map(Vec::len),
        Some(3),
        "max_other_paths=3 must cap other_paths"
    );
    assert_eq!(res1.hits[0].other_paths_omitted, Some(3));
    assert!(
        res1.hits[0].path.contains("正式目录")
            && res1.hits[0].path.ends_with("预算审批制度.txt"),
        "RT18a FAIL: MCP dedup picked noisy/duplicate copy as primary instead of clean `正式目录\\预算审批制度.txt`: {}",
        res1.hits[0].path
    );

    let res2 = execute_agent_search(&store, "招投标异常线索", &SearchFilter::default(), &opts)
        .expect("mcp search 2");
    println!(
        "RT18b primary={} copies={:?}",
        res2.hits[0].path, res2.hits[0].copies
    );
    assert_eq!(res2.returned, 1);
    assert_eq!(res2.hits[0].copies, Some(2));
    assert!(
        res2.hits[0].path.contains("WeChat Files"),
        "RT18b FAIL: MCP dedup picked `kingsoft\\office6\\backup` over `WeChat Files`! got: {}",
        res2.hits[0].path
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 19: MCP batch search + error isolation + duplicate folding + strict token budget truncation.
#[test]
fn redteam_19_mcp_batch_search_dedup_and_token_budget_truncation() {
    let root = unique_temp_dir("rt19");
    let corpus = root.join("corpus");
    let work_dir = corpus.join("项目文档");
    let bak_dir = corpus.join("kingsoft").join("office6").join("backup");
    fs::create_dir_all(&work_dir).expect("mkdir work");
    fs::create_dir_all(&bak_dir).expect("mkdir bak");

    let topics = [
        ("预算执行", "年度预算执行进度与财务核销专项报告"),
        ("巡察整改", "巡察整改台账闭环销号验收情况汇报"),
        ("安全生产", "港口安全生产隐患排查治理专项行动"),
        ("廉洁风险", "关键岗位廉洁风险防控与监督执纪机制"),
        ("招标采购", "工程物资招标采购合规审查操作指引"),
    ];

    for (t_idx, (kw, desc)) in topics.iter().enumerate() {
        for i in 0..4 {
            let body = format!(
                "【{kw}第{i}份】{desc}。详细说明：本文件覆盖丹东港口集团2026年度{kw}重点考核条款第{t_idx}-{i}项，包含整改责任部门、完成时限与复核标准等完整记录。"
            );
            fs::write(work_dir.join(format!("{kw}_报告_{i:02}.txt")), &body).expect("write work");
            // Create 2 identical backup copies per file
            fs::write(bak_dir.join(format!("{kw}_报告_{i:02}_bak1.txt")), &body)
                .expect("write bak1");
            fs::write(bak_dir.join(format!("{kw}_报告_{i:02}_bak2.txt")), &body)
                .expect("write bak2");
        }
    }

    let db = root.join("rt19.db");
    let mut store = open_store(&db, &corpus);
    store.scan().expect("scan");

    let specs: Vec<BatchQuerySpec> = vec![
        BatchQuerySpec {
            query: "预算执行".into(),
            filter: SearchFilter::default(),
            limit: 10,
        },
        BatchQuerySpec {
            query: "巡察整改".into(),
            filter: SearchFilter::default(),
            limit: 10,
        },
        BatchQuerySpec {
            query: "\"unclosed_quote".into(), // malformed query to test batch error isolation
            filter: SearchFilter::default(),
            limit: 10,
        },
        BatchQuerySpec {
            query: "安全生产".into(),
            filter: SearchFilter::default(),
            limit: 10,
        },
        BatchQuerySpec {
            query: "廉洁风险".into(),
            filter: SearchFilter::default(),
            limit: 10,
        },
        BatchQuerySpec {
            query: "招标采购".into(),
            filter: SearchFilter::default(),
            limit: 10,
        },
    ];

    // Tight total token budget across 6 queries!
    let budget = 800usize;
    let batch = execute_agent_search_batch(&store, &specs, Some(budget), 140, true, 2);
    println!(
        "RT19 query_count={} total_returned={} truncated={} est_tokens={} (budget={})",
        batch.query_count, batch.total_returned, batch.truncated, batch.estimated_tokens, budget
    );

    assert_eq!(batch.query_count, 6);
    // Error isolation: index 2 must return structured BAD_QUERY while others succeed
    assert_eq!(
        batch.results[2].error.as_ref().map(|e| e.code.as_str()),
        Some("BAD_QUERY"),
        "malformed query should produce structured BAD_QUERY error"
    );
    for idx in [0, 1, 3, 4, 5] {
        let res = batch.results[idx]
            .result
            .as_ref()
            .unwrap_or_else(|| panic!("query {idx} should succeed"));
        assert!(
            res.returned >= 1,
            "query {idx} should return at least 1 hit"
        );
        assert!(
            res.dedup_folded > 0,
            "query {idx} should fold duplicate backup copies"
        );
        assert!(
            res.hits[0].path.contains("项目文档"),
            "query {idx} primary hit must be working dir copy, got {}",
            res.hits[0].path
        );
    }

    assert!(
        batch.truncated,
        "RT19 FAIL: tight batch budget ({budget}) must mark truncated=true"
    );
    assert!(
        batch.estimated_tokens <= budget + 150,
        "RT19 FAIL: batch estimated_tokens ({}) grossly exceeded requested total_max_tokens ({budget})!",
        batch.estimated_tokens
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

// ============================================================================
// Expanded Red-Team Suite: Cases 20..40 (21 High-Difficulty Chinese Office Scenarios)
// ============================================================================

/// Case 20: Same-stem 6-revision ladder (`初稿` -> `v1` -> `v2` -> `v3修订版` -> `定稿` -> `终稿`)
/// must rank `终稿`/`定稿` above `v1`/`初稿` even if `初稿` was recently touched.
#[test]
fn redteam_20_same_stem_multiversion_date_and_rev_ladder() {
    let root = unique_temp_dir("rt20");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    let body = "丹东港集团2026年集装箱泊位智能化改造专项实施方案及年度预算分解表。";
    let files = [
        ("泊位改造方案_20250301初稿.txt", 1.0),
        ("泊位改造方案_v1.txt", 30.0),
        ("泊位改造方案_v2.txt", 20.0),
        ("泊位改造方案_v3修订版.txt", 15.0),
        ("泊位改造方案_定稿.txt", 10.0),
        ("泊位改造方案_终稿.txt", 10.0),
    ];
    for (name, _) in &files {
        fs::write(corpus.join(name), body).expect("write rev");
    }

    let db = root.join("rt20.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");
    drop(store);

    let now = now_secs();
    for (name, days_ago) in &files {
        set_db_mtime(&db, &corpus.join(name), now - days_ago * 86_400.0);
    }

    let store = open_store(&db, &root);
    let res = store.search("泊位改造方案", 10, 0).expect("search");
    println!("RT20: {}", format_ranked(&res.hits));
    assert_eq!(res.total, 6);
    let top2: Vec<String> = res.hits.iter().take(2).map(hit_name).collect();
    assert!(
        top2.iter().any(|n| n.contains("终稿")) && top2.iter().any(|n| n.contains("定稿")),
        "RT20 FAIL: 终稿/定稿 must hold top 2 over 初稿/v1, got: {}",
        format_ranked(&res.hits)
    );
    let pos_final = res
        .hits
        .iter()
        .position(|h| hit_name(h).contains("终稿"))
        .unwrap();
    let pos_draft = res
        .hits
        .iter()
        .position(|h| hit_name(h).contains("初稿"))
        .unwrap();
    assert!(pos_final < pos_draft, "RT20 FAIL: 终稿 must beat 初稿");

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 21: Cross-format multi-version family (`.docx` 终稿 vs `.pdf` v2 vs `.wps` 初稿).
#[test]
fn redteam_21_cross_format_multiversion_docx_pdf_wps() {
    let root = unique_temp_dir("rt21");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    let text = "关于2026年港口安全生产专项检查整改台账与闭环销号说明。";
    write_ooxml_word_doc(&corpus.join("安全检查整改台账_终稿.docx"), &[text]);
    write_ooxml_word_doc(&corpus.join("安全检查整改台账_初稿.wps"), &[text]);
    let pdf_bytes = b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >> endobj\n\
4 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n\
5 0 obj << /Length 55 >> stream\nBT /F1 12 Tf 72 720 Td (safety_audit_rt21_marker) Tj ET\nendstream endobj\n\
xref\n0 6\n0000000000 65535 f \n0000000009 00000 n \n0000000058 00000 n \n0000000115 00000 n \n0000000241 00000 n \n0000000309 00000 n \n\
trailer << /Size 6 /Root 1 0 R >>\nstartxref\n414\n%%EOF\n";
    fs::write(corpus.join("安全检查整改台账_v2.pdf"), pdf_bytes).expect("write pdf");

    let db = root.join("rt21.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let res = store.search("安全检查整改台账", 10, 0).expect("search");
    println!("RT21: {}", format_ranked(&res.hits));
    assert_eq!(
        res.total, 3,
        "all 3 formats (.docx/.pdf/.wps) must be recalled"
    );
    assert_eq!(
        hit_name(&res.hits[0]),
        "安全检查整改台账_终稿.docx",
        "RT21 FAIL: 终稿.docx must rank #1"
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 22: Traditional/Simplified mixed body & query bidirectional equivalence.
#[test]
fn redteam_22_traditional_simplified_mixed_body_and_query() {
    let root = unique_temp_dir("rt22");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(
        corpus.join("简体审查报告.txt"),
        "集团2026年度财务审计审查报告与预算决算执行情况汇总。",
    )
    .expect("write simp");
    fs::write(
        corpus.join("繁體廉政資料.txt"),
        "關於開展財務審計與黨風廉政建設專項監督檢查的實施意見。",
    )
    .expect("write trad");
    fs::write(
        corpus.join("无关干扰.txt"),
        "园区绿化养护与夏季防暑降温物资发放通知。",
    )
    .expect("write dist");

    let db = root.join("rt22.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let r1 = store
        .search("審查報告 預算決算", 10, 0)
        .expect("trad query");
    println!("RT22a (trad->simp): {}", format_ranked(&r1.hits));
    assert_eq!(r1.total, 1);
    assert_eq!(hit_name(&r1.hits[0]), "简体审查报告.txt");

    let r2 = store
        .search("财务审计 党风廉政", 10, 0)
        .expect("simp query");
    println!("RT22b (simp->trad): {}", format_ranked(&r2.hits));
    assert_eq!(r2.total, 1);
    assert_eq!(hit_name(&r2.hits[0]), "繁體廉政資料.txt");

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 23: Official red-head document headers with inserted spaces between CJK characters
/// (e.g. `提 醒 函`, `通  知`) — very common in Chinese SOE/government documents.
#[test]
fn redteam_23_spaced_official_doc_title_and_header() {
    let root = unique_temp_dir("rt23");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(
        corpus.join("红头文件2026年第12号.txt"),
        "中共丹东港口集团有限公司纪律检查委员会文件\n\n提 醒 函\n\n关于加强节前廉洁自律工作的通  知\n请各部门严格落实中央八项规定精神。",
    )
    .expect("write spaced header");
    fs::write(
        corpus.join("普通日常记录.txt"),
        "今日食堂菜谱与班车发车时刻表调整安排。",
    )
    .expect("write dist");

    let db = root.join("rt23.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let r1 = store.search("提醒函", 10, 0).expect("search 提醒函");
    let r2 = store.search("通知", 10, 0).expect("search 通知");
    println!(
        "RT23: 提醒函={} | 通知={}",
        format_ranked(&r1.hits),
        format_ranked(&r2.hits)
    );
    assert!(
        r1.hits
            .iter()
            .any(|h| hit_name(h) == "红头文件2026年第12号.txt"),
        "RT23 FAIL: spaced official header `提 醒 函` was not recalled by query `提醒函`!"
    );
    assert!(
        r2.hits
            .iter()
            .any(|h| hit_name(h) == "红头文件2026年第12号.txt"),
        "RT23 FAIL: spaced official header `通  知` was not recalled by query `通知`!"
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 24: Fullwidth/halfwidth digits and official Chinese document serial numbers (`〔2026〕18号`).
#[test]
fn redteam_24_fullwidth_digits_and_document_number_recall() {
    let root = unique_temp_dir("rt24");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(
        corpus.join("发文登记2026.txt"),
        "文号：丹港纪发〔２０２６〕１８号\n合同编号：ＨＴ－２０２６－０８９\n事由：专项监督检查通报。",
    )
    .expect("write fullwidth");

    let db = root.join("rt24.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let r1 = store.search("2026 18号", 10, 0).expect("search doc num");
    let r2 = store.search("HT-2026-089", 10, 0).expect("search contract");
    println!(
        "RT24: doc_num={} | contract={}",
        format_ranked(&r1.hits),
        format_ranked(&r2.hits)
    );
    assert_eq!(
        r1.total, 1,
        "NFKC must recall fullwidth digits ２０２６ / １８"
    );
    assert_eq!(
        r2.total, 1,
        "NFKC must recall fullwidth ASCII ＨＴ－２０２６－０８９"
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 25: Extreme backup sea — 820 WPS auto-backup files flooding past `RERANK_WINDOW` (800)
/// must NEVER crowd out a real working document.
#[test]
fn redteam_25_backup_sea_820_wps_auto_backups_buried_real_doc() {
    let root = unique_temp_dir("rt25");
    let work = root.join("正式材料");
    let wps_bak = root.join("kingsoft").join("office6").join("backup");
    fs::create_dir_all(&work).expect("mkdir work");
    fs::create_dir_all(&wps_bak).expect("mkdir bak");

    for i in 0..820 {
        fs::write(
            wps_bak.join(format!("自动备份_{i:04}.txt")),
            "党风廉政建设责任制考核细则 党风廉政 考核细则 党风廉政 考核细则 自动保存副本。",
        )
        .expect("write bak");
    }
    fs::write(
        work.join("党风廉政考核细则.txt"),
        "丹东港2026年度党风廉政建设责任制考核细则正式印发稿。",
    )
    .expect("write real");

    let db = root.join("rt25.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let res = store.search("党风廉政 考核细则", 10, 0).expect("search");
    println!(
        "RT25 (total={}): {}",
        res.total,
        format_ranked(&res.hits[..res.hits.len().min(3)])
    );
    assert!(res.total >= 821);
    assert_eq!(
        hit_name(&res.hits[0]),
        "党风廉政考核细则.txt",
        "RT25 FAIL: real working doc crowded out by 820 WPS backups!"
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 26: WeChat duplicate chain (`(1)`, `(2)`, `(3)`) vs clean working directory copy.
#[test]
fn redteam_26_wechat_duplicate_chain_with_numeric_suffixes() {
    let root = unique_temp_dir("rt26");
    let work = root.join("部门归档");
    let wc = root
        .join("xwechat_files")
        .join("msg")
        .join("file")
        .join("2026-12");
    fs::create_dir_all(&work).expect("mkdir work");
    fs::create_dir_all(&wc).expect("mkdir wc");

    let body = "关于2026年第四季度集装箱装卸效率提升分析报告全文内容。";
    fs::write(work.join("装卸效率分析报告.txt"), body).expect("write work");
    for name in [
        "装卸效率分析报告.txt",
        "装卸效率分析报告(1).txt",
        "装卸效率分析报告(2).txt",
        "装卸效率分析报告（3）.txt",
    ] {
        fs::write(wc.join(name), body).expect("write wc");
    }

    let db = root.join("rt26.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");
    drop(store);

    let now = now_secs();
    set_db_mtime(
        &db,
        &work.join("装卸效率分析报告.txt"),
        now - 15.0 * 86_400.0,
    );
    set_db_mtime(&db, &wc.join("装卸效率分析报告（3）.txt"), now - 60.0);

    let store = open_store(&db, &root);
    let res = store.search("装卸效率分析报告", 10, 0).expect("search");
    println!("RT26: {}", format_ranked(&res.hits));
    assert!(
        res.hits[0].path.contains("部门归档"),
        "RT26 FAIL: clean working folder copy must beat newer WeChat `(3)` duplicate!"
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 27: Pinyin initials recall across 5 multi-word Chinese office filenames.
#[test]
fn redteam_27_pinyin_initials_multi_word_office_filenames() {
    let root = unique_temp_dir("rt27");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    let files = [
        ("丹东港发展规划.txt", "ddg"),
        ("招标采购管理办法.txt", "zbcg"),
        ("安全生产责任清单.txt", "aqsc"),
        ("纪检审理工作手册.txt", "jjsl"),
        ("年度总结汇报材料.txt", "ndzj"),
    ];
    for (name, _) in &files {
        fs::write(corpus.join(name), "正文不包含任何拼音字母内容。").expect("write");
    }

    let db = root.join("rt27.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    for (expected, initials) in &files {
        let res = store.search(initials, 5, 0).expect("search initials");
        assert!(
            res.hits.first().is_some_and(|h| hit_name(h) == *expected),
            "RT27 FAIL: pinyin initials '{initials}' expected '{expected}' at #1, got: {}",
            format_ranked(&res.hits)
        );
    }

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 28: Mixed query combining full Pinyin filename + Chinese body keyword.
#[test]
fn redteam_28_pinyin_full_spelling_plus_body_keyword() {
    let root = unique_temp_dir("rt28");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(
        corpus.join("预算管理办法.txt"),
        "本办法明确了2026年审批流程与季度决算核销标准。",
    )
    .expect("write target");
    fs::write(
        corpus.join("考勤管理办法.txt"),
        "本办法明确了2026年审批流程与请假休假规则。",
    )
    .expect("write dist");

    let db = root.join("rt28.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let res = store.search("yusuan 审批流程", 10, 0).expect("search");
    println!("RT28: {}", format_ranked(&res.hits));
    assert_eq!(res.total, 1);
    assert_eq!(hit_name(&res.hits[0]), "预算管理办法.txt");

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 29: CJK cross-clause & cross-line anti-noise boundary (zero false matches).
#[test]
fn redteam_29_cjk_cross_clause_anti_noise_boundary() {
    let root = unique_temp_dir("rt29");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(
        corpus.join("真年会.txt"),
        "公司定于本月底举办2026年年会盛典。",
    )
    .expect("w1");
    fs::write(
        corpus.join("跨逗号噪音.txt"),
        "2025年，会上重点强调了安全责任。",
    )
    .expect("w2");
    fs::write(
        corpus.join("跨换行噪音.txt"),
        "截至2025年\n会场布置全部完成。",
    )
    .expect("w3");
    fs::write(
        corpus.join("跨词界噪音.txt"),
        "预计明年会继续加大研发投入。",
    )
    .expect("w4");

    fs::write(corpus.join("真港口.txt"), "丹东港口集装箱吞吐量再创新高。").expect("w5");
    fs::write(
        corpus.join("跨句号单字噪音.txt"),
        "货轮抵达本港。口岸查验顺利完成。",
    )
    .expect("w6");

    let db = root.join("rt29.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let r1 = store.search("年会", 10, 0).expect("search 年会");
    println!("RT29a (年会): {}", format_ranked(&r1.hits));
    assert_eq!(
        r1.total,
        1,
        "RT29a FAIL: 年会 leaked noise docs: {}",
        format_ranked(&r1.hits)
    );
    assert_eq!(hit_name(&r1.hits[0]), "真年会.txt");

    let r2 = store.search("港口", 10, 0).expect("search 港口");
    println!("RT29b (港口): {}", format_ranked(&r2.hits));
    assert_eq!(
        r2.total,
        1,
        "RT29b FAIL: 港口 leaked cross-sentence noise: {}",
        format_ranked(&r2.hits)
    );
    assert_eq!(hit_name(&r2.hits[0]), "真港口.txt");

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 30: 3-4 character CJK proper nouns & compound idioms must reject scattered single chars.
#[test]
fn redteam_30_cjk_compound_substring_precision() {
    let root = unique_temp_dir("rt30");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(
        corpus.join("纪检监察专报.txt"),
        "围绕纪检监察工作高质量发展与安全生产责任制落实情况形成专报。",
    )
    .expect("write exact");
    fs::write(
        corpus.join("散字干扰.txt"),
        "本世纪的体检报告显示需要加强监督观察，确保设备安全并控制生产成本，落实岗位责任与规章制度。",
    )
    .expect("write scatter");

    let db = root.join("rt30.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let r1 = store.search("纪检监察", 10, 0).expect("s1");
    let r2 = store.search("安全生产责任制", 10, 0).expect("s2");
    assert_eq!(r1.total, 1);
    assert_eq!(hit_name(&r1.hits[0]), "纪检监察专报.txt");
    assert_eq!(r2.total, 1);
    assert_eq!(hit_name(&r2.hits[0]), "纪检监察专报.txt");

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 31: Queries containing Chinese book-title marks `《》` and quotes `“”`.
#[test]
fn redteam_31_chinese_punctuation_and_book_title_marks() {
    let root = unique_temp_dir("rt31");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(
        corpus.join("整治通知.txt"),
        "现印发《关于开展专项整治的通知》，请严格落实“三重一大”决策制度。",
    )
    .expect("write");

    let db = root.join("rt31.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let r1 = store
        .search("《关于开展专项整治的通知》", 10, 0)
        .expect("s1");
    let r2 = store.search("“三重一大”", 10, 0).expect("s2");
    assert_eq!(
        r1.total, 1,
        "book-title marks must not break query compilation"
    );
    assert_eq!(r2.total, 1, "curly quotes must not break query compilation");

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 32: Disguised ERP HTML `.xls` + `.docx` renamed to `.DOC`
/// recalled cleanly and ranked above backup noise.
#[test]
fn redteam_32_disguised_office_html_xls_and_zip_doc_in_ranking() {
    let root = unique_temp_dir("rt32");
    let work = root.join("财务导出");
    let bak = root.join("backup");
    fs::create_dir_all(&work).expect("mkdir work");
    fs::create_dir_all(&bak).expect("mkdir bak");

    fs::write(
        work.join("应收账款台账.xls"),
        "<html><body><table><tr><td>丹东港客户回款核对明细</td><td>rt32_disguised_token</td></tr></table></body></html>",
    )
    .expect("write html xls");
    write_ooxml_word_doc(
        &work.join("回款核对说明.DOC"),
        &["丹东港客户回款核对明细 rt32_disguised_token 正式签报版。"],
    );
    fs::write(
        bak.join("旧备份.txt"),
        "丹东港客户回款核对明细 rt32_disguised_token 历史备份。",
    )
    .expect("write bak");

    let db = root.join("rt32.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let res = store.search("rt32_disguised_token", 10, 0).expect("search");
    println!("RT32: {}", format_ranked(&res.hits));
    assert_eq!(res.total, 3);
    assert!(
        !res.hits[0].path.contains("backup"),
        "RT32 FAIL: backup copy beat disguised real Office files!"
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 33: Nested Chinese `.zip` archive vs working folder real doc.
#[test]
fn redteam_33_archive_nested_chinese_gbk_and_utf8_zip() {
    let root = unique_temp_dir("rt33");
    let work = root.join("正式文库");
    let bak = root.join("backup");
    fs::create_dir_all(&work).expect("mkdir work");
    fs::create_dir_all(&bak).expect("mkdir bak");

    fs::write(
        work.join("港口防汛预案.txt"),
        "丹东港2026年防汛抗台抢险救灾应急预案全文。",
    )
    .expect("write work");

    let zip_path = bak.join("历史归档.zip");
    {
        let f = File::create(&zip_path).expect("create zip");
        let mut z = ZipWriter::new(f);
        z.start_file("防汛预案附件.txt", SimpleFileOptions::default())
            .expect("start");
        z.write_all("丹东港2026年防汛抗台抢险救灾应急预案全文。".as_bytes())
            .expect("write");
        z.finish().expect("finish");
    }

    let db = root.join("rt33.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let res = store.search("防汛抗台 应急预案", 10, 0).expect("search");
    println!("RT33: {}", format_ranked(&res.hits));
    assert_eq!(
        res.total, 2,
        "both working doc and zip member must be recalled"
    );
    assert_eq!(hit_name(&res.hits[0]), "港口防汛预案.txt");

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 34: Combined inline modifiers (`ext:docx path:财务部 after:2026-01-01`).
#[test]
fn redteam_34_inline_modifiers_ext_path_date_combo() {
    let root = unique_temp_dir("rt34");
    let fin = root.join("财务部");
    let hr = root.join("人事部");
    fs::create_dir_all(&fin).expect("mkdir fin");
    fs::create_dir_all(&hr).expect("mkdir hr");

    let p_ok = fin.join("2026预算审批.docx");
    let p_old = fin.join("2024预算审批.docx");
    let p_ext = fin.join("2026预算审批.md");
    let p_dir = hr.join("2026预算审批.docx");
    write_ooxml_word_doc(&p_ok, &["年度预算审批通过记录"]);
    write_ooxml_word_doc(&p_old, &["年度预算审批通过记录"]);
    fs::write(&p_ext, "年度预算审批通过记录").expect("write md");
    write_ooxml_word_doc(&p_dir, &["年度预算审批通过记录"]);

    let db = root.join("rt34.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");
    drop(store);

    set_db_mtime(&db, &p_ok, 1_780_272_000.0);
    set_db_mtime(&db, &p_ext, 1_780_272_000.0);
    set_db_mtime(&db, &p_dir, 1_780_272_000.0);
    set_db_mtime(&db, &p_old, 1_717_200_000.0);

    let store = open_store(&db, &root);
    let res = store
        .search("ext:docx path:财务部 after:2026-01-01 预算审批", 10, 0)
        .expect("inline filter");
    println!("RT34: {}", format_ranked(&res.hits));
    assert_eq!(res.total, 1);
    assert_eq!(hit_name(&res.hits[0]), "2026预算审批.docx");

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 35: Complex boolean `(丹东港 | 营口港) (预算 | 决算) -草稿 -废止`.
#[test]
fn redteam_35_boolean_parentheses_or_not_precedence() {
    let root = unique_temp_dir("rt35");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(
        corpus.join("营口港决算正式版.txt"),
        "营口港2026年财务决算正式批复。",
    )
    .expect("w1");
    fs::write(
        corpus.join("丹东港预算草稿.txt"),
        "丹东港2026年预算编制草稿，待修订。",
    )
    .expect("w2");
    fs::write(
        corpus.join("丹东港预算废止.txt"),
        "丹东港旧预算办法已废止。",
    )
    .expect("w3");
    fs::write(
        corpus.join("大连港预算正式.txt"),
        "大连港2026年预算正式版。",
    )
    .expect("w4");

    let db = root.join("rt35.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let res = store
        .search("(丹东港 | 营口港) (预算 | 决算) -草稿 -废止", 10, 0)
        .expect("bool search");
    println!("RT35: {}", format_ranked(&res.hits));
    assert_eq!(res.total, 1);
    assert_eq!(hit_name(&res.hits[0]), "营口港决算正式版.txt");

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 36: Regex matching Chinese official document numbers and contract IDs across formats.
#[test]
fn redteam_36_regex_chinese_doc_number_and_contract_id() {
    let root = unique_temp_dir("rt36");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    write_ooxml_word_doc(
        &corpus.join("红头文号.docx"),
        &["丹港纪发〔2026〕19号 关于开展专项审计的通知"],
    );
    fs::write(
        corpus.join("合同台账.txt"),
        "主合同编号：HT-2026-0451，签约金额 520 万元。",
    )
    .expect("write");
    fs::write(corpus.join("无关编号.txt"), "普通序号 2024-001").expect("write dist");

    let db = root.join("rt36.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let rx_filter = SearchFilter {
        regex_mode: true,
        ..SearchFilter::default()
    };
    let r1 = store
        .search_filtered(r"丹港[纪党]发〔202[56]〕\d+号", 10, 0, &rx_filter)
        .expect("rx1");
    let r2 = store
        .search_filtered(r"HT-2026-\d{4}", 10, 0, &rx_filter)
        .expect("rx2");
    assert_eq!(r1.total, 1);
    assert_eq!(hit_name(&r1.hits[0]), "红头文号.docx");
    assert_eq!(r2.total, 1);
    assert_eq!(hit_name(&r2.hits[0]), "合同台账.txt");

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 37: Full duplicate-copy suffix matrix (`(1)`, `（2）`, `- 副本`, `_copy`, `备份`)
/// must rank clean original strictly `#1`.
#[test]
fn redteam_37_duplicate_copy_suffix_variants_all_forms() {
    let root = unique_temp_dir("rt37");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    let body = "关于2026年集装箱码头设备维护保养年度框架合同协议书。";
    let names = [
        "框架合同.txt",
        "框架合同 (1).txt",
        "框架合同（2）.txt",
        "框架合同 - 副本.txt",
        "框架合同_copy.txt",
        "框架合同备份.txt",
    ];
    for name in &names {
        fs::write(corpus.join(name), body).expect("write");
    }

    let db = root.join("rt37.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");
    drop(store);

    let now = now_secs();
    for (idx, name) in names.iter().enumerate() {
        set_db_mtime(&db, &corpus.join(name), now - (10.0 - idx as f64) * 3600.0);
    }

    let store = open_store(&db, &root);
    let res = store.search("框架合同", 10, 0).expect("search");
    println!("RT37: {}", format_ranked(&res.hits));
    assert_eq!(res.total, 6);
    assert_eq!(
        hit_name(&res.hits[0]),
        "框架合同.txt",
        "RT37 FAIL: clean original must rank #1 over all duplicate suffix forms!"
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 38: Deep 6-level Chinese directory tree with long Chinese filenames & spaces/brackets.
#[test]
fn redteam_38_deep_nested_chinese_folders_and_long_filenames() {
    let root = unique_temp_dir("rt38");
    let deep = root
        .join("2026年度工作资料")
        .join("纪检监察室")
        .join("巡察整改专项")
        .join("第三轮回头看")
        .join("台账附件")
        .join("终审归档");
    fs::create_dir_all(&deep).expect("mkdir deep");

    let long_name = "关于丹东港口集团有限公司2026年度第三轮巡察整改台账销号审核情况说明（经党委会审议通过终稿）.txt";
    fs::write(
        deep.join(long_name),
        "全部36项巡察反馈问题已完成闭环销号并报集团巡察办备案。",
    )
    .expect("write deep");

    let db = root.join("rt38.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let res = store
        .search("巡察整改台账 闭环销号", 10, 0)
        .expect("search");
    assert_eq!(res.total, 1);
    assert_eq!(hit_name(&res.hits[0]), long_name);

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 39: `name_only: true` strictly matches filenames and ignores body-only keyword spam.
#[test]
fn redteam_39_name_only_scope_ignores_body_spam() {
    let root = unique_temp_dir("rt39");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(corpus.join("2026年度内部审计报告.txt"), "简要目录页。").expect("w1");
    fs::write(corpus.join("日常备忘录.txt"), "审计报告 ".repeat(100)).expect("w2");

    let db = root.join("rt39.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let filter = SearchFilter {
        name_only: true,
        ..SearchFilter::default()
    };
    let res = store
        .search_filtered("审计报告", 10, 0, &filter)
        .expect("name_only search");
    assert_eq!(res.total, 1);
    assert_eq!(hit_name(&res.hits[0]), "2026年度内部审计报告.txt");

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 40: Typo / variant tolerance boundary:
/// - Traditional/Simplified CJK variants (`彙報`/`計劃`/`帳戶`) & fullwidth ASCII (`ＫＰＩ`) MUST recall.
/// - Single-character Chinese typo (`丹东冈` vs `丹东港`) is NOT fuzzy-matched by exact FTS5
///   (documented architectural boundary — zero silent false positives).
#[test]
fn redteam_40_typo_and_variant_tolerance_boundary() {
    let root = unique_temp_dir("rt40");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(
        corpus.join("丹东港年度计划汇报.txt"),
        "丹东港2026年度经营计划汇报与KPI考核指标及银行账户核对。",
    )
    .expect("write");

    let db = root.join("rt40.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    assert_eq!(store.search("計劃 彙報", 5, 0).expect("trad").total, 1);
    assert_eq!(store.search("ＫＰＩ 帳戶", 5, 0).expect("fw").total, 1);

    let typo_res = store.search("丹东冈", 5, 0).expect("typo query");
    println!("RT40 exact FTS5 typo `丹东冈` -> total={}", typo_res.total);
    assert_eq!(
        typo_res.total, 0,
        "exact FTS5 does not perform fuzzy CJK edit-distance on single-char typos"
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 41: Full pinyin (`gongwen`) and initials (`gw`) recall both multi-word and 4-char compound
/// Chinese filenames (`公文写作.txt`, `2026年公文处理规范.txt`) cleanly.
#[test]
fn redteam_41_pinyin_full_and_initials_gongwen_gw() {
    let root = unique_temp_dir("rt41");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(corpus.join("公文写作.txt"), "机关文字材料规范").expect("w1");
    fs::write(
        corpus.join("2026年公文处理规范.txt"),
        "党政机关行文格式要求",
    )
    .expect("w2");
    fs::write(corpus.join("普通会议记录.txt"), "常规例会纪要").expect("w3");

    let db = root.join("rt41.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    for q in ["gongwen", "gw"] {
        let res = store.search(q, 10, 0).expect("pinyin search");
        let names: Vec<String> = res.hits.iter().map(hit_name).collect();
        println!("RT41 `{q}` -> {:?}", names);
        assert!(
            names.iter().any(|n| n == "公文写作.txt"),
            "query `{q}` must recall 4-char compound `公文写作.txt`, got {:?}",
            names
        );
        assert!(
            names.iter().any(|n| n == "2026年公文处理规范.txt"),
            "query `{q}` must recall `2026年公文处理规范.txt`, got {:?}",
            names
        );
        assert!(
            !names.iter().any(|n| n == "普通会议记录.txt"),
            "unrelated doc must not be recalled by `{q}`"
        );
    }

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 42: High-frequency office polyphones (`银行`/`会计`/`重庆`/`差旅`/`出差`) recall under
/// standard office pronunciation (`yinhang`/`yh`, `kuaiji`/`kj`, `chongqing`/`cq`, `chailv`/`cl`).
#[test]
fn redteam_42_pinyin_office_polyphones_recall() {
    let root = unique_temp_dir("rt42");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(corpus.join("银行对账单.txt"), "余额调节表").expect("w1");
    fs::write(corpus.join("会计凭证汇总.txt"), "总账科目明细").expect("w2");
    fs::write(corpus.join("重庆分公司汇报.txt"), "西南片区经营情况").expect("w3");
    fs::write(corpus.join("差旅费报销标准.txt"), "住宿交通补贴限额").expect("w4");

    let db = root.join("rt42.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    for &(q, expected) in &[
        ("yinhang", "银行对账单.txt"),
        ("yh", "银行对账单.txt"),
        ("kuaiji", "会计凭证汇总.txt"),
        ("kj", "会计凭证汇总.txt"),
        ("chongqing", "重庆分公司汇报.txt"),
        ("cq", "重庆分公司汇报.txt"),
        ("chailv", "差旅费报销标准.txt"),
        ("cl", "差旅费报销标准.txt"),
    ] {
        let res = store.search(q, 10, 0).expect("polyphone query");
        assert_eq!(
            res.hits.first().map(hit_name).as_deref(),
            Some(expected),
            "polyphone query `{q}` must rank `{expected}` at #1, got {:?}",
            res.hits.iter().map(hit_name).collect::<Vec<_>>()
        );
    }

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 43: Pinyin tokens coexist with Chinese/English segmentation without polluting ranking:
/// literal code files (`app.rs`, `index.ts`, `notes.md`, `main.js`) stay #1 for their own queries.
#[test]
fn redteam_43_pinyin_coexists_without_polluting_ranking() {
    let root = unique_temp_dir("rt43");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(corpus.join("app.rs"), "fn main() { println!(\"rs\"); }").expect("w1");
    fs::write(corpus.join("index.ts"), "export const tsVersion = 1;").expect("w2");
    fs::write(corpus.join("notes.md"), "# Markdown notes md").expect("w3");
    fs::write(corpus.join("main.js"), "console.log('js');").expect("w4");
    // Chinese files whose pinyin initials overlap with rs/ts/md/js
    fs::write(corpus.join("人事管理制度.txt"), "招聘与薪酬规范").expect("w5");
    fs::write(corpus.join("投诉处理办法.txt"), "客户信访反馈流程").expect("w6");
    fs::write(corpus.join("名单汇总表.txt"), "参会人员登记").expect("w7");
    fs::write(corpus.join("建设工程台账.txt"), "施工进度明细").expect("w8");

    let db = root.join("rt43.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    for &(q, expected_code) in &[
        ("app.rs", "app.rs"),
        ("index.ts", "index.ts"),
        ("notes.md", "notes.md"),
        ("main.js", "main.js"),
    ] {
        let res = store.search(q, 10, 0).expect("code query");
        assert_eq!(
            res.hits.first().map(hit_name).as_deref(),
            Some(expected_code),
            "literal code query `{q}` must stay #1, got {:?}",
            res.hits.iter().map(hit_name).collect::<Vec<_>>()
        );
    }

    // Chinese exact query ranking remains unaffected
    let cn = store.search("人事 管理", 10, 0).expect("cn query");
    assert_eq!(
        cn.hits.first().map(hit_name).as_deref(),
        Some("人事管理制度.txt")
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 44: Mixed pinyin initial + Chinese keyword query (`gw 党政`, `ddg 预算`).
#[test]
fn redteam_44_pinyin_mixed_initials_and_chinese_body() {
    let root = unique_temp_dir("rt44");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(
        corpus.join("公文格式范本.txt"),
        "党政机关红头公文行文版式与印章位置说明",
    )
    .expect("w1");
    fs::write(
        corpus.join("丹东港财务汇总.txt"),
        "2026年度预算执行与资本开支审批进度",
    )
    .expect("w2");
    fs::write(corpus.join("其他文档.txt"), "党政机关日常通知与预算说明").expect("w3");

    let db = root.join("rt44.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let r1 = store.search("gw 党政", 10, 0).expect("gw");
    assert_eq!(
        r1.hits.first().map(hit_name).as_deref(),
        Some("公文格式范本.txt")
    );
    let r2 = store.search("ddg 预算", 10, 0).expect("ddg");
    assert_eq!(
        r2.hits.first().map(hit_name).as_deref(),
        Some("丹东港财务汇总.txt")
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 45: False-recall audit on 2-letter English stopwords & code acronyms across a 20-doc
/// Chinese office corpus — measures and enforces bounded false positives.
#[test]
fn redteam_45_pinyin_false_recall_audit() {
    let root = unique_temp_dir("rt45");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    let office_docs = [
        "关于加强安全生产隐患排查治理的通知.txt",
        "年度财务预算执行分析报告.txt",
        "党风廉政建设纪检监察通报.txt",
        "集装箱码头泊位调度计划.txt",
        "招标采购合同履约验收纪要.txt",
        "信息系统架构运维故障手册.txt",
        "人力资源薪酬绩效考核办法.txt",
        "办公大楼搬迁后勤保障方案.txt",
        "应急预案防汛抗台演练总结.txt",
        "固定资产盘点清查明细台账.txt",
        "公文写作与处理工作规范.txt",
        "巡察整改销号闭环情况汇报.txt",
        "员工入职转正培训考核记录.txt",
        "税务发票红冲抵扣操作指引.txt",
        "环保节能减排排污监测月报.txt",
        "合规风控法务审查意见书.txt",
        "档案归档保密借阅管理办法.txt",
        "公务用车派车调度审批单.txt",
        "食堂食品安全留样检查记录.txt",
        "信息安全等保测评整改方案.txt",
    ];
    for name in office_docs {
        fs::write(corpus.join(name), "正文不含任何英文两字母缩写").expect("write");
    }

    let db = root.join("rt45.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    // Common English 2-letter stopwords must NOT falsely hit unrelated Chinese office docs
    let mut stopword_hits = 0usize;
    for sw in ["in", "on", "to", "of", "is", "at", "by", "or", "if", "do"] {
        let r = store.search(sw, 20, 0).expect("stopword query");
        if r.total > 0 {
            println!(
                "RT45 stopword `{sw}` false hits={}: {:?}",
                r.total,
                r.hits.iter().map(hit_name).collect::<Vec<_>>()
            );
            stopword_hits += r.total;
        }
    }
    println!("RT45_STOPWORD_FALSE_HITS={stopword_hits}");
    assert_eq!(
        stopword_hits, 0,
        "2-letter English stopwords should have 0 false pinyin hits on standard office filenames"
    );

    // Measure transparent collision rate for 2-letter code acronyms (expected small non-zero when
    // genuine Chinese words start with those initials, e.g. `js` -> 建设, `rs` -> 人事)
    for ac in ["go", "ui", "db", "js", "ts", "rs", "md", "py"] {
        let r = store.search(ac, 20, 0).expect("acronym audit");
        println!(
            "RT45_AUDIT `{ac}` -> hits={} {:?}",
            r.total,
            r.hits.iter().map(hit_name).collect::<Vec<_>>()
        );
    }

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 46: Chinese natural-language date expressions (`上周的提醒函`, `合同 最近7天`) exclude
/// multi-year-old archival copies and rank recent files #1 without touching ranking weights.
#[test]
fn redteam_46_zh_natural_language_date_filters() {
    let root = unique_temp_dir("rt46");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(corpus.join("2026最新提醒函.txt"), "党群工作部提醒函正文。").expect("w1");
    fs::write(corpus.join("2022历史提醒函.txt"), "旧年提醒函归档正文。").expect("w2");

    let db = root.join("rt46.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let conn = rusqlite::Connection::open(&db).expect("raw conn");
    conn.execute(
        "UPDATE files SET mtime = 1640995200.0 WHERE path LIKE '%2022%'",
        [],
    )
    .expect("backdate");
    drop(conn);

    let r1 = store.search("上周的提醒函", 10, 0).expect("zh nl 1");
    assert_eq!(r1.total, 1);
    assert_eq!(hit_name(&r1.hits[0]), "2026最新提醒函.txt");

    let r2 = store.search("提醒函 最近7天", 10, 0).expect("zh nl 2");
    assert_eq!(r2.total, 1);
    assert_eq!(hit_name(&r2.hits[0]), "2026最新提醒函.txt");

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 47: English natural-language date (`invoice from last week`) and `before:2024-01-01`
/// cleanly separate fresh vs archival files.
#[test]
fn redteam_47_en_natural_language_and_before_date_filters() {
    let root = unique_temp_dir("rt47");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(corpus.join("invoice_2026.md"), "Fresh vendor invoice Q1.").expect("w1");
    fs::write(corpus.join("invoice_2021.md"), "Archival vendor invoice.").expect("w2");

    let db = root.join("rt47.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let conn = rusqlite::Connection::open(&db).expect("raw conn");
    conn.execute(
        "UPDATE files SET mtime = 1610000000.0 WHERE path LIKE '%2021%'",
        [],
    )
    .expect("backdate");
    drop(conn);

    let recent = store
        .search("invoice from last week", 10, 0)
        .expect("last week");
    assert_eq!(recent.total, 1);
    assert_eq!(hit_name(&recent.hits[0]), "invoice_2026.md");

    let old = store
        .search("invoice before:2024-01-01", 10, 0)
        .expect("before");
    assert_eq!(old.total, 1);
    assert_eq!(hit_name(&old.hits[0]), "invoice_2021.md");

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 48: Quoted time words (`"上周"`, `"last week"`) and standalone `今天` stay literal.
#[test]
fn redteam_48_quoted_time_words_stay_literal() {
    let root = unique_temp_dir("rt48");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(
        corpus.join("old_log.txt"),
        "今天总结：上周讨论与 last week 事项均已归档。",
    )
    .expect("w1");

    let db = root.join("rt48.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let conn = rusqlite::Connection::open(&db).expect("raw conn");
    conn.execute("UPDATE files SET mtime = 1610000000.0", [])
        .expect("backdate");
    drop(conn);

    assert_eq!(store.search("\"上周\"", 5, 0).expect("q1").total, 1);
    assert_eq!(store.search("\"last week\"", 5, 0).expect("q2").total, 1);
    assert_eq!(store.search("今天", 5, 0).expect("q3").total, 1);

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 49: Zero-hit English/code edit-distance-1 typo recovery suggests exact hits without
/// polluting strict exact search (`total == 0`).
#[test]
fn redteam_49_zero_hit_en_typo_suggestion_preserves_strict_search() {
    let root = unique_temp_dir("rt49");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(
        corpus.join("auth_service.rs"),
        "pub fn verify_database_authentication() { /* invoice handler */ }",
    )
    .expect("w1");

    let db = root.join("rt49.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let f = SearchFilter::default();
    assert_eq!(store.search("databse", 5, 0).expect("s1").total, 0);
    assert_eq!(
        store.suggest_typo_correction("databse", &f).as_deref(),
        Some("database")
    );
    assert_eq!(
        store.suggest_typo_correction("invoce", &f).as_deref(),
        Some("invoice")
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 50: Zero-hit Pinyin (`gonwen`) & CJK 3-char typo (`丹东冈`) recover exact targets cleanly.
#[test]
fn redteam_50_zero_hit_pinyin_and_cjk_typo_suggestions() {
    let root = unique_temp_dir("rt50");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(corpus.join("公文写作规范.txt"), "机关公文处理指引").expect("w1");
    fs::write(corpus.join("丹东港生产月报.txt"), "丹东港吞吐量统计").expect("w2");

    let db = root.join("rt50.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let f = SearchFilter::default();
    assert_eq!(
        store.suggest_typo_correction("gonwen", &f).as_deref(),
        Some("gongwen")
    );
    assert_eq!(
        store.suggest_typo_correction("丹东冈", &f).as_deref(),
        Some("丹东港")
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 51: Legacy `f32` vector BLOBs and new compact `Q8` INT8 vector BLOBs coexist seamlessly
/// inside the same `doc_vectors` table (`schema_version = 3` untouched).
#[test]
fn redteam_51_compact_q8_and_legacy_f32_vectors_coexist_seamlessly() {
    let root = unique_temp_dir("rt51");
    let corpus = root.join("corpus");
    fs::create_dir_all(&corpus).expect("mkdir");

    fs::write(corpus.join("legacy_vec.txt"), "历史向量文档").expect("w1");
    fs::write(corpus.join("compact_vec.txt"), "紧凑量化向量文档").expect("w2");

    let db = root.join("rt51.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan");

    let id1 = store.search("历史向量", 5, 0).expect("s1").hits[0].id;
    let id2 = store.search("紧凑量化", 5, 0).expect("s2").hits[0].id;

    let mut q: Vec<f32> = (0..64).map(|i| ((i as f32) * 0.17).cos()).collect();
    wispseek::rerank::l2_normalize(&mut q);
    let mut v1 = q.clone();
    v1[0] *= 0.85;
    wispseek::rerank::l2_normalize(&mut v1);

    // Insert id1 as legacy f32 blob directly, id2 via Store::upsert_doc_vector (compact Q8)
    let legacy_blob = wispseek::rerank::encode_f32_le(&v1);
    let conn = rusqlite::Connection::open(&db).expect("raw");
    conn.execute(
        "INSERT INTO doc_vectors(file_id, chunk_idx, model, dim, mtime, vec) VALUES(?1, 0, 'test-m', 64, 1.0, ?2)",
        rusqlite::params![id1, legacy_blob],
    )
    .expect("ins legacy");
    drop(conn);

    store
        .upsert_doc_vector(id2, 0, "test-m", 1.0, &q)
        .expect("ins q8");

    let hits = store
        .search_persistent_vectors_bruteforce_with_vec(&q, "test-m", &SearchFilter::default(), 5)
        .expect("vec search");
    assert_eq!(
        hits.len(),
        2,
        "both legacy f32 and compact Q8 rows must match"
    );
    assert_eq!(hits[0].0, id2, "exact match Q8 vector must rank #1");
    assert!(hits[0].2 > 0.99, "Q8 self-cosine must be > 0.99");

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 52: Whole-folder rename relocates indexed docs with zero re-extraction and zero vector loss.
#[test]
fn redteam_52_folder_rename_zero_reextract_preserves_id_and_vectors() {
    let root = unique_temp_dir("rt52");
    let dir_a = root.join("project_a");
    fs::create_dir_all(&dir_a).expect("mkdir");
    fs::write(dir_a.join("方案.md"), "港口智慧化建设总体实施方案。").expect("w");

    let db = root.join("rt52.db");
    let mut store = open_store(&db, &root);
    store.scan().expect("scan1");
    let orig_id = store.search("智慧化建设", 5, 0).expect("s").hits[0].id;
    let cfg = wispseek::rerank::SemanticConfig::builtin();
    assert_eq!(
        store
            .build_vectors(&cfg, 10, None, None)
            .expect("emb")
            .embedded,
        1
    );

    let dir_b = root.join("project_b_archived");
    fs::rename(&dir_a, &dir_b).expect("rename folder");
    let s2 = store.scan().expect("scan2");
    assert_eq!(s2.indexed, 0);
    assert_eq!(s2.updated, 0);
    assert_eq!(s2.removed, 0);
    let after = store.search("智慧化建设", 5, 0).expect("s2");
    assert_eq!(after.hits[0].id, orig_id);
    assert!(after.hits[0].path.contains("project_b_archived"));
    assert_eq!(
        store
            .build_vectors(&cfg, 10, None, None)
            .expect("emb2")
            .embedded,
        0
    );

    drop(store);
    let _ = fs::remove_dir_all(&root);
}

/// Case 53: Cross-format chronological diff pair resolution always places older left, newer right.
#[test]
fn redteam_53_cross_format_chronological_diff_pair_ordering() {
    let v1 = PathBuf::from(r"D:\Docs\安全管理制度_v1.docx");
    let v2 = PathBuf::from(r"D:\Docs\安全管理制度_终稿.pdf");

    let pair_from_latest = wispseek::diff::resolve_chronological_diff_pair(
        &v2,
        2_000.0,
        Some(&v1),
        &[(v2.clone(), 2_000.0)],
    );
    assert_eq!(pair_from_latest, Some((v1.clone(), v2.clone())));

    let pair_from_older = wispseek::diff::resolve_chronological_diff_pair(
        &v1,
        1_000.0,
        None,
        &[(v1.clone(), 1_000.0), (v2.clone(), 2_000.0)],
    );
    assert_eq!(pair_from_older, Some((v1, v2)));
}

/// Case 54: Multi-DB profiles strictly isolate work vs personal corpora with zero rebuild on switch.
#[test]
fn redteam_54_multi_db_profiles_strict_isolation() {
    let root = unique_temp_dir("rt54");
    let data_root = root.join("appdata");
    let work_dir = root.join("work");
    let pers_dir = root.join("personal");
    fs::create_dir_all(&work_dir).expect("mk work");
    fs::create_dir_all(&pers_dir).expect("mk pers");
    fs::write(work_dir.join("招标纪要.txt"), "工程招标内部纪要_WORK_ONLY").expect("w1");
    fs::write(pers_dir.join("旅行计划.txt"), "周末海边露营清单_PERS_ONLY").expect("w2");

    let work_db = wispseek::profiles::resolve_profile_db_path(&data_root, "work").expect("work db");
    let pers_db =
        wispseek::profiles::resolve_profile_db_path(&data_root, "personal").expect("pers db");

    let mut sw = open_store(&work_db, &work_dir);
    sw.scan().expect("scan w");
    let mut sp = open_store(&pers_db, &pers_dir);
    sp.scan().expect("scan p");

    assert_eq!(sw.search("WORK_ONLY", 5, 0).expect("sw1").total, 1);
    assert_eq!(sw.search("PERS_ONLY", 5, 0).expect("sw2").total, 0);
    assert_eq!(sp.search("PERS_ONLY", 5, 0).expect("sp1").total, 1);
    assert_eq!(sp.search("WORK_ONLY", 5, 0).expect("sp2").total, 0);

    drop(sw);
    drop(sp);
    let _ = fs::remove_dir_all(&root);
}

/// Case 55: Compile-time `.rodata` CJK lexicon rejects cross-boundary glue while keeping true hits.
#[test]
fn redteam_55_compile_time_cjk_lexicon_boundary_precision() {
    use wispseek::cjk_seg::{classify_cjk_match, CjkMatchKind};

    assert_eq!(
        classify_cjk_match("合作", "港区联合作业管理细则"),
        CjkMatchKind::CrossBoundary
    );
    assert_eq!(
        classify_cjk_match("合作", "深化战略合作协议"),
        CjkMatchKind::ExactWord
    );
    assert_eq!(
        classify_cjk_match("上海", "发布网上海报通知"),
        CjkMatchKind::CrossBoundary
    );
    assert_eq!(
        classify_cjk_match("发展", "推进高质量发展目标"),
        CjkMatchKind::ExactWord
    );
}
