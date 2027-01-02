//! Event-driven filesystem watcher with debounced batching and reconciliation.
//!
//! On Windows, uses a native zero-spin I/O Completion Port (`CreateIoCompletionPort` +
//! `ReadDirectoryChangesW`) listener that strictly drops broken/disconnected directory handles
//! and skips noisy metadata-only flags (`ATTRIBUTES`/`SECURITY`), eliminating the `notify 6.x`
//! `handle_event` APC spin-loop bug. On Unix/macOS, delegates to `notify::RecommendedWatcher`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::errkind::{AppError, ErrorKind};
use crate::index::{ScanStats, Store};

/// Default file-count threshold above which background periodic/wake full-disk reconciles
/// are skipped in favor of real-time incremental events and explicit user-triggered scans.
pub const DEFAULT_RECONCILE_MAX_FILES: usize = 25_000;

/// Maximum buffered paths per debounce cycle before backpressure caps growth.
const MAX_PENDING_WATCH_PATHS: usize = 10_000;

/// Raw events per second above which the flusher applies brief backpressure to avoid CPU burn.
const STORM_EVENTS_PER_SEC: usize = 5_000;

/// Configuration for debounced file watching and periodic reconciliation.
#[derive(Debug, Clone)]
pub struct WatchConfig {
    /// Quiet window used to coalesce bursts of edits before flushing to SQLite.
    pub debounce: Duration,
    /// Interval between background reconciliations (`None` disables timer).
    pub reconcile_interval: Option<Duration>,
    /// Skip background periodic reconciles when tracked files exceed this count.
    pub reconcile_max_files: usize,
    /// Skip background periodic reconciles when any root is a full drive root (e.g. `C:\`, `D:\`).
    pub skip_drive_root_reconcile: bool,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            debounce: Duration::from_millis(350),
            reconcile_interval: Some(Duration::from_secs(7_200)),
            reconcile_max_files: DEFAULT_RECONCILE_MAX_FILES,
            skip_drive_root_reconcile: true,
        }
    }
}

/// Returns `true` if background full-index reconciliation (periodic timer or wake-from-sleep)
/// should be skipped to prevent multi-minute CPU spikes on full-drive or large indexes.
pub fn should_skip_background_full_reconcile(
    roots: &[PathBuf],
    tracked_files: usize,
    config: &WatchConfig,
) -> bool {
    if roots.is_empty() {
        return true;
    }
    if config.skip_drive_root_reconcile && roots.iter().any(|r| is_drive_root(r)) {
        return true;
    }
    tracked_files > config.reconcile_max_files
}

/// Active background watcher that applies debounced incremental updates to a shared [`Store`].
pub struct WatchHandle {
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    backend: Option<WatcherBackend>,
    worker: Option<JoinHandle<()>>,
}

impl WatchHandle {
    /// Starts watching all configured roots in `store` and spawns the debounced flush worker.
    pub fn start(store: Arc<Mutex<Store>>, config: WatchConfig) -> Result<Self, AppError> {
        let (roots, scan_cfg, inherited_worker) = {
            let mut guard = store.lock().map_err(|_| {
                AppError::new(ErrorKind::Internal, "store mutex poisoned before watch")
            })?;
            let roots = guard.roots()?;
            let cfg = guard.scan_config_mut().clone();
            let worker = guard.worker_exe().map(|p| p.to_path_buf());
            (roots, cfg, worker)
        };

        let mut watch_targets: Vec<(PathBuf, bool, bool)> = Vec::new();
        for root in &roots {
            let targets = crate::disks::expand_safe_watch_targets(root, &scan_cfg);
            let is_expanded = targets.len() > 1;
            for (target_path, recursive) in targets {
                watch_targets.push((target_path, recursive, is_expanded));
            }
        }

        let (tx, rx) = mpsc::channel::<PathBuf>();
        let backend = WatcherBackend::start(&watch_targets, tx)?;

        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let paused_bg = Arc::clone(&paused);

        let worker = thread::Builder::new()
            .name("wispseek-watch-flusher".to_string())
            .spawn(move || {
                watch_loop(store, rx, stop_bg, paused_bg, config, inherited_worker);
            })
            .map_err(|err| {
                AppError::with_source(ErrorKind::Internal, "spawn watcher worker thread", err)
            })?;

        Ok(Self {
            stop,
            paused,
            backend: Some(backend),
            worker: Some(worker),
        })
    }

    /// Pauses incremental index writes while continuing to buffer changed paths.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
    }

    /// Resumes incremental index writes.
    pub fn resume(&self) {
        self.paused.store(false, Ordering::Relaxed);
    }

    /// Reports whether incremental indexing is currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Stops the background watcher thread cleanly (blocking until it exits).
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(backend) = self.backend.take() {
            backend.stop();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }

    /// Signals the background watcher thread to exit without blocking the caller (ideal for UI threads).
    pub fn stop_async(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let backend = self.backend.take();
        let worker = self.worker.take();
        if backend.is_some() || worker.is_some() {
            let _ = thread::spawn(move || {
                if let Some(b) = backend {
                    b.stop();
                }
                if let Some(handle) = worker {
                    let _ = handle.join();
                }
            });
        }
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(backend) = self.backend.take() {
            backend.stop();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

// =============================================================================
// Platform watcher backend
// =============================================================================

#[cfg(windows)]
mod platform_backend {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_NOTIFY_ENUM_DIR, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED,
        FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, INFINITE, THREAD_MODE_BACKGROUND_BEGIN,
        THREAD_MODE_BACKGROUND_END,
    };
    use windows_sys::Win32::System::IO::{
        CancelIoEx, CreateIoCompletionPort, GetQueuedCompletionStatus, PostQueuedCompletionStatus,
        OVERLAPPED,
    };

    /// Completion key reserved for shutdown wakeup.
    const STOP_KEY: usize = 0;

    /// 64 KiB 4-byte-aligned buffer (safe upper limit for both NTFS and SMB).
    const BUF_U32_LEN: usize = 16_384;

    /// Consecutive overflow / zero-byte completions before dropping a noisy watch handle.
    const MAX_CONSECUTIVE_OVERFLOWS: u32 = 8;

    /// Only subscribe to real content/name mutations (skip noisy ATTRIBUTES/SECURITY/CREATION
    /// updates fired constantly by Windows Defender, Search Indexer, and Explorer thumbnails).
    const WATCH_NOTIFY_FLAGS: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE;

    struct WatchSlot {
        overlapped: OVERLAPPED,
        buffer: Vec<u32>,
        handle: HANDLE,
        dir: PathBuf,
        recursive: bool,
        pending: bool,
        consecutive_overflows: u32,
    }

    // SAFETY: `WatchSlot` is created on the setup thread and moved exclusively to the single IOCP
    // worker thread before any I/O is armed; no concurrent access ever occurs.
    unsafe impl Send for WatchSlot {}

    /// Native Windows IOCP directory watcher with strict error-code termination (zero spin).
    pub(super) struct WatcherBackend {
        iocp_raw: usize,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl WatcherBackend {
        pub(super) fn start(
            targets: &[(PathBuf, bool, bool)],
            tx: mpsc::Sender<PathBuf>,
        ) -> Result<Self, AppError> {
            let iocp = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, null_mut(), 0, 1) };
            if iocp.is_null() {
                return Err(AppError::new(
                    ErrorKind::Io,
                    format!("create I/O completion port failed (win32 err {})", unsafe {
                        GetLastError()
                    }),
                ));
            }

            let mut slots: HashMap<usize, Box<WatchSlot>> = HashMap::new();
            let mut next_key: usize = 1;

            for (target_path, recursive, is_expanded) in targets {
                match open_dir_watch_handle(target_path) {
                    Ok(handle) => {
                        let key = next_key;
                        next_key += 1;
                        let assoc = unsafe { CreateIoCompletionPort(handle, iocp, key, 0) };
                        if assoc.is_null() {
                            let err = unsafe { GetLastError() };
                            unsafe {
                                CloseHandle(handle);
                            }
                            if !*is_expanded {
                                cleanup_slots_unarmed(&mut slots);
                                unsafe {
                                    CloseHandle(iocp);
                                }
                                return Err(AppError::new(
                                    ErrorKind::Io,
                                    format!(
                                        "associate watch handle {} with IOCP failed (win32 err {err})",
                                        target_path.display()
                                    ),
                                ));
                            }
                            continue;
                        }
                        slots.insert(
                            key,
                            Box::new(WatchSlot {
                                overlapped: unsafe { zeroed() },
                                buffer: vec![0u32; BUF_U32_LEN],
                                handle,
                                dir: target_path.clone(),
                                recursive: *recursive,
                                pending: false,
                                consecutive_overflows: 0,
                            }),
                        );
                    }
                    Err(err_code) => {
                        if !*is_expanded {
                            cleanup_slots_unarmed(&mut slots);
                            unsafe {
                                CloseHandle(iocp);
                            }
                            return Err(AppError::new(
                                ErrorKind::Io,
                                format!(
                                    "watch root {} failed (win32 err {err_code})",
                                    target_path.display()
                                ),
                            ));
                        }
                    }
                }
            }

            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let iocp_raw = iocp as usize;
            let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);

            let thread = thread::Builder::new()
                .name("wispseek-win-iocp".to_string())
                .spawn(move || {
                    iocp_watch_loop(iocp_raw as HANDLE, slots, tx, stop_bg, ready_tx);
                })
                .map_err(|err| {
                    unsafe {
                        CloseHandle(iocp);
                    }
                    AppError::with_source(ErrorKind::Internal, "spawn Windows IOCP watcher", err)
                })?;

            // Wait until initial ReadDirectoryChangesW IRPs are armed in the kernel so
            // immediately following filesystem mutations can never race watcher startup.
            let _ = ready_rx.recv();

            Ok(Self {
                iocp_raw,
                stop,
                thread: Some(thread),
            })
        }

        pub(super) fn stop(mut self) {
            self.stop_inner();
        }

        fn stop_inner(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if self.iocp_raw != 0 {
                unsafe {
                    let _ = PostQueuedCompletionStatus(
                        self.iocp_raw as HANDLE,
                        0,
                        STOP_KEY,
                        null_mut(),
                    );
                }
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
            if self.iocp_raw != 0 {
                unsafe {
                    CloseHandle(self.iocp_raw as HANDLE);
                }
                self.iocp_raw = 0;
            }
        }
    }

    impl Drop for WatcherBackend {
        fn drop(&mut self) {
            self.stop_inner();
        }
    }

    fn open_dir_watch_handle(path: &Path) -> Result<HANDLE, u32> {
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            Err(unsafe { GetLastError() })
        } else {
            Ok(handle)
        }
    }

    fn cleanup_slots_unarmed(slots: &mut HashMap<usize, Box<WatchSlot>>) {
        for (_, slot) in slots.drain() {
            unsafe {
                CloseHandle(slot.handle);
            }
        }
    }

    fn close_and_remove_slot(slots: &mut HashMap<usize, Box<WatchSlot>>, key: usize) {
        if let Some(slot) = slots.remove(&key) {
            unsafe {
                CloseHandle(slot.handle);
            }
        }
    }

    fn arm_read(slot: &mut WatchSlot) -> bool {
        slot.overlapped = unsafe { zeroed() };
        let byte_len = (slot.buffer.len() * size_of::<u32>()) as u32;
        let ret = unsafe {
            ReadDirectoryChangesW(
                slot.handle,
                slot.buffer.as_mut_ptr().cast(),
                byte_len,
                if slot.recursive { 1 } else { 0 },
                WATCH_NOTIFY_FLAGS,
                null_mut(),
                &mut slot.overlapped,
                None,
            )
        };
        if ret != 0 {
            slot.pending = true;
            true
        } else {
            slot.pending = false;
            false
        }
    }

    fn begin_cancel_all(slots: &mut HashMap<usize, Box<WatchSlot>>) {
        let keys: Vec<usize> = slots.keys().copied().collect();
        for key in keys {
            let remove_now = if let Some(slot) = slots.get(&key) {
                if slot.pending {
                    let cancelled = unsafe { CancelIoEx(slot.handle, null()) };
                    cancelled == 0
                } else {
                    true
                }
            } else {
                false
            };
            if remove_now {
                close_and_remove_slot(slots, key);
            }
        }
    }

    fn emit_notify_records(
        slot: &WatchSlot,
        bytes_transferred: usize,
        tx: &mpsc::Sender<PathBuf>,
    ) -> bool {
        let buf_bytes = unsafe {
            std::slice::from_raw_parts(
                slot.buffer.as_ptr().cast::<u8>(),
                slot.buffer.len() * size_of::<u32>(),
            )
        };
        let limit = bytes_transferred.min(buf_bytes.len());
        let header_size = size_of::<FILE_NOTIFY_INFORMATION>();
        let mut offset = 0usize;

        while offset + header_size <= limit {
            // SAFETY: `slot.buffer` is 4-byte aligned (`Vec<u32>`) and Windows guarantees
            // `NextEntryOffset` is a multiple of 4; we verify alignment and bounds defensively.
            if !offset.is_multiple_of(4) {
                break;
            }
            let entry = unsafe {
                &*(buf_bytes
                    .as_ptr()
                    .add(offset)
                    .cast::<FILE_NOTIFY_INFORMATION>())
            };
            let action = entry.Action;
            let name_bytes = entry.FileNameLength as usize;
            let next_offset = entry.NextEntryOffset as usize;
            let name_offset = offset + 12; // offsetof(FILE_NOTIFY_INFORMATION, FileName)

            if name_bytes > 0 && name_bytes.is_multiple_of(2) && name_offset + name_bytes <= limit {
                let is_relevant = matches!(
                    action,
                    FILE_ACTION_ADDED
                        | FILE_ACTION_REMOVED
                        | FILE_ACTION_MODIFIED
                        | FILE_ACTION_RENAMED_OLD_NAME
                        | FILE_ACTION_RENAMED_NEW_NAME
                );
                if is_relevant {
                    let u16_len = name_bytes / 2;
                    let wide_slice = unsafe {
                        std::slice::from_raw_parts(
                            buf_bytes.as_ptr().add(name_offset).cast::<u16>(),
                            u16_len,
                        )
                    };
                    let rel = OsString::from_wide(wide_slice);
                    let full = slot.dir.join(rel);
                    if !is_transient_temp_path(&full) && tx.send(full).is_err() {
                        return false;
                    }
                }
            }

            if next_offset == 0 {
                break;
            }
            let Some(next) = offset.checked_add(next_offset) else {
                break;
            };
            if next <= offset || next >= limit {
                break;
            }
            offset = next;
        }
        true
    }

    fn iocp_watch_loop(
        iocp: HANDLE,
        mut slots: HashMap<usize, Box<WatchSlot>>,
        tx: mpsc::Sender<PathBuf>,
        stop: Arc<AtomicBool>,
        ready_tx: mpsc::SyncSender<()>,
    ) {
        // Arm initial async reads at normal priority BEFORE signalling readiness and
        // lowering to background priority, preventing startup races on busy hosts.
        let initial_keys: Vec<usize> = slots.keys().copied().collect();
        for key in initial_keys {
            let ok = slots.get_mut(&key).is_some_and(|s| arm_read(s));
            if !ok {
                close_and_remove_slot(&mut slots, key);
            }
        }
        let _ = ready_tx.send(());

        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
        }

        let mut shutting_down = stop.load(Ordering::Relaxed);
        if shutting_down {
            begin_cancel_all(&mut slots);
        }

        while !shutting_down || !slots.is_empty() {
            let mut bytes_transferred: u32 = 0;
            let mut key: usize = 0;
            let mut ov_ptr: *mut OVERLAPPED = null_mut();
            let timeout = if shutting_down { 1_500 } else { INFINITE };

            let ok = unsafe {
                GetQueuedCompletionStatus(
                    iocp,
                    &mut bytes_transferred,
                    &mut key,
                    &mut ov_ptr,
                    timeout,
                )
            };

            if key == STOP_KEY && ov_ptr.is_null() {
                if !shutting_down {
                    shutting_down = true;
                    begin_cancel_all(&mut slots);
                    continue;
                }
                if ok == 0 {
                    // Safety valve: if a hung filesystem driver never completes a cancelled IRP
                    // within 1.5s, close its handle and leak the boxed OVERLAPPED so the kernel
                    // can never write into freed memory.
                    for (_, slot) in slots.drain() {
                        unsafe {
                            CloseHandle(slot.handle);
                        }
                        if slot.pending {
                            std::mem::forget(slot);
                        }
                    }
                    break;
                }
                continue;
            }

            if key == STOP_KEY {
                continue;
            }

            if let Some(slot) = slots.get_mut(&key) {
                slot.pending = false;
            } else {
                continue;
            }

            if shutting_down || stop.load(Ordering::Relaxed) {
                if !shutting_down {
                    shutting_down = true;
                    close_and_remove_slot(&mut slots, key);
                    begin_cancel_all(&mut slots);
                } else {
                    close_and_remove_slot(&mut slots, key);
                }
                continue;
            }

            if ok == 0 {
                let err = unsafe { GetLastError() };
                if err == ERROR_NOTIFY_ENUM_DIR {
                    // Kernel notification buffer overflow: back off briefly, but never spin forever.
                    let should_rearm = if let Some(slot) = slots.get_mut(&key) {
                        slot.consecutive_overflows += 1;
                        slot.consecutive_overflows <= MAX_CONSECUTIVE_OVERFLOWS && slot.dir.is_dir()
                    } else {
                        false
                    };
                    if should_rearm {
                        thread::sleep(Duration::from_millis(150));
                        let armed = slots.get_mut(&key).is_some_and(|s| arm_read(s));
                        if !armed {
                            close_and_remove_slot(&mut slots, key);
                        }
                    } else {
                        close_and_remove_slot(&mut slots, key);
                    }
                } else {
                    // Any other completion error (ERROR_ACCESS_DENIED, ERROR_NETNAME_DELETED,
                    // ERROR_INVALID_HANDLE, ERROR_OPERATION_ABORTED, USB/KVM disconnect, etc.):
                    // drop the broken watch handle immediately so it can NEVER spin.
                    close_and_remove_slot(&mut slots, key);
                }
                continue;
            }

            if bytes_transferred == 0 {
                // Zero-byte completion indicates either buffer overflow or a deleted/unmounted
                // watched directory. Drop immediately if directory is gone; otherwise bound retries.
                let should_rearm = if let Some(slot) = slots.get_mut(&key) {
                    if !slot.dir.is_dir() {
                        false
                    } else {
                        slot.consecutive_overflows += 1;
                        slot.consecutive_overflows <= MAX_CONSECUTIVE_OVERFLOWS
                    }
                } else {
                    false
                };
                if should_rearm {
                    thread::sleep(Duration::from_millis(150));
                    let armed = slots.get_mut(&key).is_some_and(|s| arm_read(s));
                    if !armed {
                        close_and_remove_slot(&mut slots, key);
                    }
                } else {
                    close_and_remove_slot(&mut slots, key);
                }
                continue;
            }

            let consumer_alive = if let Some(slot) = slots.get_mut(&key) {
                slot.consecutive_overflows = 0;
                emit_notify_records(slot, bytes_transferred as usize, &tx)
            } else {
                true
            };

            if !consumer_alive {
                shutting_down = true;
                close_and_remove_slot(&mut slots, key);
                begin_cancel_all(&mut slots);
                continue;
            }

            let armed = slots.get_mut(&key).is_some_and(|s| arm_read(s));
            if !armed {
                close_and_remove_slot(&mut slots, key);
            }
        }

        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END);
        }
    }
}

#[cfg(not(windows))]
mod platform_backend {
    use super::*;
    use notify::{
        Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    };

    pub(super) struct WatcherBackend {
        _watcher: RecommendedWatcher,
    }

    impl WatcherBackend {
        pub(super) fn start(
            targets: &[(PathBuf, bool, bool)],
            tx: mpsc::Sender<PathBuf>,
        ) -> Result<Self, AppError> {
            let mut watcher = RecommendedWatcher::new(
                move |res: notify::Result<Event>| {
                    if let Ok(event) = res {
                        if !matches!(event.kind, EventKind::Access(_)) {
                            for path in event.paths {
                                if !is_transient_temp_path(&path) {
                                    let _ = tx.send(path);
                                }
                            }
                        }
                    }
                },
                NotifyConfig::default(),
            )
            .map_err(|err| {
                AppError::with_source(ErrorKind::Io, "create filesystem watcher", err)
            })?;

            for (target_path, recursive, is_expanded) in targets {
                let mode = if *recursive {
                    RecursiveMode::Recursive
                } else {
                    RecursiveMode::NonRecursive
                };
                if let Err(err) = watcher.watch(target_path, mode) {
                    if !*is_expanded {
                        return Err(AppError::with_source(
                            ErrorKind::Io,
                            format!("watch root {}", target_path.display()),
                            err,
                        ));
                    }
                }
            }

            Ok(Self { _watcher: watcher })
        }

        pub(super) fn stop(self) {
            drop(self);
        }
    }
}

use platform_backend::WatcherBackend;

fn worker_exe_for_watcher() -> Option<PathBuf> {
    let exe = crate::subproc::current_worker_executable()?;
    let sibling = exe.with_file_name("wispseek.exe");
    if sibling.exists() {
        Some(sibling)
    } else {
        Some(exe)
    }
}

/// Returns `true` for transient Office/WPS lock files and browser partial-download files
/// created during atomic saves that would otherwise churn SQLite needlessly.
fn is_transient_temp_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("~$") || lower.starts_with("~wrl") || lower.starts_with(".~lock.") {
        return true;
    }
    matches!(
        Path::new(&lower).extension().and_then(|e| e.to_str()),
        Some("tmp" | "crdownload" | "part" | "partial" | "download")
    )
}

fn retry_backoff(attempt: u8) -> Duration {
    match attempt {
        0 => Duration::from_millis(500),
        1 => Duration::from_millis(1_100),
        _ => Duration::from_millis(2_000),
    }
}

const MAX_WATCH_RETRIES: u8 = 3;

fn watch_loop(
    store: Arc<Mutex<Store>>,
    rx: mpsc::Receiver<PathBuf>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    config: WatchConfig,
    inherited_worker: Option<PathBuf>,
) {
    #[cfg(windows)]
    unsafe {
        let _ = windows_sys::Win32::System::Threading::SetThreadPriority(
            windows_sys::Win32::System::Threading::GetCurrentThread(),
            windows_sys::Win32::System::Threading::THREAD_MODE_BACKGROUND_BEGIN,
        );
    }

    let mut pending: HashSet<PathBuf> = HashSet::new();
    // Bounded delayed retry map for transient Office/WPS sharing locks & SQLITE_BUSY contention.
    let mut retry_queue: HashMap<PathBuf, (u8, Instant)> = HashMap::new();
    let mut first_event_at: Option<Instant> = None;
    let mut last_event_at: Option<Instant> = None;
    let mut last_reconcile = Instant::now();
    let mut storm_window_start = Instant::now();
    let mut storm_window_events = 0usize;
    // Cap coalescing latency so continuous writes (e.g. an active log file) cannot starve flushing.
    let max_coalesce = config
        .debounce
        .saturating_mul(6)
        .max(Duration::from_secs(2));

    // Open a dedicated SQLite WAL writer connection for on-disk databases so watcher writes
    // and periodic reconciles NEVER block the GUI/API reader store mutex!
    let db_path = store
        .lock()
        .ok()
        .map(|g| g.db_path().to_string())
        .unwrap_or_default();
    let eff_worker = inherited_worker.or_else(worker_exe_for_watcher);
    let mut bg_store = if !db_path.is_empty() && db_path != ":memory:" {
        Store::open(&db_path).ok().map(|mut s| {
            if let Some(ref w) = eff_worker {
                s.set_worker_exe(w.clone());
            }
            s.set_cache_size_kb(1024);
            s.shrink_memory();
            s
        })
    } else {
        None
    };

    while !stop.load(Ordering::Relaxed) {
        let is_paused = paused.load(Ordering::Relaxed);
        let next_retry_wait = if !retry_queue.is_empty() && !is_paused {
            let now = Instant::now();
            retry_queue
                .values()
                .map(|(_, due)| due.saturating_duration_since(now))
                .min()
        } else {
            None
        };
        let wait_timeout = if !pending.is_empty() && !is_paused {
            let rem_debounce = last_event_at
                .map(|t| config.debounce.saturating_sub(t.elapsed()))
                .unwrap_or(Duration::ZERO);
            let rem_max = first_event_at
                .map(|t| max_coalesce.saturating_sub(t.elapsed()))
                .unwrap_or(Duration::ZERO);
            rem_debounce.min(rem_max).min(Duration::from_millis(200))
        } else if let Some(rw) = next_retry_wait {
            rw.min(Duration::from_millis(250))
        } else if !pending.is_empty() && is_paused {
            Duration::from_millis(500)
        } else if let Some(interval) = config.reconcile_interval {
            interval
                .saturating_sub(last_reconcile.elapsed())
                .min(Duration::from_secs(30))
        } else {
            // Truly idle: park in kernel wait until an event arrives or the channel closes on stop().
            Duration::from_secs(30)
        };

        match rx.recv_timeout(wait_timeout) {
            Ok(path) => {
                if storm_window_start.elapsed() >= Duration::from_secs(1) {
                    storm_window_start = Instant::now();
                    storm_window_events = 0;
                }
                storm_window_events += 1;
                if storm_window_events > STORM_EVENTS_PER_SEC {
                    // Circuit-breaker: briefly yield during pathological event storms.
                    thread::sleep(Duration::from_millis(150));
                    storm_window_start = Instant::now();
                    storm_window_events = 0;
                    continue;
                }
                if !is_transient_temp_path(&path) && pending.len() < MAX_PENDING_WATCH_PATHS {
                    retry_queue.remove(&path);
                    pending.insert(path);
                    let now = Instant::now();
                    if first_event_at.is_none() {
                        first_event_at = Some(now);
                    }
                    last_event_at = Some(now);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        if paused.load(Ordering::Relaxed) {
            continue;
        }

        // Promote any due retries into the batch immediately.
        let mut due_retries: Vec<(PathBuf, u8)> = Vec::new();
        if !retry_queue.is_empty() {
            let now = Instant::now();
            let ready_keys: Vec<PathBuf> = retry_queue
                .iter()
                .filter_map(|(p, (_, due))| if *due <= now { Some(p.clone()) } else { None })
                .collect();
            for p in ready_keys {
                if let Some((attempt, _)) = retry_queue.remove(&p) {
                    due_retries.push((p, attempt));
                }
            }
        }

        let debounce_elapsed = last_event_at
            .map(|t| t.elapsed() >= config.debounce)
            .unwrap_or(false);
        let max_wait_elapsed = first_event_at
            .map(|t| t.elapsed() >= max_coalesce)
            .unwrap_or(false);

        if (!pending.is_empty() && (debounce_elapsed || max_wait_elapsed))
            || !due_retries.is_empty()
        {
            let mut batch: Vec<(PathBuf, u8)> = Vec::new();
            if !pending.is_empty() && (debounce_elapsed || max_wait_elapsed) {
                for p in pending.drain() {
                    batch.push((p, 0));
                }
                first_event_at = None;
                last_event_at = None;
            }
            batch.extend(due_retries);

            let paths_only: Vec<PathBuf> = batch.iter().map(|(p, _)| p.clone()).collect();
            let attempt_map: HashMap<PathBuf, u8> = batch.into_iter().collect();

            let failed_paths = if let Some(ref mut s) = bg_store {
                let res = apply_changed_paths_tracking_failures(s, &paths_only);
                s.shrink_memory();
                res
            } else if let Ok(mut guard) = store.lock() {
                apply_changed_paths_tracking_failures(&mut guard, &paths_only)
            } else {
                paths_only
            };

            let now = Instant::now();
            for fp in failed_paths {
                let prev_attempt = attempt_map.get(&fp).copied().unwrap_or(0);
                if prev_attempt < MAX_WATCH_RETRIES && retry_queue.len() < 1_000 {
                    retry_queue.insert(fp, (prev_attempt + 1, now + retry_backoff(prev_attempt)));
                }
            }
        }

        if let Some(interval) = config.reconcile_interval {
            if last_reconcile.elapsed() >= interval {
                let (roots, tracked_files) = if let Some(ref s) = bg_store {
                    let roots = s.roots().unwrap_or_default();
                    let tracked = s.status().map(|st| st.indexed + st.skipped).unwrap_or(0);
                    (roots, tracked)
                } else if let Ok(guard) = store.lock() {
                    let roots = guard.roots().unwrap_or_default();
                    let tracked = guard
                        .status()
                        .map(|st| st.indexed + st.skipped)
                        .unwrap_or(0);
                    (roots, tracked)
                } else {
                    (Vec::new(), 0)
                };

                if !should_skip_background_full_reconcile(&roots, tracked_files, &config) {
                    if let Some(ref mut s) = bg_store {
                        let _ = s.scan_with_control(true, Some(&stop), None);
                        s.shrink_memory();
                    } else if let Ok(mut guard) = store.lock() {
                        let _ = guard.scan_with_control(true, Some(&stop), None);
                    }
                }
                // Reset timer AFTER scan finishes so slow scans never chain back-to-back.
                last_reconcile = Instant::now();
            }
        }
    }

    #[cfg(windows)]
    unsafe {
        let _ = windows_sys::Win32::System::Threading::SetThreadPriority(
            windows_sys::Win32::System::Threading::GetCurrentThread(),
            windows_sys::Win32::System::Threading::THREAD_MODE_BACKGROUND_END,
        );
    }
}

/// Returns `true` if `path` is a Windows drive root (e.g. `C:\`, `D:`, `\\?\D:\`).
pub fn is_drive_root(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let t = raw.trim().trim_start_matches(r"\\?\");
    let b = t.as_bytes();
    (b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        || (b.len() == 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && (b[2] == b'\\' || b[2] == b'/'))
}

/// Applies a deduplicated batch of changed/deleted filesystem paths to `store`.
///
/// Processes existing files & directory subtrees **before** vanished paths so moved or renamed
/// files/folders can relocate their existing `file_id`, `docs`, and `doc_vectors` in place
/// with zero re-extraction instead of being deleted and re-parsed.
pub fn apply_changed_paths(store: &mut Store, paths: &[PathBuf]) -> Result<ScanStats, AppError> {
    let mut total = ScanStats::default();
    let mut existing_files: Vec<PathBuf> = Vec::new();
    let mut dir_subtrees: Vec<PathBuf> = Vec::new();
    let mut vanished_paths: Vec<PathBuf> = Vec::new();

    for path in paths {
        if is_transient_temp_path(path) || is_under_excluded_dir(path, store) {
            continue;
        }
        if path.is_dir() {
            dir_subtrees.push(path.clone());
        } else if path.exists() {
            existing_files.push(path.clone());
        } else {
            vanished_paths.push(path.clone());
        }
    }

    for path in &existing_files {
        let s = store.upsert_or_remove_path(path)?;
        total.seen += s.seen;
        total.indexed += s.indexed;
        total.updated += s.updated;
        total.skipped += s.skipped;
        total.removed += s.removed;
        total.errors += s.errors;
    }

    for dir in &dir_subtrees {
        let s = store.scan_directory_subtree(dir, 4_000)?;
        total.seen += s.seen;
        total.indexed += s.indexed;
        total.updated += s.updated;
        total.skipped += s.skipped;
        total.removed += s.removed;
        total.errors += s.errors;
    }

    for path in &vanished_paths {
        let s = store.upsert_or_remove_path(path)?;
        total.seen += s.seen;
        total.indexed += s.indexed;
        total.updated += s.updated;
        total.skipped += s.skipped;
        total.removed += s.removed;
        total.errors += s.errors;
    }

    Ok(total)
}

/// Applies changed paths one-by-one and returns any paths that failed transiently (e.g. due to
/// Office/WPS exclusive sharing locks or SQLITE_BUSY) so `watch_loop` can retry them within 5s.
/// Existing files/subtrees are applied before vanished paths so moves/renames relocate in place.
fn apply_changed_paths_tracking_failures(store: &mut Store, paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut retry = Vec::new();
    let mut existing_files: Vec<PathBuf> = Vec::new();
    let mut dir_subtrees: Vec<PathBuf> = Vec::new();
    let mut vanished_paths: Vec<PathBuf> = Vec::new();

    for path in paths {
        if is_transient_temp_path(path) || is_under_excluded_dir(path, store) {
            continue;
        }
        if path.is_dir() {
            dir_subtrees.push(path.clone());
        } else if path.exists() {
            existing_files.push(path.clone());
        } else {
            vanished_paths.push(path.clone());
        }
    }

    for path in existing_files {
        match store.upsert_or_remove_path(&path) {
            Ok(stats) => {
                // If the file still exists on disk but extraction reported an error (common when
                // Word/Excel/WPS briefly holds an exclusive write lock right after rename/save),
                // schedule a short delayed retry so the freshly saved document becomes searchable.
                if stats.errors > 0 && path.is_file() {
                    retry.push(path);
                }
            }
            Err(_) => {
                if path.exists() {
                    retry.push(path);
                }
            }
        }
    }

    for dir in dir_subtrees {
        if store.scan_directory_subtree(&dir, 4_000).is_err() {
            retry.push(dir);
        }
    }

    for path in vanished_paths {
        if store.upsert_or_remove_path(&path).is_err() && path.exists() {
            retry.push(path);
        }
    }
    retry
}

fn is_under_excluded_dir(path: &Path, store: &mut Store) -> bool {
    let roots = store.roots().unwrap_or_default();
    let rel = roots
        .iter()
        .find_map(|root| path.strip_prefix(root).ok())
        .unwrap_or(path);
    let parent = rel.parent().unwrap_or(Path::new(""));
    let cfg = store.scan_config_mut();
    parent.components().any(|comp| {
        comp.as_os_str()
            .to_str()
            .map(|name| cfg.is_dir_excluded(name))
            .unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "wispseek-watch-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if cond() {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        cond()
    }

    #[test]
    fn background_reconcile_skips_drive_roots_and_large_indexes() {
        let cfg = WatchConfig::default();
        assert!(cfg.reconcile_interval >= Some(Duration::from_secs(7_200)));
        assert!(should_skip_background_full_reconcile(&[], 0, &cfg));
        assert!(should_skip_background_full_reconcile(
            &[PathBuf::from(r"D:\")],
            100,
            &cfg
        ));
        assert!(should_skip_background_full_reconcile(
            &[PathBuf::from(r"C:\Users\demo\Documents")],
            DEFAULT_RECONCILE_MAX_FILES + 1,
            &cfg
        ));
        assert!(!should_skip_background_full_reconcile(
            &[PathBuf::from(r"C:\Users\demo\Documents")],
            1_200,
            &cfg
        ));
    }

    #[test]
    fn deleting_watched_directory_does_not_spin_and_stops_cleanly() {
        let parent = make_temp_dir("vanished-parent");
        let watched = parent.join("removable_volume");
        let db_dir = make_temp_dir("vanished-db");
        fs::create_dir_all(&watched).expect("mkdir watched");

        let mut store = Store::open(db_dir.join("vanished.db")).expect("open");
        store.add_root(&watched).expect("add root");
        store.scan().expect("scan");
        let shared = Arc::new(Mutex::new(store));

        let handle = WatchHandle::start(
            Arc::clone(&shared),
            WatchConfig {
                debounce: Duration::from_millis(100),
                reconcile_interval: None,
                ..WatchConfig::default()
            },
        )
        .expect("start watcher");

        // Remove the watched directory itself (or empty it and simulate disconnect),
        // then ensure shutdown completes promptly with zero hang or spin.
        let _ = fs::remove_dir_all(&watched);
        thread::sleep(Duration::from_millis(200));

        let t0 = Instant::now();
        handle.stop();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "watcher stop should complete promptly after watched dir removal"
        );

        let _ = fs::remove_dir_all(&parent);
        let _ = fs::remove_dir_all(&db_dir);
    }

    #[test]
    fn coalescing_prunes_unchanged_files_filters_temps_and_cleans_deleted_dirs() {
        let root = make_temp_dir("coalesce-prune");
        let db_dir = make_temp_dir("coalesce-prune-db");
        let sub = root.join("sub_folder");
        fs::create_dir_all(&sub).expect("mkdir sub");

        let f_keep = root.join("report.txt");
        let f_nested = sub.join("nested_alpha.txt");
        fs::write(&f_keep, "unchanged_stable_token_2026").expect("write keep");
        fs::write(&f_nested, "nested_ghost_cleanup_token").expect("write nested");

        let mut store = Store::open(db_dir.join("watch.db")).expect("open");
        store.add_root(&root).expect("add root");
        store.scan().expect("initial scan");

        // 1) Duplicate events for an unchanged file must be pruned via (size, mtime, inode).
        let s_prune =
            apply_changed_paths(&mut store, std::slice::from_ref(&f_keep)).expect("prune");
        assert_eq!(s_prune.skipped, 1, "unchanged file should be skipped");
        assert_eq!(s_prune.updated, 0, "unchanged file must not rewrite DB");

        // 2) Transient Office/WPS lock & temp files must be ignored completely.
        assert!(is_transient_temp_path(&root.join("~$report.docx")));
        assert!(is_transient_temp_path(&root.join("~WRL0001.tmp")));
        assert!(is_transient_temp_path(&root.join("dl.crdownload")));
        assert!(!is_transient_temp_path(&root.join("report.docx")));

        // 3) Deleting a directory removes nested indexed children immediately without full rescan.
        fs::remove_dir_all(&sub).expect("remove sub dir");
        let s_dir =
            apply_changed_paths(&mut store, std::slice::from_ref(&sub)).expect("remove dir prefix");
        assert_eq!(s_dir.removed, 1, "nested file should be removed");
        assert_eq!(
            store
                .search("nested_ghost_cleanup_token", 5, 0)
                .expect("q")
                .total,
            0
        );
        assert_eq!(
            store
                .search("unchanged_stable_token_2026", 5, 0)
                .expect("q")
                .total,
            1
        );

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&db_dir);
    }

    #[test]
    fn watcher_reflects_create_modify_rename_delete_within_two_seconds() {
        let root = make_temp_dir("m2-1");
        let db_dir = make_temp_dir("m2-1-db");

        let mut store = Store::open(db_dir.join("watch.db")).expect("open db");
        store.add_root(&root).expect("add root");
        store.scan().expect("initial scan");
        let shared = Arc::new(Mutex::new(store));

        let handle = WatchHandle::start(
            Arc::clone(&shared),
            WatchConfig {
                debounce: Duration::from_millis(120),
                reconcile_interval: None,
                ..WatchConfig::default()
            },
        )
        .expect("start watcher");

        // 1. Create
        let f1 = root.join("live.txt");
        fs::write(&f1, "initial_token_alpha").expect("create");
        assert!(
            wait_until(Duration::from_secs(2), || {
                shared
                    .lock()
                    .unwrap()
                    .search("initial_token_alpha", 5, 0)
                    .map(|r| r.total == 1)
                    .unwrap_or(false)
            }),
            "create event not indexed within 2s"
        );

        // 2. Modify
        fs::write(&f1, "modified_token_beta_longer").expect("modify");
        assert!(
            wait_until(Duration::from_secs(2), || {
                shared
                    .lock()
                    .unwrap()
                    .search("modified_token_beta_longer", 5, 0)
                    .map(|r| r.total == 1)
                    .unwrap_or(false)
            }),
            "modify event not indexed within 2s"
        );

        // 3. Rename
        let f2 = root.join("renamed.txt");
        fs::rename(&f1, &f2).expect("rename");
        assert!(
            wait_until(Duration::from_secs(2), || {
                shared
                    .lock()
                    .unwrap()
                    .search("modified_token_beta_longer", 5, 0)
                    .map(|r| {
                        r.total == 1
                            && r.hits
                                .first()
                                .map(|h| h.path.ends_with("renamed.txt"))
                                .unwrap_or(false)
                    })
                    .unwrap_or(false)
            }),
            "rename event not reflected within 2s"
        );

        // 4. Delete
        fs::remove_file(&f2).expect("delete");
        assert!(
            wait_until(Duration::from_secs(2), || {
                shared
                    .lock()
                    .unwrap()
                    .search("modified_token_beta_longer", 5, 0)
                    .map(|r| r.total == 0)
                    .unwrap_or(false)
            }),
            "delete event not reflected within 2s"
        );

        handle.stop();
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&db_dir);
    }

    #[test]
    fn reconcile_converges_after_offline_hundred_file_mutations() {
        let root = make_temp_dir("m2-2");
        let db_dir = make_temp_dir("m2-2-db");

        for i in 0..100 {
            fs::write(root.join(format!("base_{i:03}.txt")), format!("orig {i}")).expect("write");
        }

        let mut store = Store::open(db_dir.join("reconcile.db")).expect("open");
        store.add_root(&root).expect("add root");
        store.scan().expect("scan 1");

        // Offline mutations while watcher is NOT running:
        // 30 deleted, 30 modified, 20 renamed, 20 newly created.
        for i in 0..30 {
            fs::remove_file(root.join(format!("base_{i:03}.txt"))).expect("del");
        }
        for i in 30..60 {
            fs::write(
                root.join(format!("base_{i:03}.txt")),
                format!("offline_updated_{i} extra"),
            )
            .expect("mod");
        }
        for i in 60..80 {
            fs::rename(
                root.join(format!("base_{i:03}.txt")),
                root.join(format!("moved_{i:03}.txt")),
            )
            .expect("ren");
        }
        for i in 0..20 {
            fs::write(
                root.join(format!("new_{i:03}.txt")),
                format!("brand_new_{i}"),
            )
            .expect("new");
        }

        store.scan().expect("reconcile scan");

        let disk: HashSet<String> = fs::read_dir(&root)
            .expect("rd")
            .filter_map(|e| e.ok())
            .map(|e| e.path().to_string_lossy().into_owned())
            .collect();
        let indexed: HashSet<String> = store
            .list_tracked_files()
            .expect("tracked")
            .into_iter()
            .filter(|(_, status)| *status == 0)
            .map(|(p, _)| p)
            .collect();

        assert_eq!(disk, indexed);
        assert_eq!(disk.len(), 90);
        assert_eq!(
            store.search("offline_updated_45", 5, 0).expect("q").total,
            1
        );
        assert_eq!(store.search("brand_new_12", 5, 0).expect("q").total, 1);

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&db_dir);
    }

    #[test]
    fn randomized_thousand_ops_consistency_converges_with_zero_mismatch() {
        let root = make_temp_dir("m2-4");
        let db_dir = make_temp_dir("m2-4-db");
        let mut names: Vec<String> = Vec::new();
        for i in 0..500 {
            let name = format!("f{i:04}.txt");
            fs::write(root.join(&name), format!("alpha beta doc_{i}")).expect("seed");
            names.push(name);
        }

        let mut store = Store::open(db_dir.join("stress.db")).expect("open");
        store.add_root(&root).expect("add root");
        store.scan().expect("initial scan");

        let mut rng: u64 = 42;
        for step in 0..1_000usize {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let op = (rng >> 33) % 4;
            match op {
                0 => {
                    let name = format!("c{step}.txt");
                    fs::write(root.join(&name), format!("created gamma {step}")).expect("create");
                    names.push(name);
                }
                1 if !names.is_empty() => {
                    let idx = ((rng >> 17) as usize) % names.len();
                    let name = names.swap_remove(idx);
                    let _ = fs::remove_file(root.join(name));
                }
                2 if !names.is_empty() => {
                    let idx = ((rng >> 17) as usize) % names.len();
                    let old = names[idx].clone();
                    let new_name = format!("r{step}.txt");
                    if fs::rename(root.join(&old), root.join(&new_name)).is_ok() {
                        names[idx] = new_name;
                    }
                }
                _ if !names.is_empty() => {
                    let idx = ((rng >> 17) as usize) % names.len();
                    let _ = fs::write(root.join(&names[idx]), format!("delta_trunc_{step}"));
                }
                _ => {}
            }
        }

        store.scan().expect("rescan after 1000 ops");

        let disk: HashSet<String> = fs::read_dir(&root)
            .expect("rd")
            .filter_map(|e| e.ok())
            .map(|e| e.path().to_string_lossy().into_owned())
            .collect();
        let indexed: HashSet<String> = store
            .list_tracked_files()
            .expect("tracked")
            .into_iter()
            .filter(|(_, s)| *s == 0)
            .map(|(p, _)| p)
            .collect();

        let missing: Vec<_> = disk.difference(&indexed).collect();
        let extra: Vec<_> = indexed.difference(&disk).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "consistency mismatch: missing={} extra={}",
            missing.len(),
            extra.len()
        );
        assert!(store.integrity_check().expect("integrity"));

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&db_dir);
    }
}
