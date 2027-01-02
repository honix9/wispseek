//! Regular-expression filtered search execution for [`Store`].

use std::path::Path;

use regex::RegexBuilder;
use rusqlite::params_from_iter;

use super::{
    SearchError, SearchFilter, SearchHit, SearchResult, SortOrder, Store, DEFAULT_SNIPPET_WINDOW,
    SNIPPET_READ_LIMIT, STATUS_OK,
};
use crate::errkind::{AppError, ErrorKind};
use crate::query::{compile_query, QueryError};
use crate::tokenizer::highlight_regex_span;

impl Store {
    pub(super) fn search_regex_filtered(
        &self,
        pattern: &str,
        residual_query: &str,
        limit: usize,
        offset: usize,
        filter: &SearchFilter,
    ) -> Result<SearchResult, SearchError> {
        let re = RegexBuilder::new(pattern)
            .case_insensitive(true)
            .size_limit(4 * 1024 * 1024)
            .build()
            .map_err(|err| {
                SearchError::BadQuery(QueryError::new(format!("invalid regex: {err}"), 1))
            })?;

        let eff_limit = limit.clamp(1, 200);
        let mut clauses: Vec<String> = vec!["1 = 1".to_string()];
        let mut params_vec: Vec<rusqlite::types::Value> = Vec::new();

        let has_residual = !residual_query.trim().is_empty();
        if has_residual {
            let compiled = compile_query(residual_query).map_err(SearchError::BadQuery)?;
            if let Some(ref pos) = compiled.positive {
                let expr = if filter.name_only {
                    format!("name_tokens : ({pos})")
                } else {
                    format!("({pos})")
                };
                clauses.push("docs MATCH ?".to_string());
                params_vec.push(rusqlite::types::Value::Text(expr));
            }
        }

        if let Some(ref grp) = filter.ext_group {
            match grp.as_str() {
                "docs" => clauses.push("f.ext_group IN ('office', 'pdf')".to_string()),
                "text" | "office" | "pdf" | "archive" | "image" => {
                    clauses.push("f.ext_group = ?".to_string());
                    params_vec.push(rusqlite::types::Value::Text(grp.clone()));
                }
                _ => {}
            }
        }

        let mut all_exts: Vec<String> = Vec::new();
        if let Some(ext) = filter
            .ext
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let low = ext.to_ascii_lowercase();
            all_exts.push(if low.starts_with('.') {
                low
            } else {
                format!(".{low}")
            });
        }
        for ext in &filter.exts {
            let low = ext.trim().to_ascii_lowercase();
            if !low.is_empty() {
                let d = if low.starts_with('.') {
                    low
                } else {
                    format!(".{low}")
                };
                if !all_exts.contains(&d) {
                    all_exts.push(d);
                }
            }
        }
        if !all_exts.is_empty() {
            let parts: Vec<&str> = all_exts.iter().map(|_| "LOWER(f.path) LIKE ?").collect();
            clauses.push(format!("({})", parts.join(" OR ")));
            for ext in &all_exts {
                params_vec.push(rusqlite::types::Value::Text(format!("%{ext}")));
            }
        }
        if let Some(ref sub) = filter.path_contains {
            let t = sub.trim().to_lowercase();
            if !t.is_empty() {
                clauses.push("INSTR(LOWER(f.path), ?) > 0".to_string());
                params_vec.push(rusqlite::types::Value::Text(t));
            }
        }
        if let Some(min_mt) = filter.min_mtime {
            clauses.push("f.mtime >= ?".to_string());
            params_vec.push(rusqlite::types::Value::Real(min_mt));
        }
        if let Some(max_mt) = filter.max_mtime {
            clauses.push("f.mtime <= ?".to_string());
            params_vec.push(rusqlite::types::Value::Real(max_mt));
        }
        if let Some(min_sz) = filter.min_size {
            clauses.push("f.size >= ?".to_string());
            params_vec.push(rusqlite::types::Value::Integer(min_sz as i64));
        }
        if let Some(max_sz) = filter.max_size {
            clauses.push("f.size <= ?".to_string());
            params_vec.push(rusqlite::types::Value::Integer(max_sz as i64));
        }

        let from_sql = if has_residual {
            "FROM docs JOIN files f ON f.id = docs.rowid"
        } else {
            "FROM files f JOIN docs_docsize ds ON ds.id = f.id"
        };
        let where_sql = clauses.join(" AND ");
        let cand_sql = format!(
            "SELECT f.id, f.path, f.size, f.mtime, f.status {from_sql} WHERE {where_sql} ORDER BY f.mtime DESC LIMIT 5000"
        );

        let mut stmt = self.conn.prepare(&cand_sql).map_err(|err| {
            SearchError::Storage(AppError::with_source(
                ErrorKind::Internal,
                "prepare regex candidates",
                err,
            ))
        })?;
        let rows = stmt
            .query_map(params_from_iter(params_vec.iter()), |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?.max(0) as u64,
                    row.get::<_, f64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .map_err(|err| {
                SearchError::Storage(AppError::with_source(
                    ErrorKind::Internal,
                    "query regex candidates",
                    err,
                ))
            })?;

        let mut matched = Vec::new();
        for r in rows.flatten() {
            let (id, path, size, mtime, status) = r;
            let fname = Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&path);
            let name_hit = re.is_match(fname);
            if filter.name_only
                || status != STATUS_OK
                || crate::scanner::is_cloud_placeholder_path(Path::new(&path))
            {
                if name_hit {
                    matched.push(SearchHit {
                        id,
                        path: path.clone(),
                        size,
                        mtime,
                        score: -1.0,
                        snippet: if filter.name_only {
                            fname.to_string()
                        } else if crate::scanner::is_cloud_placeholder_path(Path::new(&path)) {
                            format!("[云端按需文件·仅文件名] {fname}")
                        } else {
                            format!("[文件名匹配] {fname}")
                        },
                        width: None,
                        height: None,
                        taken_at: None,
                    });
                }
                continue;
            }

            let body = self
                .read_file_text_by_path(&path, SNIPPET_READ_LIMIT)
                .unwrap_or_default();
            if let Some(snippet) = highlight_regex_span(&body, &re, DEFAULT_SNIPPET_WINDOW) {
                let media = self.get_media_meta(id).ok().flatten();
                matched.push(SearchHit {
                    id,
                    path,
                    size,
                    mtime,
                    score: if name_hit { -2.0 } else { -1.0 },
                    snippet,
                    width: media.as_ref().map(|m| m.width),
                    height: media.as_ref().map(|m| m.height),
                    taken_at: media.and_then(|m| m.taken_at),
                });
            } else if name_hit {
                let media = self.get_media_meta(id).ok().flatten();
                matched.push(SearchHit {
                    id,
                    path: path.clone(),
                    size,
                    mtime,
                    score: -1.5,
                    snippet: format!("[文件名匹配] {fname}"),
                    width: media.as_ref().map(|m| m.width),
                    height: media.as_ref().map(|m| m.height),
                    taken_at: media.and_then(|m| m.taken_at),
                });
            }
        }

        match filter.sort_by {
            SortOrder::Relevance => matched.sort_by(|a, b| {
                a.score
                    .partial_cmp(&b.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        b.mtime
                            .partial_cmp(&a.mtime)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            }),
            SortOrder::MtimeDesc => matched.sort_by(|a, b| {
                b.mtime
                    .partial_cmp(&a.mtime)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            SortOrder::SizeDesc => matched.sort_by_key(|a| std::cmp::Reverse(a.size)),
            SortOrder::NameAsc => matched.sort_by(|a, b| a.path.cmp(&b.path)),
        }

        let total = matched.len();
        let page: Vec<SearchHit> = matched.into_iter().skip(offset).take(eff_limit).collect();
        Ok(SearchResult {
            total,
            limit: eff_limit,
            offset,
            hits: page,
        })
    }
}
