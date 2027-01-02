//! Zero-hit edit-distance-1 spelling correction (`did_you_mean`) via bounded FTS5 probing.

use std::collections::HashMap;
use std::path::Path;

use super::{SearchFilter, Store};
use crate::query::extract_inline_modifiers;

impl Store {
    /// Suggests a live edit-distance-1 spelling correction (`did_you_mean`) when a strict FTS5
    /// query returns 0 hits. Works across English/code words (`databse` -> `database`), Pinyin
    /// (`gonwen` -> `gongwen`), and 3+ char CJK phrases (`丹东冈` -> `丹东港`) by probing bounded
    /// FTS5 prefix/bigram anchors (<5 ms, zero extra schema tables, never alters strict search).
    pub fn suggest_typo_correction(&self, query: &str, filter: &SearchFilter) -> Option<String> {
        let mods = extract_inline_modifiers(query);
        let residual = mods.residual_query.trim();
        if residual.is_empty()
            || residual.contains('"')
            || residual.contains('*')
            || residual.contains('/')
            || residual.len() > 80
        {
            return None;
        }
        let tokens: Vec<&str> = residual.split_whitespace().collect();
        if tokens.is_empty() || tokens.len() > 4 {
            return None;
        }

        let mut changed = false;
        let mut out_tokens: Vec<String> = Vec::with_capacity(tokens.len());
        let mut probe_filter = filter.clone();
        probe_filter.skip_heavy_snippets = true;

        for &tok in &tokens {
            if tok.starts_with('-')
                || tok.starts_with('!')
                || tok.eq_ignore_ascii_case("OR")
                || tok.eq_ignore_ascii_case("AND")
            {
                out_tokens.push(tok.to_string());
                continue;
            }
            // If this individual token already hits, keep it verbatim.
            if self
                .search_filtered(tok, 1, 0, &probe_filter)
                .map(|r| r.total > 0)
                .unwrap_or(false)
            {
                out_tokens.push(tok.to_string());
                continue;
            }

            if let Some(fixed) = self.suggest_single_token_correction(tok, &probe_filter) {
                out_tokens.push(fixed);
                changed = true;
            } else {
                out_tokens.push(tok.to_string());
            }
        }

        if !changed {
            return None;
        }
        let candidate_query = out_tokens.join(" ");
        if self
            .search_filtered(&candidate_query, 1, 0, &probe_filter)
            .map(|r| r.total > 0)
            .unwrap_or(false)
        {
            Some(candidate_query)
        } else {
            None
        }
    }

    fn suggest_single_token_correction(
        &self,
        tok: &str,
        probe_filter: &SearchFilter,
    ) -> Option<String> {
        let chars: Vec<char> = tok.chars().collect();
        let all_ascii_alnum = chars.iter().all(|c| c.is_ascii_alphanumeric());
        let all_cjk = chars.iter().all(|&c| {
            let cp = c as u32;
            (0x4E00..=0x9FFF).contains(&cp) || (0x3400..=0x4DBF).contains(&cp)
        });

        if all_ascii_alnum && chars.len() >= 4 {
            let low = tok.to_ascii_lowercase();
            // 1) Fast direct adjacent-transposition probes (e.g. `invoce` / `databsae` / `gonwen`)
            for i in 0..chars.len() - 1 {
                let mut swapped = chars.clone();
                swapped.swap(i, i + 1);
                let cand: String = swapped.into_iter().collect();
                if cand.to_ascii_lowercase() != low
                    && self
                        .search_filtered(&cand, 1, 0, probe_filter)
                        .map(|r| r.total > 0)
                        .unwrap_or(false)
                {
                    return Some(cand);
                }
            }
            // 2) Prefix-anchor vocabulary harvest from top matching filenames + snippets
            let prefix_len = if chars.len() >= 6 { 3 } else { 2 };
            let prefix_q = format!("{}*", &low[..prefix_len]);
            let mut harvest_filter = probe_filter.clone();
            harvest_filter.skip_heavy_snippets = false;
            if let Ok(res) = self.search_filtered(&prefix_q, 20, 0, &harvest_filter) {
                let mut counts: HashMap<String, usize> = HashMap::new();
                for hit in &res.hits {
                    let fname = Path::new(&hit.path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("");
                    for text in [fname, hit.snippet.as_str()] {
                        for w in text.split(|c: char| !c.is_ascii_alphanumeric()) {
                            let wl = w.to_ascii_lowercase();
                            if wl.len() >= 3 && wl != low && damerau_levenshtein_le1(&low, &wl) {
                                *counts.entry(wl).or_insert(0) += 1;
                            }
                        }
                    }
                    // Also check generated pinyin tokens of filenames (handles `gonwen` -> `gongwen`)
                    for py in crate::tokenizer::filename_fts_tokens(fname).split_whitespace() {
                        if py.len() >= 4
                            && py.is_ascii()
                            && py != low
                            && damerau_levenshtein_le1(&low, py)
                        {
                            *counts.entry(py.to_string()).or_insert(0) += 1;
                        }
                    }
                }
                if let Some((best, _)) = counts.into_iter().max_by_key(|(_, c)| *c) {
                    return Some(best);
                }
            }
            return None;
        }

        if all_cjk && (3..=6).contains(&chars.len()) {
            let n = chars.len();
            let mut anchors: Vec<String> = Vec::new();
            anchors.push(chars[0..2].iter().collect());
            anchors.push(chars[n - 2..n].iter().collect());
            anchors.dedup();

            let mut harvest_filter = probe_filter.clone();
            harvest_filter.skip_heavy_snippets = false;
            let mut counts: HashMap<String, usize> = HashMap::new();
            for anchor in anchors {
                if let Ok(res) = self.search_filtered(&anchor, 15, 0, &harvest_filter) {
                    for hit in &res.hits {
                        let fname = Path::new(&hit.path)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("");
                        for text in [fname, hit.snippet.as_str()] {
                            let tchars: Vec<char> = text.chars().collect();
                            if tchars.len() < n {
                                continue;
                            }
                            for win in tchars.windows(n) {
                                if win.iter().all(|&c| {
                                    let cp = c as u32;
                                    (0x4E00..=0x9FFF).contains(&cp)
                                }) {
                                    let diff = win
                                        .iter()
                                        .zip(chars.iter())
                                        .filter(|(a, b)| a != b)
                                        .count();
                                    if diff == 1 {
                                        let cand: String = win.iter().collect();
                                        *counts.entry(cand).or_insert(0) += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some((best, _)) = counts.into_iter().max_by_key(|(_, c)| *c) {
                return Some(best);
            }
        }

        None
    }
}

/// Fast O(n) check whether two ASCII strings are within optimal string alignment
/// (Damerau-Levenshtein) distance `<= 1` (single insertion, deletion, substitution,
/// or adjacent transposition).
fn damerau_levenshtein_le1(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let la = ab.len();
    let lb = bb.len();
    if la.abs_diff(lb) > 1 {
        return false;
    }
    if la == lb {
        let mut diffs = Vec::with_capacity(2);
        for i in 0..la {
            if ab[i] != bb[i] {
                diffs.push(i);
                if diffs.len() > 2 {
                    return false;
                }
            }
        }
        return match diffs.len() {
            0 | 1 => true,
            2 => {
                let (i, j) = (diffs[0], diffs[1]);
                j == i + 1 && ab[i] == bb[j] && ab[j] == bb[i]
            }
            _ => false,
        };
    }
    // Single insertion/deletion
    let (short, long) = if la < lb { (ab, bb) } else { (bb, ab) };
    let mut i = 0usize;
    let mut j = 0usize;
    let mut skipped = false;
    while i < short.len() && j < long.len() {
        if short[i] == long[j] {
            i += 1;
            j += 1;
        } else if !skipped {
            skipped = true;
            j += 1;
        } else {
            return false;
        }
    }
    true
}
