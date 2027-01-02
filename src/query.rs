//! Boolean and phrase query lexer, parser, and FTS5 compiler.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::tokenizer::tokenize;

/// Parsed inline search operators extracted from a raw query string, such as
/// `ext:pdf`, `path:财务`, `name:cwbb`, `size:>1mb`, `mtime:7d`, and `regex:HT-\d+` / `/pattern/`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InlineModifiers {
    /// Remaining query text after stripping recognized inline modifiers.
    pub residual_query: String,
    /// Exact extension filter(s) from `ext:pdf` or `ext:docx,ofd` (lowercased with leading dot).
    pub exts: Vec<String>,
    /// Path substring filter from `path:...` or `in:...`.
    pub path_contains: Option<String>,
    /// Minimum size in bytes from `size:>10kb` / `size:>=1mb`.
    pub min_size: Option<u64>,
    /// Maximum size in bytes from `size:<5mb` / `size:<=500kb`.
    pub max_size: Option<u64>,
    /// Minimum mtime unix seconds from `mtime:7d` / `mtime:30d` / `mtime:YYYY-MM-DD`
    /// or unambiguous natural-language time phrases (`最近7天`, `上周`, `last week`).
    pub min_mtime: Option<i64>,
    /// Maximum mtime unix seconds from `before:YYYY-MM-DD` / `before:7d`.
    pub max_mtime: Option<i64>,
    /// Force filename-only search from `name:...`.
    pub name_only: bool,
    /// Regex pattern from `regex:...` or `/pattern/`.
    pub regex_pattern: Option<String>,
}

fn parse_size_bytes(raw: &str) -> Option<u64> {
    let low = raw.trim().to_ascii_lowercase();
    let (num_str, mult): (&str, u64) = if let Some(s) = low.strip_suffix("gb") {
        (s, 1024 * 1024 * 1024)
    } else if let Some(s) = low.strip_suffix("mb") {
        (s, 1024 * 1024)
    } else if let Some(s) = low.strip_suffix("kb") {
        (s, 1024)
    } else if let Some(s) = low.strip_suffix('g') {
        (s, 1024 * 1024 * 1024)
    } else if let Some(s) = low.strip_suffix('m') {
        (s, 1024 * 1024)
    } else if let Some(s) = low.strip_suffix('k') {
        (s, 1024)
    } else if let Some(s) = low.strip_suffix('b') {
        (s, 1)
    } else {
        (low.as_str(), 1)
    };
    let val: f64 = num_str.trim().parse().ok()?;
    if val.is_sign_negative() || !val.is_finite() {
        return None;
    }
    Some((val * mult as f64) as u64)
}

fn parse_mtime_cutoff(raw: &str) -> Option<i64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let low = raw.trim().to_ascii_lowercase();
    if let Some(days) = low.strip_suffix('d').and_then(|s| s.parse::<i64>().ok()) {
        return Some(now - days.saturating_mul(86_400));
    }
    if let Some(hours) = low.strip_suffix('h').and_then(|s| s.parse::<i64>().ok()) {
        return Some(now - hours.saturating_mul(3_600));
    }
    if let Some(weeks) = low.strip_suffix('w').and_then(|s| s.parse::<i64>().ok()) {
        return Some(now - weeks.saturating_mul(7 * 86_400));
    }
    // Parse YYYY-MM-DD using civil-date to Unix epoch formula.
    let parts: Vec<&str> = low.split('-').collect();
    if parts.len() == 3 {
        let y: i64 = parts[0].parse().ok()?;
        let m: i64 = parts[1].parse().ok()?;
        let d: i64 = parts[2].parse().ok()?;
        if (1970..=2100).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d) {
            let y_adj = if m <= 2 { y - 1 } else { y };
            let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
            let yoe = y_adj - era * 400;
            let m_adj = if m > 2 { m - 3 } else { m + 9 };
            let doy = (153 * m_adj + 2) / 5 + d - 1;
            let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
            let days_since_epoch = era * 146_097 + doe - 719_468;
            return Some(days_since_epoch * 86_400);
        }
    }
    None
}

/// Extracts recognized inline modifiers (`ext:`, `path:`/`in:`, `name:`, `size:`, `mtime:`,
/// `regex:`, `/pattern/`) from `input` while leaving quoted phrases and standard boolean terms intact.
pub fn extract_inline_modifiers(input: &str) -> InlineModifiers {
    let mut mods = InlineModifiers::default();
    let mut residual = Vec::new();

    // Split on whitespace while keeping quoted strings and `/.../` regex literals intact.
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut in_slash = false;
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if in_quotes {
            cur.push(ch);
            if ch == '"' {
                in_quotes = false;
            }
            i += 1;
            continue;
        }
        if in_slash {
            cur.push(ch);
            if ch == '\\' && i + 1 < chars.len() {
                i += 1;
                cur.push(chars[i]);
            } else if ch == '/' {
                in_slash = false;
            }
            i += 1;
            continue;
        }
        if ch.is_whitespace() {
            if !cur.is_empty() {
                chunks.push(std::mem::take(&mut cur));
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_quotes = true;
            cur.push(ch);
            i += 1;
            continue;
        }
        if ch == '/' && cur.is_empty() {
            in_slash = true;
            cur.push(ch);
            i += 1;
            continue;
        }
        cur.push(ch);
        i += 1;
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }

    for token in chunks {
        // Shorthand regex literal: /pattern/
        if token.len() >= 3 && token.starts_with('/') && token.ends_with('/') {
            mods.regex_pattern = Some(token[1..token.len() - 1].to_string());
            continue;
        }

        // Everything/AnyTXT extension glob shorthand: `*.pdf`, `*.docx`, `*.wps`
        if let Some(ext_part) = token.strip_prefix("*.") {
            let clean = ext_part.trim().to_ascii_lowercase();
            if !clean.is_empty()
                && clean.len() <= 10
                && clean.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                let dotted = format!(".{clean}");
                if !mods.exts.contains(&dotted) {
                    mods.exts.push(dotted);
                }
                continue;
            }
        }

        if let Some((prefix, val)) = token.split_once(':') {
            let key = prefix.to_ascii_lowercase();
            let val_clean = val.trim_matches('"');
            match key.as_str() {
                "ext" | "type" if !val_clean.is_empty() => {
                    for part in val_clean.split(',') {
                        let p = part.trim().trim_start_matches('.').to_ascii_lowercase();
                        if !p.is_empty() {
                            let dotted = format!(".{p}");
                            if !mods.exts.contains(&dotted) {
                                mods.exts.push(dotted);
                            }
                        }
                    }
                    continue;
                }
                "path" | "in" | "dir" if !val_clean.is_empty() => {
                    mods.path_contains = Some(val_clean.to_string());
                    continue;
                }
                "name" | "file" if !val_clean.is_empty() => {
                    mods.name_only = true;
                    residual.push(val.to_string());
                    continue;
                }
                "size" if !val_clean.is_empty() => {
                    if let Some(rest) = val_clean
                        .strip_prefix(">=")
                        .or_else(|| val_clean.strip_prefix('>'))
                    {
                        if let Some(bytes) = parse_size_bytes(rest) {
                            mods.min_size = Some(bytes);
                            continue;
                        }
                    } else if let Some(rest) = val_clean
                        .strip_prefix("<=")
                        .or_else(|| val_clean.strip_prefix('<'))
                    {
                        if let Some(bytes) = parse_size_bytes(rest) {
                            mods.max_size = Some(bytes);
                            continue;
                        }
                    }
                }
                "mtime" | "days" | "since" | "after" if !val_clean.is_empty() => {
                    if let Some(cutoff) = parse_mtime_cutoff(val_clean) {
                        mods.min_mtime = Some(cutoff);
                        continue;
                    }
                }
                "before" | "until" if !val_clean.is_empty() => {
                    if let Some(cutoff) = parse_mtime_cutoff(val_clean) {
                        mods.max_mtime = Some(cutoff);
                        continue;
                    }
                }
                "regex" | "re" if !val_clean.is_empty() => {
                    mods.regex_pattern = Some(val_clean.to_string());
                    continue;
                }
                _ => {}
            }
        }
        residual.push(token);
    }

    if mods.min_mtime.is_none() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        residual = extract_natural_date_modifiers(residual, &mut mods, now);
    }

    mods.residual_query = residual.join(" ");
    mods
}

fn parse_zh_or_ascii_days(s: &str) -> Option<i64> {
    if let Ok(n) = s.parse::<i64>() {
        return (1..=3650).contains(&n).then_some(n);
    }
    match s {
        "一" => Some(1),
        "二" | "两" => Some(2),
        "三" => Some(3),
        "四" => Some(4),
        "五" => Some(5),
        "六" => Some(6),
        "七" => Some(7),
        "八" => Some(8),
        "九" => Some(9),
        "十" => Some(10),
        "十五" => Some(15),
        "三十" => Some(30),
        _ => None,
    }
}

/// Parses an unambiguous standalone Chinese time token into a lookback duration in days.
fn parse_zh_time_token_days(tok: &str, allow_day_words: bool) -> Option<i64> {
    if let Some(rest) = tok
        .strip_prefix("最近")
        .or_else(|| tok.strip_prefix("近"))
        .and_then(|s| s.strip_suffix('天'))
    {
        return parse_zh_or_ascii_days(rest);
    }
    match tok {
        "最近一周" | "近一周" | "本周" => Some(7),
        "上周" | "最近两周" | "近两周" | "最近2周" | "近2周" => Some(14),
        "最近一个月" | "最近一月" | "近一个月" | "近一月" | "本月" => Some(30),
        "上个月" | "上月" | "最近两个月" | "近两个月" | "最近2个月" | "近2个月" => {
            Some(60)
        }
        "最近三个月" | "近三个月" | "最近3个月" | "近3个月" | "近一季度" | "最近一季度" => {
            Some(90)
        }
        "最近半年" | "近半年" | "最近六个月" | "近六个月" | "最近6个月" | "近6个月" => {
            Some(180)
        }
        "最近一年" | "近一年" | "今年" => Some(365),
        "今天" | "今日" if allow_day_words => Some(1),
        "昨天" | "昨日" if allow_day_words => Some(2),
        _ => None,
    }
}

fn extract_natural_date_modifiers(
    tokens: Vec<String>,
    mods: &mut InlineModifiers,
    now: i64,
) -> Vec<String> {
    let has_other_filter = !mods.exts.is_empty()
        || mods.path_contains.is_some()
        || mods.min_size.is_some()
        || mods.max_size.is_some();
    let total_tokens = tokens.len();
    let mut out = Vec::with_capacity(total_tokens);
    let mut i = 0usize;

    while i < total_tokens {
        let tok = &tokens[i];
        // Never rewrite quoted phrases or boolean operators.
        if tok.starts_with('"') || tok.starts_with('-') || tok.starts_with('!') {
            out.push(tok.clone());
            i += 1;
            continue;
        }

        if mods.min_mtime.is_none() {
            let low = tok.to_ascii_lowercase();
            // English multi-word phrases: `[from] last|past (week|month|year|<N> days)` / `this week|month`
            let mut consumed = 0usize;
            let mut days_opt: Option<i64> = None;

            let start_idx = if low == "from" && i + 2 < total_tokens {
                i + 1
            } else {
                i
            };
            let head = tokens[start_idx].to_ascii_lowercase();
            if (head == "last" || head == "past") && start_idx + 1 < total_tokens {
                let next = tokens[start_idx + 1].to_ascii_lowercase();
                if next == "week" {
                    days_opt = Some(7);
                    consumed = (start_idx + 2) - i;
                } else if next == "month" {
                    days_opt = Some(30);
                    consumed = (start_idx + 2) - i;
                } else if next == "year" {
                    days_opt = Some(365);
                    consumed = (start_idx + 2) - i;
                } else if start_idx + 2 < total_tokens {
                    let unit = tokens[start_idx + 2].to_ascii_lowercase();
                    if !tokens[start_idx + 1].starts_with('"') {
                        if let Ok(n) = next.parse::<i64>() {
                            if (unit == "days" || unit == "day") && (1..=3650).contains(&n) {
                                days_opt = Some(n);
                                consumed = (start_idx + 3) - i;
                            } else if (unit == "weeks" || unit == "week") && (1..=520).contains(&n)
                            {
                                days_opt = Some(n * 7);
                                consumed = (start_idx + 3) - i;
                            } else if (unit == "months" || unit == "month")
                                && (1..=120).contains(&n)
                            {
                                days_opt = Some(n * 30);
                                consumed = (start_idx + 3) - i;
                            }
                        }
                    }
                }
            } else if head == "this" && start_idx + 1 < total_tokens {
                let next = tokens[start_idx + 1].to_ascii_lowercase();
                if next == "week" {
                    days_opt = Some(7);
                    consumed = (start_idx + 2) - i;
                } else if next == "month" {
                    days_opt = Some(30);
                    consumed = (start_idx + 2) - i;
                } else if next == "year" {
                    days_opt = Some(365);
                    consumed = (start_idx + 2) - i;
                }
            } else if (low == "today" || low == "yesterday")
                && (total_tokens > 1 || has_other_filter)
            {
                days_opt = Some(if low == "today" { 1 } else { 2 });
                consumed = 1;
            }

            if let Some(days) = days_opt {
                mods.min_mtime = Some(now - days.saturating_mul(86_400));
                i += consumed;
                continue;
            }

            // Chinese standalone time token (e.g. `最近7天`, `上周`, `上个月`)
            let allow_day_words = total_tokens > 1 || has_other_filter;
            if let Some(days) = parse_zh_time_token_days(tok, allow_day_words) {
                mods.min_mtime = Some(now - days.saturating_mul(86_400));
                i += 1;
                continue;
            }

            // Chinese explicit `的` prefix attached to a query term (e.g. `上周的会议纪要`, `最近7天的合同`)
            if let Some((prefix, rest)) = tok.split_once('的') {
                if !rest.is_empty() {
                    if let Some(days) = parse_zh_time_token_days(prefix, true) {
                        mods.min_mtime = Some(now - days.saturating_mul(86_400));
                        out.push(rest.to_string());
                        i += 1;
                        continue;
                    }
                }
            }
        }

        out.push(tok.clone());
        i += 1;
    }

    out
}

/// Error returned when a user query has invalid syntax or unsupported negation placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryError {
    /// Human-readable syntax or semantic error message.
    pub message: String,
    /// 1-based character offset in the input query where the error occurred.
    pub position: usize,
}

impl QueryError {
    /// Constructs a `QueryError` at the given 1-based character position.
    pub fn new(message: impl Into<String>, position: usize) -> Self {
        Self {
            message: message.into(),
            position,
        }
    }
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (position {})", self.message, self.position)
    }
}

impl std::error::Error for QueryError {}

/// Compiled execution plan ready for SQLite FTS5 query binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledQuery {
    /// Positive FTS5 `MATCH` expression, or `None` for pure-negation queries like `!beta`.
    pub positive: Option<String>,
    /// Exclusion FTS5 `MATCH` expressions applied via `rowid NOT IN (...)`.
    pub negatives: Vec<String>,
    /// Positive query terms used to locate context snippets.
    pub highlight_terms: Vec<String>,
    /// Independent positive FTS5 phrase tokens suitable for `NEAR(p1 p2 ..., N)` proximity boosting.
    pub near_phrases: Vec<String>,
    /// Per-AND-slot alternative FTS5 phrases (supports camelCase & `OR` groups in `NEAR` recall).
    pub near_groups: Vec<Vec<String>>,
    /// Per-AND-slot raw user terms for accurate logical filename-coverage scoring (prevents `OR` dilution).
    pub logical_term_groups: Vec<Vec<String>>,
}

/// Parsed abstract syntax tree node for boolean/phrase queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AstNode {
    /// Single term or quoted phrase.
    Term {
        /// Raw term or phrase text.
        text: String,
        /// 1-based character position in the original query.
        pos: usize,
    },
    /// Logical conjunction (`&` or implicit adjacency).
    And(Box<AstNode>, Box<AstNode>),
    /// Logical disjunction (`|`).
    Or(Box<AstNode>, Box<AstNode>),
    /// Logical negation (`!`).
    Not {
        /// Negated child expression.
        child: Box<AstNode>,
        /// 1-based character position of the `!` operator.
        pos: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LexKind {
    LParen,
    RParen,
    And,
    Or,
    Not,
    Term(String),
}

#[derive(Debug, Clone)]
struct LexToken {
    kind: LexKind,
    pos: usize,
}

fn lex(input: &str) -> Result<Vec<LexToken>, QueryError> {
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut i = 0;
    let mut out = Vec::new();

    while i < n {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        let pos = i + 1;
        match ch {
            '(' => {
                out.push(LexToken {
                    kind: LexKind::LParen,
                    pos,
                });
                i += 1;
            }
            ')' => {
                out.push(LexToken {
                    kind: LexKind::RParen,
                    pos,
                });
                i += 1;
            }
            '&' => {
                out.push(LexToken {
                    kind: LexKind::And,
                    pos,
                });
                i += 1;
            }
            '|' => {
                out.push(LexToken {
                    kind: LexKind::Or,
                    pos,
                });
                i += 1;
            }
            '!' => {
                out.push(LexToken {
                    kind: LexKind::Not,
                    pos,
                });
                i += 1;
            }
            '-' if i + 1 < n
                && !chars[i + 1].is_whitespace()
                && chars[i + 1] != '-'
                && !matches!(chars[i + 1], ')' | '&' | '|') =>
            {
                // Standard AnyTXT / Everything / Google exclusion shorthand: `-草稿`, `-"tmp"`, `-(a|b)`
                out.push(LexToken {
                    kind: LexKind::Not,
                    pos,
                });
                i += 1;
            }
            '"' => {
                i += 1;
                let mut buf = String::new();
                let mut closed = false;
                while i < n {
                    if chars[i] == '\\' && i + 1 < n && chars[i + 1] == '"' {
                        buf.push('"');
                        i += 2;
                        continue;
                    }
                    if chars[i] == '"' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    buf.push(chars[i]);
                    i += 1;
                }
                if !closed {
                    return Err(QueryError::new("unclosed double quote", pos));
                }
                if buf.trim().is_empty() {
                    return Err(QueryError::new("empty quoted phrase", pos));
                }
                out.push(LexToken {
                    kind: LexKind::Term(buf),
                    pos,
                });
            }
            _ => {
                let start = i;
                while i < n
                    && !chars[i].is_whitespace()
                    && !matches!(chars[i], '(' | ')' | '&' | '|' | '!' | '"')
                {
                    i += 1;
                }
                let text: String = chars[start..i].iter().collect();
                let kind = match text.as_str() {
                    "AND" => LexKind::And,
                    "OR" => LexKind::Or,
                    "NOT" => LexKind::Not,
                    _ => LexKind::Term(text),
                };
                out.push(LexToken { kind, pos });
            }
        }
    }

    Ok(out)
}

struct Parser {
    tokens: Vec<LexToken>,
    pos: usize,
    input_len: usize,
}

impl Parser {
    fn peek(&self) -> Option<&LexToken> {
        self.tokens.get(self.pos)
    }

    fn current_char_pos(&self) -> usize {
        self.peek()
            .map(|t| t.pos)
            .unwrap_or_else(|| self.input_len.saturating_add(1))
    }

    fn parse(mut self) -> Result<AstNode, QueryError> {
        if self.tokens.is_empty() {
            return Err(QueryError::new("empty query", 1));
        }
        let node = self.parse_or()?;
        if let Some(extra) = self.peek() {
            return Err(QueryError::new("unexpected trailing token", extra.pos));
        }
        Ok(node)
    }

    fn parse_or(&mut self) -> Result<AstNode, QueryError> {
        let mut node = self.parse_and()?;
        while matches!(self.peek().map(|t| &t.kind), Some(LexKind::Or)) {
            self.pos += 1;
            let rhs = self.parse_and()?;
            node = AstNode::Or(Box::new(node), Box::new(rhs));
        }
        Ok(node)
    }

    fn parse_and(&mut self) -> Result<AstNode, QueryError> {
        let mut node = self.parse_not()?;
        loop {
            match self.peek().map(|t| &t.kind) {
                Some(LexKind::And) => {
                    self.pos += 1;
                    let rhs = self.parse_not()?;
                    node = AstNode::And(Box::new(node), Box::new(rhs));
                }
                Some(LexKind::Term(_) | LexKind::LParen | LexKind::Not) => {
                    let rhs = self.parse_not()?;
                    node = AstNode::And(Box::new(node), Box::new(rhs));
                }
                _ => break,
            }
        }
        Ok(node)
    }

    fn parse_not(&mut self) -> Result<AstNode, QueryError> {
        if let Some(tok) = self.peek() {
            if tok.kind == LexKind::Not {
                let pos = tok.pos;
                self.pos += 1;
                let child = self.parse_not()?;
                return Ok(AstNode::Not {
                    child: Box::new(child),
                    pos,
                });
            }
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<AstNode, QueryError> {
        let Some(tok) = self.peek().cloned() else {
            return Err(QueryError::new(
                "expected a term or '('",
                self.current_char_pos(),
            ));
        };

        match tok.kind {
            LexKind::LParen => {
                self.pos += 1;
                let inner = self.parse_or()?;
                match self.peek() {
                    Some(rp) if rp.kind == LexKind::RParen => {
                        self.pos += 1;
                        Ok(inner)
                    }
                    _ => Err(QueryError::new(
                        "missing closing ')'",
                        self.current_char_pos(),
                    )),
                }
            }
            LexKind::Term(text) => {
                self.pos += 1;
                Ok(AstNode::Term { text, pos: tok.pos })
            }
            _ => Err(QueryError::new("expected a term or '('", tok.pos)),
        }
    }
}

/// Parses a query string into an [`AstNode`] without compiling it to SQL.
pub fn parse_query(input: &str) -> Result<AstNode, QueryError> {
    let tokens = lex(input)?;
    let parser = Parser {
        tokens,
        pos: 0,
        input_len: input.chars().count(),
    };
    parser.parse()
}

fn escape_fts_token(token: &str) -> String {
    token.replace('"', "\"\"")
}

fn render_single_term_segment(raw: &str, is_prefix: bool) -> Option<String> {
    let toks = tokenize(raw);
    if toks.is_empty() {
        return None;
    }
    // For 3+ char CJK proper nouns whose trailing character was not merged into a 2-char
    // lexicon word (e.g. `丹东港` -> `["丹", "东", "港"]`), allow trailing FTS5 prefix
    // (`"丹 东 港*"`) so it also recalls compound continuations like `丹东港口有限公司`
    // (`["丹", "东", "港口"]`) while keeping 2-char terms (`年会` -> `"年 会"`) exact.
    let cjk_tail_prefix = !is_prefix
        && raw.chars().count() >= 3
        && raw.chars().all(crate::tokenizer::is_cjk)
        && toks.len() >= 2
        && toks.last().is_some_and(|t| t.chars().count() == 1);
    let suffix = if is_prefix || cjk_tail_prefix {
        "*"
    } else {
        ""
    };
    if toks.len() == 1 {
        let exact = format!("\"{}\"{suffix}", escape_fts_token(&toks[0]));
        // If the user typed a camelCase/PascalCase/Acronym identifier (e.g. `UserProfile`
        // or `HTTPTimeout`), match BOTH the exact compound token (100% backward-compatible
        // with pre-split DBs + boosts exact matches in BM25) AND the split phrase (recalls
        // `getUserProfile`, `HTTP_TIMEOUT_MS`, `HTTPTimeoutMs`, etc.).
        if let Some(parts) = crate::tokenizer::split_camel_identifier(raw) {
            let joined = parts
                .iter()
                .map(|t| escape_fts_token(t))
                .collect::<Vec<_>>()
                .join(" ");
            Some(format!("({exact} OR \"{joined}\"{suffix})"))
        } else {
            Some(exact)
        }
    } else {
        let joined = toks
            .iter()
            .map(|t| escape_fts_token(t))
            .collect::<Vec<_>>()
            .join(" ");
        Some(format!("\"{joined}\"{suffix}"))
    }
}

fn render_positive(node: &AstNode) -> Result<Option<String>, QueryError> {
    match node {
        AstNode::Term { text, .. } => {
            if !text.contains('*') {
                return Ok(render_single_term_segment(text, false));
            }
            let ends_star = text.ends_with('*');
            let segs: Vec<&str> = text.split('*').filter(|s| !s.is_empty()).collect();
            if segs.is_empty() {
                return Ok(None);
            }
            if segs.len() == 1 {
                return Ok(render_single_term_segment(segs[0], ends_star));
            }
            let mut rendered = Vec::with_capacity(segs.len());
            for (idx, seg) in segs.iter().enumerate() {
                let is_last = idx + 1 == segs.len();
                let seg_prefix = if is_last { ends_star } else { true };
                if let Some(expr) = render_single_term_segment(seg, seg_prefix) {
                    rendered.push(expr);
                }
            }
            if rendered.is_empty() {
                Ok(None)
            } else if rendered.len() == 1 {
                Ok(rendered.into_iter().next())
            } else {
                Ok(Some(format!("({})", rendered.join(" AND "))))
            }
        }
        AstNode::And(left, right) => {
            let l = render_positive(left)?;
            let r = render_positive(right)?;
            match (l, r) {
                (Some(a), Some(b)) => Ok(Some(format!("({a} AND {b})"))),
                (Some(a), None) | (None, Some(a)) => Ok(Some(a)),
                (None, None) => Ok(None),
            }
        }
        AstNode::Or(left, right) => {
            let l = render_positive(left)?;
            let r = render_positive(right)?;
            match (l, r) {
                (Some(a), Some(b)) => Ok(Some(format!("({a} OR {b})"))),
                (Some(a), None) | (None, Some(a)) => Ok(Some(a)),
                (None, None) => Ok(None),
            }
        }
        AstNode::Not { pos, .. } => Err(QueryError::new(
            "NOT (!) can only be combined with top-level AND; rewrite expressions like (a | !b)",
            *pos,
        )),
    }
}

fn flatten_and<'a>(node: &'a AstNode, out: &mut Vec<&'a AstNode>) {
    match node {
        AstNode::And(l, r) => {
            flatten_and(l, out);
            flatten_and(r, out);
        }
        other => out.push(other),
    }
}

fn collect_highlight_terms(node: &AstNode, out: &mut Vec<String>) {
    match node {
        AstNode::Term { text, .. } => {
            for part in text.split('*') {
                let trimmed = part.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if !out.iter().any(|x| x.eq_ignore_ascii_case(trimmed)) {
                    out.push(trimmed.to_string());
                }
                // Keep whole user-entered phrases intact (never push split single CJK characters
                // like "年"/"会" or "丹"/"东"/"港" into highlight slots). Only add a simplified
                // regional phrase equivalent if normalization maps to a distinct whole phrase.
                let norm = crate::tokenizer::normalize_cjk_phrases(trimmed);
                if norm != trimmed
                    && !norm.is_empty()
                    && !out.iter().any(|x| x.eq_ignore_ascii_case(&norm))
                {
                    out.push(norm.into_owned());
                }
            }
        }
        AstNode::And(l, r) | AstNode::Or(l, r) => {
            collect_highlight_terms(l, out);
            collect_highlight_terms(r, out);
        }
        AstNode::Not { .. } => {}
    }
}

fn collect_near_phrases_for_node(node: &AstNode, out: &mut Vec<String>) {
    match node {
        AstNode::Term { text, .. } => {
            if out.len() >= 6 {
                return;
            }
            if !text.contains('*') {
                let toks = tokenize(text);
                if toks.is_empty() {
                    return;
                }
                let cjk_tail_prefix = text.chars().count() >= 3
                    && text.chars().all(crate::tokenizer::is_cjk)
                    && toks.len() >= 2
                    && toks.last().is_some_and(|t| t.chars().count() == 1);
                let suffix = if cjk_tail_prefix { "*" } else { "" };
                if toks.len() == 1 {
                    let exact = format!("\"{}\"{suffix}", escape_fts_token(&toks[0]));
                    if !out.contains(&exact) {
                        out.push(exact);
                    }
                    if let Some(parts) = crate::tokenizer::split_camel_identifier(text) {
                        let joined = parts
                            .iter()
                            .map(|t| escape_fts_token(t))
                            .collect::<Vec<_>>()
                            .join(" ");
                        let split_expr = format!("\"{joined}\"{suffix}");
                        if out.len() < 6 && !out.contains(&split_expr) {
                            out.push(split_expr);
                        }
                    }
                } else {
                    let joined = toks
                        .iter()
                        .map(|t| escape_fts_token(t))
                        .collect::<Vec<_>>()
                        .join(" ");
                    let expr = format!("\"{joined}\"{suffix}");
                    if !out.contains(&expr) {
                        out.push(expr);
                    }
                }
            } else {
                let ends_star = text.ends_with('*');
                let segs: Vec<&str> = text.split('*').filter(|s| !s.is_empty()).collect();
                if segs.len() == 1 {
                    let toks = tokenize(segs[0]);
                    if !toks.is_empty() {
                        let suffix = if ends_star { "*" } else { "" };
                        let joined = toks
                            .iter()
                            .map(|t| escape_fts_token(t))
                            .collect::<Vec<_>>()
                            .join(" ");
                        let expr = format!("\"{joined}\"{suffix}");
                        if !out.contains(&expr) {
                            out.push(expr);
                        }
                    }
                }
            }
        }
        AstNode::Or(l, r) => {
            collect_near_phrases_for_node(l, out);
            collect_near_phrases_for_node(r, out);
        }
        AstNode::And(_, _) | AstNode::Not { .. } => {}
    }
}

/// Parses and compiles a user query string into an FTS5 [`CompiledQuery`].
pub fn compile_query(input: &str) -> Result<CompiledQuery, QueryError> {
    let ast = parse_query(input)?;
    let mut parts = Vec::new();
    flatten_and(&ast, &mut parts);

    let mut positives = Vec::new();
    let mut negatives = Vec::new();
    let mut highlight_terms: Vec<String> = Vec::new();
    let mut near_phrases: Vec<String> = Vec::new();
    let mut near_groups: Vec<Vec<String>> = Vec::new();
    let mut logical_term_groups: Vec<Vec<String>> = Vec::new();

    for part in parts {
        match part {
            AstNode::Not { child, .. } => {
                if let Some(expr) = render_positive(child)? {
                    negatives.push(expr);
                }
            }
            other => {
                let mut slot_hl = Vec::new();
                collect_highlight_terms(other, &mut slot_hl);
                for h in &slot_hl {
                    if !highlight_terms.iter().any(|x| x.eq_ignore_ascii_case(h)) {
                        highlight_terms.push(h.clone());
                    }
                }
                if !slot_hl.is_empty() {
                    logical_term_groups.push(slot_hl);
                }

                if let Some(expr) = render_positive(other)? {
                    let mut slot_near = Vec::new();
                    collect_near_phrases_for_node(other, &mut slot_near);
                    if !slot_near.is_empty() {
                        if (slot_near.len() == 1 || matches!(other, AstNode::Term { .. }))
                            && !near_phrases.contains(&slot_near[0])
                        {
                            near_phrases.push(slot_near[0].clone());
                        }
                        near_groups.push(slot_near);
                    }
                    positives.push(expr);
                }
            }
        }
    }

    if positives.is_empty() && negatives.is_empty() {
        return Err(QueryError::new("query contains no searchable tokens", 1));
    }

    let positive = if positives.is_empty() {
        None
    } else {
        Some(positives.join(" AND "))
    };

    Ok(CompiledQuery {
        positive,
        negatives,
        highlight_terms,
        near_phrases,
        near_groups,
        logical_term_groups,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_and_or_grouping_and_implicit_and() {
        let q1 = compile_query("alpha & beta").expect("and");
        assert_eq!(q1.positive.as_deref(), Some("\"alpha\" AND \"beta\""));
        assert!(q1.negatives.is_empty());

        let q2 = compile_query("alpha beta").expect("implicit and");
        assert_eq!(q2.positive, q1.positive);

        let q3 = compile_query("(alpha | gamma) & !delta").expect("group + not");
        assert_eq!(q3.positive.as_deref(), Some("(\"alpha\" OR \"gamma\")"));
        assert_eq!(q3.negatives, vec!["\"delta\""]);
    }

    #[test]
    fn compiles_phrases_and_cjk_terms() {
        let phrase = compile_query("\"alpha beta\"").expect("phrase");
        assert_eq!(phrase.positive.as_deref(), Some("\"alpha beta\""));

        let cjk = compile_query("机器学习").expect("cjk");
        assert_eq!(cjk.positive.as_deref(), Some("\"机器 学习\""));

        let sub = compile_query("学习").expect("cjk 2-char");
        assert_eq!(sub.positive.as_deref(), Some("\"学习\""));
    }

    #[test]
    fn compiles_pure_negation_and_grouped_negation() {
        let pure = compile_query("!beta").expect("pure not");
        assert_eq!(pure.positive, None);
        assert_eq!(pure.negatives, vec!["\"beta\""]);

        let grouped = compile_query("!(alpha | beta)").expect("negated or");
        assert_eq!(grouped.positive, None);
        assert_eq!(grouped.negatives, vec!["(\"alpha\" OR \"beta\")"]);
    }

    #[test]
    fn compiles_camel_case_with_backward_compatible_or_expansion() {
        let q1 = compile_query("UserProfile").expect("camel");
        assert_eq!(
            q1.positive.as_deref(),
            Some("(\"userprofile\" OR \"user profile\")")
        );
        let q2 = compile_query("HTTPTimeout*").expect("acronym prefix");
        assert_eq!(
            q2.positive.as_deref(),
            Some("(\"httptimeout\"* OR \"http timeout\"*)")
        );
        // Plain lowercase/UPPERCASE words stay simple single tokens.
        let q3 = compile_query("ISO27001").expect("plain");
        assert_eq!(q3.positive.as_deref(), Some("\"iso27001\""));
    }

    #[test]
    fn compiles_prefix_wildcards() {
        let w1 = compile_query("doc_202*").expect("wildcard");
        assert_eq!(w1.positive.as_deref(), Some("\"doc 202\"*"));
        let w2 = compile_query("alpha* & !beta").expect("wildcard + not");
        assert_eq!(w2.positive.as_deref(), Some("\"alpha\"*"));
        assert_eq!(w2.negatives, vec!["\"beta\""]);
    }

    #[test]
    fn extracts_inline_modifiers_cleanly() {
        let m = extract_inline_modifiers(
            "合同 ext:pdf,ofd path:财务 size:>10kb size:<5mb mtime:7d regex:HT-\\d{4}",
        );
        assert_eq!(m.residual_query, "合同");
        assert_eq!(m.exts, vec![".pdf".to_string(), ".ofd".to_string()]);
        assert_eq!(m.path_contains.as_deref(), Some("财务"));
        assert_eq!(m.min_size, Some(10 * 1024));
        assert_eq!(m.max_size, Some(5 * 1024 * 1024));
        assert!(m.min_mtime.is_some());
        assert_eq!(m.regex_pattern.as_deref(), Some(r"HT-\d{4}"));

        let slash = extract_inline_modifiers("/INV-[0-9]{4}/ name:cwbb");
        assert_eq!(slash.regex_pattern.as_deref(), Some("INV-[0-9]{4}"));
        assert!(slash.name_only);
        assert_eq!(slash.residual_query, "cwbb");
    }

    #[test]
    fn compiles_minus_exclusion_boolean_keywords_and_infix_wildcards() {
        // AnyTXT / Everything minus exclusion + hyphenated literal preservation
        let q1 = compile_query("合同 -草稿 -\"临时版\"").expect("minus exclude");
        assert_eq!(q1.positive.as_deref(), Some("\"合同\""));
        assert_eq!(q1.negatives, vec!["\"草稿\"", "\"临时 版\"*"]);

        let q_hyphen = compile_query("2025-2026").expect("hyphen inside term");
        assert_eq!(q_hyphen.positive.as_deref(), Some("\"2025 2026\""));
        assert!(q_hyphen.negatives.is_empty());

        // Uppercase boolean keywords
        let q_kw = compile_query("(合同 OR 协议) NOT 作废").expect("keywords");
        assert_eq!(q_kw.positive.as_deref(), Some("(\"合同\" OR \"协议\")"));
        assert_eq!(q_kw.negatives, vec!["\"作废\""]);
        let q_and = compile_query("合同 AND 协议 -作废").expect("and keyword");
        assert_eq!(q_and.positive.as_deref(), Some("\"合同\" AND \"协议\""));
        assert_eq!(q_and.negatives, vec!["\"作废\""]);

        // Infix & leading/trailing wildcards strip '*' cleanly from highlight terms
        let q_wc = compile_query("*预算* 2026*报告").expect("infix wildcard");
        assert_eq!(
            q_wc.positive.as_deref(),
            Some("\"预算\"* AND (\"2026\"* AND \"报告\")")
        );
        assert_eq!(
            q_wc.highlight_terms,
            vec!["预算".to_string(), "2026".to_string(), "报告".to_string()]
        );

        // Extension glob shorthand `*.pdf *.docx`
        let m = extract_inline_modifiers("*.pdf *.docx 考核 -草稿");
        assert_eq!(m.exts, vec![".pdf".to_string(), ".docx".to_string()]);
        assert_eq!(m.residual_query, "考核 -草稿");
    }

    #[test]
    fn extracts_natural_language_zh_and_en_dates_without_breaking_quoted_literals() {
        let m1 = extract_inline_modifiers("上周的会议纪要");
        assert!(m1.min_mtime.is_some());
        assert_eq!(m1.residual_query, "会议纪要");

        let m2 = extract_inline_modifiers("合同 最近7天");
        assert!(m2.min_mtime.is_some());
        assert_eq!(m2.residual_query, "合同");

        let m3 = extract_inline_modifiers("invoice from last week");
        assert!(m3.min_mtime.is_some());
        assert_eq!(m3.residual_query, "invoice");

        let m4 = extract_inline_modifiers("report last 14 days before:2026-12-31");
        assert!(m4.min_mtime.is_some());
        assert!(m4.max_mtime.is_some());
        assert_eq!(m4.residual_query, "report");

        // Quoted literals and standalone `今天` must NOT be stripped.
        let m_quoted = extract_inline_modifiers("\"上周\" \"last week\"");
        assert!(m_quoted.min_mtime.is_none());
        assert_eq!(m_quoted.residual_query, "\"上周\" \"last week\"");

        let m_alone = extract_inline_modifiers("今天");
        assert!(m_alone.min_mtime.is_none());
        assert_eq!(m_alone.residual_query, "今天");

        let m_qtr = extract_inline_modifiers("近三个月的财务报表");
        assert!(m_qtr.min_mtime.is_some());
        assert_eq!(m_qtr.residual_query, "财务报表");

        let m_half = extract_inline_modifiers("采购 近半年");
        assert!(m_half.min_mtime.is_some());
        assert_eq!(m_half.residual_query, "采购");

        let m_en_w = extract_inline_modifiers("audit past 3 weeks");
        assert!(m_en_w.min_mtime.is_some());
        assert_eq!(m_en_w.residual_query, "audit");

        let m_en_y = extract_inline_modifiers("budget this year");
        assert!(m_en_y.min_mtime.is_some());
        assert_eq!(m_en_y.residual_query, "budget");

        let m_with_term = extract_inline_modifiers("今天 提醒函");
        assert!(m_with_term.min_mtime.is_some());
        assert_eq!(m_with_term.residual_query, "提醒函");
    }

    #[test]
    fn rejects_invalid_syntax_with_positions() {
        let e1 = compile_query("").expect_err("empty");
        assert_eq!(e1.position, 1);

        let e2 = compile_query("alpha \"unclosed").expect_err("unclosed quote");
        assert_eq!(e2.position, 7);

        let e3 = compile_query("(alpha | !beta)").expect_err("not inside or");
        assert_eq!(e3.position, 10);

        let e4 = compile_query("(alpha & beta").expect_err("missing rparen");
        assert!(e4.position > 1);
    }
}
