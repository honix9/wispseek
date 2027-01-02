//! High-resolution PDFium multi-page renderer & normalized in-page match highlight engine.
//!
//! Pure text-to-page and match-span algorithms live outside `#[cfg(windows)]` so they run
//! in cross-platform CI (`cargo test`) without requiring `pdfium.dll`.

#![cfg_attr(not(windows), allow(dead_code))]

use regex::RegexBuilder;
use wispseek::tokenizer::{is_cjk, normalize_cjk_char};

/// Single matched span within a PDFium text page, indexed in UTF-16 code units
/// matching `FPDFText_CountChars` / `FPDFText_CountRects`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdfMatchSpan {
    pub term_idx: usize,
    pub start_char: usize,
    pub char_count: usize,
}

/// Computes high-resolution Fit-Width × zoom pixel dimensions while bounding total bitmap
/// memory so huge engineering drawings never blow up RAM.
pub fn compute_pdf_render_dimensions(
    page_w_pt: f64,
    page_h_pt: f64,
    viewport_w_px: i32,
    zoom: f32,
) -> (i32, i32) {
    let pw = page_w_pt.max(1.0);
    let ph = page_h_pt.max(1.0);
    let base_w = viewport_w_px.clamp(320, 1800) as f64;
    let z = (zoom as f64).clamp(0.5, 2.5);
    let mut tw = (base_w * z).round().clamp(240.0, 2200.0);
    let mut th = (tw * (ph / pw)).round().max(120.0);

    // Cap maximum height and total pixel area (~7.5M px ≈ 30 MB transient 32-bit DIB).
    const MAX_H: f64 = 3400.0;
    const MAX_PIXELS: f64 = 7_500_000.0;
    if th > MAX_H {
        let ratio = MAX_H / th;
        th = MAX_H;
        tw = (tw * ratio).round().max(120.0);
    }
    if tw * th > MAX_PIXELS {
        let ratio = (MAX_PIXELS / (tw * th)).sqrt();
        tw = (tw * ratio).round().max(120.0);
        th = (th * ratio).round().max(120.0);
    }
    (tw as i32, th as i32)
}

fn is_ignorable_pdf_space(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '\u{00AD}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}'
        )
}

fn normalize_single_char(ch: char) -> char {
    if is_cjk(ch) {
        normalize_cjk_char(ch)
    } else {
        ch.to_ascii_lowercase()
    }
}

fn normalize_needle_compact(needle: &str) -> Vec<char> {
    needle
        .chars()
        .filter(|&c| !is_ignorable_pdf_space(c))
        .map(normalize_single_char)
        .collect()
}

fn normalize_needle_spaced(needle: &str) -> Vec<char> {
    let mut out = Vec::with_capacity(needle.len());
    let mut prev_space = true;
    for ch in needle.chars() {
        if is_ignorable_pdf_space(ch) {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(normalize_single_char(ch));
            prev_space = false;
        }
    }
    if out.last() == Some(&' ') {
        out.pop();
    }
    out
}

/// Finds all matched UTF-16 character spans on a PDF page for literal terms (whitespace/line-break
/// tolerant for CJK, Traditional↔Simplified equivalent, case-insensitive) and optional regex.
pub fn find_pdf_page_match_spans(
    page_utf16: &[u16],
    terms: &[String],
    active_regex: Option<&str>,
) -> Vec<PdfMatchSpan> {
    if page_utf16.is_empty() {
        return Vec::new();
    }

    // Build compact view (strips whitespace/line-breaks for CJK wrapped/spaced headings)
    // and space-collapsed view (preserves single word boundaries for ASCII/mixed phrases),
    // alongside UTF-8 text + UTF-16 index mapping for regex queries.
    let mut compact_chars: Vec<char> = Vec::with_capacity(page_utf16.len());
    let mut compact_u16: Vec<(usize, usize)> = Vec::with_capacity(page_utf16.len()); // (start_u16, len_u16)

    let mut spaced_chars: Vec<char> = Vec::with_capacity(page_utf16.len());
    let mut spaced_u16: Vec<(usize, usize)> = Vec::with_capacity(page_utf16.len());
    let mut prev_space = true;

    let mut raw_text = String::with_capacity(page_utf16.len());
    let mut byte_to_u16: Vec<(usize, usize, usize)> = Vec::with_capacity(page_utf16.len()); // (byte_off, u16_off, u16_len)

    let mut u16_idx = 0usize;
    while u16_idx < page_utf16.len() {
        let code = page_utf16[u16_idx];
        let (ch, u16_len) = if (0xD800..=0xDBFF).contains(&code)
            && u16_idx + 1 < page_utf16.len()
            && (0xDC00..=0xDFFF).contains(&page_utf16[u16_idx + 1])
        {
            let hi = (code as u32) - 0xD800;
            let lo = (page_utf16[u16_idx + 1] as u32) - 0xDC00;
            let cp = 0x10000 + ((hi << 10) | lo);
            (char::from_u32(cp).unwrap_or('\u{FFFD}'), 2)
        } else {
            (char::from_u32(code as u32).unwrap_or('\u{FFFD}'), 1)
        };

        if ch != '\r' {
            byte_to_u16.push((raw_text.len(), u16_idx, u16_len));
            raw_text.push(ch);
        }

        if is_ignorable_pdf_space(ch) {
            if !prev_space {
                spaced_chars.push(' ');
                spaced_u16.push((u16_idx, u16_len));
                prev_space = true;
            }
        } else {
            let norm = normalize_single_char(ch);
            compact_chars.push(norm);
            compact_u16.push((u16_idx, u16_len));
            spaced_chars.push(norm);
            spaced_u16.push((u16_idx, u16_len));
            prev_space = false;
        }
        u16_idx += u16_len;
    }

    let mut spans: Vec<PdfMatchSpan> = Vec::new();
    const MAX_SPANS_PER_PAGE: usize = 200;

    // 1) Optional regex matches on the page's natural UTF-8 text.
    if let Some(pat) = active_regex.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(re) = RegexBuilder::new(pat)
            .case_insensitive(true)
            .size_limit(2 * 1024 * 1024)
            .build()
        {
            for m in re.find_iter(&raw_text) {
                if spans.len() >= MAX_SPANS_PER_PAGE {
                    break;
                }
                if m.start() >= m.end() {
                    continue;
                }
                let start_pos = byte_to_u16
                    .binary_search_by_key(&m.start(), |e| e.0)
                    .unwrap_or_else(|i| i.min(byte_to_u16.len().saturating_sub(1)));
                let end_pos = match byte_to_u16.binary_search_by_key(&m.end(), |e| e.0) {
                    Ok(idx) => idx.saturating_sub(1),
                    Err(idx) => idx.saturating_sub(1),
                };
                if start_pos <= end_pos && end_pos < byte_to_u16.len() {
                    let s_u16 = byte_to_u16[start_pos].1;
                    let e_u16 = byte_to_u16[end_pos].1 + byte_to_u16[end_pos].2;
                    if e_u16 > s_u16 {
                        spans.push(PdfMatchSpan {
                            term_idx: 0,
                            start_char: s_u16,
                            char_count: e_u16 - s_u16,
                        });
                    }
                }
            }
        }
    }

    // 2) Literal terms: CJK terms use compact view (matches across PDF line wraps & spaced headers);
    //    pure Western terms use space-collapsed view to preserve word boundaries.
    for (t_idx, raw_term) in terms.iter().enumerate() {
        let trimmed = raw_term.trim_end_matches('*').trim();
        if trimmed.is_empty() {
            continue;
        }
        let has_cjk = trimmed.chars().any(is_cjk);
        let (hay, map, needle) = if has_cjk {
            (
                &compact_chars,
                &compact_u16,
                normalize_needle_compact(trimmed),
            )
        } else {
            (&spaced_chars, &spaced_u16, normalize_needle_spaced(trimmed))
        };
        if needle.is_empty() || needle.len() > hay.len() {
            continue;
        }

        let mut i = 0usize;
        let max_i = hay.len() - needle.len();
        while i <= max_i && spans.len() < MAX_SPANS_PER_PAGE {
            if hay[i..i + needle.len()] == needle[..] {
                let s_u16 = map[i].0;
                let last = map[i + needle.len() - 1];
                let e_u16 = last.0 + last.1;
                if e_u16 > s_u16 {
                    spans.push(PdfMatchSpan {
                        term_idx: t_idx,
                        start_char: s_u16,
                        char_count: e_u16 - s_u16,
                    });
                }
                i += needle.len();
            } else {
                i += 1;
            }
        }
    }

    spans.sort_by_key(|s| (s.start_char, s.term_idx));
    spans.dedup_by(|a, b| a.start_char == b.start_char && a.char_count == b.char_count);
    spans
}

fn parse_page_banner_zero_based(line: &str) -> Option<i32> {
    let t = line.trim();
    if let Some(rest) = t.strip_prefix("--- [第 ") {
        if let Some(num_str) = rest.strip_suffix(" 页] ---") {
            if let Ok(n) = num_str.trim().parse::<i32>() {
                if n >= 1 {
                    return Some(n - 1);
                }
            }
        }
    }
    None
}

/// Extracts all 0-based page numbers that contain at least one match from extracted PDF text
/// containing `--- [第 N 页] ---` page markers.
pub fn extract_pdf_hit_pages(
    full_text: &str,
    terms: &[String],
    active_regex: Option<&str>,
) -> Vec<i32> {
    if full_text.is_empty()
        || (terms.is_empty() && active_regex.map(str::trim).unwrap_or("").is_empty())
    {
        return Vec::new();
    }

    let mut pages: Vec<(i32, String)> = Vec::new();
    let mut cur_page: i32 = 0;
    let mut cur_buf = String::new();
    let mut saw_banner = false;

    for line in full_text.lines() {
        if let Some(pg0) = parse_page_banner_zero_based(line) {
            if saw_banner || !cur_buf.trim().is_empty() {
                pages.push((cur_page, std::mem::take(&mut cur_buf)));
            }
            cur_page = pg0;
            saw_banner = true;
        } else {
            cur_buf.push_str(line);
            cur_buf.push('\n');
        }
    }
    if !cur_buf.trim().is_empty() {
        pages.push((cur_page, cur_buf));
    }

    let mut hit_pages = Vec::new();
    for (pg0, body) in pages {
        let u16s: Vec<u16> = body.encode_utf16().collect();
        if !find_pdf_page_match_spans(&u16s, terms, active_regex).is_empty() {
            hit_pages.push(pg0);
        }
    }
    hit_pages.sort_unstable();
    hit_pages.dedup();
    hit_pages
}

/// Returns the next (or previous) hit page relative to `current_page` with wrap-around.
pub fn step_hit_page(hit_pages: &[i32], current_page: i32, forward: bool) -> Option<i32> {
    if hit_pages.is_empty() {
        return None;
    }
    if forward {
        if let Some(&p) = hit_pages.iter().find(|&&p| p > current_page) {
            Some(p)
        } else {
            Some(hit_pages[0])
        }
    } else if let Some(&p) = hit_pages.iter().rev().find(|&&p| p < current_page) {
        Some(p)
    } else {
        hit_pages.last().copied()
    }
}

/// Computes the initial vertical scroll offset so the first highlight box sits comfortably
/// in the upper-third of the visual viewport.
pub fn auto_scroll_y_for_hit(first_hit_y: Option<i32>, bmp_h: i32, viewport_h: i32) -> i32 {
    let max_scroll = (bmp_h - viewport_h).max(0);
    if max_scroll == 0 {
        return 0;
    }
    match first_hit_y {
        Some(y) => (y - viewport_h / 3).clamp(0, max_scroll),
        None => 0,
    }
}

#[cfg(windows)]
pub mod win_render {
    use super::*;
    use crate::theme::{palette, Palette};
    use std::fs;
    use std::mem::{size_of, zeroed};
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use std::sync::Mutex;
    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::Graphics::Gdi::{
        CreateDIBSection, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
    };
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

    /// Output of a high-resolution PDFium page render pass.
    pub struct PdfRenderedPage {
        pub hbitmap: HBITMAP,
        pub bmp_w: i32,
        pub bmp_h: i32,
        pub total_pages: i32,
        pub rendered_page: i32,
        pub page_hits: usize,
        pub first_hit_y: Option<i32>,
        pub hit_pages: Vec<i32>,
    }

    impl PdfRenderedPage {
        pub fn empty() -> Self {
            Self {
                hbitmap: null_mut(),
                bmp_w: 0,
                bmp_h: 0,
                total_pages: 0,
                rendered_page: 0,
                page_hits: 0,
                first_hit_y: None,
                hit_pages: Vec::new(),
            }
        }
    }

    /// Multiply-tinted highlighter blend that keeps crisp black ink dark and readable
    /// while giving an Apple Preview / real highlighter-pen appearance.
    #[inline]
    fn blend_highlighter_pixel(
        dst_b: u8,
        dst_g: u8,
        dst_r: u8,
        hr: u8,
        hg: u8,
        hb: u8,
        is_border: bool,
    ) -> (u8, u8, u8) {
        if is_border {
            let alpha: u32 = 195;
            let inv: u32 = 255 - alpha;
            let ob = ((dst_b as u32 * inv + hb as u32 * alpha) / 255) as u8;
            let og = ((dst_g as u32 * inv + hg as u32 * alpha) / 255) as u8;
            let or = ((dst_r as u32 * inv + hr as u32 * alpha) / 255) as u8;
            return (ob, og, or);
        }
        // Soft multiply blend: keeps ink contrast sharp on white paper.
        let tint_strength: u32 = 155; // 0..255
        let inv: u32 = 255 - tint_strength;
        let mul_b = (dst_b as u32 * hb as u32) / 255;
        let mul_g = (dst_g as u32 * hg as u32) / 255;
        let mul_r = (dst_r as u32 * hr as u32) / 255;
        let ob = ((dst_b as u32 * inv + mul_b * tint_strength) / 255) as u8;
        let og = ((dst_g as u32 * inv + mul_g * tint_strength) / 255) as u8;
        let or = ((dst_r as u32 * inv + mul_r * tint_strength) / 255) as u8;
        (ob, og, or)
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn paint_normalized_highlight_boxes(
        m: HMODULE,
        page: *mut core::ffi::c_void,
        tw: i32,
        th: i32,
        dib_bits: *mut u8,
        terms: &[String],
        active_regex: Option<&str>,
        pal: &Palette,
    ) -> (usize, Option<i32>) {
        if (terms.is_empty() && active_regex.map(str::trim).unwrap_or("").is_empty())
            || dib_bits.is_null()
            || tw <= 0
            || th <= 0
        {
            return (0, None);
        }

        let (
            Some(f_text_load),
            Some(f_text_close),
            Some(f_text_count),
            Some(f_text_get),
            Some(f_cnt_rects),
            Some(f_get_rect),
            Some(f_page_to_dev),
        ) = (
            GetProcAddress(m, c"FPDFText_LoadPage".as_ptr().cast()),
            GetProcAddress(m, c"FPDFText_ClosePage".as_ptr().cast()),
            GetProcAddress(m, c"FPDFText_CountChars".as_ptr().cast()),
            GetProcAddress(m, c"FPDFText_GetText".as_ptr().cast()),
            GetProcAddress(m, c"FPDFText_CountRects".as_ptr().cast()),
            GetProcAddress(m, c"FPDFText_GetRect".as_ptr().cast()),
            GetProcAddress(m, c"FPDF_PageToDevice".as_ptr().cast()),
        )
        else {
            return (0, None);
        };
        let f_char_box = GetProcAddress(m, c"FPDFText_GetCharBox".as_ptr().cast());

        type TextLoadFn = unsafe extern "C" fn(*mut core::ffi::c_void) -> *mut core::ffi::c_void;
        type TextCloseFn = unsafe extern "C" fn(*mut core::ffi::c_void);
        type TextCountFn = unsafe extern "C" fn(*mut core::ffi::c_void) -> i32;
        type TextGetFn = unsafe extern "C" fn(*mut core::ffi::c_void, i32, i32, *mut u16) -> i32;
        type CountRectsFn = unsafe extern "C" fn(*mut core::ffi::c_void, i32, i32) -> i32;
        type GetRectFn = unsafe extern "C" fn(
            *mut core::ffi::c_void,
            i32,
            *mut f64,
            *mut f64,
            *mut f64,
            *mut f64,
        ) -> i32;
        type GetCharBoxFn = unsafe extern "C" fn(
            *mut core::ffi::c_void,
            i32,
            *mut f64,
            *mut f64,
            *mut f64,
            *mut f64,
        ) -> i32;
        type PageToDevFn = unsafe extern "C" fn(
            *mut core::ffi::c_void,
            i32,
            i32,
            i32,
            i32,
            i32,
            f64,
            f64,
            *mut i32,
            *mut i32,
        ) -> i32;

        let text_load: TextLoadFn = std::mem::transmute(f_text_load);
        let text_close: TextCloseFn = std::mem::transmute(f_text_close);
        let text_count: TextCountFn = std::mem::transmute(f_text_count);
        let text_get: TextGetFn = std::mem::transmute(f_text_get);
        let cnt_rects: CountRectsFn = std::mem::transmute(f_cnt_rects);
        let get_rect: GetRectFn = std::mem::transmute(f_get_rect);
        let char_box: Option<GetCharBoxFn> = f_char_box.map(|f| std::mem::transmute(f));
        let page_to_dev: PageToDevFn = std::mem::transmute(f_page_to_dev);

        let text_page = text_load(page);
        if text_page.is_null() {
            return (0, None);
        }

        let n_chars = text_count(text_page);
        if n_chars <= 0 {
            text_close(text_page);
            return (0, None);
        }
        let mut buf = vec![0u16; (n_chars as usize) + 2];
        let written = text_get(text_page, 0, n_chars, buf.as_mut_ptr());
        if written <= 1 {
            text_close(text_page);
            return (0, None);
        }
        let page_u16 = &buf[..(written as usize - 1)];
        let spans = find_pdf_page_match_spans(page_u16, terms, active_regex);

        let mut total_hits = 0usize;
        let mut first_hit_y: Option<i32> = None;

        let mut draw_rect = |l: f64, t: f64, r: f64, b: f64, hr: u8, hg: u8, hb: u8| {
            let (mut x0, mut y0, mut x1, mut y1) = (0, 0, 0, 0);
            page_to_dev(page, 0, 0, tw, th, 0, l, t, &mut x0, &mut y0);
            page_to_dev(page, 0, 0, tw, th, 0, r, b, &mut x1, &mut y1);
            let pad = 3;
            let rx0 = (x0.min(x1) - pad).clamp(0, tw - 1);
            let rx1 = (x0.max(x1) + pad).clamp(0, tw - 1);
            let ry0 = (y0.min(y1) - pad).clamp(0, th - 1);
            let ry1 = (y0.max(y1) + pad).clamp(0, th - 1);
            if rx1 <= rx0 || ry1 <= ry0 {
                return;
            }
            first_hit_y = Some(match first_hit_y {
                Some(prev) => prev.min(ry0),
                None => ry0,
            });
            for py in ry0..=ry1 {
                let is_border_y = py == ry0 || py == ry0 + 1 || py == ry1 || py == ry1 - 1;
                for px in rx0..=rx1 {
                    let is_border_x = px == rx0 || px == rx0 + 1 || px == rx1 || px == rx1 - 1;
                    // Soften outer 1px corners for a rounded-pill look.
                    if (py == ry0 || py == ry1) && (px == rx0 || px == rx1) {
                        continue;
                    }
                    let is_border = is_border_y || is_border_x;
                    let off = ((py as usize) * (tw as usize) + (px as usize)) * 4;
                    let dst_b = *dib_bits.add(off);
                    let dst_g = *dib_bits.add(off + 1);
                    let dst_r = *dib_bits.add(off + 2);
                    let (ob, og, or) =
                        blend_highlighter_pixel(dst_b, dst_g, dst_r, hr, hg, hb, is_border);
                    *dib_bits.add(off) = ob;
                    *dib_bits.add(off + 1) = og;
                    *dib_bits.add(off + 2) = or;
                }
            }
        };

        for span in &spans {
            let (hr, hg, hb) = pal.pdf_highlight_rgb(span.term_idx);
            let rc_n = cnt_rects(text_page, span.start_char as i32, span.char_count as i32);
            let mut drew_any = false;
            if rc_n > 0 {
                for ri in 0..rc_n.min(12) {
                    let (mut l, mut t, mut r, mut b) = (0.0, 0.0, 0.0, 0.0);
                    if get_rect(text_page, ri, &mut l, &mut t, &mut r, &mut b) != 0 {
                        draw_rect(l, t, r, b, hr, hg, hb);
                        drew_any = true;
                    }
                }
            } else if let Some(get_cbox) = char_box {
                // Fallback for unusual PDF font matrices where CountRects returns 0.
                let mut union: Option<(f64, f64, f64, f64)> = None;
                for ci in span.start_char..(span.start_char + span.char_count).min(n_chars as usize)
                {
                    let (mut l, mut r, mut b, mut t) = (0.0, 0.0, 0.0, 0.0);
                    if get_cbox(text_page, ci as i32, &mut l, &mut r, &mut b, &mut t) != 0
                        && r > l
                        && t > b
                    {
                        union = Some(match union {
                            Some((ul, ut, ur, ub)) => (ul.min(l), ut.max(t), ur.max(r), ub.min(b)),
                            None => (l, t, r, b),
                        });
                    }
                }
                if let Some((l, t, r, b)) = union {
                    draw_rect(l, t, r, b, hr, hg, hb);
                    drew_any = true;
                }
            }
            if drew_any {
                total_hits += 1;
            }
        }

        text_close(text_page);
        (total_hits, first_hit_y)
    }

    /// Scans up to `MAX_SCAN_PAGES` pages of an open PDFium document to discover all 0-based
    /// pages containing at least one match when pre-extracted page markers were unavailable.
    unsafe fn scan_pdfium_hit_pages(
        m: HMODULE,
        doc: *mut core::ffi::c_void,
        total_pages: i32,
        terms: &[String],
        active_regex: Option<&str>,
    ) -> Vec<i32> {
        if total_pages <= 0
            || (terms.is_empty() && active_regex.map(str::trim).unwrap_or("").is_empty())
        {
            return Vec::new();
        }
        let (
            Some(f_load_page),
            Some(f_close_page),
            Some(f_text_load),
            Some(f_text_close),
            Some(f_text_count),
            Some(f_text_get),
        ) = (
            GetProcAddress(m, c"FPDF_LoadPage".as_ptr().cast()),
            GetProcAddress(m, c"FPDF_ClosePage".as_ptr().cast()),
            GetProcAddress(m, c"FPDFText_LoadPage".as_ptr().cast()),
            GetProcAddress(m, c"FPDFText_ClosePage".as_ptr().cast()),
            GetProcAddress(m, c"FPDFText_CountChars".as_ptr().cast()),
            GetProcAddress(m, c"FPDFText_GetText".as_ptr().cast()),
        )
        else {
            return Vec::new();
        };

        type LoadPageFn =
            unsafe extern "C" fn(*mut core::ffi::c_void, i32) -> *mut core::ffi::c_void;
        type CloseFn = unsafe extern "C" fn(*mut core::ffi::c_void);
        type TextLoadFn = unsafe extern "C" fn(*mut core::ffi::c_void) -> *mut core::ffi::c_void;
        type TextCountFn = unsafe extern "C" fn(*mut core::ffi::c_void) -> i32;
        type TextGetFn = unsafe extern "C" fn(*mut core::ffi::c_void, i32, i32, *mut u16) -> i32;

        let load_page: LoadPageFn = std::mem::transmute(f_load_page);
        let close_page: CloseFn = std::mem::transmute(f_close_page);
        let text_load: TextLoadFn = std::mem::transmute(f_text_load);
        let text_close: CloseFn = std::mem::transmute(f_text_close);
        let text_count: TextCountFn = std::mem::transmute(f_text_count);
        let text_get: TextGetFn = std::mem::transmute(f_text_get);

        const MAX_SCAN_PAGES: i32 = 160;
        let scan_limit = total_pages.min(MAX_SCAN_PAGES);
        let mut hits = Vec::new();
        let mut buf: Vec<u16> = Vec::new();

        for p_idx in 0..scan_limit {
            let page = load_page(doc, p_idx);
            if page.is_null() {
                continue;
            }
            let tp = text_load(page);
            if !tp.is_null() {
                let n = text_count(tp);
                if n > 0 {
                    buf.resize((n as usize) + 2, 0);
                    let w = text_get(tp, 0, n, buf.as_mut_ptr());
                    if w > 1
                        && !find_pdf_page_match_spans(&buf[..(w as usize - 1)], terms, active_regex)
                            .is_empty()
                    {
                        hits.push(p_idx);
                    }
                }
                text_close(tp);
            }
            close_page(page);
        }
        hits
    }

    /// Renders a PDF page at crisp Fit-Width × zoom resolution with annotations (`FPDF_ANNOT`),
    /// LCD subpixel text (`FPDF_LCD_TEXT`), and normalized multi-color match highlight boxes.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn render_pdf_page_highres(
        m: HMODULE,
        render_lock: &Mutex<()>,
        dark_mode: bool,
        path: &Path,
        requested_page: i32,
        viewport_w: i32,
        zoom: f32,
        terms: &[String],
        active_regex: Option<&str>,
        known_hit_pages: &[i32],
        auto_jump_first_hit: bool,
    ) -> PdfRenderedPage {
        if m.is_null() || wispseek::scanner::is_cloud_placeholder_path(path) {
            return PdfRenderedPage::empty();
        }
        let Ok(meta) = fs::metadata(path) else {
            return PdfRenderedPage::empty();
        };
        if meta.len() > 96 * 1024 * 1024 {
            return PdfRenderedPage::empty();
        }
        let Ok(bytes) = fs::read(path) else {
            return PdfRenderedPage::empty();
        };
        let _pdf_guard = render_lock.lock().ok();
        let (
            Some(f_load_mem),
            Some(f_close_doc),
            Some(f_page_cnt),
            Some(f_load_page),
            Some(f_close_page),
            Some(f_page_w),
            Some(f_page_h),
            Some(f_bmp_create),
            Some(f_bmp_fill),
            Some(f_render),
            Some(f_bmp_buf),
            Some(f_bmp_stride),
            Some(f_bmp_destroy),
        ) = (
            GetProcAddress(m, c"FPDF_LoadMemDocument".as_ptr().cast()),
            GetProcAddress(m, c"FPDF_CloseDocument".as_ptr().cast()),
            GetProcAddress(m, c"FPDF_GetPageCount".as_ptr().cast()),
            GetProcAddress(m, c"FPDF_LoadPage".as_ptr().cast()),
            GetProcAddress(m, c"FPDF_ClosePage".as_ptr().cast()),
            GetProcAddress(m, c"FPDF_GetPageWidth".as_ptr().cast()),
            GetProcAddress(m, c"FPDF_GetPageHeight".as_ptr().cast()),
            GetProcAddress(m, c"FPDFBitmap_Create".as_ptr().cast()),
            GetProcAddress(m, c"FPDFBitmap_FillRect".as_ptr().cast()),
            GetProcAddress(m, c"FPDF_RenderPageBitmap".as_ptr().cast()),
            GetProcAddress(m, c"FPDFBitmap_GetBuffer".as_ptr().cast()),
            GetProcAddress(m, c"FPDFBitmap_GetStride".as_ptr().cast()),
            GetProcAddress(m, c"FPDFBitmap_Destroy".as_ptr().cast()),
        )
        else {
            return PdfRenderedPage::empty();
        };

        type LoadMemFn = unsafe extern "C" fn(
            *const core::ffi::c_void,
            i32,
            *const i8,
        ) -> *mut core::ffi::c_void;
        type CloseFn = unsafe extern "C" fn(*mut core::ffi::c_void);
        type PageCntFn = unsafe extern "C" fn(*mut core::ffi::c_void) -> i32;
        type LoadPageFn =
            unsafe extern "C" fn(*mut core::ffi::c_void, i32) -> *mut core::ffi::c_void;
        type PageDimFn = unsafe extern "C" fn(*mut core::ffi::c_void) -> f64;
        type BmpCreateFn = unsafe extern "C" fn(i32, i32, i32) -> *mut core::ffi::c_void;
        type BmpFillFn = unsafe extern "C" fn(*mut core::ffi::c_void, i32, i32, i32, i32, u32);
        type RenderFn = unsafe extern "C" fn(
            *mut core::ffi::c_void,
            *mut core::ffi::c_void,
            i32,
            i32,
            i32,
            i32,
            i32,
            i32,
        );
        type BmpBufFn = unsafe extern "C" fn(*mut core::ffi::c_void) -> *const u8;
        type BmpStrideFn = unsafe extern "C" fn(*mut core::ffi::c_void) -> i32;

        let load_mem: LoadMemFn = std::mem::transmute(f_load_mem);
        let close_doc: CloseFn = std::mem::transmute(f_close_doc);
        let page_cnt_fn: PageCntFn = std::mem::transmute(f_page_cnt);
        let load_page: LoadPageFn = std::mem::transmute(f_load_page);
        let close_page: CloseFn = std::mem::transmute(f_close_page);
        let page_w_fn: PageDimFn = std::mem::transmute(f_page_w);
        let page_h_fn: PageDimFn = std::mem::transmute(f_page_h);
        let bmp_create: BmpCreateFn = std::mem::transmute(f_bmp_create);
        let bmp_fill: BmpFillFn = std::mem::transmute(f_bmp_fill);
        let render_fn: RenderFn = std::mem::transmute(f_render);
        let bmp_buf: BmpBufFn = std::mem::transmute(f_bmp_buf);
        let bmp_stride: BmpStrideFn = std::mem::transmute(f_bmp_stride);
        let bmp_destroy: CloseFn = std::mem::transmute(f_bmp_destroy);

        let doc = load_mem(bytes.as_ptr().cast(), bytes.len() as i32, null());
        if doc.is_null() {
            return PdfRenderedPage::empty();
        }
        let total_pages = page_cnt_fn(doc).max(0);
        if total_pages == 0 {
            close_doc(doc);
            return PdfRenderedPage::empty();
        }

        let hit_pages = if !known_hit_pages.is_empty() {
            known_hit_pages
                .iter()
                .copied()
                .filter(|&p| p >= 0 && p < total_pages)
                .collect()
        } else {
            scan_pdfium_hit_pages(m, doc, total_pages, terms, active_regex)
        };

        let mut target_page = requested_page.clamp(0, total_pages - 1);
        if auto_jump_first_hit && !hit_pages.is_empty() && !hit_pages.contains(&target_page) {
            target_page = hit_pages[0];
        }

        let page = load_page(doc, target_page);
        if page.is_null() {
            close_doc(doc);
            return PdfRenderedPage {
                hbitmap: null_mut(),
                bmp_w: 0,
                bmp_h: 0,
                total_pages,
                rendered_page: target_page,
                page_hits: 0,
                first_hit_y: None,
                hit_pages,
            };
        }

        let pw = page_w_fn(page).max(1.0);
        let ph = page_h_fn(page).max(1.0);
        let (tw, th) = compute_pdf_render_dimensions(pw, ph, viewport_w, zoom);

        const FPDF_ANNOT: i32 = 0x01;
        const FPDF_LCD_TEXT: i32 = 0x02;

        let mut hbm: HBITMAP = null_mut();
        let mut page_hits = 0usize;
        let mut first_hit_y: Option<i32> = None;

        let bmp = bmp_create(tw, th, 0);
        if !bmp.is_null() {
            bmp_fill(bmp, 0, 0, tw, th, 0xFFFF_FFFF);
            render_fn(bmp, page, 0, 0, tw, th, 0, FPDF_ANNOT | FPDF_LCD_TEXT);
            let src_ptr = bmp_buf(bmp);
            let stride = bmp_stride(bmp) as usize;
            if !src_ptr.is_null() && stride >= (tw as usize * 4) {
                let mut bi: BITMAPINFO = zeroed();
                bi.bmiHeader = BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: tw,
                    biHeight: -th,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                };
                let mut bits: *mut core::ffi::c_void = null_mut();
                let dib =
                    CreateDIBSection(null_mut(), &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
                if !dib.is_null() && !bits.is_null() {
                    let row_bytes = tw as usize * 4;
                    for y in 0..(th as usize) {
                        std::ptr::copy_nonoverlapping(
                            src_ptr.add(y * stride),
                            (bits as *mut u8).add(y * row_bytes),
                            row_bytes,
                        );
                    }
                    let (hc, fy) = paint_normalized_highlight_boxes(
                        m,
                        page,
                        tw,
                        th,
                        bits as *mut u8,
                        terms,
                        active_regex,
                        palette(dark_mode),
                    );
                    page_hits = hc;
                    first_hit_y = fy;
                    hbm = dib;
                }
            }
            bmp_destroy(bmp);
        }

        close_page(page);
        close_doc(doc);
        PdfRenderedPage {
            hbitmap: hbm,
            bmp_w: tw,
            bmp_h: th,
            total_pages,
            rendered_page: target_page,
            page_hits,
            first_hit_y,
            hit_pages,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_wrapped_spaced_and_traditional_cjk_terms_in_pdf_page() {
        let text = "关于 提 醒\r\n函 与 財務報告\n的正式通报";
        let u16s: Vec<u16> = text.encode_utf16().collect();
        let terms = vec!["提醒函".to_string(), "财务报告".to_string()];
        let spans = find_pdf_page_match_spans(&u16s, &terms, None);
        assert_eq!(spans.len(), 2, "expected both CJK spans: {spans:?}");
        assert_eq!(spans[0].term_idx, 0);
        assert_eq!(spans[1].term_idx, 1);

        let s0 = String::from_utf16_lossy(
            &u16s[spans[0].start_char..spans[0].start_char + spans[0].char_count],
        );
        let s1 = String::from_utf16_lossy(
            &u16s[spans[1].start_char..spans[1].start_char + spans[1].char_count],
        );
        assert!(s0.contains('提') && s0.contains('函'), "got {s0:?}");
        assert_eq!(s1, "財務報告");
    }

    #[test]
    fn matches_western_case_insensitive_and_regex_spans() {
        let text = "Contract No: HT-2026-0098\r\nBudget Review Summary";
        let u16s: Vec<u16> = text.encode_utf16().collect();
        let spans = find_pdf_page_match_spans(
            &u16s,
            &["budget review".to_string()],
            Some(r"HT-\d{4}-\d{4}"),
        );
        assert_eq!(spans.len(), 2, "expected regex + literal hit: {spans:?}");
        let s0 = String::from_utf16_lossy(
            &u16s[spans[0].start_char..spans[0].start_char + spans[0].char_count],
        );
        let s1 = String::from_utf16_lossy(
            &u16s[spans[1].start_char..spans[1].start_char + spans[1].char_count],
        );
        assert_eq!(s0, "HT-2026-0098");
        assert_eq!(s1, "Budget Review");
    }

    #[test]
    fn extracts_multipage_hit_indices_and_steps_with_wraparound() {
        let doc = "--- [第 1 页] ---\n封面目录\n--- [第 2 页] ---\n关于党群工作部的提醒函\n--- [第 3 页] ---\n无相关内容\n--- [第 4 页] ---\n附件：提醒\n函回执";
        let pages = extract_pdf_hit_pages(doc, &["提醒函".to_string()], None);
        assert_eq!(pages, vec![1, 3]);
        assert_eq!(step_hit_page(&pages, 0, true), Some(1));
        assert_eq!(step_hit_page(&pages, 1, true), Some(3));
        assert_eq!(step_hit_page(&pages, 3, true), Some(1));
        assert_eq!(step_hit_page(&pages, 1, false), Some(3));
        assert_eq!(step_hit_page(&pages, 3, false), Some(1));
    }

    #[test]
    fn render_dimensions_fit_width_zoom_and_bound_memory() {
        let (w1, h1) = compute_pdf_render_dimensions(595.0, 842.0, 720, 1.0);
        assert_eq!(w1, 720);
        assert!(h1 > 1000 && h1 < 1050, "A4 aspect ratio: {w1}x{h1}");

        let (w2, h2) = compute_pdf_render_dimensions(595.0, 842.0, 1000, 2.5);
        assert!(w2 <= 2200 && h2 <= 3400);
        assert!((w2 as i64) * (h2 as i64) <= 7_500_000);
    }
}
