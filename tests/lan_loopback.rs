use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use ifboard_clip_sync::clip_worker::{OwnWriteState, WorkerEvent, WorkerJob};
use ifboard_clip_sync::config::SettingsStore;
use ifboard_clip_sync::crypto::{
    ClipSyncKeys, SecureChannel, client_accept_k, client_build_b, generate_ec_key, hash_of,
    random_bytes,
};
use ifboard_clip_sync::devices::DeviceRegistry;
use ifboard_clip_sync::discovery::{build_discovery_request, parse_discovery_reply};
use ifboard_clip_sync::history::ClipHistory;
use ifboard_clip_sync::protocol::{ClipItem, ClipMessage, now_ms};
use ifboard_clip_sync::sync_engine::{
    ClipboardSink, EngineCommand, EngineHandle, NetPorts,
};

struct RecordedApply {
    relay: ClipItem,
}

struct TestSink {
    ver: Arc<AtomicU64>,
    own: Arc<OwnWriteState>,
    monitor_on: Arc<AtomicBool>,
    applied: Arc<Mutex<Vec<RecordedApply>>>,
    ev_tx: mpsc::UnboundedSender<WorkerEvent>,
}

impl ClipboardSink for TestSink {
    fn set_monitor_enabled(&self, on: bool) {
        self.monitor_on.store(on, Ordering::SeqCst);
    }
    fn apply_version(&self) -> Arc<AtomicU64> {
        self.ver.clone()
    }
    fn apply_remote(&self, job: WorkerJob) {
        if let WorkerJob::ApplyRemote { relay, peer, .. } = job {
            if let Ok(mut v) = self.applied.lock() {
                v.push(RecordedApply {
                    relay: relay.clone(),
                });
            }
            let _ = self.ev_tx.send(WorkerEvent::RemoteApplied { relay, peer });
        }
    }
    fn own_state(&self) -> Arc<OwnWriteState> {
        self.own.clone()
    }
}

struct SimPhone {
    stream: TcpStream,
    send_ch: SecureChannel,
    recv_ch: SecureChannel,
    s_nonce: String,
    c_nonce: String,
}

impl SimPhone {
    async fn connect(port: u16, secret: &[u8; 15], device_id: &str, conn_id: &str, name: &str, last: Option<&str>) -> Self {
        let keys = ClipSyncKeys::from_secret(secret).unwrap();
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        stream.set_nodelay(true).unwrap();

        // 读 A (85)
        let alen = stream.read_u32().await.unwrap() as usize;
        assert_eq!(alen, 85);
        let mut a = vec![0u8; alen];
        stream.read_exact(&mut a).await.unwrap();

        let client_ec = generate_ec_key();
        let nc = random_bytes::<16>();
        let b = client_build_b(&client_ec, &keys.auth, None, &nc, &a).unwrap();
        stream.write_u32(b.len() as u32).await.unwrap();
        stream.write_all(&b).await.unwrap();
        stream.flush().await.unwrap();

        // 读 K (36)
        let klen = stream.read_u32().await.unwrap() as usize;
        assert_eq!(klen, 36);
        let mut k = vec![0u8; klen];
        stream.read_exact(&mut k).await.unwrap();
        let (c2s, s2c) = client_accept_k(&client_ec, &keys.auth, &a, &b, &k).unwrap();

        let mut send_ch = SecureChannel::new(c2s, s2c);
        let mut recv_ch = SecureChannel::new(c2s, s2c);

        // 读电脑首条加密 hello
        let hlen = stream.read_u32().await.unwrap() as usize;
        let mut hbuf = vec![0u8; hlen];
        stream.read_exact(&mut hbuf).await.unwrap();
        let hplain = recv_ch.open(&hbuf).expect("decrypt server hello");
        let hm = ClipMessage::decode(&hplain).unwrap();
        assert_eq!(hm.op(), "hello");
        assert_eq!(hm.str("plat"), Some("windows"));
        assert_eq!(hm.long("ver"), 2);
        assert!(hm.str("s").is_some());
        assert!(hm.header.get("c").is_none(), "server hello should not carry c field");
        let s_nonce = hm.str("s").unwrap().to_string();

        let c_nonce = base64::engine::general_purpose::STANDARD.encode(random_bytes::<16>());
        let mut phone_hello = ClipMessage::new("hello", vec![])
            .with_str("s", &s_nonce)
            .with_str("c", &c_nonce)
            .with_str("from", conn_id)
            .with_str("name", name)
            .with_str("plat", "android")
            .with_field("ver", Value::from(3))
            .with_field("hist", Value::from(1))
            .with_str("host", device_id);
        if let Some(l) = last {
            phone_hello.header.insert("last".into(), Value::String(l.to_string()));
        }
        let body = send_ch.seal(&phone_hello.encode()).unwrap();
        stream.write_u32(body.len() as u32).await.unwrap();
        stream.write_all(&body).await.unwrap();
        stream.flush().await.unwrap();

        Self {
            stream,
            send_ch,
            recv_ch,
            s_nonce,
            c_nonce,
        }
    }

    async fn send_msg(&mut self, msg: &ClipMessage) {
        let sealed = self.send_ch.seal(&msg.encode()).unwrap();
        self.stream.write_u32(sealed.len() as u32).await.unwrap();
        self.stream.write_all(&sealed).await.unwrap();
        self.stream.flush().await.unwrap();
    }

    fn wrap(&self, mut m: ClipMessage) -> ClipMessage {
        m.header.insert("s".into(), Value::String(self.s_nonce.clone()));
        m.header.insert("c".into(), Value::String(self.c_nonce.clone()));
        m
    }

    async fn next_msg_timeout(&mut self, ms: u64) -> Option<ClipMessage> {
        tokio::time::timeout(Duration::from_millis(ms), async {
            loop {
                let len = self.stream.read_u32().await.ok()? as usize;
                if len < 16 || len > 24 * 1024 * 1024 {
                    return None;
                }
                let mut buf = vec![0u8; len];
                self.stream.read_exact(&mut buf).await.ok()?;
                if let Some(plain) = self.recv_ch.open(&buf) {
                    if let Ok(m) = ClipMessage::decode(&plain) {
                        return Some(m);
                    }
                }
            }
        })
        .await
        .ok()
        .flatten()
    }
}

async fn wait_until<F: Fn() -> bool>(what: &str, f: F) {
    for _ in 0..100 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("timeout waiting for {what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lan_sync_full_loopback() {
    let tmp = std::env::temp_dir().join(format!("ifboard_rust_test_{}", now_ms()));
    std::fs::create_dir_all(&tmp).unwrap();
    let settings = Arc::new(SettingsStore::open(tmp.join("settings.json")).unwrap());
    let devices = Arc::new(DeviceRegistry::open(tmp.join("devices.json")));
    let history = Arc::new(Mutex::new(ClipHistory::new()));

    let secret = ifboard_clip_sync::crypto::generate_secret();
    settings.set_pair_secret(&secret).unwrap();
    let keys = ClipSyncKeys::from_secret(&secret).unwrap();

    let ver = Arc::new(AtomicU64::new(0));
    let own = Arc::new(OwnWriteState::new());
    let monitor_on = Arc::new(AtomicBool::new(true));
    let applied: Arc<Mutex<Vec<RecordedApply>>> = Arc::new(Mutex::new(Vec::new()));
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();

    let sink = Arc::new(TestSink {
        ver: ver.clone(),
        own: own.clone(),
        monitor_on: monitor_on.clone(),
        applied: applied.clone(),
        ev_tx: ev_tx.clone(),
    });

    let engine = EngineHandle::spawn(
        settings.clone(),
        devices.clone(),
        history.clone(),
        sink,
        NetPorts {
            tcp_bind_port: 0,
            udp_bind_port: 0,
            enable_multicast: false,
        },
        ev_rx,
    );

    wait_until("network running", || {
        engine.snapshot_ui().network_running && engine.snapshot_ui().listening_port != 0
    })
    .await;
    let tcp_port = engine.snapshot_ui().listening_port;
    let udp_port = engine.snapshot_ui().listening_udp_port;
    assert!(tcp_port > 0 && udp_port > 0);

    // 1. UDP 发现校验（对 127.0.0.1 单播发送组播格式的请求）
    {
        let nonce = random_bytes::<16>();
        let req = build_discovery_request(&keys.disc, &nonce);
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sock.send_to(&req, (Ipv4Addr::LOCALHOST, udp_port)).await.unwrap();
        let mut buf = [0u8; 128];
        let n = tokio::time::timeout(Duration::from_secs(2), sock.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap()
            .0;
        let reply_port = parse_discovery_reply(&keys.disc, &nonce, &buf[..n]).expect("valid discovery reply");
        assert_eq!(reply_port, tcp_port);
    }

    // 2. 模拟手机握手连接
    let mut phone = SimPhone::connect(
        tcp_port,
        &secret,
        "androidphone01",
        "conn-session-01",
        "憨憨手机",
        None,
    )
    .await;

    wait_until("phone peer visible in UI", || {
        engine.snapshot_ui().peers.iter().any(|p| p.name == "憨憨手机")
    })
    .await;

    // 消费初始 peers 广播（非必须，后台持续接收）
    // 3. 手机发 clip 文字 -> 电脑回 ack + 写入剪贴板 sink + 入历史
    let msg_c1 = phone.wrap(
        ClipMessage::new("clip", b"hello from phone".to_vec())
            .with_str("id", "phone-item-1")
            .with_str("mime", "text/plain")
            .with_field("ts", Value::from(now_ms()))
            .with_str("from", "conn-session-01")
            .with_str("name", "憨憨手机"),
    );
    phone.send_msg(&msg_c1).await;

    let mut got_ack1 = false;
    for _ in 0..5 {
        if let Some(m) = phone.next_msg_timeout(500).await {
            if m.op() == "ack" && m.str("id") == Some("phone-item-1") {
                assert_eq!(m.str("s"), Some(phone.s_nonce.as_str()));
                assert_eq!(m.str("c"), Some(phone.c_nonce.as_str()));
                got_ack1 = true;
            }
        }
    }
    assert!(got_ack1, "server must ack phone clip");
    wait_until("phone text applied via sink", || {
        applied.lock().unwrap().iter().any(|a| a.relay.id == "phone-item-1")
    })
    .await;
    assert!(applied.lock().unwrap().iter().any(|a| a.relay.data == b"hello from phone"));

    // 4. 电脑本机复制文字 -> 外发给手机 -> 手机回 ack -> 引擎状态更新
    let local_bytes = b"pc local text 123".to_vec();
    let local_hash = hash_of("text/plain", &local_bytes);
    ev_tx
        .send(WorkerEvent::LocalTextOrImage {
            mime: "text/plain".into(),
            data: local_bytes.clone(),
            hash: local_hash,
        })
        .unwrap();

    let mut got_pc_clip = None;
    for _ in 0..10 {
        if let Some(m) = phone.next_msg_timeout(500).await {
            if m.op() == "clip" && m.body == local_bytes {
                got_pc_clip = Some(m);
                break;
            }
        }
    }
    let pc_clip = got_pc_clip.expect("phone should receive pc copied text");
    let cid = pc_clip.str("id").unwrap().to_string();
    phone
        .send_msg(&phone.wrap(
            ClipMessage::new("ack", vec![]).with_str("id", &cid),
        ))
        .await;
    wait_until("status shows synced to 1 phone", || {
        engine.snapshot_ui().status.contains("已同步到 1 台手机")
    })
    .await;

    // 5. 截图 hist 开关行为：默认开启写剪贴板，关闭后只入历史且提示文案
    let img_bytes = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
    phone
        .send_msg(&phone.wrap(
            ClipMessage::new("hist", img_bytes.clone())
                .with_str("id", "hist-img-1")
                .with_str("mime", "image/png")
                .with_str("from", "conn-session-01")
                .with_field("ts", Value::from(now_ms())),
        ))
        .await;
    wait_until("screenshot written to clipboard by default", || {
        applied.lock().unwrap().iter().any(|a| a.relay.id == "hist-img-1" && a.relay.hist)
    })
    .await;

    engine
        .cmd_tx
        .send(EngineCommand::SetSettingBool {
            key: "ClipScreenshotToClipboard",
            value: false,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let img_bytes2 = vec![0x89, b'P', b'N', b'G', 9, 8, 7, 6];
    phone
        .send_msg(&phone.wrap(
            ClipMessage::new("hist", img_bytes2)
                .with_str("id", "hist-img-2")
                .with_str("mime", "image/png")
                .with_str("from", "conn-session-01")
                .with_field("ts", Value::from(now_ms())),
        ))
        .await;
    wait_until("second hist appears in status as kept in panel", || {
        engine.snapshot_ui().status.contains("在剪贴板面板里")
    })
    .await;
    assert!(!applied.lock().unwrap().iter().any(|a| a.relay.id == "hist-img-2"));
    {
        let h = history.lock().unwrap();
        assert!(h.snapshot().iter().any(|e| e.id == "hist-img-2" && e.is_image()));
    }

    // 6. syncreq latest=1：返回最多 5 条非 hist 且非本机来源内容（此处只有 1 条电脑文字）
    let mut phone2 = SimPhone::connect(
        tcp_port,
        &secret,
        "androidphone02",
        "conn-session-02",
        "第二台手机",
        None,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    phone2
        .send_msg(&phone2.wrap(
            ClipMessage::new("syncreq", vec![]).with_field("latest", Value::from(1)),
        ))
        .await;
    let mut got_latest = false;
    for _ in 0..12 {
        if let Some(m) = phone2.next_msg_timeout(300).await {
            if m.op() == "clip" && m.body == b"pc local text 123" {
                got_latest = true;
            }
        }
    }
    assert!(got_latest, "syncreq latest=1 should deliver pc non-hist text");

    // 7. 关闭同步开关：网络停止 + 系统 Toast 文案，重开后 Toast 文案
    engine
        .cmd_tx
        .send(EngineCommand::SetSyncEnabled {
            enabled: false,
            notify: true,
        })
        .unwrap();
    wait_until("network stopped after toggle off", || {
        !engine.snapshot_ui().network_running
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let toasts = engine.poll_toasts();
    assert!(toasts.iter().any(|t| t.body == "剪贴板同步已关闭"));

    engine
        .cmd_tx
        .send(EngineCommand::SetSyncEnabled {
            enabled: true,
            notify: true,
        })
        .unwrap();
    wait_until("network restarted", || engine.snapshot_ui().network_running)
    .await;
    let toasts2 = engine.poll_toasts();
    assert!(toasts2.iter().any(|t| t.body == "剪贴板同步已开启"));

    // 8. 解绑后切开关文案「尚未配对」
    let (unpair_tx, unpair_rx) = tokio::sync::oneshot::channel();
    engine
        .cmd_tx
        .send(EngineCommand::Unpair { reply: unpair_tx })
        .unwrap();
    unpair_rx.await.unwrap().unwrap();
    engine
        .cmd_tx
        .send(EngineCommand::SetSyncEnabled {
            enabled: true,
            notify: true,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let toasts3 = engine.poll_toasts();
    assert!(toasts3.iter().any(|t| t.body == "剪贴板同步已开启（尚未配对）"));

    drop(phone);
    drop(phone2);
    engine.shutdown();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = std::fs::remove_dir_all(&tmp);
}
