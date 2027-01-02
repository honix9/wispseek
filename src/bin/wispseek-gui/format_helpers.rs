//! Pure formatting, version-family grouping, tooltip, and bilingual label helpers for `wispseek-gui`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use wispseek::index::SearchHit;

/// Formats a multi-line tooltip for a search hit (filename, full path or archive location, size & mtime).
pub fn format_hit_tooltip(hit: &SearchHit, en: bool) -> String {
    let (fname, location_line) = if let Some((arc, inner)) = hit.path.split_once("!/") {
        let inner_name = Path::new(inner)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(inner);
        let loc = if en {
            format!("Archive: {arc} !/ {inner}")
        } else {
            format!("压缩包：{arc} !/ {inner}")
        };
        (inner_name.to_string(), loc)
    } else {
        let name = Path::new(&hit.path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&hit.path);
        let loc = if en {
            format!("Path: {}", hit.path)
        } else {
            format!("路径：{}", hit.path)
        };
        (name.to_string(), loc)
    };
    let meta = format!(
        "{}  ·  {}",
        format_size(hit.size),
        format_unix_mtime(hit.mtime)
    );
    format!("{fname}\r\n{location_line}\r\n{meta}")
}

/// Strips ASCII spreadsheet separator noise (`------+------`) from compact 2-line card snippets
/// so Excel hits show actual matched cells instead of dashed horizontal rules.
pub fn clean_card_snippet(raw: &str) -> String {
    let normalized = raw.replace(['\r', '\n', '\t'], " ");
    normalized
        .split_whitespace()
        .filter(|tok| {
            let is_border = tok.len() >= 3
                && tok
                    .chars()
                    .all(|c| matches!(c, '-' | '+' | '=' | '_' | '|' | '.' | '…'));
            !is_border && *tok != "|"
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Returns true when `raw_path` refers to a spreadsheet or delimited tabular file.
pub fn is_tabular_path(raw_path: &str) -> bool {
    let real = raw_path
        .split_once("!/")
        .map(|(_, inner)| inner)
        .unwrap_or(raw_path);
    let ext = Path::new(real)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "xlsx" | "xls" | "xlsb" | "xlsm" | "ods" | "et" | "csv" | "tsv"
    )
}

/// Formats a byte count into human-readable units (`B`, `KB`, `MB`, `GB`).
pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats a count with ASCII thousands separators (`1234567` -> `"1,234,567"`).
pub fn format_count(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// Formats a UNIX timestamp in UTC+8 (`YYYY-MM-DD HH:MM`).
pub fn format_unix_mtime(mtime: f64) -> String {
    if mtime <= 0.0 {
        return String::new();
    }
    let secs = mtime as i64;
    let local_secs = secs + 8 * 3600;
    let days = local_secs.div_euclid(86_400);
    let tod = local_secs.rem_euclid(86_400);
    let hh = tod / 3600;
    let mm = (tod % 3600) / 60;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
}

/// Formats modified time for result cards, highlighting today/yesterday/recent edits
/// so users can instantly distinguish the latest revision from historical drafts.
pub fn format_friendly_mtime(mtime: f64, en: bool) -> (String, bool) {
    if mtime <= 0.0 {
        return (String::new(), false);
    }
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let local_now_days = (now_secs + 8 * 3600).div_euclid(86_400);
    let local_secs = (mtime as i64) + 8 * 3600;
    let file_days = local_secs.div_euclid(86_400);
    let tod = local_secs.rem_euclid(86_400);
    let hh = tod / 3600;
    let mm = (tod % 3600) / 60;
    let diff_days = local_now_days - file_days;
    if diff_days == 0 {
        let s = if en {
            format!("Today {hh:02}:{mm:02}")
        } else {
            format!("今天 {hh:02}:{mm:02}")
        };
        (s, true)
    } else if diff_days == 1 {
        let s = if en {
            format!("Yesterday {hh:02}:{mm:02}")
        } else {
            format!("昨天 {hh:02}:{mm:02}")
        };
        (s, true)
    } else if (2..=6).contains(&diff_days) {
        let s = if en {
            format!("{diff_days}d ago {hh:02}:{mm:02}")
        } else {
            format!("{diff_days} 天前 {hh:02}:{mm:02}")
        };
        (s, true)
    } else {
        (format_unix_mtime(mtime), false)
    }
}

/// Summary of detected multi-version document families within a result set.
#[derive(Default)]
pub struct VersionFamilySummary {
    pub latest_ids: HashSet<i64>,
    pub older_counts: HashMap<i64, usize>,
    pub prev_version_paths: HashMap<i64, PathBuf>,
    pub hidden_older_ids: HashSet<i64>,
    pub total_older_versions: usize,
}

/// Analyzes multi-version document families across `hits` (reusing `diff::normalize_version_stem`),
/// identifying each family's newest revision, older revision count, hidden IDs for version
/// folding, and the closest previous disk revision for one-click "Diff vs Previous".
pub fn analyze_version_families(hits: &[SearchHit]) -> VersionFamilySummary {
    let mut groups: HashMap<String, Vec<(i64, f64, &str)>> = HashMap::new();
    for h in hits {
        let effective = h.path.split_once("!/").map(|(_, i)| i).unwrap_or(&h.path);
        let fname = Path::new(effective)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(effective);
        let stem = wispseek::diff::normalize_version_stem(fname);
        if stem.chars().count() < 3 {
            continue;
        }
        groups
            .entry(stem)
            .or_default()
            .push((h.id, h.mtime, &h.path));
    }

    let mut out = VersionFamilySummary::default();
    for mut members in groups.into_values() {
        if members.len() < 2 {
            continue;
        }
        // Sort newest mtime first (stable order preserves relevance rank on equal mtime)
        members.sort_by(|a, b| b.1.total_cmp(&a.1));
        let (latest_id, _, latest_path) = members[0];
        let older_cnt = members.len() - 1;
        out.latest_ids.insert(latest_id);
        out.older_counts.insert(latest_id, older_cnt);
        out.total_older_versions += older_cnt;
        for &(old_id, _, old_path) in &members[1..] {
            out.hidden_older_ids.insert(old_id);
            if !out.prev_version_paths.contains_key(&latest_id)
                && !latest_path.contains("!/")
                && !old_path.contains("!/")
                && !old_path.eq_ignore_ascii_case(latest_path)
            {
                out.prev_version_paths
                    .insert(latest_id, PathBuf::from(old_path));
            }
        }
    }
    out
}

pub fn sort_idx_to_setting(idx: usize) -> &'static str {
    match idx {
        1 => "mtime",
        2 => "size",
        3 => "name",
        _ => "relevance",
    }
}

pub fn parse_sort_setting(raw: Option<&str>) -> usize {
    match raw.unwrap_or("relevance") {
        "mtime" => 1,
        "size" => 2,
        "name" => 3,
        _ => 0,
    }
}

/// Converts days since Unix epoch (`1970-01-01`) into proleptic Gregorian `(year, month, day)`.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

pub fn date_labels(en: bool) -> [&'static str; 5] {
    if en {
        [
            "Any time",
            "Today",
            "Past 7 days",
            "Past 30 days",
            "Past year",
        ]
    } else {
        ["全部时间", "今天", "近 7 天", "近 30 天", "近 1 年"]
    }
}

pub fn sort_labels(en: bool) -> [&'static str; 4] {
    if en {
        ["Best Match", "Newest", "Largest", "Filename"]
    } else {
        ["综合排序", "最新修改", "文件大小", "按文件名"]
    }
}

pub fn sort_menu_labels(en: bool) -> [&'static str; 4] {
    if en {
        [
            "Best Match (Relevance + Time)",
            "Newest Modified First",
            "Largest File Size",
            "Filename A-Z",
        ]
    } else {
        [
            "综合排序（相关度 + 时间加权）",
            "最新修改优先",
            "文件大小降序",
            "按文件名排序",
        ]
    }
}

pub fn tab_labels(en: bool) -> [&'static str; 5] {
    if en {
        ["All", "Documents", "Text & Code", "Images", "Archives"]
    } else {
        ["全部", "办公文档", "纯文本", "图片", "压缩包"]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_hit(id: i64, path: &str, mtime: f64, size: u64) -> SearchHit {
        SearchHit {
            id,
            path: path.to_string(),
            size,
            mtime,
            score: -1.0,
            snippet: String::new(),
            width: None,
            height: None,
            taken_at: None,
        }
    }

    #[test]
    fn formats_sizes_counts_dates_and_snippets_cleanly() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(2048), "2.0 KB");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_count(1234567), "1,234,567");
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_454), (2026, 1, 1));
        assert_eq!(
            clean_card_snippet("-------+-------\n| 利润 | 200万 |\n======="),
            "利润 200万"
        );
        assert!(is_tabular_path(r"D:\data\report.xlsx"));
        assert!(is_tabular_path(r"D:\arc.zip!/sheet.et"));
        assert!(!is_tabular_path(r"D:\docs\contract.docx"));
    }

    #[test]
    fn analyzes_version_families_and_picks_latest_plus_previous_revision() {
        let hits = vec![
            mk_hit(1, r"D:\docs\采购制度_v1.docx", 100.0, 1024),
            mk_hit(2, r"D:\docs\采购制度_v3_终稿.docx", 300.0, 2048),
            mk_hit(3, r"D:\docs\采购制度_v2.docx", 200.0, 1500),
            mk_hit(4, r"D:\docs\独立合同.pdf", 250.0, 4096),
        ];
        let vf = analyze_version_families(&hits);
        assert!(vf.latest_ids.contains(&2));
        assert_eq!(vf.older_counts.get(&2), Some(&2));
        assert_eq!(vf.total_older_versions, 2);
        assert!(vf.hidden_older_ids.contains(&1));
        assert!(vf.hidden_older_ids.contains(&3));
        assert_eq!(
            vf.prev_version_paths.get(&2),
            Some(&PathBuf::from(r"D:\docs\采购制度_v2.docx"))
        );
    }

    #[test]
    fn formats_bilingual_hit_tooltips_for_disk_and_archive() {
        let h_disk = mk_hit(1, r"D:\work\预算报告.xlsx", 1_700_000_000.0, 4096);
        assert!(format_hit_tooltip(&h_disk, false).contains("路径："));
        assert!(format_hit_tooltip(&h_disk, true).contains("Path: "));

        let h_arc = mk_hit(2, r"D:\work\归档.zip!/附件1.doc", 1_700_000_000.0, 4096);
        assert!(format_hit_tooltip(&h_arc, false).contains("压缩包："));
        assert!(format_hit_tooltip(&h_arc, true).contains("Archive: "));
    }
}
