//! Native Win32 update dialog for WispSeek.
//!
//! Displays release metadata, changelog, SHA-256 verification status, live download
//! progress bar, and one-click silent install / portable hot-swap controls.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    InvalidateRect, SelectObject, SetBkColor, SetBkMode, SetTextColor, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE,
    DT_VCENTER, FW_BOLD, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HDC, HFONT, HGDIOBJ, PAINTSTRUCT,
    TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_DISABLED, ODS_SELECTED};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetWindowRect, IsWindow,
    LoadCursorW, PostMessageW, RegisterClassW, SendMessageW, SetForegroundWindow, SetWindowTextW,
    ShowWindow, BS_OWNERDRAW, CS_HREDRAW, CS_VREDRAW, ES_AUTOVSCROLL, ES_MULTILINE, ES_READONLY,
    IDC_ARROW, SW_RESTORE, SW_SHOW, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC,
    WM_DESTROY, WM_DRAWITEM, WM_ERASEBKGND, WM_PAINT, WM_SETFONT, WNDCLASSW, WS_CAPTION, WS_CHILD,
    WS_CLIPCHILDREN, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use wispseek::updater::{apply_verified_update, download_and_verify_update, ReleaseInfo};

use crate::gfx::Gdip;
use crate::theme::{palette, Palette};

/// Posted to the main window when the user clicks "Ignore this version".
pub const WM_UPD_SKIP_VERSION: u32 = 0x8000 + 85;
/// Posted to the main window after the verified installer or new portable binary has launched.
pub const WM_UPD_QUIT_FOR_APPLY: u32 = 0x8000 + 86;

const WM_UPD_PROGRESS_PING: u32 = 0x8000 + 91;
const WM_UPD_DONE_PING: u32 = 0x8000 + 92;

const EM_SETSEL_MSG: u32 = 0x00B1;
const EM_SETBKGNDCOLOR_MSG: u32 = 0x0443;
const EM_SETCHARFORMAT_MSG: u32 = 0x0444;
const EM_SETPARAFORMAT_MSG: u32 = 0x0447;
const EM_SETRECT_MSG: u32 = 0x00B3;
const WM_SETREDRAW_MSG: u32 = 0x000B;
const WM_VSCROLL_MSG: u32 = 0x0115;
const SB_TOP_VAL: usize = 6;
const SCF_SELECTION_VAL: usize = 0x0001;
const SCF_ALL_VAL: usize = 0x0004;
const CFM_BOLD_FLAG: u32 = 0x0000_0001;
const CFM_ITALIC_FLAG: u32 = 0x0000_0002;
const CFM_BACKCOLOR_FLAG: u32 = 0x0400_0000;
const CFM_FACE_FLAG: u32 = 0x2000_0000;
const CFM_COLOR_FLAG: u32 = 0x4000_0000;
const CFM_SIZE_FLAG: u32 = 0x8000_0000;
const CFE_BOLD_FLAG: u32 = 0x0000_0001;
const CFE_ITALIC_FLAG: u32 = 0x0000_0002;
const PFM_STARTINDENT_FLAG: u32 = 0x0000_0001;
const PFM_RIGHTINDENT_FLAG: u32 = 0x0000_0002;
const PFM_OFFSET_FLAG: u32 = 0x0000_0004;
const PFM_SPACEBEFORE_FLAG: u32 = 0x0000_0040;
const PFM_SPACEAFTER_FLAG: u32 = 0x0000_0080;
const PFM_LINESPACING_FLAG: u32 = 0x0000_0100;

#[repr(C)]
struct CharFormat2W {
    cb_size: u32,
    dw_mask: u32,
    dw_effects: u32,
    y_height: i32,
    y_offset: i32,
    cr_text_color: u32,
    b_char_set: u8,
    b_pitch_and_family: u8,
    sz_face_name: [u16; 32],
    w_weight: u16,
    s_spacing: i16,
    cr_back_color: u32,
    lcid: u32,
    dw_reserved: u32,
    s_style: i16,
    w_kerning: u16,
    b_underline_type: u8,
    b_animation: u8,
    b_rev_author: u8,
    b_underline_color: u8,
}

#[repr(C)]
struct ParaFormat2 {
    cb_size: u32,
    dw_mask: u32,
    w_numbering: u16,
    w_effects: u16,
    dx_start_indent: i32,
    dx_right_indent: i32,
    dx_offset: i32,
    w_alignment: u16,
    c_tab_count: i16,
    rgx_tabs: [i32; 32],
    dy_space_before: i32,
    dy_space_after: i32,
    dy_line_spacing: i32,
    s_style: i16,
    b_line_spacing_rule: u8,
    b_outline_level: u8,
    w_shading_weight: u16,
    w_shading_style: u16,
    w_numbering_start: u16,
    w_numbering_style: u16,
    w_numbering_tab: u16,
    w_border_space: u16,
    w_border_width: u16,
    w_borders: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MdBlockKind {
    Heading1,
    Heading2,
    Heading3,
    Bullet,
    Quote,
    CodeBlock,
    Paragraph,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MdInlineStyle {
    bold: bool,
    italic: bool,
    code: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MdStyledSpan {
    /// UTF-16 code unit range `[start, end)` inside `RenderedNotes::plain_text`.
    start_u16: usize,
    end_u16: usize,
    style: MdInlineStyle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MdParagraphRange {
    start_u16: usize,
    end_u16: usize,
    kind: MdBlockKind,
    indent_level: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RenderedNotes {
    /// Clean text with `\n` line breaks (1 UTF-16 unit per line break for RichEdit).
    plain_text: String,
    paragraphs: Vec<MdParagraphRange>,
    spans: Vec<MdStyledSpan>,
}

fn is_md_horizontal_rule(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let non_ws: Vec<char> = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    non_ws.len() >= 3
        && matches!(non_ws[0], '-' | '*' | '_')
        && non_ws.iter().all(|&c| c == non_ws[0])
}

fn is_md_table_separator(trimmed: &str) -> bool {
    if !trimmed.contains('|') {
        return false;
    }
    let cells: Vec<&str> = trimmed
        .trim_matches('|')
        .split('|')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .collect();
    !cells.is_empty()
        && cells
            .iter()
            .all(|c| c.chars().all(|ch| matches!(ch, '-' | ':')))
}

fn format_md_table_row(trimmed: &str) -> String {
    trimmed
        .trim_matches('|')
        .split('|')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .collect::<Vec<_>>()
        .join("  ·  ")
}

/// Parses inline Markdown (`**bold**`, `*italic*`, `` `code` ``, `[label](url)`) and appends
/// clean plain text + UTF-16 style ranges into `out_text` / `out_spans`.
fn append_inline_markdown(
    src: &str,
    base_bold: bool,
    out_text: &mut String,
    cur_u16: &mut usize,
    out_spans: &mut Vec<MdStyledSpan>,
) {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut bold = base_bold;
    let mut italic = false;
    let mut seg_start_u16 = *cur_u16;

    let flush_span = |start: usize,
                      end: usize,
                      bold: bool,
                      italic: bool,
                      code: bool,
                      spans: &mut Vec<MdStyledSpan>| {
        if end > start && (bold || italic || code) {
            spans.push(MdStyledSpan {
                start_u16: start,
                end_u16: end,
                style: MdInlineStyle { bold, italic, code },
            });
        }
    };

    while i < len {
        // Inline code: `...`
        if bytes[i] == b'`' {
            if let Some(rel_end) = src[i + 1..].find('`') {
                flush_span(seg_start_u16, *cur_u16, bold, italic, false, out_spans);
                let code_txt = &src[i + 1..i + 1 + rel_end];
                let cs = *cur_u16;
                out_text.push_str(code_txt);
                *cur_u16 += code_txt.encode_utf16().count();
                flush_span(cs, *cur_u16, bold, false, true, out_spans);
                i += rel_end + 2;
                seg_start_u16 = *cur_u16;
                continue;
            }
        }

        // Markdown link: [label](https://...) -> show clean `label`
        if bytes[i] == b'[' {
            if let Some(close_br) = src[i + 1..].find("](") {
                let url_start = i + 1 + close_br + 2;
                if let Some(close_par) = src[url_start..].find(')') {
                    let label = &src[i + 1..i + 1 + close_br];
                    let url = &src[url_start..url_start + close_par];
                    if !label.is_empty() && !url.contains('\n') {
                        out_text.push_str(label);
                        *cur_u16 += label.encode_utf16().count();
                        i = url_start + close_par + 1;
                        continue;
                    }
                }
            }
        }

        // Bold toggle: **...** or __...__
        if i + 1 < len
            && ((bytes[i] == b'*' && bytes[i + 1] == b'*')
                || (bytes[i] == b'_' && bytes[i + 1] == b'_'))
        {
            let marker = &src[i..i + 2];
            if bold != base_bold || src[i + 2..].contains(marker) {
                flush_span(seg_start_u16, *cur_u16, bold, italic, false, out_spans);
                bold = !bold;
                i += 2;
                seg_start_u16 = *cur_u16;
                continue;
            }
        }

        // Italic toggle: *...* (only when not a lone asterisk surrounded by spaces)
        if bytes[i] == b'*' {
            let next_is_space = src[i + 1..].starts_with(char::is_whitespace);
            if italic || (!next_is_space && src[i + 1..].contains('*')) {
                flush_span(seg_start_u16, *cur_u16, bold, italic, false, out_spans);
                italic = !italic;
                i += 1;
                seg_start_u16 = *cur_u16;
                continue;
            }
        }

        // Backslash escape for literal markdown punctuation (\*, \#, \`, \_)
        if bytes[i] == b'\\' && i + 1 < len {
            let next_b = bytes[i + 1];
            if matches!(next_b, b'*' | b'_' | b'`' | b'#' | b'[' | b']' | b'\\') {
                let ch = next_b as char;
                out_text.push(ch);
                *cur_u16 += 1;
                i += 2;
                continue;
            }
        }

        let Some(ch) = src[i..].chars().next() else {
            break;
        };
        out_text.push(ch);
        *cur_u16 += ch.len_utf16();
        i += ch.len_utf8();
    }

    flush_span(seg_start_u16, *cur_u16, bold, italic, false, out_spans);
}

/// Converts raw GitHub/GitCode Markdown release notes into clean structured paragraphs
/// and inline spans with zero raw `#` / `**` / `` ` `` / `---` clutter.
fn render_markdown_release_notes(raw: &str) -> RenderedNotes {
    let mut plain_text = String::with_capacity(raw.len());
    let mut paragraphs: Vec<MdParagraphRange> = Vec::new();
    let mut spans: Vec<MdStyledSpan> = Vec::new();
    let mut cur_u16 = 0usize;
    let mut in_code_fence = false;

    for raw_line in raw.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();

        if trimmed.starts_with("```") {
            in_code_fence = !in_code_fence;
            continue;
        }

        if in_code_fence {
            if !plain_text.is_empty() {
                plain_text.push('\n');
                cur_u16 += 1;
            }
            let start_u16 = cur_u16;
            plain_text.push_str(line);
            cur_u16 += line.encode_utf16().count();
            spans.push(MdStyledSpan {
                start_u16,
                end_u16: cur_u16,
                style: MdInlineStyle {
                    bold: false,
                    italic: false,
                    code: true,
                },
            });
            paragraphs.push(MdParagraphRange {
                start_u16,
                end_u16: cur_u16,
                kind: MdBlockKind::CodeBlock,
                indent_level: 1,
            });
            continue;
        }

        if trimmed.is_empty() || is_md_horizontal_rule(trimmed) || is_md_table_separator(trimmed) {
            continue;
        }

        let leading_spaces = line.chars().take_while(|&c| c == ' ').count();
        let indent_level = (leading_spaces / 2).min(3) as u8;

        let (kind, content, prefix, base_bold): (MdBlockKind, String, &str, bool) =
            if let Some(rest) = trimmed.strip_prefix("### ") {
                (MdBlockKind::Heading3, rest.trim().to_string(), "", true)
            } else if let Some(rest) = trimmed.strip_prefix("## ") {
                (MdBlockKind::Heading2, rest.trim().to_string(), "", true)
            } else if let Some(rest) = trimmed.strip_prefix("# ") {
                (MdBlockKind::Heading1, rest.trim().to_string(), "", true)
            } else if let Some(rest) = trimmed.strip_prefix("#### ") {
                (MdBlockKind::Heading3, rest.trim().to_string(), "", true)
            } else if let Some(rest) = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
                .or_else(|| trimmed.strip_prefix("• "))
            {
                (MdBlockKind::Bullet, rest.trim().to_string(), "•  ", false)
            } else if let Some(rest) = trimmed.strip_prefix("> ") {
                (MdBlockKind::Quote, rest.trim().to_string(), "", false)
            } else if trimmed.starts_with('|') && trimmed.ends_with('|') {
                (
                    MdBlockKind::Bullet,
                    format_md_table_row(trimmed),
                    "•  ",
                    false,
                )
            } else {
                (MdBlockKind::Paragraph, trimmed.to_string(), "", false)
            };

        if content.is_empty() {
            continue;
        }

        if !plain_text.is_empty() {
            plain_text.push('\n');
            cur_u16 += 1;
        }

        let start_u16 = cur_u16;
        if !prefix.is_empty() {
            plain_text.push_str(prefix);
            cur_u16 += prefix.encode_utf16().count();
        }
        append_inline_markdown(
            &content,
            base_bold,
            &mut plain_text,
            &mut cur_u16,
            &mut spans,
        );
        paragraphs.push(MdParagraphRange {
            start_u16,
            end_u16: cur_u16,
            kind,
            indent_level,
        });
    }

    RenderedNotes {
        plain_text,
        paragraphs,
        spans,
    }
}

fn fill_face_name(dst: &mut [u16; 32], face: &str) {
    dst.fill(0);
    for (idx, unit) in face.encode_utf16().take(31).enumerate() {
        dst[idx] = unit;
    }
}

unsafe fn populate_richedit_notes(hwnd_notes: HWND, rendered: &RenderedNotes, pal: &Palette) {
    SendMessageW(hwnd_notes, WM_SETREDRAW_MSG, 0, 0);
    SendMessageW(
        hwnd_notes,
        EM_SETBKGNDCOLOR_MSG,
        0,
        pal.surface_elevated as isize,
    );

    let wide = to_wide(&rendered.plain_text);
    SetWindowTextW(hwnd_notes, wide.as_ptr());

    // Base body formatting across entire document (9.5 pt = 190 twips).
    let mut base_cf: CharFormat2W = zeroed();
    base_cf.cb_size = size_of::<CharFormat2W>() as u32;
    base_cf.dw_mask =
        CFM_FACE_FLAG | CFM_SIZE_FLAG | CFM_COLOR_FLAG | CFM_BOLD_FLAG | CFM_ITALIC_FLAG;
    base_cf.dw_effects = 0;
    base_cf.y_height = 190;
    base_cf.cr_text_color = pal.ink_primary;
    fill_face_name(&mut base_cf.sz_face_name, "Microsoft YaHei UI");
    SendMessageW(
        hwnd_notes,
        EM_SETCHARFORMAT_MSG,
        SCF_ALL_VAL,
        &base_cf as *const _ as isize,
    );

    // Subtle inline-code badge color (soft tint matching light/dark surface).
    let code_bg = pal.chrome_bg;
    let code_fg = pal.accent;

    // 1) Paragraph-level typography & spacing
    for (idx, para) in rendered.paragraphs.iter().enumerate() {
        SendMessageW(
            hwnd_notes,
            EM_SETSEL_MSG,
            para.start_u16,
            para.end_u16 as isize,
        );

        let mut pf: ParaFormat2 = zeroed();
        pf.cb_size = size_of::<ParaFormat2>() as u32;
        pf.dw_mask = PFM_STARTINDENT_FLAG
            | PFM_RIGHTINDENT_FLAG
            | PFM_OFFSET_FLAG
            | PFM_SPACEBEFORE_FLAG
            | PFM_SPACEAFTER_FLAG
            | PFM_LINESPACING_FLAG;
        pf.dx_right_indent = 80;
        pf.b_line_spacing_rule = 5; // Multiple line spacing (units of 20 = 1.0x)
        pf.dy_line_spacing = 26; // ~1.30x airy reading rhythm

        match para.kind {
            MdBlockKind::Heading1 => {
                pf.dy_space_before = if idx == 0 { 20 } else { 140 };
                pf.dy_space_after = 90;
            }
            MdBlockKind::Heading2 => {
                pf.dy_space_before = if idx == 0 { 20 } else { 170 };
                pf.dy_space_after = 70;
            }
            MdBlockKind::Heading3 => {
                pf.dy_space_before = if idx == 0 { 20 } else { 120 };
                pf.dy_space_after = 45;
            }
            MdBlockKind::Bullet => {
                let extra = i32::from(para.indent_level) * 200;
                pf.dx_start_indent = 80 + extra;
                pf.dx_offset = 170; // Hanging indent after "•  "
                pf.dy_space_before = 15;
                pf.dy_space_after = 55;
            }
            MdBlockKind::Quote => {
                pf.dx_start_indent = 220;
                pf.dy_space_before = 40;
                pf.dy_space_after = 70;
            }
            MdBlockKind::CodeBlock => {
                pf.dx_start_indent = 200;
                pf.dy_space_before = 10;
                pf.dy_space_after = 30;
                pf.dy_line_spacing = 23;
            }
            MdBlockKind::Paragraph => {
                pf.dy_space_before = 20;
                pf.dy_space_after = 80;
            }
        }
        SendMessageW(
            hwnd_notes,
            EM_SETPARAFORMAT_MSG,
            0,
            &pf as *const _ as isize,
        );

        // Apply heading / quote paragraph-wide font size and ink color
        match para.kind {
            MdBlockKind::Heading1 => {
                let mut cf: CharFormat2W = zeroed();
                cf.cb_size = size_of::<CharFormat2W>() as u32;
                cf.dw_mask = CFM_SIZE_FLAG | CFM_BOLD_FLAG | CFM_COLOR_FLAG;
                cf.dw_effects = CFE_BOLD_FLAG;
                cf.y_height = 235; // 11.75 pt
                cf.cr_text_color = pal.ink_primary;
                SendMessageW(
                    hwnd_notes,
                    EM_SETCHARFORMAT_MSG,
                    SCF_SELECTION_VAL,
                    &cf as *const _ as isize,
                );
            }
            MdBlockKind::Heading2 => {
                let mut cf: CharFormat2W = zeroed();
                cf.cb_size = size_of::<CharFormat2W>() as u32;
                cf.dw_mask = CFM_SIZE_FLAG | CFM_BOLD_FLAG | CFM_COLOR_FLAG;
                cf.dw_effects = CFE_BOLD_FLAG;
                cf.y_height = 210; // 10.5 pt
                cf.cr_text_color = pal.accent;
                SendMessageW(
                    hwnd_notes,
                    EM_SETCHARFORMAT_MSG,
                    SCF_SELECTION_VAL,
                    &cf as *const _ as isize,
                );
            }
            MdBlockKind::Heading3 => {
                let mut cf: CharFormat2W = zeroed();
                cf.cb_size = size_of::<CharFormat2W>() as u32;
                cf.dw_mask = CFM_SIZE_FLAG | CFM_BOLD_FLAG | CFM_COLOR_FLAG;
                cf.dw_effects = CFE_BOLD_FLAG;
                cf.y_height = 195; // 9.75 pt
                cf.cr_text_color = pal.ink_primary;
                SendMessageW(
                    hwnd_notes,
                    EM_SETCHARFORMAT_MSG,
                    SCF_SELECTION_VAL,
                    &cf as *const _ as isize,
                );
            }
            MdBlockKind::Quote => {
                let mut cf: CharFormat2W = zeroed();
                cf.cb_size = size_of::<CharFormat2W>() as u32;
                cf.dw_mask = CFM_COLOR_FLAG;
                cf.cr_text_color = pal.ink_secondary;
                SendMessageW(
                    hwnd_notes,
                    EM_SETCHARFORMAT_MSG,
                    SCF_SELECTION_VAL,
                    &cf as *const _ as isize,
                );
            }
            _ => {}
        }
    }

    // 2) Inline spans (bold, italic, inline code pills)
    for span in &rendered.spans {
        SendMessageW(
            hwnd_notes,
            EM_SETSEL_MSG,
            span.start_u16,
            span.end_u16 as isize,
        );
        let mut cf: CharFormat2W = zeroed();
        cf.cb_size = size_of::<CharFormat2W>() as u32;
        if span.style.bold {
            cf.dw_mask |= CFM_BOLD_FLAG;
            cf.dw_effects |= CFE_BOLD_FLAG;
        }
        if span.style.italic {
            cf.dw_mask |= CFM_ITALIC_FLAG;
            cf.dw_effects |= CFE_ITALIC_FLAG;
        }
        if span.style.code {
            cf.dw_mask |= CFM_FACE_FLAG | CFM_SIZE_FLAG | CFM_COLOR_FLAG | CFM_BACKCOLOR_FLAG;
            cf.y_height = 175; // 8.75 pt monospace
            cf.cr_text_color = code_fg;
            cf.cr_back_color = code_bg;
            fill_face_name(&mut cf.sz_face_name, "Consolas");
        }
        SendMessageW(
            hwnd_notes,
            EM_SETCHARFORMAT_MSG,
            SCF_SELECTION_VAL,
            &cf as *const _ as isize,
        );
    }

    // Reset caret & scroll to top cleanly with no selection highlight.
    SendMessageW(hwnd_notes, EM_SETSEL_MSG, 0, 0);
    SendMessageW(hwnd_notes, WM_VSCROLL_MSG, SB_TOP_VAL, 0);
    SendMessageW(hwnd_notes, WM_SETREDRAW_MSG, 1, 0);
    InvalidateRect(hwnd_notes, null(), 1);
}

const ID_UPD_NOTES: usize = 9201;
const ID_UPD_BTN_SKIP: usize = 9202;
const ID_UPD_BTN_GITHUB: usize = 9203;
const ID_UPD_BTN_LATER: usize = 9204;
const ID_UPD_BTN_INSTALL: usize = 9205;

#[derive(Clone)]
struct ProgressSnapshot {
    downloaded: u64,
    total: Option<u64>,
    stage_text: String,
    is_error: bool,
    finished_apply: bool,
    in_flight: bool,
}

struct UpdateDialogState {
    hwnd: HWND,
    hwnd_owner: HWND,
    hwnd_notes: HWND,
    hwnd_btn_skip: HWND,
    hwnd_btn_github: HWND,
    hwnd_btn_later: HWND,
    hwnd_btn_install: HWND,
    info: ReleaseInfo,
    current_version: String,
    exe_dir: PathBuf,
    dark_mode: bool,
    en: bool,
    dpi: i32,
    rc_notes: RECT,
    rc_progress: RECT,
    footer_y: i32,
    font_title: HFONT,
    font_body: HFONT,
    font_bold: HFONT,
    font_small: HFONT,
    brush_surface: HBRUSH,
    brush_chrome: HBRUSH,
    gdip: Option<Gdip>,
    progress: Arc<Mutex<ProgressSnapshot>>,
    cancel_flag: Arc<AtomicBool>,
}

thread_local! {
    static UPD_STATE: RefCell<Option<UpdateDialogState>> = const { RefCell::new(None) };
    static LAST_SKIPPED_VER: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn dip(px: i32, dpi: i32) -> i32 {
    (px * dpi + 48) / 96
}

fn make_font(pt: i32, weight: i32, dpi: i32) -> HFONT {
    let height = -((pt * dpi + 36) / 72);
    let face = to_wide("Microsoft YaHei UI");
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            0,
            face.as_ptr(),
        )
    }
}

fn format_mb(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn normalize_crlf(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    let mut prev_cr = false;
    for ch in text.chars() {
        if ch == '\n' && !prev_cr {
            out.push('\r');
        }
        out.push(ch);
        prev_cr = ch == '\r';
    }
    out
}

/// Opens a URL in the user's default web browser via `ShellExecuteW`.
pub unsafe fn open_url_in_browser(url: &str) {
    let verb = to_wide("open");
    let target = to_wide(url);
    ShellExecuteW(
        null_mut(),
        verb.as_ptr(),
        target.as_ptr(),
        null(),
        null(),
        SW_SHOW,
    );
}

/// Consumes the version chosen when the user clicked "Ignore this version".
pub fn take_skipped_version() -> Option<String> {
    LAST_SKIPPED_VER.with(|c| c.borrow_mut().take())
}

unsafe fn apply_dwm_dark_titlebar(hwnd: HWND, dark: bool) {
    let w = to_wide("dwmapi.dll");
    let mut owned = false;
    let mut dwmapi = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(w.as_ptr());
    if dwmapi.is_null() {
        dwmapi = LoadLibraryW(w.as_ptr());
        owned = !dwmapi.is_null();
    }
    if dwmapi.is_null() {
        return;
    }
    if let Some(p) = GetProcAddress(dwmapi, c"DwmSetWindowAttribute".as_ptr().cast()) {
        type DwmSetAttr =
            unsafe extern "system" fn(HWND, u32, *const core::ffi::c_void, u32) -> i32;
        let f: DwmSetAttr = std::mem::transmute(p);
        let val: i32 = i32::from(dark);
        let _ = f(
            hwnd,
            20,
            (&val as *const i32).cast(),
            size_of::<i32>() as u32,
        );
    }
    if owned {
        windows_sys::Win32::Foundation::FreeLibrary(dwmapi);
    }
}

/// Opens (or brings to front) the native WispSeek Update dialog for `info`.
pub unsafe fn show_update_dialog(
    owner: HWND,
    info: ReleaseInfo,
    current_version: &str,
    exe_dir: PathBuf,
    dark_mode: bool,
    en: bool,
    dpi: i32,
) {
    let existing = UPD_STATE.with(|c| c.borrow().as_ref().map(|s| s.hwnd));
    if let Some(h) = existing {
        if IsWindow(h) != 0 {
            ShowWindow(h, SW_RESTORE);
            SetForegroundWindow(h);
            return;
        }
    }

    let hinstance = GetModuleHandleW(null());
    let cls = to_wide("WispSeekUpdateWindow");
    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(update_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: null_mut(),
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: cls.as_ptr(),
    };
    RegisterClassW(&wc);

    let win_w = dip(600, dpi);
    let win_h = dip(500, dpi);
    let mut owner_rc: RECT = zeroed();
    let (x, y) = if !owner.is_null() && GetWindowRect(owner, &mut owner_rc) != 0 {
        let ow = owner_rc.right - owner_rc.left;
        let oh = owner_rc.bottom - owner_rc.top;
        (
            owner_rc.left + (ow - win_w) / 2,
            owner_rc.top + (oh - win_h) / 2,
        )
    } else {
        (160, 140)
    };

    let title = if en {
        format!("WispSeek Update — v{}", info.version)
    } else {
        format!("WispSeek 轻觅更新 — v{}", info.version)
    };

    let hwnd = CreateWindowExW(
        0,
        cls.as_ptr(),
        to_wide(&title).as_ptr(),
        WS_CAPTION | WS_SYSMENU | WS_VISIBLE | WS_CLIPCHILDREN,
        x.max(20),
        y.max(20),
        win_w,
        win_h,
        owner,
        null_mut(),
        hinstance,
        null(),
    );
    if hwnd.is_null() {
        return;
    }
    apply_dwm_dark_titlebar(hwnd, dark_mode);

    let pal = palette(dark_mode);
    let font_title = make_font(14, FW_BOLD as i32, dpi);
    let font_body = make_font(9, FW_NORMAL as i32, dpi);
    let font_bold = make_font(9, FW_SEMIBOLD as i32, dpi);
    let font_small = make_font(8, FW_NORMAL as i32, dpi);
    let brush_surface = CreateSolidBrush(pal.surface_elevated);
    let brush_chrome = CreateSolidBrush(pal.chrome_bg);

    let mut crc: RECT = zeroed();
    GetClientRect(hwnd, &mut crc);
    let cw = crc.right;
    let ch = crc.bottom;
    let m = dip(20, dpi);
    let footer_y = ch - dip(60, dpi);

    let rc_notes = RECT {
        left: m,
        top: dip(94, dpi),
        right: cw - m,
        bottom: footer_y - dip(56, dpi),
    };
    let rc_progress = RECT {
        left: m,
        top: rc_notes.bottom + dip(14, dpi),
        right: cw - m,
        bottom: rc_notes.bottom + dip(22, dpi),
    };

    let raw_notes = if info.body.trim().is_empty() {
        if en {
            "No release notes provided for this version."
        } else {
            "该版本暂未附带详细更新日志，可点击下方「打开发布页」查看。"
        }
    } else {
        info.body.trim()
    };
    let rendered_notes = render_markdown_release_notes(raw_notes);

    let rich_mod = LoadLibraryW(to_wide("Msftedit.dll").as_ptr());
    let rich_available = !rich_mod.is_null();
    let notes_cls = if rich_available {
        to_wide("RICHEDIT50W")
    } else {
        to_wide("EDIT")
    };
    let notes_w = (rc_notes.right - rc_notes.left) - dip(16, dpi);
    let notes_h = (rc_notes.bottom - rc_notes.top) - dip(12, dpi);
    let hwnd_notes = CreateWindowExW(
        0,
        notes_cls.as_ptr(),
        to_wide("").as_ptr(),
        WS_CHILD
            | WS_VISIBLE
            | WS_VSCROLL
            | (ES_MULTILINE as u32)
            | (ES_READONLY as u32)
            | (ES_AUTOVSCROLL as u32),
        rc_notes.left + dip(8, dpi),
        rc_notes.top + dip(6, dpi),
        notes_w,
        notes_h,
        hwnd,
        ID_UPD_NOTES as _,
        hinstance,
        null(),
    );
    if rich_available {
        let pad_rc = RECT {
            left: dip(8, dpi),
            top: dip(6, dpi),
            right: (notes_w - dip(8, dpi)).max(dip(40, dpi)),
            bottom: (notes_h - dip(6, dpi)).max(dip(40, dpi)),
        };
        SendMessageW(hwnd_notes, EM_SETRECT_MSG, 0, &pad_rc as *const _ as isize);
        populate_richedit_notes(hwnd_notes, &rendered_notes, pal);
    } else {
        let fallback_text = normalize_crlf(&rendered_notes.plain_text);
        SetWindowTextW(hwnd_notes, to_wide(&fallback_text).as_ptr());
        SendMessageW(hwnd_notes, WM_SETFONT, font_body as usize, 1);
    }

    let btn_cls = to_wide("BUTTON");
    let btn_y = footer_y + dip(13, dpi);
    let btn_h = dip(34, dpi);
    let mk_btn = |label: &str, id: usize, bx: i32, bw: i32| -> HWND {
        let hb = CreateWindowExW(
            0,
            btn_cls.as_ptr(),
            to_wide(label).as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | (BS_OWNERDRAW as u32),
            bx,
            btn_y,
            bw,
            btn_h,
            hwnd,
            id as _,
            hinstance,
            null(),
        );
        SendMessageW(hb, WM_SETFONT, font_body as usize, 1);
        hb
    };

    let skip_w = dip(92, dpi);
    let gh_w = dip(108, dpi);
    let later_w = dip(84, dpi);
    let install_w = dip(132, dpi);

    let hwnd_btn_skip = mk_btn(
        if en {
            "Skip version"
        } else {
            "忽略此版本"
        },
        ID_UPD_BTN_SKIP,
        m,
        skip_w,
    );
    let hwnd_btn_github = mk_btn(
        match (info.source, en) {
            (wispseek::updater::ReleaseSource::GitCode, true) => "GitCode page",
            (wispseek::updater::ReleaseSource::GitCode, false) => "打开发布页",
            (wispseek::updater::ReleaseSource::GitHub, true) => "GitHub page",
            (wispseek::updater::ReleaseSource::GitHub, false) => "去 GitHub 查看",
        },
        ID_UPD_BTN_GITHUB,
        m + skip_w + dip(8, dpi),
        gh_w,
    );
    let hwnd_btn_install = mk_btn(
        if en {
            "Download & Update"
        } else {
            "立即下载并更新"
        },
        ID_UPD_BTN_INSTALL,
        cw - m - install_w,
        install_w,
    );
    let hwnd_btn_later = mk_btn(
        if en { "Later" } else { "稍后再说" },
        ID_UPD_BTN_LATER,
        cw - m - install_w - dip(8, dpi) - later_w,
        later_w,
    );

    let idle_stage = match (info.source, en) {
        (wispseek::updater::ReleaseSource::GitCode, true) => {
            "Ed25519 signature + SHA-256 verified offline before applying. Your search index is untouched."
                .to_string()
        }
        (wispseek::updater::ReleaseSource::GitCode, false) => {
            "国内镜像下载后将强制通过 Ed25519 离线验签 + SHA-256 校验，本地索引库不受影响。"
                .to_string()
        }
        (wispseek::updater::ReleaseSource::GitHub, true) => {
            "Verified via SHA256SUMS.txt (and Ed25519 when signed) before applying. Index untouched."
                .to_string()
        }
        (wispseek::updater::ReleaseSource::GitHub, false) => {
            "下载后将核对 SHA256SUMS.txt 完整性再静默更新，本地索引库不受影响。".to_string()
        }
    };

    UPD_STATE.with(|c| {
        *c.borrow_mut() = Some(UpdateDialogState {
            hwnd,
            hwnd_owner: owner,
            hwnd_notes,
            hwnd_btn_skip,
            hwnd_btn_github,
            hwnd_btn_later,
            hwnd_btn_install,
            info,
            current_version: current_version.to_string(),
            exe_dir,
            dark_mode,
            en,
            dpi,
            rc_notes,
            rc_progress,
            footer_y,
            font_title,
            font_body,
            font_bold,
            font_small,
            brush_surface,
            brush_chrome,
            gdip: Gdip::init(),
            progress: Arc::new(Mutex::new(ProgressSnapshot {
                downloaded: 0,
                total: None,
                stage_text: idle_stage,
                is_error: false,
                finished_apply: false,
                in_flight: false,
            })),
            cancel_flag: Arc::new(AtomicBool::new(false)),
        });
    });

    InvalidateRect(hwnd, null(), 1);
}

unsafe fn start_or_cancel_download(hwnd: HWND) {
    let task = UPD_STATE.with(|c| {
        let mut b = c.borrow_mut();
        let st = b.as_mut()?;
        let mut pg = st.progress.lock().ok()?;
        if pg.in_flight {
            st.cancel_flag.store(true, Ordering::Relaxed);
            pg.stage_text = if st.en {
                "Cancelling download...".to_string()
            } else {
                "正在取消下载...".to_string()
            };
            drop(pg);
            InvalidateRect(hwnd, null(), 0);
            return None;
        }
        st.cancel_flag.store(false, Ordering::Relaxed);
        pg.in_flight = true;
        pg.is_error = false;
        pg.downloaded = 0;
        pg.total = if st.info.asset_size > 0 {
            Some(st.info.asset_size)
        } else {
            None
        };
        pg.stage_text = if st.en {
            "Fetching SHA256SUMS.txt and starting download...".to_string()
        } else {
            "正在获取 SHA256SUMS.txt 并连接下载...".to_string()
        };
        drop(pg);

        SetWindowTextW(
            st.hwnd_btn_install,
            to_wide(if st.en { "Cancel" } else { "取消下载" }).as_ptr(),
        );
        EnableWindow(st.hwnd_btn_skip, 0);
        EnableWindow(st.hwnd_btn_later, 0);
        InvalidateRect(hwnd, null(), 0);

        Some((
            st.info.clone(),
            st.current_version.clone(),
            st.exe_dir.clone(),
            st.en,
            Arc::clone(&st.progress),
            Arc::clone(&st.cancel_flag),
            hwnd as usize,
        ))
    });

    let Some((info, cur_ver, exe_dir, en, progress, cancel, hwnd_raw)) = task else {
        return;
    };

    thread::spawn(move || {
        let mut last_post = std::time::Instant::now() - std::time::Duration::from_secs(1);
        let dl_res = download_and_verify_update(&info, &cur_ver, &cancel, |done, total| {
            let eff_total = total.or(if info.asset_size > 0 {
                Some(info.asset_size)
            } else {
                None
            });
            if last_post.elapsed() >= std::time::Duration::from_millis(80)
                || eff_total.is_some_and(|t| done >= t)
            {
                last_post = std::time::Instant::now();
                if let Ok(mut pg) = progress.lock() {
                    pg.downloaded = done;
                    pg.total = eff_total;
                    pg.stage_text = if let Some(tot) = eff_total.filter(|&t| t > 0) {
                        let pct = ((done.saturating_mul(100)) / tot).min(100);
                        if pct >= 100 {
                            if en {
                                "Download complete — verifying SHA-256 checksum...".to_string()
                            } else {
                                "下载完成，正在核对 SHA-256 完整性校验值...".to_string()
                            }
                        } else if en {
                            format!(
                                "Downloading... {pct}% ({} / {})",
                                format_mb(done),
                                format_mb(tot)
                            )
                        } else {
                            format!(
                                "正在下载更新包... {pct}% ({} / {})",
                                format_mb(done),
                                format_mb(tot)
                            )
                        }
                    } else if en {
                        format!("Downloading... {}", format_mb(done))
                    } else {
                        format!("正在下载更新包... {}", format_mb(done))
                    };
                }
                unsafe {
                    PostMessageW(hwnd_raw as HWND, WM_UPD_PROGRESS_PING, 0, 0);
                }
            }
        });

        match dl_res {
            Ok(verified) => {
                if let Ok(mut pg) = progress.lock() {
                    pg.downloaded = pg.total.unwrap_or(100);
                    pg.total = Some(pg.downloaded.max(1));
                    pg.stage_text = if en {
                        "SHA-256 verified! Applying update and restarting...".to_string()
                    } else {
                        "SHA-256 校验通过！正在应用更新并自动重启...".to_string()
                    };
                }
                unsafe {
                    PostMessageW(hwnd_raw as HWND, WM_UPD_PROGRESS_PING, 0, 0);
                }

                match apply_verified_update(&verified, &exe_dir) {
                    Ok(_) => {
                        if let Ok(mut pg) = progress.lock() {
                            pg.finished_apply = true;
                            pg.in_flight = false;
                        }
                    }
                    Err(e) => {
                        if let Ok(mut pg) = progress.lock() {
                            pg.is_error = true;
                            pg.in_flight = false;
                            pg.stage_text = e;
                        }
                    }
                }
            }
            Err(e) => {
                if let Ok(mut pg) = progress.lock() {
                    pg.is_error = true;
                    pg.in_flight = false;
                    pg.stage_text = e;
                }
            }
        }

        unsafe {
            PostMessageW(hwnd_raw as HWND, WM_UPD_DONE_PING, 0, 0);
        }
    });
}

unsafe fn draw_update_button(dis: &DRAWITEMSTRUCT) {
    UPD_STATE.with(|c| {
        let Ok(b) = c.try_borrow() else { return };
        let Some(st) = b.as_ref() else { return };
        let pal = palette(st.dark_mode);
        let d = st.dpi;
        let rc = dis.rcItem;
        let id = dis.CtlID as usize;
        let pressed = (dis.itemState & ODS_SELECTED) != 0;
        let disabled = (dis.itemState & ODS_DISABLED) != 0;
        let is_primary = id == ID_UPD_BTN_INSTALL;

        let bg_fill = CreateSolidBrush(pal.footer_bg);
        FillRect(dis.hDC, &rc, bg_fill);
        DeleteObject(bg_fill as HGDIOBJ);

        let (fill_clr, border_clr, text_clr) = if is_primary {
            let f = if pressed {
                pal.accent_btn_down
            } else {
                pal.accent_btn
            };
            (f, f, pal.accent_ink)
        } else if disabled {
            (pal.surface_alt, pal.hairline, pal.ink_disabled)
        } else if pressed {
            (pal.surface_active, pal.border_hover, pal.ink_primary)
        } else {
            (pal.surface_elevated, pal.border, pal.ink_primary)
        };

        if let Some(ref gp) = st.gdip {
            let border = if is_primary {
                None
            } else {
                Some((border_clr, 1.0))
            };
            gp.round_rect(dis.hDC, &rc, dip(6, d) as f32, Some(fill_clr), border);
        } else {
            let fb = CreateSolidBrush(fill_clr);
            FillRect(dis.hDC, &rc, fb);
            DeleteObject(fb as HGDIOBJ);
        }

        let mut buf = [0u16; 128];
        let len = windows_sys::Win32::UI::WindowsAndMessaging::GetWindowTextW(
            dis.hwndItem,
            buf.as_mut_ptr(),
            buf.len() as i32,
        ) as usize;
        SetBkMode(dis.hDC, TRANSPARENT as i32);
        SetTextColor(dis.hDC, text_clr);
        let old_font = SelectObject(
            dis.hDC,
            if is_primary {
                st.font_bold
            } else {
                st.font_body
            } as HGDIOBJ,
        );
        let mut trc = rc;
        DrawTextW(
            dis.hDC,
            buf.as_ptr(),
            len as i32,
            &mut trc,
            DT_SINGLELINE | DT_VCENTER | 0x0001 | DT_NOPREFIX, // DT_CENTER = 1
        );
        if !old_font.is_null() {
            SelectObject(dis.hDC, old_font);
        }
    });
}

unsafe fn paint_update_dialog(hwnd: HWND, hdc_screen: HDC) {
    let mut crc: RECT = zeroed();
    GetClientRect(hwnd, &mut crc);
    let w = crc.right.max(1);
    let h = crc.bottom.max(1);

    let Some(canvas) = crate::gfx::OffscreenCanvas::new(hdc_screen, &crc) else {
        return;
    };
    let mem_dc = canvas.mem_dc;

    UPD_STATE.with(|c| {
        let Ok(b) = c.try_borrow() else { return };
        let Some(st) = b.as_ref() else { return };
        let pal: Palette = *palette(st.dark_mode);
        let d = st.dpi;
        let m = dip(20, d);

        let bg = CreateSolidBrush(pal.chrome_bg);
        FillRect(mem_dc, &crc, bg);
        DeleteObject(bg as HGDIOBJ);

        // Footer bar background & hairline
        let foot_rc = RECT {
            left: 0,
            top: st.footer_y,
            right: w,
            bottom: h,
        };
        let fbg = CreateSolidBrush(pal.footer_bg);
        FillRect(mem_dc, &foot_rc, fbg);
        DeleteObject(fbg as HGDIOBJ);

        let hl_rc = RECT {
            left: 0,
            top: st.footer_y,
            right: w,
            bottom: st.footer_y + 1,
        };
        let hlb = CreateSolidBrush(pal.hairline);
        FillRect(mem_dc, &hl_rc, hlb);
        DeleteObject(hlb as HGDIOBJ);

        SetBkMode(mem_dc, TRANSPARENT as i32);

        // Title
        let heading = if st.en {
            format!("New version available: WispSeek v{}", st.info.version)
        } else {
            format!("发现新版本：WispSeek 轻觅 v{}", st.info.version)
        };
        SelectObject(mem_dc, st.font_title as HGDIOBJ);
        SetTextColor(mem_dc, pal.ink_primary);
        let mut rc_title = RECT {
            left: m,
            top: dip(16, d),
            right: w - m,
            bottom: dip(42, d),
        };
        let hw = to_wide(&heading);
        DrawTextW(
            mem_dc,
            hw.as_ptr(),
            (hw.len() - 1) as i32,
            &mut rc_title,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );

        // Subtitle metadata
        let size_s = if st.info.asset_size > 0 {
            format_mb(st.info.asset_size)
        } else {
            "—".to_string()
        };
        let sub = if st.en {
            format!(
                "v{} → v{}  ·  {}  ·  {}  ·  {}",
                st.current_version,
                st.info.version,
                st.info.edition.display_label(true),
                size_s,
                st.info.source.display_label(true)
            )
        } else {
            format!(
                "v{} → v{}  ·  {}  ·  {}  ·  {}",
                st.current_version,
                st.info.version,
                st.info.edition.display_label(false),
                size_s,
                st.info.source.display_label(false)
            )
        };
        SelectObject(mem_dc, st.font_small as HGDIOBJ);
        SetTextColor(mem_dc, pal.ink_secondary);
        let mut rc_sub = RECT {
            left: m,
            top: dip(44, d),
            right: w - m,
            bottom: dip(64, d),
        };
        let sw = to_wide(&sub);
        DrawTextW(
            mem_dc,
            sw.as_ptr(),
            (sw.len() - 1) as i32,
            &mut rc_sub,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );

        // Release notes section label
        let sec = if st.en {
            "Release Notes"
        } else {
            "本次更新内容"
        };
        SelectObject(mem_dc, st.font_bold as HGDIOBJ);
        SetTextColor(mem_dc, pal.ink_primary);
        let mut rc_sec = RECT {
            left: m,
            top: dip(68, d),
            right: w - m,
            bottom: dip(88, d),
        };
        let secw = to_wide(sec);
        DrawTextW(
            mem_dc,
            secw.as_ptr(),
            (secw.len() - 1) as i32,
            &mut rc_sec,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );

        // Notes container card
        if let Some(ref gp) = st.gdip {
            gp.round_rect(
                mem_dc,
                &st.rc_notes,
                dip(8, d) as f32,
                Some(pal.surface_elevated),
                Some((pal.border, 1.0)),
            );
        }

        // Progress bar & status caption
        let snap = st.progress.lock().ok().map(|g| g.clone());
        if let Some(pg) = snap {
            let track_w = (st.rc_progress.right - st.rc_progress.left).max(1) as f32;
            let track_h = (st.rc_progress.bottom - st.rc_progress.top).max(4) as f32;
            let ratio = if let Some(tot) = pg.total.filter(|&t| t > 0) {
                (pg.downloaded as f32 / tot as f32).clamp(0.0, 1.0)
            } else if pg.in_flight {
                0.25
            } else {
                0.0
            };

            if let Some(ref gp) = st.gdip {
                gp.round_rect(
                    mem_dc,
                    &st.rc_progress,
                    track_h * 0.5,
                    Some(pal.hairline),
                    None,
                );
                if ratio > 0.0 {
                    let fill_clr = if pg.is_error { pal.danger } else { pal.accent };
                    let fill_w = (track_w * ratio).max(track_h).round() as i32;
                    let fill_rc = RECT {
                        left: st.rc_progress.left,
                        top: st.rc_progress.top,
                        right: (st.rc_progress.left + fill_w).min(st.rc_progress.right),
                        bottom: st.rc_progress.bottom,
                    };
                    gp.round_rect(mem_dc, &fill_rc, track_h * 0.5, Some(fill_clr), None);
                }
            }

            SelectObject(mem_dc, st.font_small as HGDIOBJ);
            let txt_clr: COLORREF = if pg.is_error {
                pal.danger
            } else if pg.in_flight {
                pal.accent
            } else {
                pal.ink_secondary
            };
            SetTextColor(mem_dc, txt_clr);
            let mut rc_msg = RECT {
                left: m,
                top: st.rc_progress.bottom + dip(6, d),
                right: w - m,
                bottom: st.footer_y - dip(4, d),
            };
            let mw = to_wide(&pg.stage_text);
            DrawTextW(
                mem_dc,
                mw.as_ptr(),
                (mw.len() - 1) as i32,
                &mut rc_msg,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        }
    });

    canvas.present();
}

unsafe extern "system" fn update_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            paint_update_dialog(hwnd, hdc);
            EndPaint(hwnd, &ps);
            0
        }
        WM_DRAWITEM => {
            if lparam != 0 {
                let dis = &*(lparam as *const DRAWITEMSTRUCT);
                draw_update_button(dis);
            }
            1
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
            let res = UPD_STATE.with(|c| {
                let Ok(b) = c.try_borrow() else { return None };
                let st = b.as_ref()?;
                let pal = palette(st.dark_mode);
                Some((pal.ink_primary, pal.surface_elevated, st.brush_surface))
            });
            if let Some((fg, bg, br)) = res {
                let hdc = wparam as HDC;
                SetTextColor(hdc, fg);
                SetBkColor(hdc, bg);
                br as LRESULT
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_UPD_PROGRESS_PING => {
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_UPD_DONE_PING => {
            let (quit_owner, re_enable) = UPD_STATE.with(|c| {
                let b = c.borrow();
                let Some(st) = b.as_ref() else {
                    return (None, None);
                };
                let finished = st
                    .progress
                    .lock()
                    .ok()
                    .map(|g| g.finished_apply)
                    .unwrap_or(false);
                if finished {
                    (Some(st.hwnd_owner), None)
                } else {
                    (
                        None,
                        Some((
                            st.hwnd_btn_install,
                            st.hwnd_btn_skip,
                            st.hwnd_btn_later,
                            st.en,
                        )),
                    )
                }
            });

            if let Some(owner) = quit_owner {
                DestroyWindow(hwnd);
                if !owner.is_null() {
                    PostMessageW(owner, WM_UPD_QUIT_FOR_APPLY, 0, 0);
                }
            } else if let Some((h_inst, h_skip, h_later, en)) = re_enable {
                SetWindowTextW(
                    h_inst,
                    to_wide(if en {
                        "Retry Download"
                    } else {
                        "重试下载并更新"
                    })
                    .as_ptr(),
                );
                EnableWindow(h_skip, 1);
                EnableWindow(h_later, 1);
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            match id {
                ID_UPD_BTN_INSTALL => start_or_cancel_download(hwnd),
                ID_UPD_BTN_GITHUB => {
                    let url =
                        UPD_STATE.with(|c| c.borrow().as_ref().map(|s| s.info.html_url.clone()));
                    if let Some(u) = url {
                        open_url_in_browser(&u);
                    }
                }
                ID_UPD_BTN_SKIP => {
                    let info = UPD_STATE.with(|c| {
                        c.borrow()
                            .as_ref()
                            .map(|s| (s.hwnd_owner, s.info.version.clone()))
                    });
                    if let Some((owner, ver)) = info {
                        LAST_SKIPPED_VER.with(|c| *c.borrow_mut() = Some(ver));
                        if !owner.is_null() {
                            PostMessageW(owner, WM_UPD_SKIP_VERSION, 0, 0);
                        }
                    }
                    DestroyWindow(hwnd);
                }
                ID_UPD_BTN_LATER => {
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            // Cancel any active download cleanly when closing the dialog.
            UPD_STATE.with(|c| {
                if let Some(st) = c.borrow().as_ref() {
                    st.cancel_flag.store(true, Ordering::Relaxed);
                }
            });
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            UPD_STATE.with(|c| {
                if let Some(st) = c.borrow_mut().take() {
                    st.cancel_flag.store(true, Ordering::Relaxed);
                    for f in [st.font_title, st.font_body, st.font_bold, st.font_small] {
                        if !f.is_null() {
                            DeleteObject(f as HGDIOBJ);
                        }
                    }
                    for br in [st.brush_surface, st.brush_chrome] {
                        if !br.is_null() {
                            DeleteObject(br as HGDIOBJ);
                        }
                    }
                    let _ = st.hwnd_notes;
                    let _ = st.hwnd_btn_github;
                }
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_release_notes_strip_syntax_and_map_utf16_spans() {
        let sample = "\
# WispSeek v0.3.9 — 国内纯 CDN 零限流极速更新通道

本版本解决 `HTTP 429` 限流问题：

## 核心更新

### 1. 国内纯 CDN 静态发现通道
- 优先直连 [GitCode CDN](https://gitcode.com/honix/wispseek) 毫秒级发现新版本。
- 下载前**强制离线验证 `SHA256SUMS.txt.sig` 的 Ed25519 签名**与哈希。

---

| 项目 | 说明 |
| --- | --- |
| 内存 | ~9 MB |
";
        let rendered = render_markdown_release_notes(sample);
        assert!(!rendered.plain_text.contains('#'));
        assert!(!rendered.plain_text.contains("**"));
        assert!(!rendered.plain_text.contains('`'));
        assert!(!rendered.plain_text.contains("---"));
        assert!(!rendered.plain_text.contains("https://gitcode.com"));
        assert!(rendered.plain_text.contains("GitCode CDN"));
        assert!(rendered.plain_text.contains("•  优先直连 GitCode CDN"));
        assert!(rendered.plain_text.contains("•  内存  ·  ~9 MB"));

        // Verify headings and bullets have exact UTF-16 ranges inside plain_text.
        let total_u16 = rendered.plain_text.encode_utf16().count();
        assert_eq!(rendered.paragraphs[0].kind, MdBlockKind::Heading1);
        assert_eq!(rendered.paragraphs[2].kind, MdBlockKind::Heading2);
        assert_eq!(rendered.paragraphs[3].kind, MdBlockKind::Heading3);
        assert_eq!(rendered.paragraphs[4].kind, MdBlockKind::Bullet);

        let units: Vec<u16> = rendered.plain_text.encode_utf16().collect();
        for p in &rendered.paragraphs {
            assert!(p.start_u16 <= p.end_u16 && p.end_u16 <= total_u16);
        }
        let mut saw_bold_code = false;
        for s in &rendered.spans {
            assert!(s.start_u16 < s.end_u16 && s.end_u16 <= total_u16);
            let slice = String::from_utf16_lossy(&units[s.start_u16..s.end_u16]);
            if slice == "SHA256SUMS.txt.sig" && s.style.bold && s.style.code {
                saw_bold_code = true;
            }
        }
        assert!(
            saw_bold_code,
            "nested bold + inline code span should be preserved"
        );
    }
}
