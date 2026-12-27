use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use base64::Engine;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};
use tokio::sync::{Mutex as TokioMutex, mpsc, oneshot};
use zeroize::Zeroize;

use crate::clip_worker::{ClipWorkerHandle, OwnWriteState, WorkerEvent, WorkerJob, WritePayload};
use crate::config::SettingsStore;
use crate::crypto::{
    B_LEN, ClipSyncKeys, SecureChannel, generate_ec_key, hash_of, parse_pairing_code,
    format_pairing_code, random_bytes, server_accept_b, server_build_a,
};
use crate::devices::DeviceRegistry;
use crate::discovery::{build_discovery_reply, verify_discovery_request};
use crate::history::ClipHistory;
use crate::logger;
use crate::protocol::{
    ClipItem, ClipMessage, MAX_FILES_PER_COPY, MAX_FRAME, MAX_LAN_ITEM, TCP_PORT, UDP_PORT,
    mime_of_file, new_id, now_ms, safe_file_name,
};
use crate::win_clip;

const MAX_SESSIONS: usize = 8;
const MAX_PENDING_HANDSHAKES: usize = 16;
const MAX_CONNECTS_PER_IP_PER_MIN: usize = 30;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(150);
const ACK_TIMEOUT: Duration = Duration::from_millis(2500);
const REMOTE_APPLY_DELAY: Duration = Duration::from_millis(250);
const RESEND_INTERVAL: Duration = Duration::from_millis(60);
const HISTORY_SIZE: usize = 5;
const MAX_HISTORY_BYTES: usize = 16 * 1024 * 1024;
const MULTICAST_IP: Ipv4Addr = Ipv4Addr::new(239, 255, 73, 21);

// ---------------------------------------------------------------- 对外类型

#[derive(Clone)]
pub struct NetPorts {
    pub tcp_bind_port: u16,
    pub udp_bind_port: u16,
    pub enable_multicast: bool,
}

impl Default for NetPorts {
    fn default() -> Self {
        Self {
            tcp_bind_port: TCP_PORT,
            udp_bind_port: UDP_PORT,
            enable_multicast: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToastRequest {
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct PeerSnapshot {
    pub num_key: u64,
    pub device_id: String,
    pub conn_id: String,
    pub name: String,
    pub plat: String,
    pub ver: i64,
}

#[derive(Debug, Clone)]
pub struct UiStateSnapshot {
    pub status: String,
    pub last_summary: String,
    pub network_running: bool,
    pub listening_port: u16,
    pub listening_udp_port: u16,
    pub key_fp: String,
    pub peers: Vec<PeerSnapshot>,
}

impl Default for UiStateSnapshot {
    fn default() -> Self {
        Self {
            status: "正在初始化…".into(),
            last_summary: String::new(),
            network_running: false,
            listening_port: TCP_PORT,
            listening_udp_port: UDP_PORT,
            key_fp: String::new(),
            peers: Vec::new(),
        }
    }
}

pub trait ClipboardSink: Send + Sync {
    fn set_monitor_enabled(&self, on: bool);
    fn apply_version(&self) -> Arc<AtomicU64>;
    fn apply_remote(&self, job: WorkerJob);
    fn own_state(&self) -> Arc<OwnWriteState>;
}

pub struct Win32ClipboardSink {
    pub worker: Arc<ClipWorkerHandle>,
}

impl ClipboardSink for Win32ClipboardSink {
    fn set_monitor_enabled(&self, on: bool) {
        self.worker.set_monitor_enabled(on);
    }
    fn apply_version(&self) -> Arc<AtomicU64> {
        self.worker.apply_version_arc()
    }
    fn apply_remote(&self, job: WorkerJob) {
        self.worker.enqueue(job);
    }
    fn own_state(&self) -> Arc<OwnWriteState> {
        self.worker.own_state()
    }
}

pub enum EngineCommand {
    ToggleSync { notify: bool },
    SetSyncEnabled { enabled: bool, notify: bool },
    SetSettingBool { key: &'static str, value: bool },
    GeneratePairing {
        reply: oneshot::Sender<Result<String, String>>,
    },
    PairWithCode {
        code: String,
        reply: oneshot::Sender<Result<String, String>>,
    },
    Unpair {
        reply: oneshot::Sender<Result<(), String>>,
    },
    SyncNow {
        reply: oneshot::Sender<String>,
    },
    RenameDevice { id: String, name: String },
    ForgetDevice { id: String },
    LocalPublishDone { sent: usize },
    LocalFilesProcessed { items: Vec<ProcessedLocalFile> },
    Shutdown { ack: oneshot::Sender<()> },
}

pub enum ProcessedLocalFile {
    PathOnly { path: String, mime: String },
    Ready {
        path: String,
        mime: String,
        data: Vec<u8>,
        hash: String,
        safe_name: String,
    },
    Skipped,
}

/// 引擎句柄（UI 线程持有，通过通道与后台 Tokio runtime 通信）
pub struct EngineHandle {
    pub cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    pub settings: Arc<SettingsStore>,
    pub devices: Arc<DeviceRegistry>,
    pub history: Arc<StdMutex<ClipHistory>>,
    pub ui_state: Arc<StdMutex<UiStateSnapshot>>,
    pub ui_version: Arc<AtomicU64>,
    pub toast_rx: StdMutex<mpsc::UnboundedReceiver<ToastRequest>>,
}

impl EngineHandle {
    pub fn snapshot_ui(&self) -> UiStateSnapshot {
        self.ui_state
            .lock()
            .map(|u| u.clone())
            .unwrap_or_default()
    }

    pub fn poll_toasts(&self) -> Vec<ToastRequest> {
        let mut out = Vec::new();
        if let Ok(mut rx) = self.toast_rx.lock() {
            while let Ok(t) = rx.try_recv() {
                out.push(t);
            }
        }
        out
    }

    pub fn shutdown(&self) {
        let (ack_tx, mut ack_rx) = oneshot::channel();
        if self.cmd_tx.send(EngineCommand::Shutdown { ack: ack_tx }).is_ok() {
            // 非阻塞调用方在后台短暂等待引擎停止网络
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build();
                if let Ok(rt) = rt {
                    rt.block_on(async move {
                        let _ = tokio::time::timeout(Duration::from_secs(3), &mut ack_rx).await;
                    });
                }
            });
        }
    }

    pub fn spawn(
        settings: Arc<SettingsStore>,
        devices: Arc<DeviceRegistry>,
        history: Arc<StdMutex<ClipHistory>>,
        sink: Arc<dyn ClipboardSink>,
        ports: NetPorts,
        worker_event_rx: mpsc::UnboundedReceiver<WorkerEvent>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (toast_tx, toast_rx) = mpsc::unbounded_channel();
        let ui_state = Arc::new(StdMutex::new(UiStateSnapshot::default()));
        let ui_version = Arc::new(AtomicU64::new(0));

        let core = EngineCore::new(
            settings.clone(),
            devices.clone(),
            history.clone(),
            sink,
            ports,
            ui_state.clone(),
            ui_version.clone(),
            toast_tx,
            cmd_tx.clone(),
            worker_event_rx,
            cmd_rx,
        );

        std::thread::Builder::new()
            .name("ifboard-sync-runtime".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .thread_name("ifboard-tokio")
                    .build();
                match rt {
                    Ok(rt) => rt.block_on(core.run()),
                    Err(e) => logger::log(format!("failed to build tokio runtime: {e}")),
                }
            })
            .expect("spawn sync engine thread");

        Self {
            cmd_tx,
            settings,
            devices,
            history,
            ui_state,
            ui_version,
            toast_rx: StdMutex::new(toast_rx),
        }
    }
}

// ---------------------------------------------------------------- 会话结构

struct WriterInner {
    stream: OwnedWriteHalf,
    channel: SecureChannel,
}

struct SessionWriter {
    inner: TokioMutex<WriterInner>,
}

impl SessionWriter {
    async fn send_encoded(&self, plain: &[u8]) -> Result<(), String> {
        let mut guard = self.inner.lock().await;
        let sealed = guard
            .channel
            .seal(plain)
            .map_err(|e| format!("seal failed: {e}"))?;
        guard
            .stream
            .write_u32(sealed.len() as u32)
            .await
            .map_err(|e| format!("write len failed: {e}"))?;
        guard
            .stream
            .write_all(&sealed)
            .await
            .map_err(|e| format!("write body failed: {e}"))?;
        guard
            .stream
            .flush()
            .await
            .map_err(|e| format!("flush failed: {e}"))?;
        Ok(())
    }

    async fn shutdown(&self) {
        let mut guard = self.inner.lock().await;
        let _ = guard.stream.shutdown().await;
    }
}

pub struct Session {
    pub num_key: u64,
    pub device_id: String,
    pub conn_id: String,
    pub peer_name: StdMutex<String>,
    pub plat: String,
    pub ver: i64,
    pub hist: bool,
    pub s_nonce: String,
    pub c_nonce: String,
    writer: Arc<SessionWriter>,
    pending_acks: StdMutex<HashMap<String, oneshot::Sender<()>>>,
    close_notify: tokio::sync::Notify,
    closed: AtomicBool,
}

impl Session {
    fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            self.close_notify.notify_waiters();
        }
    }

    async fn send_msg(&self, msg: &ClipMessage) -> Result<(), String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("session closed".into());
        }
        self.writer.send_encoded(&msg.encode()).await
    }

    fn session_msg(&self, op: &str, extra: Vec<(&str, Value)>, body: Vec<u8>) -> ClipMessage {
        let mut msg = ClipMessage::new(op, body);
        msg.header.insert("s".into(), Value::String(self.s_nonce.clone()));
        msg.header.insert("c".into(), Value::String(self.c_nonce.clone()));
        for (k, v) in extra {
            msg.header.insert(k.to_string(), v);
        }
        msg
    }

    fn build_item_msg(&self, item: &ClipItem, default_name: &str) -> ClipMessage {
        let name = item.name.clone().unwrap_or_else(|| default_name.to_string());
        self.session_msg(
            item.op_str(),
            vec![
                ("id", Value::String(item.id.clone())),
                ("mime", Value::String(item.mime.clone())),
                ("ts", Value::from(item.ts)),
                ("from", Value::String(item.from.clone())),
                ("name", Value::String(name)),
                (
                    "file",
                    item.file.clone().map(Value::String).unwrap_or(Value::Null),
                ),
            ],
            item.data.clone(),
        )
    }

    fn display_name(&self) -> String {
        self.peer_name
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| "手机".into())
    }
}

struct NetShared {
    sessions: StdMutex<HashMap<u64, Arc<Session>>>,
    session_seq: AtomicU64,
    pending_handshakes: AtomicUsize,
    connect_rate: StdMutex<HashMap<IpAddr, (i64, u32)>>,
    keys: ClipSyncKeys,
    ports: NetPorts,
    device_id: String,
    self_name: String,
    devices: Arc<DeviceRegistry>,
    internal_tx: mpsc::UnboundedSender<EngineInternal>,
    stopping: AtomicBool,
    actual_tcp_port: AtomicUsize,
    actual_udp_port: u16,
}

impl NetShared {
    fn online_device_ids(&self) -> HashSet<String> {
        self.sessions
            .lock()
            .map(|m| m.values().map(|s| s.device_id.clone()).collect())
            .unwrap_or_default()
    }

    fn peers_body(&self) -> Vec<u8> {
        let online = self.online_device_ids();
        self.devices
            .peers_json(&self.device_id, &self.self_name, &online)
    }

    fn session_snapshot(&self) -> Vec<Arc<Session>> {
        self.sessions
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }
}

enum EngineInternal {
    SessionsChanged,
    RemoteClip {
        msg: ClipMessage,
        peer_name: String,
    },
    SyncRequested {
        ss: Weak<Session>,
        last: Option<String>,
        latest: bool,
    },
    CatchUp {
        ss: Weak<Session>,
        last: Option<String>,
        peer_from: String,
    },
    RenameFromPeer {
        id: String,
        name: Option<String>,
    },
}

// ---------------------------------------------------------------- EngineCore

struct EngineCore {
    settings: Arc<SettingsStore>,
    devices: Arc<DeviceRegistry>,
    history: Arc<StdMutex<ClipHistory>>,
    sink: Arc<dyn ClipboardSink>,
    ports: NetPorts,
    ui_state: Arc<StdMutex<UiStateSnapshot>>,
    ui_version: Arc<AtomicU64>,
    toast_tx: mpsc::UnboundedSender<ToastRequest>,
    cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    internal_tx: mpsc::UnboundedSender<EngineInternal>,
    internal_rx: mpsc::UnboundedReceiver<EngineInternal>,
    worker_event_rx: mpsc::UnboundedReceiver<WorkerEvent>,
    cmd_rx: mpsc::UnboundedReceiver<EngineCommand>,
    net: Option<RunningNet>,
    latest: Option<ClipItem>,
    history_cache: Vec<ClipItem>,
    seen_ids: HashMap<String, i64>,
}

struct RunningNet {
    shared: Arc<NetShared>,
    control_handles: Vec<tokio::task::JoinHandle<()>>,
    pair_fp: String,
}

impl EngineCore {
    #[allow(clippy::too_many_arguments)]
    fn new(
        settings: Arc<SettingsStore>,
        devices: Arc<DeviceRegistry>,
        history: Arc<StdMutex<ClipHistory>>,
        sink: Arc<dyn ClipboardSink>,
        ports: NetPorts,
        ui_state: Arc<StdMutex<UiStateSnapshot>>,
        ui_version: Arc<AtomicU64>,
        toast_tx: mpsc::UnboundedSender<ToastRequest>,
        cmd_tx: mpsc::UnboundedSender<EngineCommand>,
        worker_event_rx: mpsc::UnboundedReceiver<WorkerEvent>,
        cmd_rx: mpsc::UnboundedReceiver<EngineCommand>,
    ) -> Self {
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        Self {
            settings,
            devices,
            history,
            sink,
            ports,
            ui_state,
            ui_version,
            toast_tx,
            cmd_tx,
            internal_tx,
            internal_rx,
            worker_event_rx,
            cmd_rx,
            net: None,
            latest: None,
            history_cache: Vec::new(),
            seen_ids: HashMap::new(),
        }
    }

    async fn run(mut self) {
        self.apply_service_policy(true);
        loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(EngineCommand::Shutdown { ack }) => {
                            self.stop_network();
                            self.sink.set_monitor_enabled(false);
                            let _ = ack.send(());
                            break;
                        }
                        Some(other) => self.handle_command(other).await,
                        None => break,
                    }
                }
                ev = self.internal_rx.recv() => {
                    match ev {
                        Some(ev) => self.handle_internal(ev).await,
                        None => break,
                    }
                }
                ev = self.worker_event_rx.recv() => {
                    if let Some(ev) = ev {
                        self.handle_worker_event(ev).await;
                    } else {
                        // 无头测试 sink 不发事件时保持等待其他通道
                        tokio::time::sleep(Duration::from_secs(3600)).await;
                    }
                }
            }
        }
        self.stop_network();
        self.sink.set_monitor_enabled(false);
    }

    fn bump_ui(&self) {
        self.ui_version.fetch_add(1, Ordering::Relaxed);
    }

    fn update_ui<F: FnOnce(&mut UiStateSnapshot)>(&self, f: F) {
        if let Ok(mut g) = self.ui_state.lock() {
            f(&mut g);
        }
        self.bump_ui();
    }

    fn set_status(&self, text: impl Into<String>) {
        self.update_ui(|u| u.status = text.into());
    }

    fn toast(&self, body: String) {
        let _ = self.toast_tx.send(ToastRequest {
            title: "Ifboard 剪贴板同步".into(),
            body,
        });
    }

    fn display_self_name(&self, device_id: &str) -> String {
        self.devices
            .alias_of(device_id)
            .or_else(|| self.devices.name_of(device_id).filter(|n| n != "手机"))
            .unwrap_or_else(|| {
                std::env::var("COMPUTERNAME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "电脑".into())
            })
    }

    async fn handle_command(&mut self, cmd: EngineCommand) {
        match cmd {
            EngineCommand::ToggleSync { notify } => {
                let cur = self.settings.snapshot().clipboard_sync_enabled;
                self.apply_sync_enabled(!cur, notify);
            }
            EngineCommand::SetSyncEnabled { enabled, notify } => {
                self.apply_sync_enabled(enabled, notify);
            }
            EngineCommand::SetSettingBool { key, value } => {
                if let Err(e) = self.settings.set_bool(key, value) {
                    logger::log(format!("save setting {key} failed: {e}"));
                    self.set_status(format!("保存设置失败：{e}"));
                }
                self.apply_service_policy(false);
            }
            EngineCommand::GeneratePairing { reply } => {
                let secret = crate::crypto::generate_secret();
                let code = format_pairing_code(&secret).unwrap_or_default();
                match self.settings.set_pair_secret(&secret) {
                    Ok(_) => {
                        self.stop_network();
                        self.apply_service_policy(true);
                        let _ = reply.send(Ok(code));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            EngineCommand::PairWithCode { code, reply } => {
                match parse_pairing_code(&code) {
                    Some(mut secret) => {
                        let res = self.settings.set_pair_secret(&secret);
                        secret.zeroize();
                        match res {
                            Ok(_) => {
                                self.stop_network();
                                self.apply_service_policy(true);
                                self.toast("已设置配对码，局域网同步服务已启动".into());
                                let _ = reply.send(Ok("配对成功".into()));
                            }
                            Err(e) => {
                                let _ = reply.send(Err(e));
                            }
                        }
                    }
                    None => {
                        let _ = reply.send(Err("配对码格式不正确（应为 24 位字符，分 6 组）".into()));
                    }
                }
            }
            EngineCommand::Unpair {
                reply,
            } => {
                let _ = self.settings.clear_pair();
                self.stop_network();
                self.history_cache.clear();
                self.latest = None;
                self.set_status("已清除配对，同步已停止");
                self.toast("已解除配对，剪贴板同步已关闭".into());
                let _ = reply.send(Ok(()));
            }
            EngineCommand::SyncNow { reply } => {
                let names = self.do_sync_now().await;
                let msg = if names.is_empty() {
                    "没有手机在线".to_string()
                } else {
                    format!("已与 {} 同步", names.join("、"))
                };
                self.update_ui(|u| {
                    u.last_summary = msg.clone();
                    u.status = msg.clone();
                });
                let _ = reply.send(msg);
            }
            EngineCommand::RenameDevice { id, name } => {
                self.rename_device(&id, Some(name)).await;
            }
            EngineCommand::ForgetDevice { id } => {
                let snap = self.settings.snapshot();
                if id == snap.device_id {
                    return;
                }
                let online = self
                    .net
                    .as_ref()
                    .map(|n| {
                        n.shared
                            .session_snapshot()
                            .iter()
                            .any(|s| s.device_id == id)
                    })
                    .unwrap_or(false);
                if !online {
                    self.devices.remove(&id);
                    self.bump_ui();
                }
            }
            EngineCommand::LocalPublishDone { sent } => {
                if sent > 0 {
                    let txt = format!("已同步到 {sent} 台手机（局域网）");
                    self.update_ui(|u| {
                        u.status = txt.clone();
                        u.last_summary = txt;
                    });
                } else {
                    self.set_status("已复制；手机弹出键盘时会通过局域网取回");
                }
            }
            EngineCommand::LocalFilesProcessed { items } => {
                self.apply_local_files(items).await;
            }
            EngineCommand::Shutdown { .. } => {}
        }
    }

    async fn rename_device(&mut self, id: &str, name_opt: Option<String>) {
        if id.is_empty() {
            return;
        }
        let clean = name_opt.unwrap_or_default().trim().to_string();
        let clean: String = clean.chars().take(40).collect();
        let snap = self.settings.snapshot();
        let is_self = id == snap.device_id;
        let plat = if is_self {
            "windows".to_string()
        } else {
            self.net
                .as_ref()
                .and_then(|n| {
                    n.shared
                        .session_snapshot()
                        .into_iter()
                        .find(|s| s.device_id == id)
                        .map(|s| s.plat.clone())
                })
                .unwrap_or_else(|| "android".into())
        };
        let fallback = if is_self {
            std::env::var("COMPUTERNAME").unwrap_or_else(|_| "电脑".into())
        } else {
            "手机".to_string()
        };
        self.devices.set_alias(
            id,
            if clean.is_empty() { None } else { Some(&clean) },
            &fallback,
            &plat,
        );
        if let Some(n) = &self.net {
            for s in n.shared.session_snapshot() {
                if s.device_id == id {
                    let shown = self.devices.name_of(id).unwrap_or_else(|| fallback.clone());
                    if let Ok(mut pn) = s.peer_name.lock() {
                        *pn = shown;
                    }
                }
            }
        }
        self.refresh_peers_ui(false);
        self.broadcast_peers().await;
    }

    fn apply_sync_enabled(&mut self, enabled: bool, notify: bool) {
        let snap_after = self.settings.set_bool("ClipboardSyncEnabled", enabled);
        let snap = match snap_after {
            Ok(s) => s,
            Err(e) => {
                logger::log(format!("save ClipboardSyncEnabled failed: {e}"));
                return;
            }
        };
        self.apply_service_policy(false);
        if notify {
            let body = if !enabled {
                "剪贴板同步已关闭".to_string()
            } else if snap.has_pair {
                "剪贴板同步已开启".to_string()
            } else {
                "剪贴板同步已开启（尚未配对）".to_string()
            };
            self.toast(body);
        }
    }

    fn apply_service_policy(&mut self, initial: bool) {
        let snap = self.settings.snapshot();
        self.sink.set_monitor_enabled(snap.clipboard_feature_enabled);

        let want_net = snap.sync_feature_enabled
            && snap.clipboard_feature_enabled
            && snap.clipboard_sync_enabled
            && snap.has_pair;

        if !want_net {
            if self.net.is_some() {
                self.stop_network();
            }
            let reason = if !snap.has_pair {
                "需要先设置配对码"
            } else if !snap.sync_feature_enabled || !snap.clipboard_feature_enabled {
                "剪贴板同步已停用（功能总开关关闭）"
            } else {
                "剪贴板同步已关闭"
            };
            self.set_status(reason);
            return;
        }

        let secret = self.settings.pair_secret();
        let Some(mut secret_bytes) = secret else {
            self.stop_network();
            self.set_status("配对信息无法解密，请重新设置配对码");
            return;
        };
        let keys_fp = ClipSyncKeys::from_secret(&secret_bytes)
            .map(|k| k.fp.clone())
            .unwrap_or_default();
        secret_bytes.zeroize();

        if let Some(net) = &self.net {
            if net.pair_fp == keys_fp
                && net.shared.ports.tcp_bind_port == self.ports.tcp_bind_port
            {
                if self
                    .net
                    .as_ref()
                    .map(|n| n.shared.sessions.lock().map(|m| m.len()).unwrap_or(0))
                    .unwrap_or(0)
                    == 0
                {
                    self.set_status(format!("等待手机连接（钥匙 {keys_fp}）"));
                }
                return;
            }
        }

        self.stop_network();
        self.start_network(keys_fp, initial);
    }

    fn stop_network(&mut self) {
        let Some(net) = self.net.take() else { return };
        net.shared.stopping.store(true, Ordering::SeqCst);
        for h in &net.control_handles {
            h.abort();
        }
        let sessions = net.shared.session_snapshot();
        for s in &sessions {
            s.close();
        }
        if let Ok(mut m) = net.shared.sessions.lock() {
            m.clear();
        }
        self.update_ui(|u| {
            u.network_running = false;
            u.peers.clear();
        });
    }

    fn start_network(&mut self, key_fp: String, _initial: bool) {
        let Some(mut secret) = self.settings.pair_secret() else { return };
        let keys = match ClipSyncKeys::from_secret(&secret) {
            Ok(k) => k,
            Err(_) => {
                secret.zeroize();
                self.set_status("派生配对密钥失败");
                return;
            }
        };
        secret.zeroize();

        let settings = self.settings.clone();
        let devices = self.devices.clone();
        let device_id = settings.snapshot().device_id;
        let self_name = self.display_self_name(&device_id);
        devices.upsert(&device_id, &self_name, "windows");

        match bind_network_now(
            self.ports.clone(),
            keys,
            device_id,
            self_name,
            devices,
            self.internal_tx.clone(),
        ) {
            Ok((shared, control_handles)) => {
                let tcp_port = shared.actual_tcp_port.load(Ordering::SeqCst) as u16;
                let udp_port = shared.actual_udp_port;
                self.net = Some(RunningNet {
                    shared,
                    control_handles,
                    pair_fp: key_fp.clone(),
                });
                self.update_ui(|u| {
                    u.network_running = true;
                    u.listening_port = tcp_port;
                    u.listening_udp_port = udp_port;
                    u.key_fp = key_fp.clone();
                    u.status = format!("等待手机连接（钥匙 {key_fp}）");
                });
                logger::log(format!("lan network started (tcp {tcp_port}, fp={key_fp})"));
            }
            Err(e) => {
                logger::log(format!("lan network start failed: {e}"));
                self.set_status(format!("局域网监听启动失败：{e}"));
            }
        }
    }

    fn add_retransmit_history(&mut self, item: ClipItem) {
        self.history_cache.retain(|h| h.id != item.id);
        self.history_cache.push(item);
        while self.history_cache.len() > HISTORY_SIZE {
            self.history_cache.remove(0);
        }
        while self.history_cache.len() > 1
            && self.history_cache.iter().map(|h| h.data.len()).sum::<usize>()
                > MAX_HISTORY_BYTES
        {
            self.history_cache.remove(0);
        }
    }

    fn trim_seen(&mut self) {
        if self.seen_ids.len() >= 512 {
            let mut pairs: Vec<(String, i64)> =
                self.seen_ids.iter().map(|(k, &v)| (k.clone(), v)).collect();
            pairs.sort_by_key(|&(_, ts)| ts);
            for (k, _) in pairs.into_iter().take(256) {
                self.seen_ids.remove(&k);
            }
        }
    }

    async fn handle_internal(&mut self, ev: EngineInternal) {
        match ev {
            EngineInternal::SessionsChanged => {
                self.refresh_peers_ui(true);
                self.broadcast_peers().await;
            }
            EngineInternal::RemoteClip { msg, peer_name } => {
                self.apply_remote_clip(&msg, &peer_name).await;
            }
            EngineInternal::CatchUp {
                ss,
                last,
                peer_from,
            } => {
                let Some(ss) = ss.upgrade() else { return };
                if !self.settings.snapshot().clip_sync_active() {
                    return;
                }
                let idx = last
                    .as_deref()
                    .and_then(|l| self.history_cache.iter().position(|h| h.id == l));
                let pending: Vec<ClipItem> = match idx {
                    Some(i) => self.history_cache.iter().skip(i + 1).cloned().collect(),
                    None => {
                        if self.history_cache.is_empty()
                            || self.history_cache.last().map(|h| h.id.as_str())
                                == last.as_deref()
                        {
                            Vec::new()
                        } else {
                            vec![self.history_cache.last().unwrap().clone()]
                        }
                    }
                };
                let mut to_send: Vec<ClipItem> = pending
                    .into_iter()
                    .filter(|it| {
                        it.from != peer_from
                            && it.from != ss.device_id
                            && (!it.hist || ss.hist)
                    })
                    .collect();
                if self.settings.snapshot().clip_connect_latest_only && to_send.len() > 1 {
                    if let Some(last_it) = to_send.last().cloned() {
                        to_send = vec![last_it];
                    }
                }
                if to_send.is_empty() {
                    return;
                }
                let default_name = self.display_self_name(&self.settings.snapshot().device_id);
                tokio::spawn(async move {
                    for it in to_send {
                        if ss.closed.load(Ordering::SeqCst) {
                            break;
                        }
                        let m = ss.build_item_msg(&it, &default_name);
                        // 补发只发不等 ack
                        if ss.send_msg(&m).await.is_err() {
                            ss.close();
                            break;
                        }
                        tokio::time::sleep(RESEND_INTERVAL).await;
                    }
                });
            }
            EngineInternal::SyncRequested {
                ss,
                last,
                latest,
            } => {
                let Some(ss) = ss.upgrade() else { return };
                let synced = compute_syncreq_items(
                    &self.history_cache,
                    &ss,
                    last.as_deref(),
                    latest,
                    self.settings.snapshot().clip_connect_latest_only,
                );
                if !synced.is_empty() {
                    let default_name = self.display_self_name(&self.settings.snapshot().device_id);
                    tokio::spawn(async move {
                        for it in synced {
                            if ss.closed.load(Ordering::SeqCst) {
                                break;
                            }
                            let m = ss.build_item_msg(&it, &default_name);
                            if ss.send_msg(&m).await.is_err() {
                                ss.close();
                                break;
                            }
                            tokio::time::sleep(RESEND_INTERVAL).await;
                        }
                    });
                }
            }
            EngineInternal::RenameFromPeer { id, name } => {
                self.rename_device(&id, name).await;
            }
        }
    }

    async fn apply_remote_clip(&mut self, m: &ClipMessage, peer_name: &str) {
        let snap = self.settings.snapshot();
        if !snap.clip_sync_active() {
            return;
        }
        let Some(id) = m.str("id").map(|s| s.to_string()).filter(|s| !s.is_empty()) else {
            return;
        };
        let mime = m.str("mime").unwrap_or("text/plain").to_string();
        let body = m.body.clone();
        if body.is_empty() || body.len() > MAX_LAN_ITEM {
            return;
        }
        if self.seen_ids.insert(id.clone(), now_ms()).is_some() {
            return; // 已见过的 id
        }
        self.trim_seen();

        let hist = m.op() == "hist";
        let quiet = m.long("quiet") == 1;
        let shot_to_clip = hist && snap.clip_screenshot_to_clipboard;
        let take_clipboard = !quiet && (!hist || shot_to_clip);

        let from = m.str("from").unwrap_or("").to_string();
        let file = m.str("file").map(safe_file_name);
        let ts = m.long("ts");
        let relay_name = self
            .devices
            .name_of(&from)
            .or_else(|| m.str("name").map(|s| s.to_string()));
        let relay = ClipItem {
            id: id.clone(),
            mime: mime.clone(),
            data: body.clone(),
            ts,
            from: from.clone(),
            name: relay_name.clone(),
            file: file.clone(),
            hist,
        };

        let saved_path: Option<std::path::PathBuf> = match &file {
            Some(f) => match win_clip::save_received_file(f, &body) {
                Ok(p) => Some(p),
                Err(e) => {
                    logger::log(format!("save received file failed: {e}"));
                    None
                }
            },
            None => None,
        };

        self.add_retransmit_history(relay.clone());

        if file.is_none() || saved_path.is_some() {
            let mut h = self.history.lock().unwrap();
            let hist_data = if file.is_some() { Vec::new() } else { body.clone() };
            let hist_path = saved_path
                .as_ref()
                .map(|p| p.to_string_lossy().to_string());
            h.add(
                id.clone(),
                mime.clone(),
                hist_data,
                hist_path,
                from.clone(),
                relay_name.clone().unwrap_or_else(|| peer_name.to_string()),
                if ts > 0 { ts } else { now_ms() },
            );
            drop(h);
            self.bump_ui();
        }

        if let Some(net) = &self.net {
            let net_shared = net.shared.clone();
            let relay_fwd = relay.clone();
            let excl = from.clone();
            let default_name = net_shared.self_name.clone();
            tokio::spawn(async move {
                send_to_sessions(&net_shared, &relay_fwd, Some(&excl), &default_name).await;
            });
        }

        if hist && !take_clipboard {
            self.set_status(format!("已收到{peer_name}的截图，在剪贴板面板里"));
            return;
        }
        if !take_clipboard {
            return;
        }

        let payload = if file.is_some() {
            let Some(sp) = &saved_path else { return };
            WritePayload::File { path: sp.clone() }
        } else if mime.starts_with("image/") {
            WritePayload::Image {
                mime: mime.clone(),
                data: body.clone(),
            }
        } else {
            WritePayload::Text(String::from_utf8_lossy(&body).into_owned())
        };

        let hash = hash_of(if file.is_some() { "file" } else { mime.as_str() }, &body);
        let ver_arc = self.sink.apply_version();
        let version = ver_arc.fetch_add(1, Ordering::SeqCst) + 1;
        let sink = self.sink.clone();
        let peer_owned = peer_name.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(REMOTE_APPLY_DELAY).await;
            if ver_arc.load(Ordering::SeqCst) != version {
                return;
            }
            sink.apply_remote(WorkerJob::ApplyRemote {
                payload,
                hash,
                version,
                relay,
                peer: peer_owned,
            });
        });
    }

    async fn handle_worker_event(&mut self, ev: WorkerEvent) {
        match ev {
            WorkerEvent::LocalTextOrImage { mime, data, hash } => {
                let snap = self.settings.snapshot();
                let self_name = self.display_self_name(&snap.device_id);
                let item = ClipItem {
                    id: new_id(),
                    mime: mime.clone(),
                    data: data.clone(),
                    ts: now_ms(),
                    from: snap.device_id.clone(),
                    name: Some(self_name.clone()),
                    file: None,
                    hist: false,
                };
                {
                    let mut h = self.history.lock().unwrap();
                    h.add(
                        item.id.clone(),
                        mime,
                        data,
                        None,
                        snap.device_id.clone(),
                        self_name,
                        item.ts,
                    );
                }
                self.bump_ui();
                if !snap.clip_sync_active() {
                    return;
                }
                if let Some(latest) = &self.latest {
                    if latest.from == snap.device_id
                        && hash_of(&latest.mime, &latest.data) == hash
                    {
                        return;
                    }
                }
                self.latest = Some(item.clone());
                self.add_retransmit_history(item.clone());
                if let Some(net) = &self.net {
                    let net_shared = net.shared.clone();
                    let default_name = net_shared.self_name.clone();
                    let tx = self.cmd_tx.clone();
                    tokio::spawn(async move {
                        let sent =
                            send_to_sessions(&net_shared, &item, None, &default_name).await;
                        let _ = tx.send(EngineCommand::LocalPublishDone { sent });
                    });
                }
            }
            WorkerEvent::LocalFiles { paths } => {
                let tx = self.cmd_tx.clone();
                tokio::spawn(async move {
                    let items = tokio::task::spawn_blocking(move || process_local_paths(paths))
                        .await
                        .unwrap_or_default();
                    let _ = tx.send(EngineCommand::LocalFilesProcessed { items });
                });
            }
            WorkerEvent::RemoteApplied { relay, peer } => {
                if !relay.hist {
                    self.latest = Some(relay.clone());
                }
                let status = if let Some(f) = &relay.file {
                    format!("已收到{peer}的文件 {f}（已存到 下载\\Ifboard）")
                } else if relay.hist {
                    format!("已收到{peer}的截图并写入剪贴板")
                } else if relay.mime.starts_with("image/") {
                    format!("已收到{peer}的图片")
                } else {
                    format!("已收到{peer}的文字")
                };
                self.update_ui(|u| {
                    u.status = status.clone();
                    u.last_summary = status;
                });
            }
            WorkerEvent::LocalHistoryPut { id, ok } => {
                if ok {
                    let mut h = self.history.lock().unwrap();
                    h.touch(&id);
                    drop(h);
                    self.bump_ui();
                    self.set_status("已复制到剪贴板");
                } else {
                    self.set_status("复制失败（文件可能已不存在或剪贴板被占用）");
                }
            }
        }
    }

    async fn apply_local_files(&mut self, items: Vec<ProcessedLocalFile>) {
        let snap = self.settings.snapshot();
        let self_name = self.display_self_name(&snap.device_id);
        let mut skipped = 0usize;
        let mut to_publish: Vec<ClipItem> = Vec::new();

        for item in items {
            match item {
                ProcessedLocalFile::PathOnly { path, mime } => {
                    let mut h = self.history.lock().unwrap();
                    h.add(
                        new_id(),
                        mime,
                        Vec::new(),
                        Some(path),
                        snap.device_id.clone(),
                        self_name.clone(),
                        now_ms(),
                    );
                    skipped += 1;
                }
                ProcessedLocalFile::Skipped => skipped += 1,
                ProcessedLocalFile::Ready {
                    path,
                    mime,
                    data,
                    hash,
                    safe_name,
                } => {
                    if !snap.clip_sync_active() {
                        let mut h = self.history.lock().unwrap();
                        h.add(
                            new_id(),
                            mime,
                            Vec::new(),
                            Some(path),
                            snap.device_id.clone(),
                            self_name.clone(),
                            now_ms(),
                        );
                        continue;
                    }
                    let own = self.sink.own_state();
                    if own.is_own_hash(&hash) {
                        continue;
                    }
                    {
                        let mut h = self.history.lock().unwrap();
                        h.add(
                            new_id(),
                            mime.clone(),
                            Vec::new(),
                            Some(path.clone()),
                            snap.device_id.clone(),
                            self_name.clone(),
                            now_ms(),
                        );
                    }
                    if let Some(latest) = &self.latest {
                        if latest.from == snap.device_id
                            && latest.file.is_some()
                            && hash_of("file", &latest.data) == hash
                        {
                            continue;
                        }
                    }
                    let clip = ClipItem {
                        id: new_id(),
                        mime,
                        data,
                        ts: now_ms(),
                        from: snap.device_id.clone(),
                        name: None,
                        file: Some(safe_name),
                        hist: false,
                    };
                    self.latest = Some(clip.clone());
                    self.add_retransmit_history(clip.clone());
                    to_publish.push(clip);
                }
            }
        }
        self.bump_ui();
        if !to_publish.is_empty() {
            if let Some(net) = &self.net {
                let net_shared = net.shared.clone();
                let default_name = net_shared.self_name.clone();
                let tx = self.cmd_tx.clone();
                tokio::spawn(async move {
                    let mut sent = 0;
                    for it in to_publish {
                        sent += send_to_sessions(&net_shared, &it, None, &default_name).await;
                    }
                    let _ = tx.send(EngineCommand::LocalPublishDone { sent });
                });
            }
        } else if skipped > 0 {
            self.set_status(format!("复制的是文件夹或超过 16 MB 的文件，未同步（跳过 {skipped} 个）"));
        }
    }

    fn refresh_peers_ui(&self, update_status: bool) {
        let peers = self
            .net
            .as_ref()
            .map(|n| {
                n.shared
                    .session_snapshot()
                    .into_iter()
                    .map(|s| PeerSnapshot {
                        num_key: s.num_key,
                        device_id: s.device_id.clone(),
                        conn_id: s.conn_id.clone(),
                        name: s.display_name(),
                        plat: s.plat.clone(),
                        ver: s.ver,
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let online = peers.len();
        let fp = self
            .ui_state
            .lock()
            .map(|u| u.key_fp.clone())
            .unwrap_or_default();
        self.update_ui(|u| {
            u.peers = peers;
            if update_status {
                u.status = if online == 0 {
                    format!("等待手机连接（钥匙 {fp}）")
                } else {
                    format!("已连接 {online} 台手机")
                };
            }
        });
    }

    async fn broadcast_peers(&self) {
        let Some(net) = &self.net else { return };
        let body = net.shared.peers_body();
        let targets: Vec<Arc<Session>> = net
            .shared
            .session_snapshot()
            .into_iter()
            .filter(|s| s.ver >= 2)
            .collect();
        for s in targets {
            let m = s.session_msg("peers", vec![], body.clone());
            if s.send_msg(&m).await.is_err() {
                s.close();
            }
        }
    }

    async fn do_sync_now(&self) -> Vec<String> {
        let mut names = Vec::new();
        let Some(net) = &self.net else { return names };
        let sessions = net.shared.session_snapshot();
        for s in &sessions {
            let n = s.display_name();
            if !names.contains(&n) {
                names.push(n);
            }
            if s.ver >= 2 {
                let m = s.session_msg("syncreq", vec![], vec![]);
                let _ = s.send_msg(&m).await;
            }
        }
        if let Some(latest) = &self.latest {
            if latest.from == net.shared.device_id {
                let _ =
                    send_to_sessions(&net.shared, latest, None, &net.shared.self_name).await;
            }
        }
        names
    }
}

fn process_local_paths(paths: Vec<std::path::PathBuf>) -> Vec<ProcessedLocalFile> {
    let mut out = Vec::new();
    for path in paths.into_iter().take(MAX_FILES_PER_COPY) {
        let Ok(meta) = std::fs::metadata(&path) else {
            out.push(ProcessedLocalFile::Skipped);
            continue;
        };
        if meta.is_dir() || meta.len() == 0 {
            out.push(ProcessedLocalFile::Skipped);
            continue;
        }
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let mime = mime_of_file(&name).to_string();
        let path_str = path.to_string_lossy().to_string();
        if meta.len() > MAX_LAN_ITEM as u64 {
            out.push(ProcessedLocalFile::PathOnly {
                path: path_str,
                mime,
            });
            continue;
        }
        match std::fs::read(&path) {
            Ok(data) => {
                let hash = hash_of("file", &data);
                let safe_name = safe_file_name(&name);
                out.push(ProcessedLocalFile::Ready {
                    path: path_str,
                    mime,
                    data,
                    hash,
                    safe_name,
                });
            }
            Err(_) => out.push(ProcessedLocalFile::Skipped),
        }
    }
    out
}

fn compute_syncreq_items(
    history: &[ClipItem],
    ss: &Session,
    last_id: Option<&str>,
    latest: bool,
    latest_only: bool,
) -> Vec<ClipItem> {
    if latest {
        let filtered: Vec<ClipItem> = history
            .iter()
            .filter(|h| {
                !h.hist && h.from != ss.device_id && h.from != ss.conn_id && (!h.hist || ss.hist)
            })
            .cloned()
            .collect();
        let n = filtered.len();
        let skip = n.saturating_sub(HISTORY_SIZE);
        return filtered.into_iter().skip(skip).collect();
    }
    let missed: Vec<ClipItem> = match last_id.and_then(|l| history.iter().position(|h| h.id == l)) {
        Some(idx) => history.iter().skip(idx + 1).cloned().collect(),
        None => history.iter().rev().take(1).rev().cloned().collect(),
    };
    let mut synced: Vec<ClipItem> = missed
        .into_iter()
        .filter(|it| it.from != ss.device_id && it.from != ss.conn_id && (!it.hist || ss.hist))
        .collect();
    if latest_only && synced.len() > 1 {
        if let Some(last) = synced.last().cloned() {
            synced = vec![last];
        }
    }
    synced
}

async fn send_to_sessions(
    net: &Arc<NetShared>,
    item: &ClipItem,
    exclude_device: Option<&str>,
    default_name: &str,
) -> usize {
    let sessions = net.session_snapshot();
    let mut sent = 0usize;
    for s in sessions {
        if let Some(ex) = exclude_device {
            if s.device_id == ex || s.conn_id == ex {
                continue;
            }
        }
        if item.hist && !s.hist {
            continue;
        }
        if send_item_with_ack(&s, item, default_name).await {
            sent += 1;
        }
    }
    sent
}

async fn send_item_with_ack(ss: &Arc<Session>, item: &ClipItem, default_name: &str) -> bool {
    if ss.closed.load(Ordering::SeqCst) {
        return false;
    }
    let (tx, rx) = oneshot::channel();
    if let Ok(mut p) = ss.pending_acks.lock() {
        p.insert(item.id.clone(), tx);
    } else {
        return false;
    }
    let msg = ss.build_item_msg(item, default_name);
    if ss.send_msg(&msg).await.is_err() {
        if let Ok(mut p) = ss.pending_acks.lock() {
            p.remove(&item.id);
        }
        ss.close();
        return false;
    }
    match tokio::time::timeout(ACK_TIMEOUT, rx).await {
        Ok(Ok(())) => true,
        _ => {
            if let Ok(mut p) = ss.pending_acks.lock() {
                p.remove(&item.id);
            }
            logger::log(format!("no ack for {} in 2500ms, closing session", item.id));
            ss.close();
            false
        }
    }
}

// ---------------------------------------------------------------- 网络绑定与单连接处理

fn bind_network_now(
    ports: NetPorts,
    keys: ClipSyncKeys,
    device_id: String,
    self_name: String,
    devices: Arc<DeviceRegistry>,
    internal_tx: mpsc::UnboundedSender<EngineInternal>,
) -> Result<(Arc<NetShared>, Vec<tokio::task::JoinHandle<()>>), String> {
    let tcp_sock = TcpSocket::new_v4().map_err(|e| format!("TcpSocket: {e}"))?;
    let _ = tcp_sock.set_reuseaddr(true);
    tcp_sock
        .bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, ports.tcp_bind_port)))
        .map_err(|e| format!("bind tcp {} failed: {e}", ports.tcp_bind_port))?;
    let listener = tcp_sock
        .listen(128)
        .map_err(|e| format!("listen tcp failed: {e}"))?;
    let actual_tcp_port = listener
        .local_addr()
        .map(|a| a.port())
        .unwrap_or(ports.tcp_bind_port);

    // UDP 发现：SO_REUSEADDR + 绑定 47322（测试可传 0 自动分配）
    let s2 = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .map_err(|e| format!("udp socket: {e}"))?;
    s2.set_reuse_address(true).ok();
    s2.set_nonblocking(true).map_err(|e| format!("udp nonblock: {e}"))?;
    s2.bind(&socket2::SockAddr::from(SocketAddr::from((
        Ipv4Addr::UNSPECIFIED,
        ports.udp_bind_port,
    ))))
    .map_err(|e| format!("bind udp {} failed: {e}", ports.udp_bind_port))?;
    let udp_std: std::net::UdpSocket = s2.into();
    let actual_udp_port = udp_std.local_addr().map(|a| a.port()).unwrap_or(ports.udp_bind_port);
    let udp = UdpSocket::from_std(udp_std).map_err(|e| format!("tokio udp: {e}"))?;
    if ports.enable_multicast {
        for ip in local_multicast_interfaces() {
            let _ = udp.join_multicast_v4(MULTICAST_IP, ip);
        }
    }

    let shared = Arc::new(NetShared {
        sessions: StdMutex::new(HashMap::new()),
        session_seq: AtomicU64::new(1),
        pending_handshakes: AtomicUsize::new(0),
        connect_rate: StdMutex::new(HashMap::new()),
        keys,
        ports,
        device_id,
        self_name,
        devices,
        internal_tx,
        stopping: AtomicBool::new(false),
        actual_tcp_port: AtomicUsize::new(actual_tcp_port as usize),
        actual_udp_port,
    });

    let mut handles = Vec::new();

    // Accept 循环
    {
        let sh = shared.clone();
        let h = tokio::spawn(async move {
            accept_loop(sh, listener).await;
        });
        handles.push(h);
    }

    // UDP 发现应答循环
    {
        let sh = shared.clone();
        let h = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                let (n, peer) = match udp.recv_from(&mut buf).await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                if sh.stopping.load(Ordering::SeqCst) {
                    break;
                }
                if let Some(nonce) = verify_discovery_request(&sh.keys.disc, &buf[..n]) {
                    let reply = build_discovery_reply(&sh.keys.disc, &nonce, actual_tcp_port);
                    let _ = udp.send_to(&reply, peer).await;
                }
            }
        });
        handles.push(h);
    }

    Ok((shared, handles))
}

fn local_multicast_interfaces() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if iface.is_loopback() {
                continue;
            }
            if let if_addrs::IfAddr::V4(v4) = iface.addr {
                let ip = v4.ip;
                if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() {
                    out.push(ip);
                }
            }
        }
    }
    out
}

fn admit_handshake(net: &Arc<NetShared>, ip: IpAddr) -> bool {
    let now = now_ms();
    {
        let mut rate = match net.connect_rate.lock() {
            Ok(r) => r,
            Err(_) => return false,
        };
        let entry = rate.entry(ip).or_insert((now, 0));
        if now - entry.0 > 60_000 {
            entry.0 = now;
            entry.1 = 1;
        } else {
            entry.1 += 1;
        }
        if entry.1 as usize > MAX_CONNECTS_PER_IP_PER_MIN {
            return false;
        }
        if rate.len() > 1024 {
            rate.retain(|_, (w, _)| now - *w <= 60_000);
        }
    }
    let n = net.pending_handshakes.fetch_add(1, Ordering::SeqCst) + 1;
    if n > MAX_PENDING_HANDSHAKES {
        net.pending_handshakes.fetch_sub(1, Ordering::SeqCst);
        return false;
    }
    true
}

struct PendingGuard {
    net: Arc<NetShared>,
    active: bool,
}

impl PendingGuard {
    fn release(&mut self) {
        if self.active {
            self.active = false;
            self.net.pending_handshakes.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.release();
    }
}

async fn accept_loop(net: Arc<NetShared>, listener: TcpListener) {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(_) => {
                if net.stopping.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        if net.stopping.load(Ordering::SeqCst) {
            break;
        }
        let count = net.sessions.lock().map(|m| m.len()).unwrap_or(0);
        if count >= MAX_SESSIONS || !admit_handshake(&net, peer.ip()) {
            drop(stream);
            continue;
        }
        let sh = net.clone();
        tokio::spawn(async move {
            let guard = PendingGuard {
                net: sh.clone(),
                active: true,
            };
            handle_client(sh, stream, peer, guard).await;
        });
    }
}

async fn write_plain_frame<W: AsyncWrite + Unpin>(w: &mut W, body: &[u8]) -> Result<(), String> {
    w.write_u32(body.len() as u32)
        .await
        .map_err(|e| format!("write frame len: {e}"))?;
    w.write_all(body)
        .await
        .map_err(|e| format!("write frame body: {e}"))?;
    w.flush().await.map_err(|e| format!("flush frame: {e}"))?;
    Ok(())
}

async fn read_exact_frame<R: AsyncRead + Unpin>(r: &mut R, expect: usize) -> Result<Vec<u8>, String> {
    let len = r
        .read_u32()
        .await
        .map_err(|e| format!("read frame len: {e}"))? as usize;
    if len != expect {
        return Err(format!("unexpected frame len {len}, expect {expect}"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)
        .await
        .map_err(|e| format!("read frame bytes: {e}"))?;
    Ok(buf)
}

async fn read_encrypted<R: AsyncRead + Unpin>(
    r: &mut R,
    ch: &mut SecureChannel,
) -> Result<Vec<u8>, String> {
    let len = r
        .read_u32()
        .await
        .map_err(|e| format!("read enc len: {e}"))? as usize;
    if len < 16 || len > MAX_FRAME {
        return Err(format!("bad encrypted frame size {len}"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)
        .await
        .map_err(|e| format!("read enc body: {e}"))?;
    ch.open(&buf).ok_or_else(|| "decrypt failed".to_string())
}

async fn handle_client(
    net: Arc<NetShared>,
    mut stream: TcpStream,
    peer: SocketAddr,
    mut pending_guard: PendingGuard,
) {
    let setup = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        stream.set_nodelay(true).ok();
        let ec = generate_ec_key();
        let ns = random_bytes::<16>();
        let a = server_build_a(&ec, &ns);
        write_plain_frame(&mut stream, &a).await.ok()?;
        let b = read_exact_frame(&mut stream, B_LEN).await.ok()?;
        let (k, c2s, s2c) = server_accept_b(&ec, &net.keys.auth, &a, &b).ok()?;
        write_plain_frame(&mut stream, &k).await.ok()?;

        let s_nonce = base64::engine::general_purpose::STANDARD.encode(random_bytes::<16>());
        let mut ch_send = SecureChannel::new(s2c, c2s);
        let mut ch_read = SecureChannel::new(s2c, c2s);

        let hello = ClipMessage::new("hello", vec![])
            .with_str("s", &s_nonce)
            .with_str("from", &net.device_id)
            .with_str("name", &net.self_name)
            .with_str("plat", "windows")
            .with_field("ver", Value::from(2))
            .with_field("hist", Value::from(1))
            .with_field("pins", Value::Null);
        let sealed = ch_send.seal(&hello.encode()).ok()?;
        write_plain_frame(&mut stream, &sealed).await.ok()?;

        let plain = read_encrypted(&mut stream, &mut ch_read).await.ok()?;
        let first = ClipMessage::decode(&plain).ok()?;
        Some((s_nonce, ch_send, ch_read, first))
    })
    .await;

    let Ok(Some((s_nonce, ch_send, ch_read, first))) = setup else {
        drop(stream);
        return;
    };

    if first.op() != "hello"
        || first.str("s") != Some(s_nonce.as_str())
        || !first.str("c").is_some_and(|c| !c.is_empty())
    {
        drop(stream);
        return;
    }

    let c_nonce = first.str("c").unwrap_or("").to_string();
    let mut peer_name = first.str("name").unwrap_or("手机").to_string();
    let conn_id = first.str("from").unwrap_or("").to_string();
    let host = first.str("host");
    let device_id = match host {
        Some(h)
            if !h.is_empty()
                && h != conn_id
                && h.len() <= 32
                && h.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            h.to_string()
        }
        _ => conn_id.clone(),
    };
    let ver = first.long("ver");
    let plat = first.str("plat").unwrap_or("android").to_string();
    let hist = first.long("hist") >= 1;

    pending_guard.release();

    // 同 ConnId 旧连接关闭
    for old in net.session_snapshot() {
        if !conn_id.is_empty() && old.conn_id == conn_id {
            old.close();
        }
    }

    net.devices.upsert(&device_id, &peer_name, &plat);
    if conn_id != device_id && !conn_id.is_empty() {
        net.devices.remove(&conn_id);
    }
    if let Some(n) = net.devices.name_of(&device_id) {
        peer_name = n;
    }

    let (read_half, write_half) = stream.into_split();
    let num_key = net.session_seq.fetch_add(1, Ordering::SeqCst);
    let session = Arc::new(Session {
        num_key,
        device_id: device_id.clone(),
        conn_id: conn_id.clone(),
        peer_name: StdMutex::new(peer_name),
        plat: plat.clone(),
        ver,
        hist,
        s_nonce: s_nonce.clone(),
        c_nonce: c_nonce.clone(),
        writer: Arc::new(SessionWriter {
            inner: TokioMutex::new(WriterInner {
                stream: write_half,
                channel: ch_send,
            }),
        }),
        pending_acks: StdMutex::new(HashMap::new()),
        close_notify: tokio::sync::Notify::new(),
        closed: AtomicBool::new(false),
    });
    if let Ok(mut map) = net.sessions.lock() {
        map.insert(num_key, session.clone());
    }
    logger::log(format!("lan session from {} v{}", peer.ip(), ver));
    let _ = net.internal_tx.send(EngineInternal::SessionsChanged);
    let _ = net.internal_tx.send(EngineInternal::CatchUp {
        ss: Arc::downgrade(&session),
        last: first.str("last").map(str::to_string),
        peer_from: conn_id.clone(),
    });

    let mut read_ch = ch_read;
    let mut rh = read_half;

    loop {
        tokio::select! {
            _ = session.close_notify.notified() => break,
            res = tokio::time::timeout(SESSION_IDLE_TIMEOUT, read_encrypted(&mut rh, &mut read_ch)) => {
                let Ok(Ok(plain)) = res else { break };
                let Ok(m) = ClipMessage::decode(&plain) else { break };
                if m.str("s") != Some(s_nonce.as_str()) || m.str("c") != Some(c_nonce.as_str()) {
                    break;
                }
                match m.op() {
                    "clip" | "hist" => {
                        if let Some(cid) = m.str("id").filter(|s| !s.is_empty()) {
                            let ack = session.session_msg("ack", vec![("id", Value::String(cid.to_string()))], vec![]);
                            if session.send_msg(&ack).await.is_err() {
                                break;
                            }
                        }
                        let _ = net.internal_tx.send(EngineInternal::RemoteClip {
                            msg: m,
                            peer_name: session.display_name(),
                        });
                    }
                    "ack" => {
                        if let Some(aid) = m.str("id") {
                            if let Ok(mut p) = session.pending_acks.lock() {
                                if let Some(tx) = p.remove(aid) {
                                    let _ = tx.send(());
                                }
                            }
                        }
                    }
                    "ping" => {
                        let pong = session.session_msg("pong", vec![], vec![]);
                        if session.send_msg(&pong).await.is_err() {
                            break;
                        }
                    }
                    "pong" => {}
                    "bye" => break,
                    "syncreq" => {
                        let _ = net.internal_tx.send(EngineInternal::SyncRequested {
                            ss: Arc::downgrade(&session),
                            last: m.str("last").map(str::to_string),
                            latest: m.long("latest") == 1,
                        });
                    }
                    "rename" => {
                        if let Some(rid) = m.str("id").filter(|s| !s.is_empty()) {
                            let _ = net.internal_tx.send(EngineInternal::RenameFromPeer {
                                id: rid.to_string(),
                                name: m.str("name").map(str::to_string),
                            });
                        }
                    }
                    _ => {} // pins / peers / xfer-* 等按纯剪贴板范围忽略
                }
            }
        }
    }

    // 会话清理
    session.close();
    if let Ok(mut map) = net.sessions.lock() {
        if map.get(&session.num_key).map(|cur| Arc::ptr_eq(cur, &session)).unwrap_or(false) {
            map.remove(&session.num_key);
        }
    }
    session.writer.shutdown().await;
    net.devices.touch(&session.device_id);
    let _ = net.internal_tx.send(EngineInternal::SessionsChanged);
}
