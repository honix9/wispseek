//! Native Win32 Duplicate File Governance Dialog (`重复文件治理`).
//!
//! Surfaces content-hash duplicate detection in the desktop GUI:
//! - Lists confirmed SHA-256 byte-identical groups with recommended retention (`[保留]` vs `[待移回收站]`).
//! - Lets users switch live between `保留最新` (Newest) and `保留最短路径` (Shortest Clean Path).
//! - Moves redundant copies strictly to the Windows Recycle Bin (NEVER permanent deletion) with
//!   a mandatory secondary confirmation prompt showing exact count & reclaimable size.

#![cfg(windows)]

use std::cell::RefCell;
use std::mem::{size_of, zeroed};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::thread;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetStockObject, HFONT, WHITE_BRUSH,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    LVCFMT_LEFT, LVCF_FMT, LVCF_SUBITEM, LVCF_TEXT, LVCF_WIDTH, LVCOLUMNW, LVIF_TEXT, LVITEMW,
    LVM_DELETEALLITEMS, LVM_INSERTCOLUMNW, LVM_INSERTITEMW, LVM_SETEXTENDEDLISTVIEWSTYLE,
    LVM_SETITEMTEXTW, LVS_EX_FULLROWSELECT, LVS_EX_GRIDLINES, LVS_REPORT, LVS_SHOWSELALWAYS,
    WC_LISTVIEWW,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, VK_ESCAPE};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetWindowRect, IsWindow,
    MessageBoxW, MoveWindow, PostMessageW, RegisterClassExW, SendMessageW, SetForegroundWindow,
    SetWindowTextW, ShowWindow, BS_PUSHBUTTON, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, IDC_ARROW,
    IDYES, MB_DEFBUTTON2, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_YESNO, SW_SHOWNORMAL,
    WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_KEYDOWN, WM_NOTIFY, WM_SETFONT, WM_SIZE,
    WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP,
    WS_THICKFRAME, WS_VISIBLE,
};

use wispseek::dedup::{
    collect_redundant_paths, find_duplicate_groups, move_paths_to_recycle_bin, reapply_keep_policy,
    DuplicateScanReport, KeepPolicy, RecycleOutcome,
};
use wispseek::index::Store;

const ID_BTN_NEWEST: usize = 6101;
const ID_BTN_SHORTEST: usize = 6102;
const ID_BTN_RESCAN: usize = 6103;
const ID_BTN_RECYCLE: usize = 6104;
const ID_BTN_CLOSE: usize = 6105;
const ID_LIST_GROUPS: usize = 6106;

const WM_DEDUP_SCAN_DONE: u32 = WM_APP + 61;
const WM_DEDUP_RECYCLE_DONE: u32 = WM_APP + 62;
const NM_DBLCLK_CODE: u32 = 0u32.wrapping_sub(3);

#[repr(C)]
struct NmHdr {
    hwnd_from: HWND,
    id_from: usize,
    code: u32,
}

#[repr(C)]
struct NmItemActivate {
    hdr: NmHdr,
    i_item: i32,
}

struct DedupDlgState {
    hwnd: HWND,
    db_path: PathBuf,
    en: bool,
    dpi: u32,
    policy: KeepPolicy,
    scanning: bool,
    recycling: bool,
    font_ui: HFONT,
    font_bold: HFONT,
    lbl_summary: HWND,
    btn_newest: HWND,
    btn_shortest: HWND,
    btn_rescan: HWND,
    btn_recycle: HWND,
    btn_close: HWND,
    list_view: HWND,
    report: DuplicateScanReport,
    row_paths: Vec<String>,
}

thread_local! {
    static DEDUP_STATE: RefCell<Option<DedupDlgState>> = const { RefCell::new(None) };
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn dip(px: i32, dpi: u32) -> i32 {
    (px * (dpi as i32) + 48) / 96
}

fn format_bytes_human(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn format_mtime_short(mtime: f64) -> String {
    let secs = mtime.max(0.0) as i64;
    let days = secs / 86_400;
    // Civil date from Unix days (Howard Hinnant algorithm)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    let rem = (secs % 86_400).max(0);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    format!("{year:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
}

/// Opens (or brings to front) the native Duplicate File Governance window.
pub unsafe fn open_dedup_manager(owner: HWND, db_path: PathBuf, en: bool, dpi: u32) {
    let existing = DEDUP_STATE.with(|c| c.borrow().as_ref().map(|s| s.hwnd));
    if let Some(h) = existing {
        if IsWindow(h) != 0 {
            ShowWindow(h, SW_SHOWNORMAL);
            SetForegroundWindow(h);
            return;
        }
    }

    let hinstance = GetModuleHandleW(null());
    let cls_name = to_wide("WispSeekDedupMgrClass");
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(dedup_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: null_mut(),
        hCursor: windows_sys::Win32::UI::WindowsAndMessaging::LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: GetStockObject(WHITE_BRUSH),
        lpszMenuName: null(),
        lpszClassName: cls_name.as_ptr(),
        hIconSm: null_mut(),
    };
    let _ = RegisterClassExW(&wc);

    let w = dip(920, dpi);
    let h = dip(600, dpi);
    let mut x = CW_USEDEFAULT;
    let mut y = CW_USEDEFAULT;
    if !owner.is_null() {
        let mut orc: RECT = zeroed();
        if GetWindowRect(owner, &mut orc) != 0 {
            x = orc.left + ((orc.right - orc.left) - w) / 2;
            y = orc.top + ((orc.bottom - orc.top) - h) / 2;
        }
    }

    let title = if en {
        "WispSeek - Duplicate Files Manager (Recycle Bin Safe)"
    } else {
        "WispSeek 轻觅 - 重复文件治理（安全移至回收站）"
    };
    let hwnd = CreateWindowExW(
        0,
        cls_name.as_ptr(),
        to_wide(title).as_ptr(),
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_CLIPCHILDREN | WS_VISIBLE,
        x,
        y,
        w,
        h,
        owner,
        null_mut(),
        hinstance,
        null(),
    );
    if hwnd.is_null() {
        return;
    }

    let face = to_wide("Segoe UI");
    let font_ui = CreateFontW(
        -dip(13, dpi),
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        face.as_ptr(),
    );
    let font_bold = CreateFontW(
        -dip(14, dpi),
        0,
        0,
        0,
        600,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        face.as_ptr(),
    );

    let static_cls = to_wide("STATIC");
    let btn_cls = to_wide("BUTTON");

    let lbl_summary = CreateWindowExW(
        0,
        static_cls.as_ptr(),
        to_wide(if en {
            "Scanning indexed files for byte-identical duplicates (SHA-256)..."
        } else {
            "正在按文件大小 + SHA-256 内容哈希扫描重复文件..."
        })
        .as_ptr(),
        WS_CHILD | WS_VISIBLE,
        dip(16, dpi),
        dip(14, dpi),
        dip(880, dpi),
        dip(24, dpi),
        hwnd,
        null_mut(),
        hinstance,
        null(),
    );
    SendMessageW(lbl_summary, WM_SETFONT, font_bold as usize, 1);

    let mk_btn = |text: &str, id: usize| -> HWND {
        let b = CreateWindowExW(
            0,
            btn_cls.as_ptr(),
            to_wide(text).as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            0,
            0,
            100,
            28,
            hwnd,
            id as _,
            hinstance,
            null(),
        );
        SendMessageW(b, WM_SETFONT, font_ui as usize, 1);
        b
    };

    let btn_newest = mk_btn(
        if en {
            "Keep Newest (Active)"
        } else {
            "保留建议：最新修改 (当前)"
        },
        ID_BTN_NEWEST,
    );
    let btn_shortest = mk_btn(
        if en {
            "Keep Shortest Path"
        } else {
            "保留建议：路径最短"
        },
        ID_BTN_SHORTEST,
    );
    let btn_rescan = mk_btn(if en { "Rescan" } else { "重新扫描" }, ID_BTN_RESCAN);
    let btn_recycle = mk_btn(
        if en {
            "Move Redundant to Recycle Bin..."
        } else {
            "一键移至回收站..."
        },
        ID_BTN_RECYCLE,
    );
    let btn_close = mk_btn(if en { "Close" } else { "关闭" }, ID_BTN_CLOSE);

    let list_view = CreateWindowExW(
        0,
        WC_LISTVIEWW,
        to_wide("").as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | LVS_REPORT | LVS_SHOWSELALWAYS,
        dip(16, dpi),
        dip(84, dpi),
        dip(880, dpi),
        dip(460, dpi),
        hwnd,
        ID_LIST_GROUPS as _,
        hinstance,
        null(),
    );
    SendMessageW(list_view, WM_SETFONT, font_ui as usize, 1);
    SendMessageW(
        list_view,
        LVM_SETEXTENDEDLISTVIEWSTYLE,
        0,
        (LVS_EX_FULLROWSELECT | LVS_EX_GRIDLINES) as isize,
    );

    let cols: &[(&str, i32)] = if en {
        &[
            ("Group", 64),
            ("Action", 118),
            ("File", 210),
            ("Size", 86),
            ("Modified", 130),
            ("Path", 360),
        ]
    } else {
        &[
            ("组号", 60),
            ("处理建议", 118),
            ("文件名", 210),
            ("大小", 86),
            ("修改时间", 130),
            ("所在路径", 360),
        ]
    };
    for (idx, &(title_str, width_dip)) in cols.iter().enumerate() {
        let mut tw = to_wide(title_str);
        let col = LVCOLUMNW {
            mask: LVCF_FMT | LVCF_WIDTH | LVCF_TEXT | LVCF_SUBITEM,
            fmt: LVCFMT_LEFT,
            cx: dip(width_dip, dpi),
            pszText: tw.as_mut_ptr(),
            cchTextMax: tw.len() as i32,
            iSubItem: idx as i32,
            iImage: 0,
            iOrder: 0,
            cxMin: 0,
            cxDefault: 0,
            cxIdeal: 0,
        };
        SendMessageW(
            list_view,
            LVM_INSERTCOLUMNW,
            idx,
            &col as *const LVCOLUMNW as isize,
        );
    }

    DEDUP_STATE.with(|c| {
        *c.borrow_mut() = Some(DedupDlgState {
            hwnd,
            db_path,
            en,
            dpi,
            policy: KeepPolicy::Newest,
            scanning: false,
            recycling: false,
            font_ui,
            font_bold,
            lbl_summary,
            btn_newest,
            btn_shortest,
            btn_rescan,
            btn_recycle,
            btn_close,
            list_view,
            report: DuplicateScanReport::default(),
            row_paths: Vec::new(),
        });
    });

    layout_dedup_dlg(hwnd);
    start_background_scan();
}

unsafe fn layout_dedup_dlg(hwnd: HWND) {
    let mut rc: RECT = zeroed();
    GetClientRect(hwnd, &mut rc);
    let cw = (rc.right - rc.left).max(400);
    let ch = (rc.bottom - rc.top).max(300);

    DEDUP_STATE.with(|c| {
        let b = c.borrow();
        let Some(st) = b.as_ref() else {
            return;
        };
        let d = st.dpi;
        let pad = dip(14, d);
        let btn_h = dip(30, d);
        MoveWindow(st.lbl_summary, pad, pad, cw - pad * 2, dip(24, d), 1);

        let y_bar = pad + dip(30, d);
        let w_pol = dip(165, d);
        let w_rescan = dip(88, d);
        let w_close = dip(74, d);
        let w_rec = dip(184, d);
        let gap = dip(8, d);

        MoveWindow(st.btn_newest, pad, y_bar, w_pol, btn_h, 1);
        MoveWindow(st.btn_shortest, pad + w_pol + gap, y_bar, w_pol, btn_h, 1);
        MoveWindow(
            st.btn_rescan,
            pad + (w_pol + gap) * 2,
            y_bar,
            w_rescan,
            btn_h,
            1,
        );

        MoveWindow(st.btn_close, cw - pad - w_close, y_bar, w_close, btn_h, 1);
        MoveWindow(
            st.btn_recycle,
            cw - pad - w_close - gap - w_rec,
            y_bar,
            w_rec,
            btn_h,
            1,
        );

        let y_list = y_bar + btn_h + dip(10, d);
        MoveWindow(
            st.list_view,
            pad,
            y_list,
            cw - pad * 2,
            (ch - y_list - pad).max(120),
            1,
        );
    });
}

unsafe fn start_background_scan() {
    let params = DEDUP_STATE.with(|c| {
        let mut b = c.borrow_mut();
        let st = b.as_mut()?;
        if st.scanning || st.recycling {
            return None;
        }
        st.scanning = true;
        EnableWindow(st.btn_rescan, 0);
        EnableWindow(st.btn_recycle, 0);
        SetWindowTextW(
            st.lbl_summary,
            to_wide(if st.en {
                "Scanning indexed files for byte-identical duplicates (SHA-256)..."
            } else {
                "正在按文件大小 + SHA-256 内容哈希扫描重复文件，请稍候..."
            })
            .as_ptr(),
        );
        Some((st.hwnd as usize, st.db_path.clone(), st.policy))
    });

    let Some((hwnd_raw, db_path, policy)) = params else {
        return;
    };
    thread::spawn(move || {
        let res = Store::open_readonly(&db_path)
            .map_err(|e| e.to_string())
            .and_then(|store| {
                find_duplicate_groups(&store, 200, 1, policy).map_err(|e| e.to_string())
            });
        let ptr = Box::into_raw(Box::new(res));
        PostMessageW(hwnd_raw as HWND, WM_DEDUP_SCAN_DONE, 0, ptr as LPARAM);
    });
}

unsafe fn populate_list_from_state() {
    DEDUP_STATE.with(|c| {
        let mut b = c.borrow_mut();
        let Some(st) = b.as_mut() else {
            return;
        };
        SendMessageW(st.list_view, LVM_DELETEALLITEMS, 0, 0);
        st.row_paths.clear();

        let en = st.en;
        SetWindowTextW(
            st.btn_newest,
            to_wide(match (st.policy, en) {
                (KeepPolicy::Newest, false) => "保留建议：最新修改 (当前)",
                (KeepPolicy::ShortestCleanPath, false) => "保留建议：最新修改",
                (KeepPolicy::Newest, true) => "Keep Newest (Active)",
                (KeepPolicy::ShortestCleanPath, true) => "Keep Newest",
            })
            .as_ptr(),
        );
        SetWindowTextW(
            st.btn_shortest,
            to_wide(match (st.policy, en) {
                (KeepPolicy::ShortestCleanPath, false) => "保留建议：路径最短 (当前)",
                (KeepPolicy::Newest, false) => "保留建议：路径最短",
                (KeepPolicy::ShortestCleanPath, true) => "Keep Shortest Path (Active)",
                (KeepPolicy::Newest, true) => "Keep Shortest Path",
            })
            .as_ptr(),
        );

        let summary = if st.report.groups.is_empty() {
            if en {
                format!(
                    "No byte-identical duplicate files found ({} candidates verified).",
                    st.report.scanned_candidates
                )
            } else {
                format!(
                    "未发现内容完全一致的重复文件（已核验 {} 份同大小候选）。",
                    st.report.scanned_candidates
                )
            }
        } else if en {
            format!(
                "Found {} duplicate groups · {} redundant copies · {} reclaimable (Recycle Bin safe)",
                st.report.groups.len(),
                st.report.total_redundant_files,
                format_bytes_human(st.report.total_reclaimable_bytes)
            )
        } else {
            format!(
                "共发现 {} 组重复文件 · {} 份冗余副本 · 预计可释放 {}（仅移至回收站，可恢复）",
                st.report.groups.len(),
                st.report.total_redundant_files,
                format_bytes_human(st.report.total_reclaimable_bytes)
            )
        };
        SetWindowTextW(st.lbl_summary, to_wide(&summary).as_ptr());
        EnableWindow(
            st.btn_recycle,
            if !st.scanning && !st.recycling && st.report.total_redundant_files > 0 {
                1
            } else {
                0
            },
        );

        let mut row_idx: i32 = 0;
        for (g_idx, grp) in st.report.groups.iter().enumerate() {
            let group_label = format!("#{}", g_idx + 1);
            let size_label = format_bytes_human(grp.size);
            for entry in &grp.entries {
                let status_label = if entry.is_recommended_keep {
                    if en {
                        "[Keep]"
                    } else {
                        "[建议保留]"
                    }
                } else if en {
                    "[Recycle]"
                } else {
                    "[待移回收站]"
                };
                let fname = Path::new(&entry.path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&entry.path);
                let mtime_label = format_mtime_short(entry.mtime);

                let mut col0 = to_wide(&group_label);
                let mut item: LVITEMW = zeroed();
                item.mask = LVIF_TEXT;
                item.iItem = row_idx;
                item.iSubItem = 0;
                item.pszText = col0.as_mut_ptr();
                let inserted = SendMessageW(
                    st.list_view,
                    LVM_INSERTITEMW,
                    0,
                    &item as *const LVITEMW as isize,
                ) as i32;

                let set_sub = |sub: i32, text: &str| {
                    let mut w = to_wide(text);
                    let mut sub_item: LVITEMW = zeroed();
                    sub_item.iSubItem = sub;
                    sub_item.pszText = w.as_mut_ptr();
                    SendMessageW(
                        st.list_view,
                        LVM_SETITEMTEXTW,
                        inserted as usize,
                        &sub_item as *const LVITEMW as isize,
                    );
                };
                set_sub(1, status_label);
                set_sub(2, fname);
                set_sub(3, &size_label);
                set_sub(4, &mtime_label);
                set_sub(5, &entry.path);

                st.row_paths.push(entry.path.clone());
                row_idx += 1;
            }
        }
    });
}

unsafe fn confirm_and_recycle(hwnd: HWND) {
    let info = DEDUP_STATE.with(|c| {
        let b = c.borrow();
        let st = b.as_ref()?;
        if st.scanning || st.recycling || st.report.total_redundant_files == 0 {
            return None;
        }
        let targets = collect_redundant_paths(&st.report);
        if targets.is_empty() {
            return None;
        }
        Some((
            st.en,
            st.db_path.clone(),
            targets,
            st.report.groups.len(),
            st.report.total_reclaimable_bytes,
        ))
    });
    let Some((en, db_path, targets, group_cnt, reclaim_bytes)) = info else {
        return;
    };

    let size_str = format_bytes_human(reclaim_bytes);
    let msg = if en {
        format!(
            "Move {} redundant duplicate files across {} groups ({size_str}) to the Windows Recycle Bin?\n\n\
             • Every recommended [Keep] original remains untouched.\n\
             • Files are moved to Recycle Bin (never permanently deleted) and can be restored anytime.",
            targets.len(),
            group_cnt
        )
    } else {
        format!(
            "确认将 {} 组重复文件中的 {} 份冗余副本（共 {size_str}）移至 Windows 回收站吗？\n\n\
             • 每组标记为「[建议保留]」的主文件将保持原样不动；\n\
             • 冗余副本仅移入系统回收站（绝不直接永久删除），随时可从回收站恢复。",
            group_cnt,
            targets.len()
        )
    };
    let caption = if en {
        "Confirm Move to Recycle Bin"
    } else {
        "二次确认：移至系统回收站"
    };

    // Secondary confirmation with default button set to NO (`MB_DEFBUTTON2`) to prevent accidental clicks.
    let ans = MessageBoxW(
        hwnd,
        to_wide(&msg).as_ptr(),
        to_wide(caption).as_ptr(),
        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
    );
    if ans != IDYES {
        return;
    }

    DEDUP_STATE.with(|c| {
        if let Some(st) = c.borrow_mut().as_mut() {
            st.recycling = true;
            EnableWindow(st.btn_recycle, 0);
            EnableWindow(st.btn_rescan, 0);
            SetWindowTextW(
                st.lbl_summary,
                to_wide(if st.en {
                    "Moving redundant copies to Recycle Bin..."
                } else {
                    "正在安全移至回收站并同步清理索引..."
                })
                .as_ptr(),
            );
        }
    });

    let hwnd_raw = hwnd as usize;
    thread::spawn(move || {
        let outcome = move_paths_to_recycle_bin(&targets);
        let removed_db = if !outcome.moved.is_empty() {
            Store::open(&db_path)
                .ok()
                .and_then(|mut s| s.remove_indexed_paths(&outcome.moved).ok())
                .unwrap_or(0)
        } else {
            0
        };
        let ptr = Box::into_raw(Box::new((outcome, removed_db)));
        PostMessageW(hwnd_raw as HWND, WM_DEDUP_RECYCLE_DONE, 0, ptr as LPARAM);
    });
}

unsafe extern "system" fn dedup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SIZE => {
            layout_dedup_dlg(hwnd);
            0
        }
        WM_KEYDOWN => {
            if wparam == VK_ESCAPE as usize {
                DestroyWindow(hwnd);
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            match id {
                ID_BTN_NEWEST => {
                    DEDUP_STATE.with(|c| {
                        if let Some(st) = c.borrow_mut().as_mut() {
                            st.policy = KeepPolicy::Newest;
                            reapply_keep_policy(&mut st.report, st.policy);
                        }
                    });
                    populate_list_from_state();
                    0
                }
                ID_BTN_SHORTEST => {
                    DEDUP_STATE.with(|c| {
                        if let Some(st) = c.borrow_mut().as_mut() {
                            st.policy = KeepPolicy::ShortestCleanPath;
                            reapply_keep_policy(&mut st.report, st.policy);
                        }
                    });
                    populate_list_from_state();
                    0
                }
                ID_BTN_RESCAN => {
                    start_background_scan();
                    0
                }
                ID_BTN_RECYCLE => {
                    confirm_and_recycle(hwnd);
                    0
                }
                ID_BTN_CLOSE => {
                    DestroyWindow(hwnd);
                    0
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
        WM_NOTIFY => {
            if lparam != 0 {
                let hdr = &*(lparam as *const NmHdr);
                if hdr.id_from == ID_LIST_GROUPS && hdr.code == NM_DBLCLK_CODE {
                    let act = &*(lparam as *const NmItemActivate);
                    let target = DEDUP_STATE.with(|c| {
                        c.borrow()
                            .as_ref()
                            .and_then(|st| st.row_paths.get(act.i_item as usize).cloned())
                    });
                    if let Some(p) = target {
                        let arg = format!("/select,\"{p}\"");
                        ShellExecuteW(
                            hwnd,
                            to_wide("open").as_ptr(),
                            to_wide("explorer.exe").as_ptr(),
                            to_wide(&arg).as_ptr(),
                            null(),
                            SW_SHOWNORMAL,
                        );
                    }
                    return 0;
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DEDUP_SCAN_DONE => {
            if lparam != 0 {
                let boxed = Box::from_raw(lparam as *mut Result<DuplicateScanReport, String>);
                let err_msg = DEDUP_STATE.with(|c| {
                    let mut b = c.borrow_mut();
                    let st = b.as_mut()?;
                    st.scanning = false;
                    EnableWindow(st.btn_rescan, 1);
                    match *boxed {
                        Ok(rep) => {
                            st.report = rep;
                            None
                        }
                        Err(err) => Some((st.en, err)),
                    }
                });
                if let Some((en, err)) = err_msg {
                    let title = if en {
                        "Duplicate Scan Failed"
                    } else {
                        "重复文件扫描失败"
                    };
                    MessageBoxW(
                        hwnd,
                        to_wide(&err).as_ptr(),
                        to_wide(title).as_ptr(),
                        MB_OK | MB_ICONWARNING,
                    );
                } else {
                    populate_list_from_state();
                }
            }
            0
        }
        WM_DEDUP_RECYCLE_DONE => {
            if lparam != 0 {
                let boxed = Box::from_raw(lparam as *mut (RecycleOutcome, usize));
                let (outcome, removed_db) = *boxed;
                let en = DEDUP_STATE.with(|c| {
                    let mut b = c.borrow_mut();
                    if let Some(st) = b.as_mut() {
                        st.recycling = false;
                        EnableWindow(st.btn_rescan, 1);
                        st.en
                    } else {
                        false
                    }
                });
                let msg = if en {
                    format!(
                        "Moved {} redundant files to Recycle Bin (index updated: {removed_db}, skipped: {}, failed: {}).",
                        outcome.moved.len(),
                        outcome.skipped.len(),
                        outcome.failed.len()
                    )
                } else {
                    format!(
                        "已安全移至回收站：{} 份文件（索引同步更新：{removed_db} 份，跳过：{} 份，失败：{} 份）。",
                        outcome.moved.len(),
                        outcome.skipped.len(),
                        outcome.failed.len()
                    )
                };
                let title = if en {
                    "Recycle Complete"
                } else {
                    "回收站治理完成"
                };
                MessageBoxW(
                    hwnd,
                    to_wide(&msg).as_ptr(),
                    to_wide(title).as_ptr(),
                    MB_OK | MB_ICONINFORMATION,
                );
                start_background_scan();
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            DEDUP_STATE.with(|c| {
                if let Some(st) = c.borrow_mut().take() {
                    if !st.font_ui.is_null() {
                        DeleteObject(st.font_ui);
                    }
                    if !st.font_bold.is_null() {
                        DeleteObject(st.font_bold);
                    }
                }
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
