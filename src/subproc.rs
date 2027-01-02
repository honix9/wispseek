//! Isolated subprocess protocol (SPEC 3.4) and multi-format/OCR extractors.

use std::fs::File;
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use calamine::{open_workbook_auto, Reader as CalamineReader};
use flate2::read::GzDecoder;
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader as XmlReader;
use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use crate::errkind::{AppError, ErrorKind};
use crate::extractor::{decode_bytes, is_text_like, route_extractor, ExtractorKind};
use crate::media::{parse_image_file, ImageMetadata};

/// Default subprocess execution timeout (30 seconds per SPEC 3.1).
pub const DEFAULT_SUBPROC_TIMEOUT: Duration = Duration::from_secs(30);

/// Default per-subprocess memory ceiling (1 GiB per SPEC 3.1).
pub const DEFAULT_SUBPROC_MEM_LIMIT: usize = 1024 * 1024 * 1024;

/// Maximum allowed framed JSON message size (32 MiB).
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Maximum allowed decompression ratio for archive entries before rejecting as a zip bomb.
const MAX_ZIP_COMPRESSION_RATIO: u64 = 100;

/// Maximum pages rendered for offline OCR on scanned PDFs to keep indexing bounded.
#[cfg(windows)]
const MAX_PDF_OCR_PAGES: u32 = 30;

fn default_ocr_enabled() -> bool {
    true
}

/// Single-task extraction request sent over stdin using 4-byte LE length framing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractRequest {
    /// Task identifier (`"extract"`).
    pub task: String,
    /// Absolute path to the target file.
    pub path: String,
    /// Maximum extracted text byte limit.
    pub max_bytes: usize,
    /// Whether offline OCR is permitted for images and image-only scanned PDFs.
    #[serde(default = "default_ocr_enabled")]
    pub ocr_enabled: bool,
}

/// Optional metadata returned alongside extracted document text.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtractMeta {
    /// Extractor engine name (e.g. `ooxml`, `calamine`, `ole2`, `ofd`, `xmind`, `lopdf`, `winrt-pdf-ocr`, `zip`, `7z`, `tar`).
    pub engine: String,
    /// Optional page or slide count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<usize>,
    /// Optional archive inner entries (`archive.zip!/inner.txt`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<ArchiveEntry>,
    /// Optional image dimensions and EXIF metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_meta: Option<ImageMetadata>,
}

/// Extracted text for a single file located inside an archive container.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveEntry {
    /// Virtual display path formatted as `<archive>!/<inner>`.
    pub virtual_path: String,
    /// Extracted UTF-8 text of the archive member.
    pub text: String,
}

/// Structured error object returned inside an [`ExtractResponse`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractErrorPayload {
    /// Error category (`parse`, `timeout`, `unsupported`, `io`, `no_text`, `internal`).
    pub kind: String,
    /// Human-readable error explanation.
    pub message: String,
}

/// Response returned over stdout by the isolated extractor worker subprocess.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractResponse {
    /// Whether extraction succeeded.
    pub ok: bool,
    /// Extracted plain text when `ok == true`.
    #[serde(default)]
    pub text: String,
    /// Extraction metadata.
    #[serde(default)]
    pub meta: ExtractMeta,
    /// Structured error details when `ok == false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ExtractErrorPayload>,
}

/// Writes a 4-byte little-endian length-prefixed UTF-8 JSON frame to `writer`.
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
    let payload =
        serde_json::to_vec(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame exceeds u32 length"))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(&payload)?;
    writer.flush()
}

/// Reads a 4-byte little-endian length-prefixed UTF-8 JSON frame from `reader`.
pub fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(reader: &mut R) -> io::Result<T> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame length: {len}"),
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    serde_json::from_slice(&payload).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Builds a `Command` that never flashes a console window when spawned from a Windows GUI process.
fn background_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Executes a single framed extraction request inside a fresh isolated worker subprocess.
pub fn run_subprocess_extract(
    worker_exe: &Path,
    file_path: &Path,
    max_bytes: usize,
    timeout: Duration,
) -> Result<ExtractResponse, AppError> {
    run_subprocess_extract_with_ocr(worker_exe, file_path, max_bytes, timeout, true)
}

/// Runs a single isolated extraction subprocess with explicit control over offline OCR.
pub fn run_subprocess_extract_with_ocr(
    worker_exe: &Path,
    file_path: &Path,
    max_bytes: usize,
    timeout: Duration,
    ocr_enabled: bool,
) -> Result<ExtractResponse, AppError> {
    let req = ExtractRequest {
        task: "extract".to_string(),
        path: file_path.to_string_lossy().into_owned(),
        max_bytes,
        ocr_enabled,
    };

    let mut child = background_command(worker_exe)
        .arg("--extract-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| {
            AppError::with_source(ErrorKind::Internal, "spawn extractor worker failed", err)
        })?;

    #[cfg(windows)]
    let _job_guard = attach_windows_memory_job(&child, DEFAULT_SUBPROC_MEM_LIMIT);

    if let Some(mut stdin) = child.stdin.take() {
        if let Err(err) = write_frame(&mut stdin, &req) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(AppError::with_source(
                ErrorKind::Internal,
                "write request frame to extractor worker failed",
                err,
            ));
        }
    }

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::new(ErrorKind::Internal, "extractor worker stdout unavailable"))?;
    let reader_handle = thread::spawn(move || {
        let mut r = stdout;
        read_frame::<_, ExtractResponse>(&mut r)
    });

    let deadline = Instant::now() + timeout;
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(AppError::new(
                        ErrorKind::Timeout,
                        format!("extractor worker timed out after {}s", timeout.as_secs()),
                    ));
                }
                let elapsed = deadline.saturating_duration_since(Instant::now());
                let slept = timeout.saturating_sub(elapsed);
                thread::sleep(if slept < Duration::from_millis(25) {
                    Duration::from_millis(1)
                } else {
                    Duration::from_millis(5)
                });
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(AppError::with_source(
                    ErrorKind::Internal,
                    "wait for extractor worker failed",
                    err,
                ));
            }
        }
    };

    if !exit_status.success() {
        return Err(AppError::new(
            ErrorKind::Internal,
            format!("extractor worker crashed with status {exit_status}"),
        ));
    }

    match reader_handle.join() {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(err)) => Err(AppError::with_source(
            ErrorKind::Internal,
            "malformed response frame from extractor worker",
            err,
        )),
        Err(_) => Err(AppError::new(
            ErrorKind::Internal,
            "stdout reader thread panicked",
        )),
    }
}

/// Maximum number of extraction requests served by one persistent worker before proactive recycle
/// (prevents unbounded native heap fragmentation inside third-party DLLs such as `pdfium.dll`).
const MAX_TASKS_PER_PERSISTENT_WORKER: usize = 250;

struct LiveWorkerProcess {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<io::Result<ExtractResponse>>,
    #[cfg(windows)]
    _job_guard: Option<JobObjectGuard>,
    handled: usize,
}

impl LiveWorkerProcess {
    fn spawn(worker_exe: &Path) -> Result<Self, AppError> {
        let mut child = background_command(worker_exe)
            .arg("--extract-worker-batch")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| {
                AppError::with_source(
                    ErrorKind::Internal,
                    "spawn persistent extractor worker failed",
                    err,
                )
            })?;

        #[cfg(windows)]
        let _job_guard = attach_windows_memory_job(&child, DEFAULT_SUBPROC_MEM_LIMIT);

        let stdin = child.stdin.take().ok_or_else(|| {
            AppError::new(ErrorKind::Internal, "persistent worker stdin unavailable")
        })?;
        let mut stdout = child.stdout.take().ok_or_else(|| {
            AppError::new(ErrorKind::Internal, "persistent worker stdout unavailable")
        })?;

        let (tx, rx) = mpsc::channel();
        thread::spawn(move || loop {
            match read_frame::<_, ExtractResponse>(&mut stdout) {
                Ok(resp) => {
                    if tx.send(Ok(resp)).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(err));
                    break;
                }
            }
        });

        Ok(Self {
            child,
            stdin,
            rx,
            #[cfg(windows)]
            _job_guard,
            handled: 0,
        })
    }

    fn terminate(mut self) {
        // Close stdin first so healthy workers exit cleanly on EOF.
        drop(self.stdin);
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
            }
        }
    }

    fn kill_now(mut self) {
        drop(self.stdin);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Reusable isolated extractor subprocess that keeps OS crash/OOM/timeout isolation
/// while avoiding per-file `CreateProcessW` and DLL reload overhead during bulk indexing.
pub struct PersistentWorker {
    worker_exe: PathBuf,
    live: Option<LiveWorkerProcess>,
}

impl PersistentWorker {
    /// Creates a lazy persistent worker backed by `worker_exe`.
    pub fn new(worker_exe: PathBuf) -> Self {
        Self {
            worker_exe,
            live: None,
        }
    }

    /// Returns the OS process ID of the currently active worker child, if spawned.
    pub fn current_pid(&self) -> Option<u32> {
        self.live.as_ref().map(|w| w.child.id())
    }

    /// Extracts `file_path` inside the isolated persistent worker with hard timeout protection.
    /// Automatically respawns a fresh worker if a previous file caused a crash, OOM, or timeout,
    /// and proactively recycles after `MAX_TASKS_PER_PERSISTENT_WORKER` files.
    pub fn extract(
        &mut self,
        file_path: &Path,
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<ExtractResponse, AppError> {
        self.extract_with_ocr(file_path, max_bytes, timeout, true)
    }

    /// Extracts `file_path` inside the isolated persistent worker with explicit offline OCR control.
    pub fn extract_with_ocr(
        &mut self,
        file_path: &Path,
        max_bytes: usize,
        timeout: Duration,
        ocr_enabled: bool,
    ) -> Result<ExtractResponse, AppError> {
        if self
            .live
            .as_ref()
            .is_some_and(|w| w.handled >= MAX_TASKS_PER_PERSISTENT_WORKER)
        {
            if let Some(old) = self.live.take() {
                old.terminate();
            }
        }

        if self.live.is_none() {
            self.live = Some(LiveWorkerProcess::spawn(&self.worker_exe)?);
        }

        let req = ExtractRequest {
            task: "extract".to_string(),
            path: file_path.to_string_lossy().into_owned(),
            max_bytes,
            ocr_enabled,
        };

        let write_err = {
            let live = self.live.as_mut().expect("worker just initialized");
            write_frame(&mut live.stdin, &req).err()
        };
        if write_err.is_some() {
            // Worker likely died between tasks; respawn once cleanly and retry write.
            if let Some(dead) = self.live.take() {
                dead.kill_now();
            }
            self.live = Some(LiveWorkerProcess::spawn(&self.worker_exe)?);
            let live = self.live.as_mut().expect("worker respawned");
            if let Err(err) = write_frame(&mut live.stdin, &req) {
                if let Some(dead) = self.live.take() {
                    dead.kill_now();
                }
                return Err(AppError::with_source(
                    ErrorKind::Internal,
                    "write request frame to persistent worker failed",
                    err,
                ));
            }
        }

        let recv_res = {
            let live = self.live.as_ref().expect("worker active");
            live.rx.recv_timeout(timeout)
        };

        match recv_res {
            Ok(Ok(resp)) => {
                if let Some(live) = self.live.as_mut() {
                    live.handled += 1;
                }
                Ok(resp)
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(hung) = self.live.take() {
                    hung.kill_now();
                }
                Err(AppError::new(
                    ErrorKind::Timeout,
                    format!("extractor worker timed out after {}s", timeout.as_secs()),
                ))
            }
            Ok(Err(err)) => {
                if let Some(dead) = self.live.take() {
                    dead.kill_now();
                }
                Err(AppError::with_source(
                    ErrorKind::Internal,
                    "persistent extractor worker crashed or closed stream",
                    err,
                ))
            }
            Err(RecvTimeoutError::Disconnected) => {
                if let Some(dead) = self.live.take() {
                    dead.kill_now();
                }
                Err(AppError::new(
                    ErrorKind::Internal,
                    "persistent extractor worker terminated unexpectedly",
                ))
            }
        }
    }
}

impl Drop for PersistentWorker {
    fn drop(&mut self) {
        if let Some(live) = self.live.take() {
            live.terminate();
        }
    }
}

const SNIPPET_CACHE_CAP: usize = 128;
const SNIPPET_CACHE_MAX_TEXT_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SnippetCacheKey {
    path: PathBuf,
    size: u64,
    mtime_ms: u64,
    max_bytes: usize,
}

type SharedSnippetWorker = std::sync::Mutex<Option<PersistentWorker>>;
type SharedSnippetCache =
    std::sync::Mutex<std::collections::VecDeque<(SnippetCacheKey, ExtractResponse)>>;

static SHARED_SNIPPET_WORKER: std::sync::OnceLock<SharedSnippetWorker> = std::sync::OnceLock::new();
static SHARED_SNIPPET_CACHE: std::sync::OnceLock<SharedSnippetCache> = std::sync::OnceLock::new();

fn snippet_worker_lock() -> &'static SharedSnippetWorker {
    SHARED_SNIPPET_WORKER.get_or_init(|| std::sync::Mutex::new(None))
}

fn snippet_cache_lock() -> &'static SharedSnippetCache {
    SHARED_SNIPPET_CACHE.get_or_init(|| {
        std::sync::Mutex::new(std::collections::VecDeque::with_capacity(SNIPPET_CACHE_CAP))
    })
}

fn snippet_cache_key(path: &Path, max_bytes: usize) -> Option<SnippetCacheKey> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Some(SnippetCacheKey {
        path: path.to_path_buf(),
        size: meta.len(),
        mtime_ms,
        max_bytes,
    })
}

/// Executes an isolated extraction request via the process-shared lazy `PersistentWorker` and
/// bounded 128-entry `(path, size, mtime_ms)` LRU cache.
///
/// Cuts interactive `.docx`/`.xlsx`/`.pdf`/`.ofd` snippet hydration from ~45 ms (`CreateProcessW`)
/// down to ~0.3 ms (warm IPC) or <0.01 ms (cache hit) while keeping full OS crash/OOM isolation.
/// Call [`shutdown_shared_snippet_worker`] on hide-to-tray so idle RAM stays `< 10 MB`.
pub fn run_cached_snippet_extract(
    worker_exe: &Path,
    file_path: &Path,
    max_bytes: usize,
    timeout: Duration,
) -> Result<ExtractResponse, AppError> {
    let key = snippet_cache_key(file_path, max_bytes);
    if let Some(ref k) = key {
        if let Ok(mut cache) = snippet_cache_lock().lock() {
            if let Some(pos) = cache.iter().position(|(ck, _)| ck == k) {
                if let Some((ck, resp)) = cache.remove(pos) {
                    let out = resp.clone();
                    cache.push_back((ck, resp));
                    return Ok(out);
                }
            }
        }
    }

    let resp = {
        let mut guard = snippet_worker_lock().lock().map_err(|_| {
            AppError::new(ErrorKind::Internal, "shared snippet worker lock poisoned")
        })?;
        let needs_new = guard
            .as_ref()
            .map(|w| w.worker_exe != worker_exe)
            .unwrap_or(true);
        if needs_new {
            *guard = Some(PersistentWorker::new(worker_exe.to_path_buf()));
        }
        guard
            .as_mut()
            .expect("shared worker initialized")
            .extract(file_path, max_bytes, timeout)?
    };

    if resp.ok && resp.text.len() <= SNIPPET_CACHE_MAX_TEXT_BYTES {
        if let Some(k) = key {
            if let Ok(mut cache) = snippet_cache_lock().lock() {
                if let Some(pos) = cache.iter().position(|(ck, _)| ck == &k) {
                    cache.remove(pos);
                }
                while cache.len() >= SNIPPET_CACHE_CAP {
                    cache.pop_front();
                }
                cache.push_back((k, resp.clone()));
            }
        }
    }
    Ok(resp)
}

/// Shuts down the lazy shared snippet worker child process and clears its LRU cache
/// (called on hide-to-tray and `Store::shrink_memory` to preserve `< 10 MB` idle RAM & `0%` CPU).
pub fn shutdown_shared_snippet_worker() {
    if let Ok(mut guard) = snippet_worker_lock().lock() {
        *guard = None;
    }
    if let Ok(mut cache) = snippet_cache_lock().lock() {
        cache.clear();
    }
}

/// Entrypoint executed when `wispseek --extract-worker` is launched as an isolated subprocess.
pub fn run_worker_stdio() -> i32 {
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();

    let req: ExtractRequest = match read_frame(&mut stdin) {
        Ok(r) => r,
        Err(err) => {
            let resp = err_response("parse", format!("invalid request frame: {err}"));
            let _ = write_frame(&mut stdout, &resp);
            return 0;
        }
    };

    let resp = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dispatch_extraction_with_ocr(Path::new(&req.path), req.max_bytes, req.ocr_enabled)
    }))
    .unwrap_or_else(|_| err_response("internal", "extractor panicked safely"));
    if write_frame(&mut stdout, &resp).is_err() {
        return 1;
    }
    0
}

/// Persistent batch worker entrypoint (`wispseek --extract-worker-batch`).
/// Serves framed requests sequentially over stdio until stdin reaches EOF.
pub fn run_worker_batch_stdio() -> i32 {
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();

    loop {
        let req: ExtractRequest = match read_frame(&mut stdin) {
            Ok(r) => r,
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return 0,
            Err(err) => {
                let resp = err_response("parse", format!("invalid request frame: {err}"));
                let _ = write_frame(&mut stdout, &resp);
                return 0;
            }
        };

        let resp = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            dispatch_extraction_with_ocr(Path::new(&req.path), req.max_bytes, req.ocr_enabled)
        }))
        .unwrap_or_else(|_| err_response("internal", "extractor panicked safely"));

        if write_frame(&mut stdout, &resp).is_err() {
            return 1;
        }
    }
}

/// Executes the format-specific extraction inside the worker process without panicking.
pub fn dispatch_extraction(path: &Path, max_bytes: usize) -> ExtractResponse {
    dispatch_extraction_with_ocr(path, max_bytes, true)
}

/// Executes format-specific extraction with explicit control over offline OCR.
pub fn dispatch_extraction_with_ocr(
    path: &Path,
    max_bytes: usize,
    ocr_enabled: bool,
) -> ExtractResponse {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(err) => return err_response("io", format!("file not accessible: {err}")),
    };

    if is_office_lock_filename(path) {
        return err_response("lock_file", "temporary Office/WPS lock file skipped");
    }

    let routed = route_extractor(path);
    if meta.len() == 0 && !matches!(routed, Some(ExtractorKind::Text)) {
        return err_response("empty_file", "empty 0-byte file");
    }

    match routed {
        Some(ExtractorKind::Office) => extract_office(path, max_bytes),
        Some(ExtractorKind::Pdf) => extract_pdf_with_ocr(path, max_bytes, ocr_enabled),
        Some(ExtractorKind::Archive) => extract_archive(path, max_bytes),
        Some(ExtractorKind::Image) => {
            if ocr_enabled {
                extract_image(path, max_bytes)
            } else {
                let image_meta = crate::media::parse_image_file(path);
                ExtractResponse {
                    ok: false,
                    text: String::new(),
                    meta: ExtractMeta {
                        engine: "image-meta".to_string(),
                        pages: None,
                        entries: Vec::new(),
                        image_meta,
                    },
                    error: Some(ExtractErrorPayload {
                        kind: "ocr_disabled".to_string(),
                        message: "offline OCR disabled (filename & EXIF indexed only)".to_string(),
                    }),
                }
            }
        }
        Some(ExtractorKind::Text) => match crate::extractor::extract_text_file(path, max_bytes) {
            Ok(res) => ok_response(res.text, "text", None),
            Err(err) => err_response(err.kind.as_str(), err.to_string()),
        },
        None => err_response("unsupported", "format not supported by worker"),
    }
}

fn ok_response(text: String, engine: &str, pages: Option<usize>) -> ExtractResponse {
    ExtractResponse {
        ok: true,
        text,
        meta: ExtractMeta {
            engine: engine.to_string(),
            pages,
            entries: Vec::new(),
            image_meta: None,
        },
        error: None,
    }
}

fn err_response(kind: &str, message: impl Into<String>) -> ExtractResponse {
    ExtractResponse {
        ok: false,
        text: String::new(),
        meta: ExtractMeta::default(),
        error: Some(ExtractErrorPayload {
            kind: kind.to_string(),
            message: message.into(),
        }),
    }
}

fn is_office_lock_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let low = name.to_ascii_lowercase();
    low.starts_with("~$")
        || low.starts_with(".~lock.")
        || (low.starts_with("~wrl") && low.ends_with(".tmp"))
}

fn has_zip_magic(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).is_ok() && &magic[..2] == b"PK"
}

fn has_ole2_magic(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 8];
    f.read_exact(&mut magic).is_ok() && magic == [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]
}

fn is_encrypted_ole2_office(path: &Path) -> bool {
    if !has_ole2_magic(path) {
        return false;
    }
    let Ok(comp) = cfb::open(path) else {
        return false;
    };
    comp.exists("/EncryptedPackage")
        || comp.exists("EncryptedPackage")
        || comp.exists("/EncryptionInfo")
        || comp.exists("EncryptionInfo")
}

/// Recovers readable text from real-world disguised Office files (e.g. OA/ERP HTML `<table>`
/// exports saved as `.xls`, RTF documents saved as `.doc`, or multi-row CSV/TSV saved as `.xls`/`.et`).
fn try_extract_disguised_office_text(
    path: &Path,
    ext: &str,
    max_bytes: usize,
) -> Option<ExtractResponse> {
    let mut f = File::open(path).ok()?;
    let mut head = [0u8; 4096];
    let n = f.read(&mut head).ok()?;
    if n == 0 {
        return None;
    }
    let sniff = &head[..n];
    // Reject known binary container magics so genuinely corrupted binaries still report `parse`.
    if sniff.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1])
        || sniff.starts_with(b"PK\x03\x04")
        || sniff.starts_with(b"%PDF")
        || sniff.starts_with(&[0x89, b'P', b'N', b'G'])
        || sniff.starts_with(&[0xFF, 0xD8, 0xFF])
        || sniff.starts_with(b"7z\xBC\xAF")
        || sniff.starts_with(b"Rar!")
        || sniff.starts_with(b"ITSF")
    {
        return None;
    }

    let trimmed_bytes = sniff.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(sniff);
    let trimmed_start = trimmed_bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(trimmed_bytes.len());
    if trimmed_bytes[trimmed_start..].starts_with(b"{\\rtf") {
        let rtf = extract_rtf(path, max_bytes);
        if rtf.ok && !rtf.text.trim().is_empty() {
            return Some(rtf);
        }
        return None;
    }

    let head_text = decode_bytes(sniff)
        .map(|(t, _)| t)
        .unwrap_or_else(|_| String::from_utf8_lossy(sniff).into_owned());
    let head_low = head_text.to_ascii_lowercase();
    let looks_markup = head_low.contains("<html")
        || head_low.contains("<!doctype")
        || head_low.contains("<table")
        || head_low.contains("<?xml")
        || head_low.contains("mso-application")
        || head_low.contains("mime-version:")
        || head_low.contains("<workbook")
        || head_low.contains("<w:document");

    if looks_markup {
        let file = File::open(path).ok()?;
        let mut raw = Vec::new();
        file.take(max_bytes.saturating_mul(2) as u64)
            .read_to_end(&mut raw)
            .ok()?;
        let decoded = decode_bytes(&raw)
            .map(|(t, _)| t)
            .unwrap_or_else(|_| String::from_utf8_lossy(&raw).into_owned());
        let mut stripped = strip_html_tags(&decoded);
        truncate_utf8(&mut stripped, max_bytes);
        if !stripped.trim().is_empty() {
            return Some(ok_response(stripped, "office-html-fallback", Some(1)));
        }
        return None;
    }

    // Strict tabular CSV/TSV fallback ONLY for legacy spreadsheet extensions (`.xls` / `.et`)
    // so corrupted `.docx`/`.pptx` garbage text still surfaces cleanly as `parse` error.
    if matches!(ext, "xls" | "et") && !sniff.contains(&0) {
        let non_empty_lines: Vec<&str> = head_text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(10)
            .collect();
        let looks_tabular = non_empty_lines.len() >= 2
            && (non_empty_lines.iter().filter(|l| l.contains('\t')).count() >= 2
                || non_empty_lines.iter().filter(|l| l.contains(',')).count() >= 2);
        if looks_tabular {
            if let Ok(res) = crate::extractor::extract_text_file(path, max_bytes) {
                if !res.text.trim().is_empty() {
                    return Some(ok_response(res.text, "office-csv-fallback", Some(1)));
                }
            }
        }
    }
    None
}

/// Extracts plain text from Office, legacy Office/WPS, ODF, OFD, XMind, EPUB, RTF, EML, and MSG.
pub fn extract_office(path: &Path, max_bytes: usize) -> ExtractResponse {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "rtf" => return extract_rtf(path, max_bytes),
        "eml" => return extract_eml(path, max_bytes),
        "ipynb" => return extract_ipynb(path, max_bytes),
        "sqlite" | "sqlite3" => return extract_sqlite(path, max_bytes),
        "mobi" | "azw3" | "prc" => return extract_mobi(path, max_bytes),
        "chm" => return extract_chm(path, max_bytes),
        "xls" | "xlsb" => {
            let cal = extract_spreadsheet_calamine(path, max_bytes);
            if cal.ok && !cal.text.trim().is_empty() {
                return cal;
            }
            if ext == "xls" && has_zip_magic(path) {
                // `.xlsx` renamed to `.xls`: fall through to OOXML ZIP extractor.
            } else {
                if is_encrypted_ole2_office(path) {
                    return err_response("encrypted", "password-protected Excel spreadsheet");
                }
                if let Some(fallback) = try_extract_disguised_office_text(path, &ext, max_bytes) {
                    return fallback;
                }
                return cal;
            }
        }
        "xlsx" | "xlsm" | "ods" => {
            let cal = extract_spreadsheet_calamine(path, max_bytes);
            if cal.ok && !cal.text.trim().is_empty() {
                return cal;
            }
            if !has_zip_magic(path) {
                if is_encrypted_ole2_office(path) {
                    return err_response("encrypted", "password-protected Excel spreadsheet");
                }
                if let Some(fallback) = try_extract_disguised_office_text(path, &ext, max_bytes) {
                    return fallback;
                }
            }
        }
        "et" => {
            let cal = extract_spreadsheet_calamine(path, max_bytes);
            if cal.ok && !cal.text.trim().is_empty() {
                return cal;
            }
            if !has_zip_magic(path) {
                if is_encrypted_ole2_office(path) {
                    return err_response("encrypted", "password-protected WPS spreadsheet");
                }
                if let Some(fallback) = try_extract_disguised_office_text(path, &ext, max_bytes) {
                    return fallback;
                }
                return cal;
            }
        }
        "doc" | "wps" if !has_zip_magic(path) => {
            let ole = extract_ole_doc(path, max_bytes);
            if ole.ok || ole.error.as_ref().is_some_and(|e| e.kind == "encrypted") {
                return ole;
            }
            if is_encrypted_ole2_office(path) {
                return err_response("encrypted", "password-protected Word/WPS document");
            }
            if let Some(fallback) = try_extract_disguised_office_text(path, &ext, max_bytes) {
                return fallback;
            }
            return ole;
        }
        "ppt" | "dps" if !has_zip_magic(path) => {
            let ole = extract_ole_ppt(path, max_bytes);
            if ole.ok {
                return ole;
            }
            if is_encrypted_ole2_office(path) {
                return err_response("encrypted", "password-protected PowerPoint presentation");
            }
            if let Some(fallback) = try_extract_disguised_office_text(path, &ext, max_bytes) {
                return fallback;
            }
            return ole;
        }
        "msg" => return extract_ole_msg(path, max_bytes),
        _ => {}
    }

    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) => return err_response("io", format!("open document failed: {err}")),
    };
    let mut archive = match ZipArchive::new(file) {
        Ok(a) => a,
        Err(err) => {
            if is_encrypted_ole2_office(path) {
                return err_response("encrypted", "password-protected Office document");
            }
            if has_ole2_magic(path) && matches!(ext.as_str(), "docx" | "docm" | "wps") {
                let ole = extract_ole_doc(path, max_bytes);
                if ole.ok || ole.error.as_ref().is_some_and(|e| e.kind == "encrypted") {
                    return ole;
                }
            }
            if let Some(fallback) = try_extract_disguised_office_text(path, &ext, max_bytes) {
                return fallback;
            }
            return err_response("parse", format!("corrupted document zip container: {err}"));
        }
    };

    let eff_ext = match ext.as_str() {
        "doc" | "wps" => "docx",
        "xls" | "et" => "xlsx",
        "ppt" | "dps" => "pptx",
        other => other,
    };

    if eff_ext == "xmind" {
        return extract_xmind_zip(&mut archive, max_bytes);
    }

    extract_zip_xml_document(&mut archive, eff_ext, max_bytes)
}

fn extract_zip_xml_document<R: Read + io::Seek>(
    archive: &mut ZipArchive<R>,
    ext: &str,
    max_bytes: usize,
) -> ExtractResponse {
    // Honest unsupported/encrypted detection for DRM EPUB & encrypted OFD containers.
    if ext == "epub" {
        if let Ok(enc_entry) = archive.by_name("META-INF/encryption.xml") {
            let mut enc_raw = Vec::new();
            let _ = enc_entry.take(64 * 1024).read_to_end(&mut enc_raw);
            let enc_str = String::from_utf8_lossy(&enc_raw).to_ascii_lowercase();
            if enc_str.contains("encrypteddata")
                && (enc_str.contains(".xhtml")
                    || enc_str.contains(".html")
                    || enc_str.contains(".htm")
                    || !enc_str.contains("font"))
            {
                return err_response("unsupported", "DRM-encrypted EPUB cannot be indexed");
            }
        }
    }
    if ext == "ofd" {
        for i in 0..archive.len() {
            if let Ok(e) = archive.by_index(i) {
                if let Ok(nm) = e.name() {
                    let low = nm.to_ascii_lowercase();
                    if low.ends_with("encrypt.xml") || low.ends_with("encryption.xml") {
                        return err_response("encrypted", "encrypted OFD document");
                    }
                }
            }
        }
    }

    let mut target_parts: Vec<String> = Vec::new();
    for i in 0..archive.len() {
        let Ok(entry) = archive.by_index(i) else {
            continue;
        };
        let Ok(name_cow) = entry.name() else {
            continue;
        };
        let name = name_cow.into_owned();
        let name_low = name.to_ascii_lowercase();
        let include = match ext {
            "docx" | "docm" => {
                name == "word/document.xml"
                    || (name.starts_with("word/header") && name.ends_with(".xml"))
                    || (name.starts_with("word/footer") && name.ends_with(".xml"))
                    || name == "word/footnotes.xml"
                    || name == "word/endnotes.xml"
                    || name == "word/comments.xml"
                    || (name.starts_with("word/diagrams/data") && name.ends_with(".xml"))
            }
            "xlsx" | "xlsm" => {
                name == "xl/sharedStrings.xml"
                    || (name.starts_with("xl/worksheets/sheet") && name.ends_with(".xml"))
                    || (name.starts_with("xl/comments") && name.ends_with(".xml"))
            }
            "pptx" | "pptm" => {
                (name.starts_with("ppt/slides/slide") && name.ends_with(".xml"))
                    || (name.starts_with("ppt/notesSlides/notesSlide") && name.ends_with(".xml"))
                    || (name.starts_with("ppt/comments/comment") && name.ends_with(".xml"))
                    || (name.starts_with("ppt/diagrams/data") && name.ends_with(".xml"))
            }
            "odt" | "ods" | "odp" => name == "content.xml",
            "ofd" => {
                (name_low.ends_with("/content.xml") || name_low == "content.xml")
                    && !name_low.contains("res.xml")
            }
            "epub" => {
                name_low.ends_with(".xhtml")
                    || name_low.ends_with(".html")
                    || name_low.ends_with(".htm")
            }
            _ => false,
        };
        if include {
            target_parts.push(name);
        }
    }
    // Order primary body/slides first, then headers/footers/notes/comments/SmartArt, with natural
    // numeric sorting so slide2.xml precedes slide10.xml and Page_2 precedes Page_10.
    let part_priority = |s: &str| -> u8 {
        if s == "word/document.xml" || s.starts_with("ppt/slides/slide") {
            0
        } else if s.starts_with("word/header") || s.starts_with("ppt/notesSlides/") {
            1
        } else if s.starts_with("word/footer") {
            2
        } else if s == "word/footnotes.xml" || s == "word/endnotes.xml" {
            3
        } else if s.contains("comment") {
            4
        } else if s.contains("/diagrams/") {
            5
        } else {
            1
        }
    };
    target_parts.sort_by(|a, b| {
        let num = |s: &str| -> u64 {
            s.rsplit(|c: char| !c.is_ascii_digit())
                .find(|seg| !seg.is_empty())
                .and_then(|d| d.parse::<u64>().ok())
                .unwrap_or(0)
        };
        part_priority(a)
            .cmp(&part_priority(b))
            .then_with(|| num(a).cmp(&num(b)))
            .then_with(|| a.cmp(b))
    });

    if target_parts.is_empty() {
        return err_response(
            "parse",
            "no recognizable document XML/HTML text parts found",
        );
    }

    let mut out = String::new();
    let multi_part = target_parts.len() > 1;
    for (idx, part_name) in target_parts.iter().enumerate() {
        if out.len() >= max_bytes {
            break;
        }
        let Ok(entry) = archive.by_name(part_name) else {
            continue;
        };
        if is_zip_bomb(entry.size(), entry.compressed_size(), max_bytes) {
            return err_response("unsupported", "document XML entry rejected as zip bomb");
        }
        let mut bytes = Vec::new();
        if entry
            .take((max_bytes.saturating_sub(out.len()).saturating_add(4096)) as u64)
            .read_to_end(&mut bytes)
            .is_err()
        {
            return err_response("parse", format!("failed to read part {part_name}"));
        }
        let extracted_part = if ext == "epub" {
            Ok(strip_html_tags(&String::from_utf8_lossy(&bytes)))
        } else {
            extract_xml_text(&bytes, ext)
        };
        match extracted_part {
            Ok(part_text) => {
                if !part_text.is_empty() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    if multi_part && matches!(ext, "pptx" | "pptm") {
                        if part_name.starts_with("ppt/notesSlides/") {
                            out.push_str("--- [演讲者备注] ---\n");
                        } else if part_name.starts_with("ppt/comments/") {
                            out.push_str("--- [批注] ---\n");
                        } else if part_name.starts_with("ppt/diagrams/") {
                            out.push_str("--- [SmartArt] ---\n");
                        } else {
                            out.push_str(&format!("--- [幻灯片 {}] ---\n", idx + 1));
                        }
                    } else if multi_part && matches!(ext, "docx" | "docm") {
                        if part_name == "word/comments.xml" {
                            out.push_str("--- [批注] ---\n");
                        } else if part_name.starts_with("word/diagrams/") {
                            out.push_str("--- [SmartArt] ---\n");
                        }
                    } else if multi_part && ext == "ofd" {
                        out.push_str(&format!("--- [第 {} 页] ---\n", idx + 1));
                    }
                    out.push_str(&part_text);
                }
            }
            Err(msg) => return err_response("parse", msg),
        }
    }

    truncate_utf8(&mut out, max_bytes);
    if ext == "ofd" && out.trim().is_empty() {
        return err_response(
            "unsupported",
            "image-only/scanned OFD without selectable text layer",
        );
    }
    let engine = match ext {
        "odt" | "ods" | "odp" => "odf",
        "ofd" => "ofd",
        "epub" => "epub",
        _ => "ooxml",
    };
    ok_response(out, engine, Some(target_parts.len()))
}

fn extract_xmind_zip<R: Read + io::Seek>(
    archive: &mut ZipArchive<R>,
    max_bytes: usize,
) -> ExtractResponse {
    if let Ok(entry) = archive.by_name("content.json") {
        if is_zip_bomb(entry.size(), entry.compressed_size(), max_bytes) {
            return err_response("unsupported", "xmind content.json rejected as zip bomb");
        }
        let mut raw = Vec::new();
        if entry.take(max_bytes as u64).read_to_end(&mut raw).is_ok() {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw) {
                let mut out = String::new();
                collect_xmind_json_text(&val, &mut out, max_bytes);
                truncate_utf8(&mut out, max_bytes);
                return ok_response(out.trim().to_string(), "xmind", Some(1));
            }
        }
    }

    if let Ok(entry) = archive.by_name("content.xml") {
        if is_zip_bomb(entry.size(), entry.compressed_size(), max_bytes) {
            return err_response("unsupported", "xmind content.xml rejected as zip bomb");
        }
        let mut raw = Vec::new();
        if entry.take(max_bytes as u64).read_to_end(&mut raw).is_ok() {
            if let Ok(mut text) = extract_xml_text(&raw, "xmind") {
                truncate_utf8(&mut text, max_bytes);
                return ok_response(text, "xmind", Some(1));
            }
        }
    }

    err_response(
        "parse",
        "xmind archive missing readable content.json/content.xml",
    )
}

fn collect_xmind_json_text(val: &serde_json::Value, out: &mut String, max_bytes: usize) {
    if out.len() >= max_bytes {
        return;
    }
    match val {
        serde_json::Value::Array(items) => {
            for item in items {
                collect_xmind_json_text(item, out, max_bytes);
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(title) = map.get("title").and_then(serde_json::Value::as_str) {
                let t = title.trim();
                if !t.is_empty() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t);
                }
            }
            if let Some(content) = map.get("content").and_then(serde_json::Value::as_str) {
                let t = content.trim();
                if !t.is_empty() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t);
                }
            }
            for (k, v) in map {
                if k != "title" && k != "content" {
                    collect_xmind_json_text(v, out, max_bytes);
                }
            }
        }
        _ => {}
    }
}

/// Estimates fixed-width terminal/NSimSun display column width of a Unicode character
/// (CJK / Fullwidth glyphs count as 2 columns; ASCII and narrow glyphs count as 1).
#[inline]
pub fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    if ch.is_control() {
        return 0;
    }
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x2FFFD
            | 0x30000..=0x3FFFD
    ) {
        2
    } else {
        1
    }
}

/// Computes fixed-width display column width of a string.
pub fn str_display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

/// Pads `cell` with trailing spaces to reach `target_w` display columns (never truncates data
/// so full-text search & in-document highlighting never miss a keyword).
fn pad_cell_display(cell: &str, target_w: usize, out: &mut String) {
    let w = str_display_width(cell);
    out.push_str(cell);
    if w < target_w {
        for _ in 0..(target_w - w) {
            out.push(' ');
        }
    }
}

/// Formats tabular rows with true column alignment (` | ` separators + `-+-` header rule)
/// tuned for fixed-width CJK fonts (`NSimSun` / `SimSun`) where ASCII `-`/`+`/`|` are exact 1-col
/// and CJK glyphs are exact 2-col.
pub fn format_aligned_table(rows: &[Vec<String>], max_col_width: usize) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let col_count = rows.iter().map(Vec::len).max().unwrap_or(0);
    if col_count == 0 {
        return String::new();
    }
    let mut widths = vec![2usize; col_count];
    for row in rows.iter().take(400) {
        for (c, cell) in row.iter().enumerate() {
            let w = str_display_width(cell).min(max_col_width);
            if w > widths[c] {
                widths[c] = w;
            }
        }
    }

    let mut out = String::new();
    for (r_idx, row) in rows.iter().enumerate() {
        for (c, &col_w) in widths.iter().enumerate().take(col_count) {
            if c > 0 {
                out.push_str(" | ");
            }
            let cell = row.get(c).map(String::as_str).unwrap_or("");
            if c + 1 == col_count {
                out.push_str(cell);
            } else {
                pad_cell_display(cell, col_w, &mut out);
            }
        }
        out.push('\n');
        if r_idx == 0 && rows.len() > 1 {
            for (c, &w) in widths.iter().enumerate() {
                if c > 0 {
                    out.push_str("-+-");
                }
                for _ in 0..w.max(2) {
                    out.push('-');
                }
            }
            out.push('\n');
        }
    }
    out
}

/// Parses CSV/TSV text (handling quoted commas) into an aligned multi-column table for preview.
pub fn format_csv_as_aligned_table(raw: &str, delimiter: char, max_rows: usize) -> String {
    let mut rows: Vec<Vec<String>> = Vec::new();
    for line in raw.lines().take(max_rows) {
        if line.trim().is_empty() {
            continue;
        }
        let mut cells: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut in_quotes = false;
        let mut chars = line.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '"' {
                if in_quotes && chars.peek() == Some(&'"') {
                    let _ = chars.next();
                    cur.push('"');
                } else {
                    in_quotes = !in_quotes;
                }
            } else if ch == delimiter && !in_quotes {
                cells.push(cur.trim().replace(['\r', '\n', '\t'], " "));
                cur.clear();
            } else {
                cur.push(ch);
            }
        }
        cells.push(cur.trim().replace(['\r', '\n', '\t'], " "));
        if cells.iter().any(|c| !c.is_empty()) {
            rows.push(cells);
        }
    }
    format_aligned_table(&rows, 28)
}

fn extract_spreadsheet_calamine(path: &Path, max_bytes: usize) -> ExtractResponse {
    let mut wb = match open_workbook_auto(path) {
        Ok(w) => w,
        Err(err) => return err_response("parse", format!("corrupted spreadsheet: {err}")),
    };
    let names = wb.sheet_names();
    let multi_sheet = names.len() > 1;
    let mut out = String::new();
    for sheet in &names {
        if out.len() >= max_bytes {
            break;
        }
        if let Ok(range) = wb.worksheet_range(sheet) {
            let mut rows: Vec<Vec<String>> = Vec::new();
            let mut est_bytes = 0usize;
            for row in range.rows() {
                if out.len() + est_bytes >= max_bytes {
                    break;
                }
                let mut cells: Vec<String> = row
                    .iter()
                    .map(|c| c.to_string().trim().replace(['\r', '\n', '\t'], " "))
                    .collect();
                while cells.last().map(|s| s.is_empty()).unwrap_or(false) {
                    cells.pop();
                }
                if cells.iter().any(|s| !s.is_empty()) {
                    est_bytes += cells.iter().map(|s| s.len() + 4).sum::<usize>() + 8;
                    rows.push(cells);
                }
            }
            if !rows.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                if multi_sheet || !sheet.trim().is_empty() {
                    out.push_str(&format!("--- [工作表: {}] ---\n", sheet.trim()));
                }
                out.push_str(&format_aligned_table(&rows, 28));
            }
        }
    }
    // Append OOXML cell comments (`xl/comments*.xml`) when present so reviewer annotations in
    // `.xlsx`/`.xlsm` workbooks are searchable alongside worksheet cell values.
    if out.len() < max_bytes {
        let ext_low = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(ext_low.as_str(), "xlsx" | "xlsm") {
            if let Ok(file) = File::open(path) {
                if let Ok(mut archive) = ZipArchive::new(file) {
                    let mut comment_parts: Vec<String> = (0..archive.len())
                        .filter_map(|i| {
                            let e = archive.by_index(i).ok()?;
                            let n = e.name().ok()?.into_owned();
                            if n.starts_with("xl/comments") && n.ends_with(".xml") {
                                Some(n)
                            } else {
                                None
                            }
                        })
                        .collect();
                    comment_parts.sort();
                    for part in comment_parts {
                        if out.len() >= max_bytes {
                            break;
                        }
                        if let Ok(entry) = archive.by_name(&part) {
                            if is_zip_bomb(entry.size(), entry.compressed_size(), max_bytes) {
                                continue;
                            }
                            let mut bytes = Vec::new();
                            let cap = max_bytes.saturating_sub(out.len()).saturating_add(4096);
                            if entry.take(cap as u64).read_to_end(&mut bytes).is_ok() {
                                if let Ok(txt) = extract_xml_text(&bytes, "xlsx") {
                                    if !txt.is_empty() {
                                        if !out.is_empty() {
                                            out.push('\n');
                                        }
                                        out.push_str("--- [单元格批注] ---\n");
                                        out.push_str(&txt);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    truncate_utf8(&mut out, max_bytes);
    ok_response(out.trim().to_string(), "calamine", Some(names.len()))
}

/// Parses an official MS-DOC (Word 97-2003 OLE2) FIB + `0Table`/`1Table` + `Clx` (`PlcPcd`)
/// Piece Table to extract clean body/header/footnote/textbox text in exact reading order,
/// stripping hidden field instructions (`HYPERLINK`, `TOC`, `PAGEREF`) and binary garbage.
fn parse_msdoc_piece_table(
    wdoc: &[u8],
    table: &[u8],
    max_bytes: usize,
) -> Result<String, &'static str> {
    if wdoc.len() < 68 {
        return Err("WordDocument stream too small for FIB");
    }
    let w_ident = u16::from_le_bytes([wdoc[0], wdoc[1]]);
    if w_ident != 0xA5EC && w_ident != 0xA5DC {
        return Err("not a Word 97-2003 FIB signature");
    }
    let flags = u16::from_le_bytes([wdoc[10], wdoc[11]]);
    if (flags & 0x0100) != 0 {
        return Err("encrypted");
    }

    // Walk variable-length FIB sections per [MS-DOC] 2.5.1:
    // FibBase (32 B) -> csw (2 B) + FibRgW (csw*2) -> cslw (2 B) + FibRgLw (cslw*4)
    // -> cbRgFcLcb (2 B) + FibRgFcLcb (cbRgFcLcb*8)
    let mut off = 32usize;
    if off + 2 > wdoc.len() {
        return Err("truncated FIB csw");
    }
    let csw = u16::from_le_bytes([wdoc[off], wdoc[off + 1]]) as usize;
    off = off.saturating_add(2).saturating_add(csw.saturating_mul(2));

    if off + 2 > wdoc.len() {
        return Err("truncated FIB cslw");
    }
    let cslw = u16::from_le_bytes([wdoc[off], wdoc[off + 1]]) as usize;
    let fib_rglw_off = off + 2;
    off = fib_rglw_off.saturating_add(cslw.saturating_mul(4));
    if off > wdoc.len() {
        return Err("truncated FibRgLw");
    }

    let read_lw = |idx: usize| -> u32 {
        if idx < cslw {
            let p = fib_rglw_off + idx * 4;
            u32::from_le_bytes([wdoc[p], wdoc[p + 1], wdoc[p + 2], wdoc[p + 3]])
        } else {
            0
        }
    };
    let ccp_text = read_lw(3);
    let ccp_ftn = read_lw(4);
    let ccp_hdd = read_lw(5);
    let ccp_atn = read_lw(7);
    let ccp_edn = read_lw(8);
    let ccp_txbx = read_lw(9);
    let ccp_hdr_txbx = read_lw(10);
    let total_ccp = ccp_text
        .saturating_add(ccp_ftn)
        .saturating_add(ccp_hdd)
        .saturating_add(ccp_atn)
        .saturating_add(ccp_edn)
        .saturating_add(ccp_txbx)
        .saturating_add(ccp_hdr_txbx);

    if off + 2 > wdoc.len() {
        return Err("truncated FIB cbRgFcLcb");
    }
    let cb_rg_fc_lcb = u16::from_le_bytes([wdoc[off], wdoc[off + 1]]) as usize;
    let fc_lcb_off = off + 2;
    // Entry 33 in FibRgFcLcb97 is (fcClx, lcbClx) at byte offset 33 * 8 = 264.
    if cb_rg_fc_lcb <= 33 || fc_lcb_off + 34 * 8 > wdoc.len() {
        return Err("FIB missing fcClx/lcbClx");
    }
    let clx_entry = fc_lcb_off + 33 * 8;
    let fc_clx = u32::from_le_bytes([
        wdoc[clx_entry],
        wdoc[clx_entry + 1],
        wdoc[clx_entry + 2],
        wdoc[clx_entry + 3],
    ]) as usize;
    let lcb_clx = u32::from_le_bytes([
        wdoc[clx_entry + 4],
        wdoc[clx_entry + 5],
        wdoc[clx_entry + 6],
        wdoc[clx_entry + 7],
    ]) as usize;
    if lcb_clx < 16 || fc_clx.saturating_add(lcb_clx) > table.len() {
        return Err("invalid Clx range in table stream");
    }

    let clx = &table[fc_clx..fc_clx + lcb_clx];
    let mut pos = 0usize;
    let mut pcdt_slice: Option<&[u8]> = None;
    while pos < clx.len() {
        let clxt = clx[pos];
        pos += 1;
        if clxt == 0x01 {
            // Prc (Grpprl): 2-byte length prefix
            if pos + 2 > clx.len() {
                break;
            }
            let cb_grpprl = u16::from_le_bytes([clx[pos], clx[pos + 1]]) as usize;
            pos = pos.saturating_add(2).saturating_add(cb_grpprl);
        } else if clxt == 0x02 {
            // Pcdt: 4-byte length prefix followed by PlcPcd
            if pos + 4 > clx.len() {
                break;
            }
            let lcb =
                u32::from_le_bytes([clx[pos], clx[pos + 1], clx[pos + 2], clx[pos + 3]]) as usize;
            pos += 4;
            if lcb >= 16 && pos.saturating_add(lcb) <= clx.len() {
                pcdt_slice = Some(&clx[pos..pos + lcb]);
            }
            break;
        } else {
            break;
        }
    }

    let plc = pcdt_slice.ok_or("Clx missing Pcdt piece table")?;
    if plc.len() < 16 || !(plc.len() - 4).is_multiple_of(12) {
        return Err("malformed PlcPcd size");
    }
    let piece_count = (plc.len() - 4) / 12;
    let pcd_base = (piece_count + 1) * 4;

    let mut raw_chars: Vec<char> = Vec::new();
    let max_chars = max_bytes.saturating_mul(2).min(2_000_000);

    for k in 0..piece_count {
        if raw_chars.len() >= max_chars {
            break;
        }
        let cp_start =
            u32::from_le_bytes([plc[k * 4], plc[k * 4 + 1], plc[k * 4 + 2], plc[k * 4 + 3]]);
        let cp_end = u32::from_le_bytes([
            plc[(k + 1) * 4],
            plc[(k + 1) * 4 + 1],
            plc[(k + 1) * 4 + 2],
            plc[(k + 1) * 4 + 3],
        ]);
        if cp_end <= cp_start {
            continue;
        }
        if total_ccp > 0 && cp_start >= total_ccp {
            break;
        }
        let effective_end = if total_ccp > 0 {
            cp_end.min(total_ccp)
        } else {
            cp_end
        };
        let char_len = (effective_end - cp_start) as usize;

        let pcd_off = pcd_base + k * 8;
        let fc_raw = u32::from_le_bytes([
            plc[pcd_off + 2],
            plc[pcd_off + 3],
            plc[pcd_off + 4],
            plc[pcd_off + 5],
        ]);
        let compressed = (fc_raw & 0x4000_0000) != 0;
        let fc_val = (fc_raw & 0x3FFF_FFFF) as usize;

        if compressed {
            let byte_off = fc_val / 2;
            let byte_end = byte_off.saturating_add(char_len).min(wdoc.len());
            if byte_off < byte_end {
                let (decoded, _, _) = encoding_rs::WINDOWS_1252.decode(&wdoc[byte_off..byte_end]);
                raw_chars.extend(decoded.chars().take(max_chars - raw_chars.len()));
            }
        } else {
            let byte_off = fc_val;
            let byte_len = char_len.saturating_mul(2);
            let byte_end = byte_off.saturating_add(byte_len).min(wdoc.len());
            if byte_off + 2 <= byte_end {
                let units: Vec<u16> = wdoc[byte_off..byte_end]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                for ch in std::char::decode_utf16(units) {
                    if raw_chars.len() >= max_chars {
                        break;
                    }
                    if let Ok(c) = ch {
                        raw_chars.push(c);
                    }
                }
            }
        }
    }

    // Clean Word special control characters and strip field instruction codes
    // (0x0013 FieldBegin .. 0x0014 FieldSep = hidden instruction; 0x0014 .. 0x0015 = visible text).
    let mut out = String::with_capacity(raw_chars.len().min(max_bytes));
    let mut field_instr_depth = 0u32;
    let mut field_vis_stack: Vec<bool> = Vec::new();
    let mut prev_was_cell = false;

    for ch in raw_chars {
        if out.len() >= max_bytes {
            break;
        }
        match ch as u32 {
            0x0013 => {
                field_vis_stack.push(false);
                field_instr_depth += 1;
            }
            0x0014 => {
                if let Some(in_vis) = field_vis_stack.last_mut() {
                    if !*in_vis {
                        *in_vis = true;
                        field_instr_depth = field_instr_depth.saturating_sub(1);
                    }
                }
            }
            0x0015 => {
                if let Some(was_vis) = field_vis_stack.pop() {
                    if !was_vis {
                        field_instr_depth = field_instr_depth.saturating_sub(1);
                    }
                }
            }
            _ if field_instr_depth > 0 => {}
            0x000B..=0x000D => {
                prev_was_cell = false;
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            0x0007 => {
                if prev_was_cell {
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    prev_was_cell = false;
                } else {
                    if !out.is_empty() && !out.ends_with('\n') && !out.ends_with("  |  ") {
                        out.push_str("  |  ");
                    }
                    prev_was_cell = true;
                }
            }
            0x0009 => {
                prev_was_cell = false;
                out.push('\t');
            }
            c if c < 0x0020 || c == 0xFEFF || c == 0xFFFD => {}
            _ => {
                prev_was_cell = false;
                out.push(ch);
            }
        }
    }

    let cleaned = out
        .lines()
        .map(|l| l.trim_end_matches("  |  ").trim_end())
        .collect::<Vec<_>>()
        .join("\n");
    let trimmed = cleaned.trim().to_string();
    if trimmed.is_empty() {
        Err("piece table produced empty text")
    } else {
        Ok(trimmed)
    }
}

fn extract_ole_doc(path: &Path, max_bytes: usize) -> ExtractResponse {
    let mut comp = match cfb::open(path) {
        Ok(c) => c,
        Err(err) => return err_response("parse", format!("invalid OLE2 document: {err}")),
    };
    let mut stream_bytes = Vec::new();
    let stream_cap = (max_bytes.saturating_mul(4)).max(16 * 1024 * 1024) as u64;
    let read_ok = comp
        .open_stream("/WordDocument")
        .or_else(|_| comp.open_stream("WordDocument"))
        .and_then(|s| s.take(stream_cap).read_to_end(&mut stream_bytes));
    if read_ok.is_err() || stream_bytes.is_empty() {
        return err_response("parse", "OLE2 document missing WordDocument stream");
    }

    // 1. Primary path: genuine MS-DOC FIB + 0Table/1Table + Clx Piece Table parser.
    if stream_bytes.len() >= 12 {
        let flags = u16::from_le_bytes([stream_bytes[10], stream_bytes[11]]);
        let table_name = if (flags & 0x0200) != 0 {
            "1Table"
        } else {
            "0Table"
        };
        let mut table_bytes = Vec::new();
        let has_table = comp
            .open_stream(format!("/{table_name}"))
            .or_else(|_| comp.open_stream(table_name))
            .and_then(|s| s.take(stream_cap).read_to_end(&mut table_bytes))
            .is_ok();
        if has_table && !table_bytes.is_empty() {
            match parse_msdoc_piece_table(&stream_bytes, &table_bytes, max_bytes) {
                Ok(mut text) => {
                    truncate_utf8(&mut text, max_bytes);
                    return ok_response(text, "ole2-doc-piecetable", Some(1));
                }
                Err("encrypted") => {
                    return err_response("encrypted", "password-protected OLE2 Word document");
                }
                Err(_) => {}
            }
        }
    }

    // 2. Fallback for non-standard legacy WPS binary streams or malformed FIB.
    let mut text = extract_ole_readable_runs(&stream_bytes, max_bytes);
    truncate_utf8(&mut text, max_bytes);
    if text.trim().is_empty() {
        return err_response(
            "parse",
            "no readable text found in legacy Word/WPS document",
        );
    }
    ok_response(text, "ole2-doc", Some(1))
}

fn extract_ole_ppt(path: &Path, max_bytes: usize) -> ExtractResponse {
    let mut comp = match cfb::open(path) {
        Ok(c) => c,
        Err(err) => return err_response("parse", format!("invalid OLE2 presentation: {err}")),
    };
    let mut stream_bytes = Vec::new();
    let read_ok = comp
        .open_stream("/PowerPoint Document")
        .or_else(|_| comp.open_stream("PowerPoint Document"))
        .and_then(|s| {
            s.take((max_bytes.saturating_mul(2)) as u64)
                .read_to_end(&mut stream_bytes)
        });
    if read_ok.is_err() || stream_bytes.is_empty() {
        return err_response(
            "parse",
            "OLE2 presentation missing PowerPoint Document stream",
        );
    }

    // Parse MS-PPT binary record headers: Slide containers (0x03EE), TextCharsAtom (0x0FA0,
    // UTF-16LE), and TextBytesAtom (0x0FA8, ASCII/GB18030).
    let mut out = String::new();
    let mut i = 0usize;
    let n = stream_bytes.len();
    let mut slide_count = 0usize;
    let mut current_slide_has_header = false;

    while i + 8 <= n && out.len() < max_bytes {
        let ver_inst = u16::from_le_bytes([stream_bytes[i], stream_bytes[i + 1]]);
        let rec_type = u16::from_le_bytes([stream_bytes[i + 2], stream_bytes[i + 3]]);
        let rec_len = u32::from_le_bytes([
            stream_bytes[i + 4],
            stream_bytes[i + 5],
            stream_bytes[i + 6],
            stream_bytes[i + 7],
        ]) as usize;
        let is_container = (ver_inst & 0x000F) == 0x000F;
        i += 8;
        if is_container {
            if rec_type == 0x03EE {
                slide_count += 1;
                current_slide_has_header = false;
            }
            continue;
        }
        let end = i.saturating_add(rec_len).min(n);
        let payload = &stream_bytes[i..end];
        let mut extracted_chunk: Option<String> = None;

        if rec_type == 0x0FA0 && payload.len() >= 2 {
            let units: Vec<u16> = payload
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            let s = String::from_utf16_lossy(&units).replace('\r', "\n");
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                extracted_chunk = Some(trimmed.to_string());
            }
        } else if rec_type == 0x0FA8 && !payload.is_empty() {
            let (decoded, _, had_err) = encoding_rs::GB18030.decode(payload);
            let s = if !had_err {
                decoded.into_owned()
            } else {
                let (w, _, _) = encoding_rs::WINDOWS_1252.decode(payload);
                w.into_owned()
            };
            let cleaned = s.replace('\r', "\n");
            let trimmed = cleaned.trim();
            if !trimmed.is_empty() {
                extracted_chunk = Some(trimmed.to_string());
            }
        }

        if let Some(chunk) = extracted_chunk {
            if slide_count > 0 && !current_slide_has_header {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str(&format!("--- [幻灯片 {slide_count}] ---\n"));
                current_slide_has_header = true;
            } else if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&chunk);
        }
        i = end;
    }

    if out.trim().is_empty() {
        out = extract_ole_readable_runs(&stream_bytes, max_bytes);
    }
    truncate_utf8(&mut out, max_bytes);
    if out.trim().is_empty() {
        return err_response("parse", "no readable text found in legacy PowerPoint file");
    }
    ok_response(out, "ole2-ppt", Some(slide_count.max(1)))
}

fn decode_msg_stream_text(raw: &[u8], is_unicode: bool) -> String {
    if is_unicode {
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&units)
            .trim_matches('\0')
            .trim()
            .to_string()
    } else {
        let trimmed = raw.split(|&b| b == 0).next().unwrap_or(raw);
        if let Ok(s) = std::str::from_utf8(trimmed) {
            s.trim().to_string()
        } else {
            let (cow, _, _) = encoding_rs::GB18030.decode(trimmed);
            cow.trim().to_string()
        }
    }
}

fn extract_ole_msg(path: &Path, max_bytes: usize) -> ExtractResponse {
    if let Ok(mut f) = File::open(path) {
        let mut head = [0u8; 32];
        if let Ok(n) = f.read(&mut head) {
            if head[..n].starts_with(b"Inno Setup Messages") {
                return err_response(
                    "unsupported",
                    "Inno Setup installer message file (not an Outlook .msg email)",
                );
            }
        }
    }
    let mut comp = match cfb::open(path) {
        Ok(c) => c,
        Err(err) => return err_response("parse", format!("invalid Outlook MSG file: {err}")),
    };

    let all_streams: Vec<String> = comp
        .walk()
        .filter(|e| e.is_stream())
        .map(|e| e.path().to_string_lossy().into_owned())
        .collect();

    // Detect S/MIME encrypted Outlook MSG (`IPM.Note.SMIME`) honestly as unsupported.
    for name in &all_streams {
        let low = name.to_ascii_lowercase();
        if low.contains("__substg1.0_001a001f") || low.contains("__substg1.0_001a001e") {
            if let Ok(s) = comp.open_stream(name) {
                let mut raw = Vec::new();
                if s.take(512).read_to_end(&mut raw).is_ok() {
                    let cls = decode_msg_stream_text(&raw, low.ends_with("001f"));
                    if cls.to_ascii_uppercase().contains("SMIME") {
                        return err_response(
                            "unsupported",
                            "encrypted S/MIME Outlook MSG cannot be indexed",
                        );
                    }
                }
            }
        }
    }

    let read_prop = |comp: &mut cfb::CompoundFile<File>,
                     streams: &[String],
                     prop_prefix: &str,
                     limit: usize|
     -> Option<String> {
        let u16_pat = format!("__substg1.0_{prop_prefix}001f");
        let ansi_pat = format!("__substg1.0_{prop_prefix}001e");
        let bin_pat = format!("__substg1.0_{prop_prefix}0102");
        for (pat, is_u16) in [(&u16_pat, true), (&ansi_pat, false), (&bin_pat, false)] {
            if let Some(sname) = streams
                .iter()
                .find(|s| s.to_ascii_lowercase().contains(pat.as_str()))
            {
                if let Ok(st) = comp.open_stream(sname) {
                    let mut raw = Vec::new();
                    if st.take(limit as u64).read_to_end(&mut raw).is_ok() && !raw.is_empty() {
                        let txt = decode_msg_stream_text(&raw, is_u16);
                        if !txt.is_empty() {
                            return Some(txt);
                        }
                    }
                }
            }
        }
        None
    };

    let mut out = String::new();
    for (label, prop) in [
        ("Subject", "0037"),
        ("From", "0c1a"),
        ("To", "0e04"),
        ("Cc", "0e03"),
    ] {
        if out.len() >= max_bytes {
            break;
        }
        if let Some(val) = read_prop(&mut comp, &all_streams, prop, 8 * 1024) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(label);
            out.push_str(": ");
            out.push_str(&val);
        }
    }

    let rem = max_bytes.saturating_sub(out.len());
    if rem > 0 {
        if let Some(plain_body) = read_prop(&mut comp, &all_streams, "1000", rem) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&plain_body);
        } else if let Some(html_body) = read_prop(&mut comp, &all_streams, "1013", rem * 2) {
            let stripped = strip_html_tags(&html_body);
            if !stripped.trim().is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(stripped.trim());
            }
        }
    }

    truncate_utf8(&mut out, max_bytes);
    if out.trim().is_empty() {
        return err_response(
            "unsupported",
            "no readable text properties found in MSG file",
        );
    }
    ok_response(out, "ole2-msg", Some(1))
}

fn extract_ole_readable_runs(raw: &[u8], max_bytes: usize) -> String {
    // Prefer UTF-16LE runs (used by Word/WPS for CJK and modern text), plus clean ASCII runs.
    let mut out = String::new();
    let mut run = String::new();

    for chunk in raw.as_chunks::<2>().0 {
        if out.len() >= max_bytes {
            break;
        }
        let u = u16::from_le_bytes(*chunk);
        let ch = char::from_u32(u32::from(u));
        let ok = match ch {
            Some(c) if crate::tokenizer::is_cjk(c) => true,
            Some(c) if c.is_ascii_graphic() || c == ' ' || c == '\t' => true,
            Some('，' | '。' | '：' | '；' | '（' | '）' | '、' | '《' | '》' | '！' | '？') => {
                true
            }
            _ => false,
        };
        if ok {
            if let Some(c) = ch {
                run.push(c);
            }
        } else {
            let trimmed = run.trim();
            let cjk_cnt = trimmed
                .chars()
                .filter(|&c| crate::tokenizer::is_cjk(c))
                .count();
            if cjk_cnt >= 2 || trimmed.len() >= 6 {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(trimmed);
            }
            run.clear();
        }
    }
    let trimmed = run.trim();
    if trimmed
        .chars()
        .filter(|&c| crate::tokenizer::is_cjk(c))
        .count()
        >= 2
        || trimmed.len() >= 6
    {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(trimmed);
    }

    if out.trim().is_empty() {
        // Fallback: extract clean printable ASCII runs for pure-ASCII legacy .doc files.
        let mut ascii_run = String::new();
        for &b in raw {
            if out.len() >= max_bytes {
                break;
            }
            if (0x20..=0x7E).contains(&b) {
                ascii_run.push(b as char);
            } else {
                let t = ascii_run.trim();
                if t.len() >= 6 && t.chars().any(|c| c.is_ascii_alphabetic()) {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t);
                }
                ascii_run.clear();
            }
        }
    }

    out
}

fn decode_charset_bytes(bytes: &[u8], charset: &str) -> String {
    let cs = charset.trim().trim_matches('"').to_ascii_lowercase();
    if cs.is_empty() || cs == "utf-8" || cs == "utf8" {
        if let Ok(s) = std::str::from_utf8(bytes) {
            return s.to_string();
        }
    }
    if let Some(enc) = encoding_rs::Encoding::for_label(cs.as_bytes()) {
        let (cow, _, _) = enc.decode(bytes);
        return cow.into_owned();
    }
    let (cow, _, _) = encoding_rs::GB18030.decode(bytes);
    cow.into_owned()
}

fn decode_base64_loose(input: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => continue,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    out
}

fn decode_quoted_printable(input: &str, underscore_as_space: bool) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            if i + 2 < bytes.len() && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                i += 3;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < bytes.len() {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push(((h << 4) | l) as u8);
                    i += 3;
                    continue;
                }
            }
        }
        if underscore_as_space && bytes[i] == b'_' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    out
}

/// Decodes RFC 2047 MIME header encoded-words (`=?UTF-8?B?...?=` / `=?GB18030?Q?...?=`).
fn decode_rfc2047_header(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    let mut prev_was_encoded = false;
    while let Some(start) = rest.find("=?") {
        let prefix = &rest[..start];
        if !(prev_was_encoded && prefix.chars().all(|c| c.is_ascii_whitespace())) {
            out.push_str(prefix);
        }
        let after = &rest[start + 2..];
        let Some(q1) = after.find('?') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let charset = &after[..q1];
        let after_cs = &after[q1 + 1..];
        let Some(q2) = after_cs.find('?') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let enc = &after_cs[..q2];
        let after_enc = &after_cs[q2 + 1..];
        let Some(end) = after_enc.find("?=") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let payload = &after_enc[..end];
        let decoded_bytes = match enc.to_ascii_uppercase().as_str() {
            "B" => decode_base64_loose(payload),
            "Q" => decode_quoted_printable(payload, true),
            _ => payload.as_bytes().to_vec(),
        };
        out.push_str(&decode_charset_bytes(&decoded_bytes, charset));
        rest = &after_enc[end + 2..];
        prev_was_encoded = true;
    }
    out.push_str(rest);
    out
}

fn parse_mime_headers(header_block: &str) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in header_block.lines() {
        let line = line.trim_end_matches('\r');
        if (line.starts_with(' ') || line.starts_with('\t')) && !headers.is_empty() {
            if let Some(last) = headers.last_mut() {
                last.1.push(' ');
                last.1.push_str(line.trim());
            }
        } else if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    headers
}

fn extract_header_param(header_val: &str, param_name: &str) -> Option<String> {
    let low = header_val.to_ascii_lowercase();
    let pat = format!("{param_name}=");
    let pos = low.find(&pat)?;
    let tail = header_val[pos + pat.len()..].trim_start();
    if let Some(quoted) = tail.strip_prefix('"') {
        let end = quoted.find('"').unwrap_or(quoted.len());
        Some(quoted[..end].to_string())
    } else {
        let end = tail
            .find([';', ' ', '\t', '\r', '\n'])
            .unwrap_or(tail.len());
        Some(tail[..end].trim().to_string())
    }
}

fn split_headers_and_body(raw: &str) -> (&str, &str) {
    if let Some(pos) = raw.find("\r\n\r\n") {
        (&raw[..pos], &raw[pos + 4..])
    } else if let Some(pos) = raw.find("\n\n") {
        (&raw[..pos], &raw[pos + 2..])
    } else {
        (raw, "")
    }
}

fn extract_mime_part_text(
    part_raw: &str,
    out: &mut String,
    max_bytes: usize,
    depth: usize,
    saw_encrypted: &mut bool,
) {
    if depth > 4 || out.len() >= max_bytes {
        return;
    }
    let (hdr_str, body_str) = split_headers_and_body(part_raw);
    let headers = parse_mime_headers(hdr_str);
    let content_type = headers
        .iter()
        .find(|(k, _)| k == "content-type")
        .map(|(_, v)| v.as_str())
        .unwrap_or("text/plain; charset=utf-8");
    let ct_low = content_type.to_ascii_lowercase();
    let transfer_enc = headers
        .iter()
        .find(|(k, _)| k == "content-transfer-encoding")
        .map(|(_, v)| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let disposition = headers
        .iter()
        .find(|(k, _)| k == "content-disposition")
        .map(|(_, v)| v.to_ascii_lowercase())
        .unwrap_or_default();

    if ct_low.contains("multipart/encrypted") || ct_low.contains("application/pkcs7-mime") {
        *saw_encrypted = true;
        return;
    }

    if ct_low.starts_with("multipart/") {
        if let Some(boundary) = extract_header_param(content_type, "boundary") {
            let delim = format!("--{boundary}");
            for chunk in body_str.split(&delim).skip(1) {
                let trimmed = chunk.trim_start_matches(['\r', '\n']);
                if trimmed.starts_with("--") {
                    break;
                }
                extract_mime_part_text(trimmed, out, max_bytes, depth + 1, saw_encrypted);
                if out.len() >= max_bytes {
                    break;
                }
            }
        }
        return;
    }

    // Skip binary attachments (images, PDFs, zip blobs) so base64 payloads never pollute FTS.
    if disposition.starts_with("attachment")
        || !(ct_low.starts_with("text/plain") || ct_low.starts_with("text/html"))
    {
        return;
    }

    let charset = extract_header_param(content_type, "charset").unwrap_or_default();
    let decoded_bytes = match transfer_enc.as_str() {
        "base64" => decode_base64_loose(body_str),
        "quoted-printable" => decode_quoted_printable(body_str, false),
        _ => body_str.as_bytes().to_vec(),
    };
    let mut text = decode_charset_bytes(&decoded_bytes, &charset);
    if ct_low.starts_with("text/html") {
        text = strip_html_tags(&text);
    }
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(trimmed);
    }
}

fn extract_eml(path: &Path, max_bytes: usize) -> ExtractResponse {
    let raw_bytes = match File::open(path) {
        Ok(f) => {
            let mut buf = Vec::new();
            let cap = (max_bytes.saturating_mul(4)).min(8 * 1024 * 1024) as u64;
            if f.take(cap).read_to_end(&mut buf).is_err() {
                return err_response("io", "read eml file failed");
            }
            buf
        }
        Err(err) => return err_response("io", format!("open eml failed: {err}")),
    };
    let raw_latin = String::from_utf8_lossy(&raw_bytes);
    let (hdr_str, _) = split_headers_and_body(&raw_latin);
    let headers = parse_mime_headers(hdr_str);

    let mut out = String::new();
    for (key, label) in [
        ("subject", "Subject"),
        ("from", "From"),
        ("to", "To"),
        ("cc", "Cc"),
        ("date", "Date"),
    ] {
        if let Some((_, val)) = headers.iter().find(|(k, _)| k == key) {
            let decoded = decode_rfc2047_header(val);
            if !decoded.trim().is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(label);
                out.push_str(": ");
                out.push_str(decoded.trim());
            }
        }
    }

    let mut saw_encrypted = false;
    extract_mime_part_text(&raw_latin, &mut out, max_bytes, 0, &mut saw_encrypted);

    truncate_utf8(&mut out, max_bytes);
    if out.trim().is_empty() {
        if saw_encrypted {
            return err_response("unsupported", "encrypted S/MIME email cannot be indexed");
        }
        return err_response("unsupported", "no readable text found in EML email");
    }
    ok_response(out.trim().to_string(), "eml", Some(1))
}

fn extract_ipynb(path: &Path, max_bytes: usize) -> ExtractResponse {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) => return err_response("io", format!("open ipynb failed: {err}")),
    };
    let mut raw = Vec::new();
    if file
        .take((max_bytes.saturating_mul(2)) as u64)
        .read_to_end(&mut raw)
        .is_err()
    {
        return err_response("io", "read ipynb failed");
    }
    let val: serde_json::Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(err) => return err_response("parse", format!("invalid ipynb JSON: {err}")),
    };
    let Some(cells) = val.get("cells").and_then(serde_json::Value::as_array) else {
        return err_response("parse", "ipynb missing cells array");
    };
    let mut out = String::new();
    for cell in cells {
        if out.len() >= max_bytes {
            break;
        }
        if let Some(src) = cell.get("source") {
            match src {
                serde_json::Value::Array(lines) => {
                    for line in lines {
                        if let Some(s) = line.as_str() {
                            out.push_str(s);
                        }
                    }
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                serde_json::Value::String(s) => {
                    out.push_str(s);
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                _ => {}
            }
        }
    }
    truncate_utf8(&mut out, max_bytes);
    ok_response(out.trim().to_string(), "ipynb", Some(cells.len()))
}

fn extract_sqlite(path: &Path, max_bytes: usize) -> ExtractResponse {
    use rusqlite::{Connection, OpenFlags};

    let conn = match Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(c) => c,
        Err(err) => return err_response("parse", format!("open sqlite failed: {err}")),
    };

    // Guard against recursively indexing a WispSeek index database.
    let is_self_index: bool = conn
        .query_row(
            "SELECT 1 FROM meta WHERE key = 'tokenizer_version' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if is_self_index {
        return err_response("unsupported", "skipping WispSeek index database");
    }

    let mut tables = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for t in rows.flatten() {
                tables.push(t);
            }
        }
    }
    if tables.is_empty() {
        return err_response("parse", "sqlite database has no user tables");
    }

    let mut out = String::new();
    for table in &tables {
        if out.len() >= max_bytes {
            break;
        }
        let quoted = format!("\"{}\"", table.replace('"', "\"\""));
        out.push_str("[table] ");
        out.push_str(table);
        out.push('\n');

        let sql = format!("SELECT * FROM {quoted} LIMIT 500");
        let Ok(mut stmt) = conn.prepare(&sql) else {
            continue;
        };
        let col_count = stmt.column_count();
        let col_names: Vec<String> = (0..col_count)
            .filter_map(|i| stmt.column_name(i).ok().map(str::to_string))
            .collect();
        if !col_names.is_empty() {
            out.push_str(&col_names.join(" | "));
            out.push('\n');
        }
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(row)) = rows.next() {
                if out.len() >= max_bytes {
                    break;
                }
                let mut cells = Vec::new();
                for idx in 0..col_count {
                    match row.get_ref(idx) {
                        Ok(rusqlite::types::ValueRef::Text(bytes)) => {
                            if let Ok(s) = std::str::from_utf8(bytes) {
                                let t = s.trim();
                                if !t.is_empty() {
                                    cells.push(t.to_string());
                                }
                            }
                        }
                        Ok(rusqlite::types::ValueRef::Integer(n)) => cells.push(n.to_string()),
                        Ok(rusqlite::types::ValueRef::Real(f)) => cells.push(f.to_string()),
                        _ => {}
                    }
                }
                if !cells.is_empty() {
                    out.push_str(&cells.join(" "));
                    out.push('\n');
                }
            }
        };
    }
    truncate_utf8(&mut out, max_bytes);
    ok_response(out.trim().to_string(), "sqlite", Some(tables.len()))
}

fn decompress_palmdoc_lz77(src: &[u8], out: &mut Vec<u8>, cap: usize) {
    let mut i = 0usize;
    let n = src.len();
    while i < n && out.len() < cap {
        let b = src[i];
        i += 1;
        match b {
            0x00 | 0x09..=0x7F => out.push(b),
            0x01..=0x08 => {
                let count = usize::from(b);
                let end = (i + count).min(n);
                let take = (cap - out.len()).min(end - i);
                out.extend_from_slice(&src[i..i + take]);
                i = end;
            }
            0x80..=0xBF => {
                if i >= n {
                    break;
                }
                let b2 = src[i];
                i += 1;
                let pair = ((u16::from(b) << 8) | u16::from(b2)) & 0x3FFF;
                let dist = usize::from(pair >> 3);
                let len = usize::from((pair & 0x07) + 3);
                if dist == 0 || dist > out.len() {
                    continue;
                }
                for _ in 0..len {
                    if out.len() >= cap {
                        break;
                    }
                    let ch = out[out.len() - dist];
                    out.push(ch);
                }
            }
            0xC0..=0xFF => {
                out.push(b' ');
                if out.len() < cap {
                    out.push(b ^ 0x80);
                }
            }
        }
    }
}

fn extract_mobi(path: &Path, max_bytes: usize) -> ExtractResponse {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) => return err_response("io", format!("open mobi failed: {err}")),
    };
    let mut raw = Vec::new();
    if file
        .take((max_bytes.saturating_mul(3).max(4 * 1024 * 1024)) as u64)
        .read_to_end(&mut raw)
        .is_err()
    {
        return err_response("io", "read mobi failed");
    }
    if raw.len() < 86 {
        return err_response("parse", "file too small to be a valid MOBI/PalmDOC ebook");
    }
    let rec_count = u16::from_be_bytes([raw[76], raw[77]]) as usize;
    if rec_count < 2 || 78 + rec_count * 8 > raw.len() {
        return err_response("parse", "invalid PDB record table in MOBI file");
    }
    let mut offsets = Vec::with_capacity(rec_count);
    for r in 0..rec_count {
        let base = 78 + r * 8;
        let off =
            u32::from_be_bytes([raw[base], raw[base + 1], raw[base + 2], raw[base + 3]]) as usize;
        offsets.push(off);
    }
    let rec0_start = offsets[0];
    let rec0_end = offsets[1].min(raw.len());
    if rec0_start + 16 > rec0_end {
        return err_response("parse", "invalid PalmDOC record 0 header");
    }
    let compression = u16::from_be_bytes([raw[rec0_start], raw[rec0_start + 1]]);
    let text_rec_count = (u16::from_be_bytes([raw[rec0_start + 8], raw[rec0_start + 9]]) as usize)
        .min(rec_count - 1);
    if compression != 1 && compression != 2 {
        return err_response(
            "unsupported",
            format!("MOBI compression mode {compression} (e.g. HuffCDIC/DRM) is not supported"),
        );
    }

    let mut html_bytes = Vec::new();
    let cap = max_bytes.saturating_mul(2);
    for idx in 1..=text_rec_count {
        if html_bytes.len() >= cap {
            break;
        }
        let start = offsets[idx];
        let end = if idx + 1 < offsets.len() {
            offsets[idx + 1].min(raw.len())
        } else {
            raw.len()
        };
        if start >= end {
            continue;
        }
        let slice = &raw[start..end];
        if compression == 1 {
            let take = (cap - html_bytes.len()).min(slice.len());
            html_bytes.extend_from_slice(&slice[..take]);
        } else {
            decompress_palmdoc_lz77(slice, &mut html_bytes, cap);
        }
    }

    let decoded = decode_bytes(&html_bytes)
        .map(|(t, _)| t)
        .unwrap_or_else(|_| String::from_utf8_lossy(&html_bytes).into_owned());
    let mut text = strip_html_tags(&decoded);
    truncate_utf8(&mut text, max_bytes);
    if text.trim().is_empty() {
        return err_response("parse", "no readable text extracted from MOBI file");
    }
    ok_response(text, "mobi", Some(text_rec_count))
}

fn extract_chm(path: &Path, max_bytes: usize) -> ExtractResponse {
    // Prefer external 7z plugin when available because standard CHM archives use LZX compression.
    if let Some((plugin_exe, true)) = find_external_archive_plugin() {
        if let Ok(list_out) = background_command(&plugin_exe)
            .args(["l", "-slt", "-ba"])
            .arg(path)
            .output()
        {
            if list_out.status.success() {
                let listing = if let Ok(utf8) = std::str::from_utf8(&list_out.stdout) {
                    std::borrow::Cow::Borrowed(utf8)
                } else {
                    let (gb, _, had_errors) = encoding_rs::GB18030.decode(&list_out.stdout);
                    if !had_errors {
                        gb
                    } else {
                        String::from_utf8_lossy(&list_out.stdout)
                    }
                };
                let mut html_entries = Vec::new();
                for line in listing.lines() {
                    if let Some(p) = line.strip_prefix("Path = ") {
                        let low = p.trim().to_ascii_lowercase();
                        if low.ends_with(".htm") || low.ends_with(".html") || low.ends_with(".txt")
                        {
                            html_entries.push(p.trim().to_string());
                        }
                    }
                }
                let mut out = String::new();
                for entry in html_entries.into_iter().take(64) {
                    if out.len() >= max_bytes {
                        break;
                    }
                    if let Ok(ex) = background_command(&plugin_exe)
                        .args(["x", "-so", "-y"])
                        .arg(path)
                        .arg(&entry)
                        .output()
                    {
                        if ex.status.success() && !ex.stdout.is_empty() {
                            let decoded =
                                decode_bytes(&ex.stdout)
                                    .map(|(t, _)| t)
                                    .unwrap_or_else(|_| {
                                        String::from_utf8_lossy(&ex.stdout).into_owned()
                                    });
                            let clean = strip_html_tags(&decoded);
                            if !clean.is_empty() {
                                if !out.is_empty() {
                                    out.push('\n');
                                }
                                out.push_str(&clean);
                            }
                        }
                    }
                }
                if !out.trim().is_empty() {
                    truncate_utf8(&mut out, max_bytes);
                    return ok_response(out, "chm-7z", Some(1));
                }
            }
        }
    }

    // Pure-Rust fallback: verify ITSF header and extract uncompressed UTF-8/HTML text runs.
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) => return err_response("io", format!("open chm failed: {err}")),
    };
    let mut raw = Vec::new();
    if file
        .take((max_bytes.saturating_mul(2)) as u64)
        .read_to_end(&mut raw)
        .is_err()
    {
        return err_response("io", "read chm failed");
    }
    if !raw.starts_with(b"ITSF") {
        return err_response("parse", "invalid CHM header (missing ITSF magic)");
    }
    let lossy = String::from_utf8_lossy(&raw);
    let mut out = String::new();
    let mut cur = String::new();
    for ch in lossy.chars() {
        if crate::tokenizer::is_cjk(ch)
            || ch.is_ascii_graphic()
            || ch == ' '
            || ch == '\n'
            || ch == '\r'
            || ch == '\t'
        {
            cur.push(ch);
        } else {
            let trimmed = strip_html_tags(cur.trim());
            if trimmed.chars().count() >= 8 {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&trimmed);
                if out.len() >= max_bytes {
                    break;
                }
            }
            cur.clear();
        }
    }
    let tail = strip_html_tags(cur.trim());
    if tail.chars().count() >= 8 && out.len() < max_bytes {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&tail);
    }
    truncate_utf8(&mut out, max_bytes);
    if out.trim().is_empty() {
        return err_response(
            "unsupported",
            "LZX-compressed CHM requires optional 7z.exe plugin in plugins/ or PATH",
        );
    }
    ok_response(out, "chm", Some(1))
}

fn extract_rtf(path: &Path, max_bytes: usize) -> ExtractResponse {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) => return err_response("io", format!("open rtf file failed: {err}")),
    };
    let mut raw = Vec::new();
    if file
        .take(max_bytes.saturating_mul(2) as u64)
        .read_to_end(&mut raw)
        .is_err()
    {
        return err_response("io", "read rtf file failed");
    }
    if !raw.starts_with(b"{\\rtf") {
        return err_response("parse", "invalid RTF header");
    }
    let mut text = strip_rtf_controls(&raw);
    truncate_utf8(&mut text, max_bytes);
    ok_response(text, "rtf", Some(1))
}

fn strip_html_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut in_tag = false;
    let mut in_script_or_style = false;
    let mut tag_buf = String::new();

    for ch in html.chars() {
        if ch == '<' {
            in_tag = true;
            tag_buf.clear();
            continue;
        }
        if ch == '>' && in_tag {
            in_tag = false;
            let t = tag_buf.trim().to_ascii_lowercase();
            if t.starts_with("script") || t.starts_with("style") {
                in_script_or_style = true;
            } else if t.starts_with("/script") || t.starts_with("/style") {
                in_script_or_style = false;
            } else if matches!(
                t.split_whitespace().next().unwrap_or(""),
                "p" | "/p" | "br" | "br/" | "div" | "/div" | "h1" | "h2" | "h3" | "li" | "tr"
            ) && !out.ends_with('\n')
            {
                out.push('\n');
            }
            continue;
        }
        if in_tag {
            tag_buf.push(ch);
        } else if !in_script_or_style {
            out.push(ch);
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .trim()
        .to_string()
}

fn rtf_encoding_for_codepage(cpg: u32) -> &'static encoding_rs::Encoding {
    match cpg {
        936 | 54936 => encoding_rs::GB18030,
        950 => encoding_rs::BIG5,
        932 => encoding_rs::SHIFT_JIS,
        949 => encoding_rs::EUC_KR,
        65001 => encoding_rs::UTF_8,
        1250 => encoding_rs::WINDOWS_1250,
        1251 => encoding_rs::WINDOWS_1251,
        1252 => encoding_rs::WINDOWS_1252,
        1253 => encoding_rs::WINDOWS_1253,
        1254 => encoding_rs::WINDOWS_1254,
        1255 => encoding_rs::WINDOWS_1255,
        1256 => encoding_rs::WINDOWS_1256,
        1257 => encoding_rs::WINDOWS_1257,
        1258 => encoding_rs::WINDOWS_1258,
        _ => encoding_rs::GB18030,
    }
}

fn flush_rtf_hex_bytes(hex_buf: &mut Vec<u8>, cpg: u32, out: &mut String) {
    if hex_buf.is_empty() {
        return;
    }
    let enc = if cpg == 0 {
        // Auto-detect GB18030 for CJK byte pairs when \ansicpg is omitted.
        let (dec, _, had_err) = encoding_rs::GB18030.decode(hex_buf);
        if !had_err && dec.chars().any(crate::tokenizer::is_cjk) {
            out.push_str(&dec);
            hex_buf.clear();
            return;
        }
        encoding_rs::WINDOWS_1252
    } else {
        rtf_encoding_for_codepage(cpg)
    };
    let (decoded, _, _) = enc.decode(hex_buf);
    out.push_str(&decoded);
    hex_buf.clear();
}

fn strip_rtf_controls(raw: &[u8]) -> String {
    let mut out = String::new();
    let mut hex_buf: Vec<u8> = Vec::new();
    let mut i = 0usize;
    let mut skip_depth = 0usize;
    let mut depth = 0usize;
    let mut ansicpg: u32 = 0;
    // Stack of `\ucN` replacement byte counts scoped per `{ ... }` group.
    let mut uc_stack: Vec<usize> = vec![1];
    let mut pending_uc_skip: usize = 0;
    let n = raw.len();

    while i < n {
        match raw[i] {
            b'{' => {
                flush_rtf_hex_bytes(&mut hex_buf, ansicpg, &mut out);
                depth += 1;
                let cur_uc = *uc_stack.last().unwrap_or(&1);
                uc_stack.push(cur_uc);
                i += 1;
                if i + 2 < n && raw[i] == b'\\' && raw[i + 1] == b'*' && skip_depth == 0 {
                    skip_depth = depth;
                }
            }
            b'}' => {
                flush_rtf_hex_bytes(&mut hex_buf, ansicpg, &mut out);
                if skip_depth == depth {
                    skip_depth = 0;
                }
                depth = depth.saturating_sub(1);
                if uc_stack.len() > 1 {
                    uc_stack.pop();
                }
                i += 1;
            }
            b'\\' => {
                i += 1;
                if i >= n {
                    break;
                }
                match raw[i] {
                    b'\\' | b'{' | b'}' => {
                        flush_rtf_hex_bytes(&mut hex_buf, ansicpg, &mut out);
                        if pending_uc_skip > 0 {
                            pending_uc_skip -= 1;
                        } else if skip_depth == 0 {
                            out.push(raw[i] as char);
                        }
                        i += 1;
                    }
                    b'~' => {
                        flush_rtf_hex_bytes(&mut hex_buf, ansicpg, &mut out);
                        if skip_depth == 0 {
                            out.push(' ');
                        }
                        i += 1;
                    }
                    b'-' | b'_' => {
                        flush_rtf_hex_bytes(&mut hex_buf, ansicpg, &mut out);
                        if skip_depth == 0 && raw[i] == b'_' {
                            out.push('-');
                        }
                        i += 1;
                    }
                    b'\'' if i + 2 < n => {
                        if pending_uc_skip > 0 {
                            pending_uc_skip -= 1;
                        } else if skip_depth == 0 {
                            if let Ok(hex) = std::str::from_utf8(&raw[i + 1..i + 3]) {
                                if let Ok(val) = u8::from_str_radix(hex, 16) {
                                    hex_buf.push(val);
                                }
                            }
                        }
                        i += 3;
                    }
                    b'u' if i + 1 < n && (raw[i + 1] == b'-' || raw[i + 1].is_ascii_digit()) => {
                        flush_rtf_hex_bytes(&mut hex_buf, ansicpg, &mut out);
                        i += 1;
                        let start = i;
                        if raw[i] == b'-' {
                            i += 1;
                        }
                        while i < n && raw[i].is_ascii_digit() {
                            i += 1;
                        }
                        if skip_depth == 0 {
                            if let Ok(num_str) = std::str::from_utf8(&raw[start..i]) {
                                if let Ok(code) = num_str.parse::<i32>() {
                                    let cp = if code < 0 {
                                        (code + 65536) as u32
                                    } else {
                                        code as u32
                                    };
                                    if let Some(ch) = char::from_u32(cp) {
                                        out.push(ch);
                                    }
                                }
                            }
                            pending_uc_skip = *uc_stack.last().unwrap_or(&1);
                        }
                        if i < n && raw[i] == b' ' {
                            i += 1;
                        }
                    }
                    _ => {
                        flush_rtf_hex_bytes(&mut hex_buf, ansicpg, &mut out);
                        let start = i;
                        while i < n && raw[i].is_ascii_alphabetic() {
                            i += 1;
                        }
                        let word = std::str::from_utf8(&raw[start..i]).unwrap_or("");
                        let num_start = i;
                        if i < n && raw[i] == b'-' {
                            i += 1;
                        }
                        while i < n && raw[i].is_ascii_digit() {
                            i += 1;
                        }
                        let num_val = std::str::from_utf8(&raw[num_start..i])
                            .ok()
                            .and_then(|s| s.parse::<i64>().ok());
                        if i < n && raw[i] == b' ' {
                            i += 1;
                        }

                        if word == "ansicpg" {
                            if let Some(v) = num_val.filter(|&v| v > 0) {
                                ansicpg = v as u32;
                            }
                        } else if word == "uc" {
                            if let Some(v) = num_val.filter(|&v| v >= 0) {
                                if let Some(top) = uc_stack.last_mut() {
                                    *top = (v as usize).min(16);
                                }
                            }
                        } else if word == "bin" {
                            if let Some(v) = num_val.filter(|&v| v > 0) {
                                i = i.saturating_add(v as usize).min(n);
                            }
                        } else if matches!(
                            word,
                            "fonttbl"
                                | "colortbl"
                                | "stylesheet"
                                | "info"
                                | "pict"
                                | "shppict"
                                | "nonshppict"
                                | "object"
                                | "objdata"
                                | "themedata"
                                | "colorschememapping"
                                | "datastore"
                                | "latentstyles"
                                | "listtable"
                                | "listoverridetable"
                                | "rsidtbl"
                                | "generator"
                                | "mmathPr"
                                | "header"
                                | "footer"
                                | "headerl"
                                | "headerr"
                                | "footerl"
                                | "footerr"
                        ) && skip_depth == 0
                        {
                            skip_depth = depth;
                        } else if skip_depth == 0 && matches!(word, "par" | "line" | "row") {
                            out.push('\n');
                        } else if skip_depth == 0 && matches!(word, "tab" | "cell") {
                            out.push('\t');
                        }
                    }
                }
            }
            b'\r' | b'\n' => {
                i += 1;
            }
            b => {
                flush_rtf_hex_bytes(&mut hex_buf, ansicpg, &mut out);
                if pending_uc_skip > 0 {
                    pending_uc_skip -= 1;
                } else if skip_depth == 0 {
                    out.push(b as char);
                }
                i += 1;
            }
        }
    }
    flush_rtf_hex_bytes(&mut hex_buf, ansicpg, &mut out);
    out.trim().to_string()
}

fn extract_xml_text(xml_bytes: &[u8], ext: &str) -> Result<String, String> {
    let mut reader = XmlReader::from_reader(xml_bytes);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut out = String::new();
    let mut capture = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) => {
                let name = e.name();
                let local = local_xml_name(name.as_ref().as_bytes());
                if is_text_element(local, ext) {
                    capture = true;
                }
            }
            Ok(XmlEvent::Empty(ref e)) => {
                let name = e.name();
                let local = local_xml_name(name.as_ref().as_bytes());
                if matches!(local, b"br" | b"cr") && !out.ends_with('\n') {
                    out.push('\n');
                } else if local == b"tab" && !out.ends_with(' ') && !out.ends_with('\n') {
                    out.push(' ');
                }
            }
            Ok(XmlEvent::End(ref e)) => {
                let name = e.name();
                let local = local_xml_name(name.as_ref().as_bytes());
                if is_text_element(local, ext) {
                    capture = false;
                    if ext == "ofd" && !out.ends_with('\n') {
                        out.push('\n');
                    }
                } else if local == b"tc" && matches!(ext, "docx" | "docm") {
                    if !out.ends_with('\n') && !out.ends_with("  |  ") && !out.is_empty() {
                        out.push_str("  |  ");
                    }
                } else if matches!(local, b"p" | b"tr" | b"row" | b"si" | b"br" | b"title")
                    && !out.ends_with('\n')
                {
                    if out.ends_with("  |  ") {
                        out.truncate(out.len() - "  |  ".len());
                    }
                    out.push('\n');
                }
            }
            Ok(XmlEvent::Text(e)) if capture => {
                let raw_txt = e.xml10_content();
                let text = quick_xml::escape::unescape(&raw_txt)
                    .map_err(|err| format!("xml text unescape error: {err}"))?;
                out.push_str(&text);
                if matches!(ext, "xlsx" | "xlsm") {
                    out.push(' ');
                }
            }
            Ok(XmlEvent::GeneralRef(e)) if capture => {
                if let Ok(Some(ch)) = e.resolve_char_ref() {
                    out.push(ch);
                } else {
                    match e.as_ref() {
                        "amp" => out.push('&'),
                        "lt" => out.push('<'),
                        "gt" => out.push('>'),
                        "quot" => out.push('"'),
                        "apos" => out.push('\''),
                        _ => {}
                    }
                }
            }
            Ok(XmlEvent::CData(e)) if capture => {
                out.push_str(&e.xml10_content());
            }
            Ok(XmlEvent::Eof) => break,
            Err(err) => return Err(format!("malformed office XML: {err}")),
            _ => {}
        }
        buf.clear();
    }

    Ok(out.trim().to_string())
}

fn local_xml_name(full: &[u8]) -> &[u8] {
    match full.iter().rposition(|&b| b == b':') {
        Some(idx) => &full[idx + 1..],
        None => full,
    }
}

fn is_text_element(local: &[u8], ext: &str) -> bool {
    match ext {
        "docx" | "docm" => local == b"t",
        "pptx" | "pptm" => local == b"t" || local == b"text",
        "xlsx" | "xlsm" => local == b"t" || local == b"v",
        "odt" | "ods" | "odp" => matches!(local, b"p" | b"h" | b"span" | b"a"),
        "ofd" => local == b"TextCode",
        "xmind" => matches!(local, b"title" | b"plain"),
        _ => local == b"t",
    }
}

/// Extracts embedded text from a PDF file using dynamic PDFium (when `pdfium.dll` is present),
/// falling back cleanly to pure-Rust `lopdf`, and optionally offline WinRT PDF OCR for scanned PDFs.
pub fn extract_pdf(path: &Path, max_bytes: usize) -> ExtractResponse {
    extract_pdf_with_ocr(path, max_bytes, true)
}

/// Extracts PDF text with explicit control over whether scanned/image-only PDFs invoke offline OCR.
pub fn extract_pdf_with_ocr(path: &Path, max_bytes: usize, ocr_enabled: bool) -> ExtractResponse {
    #[cfg(windows)]
    if let Some(Ok((mut pdfium_text, pdfium_pages))) = try_extract_pdf_pdfium(path, max_bytes) {
        if !pdfium_text.trim().is_empty() {
            truncate_utf8(&mut pdfium_text, max_bytes);
            return ok_response(pdfium_text, "pdfium", Some(pdfium_pages));
        }
    }

    let doc = match lopdf::Document::load(path) {
        Ok(d) => d,
        Err(err) => {
            let msg = err.to_string();
            let low = msg.to_ascii_lowercase();
            if low.contains("encrypt") || low.contains("password") || low.contains("decryption") {
                return err_response("encrypted", format!("password-protected PDF: {msg}"));
            }
            return err_response("parse", format!("corrupted or unreadable PDF: {msg}"));
        }
    };

    let pages = doc.get_pages();
    let page_count = pages.len();
    let mut page_nums: Vec<u32> = pages.keys().copied().collect();
    page_nums.sort_unstable();

    let mut out = String::new();
    for page_num in page_nums {
        if out.len() >= max_bytes {
            break;
        }
        if let Ok(text) = doc.extract_text(&[page_num]) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                if page_count > 1 {
                    out.push_str(&format!("--- [第 {page_num} 页] ---\n"));
                }
                out.push_str(trimmed);
            }
        }
    }

    if !out.trim().is_empty() {
        truncate_utf8(&mut out, max_bytes);
        return ok_response(out, "lopdf", Some(page_count));
    }

    if doc.is_encrypted() {
        return err_response(
            "encrypted",
            format!("password-protected PDF ({page_count} page(s))"),
        );
    }

    if !ocr_enabled {
        return err_response(
            "ocr_disabled",
            format!("scanned PDF ({page_count} page(s)): offline OCR disabled"),
        );
    }

    // Automatic offline OCR for scanned/image-only PDFs on Windows via WinRT PdfDocument + OcrEngine.
    #[cfg(windows)]
    if page_count > 0 {
        if let Ok(mut ocr_text) = ocr_pdf_winrt(path, max_bytes) {
            if !ocr_text.trim().is_empty() {
                truncate_utf8(&mut ocr_text, max_bytes);
                return ok_response(ocr_text, "winrt-pdf-ocr", Some(page_count));
            }
        }
    }

    err_response(
        "no_text",
        format!("PDF has {page_count} page(s) with no extractable text"),
    )
}

/// Returns the detected optional `pdfium.dll` path on Windows (or `None` when absent / non-Windows).
pub fn detect_pdfium_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        find_pdfium_dll()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(windows)]
fn find_pdfium_dll() -> Option<PathBuf> {
    if let Ok(env_p) = std::env::var("WISPSEEK_PDFIUM_PATH") {
        let trimmed = env_p.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    if let Some(exe) = current_worker_executable() {
        if let Some(dir) = exe.parent() {
            let direct = dir.join("pdfium.dll");
            if direct.is_file() {
                return Some(direct);
            }
            let plugin = dir.join("plugins").join("pdfium.dll");
            if plugin.is_file() {
                return Some(plugin);
            }
        }
    }
    None
}

#[cfg(windows)]
fn try_extract_pdf_pdfium(
    path: &Path,
    max_bytes: usize,
) -> Option<Result<(String, usize), String>> {
    use core::ffi::c_void;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    let dll_path = find_pdfium_dll()?;
    let bytes = match std::fs::read(path) {
        Ok(b) if !b.is_empty() => b,
        Ok(_) => return Some(Err("empty pdf".to_string())),
        Err(e) => return Some(Err(format!("read pdf failed: {e}"))),
    };

    let wide: Vec<u16> = OsStr::new(&dll_path).encode_wide().chain(Some(0)).collect();
    let module = unsafe { LoadLibraryW(wide.as_ptr()) };
    if module.is_null() {
        return None;
    }

    type FnInit = unsafe extern "C" fn();
    type FnDestroy = unsafe extern "C" fn();
    type FnLoadMem = unsafe extern "C" fn(*const c_void, i32, *const i8) -> *mut c_void;
    type FnCloseDoc = unsafe extern "C" fn(*mut c_void);
    type FnGetPageCount = unsafe extern "C" fn(*mut c_void) -> i32;
    type FnLoadPage = unsafe extern "C" fn(*mut c_void, i32) -> *mut c_void;
    type FnClosePage = unsafe extern "C" fn(*mut c_void);
    type FnTextLoad = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    type FnTextClose = unsafe extern "C" fn(*mut c_void);
    type FnTextCount = unsafe extern "C" fn(*mut c_void) -> i32;
    type FnTextGet = unsafe extern "C" fn(*mut c_void, i32, i32, *mut u16) -> i32;

    let res = unsafe {
        let p_init = GetProcAddress(module, c"FPDF_InitLibrary".as_ptr().cast());
        let p_destroy = GetProcAddress(module, c"FPDF_DestroyLibrary".as_ptr().cast());
        let p_load = GetProcAddress(module, c"FPDF_LoadMemDocument".as_ptr().cast());
        let p_close = GetProcAddress(module, c"FPDF_CloseDocument".as_ptr().cast());
        let p_count = GetProcAddress(module, c"FPDF_GetPageCount".as_ptr().cast());
        let p_page = GetProcAddress(module, c"FPDF_LoadPage".as_ptr().cast());
        let p_close_page = GetProcAddress(module, c"FPDF_ClosePage".as_ptr().cast());
        let p_tload = GetProcAddress(module, c"FPDFText_LoadPage".as_ptr().cast());
        let p_tclose = GetProcAddress(module, c"FPDFText_ClosePage".as_ptr().cast());
        let p_tcount = GetProcAddress(module, c"FPDFText_CountChars".as_ptr().cast());
        let p_tget = GetProcAddress(module, c"FPDFText_GetText".as_ptr().cast());

        let (
            Some(f_init),
            Some(f_destroy),
            Some(f_load),
            Some(f_close),
            Some(f_count),
            Some(f_page),
            Some(f_close_page),
            Some(f_tload),
            Some(f_tclose),
            Some(f_tcount),
            Some(f_tget),
        ) = (
            p_init,
            p_destroy,
            p_load,
            p_close,
            p_count,
            p_page,
            p_close_page,
            p_tload,
            p_tclose,
            p_tcount,
            p_tget,
        )
        else {
            FreeLibrary(module);
            return None;
        };

        let init: FnInit = std::mem::transmute(f_init);
        let destroy: FnDestroy = std::mem::transmute(f_destroy);
        let load_mem: FnLoadMem = std::mem::transmute(f_load);
        let close_doc: FnCloseDoc = std::mem::transmute(f_close);
        let get_page_count: FnGetPageCount = std::mem::transmute(f_count);
        let load_page: FnLoadPage = std::mem::transmute(f_page);
        let close_page: FnClosePage = std::mem::transmute(f_close_page);
        let text_load: FnTextLoad = std::mem::transmute(f_tload);
        let text_close: FnTextClose = std::mem::transmute(f_tclose);
        let text_count: FnTextCount = std::mem::transmute(f_tcount);
        let text_get: FnTextGet = std::mem::transmute(f_tget);

        init();
        let doc = load_mem(bytes.as_ptr().cast(), bytes.len() as i32, std::ptr::null());
        let extracted = if doc.is_null() {
            Err("pdfium could not open document".to_string())
        } else {
            let total_pages = get_page_count(doc).max(0) as usize;
            let mut out = String::new();
            for p_idx in 0..total_pages {
                if out.len() >= max_bytes {
                    break;
                }
                let page = load_page(doc, p_idx as i32);
                if page.is_null() {
                    continue;
                }
                let tp = text_load(page);
                if !tp.is_null() {
                    let n_chars = text_count(tp);
                    if n_chars > 0 {
                        let mut buf = vec![0u16; (n_chars as usize) + 2];
                        let written = text_get(tp, 0, n_chars, buf.as_mut_ptr());
                        if written > 1 {
                            let s = String::from_utf16_lossy(&buf[..(written as usize - 1)]);
                            let trimmed = s.trim();
                            if !trimmed.is_empty() {
                                if !out.is_empty() {
                                    out.push('\n');
                                }
                                if total_pages > 1 {
                                    out.push_str(&format!("--- [第 {} 页] ---\n", p_idx + 1));
                                }
                                out.push_str(trimmed);
                            }
                        }
                    }
                    text_close(tp);
                }
                close_page(page);
            }
            close_doc(doc);
            Ok((out, total_pages))
        };
        destroy();
        FreeLibrary(module);
        extracted
    };
    Some(res)
}

#[cfg(windows)]
fn ocr_pdf_winrt(path: &Path, max_bytes: usize) -> Result<String, String> {
    use windows::core::HSTRING;
    use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
    use windows::Graphics::Imaging::BitmapDecoder;
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::StorageFile;
    use windows::Storage::Streams::InMemoryRandomAccessStream;

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let hpath = HSTRING::from(abs.to_string_lossy().replace('/', "\\"));
    let file = StorageFile::GetFileFromPathAsync(&hpath)
        .and_then(|op| op.get())
        .map_err(|e| format!("open pdf for winrt ocr: {e}"))?;
    let pdf = PdfDocument::LoadFromFileAsync(&file)
        .and_then(|op| op.get())
        .map_err(|e| format!("load winrt pdf: {e}"))?;
    let engine = OcrEngine::TryCreateFromUserProfileLanguages()
        .map_err(|e| format!("create winrt ocr engine: {e}"))?;
    let max_dim = OcrEngine::MaxImageDimension().unwrap_or(2600).min(2400) as f64;

    let count = pdf.PageCount().unwrap_or(0).min(MAX_PDF_OCR_PAGES);
    let mut out = String::new();
    for idx in 0..count {
        if out.len() >= max_bytes {
            break;
        }
        let Ok(page) = pdf.GetPage(idx) else {
            continue;
        };
        let Ok(stream) = InMemoryRandomAccessStream::new() else {
            continue;
        };
        // Render at ~216 DPI (3.0x PDF 72pt coordinates, capped within WinRT OCR max dimension)
        // instead of WinRT's blurry 96 DPI default so dense Chinese glyphs stay sharp.
        let rendered = if let (Ok(size), Ok(opts)) = (page.Size(), PdfPageRenderOptions::new()) {
            let w = f64::from(size.Width).max(1.0);
            let h = f64::from(size.Height).max(1.0);
            let scale = (3.0_f64).min(max_dim / w.max(h));
            let dst_w = (w * scale).round().clamp(64.0, max_dim) as u32;
            let dst_h = (h * scale).round().clamp(64.0, max_dim) as u32;
            let _ = opts.SetDestinationWidth(dst_w);
            let _ = opts.SetDestinationHeight(dst_h);
            page.RenderWithOptionsToStreamAsync(&stream, &opts)
                .and_then(|op| op.get())
                .is_ok()
        } else {
            page.RenderToStreamAsync(&stream)
                .and_then(|op| op.get())
                .is_ok()
        };
        if !rendered {
            continue;
        }
        let _ = stream.Seek(0);
        let Ok(decoder) = BitmapDecoder::CreateAsync(&stream).and_then(|op| op.get()) else {
            continue;
        };
        let Ok(bitmap) = decoder.GetSoftwareBitmapAsync().and_then(|op| op.get()) else {
            continue;
        };
        if let Ok(res) = engine.RecognizeAsync(&bitmap).and_then(|op| op.get()) {
            let page_txt = collect_ocr_result_text(&res);
            if !page_txt.trim().is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                if count > 1 {
                    out.push_str(&format!("--- [第 {} 页] ---\n", idx + 1));
                }
                out.push_str(page_txt.trim());
            }
        }
    }
    Ok(out)
}

/// Dispatches archive extraction across `.zip`, `.7z`, `.tar`, and `.tar.gz`/`.tgz`.
pub fn extract_archive(path: &Path, max_bytes: usize) -> ExtractResponse {
    let low_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if ext == "zip" {
        return extract_zip_archive(path, max_bytes);
    }
    if ext == "7z" {
        return extract_7z_archive(path, max_bytes);
    }
    if ext == "tar" || ext == "tgz" || low_name.ends_with(".tar.gz") {
        return extract_tar_archive(
            path,
            ext == "tgz" || low_name.ends_with(".tar.gz"),
            max_bytes,
        );
    }
    if ext == "rar" {
        return extract_rar_via_plugin(path, max_bytes);
    }
    err_response(
        "unsupported",
        format!("archive format .{ext} requires optional external extractor"),
    )
}

fn find_external_archive_plugin() -> Option<(PathBuf, bool)> {
    // Returns (binary_path, is_7z). Searches sibling plugins/ folder first, then standard paths.
    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
    if let Some(exe) = current_worker_executable() {
        if let Some(dir) = exe.parent() {
            let pdir = dir.join("plugins");
            candidates.push((pdir.join("7z.exe"), true));
            candidates.push((pdir.join("7z"), true));
            candidates.push((pdir.join("unrar.exe"), false));
            candidates.push((pdir.join("unrar"), false));
        }
    }
    #[cfg(windows)]
    {
        candidates.push((PathBuf::from(r"C:\Program Files\7-Zip\7z.exe"), true));
        candidates.push((PathBuf::from(r"C:\Program Files (x86)\7-Zip\7z.exe"), true));
        candidates.push((PathBuf::from(r"C:\Program Files\WinRAR\UnRAR.exe"), false));
    }
    for (p, is_7z) in candidates {
        if p.is_file() {
            return Some((p, is_7z));
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for (name, is_7z) in [
                ("7z.exe", true),
                ("7z", true),
                ("unrar.exe", false),
                ("unrar", false),
            ] {
                let p = dir.join(name);
                if p.is_file() {
                    return Some((p, is_7z));
                }
            }
        }
    }
    None
}

fn extract_rar_via_plugin(path: &Path, max_bytes: usize) -> ExtractResponse {
    let Some((plugin_exe, is_7z)) = find_external_archive_plugin() else {
        return err_response(
            "unsupported",
            "archive format .rar requires optional external plugin (7z.exe or unrar.exe in plugins/ or PATH)",
        );
    };

    let list_out = if is_7z {
        background_command(&plugin_exe)
            .args(["l", "-slt", "-ba"])
            .arg(path)
            .output()
    } else {
        background_command(&plugin_exe)
            .args(["lb"])
            .arg(path)
            .output()
    };
    let Ok(list_out) = list_out else {
        return err_response("parse", "failed to invoke external rar plugin");
    };
    if !list_out.status.success() {
        return err_response("parse", "external rar plugin failed to list archive");
    }

    let listing = if let Ok(utf8) = std::str::from_utf8(&list_out.stdout) {
        std::borrow::Cow::Borrowed(utf8)
    } else {
        let (gb, _, had_errors) = encoding_rs::GB18030.decode(&list_out.stdout);
        if !had_errors {
            gb
        } else {
            String::from_utf8_lossy(&list_out.stdout)
        }
    };
    let mut inner_names: Vec<String> = Vec::new();
    let push_safe_rar_name = |raw: &str, out: &mut Vec<String>| {
        // Reject Zip Slip, leading `-` (CLI flag injection to 7z/unrar), and Secret Firewall paths.
        if let Some(clean) = sanitize_archive_entry_path(raw) {
            if !clean.starts_with('-')
                && crate::secrets::sensitive_path_reason(Path::new(&clean)).is_none()
                && is_text_like(Path::new(&clean))
            {
                out.push(clean);
            }
        }
    };
    if is_7z {
        for line in listing.lines() {
            if let Some(p) = line.strip_prefix("Path = ") {
                push_safe_rar_name(p.trim(), &mut inner_names);
            }
        }
    } else {
        for line in listing.lines() {
            push_safe_rar_name(line.trim(), &mut inner_names);
        }
    }

    let archive_display = path.to_string_lossy();
    let mut entries = Vec::new();
    let mut combined = String::new();
    for inner_name in inner_names.into_iter().take(64) {
        let remaining = max_bytes.saturating_sub(combined.len());
        if remaining == 0 {
            break;
        }
        let ex_out = if is_7z {
            background_command(&plugin_exe)
                .args(["x", "-so", "-y"])
                .arg(path)
                .arg(&inner_name)
                .output()
        } else {
            background_command(&plugin_exe)
                .args(["p", "-inul"])
                .arg(path)
                .arg(&inner_name)
                .output()
        };
        if let Ok(out) = ex_out {
            if out.status.success() && !out.stdout.is_empty() {
                let slice = &out.stdout[..out.stdout.len().min(remaining)];
                if let Ok((text, _)) = decode_bytes(slice) {
                    let virtual_path = format!("{archive_display}!/{inner_name}");
                    if !combined.is_empty() {
                        combined.push('\n');
                    }
                    combined.push_str(&text);
                    entries.push(ArchiveEntry { virtual_path, text });
                }
            }
        }
    }

    ExtractResponse {
        ok: true,
        text: combined,
        meta: ExtractMeta {
            engine: if is_7z { "plugin-7z" } else { "plugin-unrar" }.to_string(),
            pages: Some(entries.len()),
            entries,
            image_meta: None,
        },
        error: None,
    }
}

/// Maximum number of archive entries inspected per archive to bound CPU on crafted archives.
const MAX_ARCHIVE_ENTRIES: usize = 10_000;

/// Sanitizes an archive member path against Zip Slip / path traversal (`..`, leading `/` or `\`,
/// Windows drive prefixes like `C:\...`, UNC paths, and NUL bytes). Returns `None` if unsafe.
pub fn sanitize_archive_entry_path(raw: &str) -> Option<String> {
    if raw.trim().is_empty() || raw.contains('\0') {
        return None;
    }
    let norm = raw.replace('\\', "/");
    if norm.starts_with('/') {
        return None;
    }
    let bytes = norm.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }
    let mut parts = Vec::new();
    for seg in norm.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        let trimmed = seg.trim();
        if trimmed.is_empty() || trimmed == ".." || seg.contains(':') {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Decodes raw archive entry path bytes (ZIP/TAR) safely across UTF-8 and Chinese Windows GBK/GB18030.
///
/// Many Windows packers (Explorer, WinRAR, 360Zip) write Chinese ZIP entry names in GBK/GB18030
/// without setting ZIP UTF-8 general-purpose bit 11, causing `zip::ZipFile::name()` to decode the
/// raw bytes as DOS CP437 box-drawing characters (e.g. `附件4：` -> `╕╜╝■4ú║`).
pub fn decode_archive_entry_name(raw_bytes: &[u8], fallback_name: &str) -> String {
    let decoded = if let Ok(utf8) = std::str::from_utf8(raw_bytes) {
        utf8.to_string()
    } else {
        let (gb, _, had_errors) = encoding_rs::GB18030.decode(raw_bytes);
        if !had_errors {
            gb.into_owned()
        } else {
            fallback_name.to_string()
        }
    };
    decoded.replace('\\', "/")
}

/// Extracts the full preview text of a single inner entry (`inner_name`) inside a `.zip` or
/// `.tar`/`.tar.gz` archive (matching GBK/UTF-8 decoded names) so clicking an archive hit displays
/// the entire inner document (`.doc`, `.docx`, `.xlsx`, `.pdf`, `.txt`, etc.) instead of only a
/// short snippet.
pub fn extract_archive_inner_preview(
    archive_path: &Path,
    inner_name: &str,
    worker_exe: Option<&Path>,
    max_bytes: usize,
) -> Option<String> {
    const MAX_INNER_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;
    let ext = archive_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let target_norm = sanitize_archive_entry_path(inner_name)?;
    if crate::secrets::sensitive_path_reason(Path::new(&target_norm)).is_some() {
        return None;
    }

    let mut raw_bytes: Option<Vec<u8>> = None;
    if ext == "zip" {
        let file = File::open(archive_path).ok()?;
        let mut archive = zip::ZipArchive::new(file).ok()?;
        for i in 0..archive.len() {
            let entry = match archive.by_index(i) {
                Ok(e) => e,
                Err(_) => continue,
            };
            if entry.is_dir() {
                continue;
            }
            let fallback_name = entry.name().map(|c| c.into_owned()).unwrap_or_default();
            let decoded = decode_archive_entry_name(entry.name_raw(), &fallback_name);
            if decoded == target_norm || decoded.eq_ignore_ascii_case(&target_norm) {
                let mut buf = Vec::new();
                if entry
                    .take(MAX_INNER_PREVIEW_BYTES)
                    .read_to_end(&mut buf)
                    .is_ok()
                {
                    raw_bytes = Some(buf);
                }
                break;
            }
        }
    } else if matches!(ext.as_str(), "tar" | "tgz" | "gz") {
        let file = File::open(archive_path).ok()?;
        let extract_from_tar = |reader: Box<dyn Read>| -> Option<Vec<u8>> {
            let mut ar = tar::Archive::new(reader);
            for entry_res in ar.entries().ok()? {
                let entry = match entry_res {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                if !entry.header().entry_type().is_file() {
                    continue;
                }
                let raw_path = entry.path_bytes();
                let fallback = String::from_utf8_lossy(&raw_path);
                let decoded = decode_archive_entry_name(&raw_path, &fallback);
                if decoded == target_norm || decoded.eq_ignore_ascii_case(&target_norm) {
                    let mut buf = Vec::new();
                    if entry
                        .take(MAX_INNER_PREVIEW_BYTES)
                        .read_to_end(&mut buf)
                        .is_ok()
                    {
                        return Some(buf);
                    }
                    break;
                }
            }
            None
        };
        raw_bytes = if ext == "tgz"
            || archive_path
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(".tar.gz")
        {
            extract_from_tar(Box::new(flate2::read::GzDecoder::new(file)))
        } else if ext == "tar" {
            extract_from_tar(Box::new(file))
        } else {
            None
        };
    }

    let bytes = raw_bytes?;
    let inner_path = Path::new(&target_norm);
    let inner_ext = inner_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    // Fast in-memory decode for plain text / code inner files
    if matches!(
        crate::extractor::route_extractor(inner_path),
        Some(crate::extractor::ExtractorKind::Text)
    ) {
        if let Ok((mut txt, _)) = crate::extractor::decode_bytes(&bytes) {
            truncate_utf8(&mut txt, max_bytes);
            if !txt.trim().is_empty() {
                return Some(txt);
            }
        }
        return None;
    }

    // For Office / WPS / PDF / RTF inner files, materialize safely in temp dir and run extractor.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let suffix = if !inner_ext.is_empty()
        && inner_ext.len() <= 10
        && inner_ext.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        inner_ext
    } else {
        "bin".to_string()
    };
    let tmp = std::env::temp_dir().join(format!(
        "wispseek-zip-preview-{}-{nanos}.{suffix}",
        std::process::id()
    ));
    if std::fs::write(&tmp, &bytes).is_err() {
        return None;
    }
    let resp = if let Some(exe) = worker_exe {
        run_subprocess_extract(exe, &tmp, max_bytes, DEFAULT_SUBPROC_TIMEOUT).ok()
    } else {
        Some(dispatch_extraction(&tmp, max_bytes))
    };
    let _ = std::fs::remove_file(&tmp);

    resp.filter(|r| r.ok && !r.text.trim().is_empty())
        .map(|r| r.text)
}

/// Extracts inner text and nested OOXML/OFD/ODF documents from a `.zip` archive with zip-bomb protection.
pub fn extract_zip_archive(path: &Path, max_bytes: usize) -> ExtractResponse {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) => return err_response("io", format!("open zip archive failed: {err}")),
    };
    let mut archive = match ZipArchive::new(file) {
        Ok(a) => a,
        Err(err) => return err_response("parse", format!("corrupted zip archive: {err}")),
    };

    let archive_display = path.to_string_lossy();
    let mut entries = Vec::new();
    let mut combined = String::new();
    let mut total_uncompressed: u64 = 0;
    let mut encrypted_entries: usize = 0;

    for i in 0..archive.len().min(MAX_ARCHIVE_ENTRIES) {
        let entry = match archive.by_index(i) {
            Ok(e) => e,
            Err(err) => {
                let low = err.to_string().to_ascii_lowercase();
                if low.contains("password") || low.contains("encrypt") || low.contains("decrypt") {
                    encrypted_entries += 1;
                }
                continue;
            }
        };
        if entry.is_dir() {
            continue;
        }
        let fallback_name = entry.name().map(|c| c.into_owned()).unwrap_or_default();
        let raw_inner_name = decode_archive_entry_name(entry.name_raw(), &fallback_name);
        let Some(inner_name) = sanitize_archive_entry_path(&raw_inner_name) else {
            continue;
        };
        if crate::secrets::sensitive_path_reason(Path::new(&inner_name)).is_some() {
            continue;
        }
        if is_zip_bomb(entry.size(), entry.compressed_size(), max_bytes) {
            return err_response(
                "unsupported",
                format!(
                    "zip bomb detected in entry {inner_name} (ratio > {MAX_ZIP_COMPRESSION_RATIO})"
                ),
            );
        }
        total_uncompressed = total_uncompressed.saturating_add(entry.size());
        if total_uncompressed > (max_bytes as u64).saturating_mul(4) {
            return err_response(
                "unsupported",
                "zip archive rejected: aggregate uncompressed size exceeds safety cap",
            );
        }

        let remaining = max_bytes.saturating_sub(combined.len());
        if remaining == 0 {
            break;
        }

        let inner_path = Path::new(&inner_name);
        let inner_ext = inner_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        let extracted_opt = if is_text_like(inner_path) {
            let mut raw = Vec::new();
            if entry.take(remaining as u64).read_to_end(&mut raw).is_ok() {
                decode_bytes(&raw).ok().map(|(t, _)| t)
            } else {
                None
            }
        } else if matches!(
            inner_ext.as_str(),
            "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp" | "ofd" | "epub" | "xmind"
        ) {
            let mut raw = Vec::new();
            if entry.take(remaining as u64).read_to_end(&mut raw).is_ok() {
                if let Ok(mut nested) = ZipArchive::new(Cursor::new(raw)) {
                    let resp = if inner_ext == "xmind" {
                        extract_xmind_zip(&mut nested, remaining)
                    } else {
                        extract_zip_xml_document(&mut nested, &inner_ext, remaining)
                    };
                    if resp.ok && !resp.text.is_empty() {
                        Some(resp.text)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        if let Some(text) = extracted_opt {
            let virtual_path = format!("{archive_display}!/{inner_name}");
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(&text);
            entries.push(ArchiveEntry { virtual_path, text });
        }
    }

    if entries.is_empty() && encrypted_entries > 0 {
        return err_response(
            "encrypted",
            format!("password-protected zip archive ({encrypted_entries} encrypted entries)"),
        );
    }

    ExtractResponse {
        ok: true,
        text: combined,
        meta: ExtractMeta {
            engine: "zip".to_string(),
            pages: Some(entries.len()),
            entries,
            image_meta: None,
        },
        error: None,
    }
}

fn extract_7z_archive(path: &Path, max_bytes: usize) -> ExtractResponse {
    let mut reader = match sevenz_rust2::ArchiveReader::open(path, sevenz_rust2::Password::empty())
    {
        Ok(r) => r,
        Err(err) => return err_response("parse", format!("corrupted 7z archive: {err}")),
    };

    let archive_display = path.to_string_lossy().into_owned();
    let mut entries = Vec::new();
    let mut combined = String::new();
    let mut total_uncompressed: u64 = 0;
    let mut bomb_error: Option<String> = None;

    let mut entry_count = 0usize;
    let _ = reader.for_each_entries(|entry, reader_stream| {
        entry_count += 1;
        if entry_count > MAX_ARCHIVE_ENTRIES {
            return Ok(false);
        }
        if entry.is_directory() || bomb_error.is_some() {
            return Ok(true);
        }
        let Some(inner_name) = sanitize_archive_entry_path(entry.name()) else {
            return Ok(true);
        };
        if crate::secrets::sensitive_path_reason(Path::new(&inner_name)).is_some() {
            return Ok(true);
        }
        total_uncompressed = total_uncompressed.saturating_add(entry.size());
        if total_uncompressed > (max_bytes as u64).saturating_mul(4) {
            bomb_error = Some("7z archive rejected: uncompressed size exceeds safety cap".into());
            return Ok(false);
        }
        if !is_text_like(Path::new(&inner_name)) {
            return Ok(true);
        }
        let remaining = max_bytes.saturating_sub(combined.len());
        if remaining == 0 {
            return Ok(false);
        }
        let mut raw = Vec::new();
        if reader_stream
            .take(remaining as u64)
            .read_to_end(&mut raw)
            .is_ok()
        {
            if let Ok((text, _)) = decode_bytes(&raw) {
                let virtual_path = format!("{archive_display}!/{inner_name}");
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(&text);
                entries.push(ArchiveEntry { virtual_path, text });
            }
        }
        Ok(true)
    });

    if let Some(msg) = bomb_error {
        return err_response("unsupported", msg);
    }

    ExtractResponse {
        ok: true,
        text: combined,
        meta: ExtractMeta {
            engine: "7z".to_string(),
            pages: Some(entries.len()),
            entries,
            image_meta: None,
        },
        error: None,
    }
}

fn extract_tar_archive(path: &Path, gzipped: bool, max_bytes: usize) -> ExtractResponse {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) => return err_response("io", format!("open tar archive failed: {err}")),
    };
    let boxed: Box<dyn Read> = if gzipped {
        Box::new(GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut archive = tar::Archive::new(boxed);
    let iter = match archive.entries() {
        Ok(it) => it,
        Err(err) => return err_response("parse", format!("corrupted tar archive: {err}")),
    };

    let archive_display = path.to_string_lossy();
    let mut entries = Vec::new();
    let mut combined = String::new();
    let mut total_uncompressed: u64 = 0;

    for (entry_idx, item) in iter.enumerate() {
        if entry_idx >= MAX_ARCHIVE_ENTRIES {
            break;
        }
        let Ok(entry) = item else {
            break;
        };
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let raw_path = entry.path_bytes();
        let fallback = String::from_utf8_lossy(&raw_path).into_owned();
        let raw_inner_name = decode_archive_entry_name(&raw_path, &fallback);
        let Some(inner_name) = sanitize_archive_entry_path(&raw_inner_name) else {
            continue;
        };
        if crate::secrets::sensitive_path_reason(Path::new(&inner_name)).is_some() {
            continue;
        }
        let sz = entry.size();
        total_uncompressed = total_uncompressed.saturating_add(sz);
        if total_uncompressed > (max_bytes as u64).saturating_mul(4) {
            return err_response(
                "unsupported",
                "tar archive rejected: uncompressed size exceeds safety cap",
            );
        }
        if !is_text_like(Path::new(&inner_name)) {
            continue;
        }
        let remaining = max_bytes.saturating_sub(combined.len());
        if remaining == 0 {
            break;
        }
        let mut raw = Vec::new();
        if entry.take(remaining as u64).read_to_end(&mut raw).is_ok() {
            if let Ok((text, _)) = decode_bytes(&raw) {
                let virtual_path = format!("{archive_display}!/{inner_name}");
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(&text);
                entries.push(ArchiveEntry { virtual_path, text });
            }
        }
    }

    ExtractResponse {
        ok: true,
        text: combined,
        meta: ExtractMeta {
            engine: if gzipped { "tar.gz" } else { "tar" }.to_string(),
            pages: Some(entries.len()),
            entries,
            image_meta: None,
        },
        error: None,
    }
}

/// Extracts image dimensions/EXIF metadata and runs offline OCR inside the isolated worker.
pub fn extract_image(path: &Path, max_bytes: usize) -> ExtractResponse {
    let image_meta = parse_image_file(path);
    match run_platform_ocr(path) {
        Ok((mut text, engine)) => {
            truncate_utf8(&mut text, max_bytes);
            if text.trim().is_empty() {
                ExtractResponse {
                    ok: false,
                    text: String::new(),
                    meta: ExtractMeta {
                        engine: engine.to_string(),
                        pages: Some(1),
                        entries: Vec::new(),
                        image_meta,
                    },
                    error: Some(ExtractErrorPayload {
                        kind: "no_text".to_string(),
                        message: "no recognizable text found in image".to_string(),
                    }),
                }
            } else {
                ExtractResponse {
                    ok: true,
                    text,
                    meta: ExtractMeta {
                        engine: engine.to_string(),
                        pages: Some(1),
                        entries: Vec::new(),
                        image_meta,
                    },
                    error: None,
                }
            }
        }
        Err((kind, msg)) => ExtractResponse {
            ok: false,
            text: String::new(),
            meta: ExtractMeta {
                engine: "ocr".to_string(),
                pages: None,
                entries: Vec::new(),
                image_meta,
            },
            error: Some(ExtractErrorPayload { kind, message: msg }),
        },
    }
}

#[cfg(windows)]
fn collect_ocr_result_text(result: &windows::Media::Ocr::OcrResult) -> String {
    let mut lines_out = Vec::new();
    if let Ok(lines) = result.Lines() {
        if let Ok(cnt) = lines.Size() {
            for idx in 0..cnt {
                if let Ok(line) = lines.GetAt(idx) {
                    if let Ok(t) = line.Text() {
                        let s = t.to_string();
                        if !s.trim().is_empty() {
                            lines_out.push(s);
                        }
                    }
                }
            }
        }
    }
    let raw_text = if lines_out.is_empty() {
        result.Text().map(|t| t.to_string()).unwrap_or_default()
    } else {
        lines_out.join("\n")
    };
    normalize_ocr_cjk_spacing(&raw_text)
}

#[cfg(windows)]
fn run_platform_ocr(path: &Path) -> Result<(String, &'static str), (String, String)> {
    use windows::core::HSTRING;
    use windows::Graphics::Imaging::BitmapDecoder;
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::{FileAccessMode, StorageFile};

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let clean_path = abs.to_string_lossy().replace('/', "\\");
    let hpath = HSTRING::from(clean_path);

    let file = StorageFile::GetFileFromPathAsync(&hpath)
        .and_then(|op| op.get())
        .map_err(|e| ("io".to_string(), format!("winrt open image failed: {e}")))?;

    let stream = file
        .OpenAsync(FileAccessMode::Read)
        .and_then(|op| op.get())
        .map_err(|e| ("io".to_string(), format!("winrt stream open failed: {e}")))?;

    let decoder = BitmapDecoder::CreateAsync(&stream)
        .and_then(|op| op.get())
        .map_err(|e| {
            (
                "parse".to_string(),
                format!("winrt decode image failed: {e}"),
            )
        })?;

    let bitmap = decoder
        .GetSoftwareBitmapAsync()
        .and_then(|op| op.get())
        .map_err(|e| {
            (
                "parse".to_string(),
                format!("winrt bitmap decode failed: {e}"),
            )
        })?;

    let engine = OcrEngine::TryCreateFromUserProfileLanguages().map_err(|e| {
        (
            "unsupported".to_string(),
            format!("no Windows OCR language pack installed: {e}"),
        )
    })?;

    let result = engine
        .RecognizeAsync(&bitmap)
        .and_then(|op| op.get())
        .map_err(|e| ("parse".to_string(), format!("winrt OCR failed: {e}")))?;

    Ok((collect_ocr_result_text(&result), "winrt-ocr"))
}

/// Cleans Windows WinRT OCR output:
/// 1. Normalizes WinRT OCR's notorious CJK lookalike glyph confusions (most notably `囗` U+56D7
///    emitted in place of `口` U+53E3 in words like `港口`/`口岸`, which NFKC does not fold).
/// 2. Removes extraneous spaces inserted between adjacent CJK characters and CJK punctuation.
#[cfg_attr(not(windows), allow(dead_code))]
fn normalize_ocr_cjk_spacing(input: &str) -> String {
    fn is_cjk_punct(ch: char) -> bool {
        matches!(
            ch,
            '，' | '。'
                | '、'
                | '：'
                | '；'
                | '！'
                | '？'
                | '（'
                | '）'
                | '《'
                | '》'
                | '【'
                | '】'
                | '「'
                | '」'
                | '『'
                | '』'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '—'
                | '…'
                | '·'
        )
    }

    let chars: Vec<char> = input
        .chars()
        .map(|ch| match ch {
            // U+56D7 (`囗`, Kangxi radical enclosure) is routinely emitted by WinRT Chinese OCR
            // for U+53E3 (`口`) on bold/sans-serif fonts and scanned PDFs.
            '\u{56D7}' => '口',
            other => other,
        })
        .collect();

    let mut out = String::with_capacity(input.len());
    for i in 0..chars.len() {
        let ch = chars[i];
        if ch == ' ' && i > 0 && i + 1 < chars.len() {
            let prev = chars[i - 1];
            let next = chars[i + 1];
            let prev_cjk = crate::tokenizer::is_cjk(prev);
            let next_cjk = crate::tokenizer::is_cjk(next);
            let prev_punct = is_cjk_punct(prev);
            let next_punct = is_cjk_punct(next);
            if (prev_cjk && (next_cjk || next_punct))
                || (prev_punct && (next_cjk || next_punct || next.is_ascii_alphanumeric()))
                || (prev.is_ascii_alphanumeric() && next_punct)
            {
                continue;
            }
        }
        out.push(ch);
    }
    out
}

#[cfg(not(windows))]
fn run_platform_ocr(path: &Path) -> Result<(String, &'static str), (String, String)> {
    let output = Command::new("tesseract")
        .arg(path)
        .arg("stdout")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    match output {
        Ok(out) if out.status.success() => Ok((
            String::from_utf8_lossy(&out.stdout).into_owned(),
            "tesseract",
        )),
        Ok(_) => Err((
            "parse".to_string(),
            "tesseract returned non-zero status".to_string(),
        )),
        Err(_) => Err((
            "unsupported".to_string(),
            "no local OCR engine (tesseract) available on this platform".to_string(),
        )),
    }
}

fn is_zip_bomb(uncompressed: u64, compressed: u64, max_bytes: usize) -> bool {
    if uncompressed > (max_bytes as u64).saturating_mul(2) {
        return true;
    }
    if compressed > 0
        && uncompressed > 4096
        && (uncompressed / compressed) > MAX_ZIP_COMPRESSION_RATIO
    {
        return true;
    }
    false
}

fn truncate_utf8(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut cut = max_bytes;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s.truncate(cut);
}

/// Resolves the path to the current executable for spawning isolated `--extract-worker` children.
pub fn current_worker_executable() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

#[cfg(windows)]
struct JobObjectGuard(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: A Windows Job Object kernel handle is owned exclusively by this guard and may
// safely be moved across threads and closed via `CloseHandle` from any thread in the process.
#[cfg(windows)]
unsafe impl Send for JobObjectGuard {}

#[cfg(windows)]
impl Drop for JobObjectGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
fn attach_windows_memory_job(
    child: &std::process::Child,
    mem_limit: usize,
) -> Option<JobObjectGuard> {
    use std::mem::{size_of, zeroed};
    use std::os::windows::io::AsRawHandle;
    use std::ptr::null;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
    };

    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        info.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        info.ProcessMemoryLimit = mem_limit;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            windows_sys::Win32::Foundation::CloseHandle(job);
            return None;
        }
        let _ = AssignProcessToJobObject(job, child.as_raw_handle() as _);
        Some(JobObjectGuard(job))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_msdoc(
        piece1_ascii: &[u8],
        piece2_utf16: &str,
        encrypted: bool,
    ) -> (Vec<u8>, Vec<u8>) {
        // Minimal valid Word 97-2003 FIB:
        // FibBase (32 B) + csw=14 (2 + 28 B) + cslw=22 (2 + 88 B) + cbRgFcLcb=93 (2 + 744 B)
        let mut wdoc = vec![0u8; 1024];
        wdoc[0..2].copy_from_slice(&0xA5ECu16.to_le_bytes()); // wIdent
        let flags: u16 = 0x0200 | if encrypted { 0x0100 } else { 0 }; // fWhichTblStm = 1Table
        wdoc[10..12].copy_from_slice(&flags.to_le_bytes());

        // csw = 14 at offset 32
        wdoc[32..34].copy_from_slice(&14u16.to_le_bytes());
        // cslw = 22 at offset 34 + 28 = 62
        wdoc[62..64].copy_from_slice(&22u16.to_le_bytes());
        let fib_rglw_off = 64usize;
        let p2_units: Vec<u16> = piece2_utf16.encode_utf16().collect();
        let total_chars = (piece1_ascii.len() + p2_units.len()) as u32;
        // FibRgLw[3] = ccpText at fib_rglw_off + 12
        wdoc[fib_rglw_off + 12..fib_rglw_off + 16].copy_from_slice(&total_chars.to_le_bytes());

        // cbRgFcLcb = 93 at offset 64 + 88 = 152
        let cb_off = fib_rglw_off + 22 * 4;
        wdoc[cb_off..cb_off + 2].copy_from_slice(&93u16.to_le_bytes());
        let fc_lcb_off = cb_off + 2;

        // Place piece 1 (compressed CP1252) at byte offset 1024, piece 2 (UTF-16LE) right after.
        let p1_byte_off = wdoc.len();
        wdoc.extend_from_slice(piece1_ascii);
        if !wdoc.len().is_multiple_of(2) {
            wdoc.push(0);
        }
        let p2_byte_off = wdoc.len();
        for u in &p2_units {
            wdoc.extend_from_slice(&u.to_le_bytes());
        }

        // Build 1Table with Clx containing Pcdt (2 pieces)
        let mut plc = Vec::new();
        // CPs: 0, len(p1), len(p1)+len(p2)
        plc.extend_from_slice(&0u32.to_le_bytes());
        plc.extend_from_slice(&(piece1_ascii.len() as u32).to_le_bytes());
        plc.extend_from_slice(&total_chars.to_le_bytes());
        // PCD 0 (compressed: bit 30 set, fc = byte_off * 2)
        let mut pcd0 = [0u8; 8];
        let fc0 = ((p1_byte_off as u32) * 2) | 0x4000_0000;
        pcd0[2..6].copy_from_slice(&fc0.to_le_bytes());
        plc.extend_from_slice(&pcd0);
        // PCD 1 (UTF-16LE: bit 30 clear, fc = byte_off)
        let mut pcd1 = [0u8; 8];
        let fc1 = p2_byte_off as u32;
        pcd1[2..6].copy_from_slice(&fc1.to_le_bytes());
        plc.extend_from_slice(&pcd1);

        let mut table = Vec::new();
        table.push(0x02u8); // clxt = Pcdt
        table.extend_from_slice(&(plc.len() as u32).to_le_bytes());
        table.extend_from_slice(&plc);

        // Write (fcClx=0, lcbClx=table.len()) at entry 33 of FibRgFcLcb
        let clx_entry = fc_lcb_off + 33 * 8;
        wdoc[clx_entry..clx_entry + 4].copy_from_slice(&0u32.to_le_bytes());
        wdoc[clx_entry + 4..clx_entry + 8].copy_from_slice(&(table.len() as u32).to_le_bytes());

        (wdoc, table)
    }

    #[test]
    fn msdoc_piece_table_decodes_compressed_utf16_and_strips_field_codes() {
        let piece1 = b"Report 2026\r";
        let piece2 = "丹东港预算审批办法\r\u{0013} HYPERLINK \"https://example.com\" \u{0014}点击查看附件\u{0015}\r";
        let (wdoc, table) = build_synthetic_msdoc(piece1, piece2, false);

        let text = parse_msdoc_piece_table(&wdoc, &table, 64 * 1024).expect("parse msdoc");
        assert!(text.contains("Report 2026"), "got: {text}");
        assert!(text.contains("丹东港预算审批办法"), "got: {text}");
        assert!(
            text.contains("点击查看附件"),
            "visible field text should remain: {text}"
        );
        assert!(
            !text.contains("HYPERLINK") && !text.contains("example.com"),
            "hidden field instructions must be stripped: {text}"
        );

        let (enc_wdoc, enc_table) = build_synthetic_msdoc(piece1, piece2, true);
        assert_eq!(
            parse_msdoc_piece_table(&enc_wdoc, &enc_table, 64 * 1024),
            Err("encrypted")
        );
    }

    #[test]
    fn rtf_parser_decodes_gbk_hex_and_uc2_unicode_cleanly() {
        // GBK bytes for "预算" = D4 A4 CB E3; Unicode \u21457 = '发' followed by 2 GBK fallback bytes under \uc2.
        let rtf = br#"{\rtf1\ansi\ansicpg936{\fonttbl{\f0 SimSun;}}\uc2\'d4\'a4\'cb\'e3\u21457\'b7\'a2\par {\*\generator WPS;}OK}"#;
        let text = strip_rtf_controls(rtf);
        assert!(
            text.contains("预算发"),
            "GBK + uc2 unicode should decode cleanly, got: {text}"
        );
        assert!(text.contains("OK"), "got: {text}");
        assert!(
            !text.contains("SimSun") && !text.contains("WPS"),
            "header/fonttbl skipped: {text}"
        );
    }

    #[test]
    fn ocr_postprocess_fixes_winrt_cjk_lookalikes_and_punctuation_spacing() {
        let raw = "根据年度 港 囗 基础设施安排 ， 确保智慧囗岸验收纪要按期归档 。 联系人 ： 王建国";
        let cleaned = normalize_ocr_cjk_spacing(raw);
        assert_eq!(
            cleaned,
            "根据年度港口基础设施安排，确保智慧口岸验收纪要按期归档。联系人：王建国"
        );
    }
}
