use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, RemoveClipboardFormatListener,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetMessageW, KillTimer, MSG, PostMessageW, PostQuitMessage, RegisterClassW, SetTimer,
    TranslateMessage, UnregisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW, WM_APP,
    WM_CLIPBOARDUPDATE, WM_CLOSE, WM_DESTROY, WM_TIMER,
};
use windows::core::w;

use crate::crypto::hash_of;
use crate::history::ClipEntry;
use crate::logger;
use crate::protocol::{ClipItem, MAX_LAN_ITEM, now_ms};
use crate::win_clip::{self, LocalContent};

const TIMER_ID_LOCAL_DEBOUNCE: usize = 1;
const WM_APP_DRAIN_JOBS: u32 = WM_APP + 41;
const HWND_MESSAGE_VALUE: isize = -3;

pub struct OwnWriteState {
    pub own_seq: AtomicU32,
    pub last_write_seq: AtomicU32,
    pub own_hash: Mutex<(String, i64)>,
    pub last_write_hash: Mutex<String>,
}

impl OwnWriteState {
    pub fn new() -> Self {
        Self {
            own_seq: AtomicU32::new(0),
            last_write_seq: AtomicU32::new(0),
            own_hash: Mutex::new((String::new(), 0)),
            last_write_hash: Mutex::new(String::new()),
        }
    }

    pub fn mark_own_write(&self, hash: Option<&str>) {
        let seq = win_clip::sequence_number();
        self.own_seq.store(seq, Ordering::SeqCst);
        if let Some(h) = hash {
            if let Ok(mut guard) = self.own_hash.lock() {
                *guard = (h.to_string(), now_ms() + 10_000);
            }
            self.last_write_seq.store(seq, Ordering::SeqCst);
            if let Ok(mut guard) = self.last_write_hash.lock() {
                *guard = h.to_string();
            }
        }
    }

    pub fn is_own_hash(&self, hash: &str) -> bool {
        if let Ok(guard) = self.own_hash.lock() {
            guard.0 == hash && now_ms() < guard.1
        } else {
            false
        }
    }
}

pub enum WritePayload {
    Text(String),
    Image { mime: String, data: Vec<u8> },
    File { path: PathBuf },
}

pub enum WorkerJob {
    ApplyRemote {
        payload: WritePayload,
        hash: String,
        version: u64,
        relay: ClipItem,
        peer: String,
    },
    PutLocalHistory {
        entry: ClipEntry,
    },
    CopySensitive {
        text: String,
        reply: std::sync::mpsc::Sender<bool>,
    },
}

pub enum WorkerEvent {
    LocalTextOrImage { mime: String, data: Vec<u8>, hash: String },
    LocalFiles { paths: Vec<PathBuf> },
    RemoteApplied { relay: ClipItem, peer: String },
    LocalHistoryPut { id: String, ok: bool },
}

struct Shared {
    monitor_enabled: AtomicBool,
    running: AtomicBool,
    apply_version: Arc<AtomicU64>,
    own: Arc<OwnWriteState>,
    jobs: Mutex<VecDeque<WorkerJob>>,
    hwnd: AtomicUsize,
    event_tx: tokio::sync::mpsc::UnboundedSender<WorkerEvent>,
}

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

pub struct ClipWorkerHandle {
    shared: Arc<Shared>,
}

impl ClipWorkerHandle {
    pub fn own_state(&self) -> Arc<OwnWriteState> {
        self.shared.own.clone()
    }

    pub fn apply_version_arc(&self) -> Arc<AtomicU64> {
        self.shared.apply_version.clone()
    }

    pub fn spawn(
        monitor_initially: bool,
    ) -> std::io::Result<(Self, tokio::sync::mpsc::UnboundedReceiver<WorkerEvent>, Arc<AtomicU64>)> {
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<WorkerEvent>();
        let shared_arc = Arc::new(Shared {
            monitor_enabled: AtomicBool::new(monitor_initially),
            running: AtomicBool::new(true),
            apply_version: Arc::new(AtomicU64::new(0)),
            own: Arc::new(OwnWriteState::new()),
            jobs: Mutex::new(VecDeque::new()),
            hwnd: AtomicUsize::new(0),
            event_tx,
        });
        let apply_version_handle = shared_arc.apply_version.clone();
        if SHARED.get().is_none() {
            let _ = SHARED.set(shared_arc.clone());
        }
        let thread_shared = SHARED.get().cloned().unwrap_or(shared_arc);
        let loop_shared = thread_shared.clone();

        thread::Builder::new()
            .name("ifboard-clip-monitor".into())
            .spawn(move || run_message_loop(loop_shared))?;

        let mut hwnd = 0usize;
        for _ in 0..200 {
            hwnd = thread_shared.hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                break;
            }
            if !thread_shared.running.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        if hwnd == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "clipboard monitor window creation timed out",
            ));
        }
        Ok((
            Self {
                shared: thread_shared,
            },
            event_rx,
            apply_version_handle,
        ))
    }

    pub fn set_monitor_enabled(&self, on: bool) {
        self.shared.monitor_enabled.store(on, Ordering::SeqCst);
    }

    pub fn is_monitor_enabled(&self) -> bool {
        self.shared.monitor_enabled.load(Ordering::SeqCst)
    }

    pub fn bump_apply_version(&self) {
        self.shared.apply_version.fetch_add(1, Ordering::SeqCst);
    }

    pub fn enqueue(&self, job: WorkerJob) {
        if let Ok(mut q) = self.shared.jobs.lock() {
            q.push_back(job);
        }
        let hwnd = self.shared.hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd as *mut core::ffi::c_void)),
                    WM_APP_DRAIN_JOBS,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn shutdown(&self) {
        self.shared.running.store(false, Ordering::SeqCst);
        self.set_monitor_enabled(false);
        let hwnd = self.shared.hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd as *mut core::ffi::c_void)),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

fn run_message_loop(s: Arc<Shared>) {
    unsafe {
        let class_name = w!("IfboardClipSyncMonitorWnd");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            lpszClassName: class_name,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            logger::log("clipboard monitor RegisterClassW failed");
            return;
        }
        let hwnd_res = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class_name,
            w!("IfboardClipSync"),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND(HWND_MESSAGE_VALUE as *mut core::ffi::c_void)),
            None,
            None,
            None,
        );
        let Ok(hwnd) = hwnd_res else {
            logger::log("clipboard monitor CreateWindowExW failed");
            let _ = UnregisterClassW(class_name, None);
            return;
        };
        if let Err(e) = AddClipboardFormatListener(hwnd) {
            logger::log(format!("AddClipboardFormatListener failed: {e}"));
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(class_name, None);
            return;
        }

        s.hwnd.store(hwnd.0 as usize, Ordering::SeqCst);
        logger::log("clipboard monitor message window ready");

        let mut msg = MSG::default();
        loop {
            let ret = GetMessageW(&mut msg, None, 0, 0);
            if ret.0 <= 0 {
                break;
            }
            if !s.running.load(Ordering::SeqCst) && msg.message != WM_CLOSE && msg.message != WM_DESTROY
            {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = RemoveClipboardFormatListener(hwnd);
        s.hwnd.store(0, Ordering::SeqCst);
        let _ = DestroyWindow(hwnd);
        let _ = UnregisterClassW(class_name, None);
        logger::log("clipboard monitor stopped");
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            if let Some(s) = SHARED.get() {
                if s.running.load(Ordering::SeqCst) && s.monitor_enabled.load(Ordering::SeqCst) {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_ID_LOCAL_DEBOUNCE);
                        SetTimer(Some(hwnd), TIMER_ID_LOCAL_DEBOUNCE, 200, None);
                    }
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_ID_LOCAL_DEBOUNCE {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_ID_LOCAL_DEBOUNCE);
                }
                if let Some(s) = SHARED.get() {
                    if s.running.load(Ordering::SeqCst)
                        && s.monitor_enabled.load(Ordering::SeqCst)
                    {
                        handle_local_clipboard(s);
                    }
                }
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_APP_DRAIN_JOBS => {
            drain_jobs();
            LRESULT(0)
        }
        WM_CLOSE => {
            if let Some(s) = SHARED.get() {
                s.running.store(false, Ordering::SeqCst);
            }
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                let _ = RemoveClipboardFormatListener(hwnd);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn handle_local_clipboard(s: &Arc<Shared>) {
    let seq = win_clip::sequence_number();
    if seq == s.own.own_seq.load(Ordering::SeqCst) {
        return; // 本程序刚写进去的
    }
    let Some(content) = win_clip::read_local() else {
        return;
    };
    match content {
        LocalContent::Text(t) => {
            let bytes = t.into_bytes();
            if bytes.is_empty() || bytes.len() > MAX_LAN_ITEM {
                return;
            }
            let mime = "text/plain".to_string();
            let hash = hash_of(&mime, &bytes);
            if s.own.is_own_hash(&hash) {
                return;
            }
            s.apply_version.fetch_add(1, Ordering::SeqCst);
            let _ = s.event_tx.send(WorkerEvent::LocalTextOrImage {
                mime,
                data: bytes,
                hash,
            });
        }
        LocalContent::ImagePng(png) => {
            if png.is_empty() || png.len() > MAX_LAN_ITEM {
                return;
            }
            let mime = "image/png".to_string();
            let hash = hash_of(&mime, &png);
            if s.own.is_own_hash(&hash) {
                return;
            }
            s.apply_version.fetch_add(1, Ordering::SeqCst);
            let _ = s.event_tx.send(WorkerEvent::LocalTextOrImage {
                mime,
                data: png,
                hash,
            });
        }
        LocalContent::Files(paths) => {
            if paths.is_empty() {
                return;
            }
            s.apply_version.fetch_add(1, Ordering::SeqCst);
            let _ = s.event_tx.send(WorkerEvent::LocalFiles { paths });
        }
    }
}

fn drain_jobs() {
    let Some(s) = SHARED.get() else { return };
    loop {
        let job = {
            let Ok(mut q) = s.jobs.lock() else { return };
            q.pop_front()
        };
        let Some(job) = job else { break };
        match job {
            WorkerJob::ApplyRemote {
                payload,
                hash,
                version,
                relay,
                peer,
            } => {
                if !s.running.load(Ordering::SeqCst) {
                    continue;
                }
                if version != s.apply_version.load(Ordering::SeqCst) {
                    continue; // 已被更新远端或本机新复制取代
                }
                let cur_seq = win_clip::sequence_number();
                let same_last = s.last_write_seq_matches(cur_seq, &hash);
                if same_last {
                    logger::log(format!(
                        "skip apply {} {}B from {}: already on clipboard",
                        relay.mime,
                        relay.data.len(),
                        peer
                    ));
                    continue;
                }
                let res = match &payload {
                    WritePayload::Text(t) => win_clip::write_text(t, false),
                    WritePayload::Image { mime, data } => win_clip::write_image(mime, data),
                    WritePayload::File { path } => win_clip::write_files(std::slice::from_ref(path)),
                };
                match res {
                    Ok(()) => {
                        s.own.mark_own_write(Some(&hash));
                        logger::log(format!(
                            "applied {} {}B from {}",
                            relay.mime,
                            relay.data.len(),
                            peer
                        ));
                        let _ = s.event_tx.send(WorkerEvent::RemoteApplied { relay, peer });
                    }
                    Err(e) => {
                        logger::log(format!("apply remote failed: {e}"));
                    }
                }
            }
            WorkerJob::PutLocalHistory { entry } => {
                let ok = win_clip::put_entry_on_clipboard(&entry).is_ok();
                if ok {
                    let h = if entry.is_file() {
                        None
                    } else {
                        Some(hash_of(&entry.mime, &entry.data))
                    };
                    s.own.mark_own_write(h.as_deref());
                }
                let _ = s.event_tx.send(WorkerEvent::LocalHistoryPut {
                    id: entry.id.clone(),
                    ok,
                });
            }
            WorkerJob::CopySensitive { text, reply } => {
                let mut ok = false;
                if !text.is_empty() {
                    if win_clip::write_text(&text, true).is_ok() {
                        let h = hash_of("text/plain", text.as_bytes());
                        s.own.mark_own_write(Some(&h));
                        ok = true;
                    }
                }
                let _ = reply.send(ok);
            }
        }
    }
}

trait LastWriteCheck {
    fn last_write_seq_matches(&self, seq: u32, hash: &str) -> bool;
}

impl LastWriteCheck for Arc<Shared> {
    fn last_write_seq_matches(&self, seq: u32, hash: &str) -> bool {
        if self.own.last_write_seq.load(Ordering::SeqCst) != seq {
            return false;
        }
        self.own
            .last_write_hash
            .lock()
            .map(|g| g.as_str() == hash)
            .unwrap_or(false)
    }
}
