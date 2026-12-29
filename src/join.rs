//! 纯局域网扫码配对：电脑显示一次性二维码通行证，手机 Ifboard「扫一扫」加入。
//! 协议与上游 JoinTicket / JoinLink / JoinFlow 逐字节对齐；不含公网中转与词库/设置搬移。

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use qrcode::{Color, EcLevel, QrCode};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use zeroize::Zeroize;

use crate::crypto::{
    B_LEN, ClipSyncKeys, SecureChannel, format_pairing_code, generate_ec_key, hmac_sha256,
    parse_pairing_code, random_bytes, server_accept_b, server_build_a,
};
use crate::protocol::{ClipMessage, now_ms};

pub const TICKET_PREFIX: &str = "ifboard://join?";
pub const TICKET_VERSION: i64 = 1;
pub const TICKET_VALID_MINUTES: i64 = 5;
pub const MAX_TICKET_LAN: usize = 4;
pub const JOIN_MAX_FRAME: usize = 1024 * 1024;
pub const JOIN_MAX_BUSY: usize = 8;

pub const STEP_TIMEOUT: Duration = Duration::from_secs(10);
pub const DECIDE_TIMEOUT: Duration = Duration::from_secs(180);
const FINISH_TOTAL_TIMEOUT: Duration = Duration::from_secs(60);
const FINISH_STEP_TIMEOUT: Duration = Duration::from_secs(20);

/// 回 `nopack` 时给手机显示的说明（用户若点了「搬设置」也能看懂原因，且剪贴板配对已生效）
pub const NO_PACK_REASON: &str = "本软件仅同步剪贴板，不含输入法词库和设置";

// ---------------------------------------------------------------- 二维码通行证

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TicketError {
    TooNew,
    Broken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinTicket {
    pub secret: [u8; 15],
    pub gives: bool,
    pub expires_min: i64,
    pub lan: Vec<(String, u16)>,
}

impl JoinTicket {
    pub fn text(&self) -> String {
        let code = format_pairing_code(&self.secret).unwrap_or_default().replace('-', "");
        let mut s = format!(
            "{TICKET_PREFIX}v={TICKET_VERSION}&k={code}&r={}&t={}",
            if self.gives { 'g' } else { 'j' },
            self.expires_min
        );
        if !self.lan.is_empty() {
            let addrs = self
                .lan
                .iter()
                .map(|(h, p)| format!("{h}:{p}"))
                .collect::<Vec<_>>()
                .join(",");
            s.push_str("&a=");
            s.push_str(&addrs);
        }
        s
    }

    pub fn expired(&self, now_ms: i64) -> bool {
        now_ms / 60_000 >= self.expires_min
    }

    pub fn parse(text: &str) -> Result<Self, TicketError> {
        let clean: String = text
            .chars()
            .filter(|c| {
                !c.is_whitespace() && !matches!(*c, '\u{200B}' | '\u{2060}' | '\u{FEFF}')
            })
            .collect();
        let lower = clean.to_ascii_lowercase();
        if !lower.starts_with(TICKET_PREFIX) {
            return Err(TicketError::Broken);
        }
        let mut q: HashMap<&str, &str> = HashMap::new();
        for part in clean[TICKET_PREFIX.len()..].split('&') {
            if let Some(eq) = part.find('=') {
                if eq > 0 {
                    q.insert(&part[..eq], &part[eq + 1..]);
                }
            }
        }
        let parse_u64 = |s: &str| -> Option<i64> {
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse::<i64>().ok()
        };
        let v = parse_u64(q.get("v").copied().unwrap_or("")).ok_or(TicketError::Broken)?;
        if v > TICKET_VERSION {
            return Err(TicketError::TooNew);
        }
        let mut secret = parse_pairing_code(q.get("k").copied().unwrap_or(""))
            .ok_or(TicketError::Broken)?;
        let gives = match q.get("r").copied().unwrap_or("") {
            "g" => true,
            "j" => false,
            _ => {
                secret.zeroize();
                return Err(TicketError::Broken);
            }
        };
        let expires_min = parse_u64(q.get("t").copied().unwrap_or(""));
        let Some(expires_min) = expires_min else {
            secret.zeroize();
            return Err(TicketError::Broken);
        };

        let mut lan = Vec::new();
        for item in q.get("a").copied().unwrap_or("").split(',').filter(|s| !s.is_empty()) {
            let Some(at) = item.rfind(':') else { continue };
            let (host, port_s) = (&item[..at], &item[at + 1..]);
            let Some(port) = parse_u64(port_s) else { continue };
            if (1..65536).contains(&port) && is_private_ip(host) && lan.len() < MAX_TICKET_LAN {
                lan.push((host.to_string(), port as u16));
            }
        }
        // 纯局域网版不接受仅有中转地址的通行证，避免引导手机走公网中转
        if lan.is_empty() {
            secret.zeroize();
            return Err(TicketError::Broken);
        }
        Ok(Self {
            secret,
            gives,
            expires_min,
            lan,
        })
    }
}

fn is_lan_ipv4_octets(b: [u8; 4]) -> bool {
    b[0] == 10
        || (b[0] == 172 && (16..=31).contains(&b[1]))
        || (b[0] == 192 && b[1] == 168)
        || (b[0] == 169 && b[1] == 254)
        || (b[0] == 100 && (64..=127).contains(&b[1]))
}

/// 与上游 JoinTicket.IsPrivateIp 对齐：仅 IPv4、排除 0.x / 127.x，且在允许的内网段内
pub fn is_private_ip(host: &str) -> bool {
    if host.matches('.').count() != 3 {
        return false;
    }
    let Ok(ip) = Ipv4Addr::from_str(host) else {
        return false;
    };
    let o = ip.octets();
    if o[0] == 0 || o[0] == 127 {
        return false;
    }
    is_lan_ipv4_octets(o)
}

/// 本机可用于出码的内网 IPv4（排除回环、链路本地和未指定地址，去重）
pub fn local_lan_ipv4s() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if iface.is_loopback() {
                continue;
            }
            if let if_addrs::IfAddr::V4(v4) = iface.addr {
                let ip = v4.ip;
                let o = ip.octets();
                if o[0] == 169 || !is_lan_ipv4_octets(o) {
                    continue;
                }
                let s = ip.to_string();
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        }
    }
    // 家用 Wi-Fi 常见的 192.168 段优先放在二维码前面，方便手机一次命中
    out.sort_by_key(|s| if s.starts_with("192.168.") { 0u8 } else { 1u8 });
    out
}

// ---------------------------------------------------------------- 二维码像素渲染

/// 生成方角白底黑块二维码 RGBA 像素（圆角由 GUI 的 GPU 圆角裁剪容器负责，保证边缘平滑）。
pub fn render_qr_rgba(
    text: &str,
    scale: u32,
    quiet_modules: u32,
) -> Result<(u32, u32, Vec<u8>), String> {
    let code = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::M)
        .map_err(|e| format!("二维码编码失败：{e}"))?;
    let modules = code.width() as u32;
    let colors = code.to_colors();
    let dim = (modules + quiet_modules * 2) * scale;
    let mut rgba = vec![255u8; (dim * dim * 4) as usize];

    for my in 0..modules {
        for mx in 0..modules {
            if colors[(my * modules + mx) as usize] != Color::Dark {
                continue;
            }
            let x0 = (mx + quiet_modules) * scale;
            let y0 = (my + quiet_modules) * scale;
            for dy in 0..scale {
                let row_start = (((y0 + dy) * dim + x0) * 4) as usize;
                for dx in 0..scale {
                    let p = row_start + (dx * 4) as usize;
                    rgba[p] = 0;
                    rgba[p + 1] = 0;
                    rgba[p + 2] = 0;
                    rgba[p + 3] = 255;
                }
            }
        }
    }
    Ok((dim, dim, rgba))
}

// ---------------------------------------------------------------- 临时加密通道会话

pub fn join_hello_msg(name: &str) -> ClipMessage {
    ClipMessage::new("hello", Vec::new())
        .with_field("v", Value::from(1))
        .with_str("name", name)
        .with_str("plat", "windows")
}

fn verify_code_from_c2s(c2s: &[u8; 32]) -> String {
    let h = hmac_sha256(c2s, &[b"code"]);
    let n = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) % 10_000;
    format!("{n:04}")
}

fn clean_peer_name(raw: Option<&str>) -> String {
    let s: String = raw.unwrap_or("").chars().filter(|c| !c.is_control()).collect();
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return "另一台设备".to_string();
    }
    trimmed.chars().take(40).collect()
}

async fn write_raw_frame(stream: &mut TcpStream, frame: &[u8]) -> Result<(), String> {
    tokio::time::timeout(STEP_TIMEOUT, async {
        stream.write_u32(frame.len() as u32).await.map_err(|e| e.to_string())?;
        stream.write_all(frame).await.map_err(|e| e.to_string())?;
        stream.flush().await.map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "发送超时".to_string())?
}

async fn read_raw_frame(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let fut = async {
        let len = stream.read_u32().await.ok()? as usize;
        if !(4..=JOIN_MAX_FRAME).contains(&len) {
            return None;
        }
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf).await.ok()?;
        Some(buf)
    };
    tokio::time::timeout(STEP_TIMEOUT, fut).await.ok().flatten()
}

/// 服务端 S：发 A → 收 B 并校验 MacC → 发 K → 派生会话密钥与 4 位核对数字
async fn serve_handshake(
    stream: &mut TcpStream,
    auth: &[u8; 32],
) -> Option<(SecureChannel, SecureChannel, String)> {
    let ec = generate_ec_key();
    let a = server_build_a(&ec, &random_bytes::<16>());
    if write_raw_frame(stream, &a).await.is_err() {
        return None;
    }
    let b = read_raw_frame(stream).await?;
    if b.len() != B_LEN {
        return None;
    }
    let (k, mut c2s, mut s2c) = server_accept_b(&ec, auth, &a, &b).ok()?;
    if write_raw_frame(stream, &k).await.is_err() {
        c2s.zeroize();
        s2c.zeroize();
        return None;
    }
    let code = verify_code_from_c2s(&c2s);
    // 与 v3 LAN 相同约定：电脑发送用 s2c、接收用 c2s；SecureChannel 收发计数器互相独立
    let ch_send = SecureChannel::new(s2c, c2s);
    let ch_recv = SecureChannel::new(s2c, c2s);
    Some((ch_send, ch_recv, code))
}

/// 已握手完成的一对一临时配对通道（顺序一问一答收发，与上游消息流严格交替）
pub struct JoinSession {
    stream: TcpStream,
    ch_send: SecureChannel,
    ch_recv: SecureChannel,
    pub verify_code: String,
    pub peer_name: String,
    pub peer_plat: String,
}

impl JoinSession {
    pub async fn send_msg(&mut self, msg: &ClipMessage) -> Result<(), String> {
        let sealed = self
            .ch_send
            .seal(&msg.encode())
            .map_err(|e| format!("seal failed: {e}"))?;
        write_raw_frame(&mut self.stream, &sealed).await
    }

    /// 超时、断开或解密失败均返回 None；一旦返回 None 本会话不可继续使用
    pub async fn recv_msg(&mut self, timeout: Duration) -> Option<ClipMessage> {
        let fut = async {
            let len = self.stream.read_u32().await.ok()? as usize;
            if !(4..=JOIN_MAX_FRAME).contains(&len) {
                return None;
            }
            let mut buf = vec![0u8; len];
            self.stream.read_exact(&mut buf).await.ok()?;
            let plain = self.ch_recv.open(&buf)?;
            ClipMessage::decode(&plain).ok()
        };
        tokio::time::timeout(timeout, fut).await.ok().flatten()
    }

    pub async fn shutdown(&mut self) {
        let _ = tokio::time::timeout(Duration::from_millis(500), self.stream.shutdown()).await;
    }
}

// ---------------------------------------------------------------- 出码服务端

pub struct JoinHost {
    listener: TcpListener,
    secret: [u8; 15],
    self_name: String,
    ticket: JoinTicket,
    ticket_text: String,
}

impl JoinHost {
    pub async fn bind(secret: [u8; 15], self_name: String) -> Result<Self, String> {
        let listener = TcpListener::bind(("0.0.0.0", 0))
            .await
            .map_err(|e| format!("临时端口监听失败：{e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let lan: Vec<(String, u16)> = local_lan_ipv4s()
            .into_iter()
            .take(MAX_TICKET_LAN)
            .map(|ip| (ip, port))
            .collect();
        Self::from_listener(listener, lan, secret, self_name)
    }

    pub fn from_listener(
        listener: TcpListener,
        lan: Vec<(String, u16)>,
        secret: [u8; 15],
        self_name: String,
    ) -> Result<Self, String> {
        if lan.is_empty() {
            return Err("这台电脑没有可用的局域网地址。请连到与手机同一个 Wi-Fi 后再试。".into());
        }
        let expires_min = now_ms() / 60_000 + TICKET_VALID_MINUTES;
        let ticket = JoinTicket {
            secret,
            gives: true,
            expires_min,
            lan: lan.into_iter().take(MAX_TICKET_LAN).collect(),
        };
        let ticket_text = ticket.text();
        Ok(Self {
            listener,
            secret,
            self_name,
            ticket,
            ticket_text,
        })
    }

    pub fn local_port(&self) -> u16 {
        self.ticket.lan[0].1
    }

    pub fn ticket(&self) -> &JoinTicket {
        &self.ticket
    }

    pub fn ticket_text(&self) -> &str {
        &self.ticket_text
    }

    pub fn expires_at_ms(&self) -> i64 {
        self.ticket.expires_min * 60_000
    }

    /// 等第一台完成握手与 hello 交换的设备。到期或收到取消信号立即关闭临时监听端口。
    pub async fn wait_session(
        self,
        wait: Duration,
        mut cancel: watch::Receiver<bool>,
    ) -> Option<JoinSession> {
        let listener = self.listener;
        let auth = match ClipSyncKeys::from_secret(&self.secret) {
            Ok(k) => k.auth,
            Err(_) => return None,
        };
        let self_name = self.self_name.clone();

        let (arrived_tx, mut arrived_rx) = mpsc::channel::<JoinSession>(1);
        let accept_task = tokio::spawn(async move {
            let listener = listener;
            let sem = Arc::new(tokio::sync::Semaphore::new(JOIN_MAX_BUSY));
            let claimed = Arc::new(AtomicBool::new(false));
            let mut set: JoinSet<()> = JoinSet::new();
            loop {
                tokio::select! {
                    accept = listener.accept() => {
                        let Ok((sock, _)) = accept else { break };
                        let Ok(permit) = sem.clone().try_acquire_owned() else {
                            drop(sock);
                            continue;
                        };
                        let auth = auth;
                        let me = join_hello_msg(&self_name);
                        let tx = arrived_tx.clone();
                        let claimed = claimed.clone();
                        set.spawn(async move {
                            let _permit = permit;
                            let _ = sock.set_nodelay(true);
                            if let Some(sess) = welcome_one(sock, &auth, me, &claimed).await {
                                let _ = tx.try_send(sess);
                            }
                        });
                    }
                    _ = set.join_next(), if !set.is_empty() => {}
                }
            }
        });

        let result = tokio::select! {
            _ = cancel.wait_for(|v| *v) => None,
            res = tokio::time::timeout(wait, arrived_rx.recv()) => res.ok().flatten(),
        };
        accept_task.abort();
        let _ = accept_task.await;
        result
    }
}

async fn welcome_one(
    mut sock: TcpStream,
    auth: &[u8; 32],
    me: ClipMessage,
    claimed: &Arc<AtomicBool>,
) -> Option<JoinSession> {
    if claimed.load(Ordering::SeqCst) {
        return None;
    }
    let (ch_send, ch_recv, verify_code) = serve_handshake(&mut sock, auth).await?;
    let mut sess = JoinSession {
        stream: sock,
        ch_send,
        ch_recv,
        verify_code,
        peer_name: String::new(),
        peer_plat: String::new(),
    };
    // 上游顺序：服务端先收客户端 hello，再发自己的 hello
    let peer = sess.recv_msg(STEP_TIMEOUT).await?;
    if peer.op() != "hello" || claimed.load(Ordering::SeqCst) {
        return None;
    }
    sess.peer_name = clean_peer_name(peer.str("name"));
    sess.peer_plat = peer.str("plat").unwrap_or("").to_string();
    if sess.send_msg(&me).await.is_err() {
        return None;
    }
    if claimed
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return None;
    }
    Some(sess)
}

// ---------------------------------------------------------------- JoinFlow 消息流（纯局域网子集）

pub async fn send_deny(sess: &mut JoinSession) {
    let msg = ClipMessage::new("deny", Vec::new());
    let _ = tokio::time::timeout(Duration::from_secs(3), sess.send_msg(&msg)).await;
    sess.shutdown().await;
}

/// 发送 allow {code, relay: null, method: "lan"} 并等待 joined {ok: 1}
pub async fn allow_join(sess: &mut JoinSession, code: &str) -> bool {
    let msg = ClipMessage::new("allow", Vec::new())
        .with_str("code", code)
        .with_field("relay", Value::Null)
        .with_str("method", "lan");
    if sess.send_msg(&msg).await.is_err() {
        return false;
    }
    match sess.recv_msg(DECIDE_TIMEOUT).await {
        Some(m) => m.op() == "joined" && m.long("ok") == 1,
        None => false,
    }
}

/// 配对已生效后的收尾：对方若要搬词库/设置则回 nopack；收到 bye 或对方关闭连接即结束。
/// 返回 true 表示握手已正常送达对端。无论结果如何调用方随后都可安全关闭会话。
pub async fn serve_no_settings(sess: &mut JoinSession) -> bool {
    let fut = async {
        while let Some(m) = sess.recv_msg(FINISH_STEP_TIMEOUT).await {
            match m.op() {
                "want" => {
                    let reply = ClipMessage::new("nopack", Vec::new()).with_str("why", NO_PACK_REASON);
                    if sess.send_msg(&reply).await.is_err() {
                        return true;
                    }
                }
                "bye" => return true,
                _ => {}
            }
        }
        true
    };
    tokio::time::timeout(FINISH_TOTAL_TIMEOUT, fut)
        .await
        .unwrap_or(true)
}

// ---------------------------------------------------------------- 供 UI 读取的配对状态

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JoinPairPhase {
    #[default]
    Idle,
    Qr,
    Confirm,
    Joining,
    Finishing,
    Done,
    Failed,
}

#[derive(Debug, Clone, Default)]
pub struct JoinPairState {
    pub seq: u64,
    pub phase: JoinPairPhase,
    pub qr_text: String,
    pub verify_code: String,
    pub peer_name: String,
    pub peer_plat: String,
    pub message: String,
    pub expires_at_ms: i64,
}

static JOIN_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn next_join_seq() -> u64 {
    JOIN_SEQ.fetch_add(1, Ordering::SeqCst)
}

pub fn update_join_view(
    state: &Arc<StdMutex<JoinPairState>>,
    seq: u64,
    f: impl FnOnce(&mut JoinPairState),
) {
    if let Ok(mut g) = state.lock() {
        // 仅更新仍属于本次配对的视图，防止旧后台任务覆盖新开的二维码
        if g.seq == seq {
            f(&mut g);
        }
    }
}

// ---------------------------------------------------------------- 单元测试（不碰真实剪贴板与配置）

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{A_LEN, client_accept_k, client_build_b};

    const UPSTREAM_SAMPLE: &str = "ifboard://join?v=1&k=041061050R3GG28A1C60T3GF&r=g&t=29500000&a=192.168.1.20:50123,10.0.0.5:50123&w=ifboard.example.workers.dev";

    #[test]
    fn ticket_vector_matches_upstream() {
        let mut secret = [0u8; 15];
        for (i, b) in secret.iter_mut().enumerate() {
            *b = (i + 1) as u8;
        }
        let t = JoinTicket {
            secret,
            gives: true,
            expires_min: 29_500_000,
            lan: vec![("192.168.1.20".into(), 50123), ("10.0.0.5".into(), 50123)],
        };
        assert_eq!(
            t.text(),
            "ifboard://join?v=1&k=041061050R3GG28A1C60T3GF&r=g&t=29500000&a=192.168.1.20:50123,10.0.0.5:50123"
        );

        let parsed = JoinTicket::parse(UPSTREAM_SAMPLE).unwrap();
        assert_eq!(parsed.secret, secret);
        assert!(parsed.gives);
        assert_eq!(parsed.lan, t.lan);

        let messy = format!("  {}\r\n\u{200B}", UPSTREAM_SAMPLE);
        assert!(JoinTicket::parse(&messy).is_ok());

        assert_eq!(
            JoinTicket::parse("ifboard://join?v=2&k=041061050R3GG28A1C60T3GF&r=g&t=29500000&a=10.0.0.1:1234"),
            Err(TicketError::TooNew)
        );
        // 既无私有局域网地址也无中转字段（上游对应 Broken）
        assert_eq!(
            JoinTicket::parse("ifboard://join?v=1&k=041061050R3GG28A1C60T3GF&r=g&t=29500000"),
            Err(TicketError::Broken)
        );
        // 公网 IP 直接过滤后 lan 为空判非法；纯中转 w 也不接受
        assert_eq!(
            JoinTicket::parse("ifboard://join?v=1&k=041061050R3GG28A1C60T3GF&r=g&t=29500000&a=8.8.8.8:1234"),
            Err(TicketError::Broken)
        );
        assert_eq!(
            JoinTicket::parse("ifboard://join?v=1&k=041061050R3GG28A1C60T3GF&r=g&t=29500000&w=foo.workers.dev"),
            Err(TicketError::Broken)
        );
    }

    #[test]
    fn qr_render_has_opaque_white_quiet_border_and_dark_modules() {
        let (w, h, rgba) = render_qr_rgba(UPSTREAM_SAMPLE, 6, 4).unwrap();
        assert_eq!(w, h);
        assert!(w > 150);
        let mut dark = 0usize;
        for px in rgba.chunks_exact(4) {
            assert_eq!(px[3], 255);
            if px[0] < 64 {
                dark += 1;
            }
        }
        assert_eq!(rgba[3], 255);
        assert_eq!(rgba[0], 255);
        let ratio = dark as f64 / (w as usize * h as usize) as f64;
        assert!(ratio > 0.15 && ratio < 0.6, "dark ratio={ratio}");
    }

    /// 模拟安卓客户端（严格按上游 JoinLink.kt 的 answer + greet 顺序）连到 JoinHost
    async fn simulated_android_client(
        port: u16,
        secret: &[u8; 15],
        device_name: &str,
        want_move: bool,
        expected_allow_code: Option<&[u8; 15]>,
    ) -> (String, bool) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.set_nodelay(true).ok();
        let keys = ClipSyncKeys::from_secret(secret).unwrap();

        // answer：收 A → 发 B → 收 K
        let a = read_raw_frame(&mut stream).await.unwrap();
        assert_eq!(a.len(), A_LEN);
        let ec = generate_ec_key();
        let b = client_build_b(&ec, &keys.auth, None, &random_bytes::<16>(), &a).unwrap();
        write_raw_frame(&mut stream, &b).await.unwrap();
        let k = read_raw_frame(&mut stream).await.unwrap();
        let (c2s, s2c) = client_accept_k(&ec, &keys.auth, &a, &b, &k).unwrap();
        let client_verify_code = verify_code_from_c2s(&c2s);
        let mut ch_send = SecureChannel::new(c2s, s2c);
        let mut ch_recv = SecureChannel::new(c2s, s2c);

        macro_rules! c_send {
            ($m:expr) => {{
                let sealed = ch_send.seal(&$m.encode()).unwrap();
                tokio::time::timeout(STEP_TIMEOUT, async {
                    stream.write_u32(sealed.len() as u32).await.unwrap();
                    stream.write_all(&sealed).await.unwrap();
                    stream.flush().await.unwrap();
                })
                .await
                .unwrap();
            }};
        }
        macro_rules! c_recv {
            () => {{
                let fut = async {
                    let n = stream.read_u32().await.ok()? as usize;
                    if !(4..=JOIN_MAX_FRAME).contains(&n) {
                        return None;
                    }
                    let mut buf = vec![0u8; n];
                    stream.read_exact(&mut buf).await.ok()?;
                    let plain = ch_recv.open(&buf)?;
                    ClipMessage::decode(&plain).ok()
                };
                tokio::time::timeout(Duration::from_secs(5), fut)
                    .await
                    .ok()
                    .flatten()
            }};
        }
        // Kotlin greet：客户端先发 hello，再收服务端 hello
        let c_hello = ClipMessage::new("hello", Vec::new())
            .with_field("v", Value::from(1))
            .with_str("name", device_name)
            .with_str("plat", "android");
        c_send!(c_hello);
        let s_hello = c_recv!().expect("should receive server hello");
        assert_eq!(s_hello.op(), "hello");
        assert_eq!(s_hello.str("plat"), Some("windows"));

        let first = c_recv!().expect("should receive allow or deny");
        if first.op() == "deny" {
            return (client_verify_code, false);
        }
        assert_eq!(first.op(), "allow");
        assert_eq!(first.str("method"), Some("lan"));
        assert!(first.header.get("relay").map(|v| v.is_null()).unwrap_or(false));
        let code_str = first.str("code").unwrap().to_string();
        let got_secret = parse_pairing_code(&code_str);
        if let Some(expect) = expected_allow_code {
            assert_eq!(got_secret.as_ref(), Some(expect));
        }

        let joined = ClipMessage::new("joined", Vec::new()).with_field("ok", Value::from(1));
        c_send!(joined);

        if want_move {
            let want = ClipMessage::new("want", Vec::new()).with_str("kind", "shared");
            c_send!(want);
            let np = c_recv!().expect("should receive nopack");
            assert_eq!(np.op(), "nopack");
            assert_eq!(np.str("why"), Some(NO_PACK_REASON));
            // 模拟 JoinActivity.kt:411 收到 nopack 抛错后 s.close() 直接关闭连接
            let _ = stream.shutdown().await;
        } else {
            let bye = ClipMessage::new("bye", Vec::new());
            c_send!(bye);
        }
        (client_verify_code, true)
    }

    async fn run_host_scenario(user_allows: bool, want_move: bool) {
        let secret = random_bytes::<15>();
        let official_secret = random_bytes::<15>();
        let official_code = format_pairing_code(&official_secret).unwrap();

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let host = JoinHost::from_listener(
            listener,
            vec![("192.168.1.10".into(), port)],
            secret,
            "测试电脑".into(),
        )
        .unwrap();
        assert_eq!(host.local_port(), port);
        assert_eq!(host.ticket().lan[0].1, port);
        // 二维码文本里 k 不是正式配对码
        assert!(!host.ticket_text().contains(&official_code.replace('-', "")));

        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let host_task = tokio::spawn(async move {
            let mut sess = host.wait_session(Duration::from_secs(8), cancel_rx).await?;
            assert_eq!(sess.peer_name, "测试手机");
            assert_eq!(sess.peer_plat, "android");
            if !user_allows {
                send_deny(&mut sess).await;
                return Some((sess.verify_code, false));
            }
            let ok = allow_join(&mut sess, &official_code).await;
            if !ok {
                sess.shutdown().await;
                return Some((sess.verify_code, false));
            }
            serve_no_settings(&mut sess).await;
            sess.shutdown().await;
            Some((sess.verify_code, true))
        });

        let port_clone = port;
        let sc = secret;
        let exp = official_secret;
        let client_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            // 先发一个错误密钥的连接骚扰，验证服务端不会把它当成目标
            if let Ok(mut bad) = TcpStream::connect(("127.0.0.1", port_clone)).await {
                let _ = bad.write_all(&[0u8; 4]).await;
            }
            simulated_android_client(
                port_clone,
                &sc,
                "测试手机",
                want_move,
                if user_allows { Some(&exp) } else { None },
            )
            .await
        });

        let host_res = host_task.await.unwrap().unwrap();
        let (client_code, client_ok) = client_task.await.unwrap();
        assert_eq!(host_res.0, client_code, "两端核对数字必须一致");
        assert_eq!(host_res.1, user_allows);
        assert_eq!(client_ok, user_allows);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn full_flow_allow_with_want_move_nopack() {
        run_host_scenario(true, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn full_flow_allow_then_bye() {
        run_host_scenario(true, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn full_flow_deny_closes_connection() {
        run_host_scenario(false, false).await;
    }

    #[test]
    fn private_ip_rules_match_upstream() {
        assert!(is_private_ip("192.168.1.2"));
        assert!(is_private_ip("10.0.0.8"));
        assert!(is_private_ip("172.16.0.1"));
        assert!(!is_private_ip("127.0.0.1"));
        assert!(is_private_ip("169.254.1.2")); // 与上游 IsPrivateIp/IsLanHost 一致允许链路本地段；出码广播地址才额外排除它
        assert!(!is_private_ip("8.8.8.8"));
        assert!(!is_private_ip("::1"));
    }
}
